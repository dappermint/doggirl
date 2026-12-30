/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Compiled bytecode together with everything needed to run it, as owned Rust values.

#[cfg(not(test))]
use core::sync::atomic::Ordering;
#[cfg(all(not(test), feature = "jit"))]
use core::sync::atomic::{AtomicPtr, AtomicU8};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize};
#[cfg(all(not(test), feature = "jit"))]
use std::sync::{Mutex, PoisonError};

use ak::Utf16String;
use libjs_abi::ClassElementKind;
use num_bigint::BigInt;

use super::constant::AbstractOperationKind;
use super::constant::WellKnownSymbolKind;
use super::operand::{IdentifierTableIndex, StringTableIndex};
use super::source_map::{SourceMapEntries, SourceOffset};
use crate::compile::SharedFunctionDescription;
use crate::compile::utf16_string_memory_size;
#[cfg(not(test))]
use crate::interpreter::vm::Vm;
use crate::layout::buffer::BlockSlice;
use crate::slice_block::SliceBlock;

/// Exception handler range (with byte offsets, post-linking).
#[derive(Debug, Clone)]
pub struct ExceptionHandler {
    pub start_offset: u32,
    pub end_offset: u32,
    pub handler_offset: u32,
    pub catches_exception: bool,
}

/// The longest string constant that gets interned. Long ones are rarely compared, and not worth hashing.
pub(crate) const MAXIMUM_INTERNED_CONSTANT_LENGTH: usize = 256;

/// A typed constant value stored in the constant pool.
///
/// The actual NaN-boxed encoding happens at the FFI boundary when
/// creating the `Bytecode::Executable`.
#[derive(Debug, Clone)]
pub enum ConstantValue {
    Number(f64),
    Boolean(bool),
    Null,
    Undefined,
    Empty,
    String(Utf16String),
    /// Boxed to keep constants at 16 bytes, as BigInts are rare.
    BigInt(Box<BigInt>),
    /// A VM-specific well-known symbol resolved when the Executable is materialized.
    WellKnownSymbol(WellKnownSymbolKind),
    /// A NativeJavaScriptBackedFunction intrinsic resolved when the Executable is materialized.
    AbstractOperation(AbstractOperationKind),
}

// NB: Every constant of code has these bytes, until the code is linked for the last time.
const _: () = assert!(size_of::<ConstantValue>() == 16);

pub struct PendingSharedFunctionData {
    pub description: SharedFunctionDescription,
    /// The name of the class field whose initializer the function is, and whether the name is private.
    pub class_field_initializer_name: Option<Box<(Utf16String, bool)>>,
    pub should_eager_compile: bool,
}

// NB: Code has these bytes for every function it creates, until the code is linked for the last time.
const _: () = assert!(size_of::<PendingSharedFunctionData>() == 32);

/// A declarative environment's slots, in coordinate order. The same index serves the
/// compiler (including lazy children) and runtime lookups by name.
#[derive(Default, Debug)]
pub struct EnvironmentLayout {
    pub names: indexmap::IndexSet<ak::Utf16FlyString, foldhash::quality::RandomState>,
    pub flags: smallvec::SmallVec<[u8; 8]>,
    pub is_catch_environment: bool,
    /// One bit per binding: whether environments with this layout can have it assigned after it got its first value
    /// that is not undefined. The code that creates such an environment sets it for the bindings it may store to more
    /// than once. Every other store sets it before it first runs: linking code sets it for the bindings of the code
    /// around it that it stores to, and the runtime where it stores to a binding itself. Bindings without a bit may be
    /// assigned.
    assigned_bindings: smallvec::SmallVec<[AtomicU64; 1]>,
    /// Whether JIT code may depend on a binding staying unassigned.
    #[cfg_attr(test, allow(dead_code))]
    has_dependent_code: AtomicBool,
    /// The address of the VM that the assignments are tracked for, or 0 before there is one. A compiled program can run
    /// in several VMs, but an assignment only invalidates the JIT code of the VM it happens in, so in any other VM all
    /// bindings may be assigned.
    #[cfg_attr(test, allow(dead_code))]
    tracking_vm: AtomicUsize,
}

/// A binding that code stores to, but that an environment of the code around it has.
pub type OuterBindingStore = (Arc<EnvironmentLayout>, u32);

impl EnvironmentLayout {
    /// Starts to keep track of the assignments of all bindings, given which ones may be assigned already.
    pub(crate) fn track_assignments(&mut self, assigned_bindings: &[u64]) {
        self.assigned_bindings = (0..self.names.len().div_ceil(64))
            .map(|word| AtomicU64::new(assigned_bindings.get(word).copied().unwrap_or(0)))
            .collect();
    }

    pub(crate) fn add_binding(&mut self, name: ak::Utf16FlyString, flags: u8) -> usize {
        let (index, inserted) = self.names.insert_full(name);
        assert!(inserted);
        self.flags.push(flags);
        index
    }

    pub(crate) fn memory_size(&self) -> usize {
        // IndexSet stores each name with its hash and keeps a separate table of
        // indices. Estimate the latter from the set's capacity, since the table's
        // bucket count and padding are private.
        let capacity = self.names.capacity();
        let entries = capacity * size_of::<(ak::Utf16FlyString, usize)>();
        let indices = capacity * (size_of::<usize>() + size_of::<u8>());
        let assigned_bindings = if self.assigned_bindings.spilled() {
            self.assigned_bindings.capacity() * size_of::<AtomicU64>()
        } else {
            0
        };
        let flags = if self.flags.spilled() { self.flags.capacity() } else { 0 };
        size_of::<Self>() + entries + indices + assigned_bindings + flags
    }
}

#[cfg(not(test))]
impl EnvironmentLayout {
    /// Whether the assignments are tracked for `vm`, which they are from now on if there was no VM before.
    fn tracks_assignments_for(&self, vm: &Vm) -> bool {
        let vm = core::ptr::from_ref(vm).addr();
        match self
            .tracking_vm
            .compare_exchange(0, vm, Ordering::Relaxed, Ordering::Relaxed)
        {
            Ok(_) => true,
            Err(tracking_vm) => tracking_vm == vm,
        }
    }

    pub fn binding_may_be_assigned(&self, vm: &Vm, index: usize) -> bool {
        self.assigned_bindings
            .get(index / 64)
            .is_none_or(|word| word.load(Ordering::Relaxed) & (1 << (index % 64)) != 0)
            || !self.tracks_assignments_for(vm)
    }

    /// Notes that binding `index` may be assigned from now on, and returns whether JIT code may depend on the opposite.
    pub fn note_binding_assignment(&self, vm: &Vm, index: usize) -> bool {
        let Some(word) = self.assigned_bindings.get(index / 64) else {
            return false;
        };
        let bit = 1 << (index % 64);
        if word.load(Ordering::Relaxed) & bit != 0 || !self.tracks_assignments_for(vm) {
            return false;
        }
        word.fetch_or(bit, Ordering::Relaxed);
        self.has_dependent_code.load(Ordering::Relaxed)
    }

    /// Notes that every binding may be assigned from now on, and returns whether JIT code may depend on the opposite for
    /// one that could not be before.
    pub fn note_all_binding_assignments(&self, vm: &Vm) -> bool {
        if !self.tracks_assignments_for(vm) {
            return false;
        }
        let mut has_new_ones = false;
        for word in &self.assigned_bindings {
            has_new_ones |= word.swap(u64::MAX, Ordering::Relaxed) != u64::MAX;
        }
        has_new_ones && self.has_dependent_code.load(Ordering::Relaxed)
    }

    pub fn set_has_dependent_code(&self) {
        self.has_dependent_code.store(true, Ordering::Relaxed);
    }
}

/// Metadata computed from scope analysis for a SharedFunctionInstanceData.
#[derive(Clone)]
pub struct FunctionSfdMetadata {
    /// The parameter names if a mapped arguments object goes by them, and empty otherwise.
    pub parameter_names: Box<[ak::Utf16FlyString]>,
    pub uses_this: bool,
    pub this_value_needs_environment_resolution: bool,
    pub function_environment_needed: bool,
    pub function_environment_layout: Option<Arc<EnvironmentLayout>>,
    pub contains_eval: bool,
}

/// GC-free compiled bytecode for a function.
pub struct PrecompiledFunction {
    pub executable: Arc<ExecutableData>,
    pub metadata: FunctionSfdMetadata,
}

impl PrecompiledFunction {
    /// The bytes of this function's code, without the functions kept for its payloads.
    pub fn memory_size(&self) -> usize {
        size_of::<Self>()
            + size_of_val(&*self.metadata.parameter_names)
            + self
                .metadata
                .function_environment_layout
                .as_deref()
                .map_or(0, EnvironmentLayout::memory_size)
            + self.executable.memory_size()
    }

    /// This function again, sharing its code.
    pub fn shared_copy(&self) -> Self {
        Self {
            executable: self.executable.clone(),
            metadata: self.metadata.clone(),
        }
    }
}

/// The value of a field whose initializer is a literal.
#[derive(Clone)]
pub enum PendingLiteralValue {
    Number(f64),
    Boolean(bool),
    Null,
    String(Utf16String),
}

impl PendingLiteralValue {
    fn external_memory_size(&self) -> usize {
        match self {
            Self::String(string) => utf16_string_memory_size(string),
            _ => 0,
        }
    }
}

/// The value that an instance field of a class starts with.
pub enum InstanceFieldValue {
    Undefined,
    Literal(PendingLiteralValue),
    /// The initializer, a function of its own, returns the value.
    ResultOfInitializer,
}

/// An instance field of a class, in the order of [[Fields]] of the constructor.
pub struct InstanceField {
    /// Whether the field has the same name for every evaluation of the class, unlike computed and private names.
    pub has_fixed_name: bool,
    pub value: InstanceFieldValue,
}

/// What the code of a class constructor adds to `this`.
#[derive(Default)]
pub struct InstanceElements {
    pub has_private_methods: bool,
    pub fields: Vec<InstanceField>,
}

impl InstanceElements {
    pub fn is_empty(&self) -> bool {
        !self.has_private_methods && self.fields.is_empty()
    }

    pub fn memory_size(&self) -> usize {
        size_of::<Self>()
            + self.fields.capacity() * size_of::<InstanceField>()
            + self
                .fields
                .iter()
                .map(|field| match &field.value {
                    InstanceFieldValue::Literal(value) => value.external_memory_size(),
                    _ => 0,
                })
                .sum::<usize>()
    }
}

pub struct PendingClassElement {
    pub kind: ClassElementKind,
    pub is_static: bool,
    pub is_private: bool,
    pub identifier: Option<Utf16String>,
    pub shared_function_data_index: Option<u32>,
    pub literal_value: Option<PendingLiteralValue>,
}

pub struct PendingClassBlueprint {
    pub name: Option<Utf16String>,
    pub source_text_offset: u32,
    pub source_text_length: u32,
    pub constructor_sfd_index: u32,
    pub has_super_class: bool,
    pub has_name: bool,
    pub elements: Vec<PendingClassElement>,
}

impl PendingClassBlueprint {
    pub fn memory_size(&self) -> usize {
        let string_size = |string: &Option<Utf16String>| string.as_ref().map_or(0, utf16_string_memory_size);
        size_of::<Self>()
            + string_size(&self.name)
            + self.elements.capacity() * size_of::<PendingClassElement>()
            + self
                .elements
                .iter()
                .map(|element| {
                    let literal_size = element
                        .literal_value
                        .as_ref()
                        .map_or(0, PendingLiteralValue::external_memory_size);
                    string_size(&element.identifier) + literal_size
                })
                .sum::<usize>()
    }
}

/// The number of cache and feedback slots of each kind whose last slot can be shared (see [`UNCACHED_SITE`]).
///
/// [`UNCACHED_SITE`]: super::operand::UNCACHED_SITE
#[derive(Clone, Copy, Default)]
pub struct ExecutableCacheCounts {
    pub property_lookup: u16,
    pub global_variable: u16,
    pub environment_coordinate: u16,
    pub object_shape: u16,
    pub arith_feedback: u16,
    pub value_feedback: u16,
    pub call_feedback: u16,
    pub keyed_feedback: u16,
}

/// Executable::LocalVariableMetadata
#[derive(Clone, Copy)]
pub struct LocalVariableMetadata {
    pub is_mutable: bool,
    /// The part of the source code in which the local variable is in scope.
    pub scope_start: SourceOffset,
    pub scope_end: SourceOffset,
}

/// A range of bytecode offsets, from `start_offset` up to but not including `end_offset`.
#[derive(Clone, Copy)]
pub struct StrictRange {
    pub start_offset: u32,
    pub end_offset: u32,
}

impl StrictRange {
    /// The same range, `distance` bytes later.
    pub fn shifted(self, distance: u32) -> Self {
        Self {
            start_offset: self.start_offset + distance,
            end_offset: self.end_offset + distance,
        }
    }
}

/// Non-GC JIT feedback and exit-site observations shared across realms linking the same `ExecutableData`.
///
/// Every field is either a pure bitmask, a bytecode offset, a cache slot index, or immutable bytecode analysis, so no
/// GC cell or realm-specific pointer is ever stored here.
#[cfg(all(not(test), feature = "jit"))]
pub(crate) const SHARED_CALL_FLAGS_MASK: u8 = crate::layout::feedback::call_feedback_flags::POLYMORPHIC
    | crate::layout::feedback::call_feedback_flags::SAW_NATIVE
    | crate::layout::feedback::call_feedback_flags::FORWARDED_POLYMORPHIC
    | crate::layout::feedback::call_feedback_flags::FORWARDED_CLOSURES
    | crate::layout::feedback::call_feedback_flags::OTHER_FUNCTIONS;

#[cfg(all(not(test), feature = "jit"))]
const MAX_SHARED_EXIT_SITES: usize = 256;

#[cfg(all(not(test), feature = "jit"))]
#[derive(Default)]
pub(crate) struct SharedJitLearning {
    pub exit_sites: Vec<(u32, libjs_jit::code::ExitKind)>,
    pub builtin_exit_sites: Vec<(u64, u32, libjs_jit::code::ExitKind)>,
    pub shape_exit_cache_sizes: Vec<(u32, u8)>,
    pub has_feedback: bool,
    pub arith: Vec<u8>,
    pub value: Vec<u16>,
    pub cache_value: Vec<u16>,
    pub keyed_bits: Vec<u32>,
    pub call_flags: Vec<u8>,
    pub call_value: Vec<u16>,
    pub max_property_cache_sizes: Vec<u8>,
    pub captured_binding_loads: Option<Arc<[(libjs_jit::bytecode::EnvironmentCoordinate, u32)]>>,
    pub jit_template: Option<Arc<crate::jit::template::JitTemplate>>,
}

#[cfg(all(not(test), feature = "jit"))]
impl SharedJitLearning {
    /// Merges local feedback and property-cache sizes into shared learning.
    /// Returns `(had_prior_feedback, had_prior_property_caches)` describing whether shared learning already held data
    /// from earlier realms before this merge.
    pub(crate) fn merge_feedback(
        &mut self,
        feedback: Option<&crate::bytecode::feedback::ExecutableFeedback>,
        property_caches: &[crate::bytecode::executable::PropertyLookupCache],
    ) -> (bool, bool) {
        let had_prior_feedback = self.has_feedback;
        let had_prior_property_caches = !self.max_property_cache_sizes.is_empty();
        if let Some(feedback) = feedback {
            feedback.update_value_feedback();
            self.has_feedback = true;

            let arith = feedback.arith();
            if !arith.is_empty() {
                // SAFETY: `Cell<u8>` is `#[repr(transparent)]` over `u8` and no concurrent mutation occurs on this VM thread.
                let arith_vals = unsafe { ak::slice_from_raw_parts(arith.as_ptr().cast::<u8>(), arith.len()) };
                if self.arith.is_empty() {
                    self.arith.extend_from_slice(arith_vals);
                } else {
                    if self.arith.len() < arith_vals.len() {
                        self.arith.resize(arith_vals.len(), 0);
                    }
                    for (dst, &src) in self.arith.iter_mut().zip(arith_vals) {
                        *dst |= src;
                    }
                }
            }

            let value = feedback.value();
            if !value.is_empty() {
                // SAFETY: `Cell<u16>` is `#[repr(transparent)]` over `u16` and no concurrent mutation occurs on this VM thread.
                let value_vals = unsafe { ak::slice_from_raw_parts(value.as_ptr().cast::<u16>(), value.len()) };
                if self.value.is_empty() {
                    self.value.extend_from_slice(value_vals);
                } else {
                    if self.value.len() < value_vals.len() {
                        self.value.resize(value_vals.len(), 0);
                    }
                    for (dst, &src) in self.value.iter_mut().zip(value_vals) {
                        *dst |= src;
                    }
                }
            }

            let cache_value = feedback.cache_value();
            if !cache_value.is_empty() {
                // SAFETY: `Cell<u16>` is `#[repr(transparent)]` over `u16` and no concurrent mutation occurs on this VM thread.
                let cache_value_vals =
                    unsafe { ak::slice_from_raw_parts(cache_value.as_ptr().cast::<u16>(), cache_value.len()) };
                if self.cache_value.is_empty() {
                    self.cache_value.extend_from_slice(cache_value_vals);
                } else {
                    if self.cache_value.len() < cache_value_vals.len() {
                        self.cache_value.resize(cache_value_vals.len(), 0);
                    }
                    for (dst, &src) in self.cache_value.iter_mut().zip(cache_value_vals) {
                        *dst |= src;
                    }
                }
            }

            let keyed = feedback.keyed();
            if !keyed.is_empty() {
                if self.keyed_bits.is_empty() {
                    self.keyed_bits.reserve(keyed.len());
                    for src in keyed {
                        self.keyed_bits.push(src.bits.get());
                    }
                } else {
                    if self.keyed_bits.len() < keyed.len() {
                        self.keyed_bits.resize(keyed.len(), 0);
                    }
                    for (dst, src) in self.keyed_bits.iter_mut().zip(keyed) {
                        *dst |= src.bits.get();
                    }
                }
            }

            let calls = feedback.call();
            if !calls.is_empty() {
                if self.call_flags.is_empty() {
                    self.call_flags.reserve(calls.len());
                    self.call_value.reserve(calls.len());
                    for src in calls {
                        self.call_flags.push(src.flags.get() & SHARED_CALL_FLAGS_MASK);
                        self.call_value.push(src.value.get());
                    }
                } else {
                    if self.call_flags.len() < calls.len() {
                        self.call_flags.resize(calls.len(), 0);
                        self.call_value.resize(calls.len(), 0);
                    }
                    for ((dst_flags, dst_value), src) in self.call_flags.iter_mut().zip(&mut self.call_value).zip(calls)
                    {
                        *dst_flags |= src.flags.get() & SHARED_CALL_FLAGS_MASK;
                        *dst_value |= src.value.get();
                    }
                }
            }
        }

        for (index, cache) in property_caches.iter().enumerate() {
            let size = crate::jit::code::speculated_cache_size(cache);
            if size > 0 {
                if self.max_property_cache_sizes.len() <= index {
                    self.max_property_cache_sizes.resize(index + 1, 0);
                }
                let slot = &mut self.max_property_cache_sizes[index];
                if size > *slot {
                    *slot = size;
                }
            }
        }
        (had_prior_feedback, had_prior_property_caches)
    }

    pub(crate) fn record_exit_site(&mut self, pc: u32, kind: libjs_jit::code::ExitKind, bad_shape_size: Option<u8>) {
        if !self.exit_sites.contains(&(pc, kind)) && self.exit_sites.len() < MAX_SHARED_EXIT_SITES {
            self.exit_sites.push((pc, kind));
        }
        if let Some(size) = bad_shape_size {
            if let Some((_, recorded)) = self.shape_exit_cache_sizes.iter_mut().find(|(site, _)| *site == pc) {
                if size > *recorded {
                    *recorded = size;
                }
            } else if self.shape_exit_cache_sizes.len() < MAX_SHARED_EXIT_SITES {
                self.shape_exit_cache_sizes.push((pc, size));
            }
        }
    }

    pub(crate) fn record_builtin_exit_site(
        &mut self,
        builtin_fingerprint: u64,
        pc: u32,
        kind: libjs_jit::code::ExitKind,
    ) {
        let site = (builtin_fingerprint, pc, kind);
        if !self.builtin_exit_sites.contains(&site) && self.builtin_exit_sites.len() < MAX_SHARED_EXIT_SITES {
            self.builtin_exit_sites.push(site);
        }
    }

    fn memory_size(&self) -> usize {
        size_of::<Mutex<Self>>()
            + self.exit_sites.capacity() * size_of::<(u32, libjs_jit::code::ExitKind)>()
            + self.builtin_exit_sites.capacity() * size_of::<(u64, u32, libjs_jit::code::ExitKind)>()
            + self.shape_exit_cache_sizes.capacity() * size_of::<(u32, u8)>()
            + self.arith.capacity() * size_of::<u8>()
            + self.value.capacity() * size_of::<u16>()
            + self.cache_value.capacity() * size_of::<u16>()
            + self.keyed_bits.capacity() * size_of::<u32>()
            + self.call_flags.capacity() * size_of::<u8>()
            + self.call_value.capacity() * size_of::<u16>()
            + self.max_property_cache_sizes.capacity() * size_of::<u8>()
            + self.jit_template.as_ref().map_or(0, |t| t.memory_size())
    }
}

/// One compiled script, module or function body: everything about it that does not depend on where it runs. Nothing
/// here changes once it is compiled, so any number of [`Executable`]s can link it, each with caches, constants and
/// functions of its own, and they all run the same bytecode.
///
/// Nested functions are compiled lazily: unless an entry of
/// `shared_function_data` was precompiled, it describes the function that gets
/// parsed and compiled when it is first called.
///
/// [`Executable`]: super::executable::Executable
pub struct ExecutableData {
    pub bytecode: BlockSlice<u8>,
    /// Sorted by bytecode offset: where in the source code the instructions from each offset on came from.
    pub source_map: BlockSlice<u8>,
    pub number_of_registers: u32,
    pub number_of_arguments: u32,
    pub is_strict: bool,
    /// Shared JIT metadata flags across realms sharing this `ExecutableData` (bit 0: compiled at least once;
    /// bit 1: `captured_binding_loads` is known empty).
    #[cfg(all(not(test), feature = "jit"))]
    pub(super) jit_flags: AtomicU8,
    /// Whether the code only reads its rest parameter to spread it into calls (CallWithRestArguments), which pass on
    /// the arguments of the frame, so that CreateRestParams creates no array.
    pub rest_parameter_is_only_forwarded: bool,
    /// Whether a derived constructor always returns the object it got from super() on normal completion.
    pub returns_object_from_super: bool,
    pub cache_counts: ExecutableCacheCounts,
    pub identifier_table: BlockSlice<ak::Utf16FlyString>,
    /// The names of the local variables, then the names of the arguments.
    pub variable_names: BlockSlice<ak::Utf16FlyString>,
    /// One for each of the local variables.
    pub local_variable_metadata: BlockSlice<LocalVariableMetadata>,
    pub(super) rare_data: Option<Box<RareExecutableData>>,
    /// Lazily allocated cross-realm JIT feedback and exit-site state (only populated for JIT-compiled executables).
    #[cfg(all(not(test), feature = "jit"))]
    pub(super) shared_jit_learning: AtomicPtr<Mutex<SharedJitLearning>>,
    /// What linking reads, and nothing after it (see [`ExecutableData::release_link_inputs()`]).
    pub property_key_table: BlockSlice<ak::Utf16FlyString>,
    pub constants: BlockSlice<ConstantValue>,
    pub shared_function_data: BlockSlice<PendingSharedFunctionData>,
    pub class_blueprints: BlockSlice<PendingClassBlueprint>,
    /// What turns the source offsets of a source map that has them into lines and columns.
    pub position_source: Arc<crate::parser::SourcePositions>,
    /// The memory of everything above that running the code reads, which gets dropped before it.
    pub tables: SliceBlock,
    /// The memory of what only linking reads.
    pub link_tables: SliceBlock,
}

// NB: Every compiled function has these bytes.
#[cfg(all(not(test), feature = "jit"))]
const _: () = assert!(size_of::<ExecutableData>() == 144);
#[cfg(not(all(not(test), feature = "jit")))]
const _: () = assert!(size_of::<ExecutableData>() == 136);

#[cfg(all(not(test), feature = "jit"))]
impl Drop for ExecutableData {
    fn drop(&mut self) {
        let ptr = *self.shared_jit_learning.get_mut();
        if !ptr.is_null() {
            // SAFETY: `shared_jit_learning` only ever stores null or a pointer created by `Box::into_raw` and owned
            //         by this `ExecutableData`, and `&mut self` guarantees exclusive access during drop.
            unsafe {
                drop(Box::from_raw(ptr));
            }
        }
    }
}

/// One string of a tagged template. It has no cooked value if it has an invalid escape.
pub struct TemplateString {
    pub cooked: Option<StringTableIndex>,
    pub raw: StringTableIndex,
}

pub type TemplateStrings = Box<[TemplateString]>;

/// The parts of code that few codes have.
#[derive(Default)]
pub(super) struct RareExecutableData {
    /// Sorted by start offset, and not overlapping.
    pub(super) exception_handlers: Box<[ExceptionHandler]>,
    /// Sorted by start offset. Where a class body makes the code strict, if the function is not.
    pub(super) strict_ranges: Box<[StrictRange]>,
    pub(super) string_table: Box<[ak::Utf16FlyString]>,
    pub(super) binding_names: Box<[IdentifierTableIndex]>,
    pub(super) template_strings: BlockSlice<TemplateStrings>,
    pub(super) object_property_iterator_cache_count: u32,
    pub(super) environment_layouts: BlockSlice<Option<Arc<EnvironmentLayout>>>,
    /// Without duplicates. Only linking reads them.
    pub(super) outer_binding_stores: Box<[OuterBindingStore]>,
}

impl RareExecutableData {
    pub(super) fn boxed_if_any(self) -> Option<Box<Self>> {
        (!self.is_empty()).then(|| Box::new(self))
    }

    fn is_empty(&self) -> bool {
        self.exception_handlers.is_empty()
            && self.strict_ranges.is_empty()
            && self.string_table.is_empty()
            && self.binding_names.is_empty()
            && self.template_strings.is_empty()
            && self.object_property_iterator_cache_count == 0
            && self.environment_layouts.is_empty()
            && self.outer_binding_stores.is_empty()
    }
}

fn constant_memory_size(constant: &ConstantValue) -> usize {
    match constant {
        ConstantValue::String(string) => utf16_string_memory_size(string),
        ConstantValue::BigInt(bigint) => size_of::<BigInt>() + bigint.bits().div_ceil(8) as usize,
        _ => 0,
    }
}

// SAFETY: Code compiles away from the heap, so it cannot hold a cell. What it describes turns into cells only when an
//         Executable links it, and those stay with that Executable.
#[cfg(not(test))]
unsafe impl crate::gc::lint_markers::HoldsNoCells for ExecutableData {}

// SAFETY: It is a part of ExecutableData, which holds no cell.
#[cfg(not(test))]
unsafe impl crate::gc::lint_markers::HoldsNoCells for RareExecutableData {}

impl ExecutableData {
    /// The strings of each tagged template in the code.
    pub fn template_strings(&self) -> &[TemplateStrings] {
        self.rare_data
            .as_deref()
            .map_or(&[], |rare_data| &rare_data.template_strings)
    }

    pub fn object_property_iterator_cache_count(&self) -> u32 {
        self.rare_data
            .as_deref()
            .map_or(0, |rare_data| rare_data.object_property_iterator_cache_count)
    }
}

#[cfg(all(not(test), feature = "jit"))]
impl ExecutableData {
    const JIT_FLAG_WAS_COMPILED: u8 = 1 << 0;
    const JIT_FLAG_CAPTURED_BINDINGS_EMPTY: u8 = 1 << 1;
    const JIT_FLAG_HAS_TEMPLATE: u8 = 1 << 2;
    const JIT_FLAG_TEMPLATE_REQUIRES_PROFILING: u8 = 1 << 3;
    const JIT_FLAG_TEMPLATE_SKIPPED: u8 = 1 << 4;
    pub fn was_jit_compiled(&self) -> bool {
        self.jit_flags.load(Ordering::Relaxed) & Self::JIT_FLAG_WAS_COMPILED != 0
    }

    pub fn mark_jit_compiled(&self) {
        if !self.was_jit_compiled() {
            self.jit_flags.fetch_or(Self::JIT_FLAG_WAS_COMPILED, Ordering::Relaxed);
        }
    }

    pub fn captured_bindings_known_empty(&self) -> bool {
        self.jit_flags.load(Ordering::Relaxed) & Self::JIT_FLAG_CAPTURED_BINDINGS_EMPTY != 0
    }

    pub fn mark_captured_bindings_empty(&self) {
        if !self.captured_bindings_known_empty() {
            self.jit_flags
                .fetch_or(Self::JIT_FLAG_CAPTURED_BINDINGS_EMPTY, Ordering::Relaxed);
        }
    }

    pub(crate) fn shared_jit_learning(&self) -> Option<&Mutex<SharedJitLearning>> {
        let ptr = self.shared_jit_learning.load(Ordering::Acquire);
        if ptr.is_null() {
            None
        } else {
            // SAFETY: Non-null pointers stored in `shared_jit_learning` remain valid for the lifetime of `self`.
            Some(unsafe { &*ptr })
        }
    }

    pub(crate) fn ensure_shared_jit_learning(&self) -> &Mutex<SharedJitLearning> {
        if let Some(learning) = self.shared_jit_learning() {
            return learning;
        }
        let boxed = Box::into_raw(Box::new(Mutex::new(SharedJitLearning::default())));
        match self.shared_jit_learning.compare_exchange(
            core::ptr::null_mut(),
            boxed,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            // SAFETY: `boxed` is now owned by `self` and lives until `ExecutableData::drop`.
            Ok(_) => unsafe { &*boxed },
            Err(existing) => {
                // SAFETY: Another thread installed first; `boxed` was never shared and `existing` lives with `self`.
                unsafe {
                    drop(Box::from_raw(boxed));
                    &*existing
                }
            }
        }
    }

    pub(crate) fn bytecode_fingerprint(&self) -> u64 {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for &byte in &*self.bytecode {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        hash ^= self.bytecode.len() as u64;
        hash.wrapping_mul(0x0000_0100_0000_01b3)
    }

    pub(crate) fn record_shared_jit_exit_site(
        &self,
        pc: u32,
        kind: libjs_jit::code::ExitKind,
        bad_shape_size: Option<u8>,
    ) {
        let mut learning = self
            .ensure_shared_jit_learning()
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        learning.record_exit_site(pc, kind, bad_shape_size);
    }

    pub(crate) fn record_shared_builtin_exit_site(
        &self,
        builtin_fingerprint: u64,
        pc: u32,
        kind: libjs_jit::code::ExitKind,
    ) {
        let mut learning = self
            .ensure_shared_jit_learning()
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        learning.record_builtin_exit_site(builtin_fingerprint, pc, kind);
    }

    pub(crate) fn shared_builtin_exit_sites_for(
        &self,
        builtin_fingerprint: u64,
    ) -> Vec<(u32, libjs_jit::code::ExitKind)> {
        let Some(mutex) = self.shared_jit_learning() else {
            return Vec::new();
        };
        let learning = mutex.lock().unwrap_or_else(PoisonError::into_inner);
        learning
            .builtin_exit_sites
            .iter()
            .filter_map(|&(fingerprint, pc, kind)| (fingerprint == builtin_fingerprint).then_some((pc, kind)))
            .collect()
    }

    pub(crate) fn merge_shared_jit_feedback(
        &self,
        feedback: Option<&crate::bytecode::feedback::ExecutableFeedback>,
        property_caches: &[crate::bytecode::executable::PropertyLookupCache],
        has_dirty_property_caches: bool,
    ) {
        let caches_to_merge = if has_dirty_property_caches {
            property_caches
        } else {
            &[]
        };
        let has_non_empty_cache = caches_to_merge
            .iter()
            .any(|cache| crate::jit::code::speculated_cache_size(cache) > 0);
        if !has_non_empty_cache
            && !feedback.is_some_and(crate::bytecode::feedback::ExecutableFeedback::has_any_shared_learning)
        {
            return;
        }
        let mut learning = self
            .ensure_shared_jit_learning()
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        learning.merge_feedback(feedback, caches_to_merge);
    }

    pub(crate) fn has_jit_template(&self) -> bool {
        self.jit_flags.load(Ordering::Acquire) & Self::JIT_FLAG_HAS_TEMPLATE != 0
    }

    pub(crate) fn jit_template_requires_profiling(&self) -> bool {
        self.jit_flags.load(Ordering::Acquire) & Self::JIT_FLAG_TEMPLATE_REQUIRES_PROFILING != 0
    }

    pub(crate) fn jit_template_skipped(&self) -> bool {
        self.jit_flags.load(Ordering::Relaxed) & Self::JIT_FLAG_TEMPLATE_SKIPPED != 0
    }

    pub(crate) fn mark_jit_template_skipped(&self) {
        self.jit_flags
            .fetch_or(Self::JIT_FLAG_TEMPLATE_SKIPPED, Ordering::Relaxed);
    }

    pub(crate) fn jit_template(&self) -> Option<Arc<crate::jit::template::JitTemplate>> {
        if !self.has_jit_template() {
            return None;
        }
        let mutex = self.shared_jit_learning()?;
        let learning = mutex.lock().unwrap_or_else(PoisonError::into_inner);
        learning.jit_template.clone()
    }

    pub(crate) fn set_jit_template(&self, template: Arc<crate::jit::template::JitTemplate>) {
        let requires_profiling = template.requires_profiling_calls();
        {
            let mut learning = self
                .ensure_shared_jit_learning()
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            learning.jit_template = Some(template);
        }
        let mut current = self.jit_flags.load(Ordering::Relaxed);
        loop {
            let mut next = (current | Self::JIT_FLAG_HAS_TEMPLATE) & !Self::JIT_FLAG_TEMPLATE_REQUIRES_PROFILING;
            if requires_profiling {
                next |= Self::JIT_FLAG_TEMPLATE_REQUIRES_PROFILING;
            }
            match self
                .jit_flags
                .compare_exchange_weak(current, next, Ordering::Release, Ordering::Relaxed)
            {
                Ok(_) => break,
                Err(actual) => current = actual,
            }
        }
    }

    pub(crate) fn clear_jit_template(&self) {
        if !self.has_jit_template() {
            return;
        }
        self.jit_flags.fetch_and(
            !(Self::JIT_FLAG_HAS_TEMPLATE | Self::JIT_FLAG_TEMPLATE_REQUIRES_PROFILING),
            Ordering::AcqRel,
        );
        if let Some(mutex) = self.shared_jit_learning() {
            let mut learning = mutex.lock().unwrap_or_else(PoisonError::into_inner);
            learning.jit_template = None;
        }
    }

    pub(crate) fn cached_captured_binding_loads(
        &self,
    ) -> Option<Arc<[(libjs_jit::bytecode::EnvironmentCoordinate, u32)]>> {
        let mutex = self.shared_jit_learning()?;
        let learning = mutex.lock().unwrap_or_else(PoisonError::into_inner);
        learning.captured_binding_loads.clone()
    }

    pub(crate) fn set_cached_captured_binding_loads(
        &self,
        loads: Arc<[(libjs_jit::bytecode::EnvironmentCoordinate, u32)]>,
    ) -> Arc<[(libjs_jit::bytecode::EnvironmentCoordinate, u32)]> {
        let mut learning = self
            .ensure_shared_jit_learning()
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Arc::clone(learning.captured_binding_loads.get_or_insert(loads))
    }
}

impl ExecutableData {
    /// Sorted by start offset, and not overlapping.
    pub fn exception_handlers(&self) -> &[ExceptionHandler] {
        self.rare_data
            .as_deref()
            .map_or(&[], |rare_data| &rare_data.exception_handlers)
    }

    /// Sorted by start offset. Where a class body makes the code strict, if the function is not.
    pub fn strict_ranges(&self) -> &[StrictRange] {
        self.rare_data
            .as_deref()
            .map_or(&[], |rare_data| &rare_data.strict_ranges)
    }

    pub fn environment_layouts(&self) -> &[Option<Arc<EnvironmentLayout>>] {
        self.rare_data.as_deref().map_or(&[], |data| &data.environment_layouts)
    }

    /// The bindings of the environments around the code that it stores to.
    pub fn outer_binding_stores(&self) -> &[OuterBindingStore] {
        self.rare_data.as_deref().map_or(&[], |data| &data.outer_binding_stores)
    }

    pub fn string_table(&self) -> &[ak::Utf16FlyString] {
        self.rare_data
            .as_deref()
            .map_or(&[], |rare_data| &rare_data.string_table)
    }

    /// For bytecode dumps, the names of the bindings addressed by coordinate or import index, in instruction order.
    pub fn binding_names(&self) -> &[IdentifierTableIndex] {
        self.rare_data
            .as_deref()
            .map_or(&[], |rare_data| &rare_data.binding_names)
    }

    /// The entries of the source map, with the lines and columns that they stand for, which get worked out when something
    /// asks.
    pub fn source_positions(&self) -> impl Iterator<Item = crate::bytecode::source_map::SourceMapEntry> + '_ {
        use crate::bytecode::source_map::SourceMapEntry;
        SourceMapEntries::new(&self.source_map).map(|entry| {
            if entry.source_offset == SourceOffset::NONE {
                return SourceMapEntry {
                    bytecode_offset: entry.bytecode_offset,
                    line: 0,
                    column: 0,
                };
            }
            let position = self.position_source.position(entry.source_offset.0);
            SourceMapEntry {
                bytecode_offset: entry.bytecode_offset,
                line: position.line,
                column: position.column,
            }
        })
    }

    /// The bytes of this code and of what it holds for the functions and classes it declares. A name in one of the tables
    /// counts as its slot in the table, since the text of a name is shared by everything that uses it.
    pub fn memory_size(&self) -> usize {
        size_of::<Self>()
            + size_of_val(&*self.bytecode)
            + self.rare_data.as_ref().map_or(0, |rare_data| {
                size_of::<RareExecutableData>()
                    + size_of_val(&*rare_data.exception_handlers)
                    + size_of_val(&*rare_data.strict_ranges)
                    + size_of_val(&*rare_data.string_table)
                    + size_of_val(&*rare_data.binding_names)
                    + size_of_val(&*rare_data.template_strings)
                    + rare_data
                        .template_strings
                        .iter()
                        .map(|strings| size_of_val(&**strings))
                        .sum::<usize>()
                    + size_of_val(&*rare_data.environment_layouts)
                    + size_of_val(&*rare_data.outer_binding_stores)
                    + rare_data
                        .environment_layouts
                        .iter()
                        .flatten()
                        .map(|layout| layout.memory_size())
                        .sum::<usize>()
            })
            + {
                #[cfg(all(not(test), feature = "jit"))]
                {
                    self.shared_jit_learning().map_or(0, |mutex| {
                        mutex.lock().unwrap_or_else(PoisonError::into_inner).memory_size()
                    })
                }
                #[cfg(not(all(not(test), feature = "jit")))]
                {
                    0
                }
            }
            + size_of_val(&*self.source_map)
            + size_of_val(&*self.identifier_table)
            + size_of_val(&*self.variable_names)
            + size_of_val(&*self.local_variable_metadata)
            + size_of_val(&*self.property_key_table)
            + size_of_val(&*self.constants)
            + self.constants.iter().map(constant_memory_size).sum::<usize>()
            + self
                .shared_function_data
                .iter()
                .map(PendingSharedFunctionData::memory_size)
                .sum::<usize>()
            + self
                .class_blueprints
                .iter()
                .map(PendingClassBlueprint::memory_size)
                .sum::<usize>()
    }

    /// Frees what only linking reads, for an executable that is the last to hold this code, so that code nothing can
    /// link again costs no more than what running it reads.
    pub fn release_link_inputs(&mut self) {
        self.property_key_table = BlockSlice::empty();
        self.constants = BlockSlice::empty();
        self.shared_function_data = BlockSlice::empty();
        self.class_blueprints = BlockSlice::empty();
        if let Some(data) = self.rare_data.as_mut() {
            data.environment_layouts = BlockSlice::empty();
            data.outer_binding_stores = Box::default();
            if data.is_empty() {
                self.rare_data = None;
            }
        }
        self.link_tables = SliceBlock::empty();
    }
}
