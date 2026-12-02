/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The values of an object's named properties beyond its inline slots, or of its indexed elements.
//!
//! Objects point at the first value, in a ValueStorage cell. The 8 bytes in front of it hold the capacity (u32) and the
//! kind of the storage (u32), which is always a cell. The interpreter and JIT code read the capacity there. Storage
//! beyond the largest size class is a large cell (see gc_allocator_set_large()), with blocks of its own.
//!
//! The object that owns the storage visits the values it uses and the ValueStorage cell, which visits nothing itself.
//! A cell is owned by one object at a time, and is collected once its object drops it. Storage allocation never
//! collects garbage, so an object may grow its storage in the middle of a change (a new shape set
//! before its storage grows), and callers may hold on to anything across the growth.

use crate::gc::class::{GcCell, define_cell};
use crate::gc::heap::{Heap, SizeClassAllocator};
use crate::gc::visitor::{Trace, Visitor};
use crate::layout::cell::{CellHeader, Gc};
use crate::layout::object::INDEXED_ELEMENTS_HEADER_SIZE;
use crate::layout::value::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum ValueStorageKind {
    Cell = 1,
}

#[repr(C)]
pub struct ValueStorage {
    header: CellHeader,
    // NB: Keeps the capacity and the kind right in front of the values.
    _padding: [u8; 5],
    capacity: u32,
    kind: ValueStorageKind,
    values: [Value; 0],
}

define_cell!(ValueStorage, Other);

// SAFETY: The object that owns the storage visits the values it uses.
unsafe impl Trace for ValueStorage {
    fn trace(&self, _: &mut Visitor) {}
}

/// Where the values start in a ValueStorage cell.
pub const VALUES_OFFSET: usize = core::mem::offset_of!(ValueStorage, values);

const _: () = {
    assert!(INDEXED_ELEMENTS_HEADER_SIZE == 2 * size_of::<u32>());
    assert!(core::mem::offset_of!(ValueStorage, capacity) == VALUES_OFFSET - INDEXED_ELEMENTS_HEADER_SIZE);
    assert!(core::mem::offset_of!(ValueStorage, kind) == VALUES_OFFSET - size_of::<u32>());
    assert!(VALUES_OFFSET == size_of::<ValueStorage>());
};

/// Larger storage is a large cell.
pub const MAX_CELL_CAPACITY: u32 = 1024;

/// The capacities of the size classes of ValueStorage cells, ending in MAX_CELL_CAPACITY.
pub const SIZE_CLASS_CAPACITIES: [u32; 20] = [
    1,
    2,
    3,
    4,
    6,
    8,
    12,
    16,
    24,
    32,
    48,
    64,
    96,
    128,
    192,
    256,
    384,
    512,
    768,
    MAX_CELL_CAPACITY,
];

const SIZE_CLASS_CELL_SIZES: [u32; SIZE_CLASS_CAPACITIES.len()] = {
    let mut cell_sizes = [0; SIZE_CLASS_CAPACITIES.len()];
    let mut index = 0;
    while index < SIZE_CLASS_CAPACITIES.len() {
        cell_sizes[index] = (VALUES_OFFSET + SIZE_CLASS_CAPACITIES[index] as usize * size_of::<Value>()) as u32;
        index += 1;
    }
    cell_sizes
};

/// Where a ValueStorage cell keeps its capacity.
pub const CAPACITY_OFFSET: usize = core::mem::offset_of!(ValueStorage, capacity);

/// The bytes every ValueStorage cell starts with, up to its values, as u64 words, with a capacity of zero, for JIT code
/// that allocates storage itself.
pub fn cell_header_template() -> [u64; VALUES_OFFSET / 8] {
    let storage = ValueStorage {
        header: CellHeader::for_class(ValueStorage::CLASS),
        _padding: [0; 5],
        capacity: 0,
        kind: ValueStorageKind::Cell,
        values: [],
    };
    let mut words = [0; VALUES_OFFSET / 8];
    // SAFETY: The cell is VALUES_OFFSET bytes of fields without padding, which the words have room for.
    unsafe {
        core::ptr::copy_nonoverlapping(
            core::ptr::from_ref(&storage).cast::<u8>(),
            words.as_mut_ptr().cast::<u8>(),
            VALUES_OFFSET,
        );
    }
    words
}

/// The size classes of ValueStorage cells in `heap`, in the order of SIZE_CLASS_CAPACITIES, for JIT code that
/// allocates storage itself.
pub fn size_classes(heap: &Heap) -> &[SizeClassAllocator] {
    heap.size_classes(ValueStorage::CLASS, &SIZE_CLASS_CELL_SIZES)
}

#[inline(always)]
const fn size_class_index(capacity: u32) -> Option<usize> {
    if capacity <= 4 {
        return Some(capacity.saturating_sub(1) as usize);
    }
    if capacity > MAX_CELL_CAPACITY {
        return None;
    }
    let adjusted = capacity - 1;
    let msb = 31 - adjusted.leading_zeros();
    let second_bit = (adjusted >> (msb - 1)) & 1;
    Some(((msb - 2) * 2 + 4 + second_bit) as usize)
}

const _: () = {
    let mut capacity = 0u32;
    while capacity <= MAX_CELL_CAPACITY + 4 {
        let mut expected = None;
        let mut index = 0usize;
        while index < SIZE_CLASS_CAPACITIES.len() {
            if capacity <= SIZE_CLASS_CAPACITIES[index] {
                expected = Some(index);
                break;
            }
            index += 1;
        }
        let actual = size_class_index(capacity);
        match (actual, expected) {
            (Some(a), Some(e)) => assert!(a == e),
            (None, None) => {}
            _ => panic!("size_class_index mismatch"),
        }
        capacity += 1;
    }
};

/// Allocates storage for at least `capacity` values (rounded up to its size class), all set to `fill`, and returns the
/// first value. Never collects garbage.
pub fn allocate(heap: &Heap, capacity: u32, fill: Value) -> *mut Value {
    let Some(index) = size_class_index(capacity) else {
        return allocate_large(heap, capacity, fill);
    };
    let storage = heap.allocate_storage_with_size_class(
        size_classes(heap)[index],
        |_| ValueStorage {
            header: CellHeader::for_class(ValueStorage::CLASS),
            _padding: [0; 5],
            capacity: SIZE_CLASS_CAPACITIES[index],
            kind: ValueStorageKind::Cell,
            values: [],
        },
        fill,
    );
    // NB: The values follow the cell's header.
    storage
        .as_ptr()
        .cast::<u8>()
        .wrapping_add(VALUES_OFFSET)
        .cast::<Value>()
}

/// Allocates storage for at least `capacity` values, copies `values` into the prefix, and sets the remaining slots to
/// `tail_fill`. Never collects garbage.
pub fn allocate_from_slice_with_capacity(heap: &Heap, values: &[Value], capacity: u32, tail_fill: Value) -> *mut Value {
    debug_assert!(values.len() <= capacity as usize);
    let Some(index) = size_class_index(capacity) else {
        let storage = allocate_large(heap, capacity, tail_fill);
        if !values.is_empty() {
            // SAFETY: `allocate_large` reserved `capacity >= values.len()` non-overlapping slots.
            unsafe { core::ptr::copy_nonoverlapping(values.as_ptr(), storage, values.len()) };
        }
        return storage;
    };
    let cell_capacity = SIZE_CLASS_CAPACITIES[index] as usize;
    // SAFETY: Every slot in `[0..cell_capacity)` is initialized once (copied prefix + filled tail).
    let storage = unsafe {
        heap.allocate_storage_with_size_class_init_tail(
            size_classes(heap)[index],
            |_| ValueStorage {
                header: CellHeader::for_class(ValueStorage::CLASS),
                _padding: [0; 5],
                capacity: SIZE_CLASS_CAPACITIES[index],
                kind: ValueStorageKind::Cell,
                values: [],
            },
            |tail_start, tail_size| {
                debug_assert_eq!(tail_size, cell_capacity * size_of::<Value>());
                let dst = tail_start.cast::<Value>();
                if !values.is_empty() {
                    core::ptr::copy_nonoverlapping(values.as_ptr(), dst, values.len());
                }
                if values.len() < cell_capacity {
                    let rem = ak::slice_from_raw_parts_mut(
                        dst.add(values.len()).cast::<core::mem::MaybeUninit<Value>>(),
                        cell_capacity - values.len(),
                    );
                    rem.fill(core::mem::MaybeUninit::new(tail_fill));
                }
            },
        )
    };
    storage
        .as_ptr()
        .cast::<u8>()
        .wrapping_add(VALUES_OFFSET)
        .cast::<Value>()
}

/// Allocates storage for at least `prefix_len` values, initializes `[0..prefix_len)` via `init`, and sets any
/// remaining size-class capacity to `tail_fill` in a single pass. Never collects garbage.
pub fn allocate_initialized_with(
    heap: &Heap,
    prefix_len: u32,
    tail_fill: Value,
    init: impl FnOnce(&mut [core::mem::MaybeUninit<Value>]),
) -> *mut Value {
    let prefix = prefix_len as usize;
    let Some(index) = size_class_index(prefix_len) else {
        let storage = allocate_large(heap, prefix_len, tail_fill);
        if prefix > 0 {
            // SAFETY: `allocate_large` initialized `[0..prefix)` with `tail_fill`, safe to view as `MaybeUninit<Value>`.
            init(unsafe { ak::slice_from_raw_parts_mut(storage.cast::<core::mem::MaybeUninit<Value>>(), prefix) });
        }
        return storage;
    };
    let cell_capacity = SIZE_CLASS_CAPACITIES[index] as usize;
    // SAFETY: `init` initializes `[0..prefix)` and the tail fill initializes `[prefix..cell_capacity)`.
    let storage = unsafe {
        heap.allocate_storage_with_size_class_init_tail(
            size_classes(heap)[index],
            |_| ValueStorage {
                header: CellHeader::for_class(ValueStorage::CLASS),
                _padding: [0; 5],
                capacity: SIZE_CLASS_CAPACITIES[index],
                kind: ValueStorageKind::Cell,
                values: [],
            },
            |tail_start, tail_size| {
                debug_assert_eq!(tail_size, cell_capacity * size_of::<Value>());
                let dst = tail_start.cast::<core::mem::MaybeUninit<Value>>();
                init(ak::slice_from_raw_parts_mut(dst, prefix));
                if prefix < cell_capacity {
                    ak::slice_from_raw_parts_mut(dst.add(prefix), cell_capacity - prefix)
                        .fill(core::mem::MaybeUninit::new(tail_fill));
                }
            },
        )
    };
    storage
        .as_ptr()
        .cast::<u8>()
        .wrapping_add(VALUES_OFFSET)
        .cast::<Value>()
}

/// Allocates storage for at least `prefix_len` values, setting `[0..prefix_len)` to `prefix_fill` and any remaining
/// size-class capacity to `tail_fill` in a single pass. Never collects garbage.
pub fn allocate_with_prefix_fill(heap: &Heap, prefix_len: u32, prefix_fill: Value, tail_fill: Value) -> *mut Value {
    let Some(index) = size_class_index(prefix_len) else {
        return allocate_large(heap, prefix_len, prefix_fill);
    };
    let cell_capacity = SIZE_CLASS_CAPACITIES[index] as usize;
    let prefix = prefix_len as usize;
    // SAFETY: Every slot in `[0..cell_capacity)` is initialized once.
    let storage = unsafe {
        heap.allocate_storage_with_size_class_init_tail(
            size_classes(heap)[index],
            |_| ValueStorage {
                header: CellHeader::for_class(ValueStorage::CLASS),
                _padding: [0; 5],
                capacity: SIZE_CLASS_CAPACITIES[index],
                kind: ValueStorageKind::Cell,
                values: [],
            },
            |tail_start, tail_size| {
                debug_assert_eq!(tail_size, cell_capacity * size_of::<Value>());
                let dst = tail_start.cast::<core::mem::MaybeUninit<Value>>();
                if prefix > 0 {
                    ak::slice_from_raw_parts_mut(dst, prefix).fill(core::mem::MaybeUninit::new(prefix_fill));
                }
                if prefix < cell_capacity {
                    ak::slice_from_raw_parts_mut(dst.add(prefix), cell_capacity - prefix)
                        .fill(core::mem::MaybeUninit::new(tail_fill));
                }
            },
        )
    };
    storage
        .as_ptr()
        .cast::<u8>()
        .wrapping_add(VALUES_OFFSET)
        .cast::<Value>()
}

/// Allocates a large cell for `capacity` values.
///
/// NB: The cell takes whole blocks, but its capacity stays the one asked for: objects store past their elements without
///     checking that they stay dense as long as the storage has room, so more room would change what stays dense.
#[cold]
fn allocate_large(heap: &Heap, capacity: u32, fill: Value) -> *mut Value {
    let size = libgc_api::capi::gc_large_cell_capacity(VALUES_OFFSET + capacity as usize * size_of::<Value>());
    let storage = heap.allocate_large_storage(
        size,
        |_| ValueStorage {
            header: CellHeader::for_class(ValueStorage::CLASS),
            _padding: [0; 5],
            capacity,
            kind: ValueStorageKind::Cell,
            values: [],
        },
        fill,
    );
    // NB: The values follow the cell's header.
    storage
        .as_ptr()
        .cast::<u8>()
        .wrapping_add(VALUES_OFFSET)
        .cast::<Value>()
}

/// The number of values the storage has room for.
///
/// # Safety
///
/// `values` must be live storage that allocate() returned.
pub unsafe fn capacity(values: *const Value) -> u32 {
    // SAFETY: allocate() put the capacity in front of the first value.
    unsafe {
        values
            .cast::<u8>()
            .sub(INDEXED_ELEMENTS_HEADER_SIZE)
            .cast::<u32>()
            .read()
    }
}

/// The cell holding the values.
///
/// # Safety
///
/// `values` must be live storage that allocate() returned.
pub unsafe fn cell(values: *mut Value) -> Gc<ValueStorage> {
    // SAFETY: The storage starts VALUES_OFFSET bytes in front of the values.
    unsafe { Gc::from_non_null(core::ptr::NonNull::new_unchecked(values.cast::<u8>().sub(VALUES_OFFSET)).cast()) }
}
