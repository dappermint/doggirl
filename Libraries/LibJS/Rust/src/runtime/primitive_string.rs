/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use core::cell::{Cell, UnsafeCell};
use core::hash::BuildHasher;

use ak::{Utf16FlyString, Utf16String, Utf16StringUnits};
use libgc_api::Trace;

use crate::gc::class::{Class, ExternalMemorySize, GcCell, define_cell};
use crate::gc::visitor::Visitor;
use crate::interpreter::vm::{CHARACTERS_TO_ATOM_CACHE_SIZE, StringToAtomCacheEntry, Vm};
use crate::layout::cell::{CellHeader, Gc};
use crate::layout::member::NullableMember;
use crate::layout::primitive_string::{DEFERRED_KIND_MASK, INTERNED_FLAG};
pub use crate::layout::primitive_string::{DeferredKind, INLINE_STRING_CAPACITY, InlineString, PrimitiveString};
use crate::layout::value::Value;
use crate::layout_forward::Utf16StringSlot;
use crate::runtime::completion::ThrowCompletionOr;
use crate::runtime::error::ErrorKind;
use crate::runtime::error_types::ErrorType;
use crate::runtime::property_key::PropertyKey;
use crate::runtime::value::DecimalDigits;
use crate::utf16::{
    Utf16Display, Utf16StringBuilder, Utf16View, concatenate, concatenate_short_ascii_strings, has_fly_string_storage,
    has_short_ascii_storage, to_utf16_fly_string, utf16_string_external_memory_size,
};

define_cell!(PrimitiveString, PrimitiveString, external_memory_size: external_memory_size);
define_cell!(RopeString, PrimitiveString, extends: [PrimitiveString]);
define_cell!(Substring, PrimitiveString, extends: [PrimitiveString]);
define_cell!(InlineString, PrimitiveString, extends: [PrimitiveString]);

// PrimitiveString::external_memory_size(): the storage of the string once it has one.
impl ExternalMemorySize for PrimitiveString {
    fn external_memory_size(&self) -> usize {
        self.resolved_utf16_string()
            .map_or(0, utf16_string_external_memory_size)
    }
}

// SAFETY: A string's own data holds no cells. The deferred kinds trace the strings they are made of.
unsafe impl Trace for PrimitiveString {
    fn trace(&self, _: &mut Visitor) {}
}

#[repr(C)]
#[derive(Trace)]
pub struct RopeString {
    base: PrimitiveString,
    lhs: NullableMember<PrimitiveString>,
    rhs: NullableMember<PrimitiveString>,
}

const _: () = assert!(size_of::<RopeString>() == 32);

/// Where a rope string keeps its two halves, for JIT code that creates rope strings itself.
pub const ROPE_STRING_LHS_OFFSET: usize = core::mem::offset_of!(RopeString, lhs);
pub const ROPE_STRING_RHS_OFFSET: usize = core::mem::offset_of!(RopeString, rhs);

/// Concatenations of two non-empty strings with at least this many code units together are rope strings: anything
/// shorter may be a short ASCII string instead.
pub const ROPE_STRING_MIN_LENGTH: u32 = crate::utf16::MAX_SHORT_STRING_BYTE_COUNT as u32 + 1;

#[repr(C)]
#[derive(Trace)]
pub struct Substring {
    base: PrimitiveString,
    source_string: NullableMember<PrimitiveString>,
    /// Strings are shorter than 2^32 code units, like their lengths.
    code_unit_offset: u32,
}

const _: () = assert!(size_of::<Substring>() == 32);

// SAFETY: The characters hold no cells.
unsafe impl Trace for InlineString {
    fn trace<'c>(&'c self, visitor: &mut Visitor<'c>) {
        self.base.trace(visitor);
    }
}

/// OPTIMIZATION: Copies the at most INLINE_STRING_CAPACITY bytes of `source` to the start of `destination` with two
///               overlapping moves of a fixed size, which is cheaper than a call to memcpy for so few bytes.
#[inline(always)]
fn copy_few_bytes(destination: &mut [u8], source: &[u8]) {
    #[inline(always)]
    fn copy<const N: usize>(destination: &mut [u8], source: &[u8], offset: usize) {
        let bytes: [u8; N] = source[offset..offset + N].try_into().expect("the source has the bytes");
        destination[offset..offset + N].copy_from_slice(&bytes);
    }
    let length = source.len();
    assert!(length <= INLINE_STRING_CAPACITY && length <= destination.len());
    match length {
        0 => {}
        1..=3 => {
            destination[0] = source[0];
            destination[length / 2] = source[length / 2];
            destination[length - 1] = source[length - 1];
        }
        4..=7 => {
            copy::<4>(destination, source, 0);
            copy::<4>(destination, source, length - 4);
        }
        8..=16 => {
            copy::<8>(destination, source, 0);
            copy::<8>(destination, source, length - 8);
        }
        _ => {
            copy::<16>(destination, source, 0);
            copy::<16>(destination, source, length - 16);
        }
    }
}

/// Mirrors AK::u64_hash, the MurmurHash3 64-bit finalizer.
pub(crate) fn u64_hash(mut key: u64) -> u32 {
    key ^= key >> 33;
    key = key.wrapping_mul(0xff51_afd7_ed55_8ccd);
    key ^= key >> 33;
    key = key.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    key ^= key >> 33;
    key as u32
}

fn is_ascii(code_unit: u16) -> bool {
    code_unit < 0x80
}

/// The most ASCII characters of a string that the VM remembers the fly string of by its characters, see
/// Vm::characters_to_atom_cache().
pub const KEY_STRING_MAX_LENGTH: usize = INLINE_STRING_CAPACITY;

/// How deep the ropes in a rope that becomes a property key are remembered as concatenations: enough for the ropes
/// that a template literal with a few substitutions makes on the way to its string.
const REMEMBERED_KEY_CONCATENATION_DEPTH: usize = 3;

impl PrimitiveString {
    fn fly_string_cache_hash(string: &Utf16FlyString) -> usize {
        u64_hash(string.raw_identity() as u64) as usize
    }

    fn short_flat_string(&self) -> Option<&Utf16String> {
        if self.deferred_kind() != DeferredKind::None {
            return None;
        }

        let string = self.resolved_utf16_string()?;
        has_short_ascii_storage(string).then_some(string)
    }

    fn try_create_short_flat_concatenated_string(
        vm: &Vm,
        lhs: &PrimitiveString,
        rhs: &PrimitiveString,
    ) -> Option<Gc<PrimitiveString>> {
        let string = concatenate_short_ascii_strings(lhs.short_flat_string()?, rhs.short_flat_string()?)?;
        Some(Self::create(vm, string))
    }

    pub fn create(vm: &Vm, string: Utf16String) -> Gc<PrimitiveString> {
        let view = Utf16View::of_string(&string);
        if view.is_empty() {
            return vm.empty_string();
        }

        if view.length_in_code_units() == 1 {
            let code_unit = view.code_unit_at(0);
            if is_ascii(code_unit) {
                return vm.single_ascii_character_string(code_unit as u8);
            }
        }

        if has_short_ascii_storage(&string) {
            return Self::create_from_non_trivial_fly_string(vm, &to_utf16_fly_string(&string));
        }

        Self::allocate_resolved(vm.heap(), string)
    }

    /// Creates a string of ASCII characters.
    pub fn create_from_ascii(vm: &Vm, characters: &[u8]) -> Gc<PrimitiveString> {
        debug_assert!(characters.is_ascii());
        if characters.len() < size_of::<usize>() || characters.len() > INLINE_STRING_CAPACITY {
            return Self::create(vm, Utf16String::from_ascii(characters));
        }
        let mut inline_characters = [0; INLINE_STRING_CAPACITY];
        copy_few_bytes(&mut inline_characters, characters);
        Self::create_from_inline_characters(vm, inline_characters, characters.len())
    }

    /// Creates a string of the first `length` of `characters`, which are ASCII.
    #[inline]
    pub(crate) fn create_from_inline_characters(
        vm: &Vm,
        characters: [u8; INLINE_STRING_CAPACITY],
        length: usize,
    ) -> Gc<PrimitiveString> {
        if length < size_of::<usize>() {
            return Self::create(vm, Utf16String::from_ascii(&characters[..length]));
        }
        vm.heap().allocate(|_| InlineString::new(characters, length)).upcast()
    }

    pub fn create_from_utf16_view(vm: &Vm, string: Utf16View<'_>) -> Gc<PrimitiveString> {
        Self::create(vm, string.to_utf16_string())
    }

    pub fn create_from_utf8(vm: &Vm, string: &str) -> Gc<PrimitiveString> {
        Self::create(vm, Utf16String::from_utf8(string))
    }

    pub fn create_from_fly_string(vm: &Vm, string: &Utf16FlyString) -> Gc<PrimitiveString> {
        let view = Utf16View::of_fly_string(string);
        if view.is_empty() {
            return vm.empty_string();
        }

        if view.length_in_code_units() == 1 {
            let code_unit = view.code_unit_at(0);
            if is_ascii(code_unit) {
                return vm.single_ascii_character_string(code_unit as u8);
            }
        }

        Self::create_from_non_trivial_fly_string(vm, string)
    }

    #[inline]
    fn create_from_non_trivial_fly_string(vm: &Vm, string: &Utf16FlyString) -> Gc<PrimitiveString> {
        let string_cache = vm.fly_string_cache();
        let cache_slot = &string_cache[Self::fly_string_cache_hash(string) & (string_cache.len() - 1)];
        if let Some(cached_string) = cache_slot.get()
            && cached_string
                .resolved_utf16_string()
                .is_some_and(|cached| cached.raw_identity() == string.raw_identity())
        {
            return cached_string;
        }
        Self::create_from_non_trivial_fly_string_slow(vm, string, cache_slot)
    }

    #[cold]
    #[inline(never)]
    fn create_from_non_trivial_fly_string_slow(
        vm: &Vm,
        string: &Utf16FlyString,
        cache_slot: &Cell<Option<Gc<PrimitiveString>>>,
    ) -> Gc<PrimitiveString> {
        // Prefer the interned string, so that comparisons with constants are pointer comparisons.
        let interned_string = vm.interned_strings().borrow().get(&string.raw_identity()).copied();
        if let Some(interned_string) = interned_string {
            cache_slot.set(Some(interned_string));
            return interned_string;
        }

        let new_string = Self::allocate_resolved(vm.heap(), Utf16String::from(string));
        cache_slot.set(Some(new_string));
        new_string
    }

    /// The interned string with these contents, see is_interned().
    pub fn create_interned(vm: &Vm, string: &Utf16FlyString) -> Gc<PrimitiveString> {
        let view = Utf16View::of_fly_string(string);
        if view.is_empty() {
            return vm.empty_string();
        }

        if view.length_in_code_units() == 1 {
            let code_unit = view.code_unit_at(0);
            if is_ascii(code_unit) {
                return vm.single_ascii_character_string(code_unit as u8);
            }
        }

        let string_cache = vm.fly_string_cache();
        let cache_slot = &string_cache[Self::fly_string_cache_hash(string) & (string_cache.len() - 1)];

        let interned_string = vm.interned_strings().borrow().get(&string.raw_identity()).copied();
        if let Some(interned_string) = interned_string {
            cache_slot.set(Some(interned_string));
            return interned_string;
        }

        // NB: There is no interned string with these contents yet, so a cached one can become it.
        let interned_string = match cache_slot.get() {
            Some(cached_string)
                if cached_string
                    .resolved_utf16_string()
                    .is_some_and(|cached| cached.raw_identity() == string.raw_identity()) =>
            {
                cached_string
            }
            _ => Self::allocate_resolved(vm.heap(), Utf16String::from(string)),
        };
        interned_string.set_interned();
        vm.interned_strings()
            .borrow_mut()
            .insert(string.raw_identity(), interned_string);
        cache_slot.set(Some(interned_string));
        interned_string
    }

    pub fn create_from_unsigned_integer(vm: &Vm, number: u64) -> Gc<PrimitiveString> {
        let numeric_string_cache = vm.numeric_string_cache();
        if number < numeric_string_cache.len() as u64 {
            let cache_slot = &numeric_string_cache[number as usize];
            if cache_slot.get().is_none() {
                let string = Utf16FlyString::from_utf8(DecimalDigits::new(number).as_str());
                cache_slot.set(Some(Self::create_from_fly_string(vm, &string)));
            }
            return cache_slot.get().expect("the numeric string was just cached");
        }

        let large_cache = vm.large_numeric_string_cache();
        let cache_entry = &large_cache[(number & (large_cache.len() as u64 - 1)) as usize];
        if cache_entry.string.get().is_none() || cache_entry.number.get() != number {
            cache_entry.number.set(number);
            let string = Utf16FlyString::from_utf8(DecimalDigits::new(number).as_str());
            cache_entry.string.set(Some(Self::create_from_fly_string(vm, &string)));
        }
        cache_entry.string.get().expect("the numeric string was just cached")
    }

    fn try_create_inline_concatenated_string(
        vm: &Vm,
        lhs: &PrimitiveString,
        rhs: &PrimitiveString,
    ) -> Option<Gc<PrimitiveString>> {
        let length = lhs.length_in_utf16_code_units() + rhs.length_in_utf16_code_units();
        if length > INLINE_STRING_CAPACITY {
            return None;
        }
        let (Some(lhs_characters), Some(rhs_characters)) = (
            lhs.inline_concat_ascii_characters(),
            rhs.inline_concat_ascii_characters(),
        ) else {
            return None;
        };
        let mut characters = [0; INLINE_STRING_CAPACITY];
        copy_few_bytes(&mut characters, lhs_characters);
        copy_few_bytes(&mut characters[lhs_characters.len()..], rhs_characters);
        Some(Self::create_from_inline_characters(vm, characters, length))
    }

    pub fn create_from_concatenation(
        vm: &Vm,
        lhs: Gc<PrimitiveString>,
        rhs: Gc<PrimitiveString>,
    ) -> ThrowCompletionOr<Gc<PrimitiveString>> {
        if rhs.length_in_utf16_code_units() >= u32::MAX as usize - lhs.length_in_utf16_code_units() {
            return vm.throw_completion(ErrorKind::RangeError, ErrorType::InvalidLength, &[&"string"]);
        }

        // We're here to concatenate two strings into a new rope string. However, if any of them are empty, no rope is required.
        let lhs_empty = lhs.is_empty();
        let rhs_empty = rhs.is_empty();

        if lhs_empty && rhs_empty {
            return Ok(vm.empty_string());
        }

        if lhs_empty {
            return Ok(rhs);
        }

        if rhs_empty {
            return Ok(lhs);
        }

        if let Some(short_flat_string) = Self::try_create_short_flat_concatenated_string(vm, &lhs, &rhs) {
            return Ok(short_flat_string);
        }

        // OPTIMIZATION: Copying a few ASCII characters is cheaper than making a rope and resolving it later.
        if let Some(inline_string) = Self::try_create_inline_concatenated_string(vm, &lhs, &rhs) {
            return Ok(inline_string);
        }

        Ok(Self::create_rope(vm, lhs, rhs))
    }

    /// The rope string of the non-empty strings `lhs` and `rhs`, whose lengths add up to less than `u32::MAX`.
    pub(crate) fn create_rope(vm: &Vm, lhs: Gc<PrimitiveString>, rhs: Gc<PrimitiveString>) -> Gc<PrimitiveString> {
        vm.heap().allocate(|_| RopeString::new(lhs, rhs)).upcast()
    }

    pub fn create_from_substring(
        vm: &Vm,
        string: Gc<PrimitiveString>,
        code_unit_offset: usize,
        code_unit_length: usize,
    ) -> Gc<PrimitiveString> {
        let string_length = string.length_in_utf16_code_units();
        assert!(code_unit_offset <= string_length);
        assert!(code_unit_length <= string_length - code_unit_offset);

        if code_unit_length == 0 {
            return vm.empty_string();
        }

        if code_unit_offset == 0 && code_unit_length == string_length {
            return string;
        }

        if code_unit_length == 1 {
            let code_unit = string.utf16_string_view().code_unit_at(code_unit_offset);
            if is_ascii(code_unit) {
                return vm.single_ascii_character_string(code_unit as u8);
            }
        }

        // OPTIMIZATION: A few ASCII characters are copied rather than kept in their source, which a substring would keep
        //               alive and copy out of when resolved. Dynamic 2..=7 ASCII substrings allocate a short
        //               Utf16String directly without polling `fly_string_cache` / `interned_strings`.
        if code_unit_length <= INLINE_STRING_CAPACITY
            && string.deferred_kind() != DeferredKind::Rope
            && let Utf16View::Ascii(characters) = string.utf16_string_view()
        {
            let slice = &characters[code_unit_offset..code_unit_offset + code_unit_length];
            if code_unit_length < size_of::<usize>() {
                return Self::allocate_resolved(vm.heap(), Utf16String::from_ascii(slice));
            }
            let mut copied_characters = [0; INLINE_STRING_CAPACITY];
            copy_few_bytes(&mut copied_characters, slice);
            return Self::create_from_inline_characters(vm, copied_characters, code_unit_length);
        }

        if string.deferred_kind() == DeferredKind::Substring {
            let substring = string.as_substring();
            return Self::create_from_substring(
                vm,
                substring.source_string(),
                substring.code_unit_offset() + code_unit_offset,
                code_unit_length,
            );
        }

        vm.heap()
            .allocate(|_| Substring::new(string, code_unit_offset, code_unit_length))
            .upcast()
    }

    fn new_deferred(class: &'static Class, deferred_kind: DeferredKind, length_in_utf16_code_units: usize) -> Self {
        assert!(length_in_utf16_code_units < u32::MAX as usize);
        Self {
            header: CellHeader::for_class(class),
            deferred_kind_and_flags: Cell::new(deferred_kind as u8),
            length_in_utf16_code_units: Cell::new(length_in_utf16_code_units as u32),
            utf16_string: Utf16StringSlot(UnsafeCell::new(None)),
        }
    }

    pub(crate) fn allocate_resolved(heap: &crate::gc::heap::Heap, string: Utf16String) -> Gc<PrimitiveString> {
        let needs_destruction = !has_short_ascii_storage(&string);
        let cell = heap.allocate(|_| Self::new(string));
        if needs_destruction {
            crate::gc::heap::mark_cell_needs_destruction(&*cell);
        }
        cell
    }

    fn new(string: Utf16String) -> Self {
        let length_in_utf16_code_units = Utf16View::of_string(&string).length_in_code_units() as u32;
        Self {
            header: CellHeader::for_class(Self::CLASS),
            deferred_kind_and_flags: Cell::new(DeferredKind::None as u8),
            length_in_utf16_code_units: Cell::new(length_in_utf16_code_units),
            utf16_string: Utf16StringSlot(UnsafeCell::new(Some(string))),
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.length_in_utf16_code_units.get() == 0
    }

    pub fn utf16_string(&self) -> Utf16String {
        self.utf16_string_in_place().clone()
    }

    /// The string's own UTF-16 string, resolving a deferred string first. It stays where it is, unchanged, for as long
    /// as the string lives, since a resolved string never changes.
    pub fn utf16_string_in_place(&self) -> &Utf16String {
        self.resolve_if_needed();

        self.resolved_utf16_string()
            .expect("a resolved string has its UTF-16 string")
    }

    pub fn property_key(&self, vm: &Vm) -> PropertyKey {
        // OPTIMIZATION: A string that is not resolved yet resolves into the fly string of its key, so that every later
        //               key of it is its own storage. The keyed access caches of the JIT tell keys apart by that storage.
        if self.deferred_kind() != DeferredKind::None {
            return PropertyKey::from(self.resolve_into_fly_string(vm));
        }
        let string = self
            .resolved_utf16_string()
            .expect("a resolved string has its UTF-16 string");
        if has_fly_string_storage(string) {
            return PropertyKey::from(to_utf16_fly_string(string));
        }

        let this = core::ptr::from_ref(self);
        let mut string_to_atom_cache = vm.string_to_atom_cache().borrow_mut();
        let index = (u64_hash(this.addr() as u64) as usize) & (string_to_atom_cache.len() - 1);
        let entry = &mut string_to_atom_cache[index];
        if entry.string.is_some_and(|cached| core::ptr::eq(cached.as_ptr(), this)) {
            return PropertyKey::from(entry.atom.clone().expect("a cached string has its atom"));
        }

        let fly_string = to_utf16_fly_string(string);
        // NB: A string whose own storage became the fly string is its own key from now on.
        if has_fly_string_storage(string) {
            return PropertyKey::from(fly_string);
        }
        *entry = StringToAtomCacheEntry {
            string: Some(Gc::from_ref(self)),
            atom: Some(fly_string.clone()),
        };
        PropertyKey::from(fly_string)
    }

    #[inline]
    pub fn has_utf16_string(&self) -> bool {
        self.resolved_utf16_string().is_some()
    }

    #[inline]
    pub fn length_in_utf16_code_units(&self) -> usize {
        self.length_in_utf16_code_units.get() as usize
    }

    pub fn code_unit_at(&self, index: usize) -> u16 {
        self.utf16_string_view().code_unit_at(index)
    }

    /// Converts to UTF-8, replacing unpaired surrogates with U+FFFD.
    pub fn to_utf8(&self) -> String {
        self.utf16_string_view().to_utf8()
    }

    pub fn get(&self, vm: &Vm, property_key: &PropertyKey) -> ThrowCompletionOr<Option<Value>> {
        if property_key.is_symbol() {
            return Ok(None);
        }

        if property_key.is_string() && property_key.as_string() == vm.names.length.as_string() {
            return Ok(Some(Value::from_f64(self.length_in_utf16_code_units() as f64)));
        }

        // CanonicalNumericIndexString in CanonicalIndexMode::IgnoreNumericRoundtrip only treats number keys as indices.
        if !property_key.is_number() {
            return Ok(None);
        }
        let index = property_key.as_number() as usize;

        let string = self.utf16_string_view();
        if string.length_in_code_units() <= index {
            return Ok(None);
        }

        let this = Gc::from_ref(self);
        Ok(Some(Value::from_string(Self::create_from_substring(
            vm, this, index, 1,
        ))))
    }

    /// A view of the string's code units. A substring that is not resolved yet is viewed in the string it was taken
    /// from, so the view must not be held across anything that can collect garbage.
    #[inline]
    pub fn utf16_string_view(&self) -> Utf16View<'_> {
        if let Some(string) = self.resolved_utf16_string() {
            return Utf16View::of_string(string);
        }
        if self.deferred_kind() == DeferredKind::Inline {
            return Utf16View::Ascii(self.as_inline_string().characters());
        }
        self.utf16_string_view_slow()
    }

    #[cold]
    #[inline(never)]
    fn utf16_string_view_slow(&self) -> Utf16View<'_> {
        if self.deferred_kind() == DeferredKind::Substring {
            let substring = self.as_substring();
            let source_string = substring.source_string();
            // SAFETY: This substring keeps its source alive until it resolves, and resolving cannot collect
            // garbage, so the source outlives every view a caller may hold without collecting.
            let source_string = unsafe { source_string.as_non_null().as_ref() };
            return source_string
                .utf16_string_view()
                .substring_view(substring.code_unit_offset(), self.length_in_utf16_code_units());
        }
        self.resolve_if_needed();
        Utf16View::of_string(
            self.resolved_utf16_string()
                .expect("a resolved string has its UTF-16 string"),
        )
    }

    /// A view of the string's own code units, resolving a rope or a substring first. Unlike utf16_string_view(), the
    /// view stays valid for as long as the string lives, since a resolved string never changes.
    #[inline]
    pub fn resolved_utf16_string_view(&self) -> Utf16View<'_> {
        if self.deferred_kind() == DeferredKind::Inline {
            return Utf16View::Ascii(self.as_inline_string().characters());
        }
        self.resolve_if_needed();
        Utf16View::of_string(
            self.resolved_utf16_string()
                .expect("a resolved string has its UTF-16 string"),
        )
    }

    #[inline]
    pub(crate) fn resolved_utf16_string(&self) -> Option<&Utf16String> {
        // SAFETY: The slot is only written while it is empty, so a string read out of it is never replaced.
        unsafe { (*self.utf16_string.0.get()).as_ref() }
    }

    fn set_resolved_utf16_string(&self, string: Utf16String) {
        assert!(!self.has_utf16_string());
        let needs_destruction = !has_short_ascii_storage(&string);
        // SAFETY: The slot is empty, so nothing borrows the string it holds.
        unsafe { *self.utf16_string.0.get() = Some(string) };
        if needs_destruction {
            crate::gc::heap::mark_cell_needs_destruction(self);
        }
    }

    #[inline]
    fn resolve_if_needed(&self) {
        if self.deferred_kind() != DeferredKind::None {
            self.resolve();
        }
    }

    /// Returns AK's deterministic 32-bit string hash, matching `AK::Utf16View::hash()` across every
    /// `PrimitiveString` representation (resolved, inline, substring, and unresolved rope).
    #[inline]
    pub fn cached_hash32(&self) -> u32 {
        if let Some(resolved) = self.resolved_utf16_string() {
            return resolved.cached_hash32();
        }
        match self.deferred_kind() {
            DeferredKind::Inline => ak::ak_string_hash_bytes(self.as_inline_string().characters()),
            DeferredKind::Substring => match self.utf16_string_view() {
                Utf16View::Ascii(bytes) | Utf16View::Latin1(bytes) => ak::ak_string_hash_bytes(bytes),
                Utf16View::Utf16(units) => ak::ak_string_hash_u16(units),
            },
            DeferredKind::Rope => self.utf16_string_in_place().cached_hash32(),
            DeferredKind::None => unreachable!("a non-deferred string has its resolved Utf16String"),
        }
    }

    #[inline(never)]
    fn resolve(&self) {
        match self.deferred_kind() {
            DeferredKind::None => {}
            DeferredKind::Rope => self.as_rope_string().resolve(),
            DeferredKind::Substring => self.as_substring().resolve(),
            DeferredKind::Inline => self.as_inline_string().resolve(),
        }
    }

    /// Resolves a deferred string into the fly string of its contents rather than into storage of its own, and
    /// returns that fly string.
    #[inline(never)]
    fn resolve_into_fly_string(&self, vm: &Vm) -> Utf16FlyString {
        if self.deferred_kind() == DeferredKind::Rope {
            self.as_rope_string()
                .remember_key_concatenations(vm, REMEMBERED_KEY_CONCATENATION_DEPTH);
        }
        // NB: Only the pieces of a rope have to be put together to look at its characters.
        let mut rope_characters = [0; KEY_STRING_MAX_LENGTH];
        let length = self.length_in_utf16_code_units();
        let few_ascii_characters = if length > KEY_STRING_MAX_LENGTH {
            None
        } else if self.deferred_kind() == DeferredKind::Rope {
            self.append_ascii_characters(&mut rope_characters, &mut 0)
                .then(|| &rope_characters[..length])
        } else {
            match self.utf16_string_view() {
                Utf16View::Ascii(characters) => Some(characters),
                Utf16View::Latin1(_) | Utf16View::Utf16(_) => None,
            }
        };
        let fly_string = match few_ascii_characters {
            Some(characters) => Self::fly_string_of_few_ascii_characters(vm, characters),
            None => match self.deferred_kind() {
                DeferredKind::None => unreachable!("only deferred strings are resolved"),
                DeferredKind::Rope => to_utf16_fly_string(&self.as_rope_string().concatenation()),
                DeferredKind::Substring => to_utf16_fly_string(&self.utf16_string_view().to_utf16_string()),
                DeferredKind::Inline => self.utf16_string_view().to_utf16_fly_string(),
            },
        };
        let string = Utf16String::from(&fly_string);
        match self.deferred_kind() {
            DeferredKind::None => unreachable!("only deferred strings are resolved"),
            DeferredKind::Rope => self.as_rope_string().set_resolved_utf16_string(string),
            DeferredKind::Substring => self.as_substring().set_resolved_utf16_string(string),
            DeferredKind::Inline => self.as_inline_string().set_resolved_utf16_string(string),
        }
        fly_string
    }

    /// Copies the characters of this string of at most KEY_STRING_MAX_LENGTH code units into `characters` from
    /// `offset` on, and moves `offset` past them. Returns false, with some of them copied, if the string or a piece of
    /// it is not kept as ASCII.
    fn append_ascii_characters(&self, characters: &mut [u8; KEY_STRING_MAX_LENGTH], offset: &mut usize) -> bool {
        if self.deferred_kind() == DeferredKind::Rope {
            // NB: The halves of a rope are not empty, so a rope this short is not deep either.
            let rope_string = self.as_rope_string();
            return rope_string.lhs().append_ascii_characters(characters, offset)
                && rope_string.rhs().append_ascii_characters(characters, offset);
        }
        let Utf16View::Ascii(own_characters) = self.utf16_string_view() else {
            return false;
        };
        copy_few_bytes(&mut characters[*offset..], own_characters);
        *offset += own_characters.len();
        true
    }

    /// The fly string of the at most KEY_STRING_MAX_LENGTH ASCII `characters`.
    ///
    /// OPTIMIZATION: Programs put the same few keys together again and again, like "on" + type, and each time the key
    ///               is a new string. The VM remembers the fly strings of such keys by their characters, so finding
    ///               one again takes no storage for the characters and no lookup in AK's fly string table.
    fn fly_string_of_few_ascii_characters(vm: &Vm, characters: &[u8]) -> Utf16FlyString {
        let hash = foldhash::fast::FixedState::default().hash_one(characters);
        let index = hash as usize & (CHARACTERS_TO_ATOM_CACHE_SIZE - 1);
        let missed_before = {
            let mut cache = vm.characters_to_atom_cache().borrow_mut();
            let entry = &mut cache[index];
            if let Some(fly_string) = &entry.fly_string
                && matches!(fly_string.as_units(), Utf16StringUnits::Ascii(remembered) if remembered == characters)
            {
                entry.missed_hash = 0;
                return fly_string.clone();
            }
            core::mem::replace(&mut entry.missed_hash, hash) == hash
        };
        // NB: The few characters are looked up in AK's fly string table before they are copied into storage.
        let fly_string = Utf16View::Ascii(characters).to_utf16_fly_string();
        // NB: Keys that are only used once leave the entry to the key that is used again and again.
        if missed_before {
            vm.characters_to_atom_cache().borrow_mut()[index].fly_string = Some(fly_string.clone());
        }
        fly_string
    }

    /// The characters of a string that is inline or resolved and ASCII.
    #[inline(always)]
    fn flat_ascii_characters(&self) -> Option<&[u8]> {
        match self.deferred_kind() {
            DeferredKind::Inline => Some(self.as_inline_string().characters()),
            DeferredKind::None => match Utf16View::of_string(self.resolved_utf16_string()?) {
                Utf16View::Ascii(characters) => Some(characters),
                Utf16View::Latin1(_) | Utf16View::Utf16(_) => None,
            },
            DeferredKind::Rope | DeferredKind::Substring => None,
        }
    }

    /// The characters of a string that is inline, resolved ASCII, or a substring of one.
    #[inline(always)]
    fn inline_concat_ascii_characters(&self) -> Option<&[u8]> {
        match self.deferred_kind() {
            DeferredKind::Inline | DeferredKind::None => self.flat_ascii_characters(),
            DeferredKind::Substring => {
                let substring = self.as_substring();
                // SAFETY: `substring` traces its `source_string`, keeping it alive while `&self` is borrowed.
                let source_string = unsafe { substring.source_string().as_non_null().as_ref() };
                let source_chars = source_string.flat_ascii_characters()?;
                let offset = substring.code_unit_offset();
                source_chars.get(offset..offset + self.length_in_utf16_code_units())
            }
            DeferredKind::Rope => None,
        }
    }

    #[inline]
    fn as_inline_string(&self) -> &InlineString {
        debug_assert!(self.header_class().is_subclass_of(InlineString::CLASS));
        // SAFETY: Only InlineString creates strings that are deferred as inline strings, and it starts with its
        //         PrimitiveString.
        unsafe { &*core::ptr::from_ref(self).cast::<InlineString>() }
    }

    #[inline]
    fn as_rope_string(&self) -> &RopeString {
        debug_assert!(self.header_class().is_subclass_of(RopeString::CLASS));
        // SAFETY: Only RopeString creates strings that are deferred as ropes, and it starts with its PrimitiveString.
        unsafe { &*core::ptr::from_ref(self).cast::<RopeString>() }
    }

    #[inline]
    fn as_substring(&self) -> &Substring {
        debug_assert!(self.header_class().is_subclass_of(Substring::CLASS));
        // SAFETY: Only Substring creates strings that are deferred as substrings, and it starts with its
        // PrimitiveString.
        unsafe { &*core::ptr::from_ref(self).cast::<Substring>() }
    }

    #[inline]
    fn header_class(&self) -> &'static Class {
        self.header.class()
    }

    #[inline]
    pub fn deferred_kind(&self) -> DeferredKind {
        match self.deferred_kind_and_flags.get() & DEFERRED_KIND_MASK {
            0 => DeferredKind::None,
            1 => DeferredKind::Rope,
            2 => DeferredKind::Substring,
            3 => DeferredKind::Inline,
            _ => unreachable!("a string has a valid deferred kind"),
        }
    }

    fn set_deferred_kind(&self, deferred_kind: DeferredKind) {
        let flags = self.deferred_kind_and_flags.get() & !DEFERRED_KIND_MASK;
        self.deferred_kind_and_flags.set(flags | deferred_kind as u8);
    }

    /// An interned string is the only interned PrimitiveString with its contents, so two interned strings are equal if
    /// and only if they are the same string. The string constants of executables and the strings typeof produces are
    /// interned; create_from_fly_string() returns the interned string if there is one.
    #[inline]
    pub fn is_interned(&self) -> bool {
        self.deferred_kind_and_flags.get() & INTERNED_FLAG != 0
    }

    pub(crate) fn set_interned(&self) {
        assert!(self.deferred_kind() == DeferredKind::None);
        self.deferred_kind_and_flags
            .set(self.deferred_kind_and_flags.get() | INTERNED_FLAG);
    }
}

impl PartialEq for PrimitiveString {
    fn eq(&self, other: &Self) -> bool {
        if core::ptr::eq(self, other) {
            return true;
        }
        if self.is_interned() && other.is_interned() {
            return false;
        }
        if self.length_in_utf16_code_units() != other.length_in_utf16_code_units() {
            return false;
        }
        if let (Some(string), Some(other_string)) = (self.resolved_utf16_string(), other.resolved_utf16_string()) {
            return string == other_string;
        }
        self.utf16_string_view() == other.utf16_string_view()
    }
}

impl Eq for PrimitiveString {}

impl Utf16Display for Gc<PrimitiveString> {
    fn fmt_utf16(&self, builder: &mut Utf16StringBuilder) {
        builder.append(self.utf16_string_view());
    }
}

impl RopeString {
    fn new(lhs: Gc<PrimitiveString>, rhs: Gc<PrimitiveString>) -> Self {
        Self {
            base: PrimitiveString::new_deferred(
                Self::CLASS,
                DeferredKind::Rope,
                lhs.length_in_utf16_code_units() + rhs.length_in_utf16_code_units(),
            ),
            lhs: NullableMember::new(Some(lhs)),
            rhs: NullableMember::new(Some(rhs)),
        }
    }

    fn lhs(&self) -> Gc<PrimitiveString> {
        self.lhs.get().expect("an unresolved rope has both sides")
    }

    fn rhs(&self) -> Gc<PrimitiveString> {
        self.rhs.get().expect("an unresolved rope has both sides")
    }

    fn resolve(&self) {
        self.set_resolved_utf16_string(self.concatenation());
    }

    fn concatenation(&self) -> Utf16String {
        let string = self.concatenate_pieces();
        debug_assert_eq!(
            Utf16View::of_string(&string).length_in_code_units(),
            self.base.length_in_utf16_code_units()
        );
        string
    }

    fn set_resolved_utf16_string(&self, string: Utf16String) {
        self.base.set_resolved_utf16_string(string);
        self.base.set_deferred_kind(DeferredKind::None);
        self.lhs.set(None);
        self.rhs.set(None);
    }

    /// Remembers this rope, which is about to become a property key, as the concatenation of its halves, and the
    /// ropes among its halves as the concatenations of theirs, `depth` ropes deep.
    ///
    /// OPTIMIZATION: Programs put the same key together for every access, like "on" + type, and each time the key is
    ///               a new rope that has to be resolved. JIT code looks up the two strings of a concatenation that is
    ///               a key in the VM's cache of these concatenations, and takes the string that was the key before,
    ///               which the caches of keyed accesses know by now.
    fn remember_key_concatenations(&self, vm: &Vm, depth: usize) {
        let (lhs, rhs) = (self.lhs(), self.rhs());
        vm.remember_key_concatenation(lhs, rhs, Gc::from_ref(&self.base));
        if depth == 0 {
            return;
        }
        for half in [lhs, rhs] {
            if half.deferred_kind() == DeferredKind::Rope {
                half.as_rope_string().remember_key_concatenations(vm, depth - 1);
            }
        }
    }

    /// Flattens a short rope whose non-empty leaves are all ASCII or Latin-1 onto stack storage, returning `None` if
    /// the rope exceeds the stack budget, has non-Latin-1 code units, or is not shorter than a machine word.
    fn try_concatenate_short_ascii_or_latin1(&self, total_len: usize) -> Option<Utf16String> {
        if total_len >= size_of::<usize>() {
            return None;
        }
        let mut buffer = [0u8; 8];
        let mut cursor = 0usize;
        let mut is_ascii = true;
        let mut stack: [*const PrimitiveString; 16] = [core::ptr::null(); 16];
        let mut stack_len = 0usize;
        let mut current: *const PrimitiveString = &raw const self.base;

        loop {
            // SAFETY: Every pointer on the stack comes from a traced cell inside this rope tree.
            let node = unsafe { &*current };
            if node.deferred_kind() == DeferredKind::Rope {
                let rope = node.as_rope_string();
                let lhs = rope.lhs();
                let rhs = rope.rhs();
                if lhs.is_empty() {
                    if !rhs.is_empty() {
                        current = rhs.as_non_null().as_ptr();
                        continue;
                    }
                } else {
                    if !rhs.is_empty() {
                        if stack_len == stack.len() {
                            return None;
                        }
                        stack[stack_len] = rhs.as_non_null().as_ptr();
                        stack_len += 1;
                    }
                    current = lhs.as_non_null().as_ptr();
                    continue;
                }
            } else if !node.is_empty() {
                match node.utf16_string_view() {
                    Utf16View::Ascii(bytes) => {
                        let end = cursor + bytes.len();
                        if end > total_len {
                            return None;
                        }
                        buffer[cursor..end].copy_from_slice(bytes);
                        cursor = end;
                    }
                    Utf16View::Latin1(bytes) => {
                        let end = cursor + bytes.len();
                        if end > total_len {
                            return None;
                        }
                        buffer[cursor..end].copy_from_slice(bytes);
                        cursor = end;
                        is_ascii = false;
                    }
                    Utf16View::Utf16(_) => return None,
                }
            }
            if stack_len == 0 {
                break;
            }
            stack_len -= 1;
            current = stack[stack_len];
        }

        if cursor != total_len {
            return None;
        }
        let slice = &buffer[..total_len];
        Some(if is_ascii {
            Utf16String::from_ascii(slice)
        } else {
            Utf16String::from_latin1(slice)
        })
    }

    fn concatenate_pieces(&self) -> Utf16String {
        // OPTIMIZATION: Flatten the rope in a single DFS pass directly into an uninitialized Latin-1/ASCII buffer
        //               of the already-known length, keeping up to 64 right-hand branches on the native stack
        //               (zero TLS/RefCell/Vec overhead for typical concatenations) and descending left branches
        //               directly. Widens to UTF-16 on the fly only if a UTF-16 leaf is encountered.
        #[inline(always)]
        unsafe fn copy_bytes_fast(dst: *mut u8, src: *const u8, len: usize) {
            // SAFETY: Caller guarantees non-overlapping valid ranges of `len` bytes.
            unsafe {
                if len <= 16 {
                    if len >= 8 {
                        core::ptr::copy_nonoverlapping(src, dst, 8);
                        core::ptr::copy_nonoverlapping(src.add(len - 8), dst.add(len - 8), 8);
                    } else if len >= 4 {
                        core::ptr::copy_nonoverlapping(src, dst, 4);
                        core::ptr::copy_nonoverlapping(src.add(len - 4), dst.add(len - 4), 4);
                    } else if len > 0 {
                        *dst = *src;
                        *dst.add(len >> 1) = *src.add(len >> 1);
                        *dst.add(len - 1) = *src.add(len - 1);
                    }
                } else {
                    core::ptr::copy_nonoverlapping(src, dst, len);
                }
            }
        }

        let total_len = self.base.length_in_utf16_code_units();
        let lhs_ptr = self.lhs().as_ptr();
        let rhs_ptr = self.rhs().as_ptr();

        // Fast path for a 2-piece rope (neither child is itself a Rope): avoid any stack buffer setup.
        // SAFETY: Flattening allocates no GC cells and triggers no GC, so both children stay live.
        let (lhs_ref, rhs_ref) = unsafe { (&*lhs_ptr, &*rhs_ptr) };
        if lhs_ref.deferred_kind() != DeferredKind::Rope && rhs_ref.deferred_kind() != DeferredKind::Rope {
            if total_len < size_of::<usize>() {
                if let Some(short) = self.try_concatenate_short_ascii_or_latin1(total_len) {
                    return short;
                }
                return concatenate(&[lhs_ref.utf16_string_view(), rhs_ref.utf16_string_view()]);
            }
            // Check for UTF-16 leaves before allocating a Latin-1 buffer so we never waste a Latin-1 allocation.
            let lhs_view = if lhs_ref.deferred_kind() == DeferredKind::Inline {
                Utf16View::Ascii(lhs_ref.as_inline_string().characters())
            } else {
                lhs_ref.utf16_string_view()
            };
            let rhs_view = if rhs_ref.deferred_kind() == DeferredKind::Inline {
                Utf16View::Ascii(rhs_ref.as_inline_string().characters())
            } else {
                rhs_ref.utf16_string_view()
            };
            if matches!(lhs_view, Utf16View::Utf16(_)) || matches!(rhs_view, Utf16View::Utf16(_)) {
                return concatenate(&[lhs_view, rhs_view]);
            }
            return Utf16String::try_from_latin1_with_uninit(total_len, |storage| {
                let dst = storage.as_mut_ptr().cast::<u8>();
                let mut offset = 0usize;
                let mut all_ascii = true;
                for view in [lhs_view, rhs_view] {
                    match view {
                        Utf16View::Ascii(bytes) => {
                            debug_assert!(bytes.len() <= total_len - offset);
                            // SAFETY: `dst + offset..dst + offset + bytes.len()` is inside `storage` and non-overlapping.
                            unsafe { copy_bytes_fast(dst.add(offset), bytes.as_ptr(), bytes.len()) };
                            offset += bytes.len();
                        }
                        Utf16View::Latin1(bytes) => {
                            if all_ascii && !bytes.is_ascii() {
                                all_ascii = false;
                            }
                            debug_assert!(bytes.len() <= total_len - offset);
                            // SAFETY: `dst + offset..dst + offset + bytes.len()` is inside `storage` and non-overlapping.
                            unsafe { copy_bytes_fast(dst.add(offset), bytes.as_ptr(), bytes.len()) };
                            offset += bytes.len();
                        }
                        Utf16View::Utf16(_) => unreachable!("UTF-16 leaves handled above"),
                    }
                }
                debug_assert_eq!(offset, total_len);
                Ok(all_ascii)
            });
        }

        if total_len < size_of::<usize>() {
            if let Some(short) = self.try_concatenate_short_ascii_or_latin1(total_len) {
                return short;
            }
            return self.concatenate_many_pieces();
        }

        const INLINE_STACK_CAP: usize = 128;
        let mut inline_stack = [core::mem::MaybeUninit::<*const PrimitiveString>::uninit(); INLINE_STACK_CAP];
        inline_stack[0].write(rhs_ptr);
        let mut inline_len = 1usize;
        let mut heap_stack: Vec<*const PrimitiveString> = Vec::new();

        macro_rules! push_node {
            ($ptr:expr) => {{
                let p: *const PrimitiveString = $ptr;
                if heap_stack.is_empty() && inline_len < INLINE_STACK_CAP {
                    inline_stack[inline_len].write(p);
                    inline_len += 1;
                } else {
                    if heap_stack.is_empty() {
                        heap_stack.reserve(INLINE_STACK_CAP * 2);
                        for slot in &inline_stack[..inline_len] {
                            // SAFETY: `inline_stack[..inline_len]` was initialized via `.write(...)`.
                            heap_stack.push(unsafe { slot.assume_init() });
                        }
                        inline_len = 0;
                    }
                    heap_stack.push(p);
                }
            }};
        }

        macro_rules! pop_node {
            () => {{
                if !heap_stack.is_empty() {
                    heap_stack.pop()
                } else if inline_len > 0 {
                    inline_len -= 1;
                    // SAFETY: `inline_stack[inline_len]` was initialized via `.write(...)`.
                    Some(unsafe { inline_stack[inline_len].assume_init() })
                } else {
                    None
                }
            }};
        }

        let mut next_node: Option<*const PrimitiveString> = Some(lhs_ptr);

        Utf16String::try_from_latin1_with_uninit(total_len, |storage| {
            let dst = storage.as_mut_ptr().cast::<u8>();
            let mut offset = 0usize;
            let mut all_ascii = true;

            while let Some(mut ptr) = next_node.take().or_else(|| pop_node!()) {
                // SAFETY: Flattening allocates no GC cells and triggers no GC, so every rope node pointer stays live.
                let mut current = unsafe { &*ptr };
                while current.deferred_kind() == DeferredKind::Rope {
                    let current_rope = current.as_rope_string();
                    push_node!(current_rope.rhs().as_ptr());
                    ptr = current_rope.lhs().as_ptr();
                    current = unsafe { &*ptr };
                }
                if current.deferred_kind() == DeferredKind::Inline {
                    let bytes = current.as_inline_string().characters();
                    debug_assert!(bytes.len() <= total_len - offset);
                    // SAFETY: `dst + offset..dst + offset + bytes.len()` is inside `storage` and non-overlapping.
                    unsafe { copy_bytes_fast(dst.add(offset), bytes.as_ptr(), bytes.len()) };
                    offset += bytes.len();
                    continue;
                }
                match current.utf16_string_view() {
                    Utf16View::Ascii(bytes) => {
                        debug_assert!(bytes.len() <= total_len - offset);
                        // SAFETY: `dst + offset..dst + offset + bytes.len()` is inside `storage` and non-overlapping.
                        unsafe { copy_bytes_fast(dst.add(offset), bytes.as_ptr(), bytes.len()) };
                        offset += bytes.len();
                    }
                    Utf16View::Latin1(bytes) => {
                        if all_ascii && !bytes.is_ascii() {
                            all_ascii = false;
                        }
                        debug_assert!(bytes.len() <= total_len - offset);
                        // SAFETY: `dst + offset..dst + offset + bytes.len()` is inside `storage` and non-overlapping.
                        unsafe { copy_bytes_fast(dst.add(offset), bytes.as_ptr(), bytes.len()) };
                        offset += bytes.len();
                    }
                    Utf16View::Utf16(units) => {
                        let mut utf16 = Vec::with_capacity(total_len);
                        // SAFETY: `dst..dst + offset` has already been initialized above.
                        let written = unsafe { ak::slice_from_raw_parts(dst.cast_const(), offset) };
                        utf16.extend(written.iter().map(|&b| u16::from(b)));
                        utf16.extend_from_slice(units);
                        while let Some(mut rem_ptr) = pop_node!() {
                            // SAFETY: Same live-pointer invariant as above.
                            let mut rem = unsafe { &*rem_ptr };
                            while rem.deferred_kind() == DeferredKind::Rope {
                                let rem_rope = rem.as_rope_string();
                                push_node!(rem_rope.rhs().as_ptr());
                                rem_ptr = rem_rope.lhs().as_ptr();
                                rem = unsafe { &*rem_ptr };
                            }
                            rem.utf16_string_view().append_to(&mut utf16);
                        }
                        return Err(Utf16String::from_utf16(&utf16));
                    }
                }
            }
            debug_assert_eq!(offset, total_len);
            Ok(all_ascii)
        })
    }

    #[cfg_attr(
        ladybird_gc_lints,
        expect(
            gc_container_on_stack,
            reason = "nothing here allocates a cell, and this rope keeps its pieces alive"
        )
    )]
    fn concatenate_many_pieces(&self) -> Utf16String {
        // Resolving rope pieces only allocates AK UTF-16 buffers and cannot trigger GC, so plain
        // vectors avoid GC root-list registration and capacity-2 growth churn.
        let mut pieces: Vec<Gc<PrimitiveString>> = Vec::with_capacity(32);

        // NOTE: We traverse the rope tree without using recursion, since we'd run out of
        //       stack space quickly when handling a long sequence of unresolved concatenations.
        // NB: The pieces are gathered from the last one to the first so left-heavy ropes (`a + b + c`) pop one at a time.
        let mut stack: Vec<Gc<PrimitiveString>> = Vec::with_capacity(32);
        stack.push(self.lhs());
        stack.push(self.rhs());
        while let Some(current) = stack.pop() {
            if current.deferred_kind() == DeferredKind::Rope {
                let current_rope_string = current.as_rope_string();
                stack.push(current_rope_string.lhs());
                stack.push(current_rope_string.rhs());
                continue;
            }

            pieces.push(current);
        }

        let views: Vec<Utf16View<'_>> = pieces.iter().rev().map(|piece| piece.utf16_string_view()).collect();
        concatenate(&views)
    }
}

impl Substring {
    fn new(source_string: Gc<PrimitiveString>, code_unit_offset: usize, code_unit_length: usize) -> Self {
        Self {
            base: PrimitiveString::new_deferred(Self::CLASS, DeferredKind::Substring, code_unit_length),
            source_string: NullableMember::new(Some(source_string)),
            code_unit_offset: u32::try_from(code_unit_offset).expect("strings are shorter than 2^32 code units"),
        }
    }

    fn code_unit_offset(&self) -> usize {
        self.code_unit_offset as usize
    }

    fn source_string(&self) -> Gc<PrimitiveString> {
        self.source_string
            .get()
            .expect("an unresolved substring has its source")
    }

    fn resolve(&self) {
        let source_string = self.source_string();
        let source_view = source_string
            .utf16_string_view()
            .substring_view(self.code_unit_offset(), self.base.length_in_utf16_code_units());

        self.set_resolved_utf16_string(source_view.to_utf16_string());
    }

    fn set_resolved_utf16_string(&self, string: Utf16String) {
        self.base.set_resolved_utf16_string(string);
        self.base.set_deferred_kind(DeferredKind::None);
        self.source_string.set(None);
    }
}

impl InlineString {
    fn new(characters: [u8; INLINE_STRING_CAPACITY], length: usize) -> Self {
        Self {
            base: PrimitiveString::new_deferred(Self::CLASS, DeferredKind::Inline, length),
            characters,
        }
    }

    #[inline]
    fn characters(&self) -> &[u8] {
        &self.characters[..self.base.length_in_utf16_code_units()]
    }

    fn resolve(&self) {
        self.set_resolved_utf16_string(Utf16String::from_ascii(self.characters()));
    }

    fn set_resolved_utf16_string(&self, string: Utf16String) {
        self.base.set_resolved_utf16_string(string);
        self.base.set_deferred_kind(DeferredKind::None);
    }
}
