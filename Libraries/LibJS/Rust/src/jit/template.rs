/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Cross-realm relinkable JIT code templates stored on shared `ExecutableData`.
//!
//! When a function compiles in one realm (for instance, an iframe of a multi-iteration benchmark or repeated
//! navigation), its compiled machine code and artifact tables are captured as a GC-free `JitTemplate`. Subsequent
//! realms linking the same `Arc<ExecutableData>` resolve every embedded cell and dependency against their own realm
//! and patch a scratch copy of the template bytes before allocating executable memory once, skipping warmup and
//! redundant background JIT compilation.

use core::cell::Cell;
use core::ops::ControlFlow;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Weak};

use ak::{Utf16FlyString, Utf16StringUnits};
use foldhash::fast::RandomState;
use hashbrown::HashMap;
use libjs_abi::Builtin;
use libjs_abi::direct_getter::DirectGetter;
use libjs_jit::artifact::{Artifact, Layout};
use libjs_jit::bytecode::EnvironmentCoordinate;
use libjs_jit::code::{Dependency, non_relinkable};
use libjs_jit::relocation::{self, CellId, ExecutableAddress, Relocation};

use super::code::{CompileState, InlinedFunction, JitCode, SnapshotExecutable, SnapshotExecutables};
use super::compile_queue::Compiled;
use super::data_memory::DataMemory;
use super::executable_memory::{CodeBlock, ExecutableMemory};
use crate::bytecode::executable::{Executable, PropertyLookupCacheEntryData, PropertyLookupCacheEntryType};
use crate::bytecode::executable_data::{EnvironmentLayout, ExecutableData};
use crate::gc::class::{GcCell, class_of};
use crate::gc::defer_gc::DeferGc;
use crate::interpreter::vm::Vm;
use crate::layout::cell::{CellHeader, Gc};
use crate::layout::environment::Environment;
use crate::layout::function_object::{
    DirectGetterFunction, EcmascriptFunctionObject, FunctionObject, NativeFunction, RawNativeFunction,
};
use crate::layout::object::Object;
use crate::layout::primitive_string::PrimitiveString;
use crate::layout::realm::Realm;
use crate::layout::shape::{Shape, WatchpointSet};
use crate::layout::value::Value;
use crate::runtime::common_property_names::NAMES;
use crate::runtime::ecmascript_function_object::as_ecmascript_function_object;
use crate::runtime::environment_shape::EnvironmentShape;
use crate::runtime::intrinsics::{RealmIntrinsicObjectId, RealmIntrinsicShapeId};
use crate::runtime::native_javascript_backed_function::NativeJavaScriptBackedFunction;
use crate::runtime::property_attributes::PropertyAttributes;
use crate::runtime::property_key::PropertyKey;
use crate::runtime::realm_watchpoints;
use crate::runtime::shared_function_instance_data::{ClosureCount, SharedFunctionInstanceData};
use crate::runtime::symbol::Symbol;
use crate::utf16::to_utf16_fly_string;

/// Maximum machine-code byte length kept in a cross-realm template.
const MAX_TEMPLATE_CODE_BYTES: usize = 64 * 1024;

/// Maximum embedded cell count kept in a cross-realm template.
const MAX_TEMPLATE_CELLS: usize = 256;

/// Maximum property-transition chain length recorded in a `ShapeRecipe`.
const MAX_SHAPE_RECIPE_STEPS: usize = 32;

/// Maximum prototype-chain walk depth for fingerprints and prototype-chain lookups.
const MAX_PROTO_CHAIN_DEPTH: usize = 16;

/// Counters for cross-realm JIT template capture and relinking (printed under `LIBJS_JIT=hint-stats`).
#[derive(Default)]
pub(crate) struct TemplateStats {
    pub captured: Cell<u64>,
    pub captured_zero_warmup: Cell<u64>,
    pub captured_cache_guided: Cell<u64>,
    pub skip_non_relinkable: Cell<u64>,
    pub skip_global_spec: Cell<u64>,
    pub skip_direct_call: Cell<u64>,
    pub skip_closure_sample: Cell<u64>,
    pub skip_typed_array: Cell<u64>,
    pub skip_size_limit: Cell<u64>,
    pub skip_inlined_builtin: Cell<u64>,
    pub skip_inlined_unresolved: Cell<u64>,
    pub skip_cell_unresolved: Cell<u64>,
    pub skip_cell_shape: Cell<u64>,
    pub skip_cell_object: Cell<u64>,
    pub skip_cell_js_fn: Cell<u64>,
    pub skip_cell_native_fn: Cell<u64>,
    pub skip_cell_sfd: Cell<u64>,
    pub skip_cell_exec: Cell<u64>,
    pub skip_cell_env: Cell<u64>,
    pub skip_cell_ws: Cell<u64>,
    pub skip_cell_other: Cell<u64>,
    pub skip_dep_unresolved: Cell<u64>,
    pub relink_attempts: Cell<u64>,
    pub relink_hits: Cell<u64>,
    pub relink_hits_zero_warmup: Cell<u64>,
    pub relink_hits_cache_guided: Cell<u64>,
    pub relink_miss_flags: Cell<u64>,
    pub relink_miss_inlined: Cell<u64>,
    pub relink_miss_cell: Cell<u64>,
    pub relink_miss_dep: Cell<u64>,
    pub miss_dep_stable: Cell<u64>,
    pub miss_dep_watchpoint: Cell<u64>,
    pub miss_dep_htmldda: Cell<u64>,
    pub miss_dep_aux: Cell<u64>,
    pub miss_dep_global_shadow: Cell<u64>,
    pub miss_dep_global_lookup: Cell<u64>,
    pub miss_dep_global_val: Cell<u64>,
    pub miss_dep_global_assigned: Cell<u64>,
}

fn inc(counter: &Cell<u64>) {
    counter.set(counter.get() + 1);
}

/// Per-VM scratch caches for template capture and relinking. All raw-address entries are cleared on every GC so
/// moved or freed cells can never alias.
#[derive(Default)]
pub(crate) struct TemplateCaches {
    /// Non-dictionary shape own-property fingerprint cache: `shape_ptr -> (property_count, own_fp)`.
    own_shape_fps: HashMap<usize, (u32, Option<u64>), RandomState>,
    /// Reverse lookup from cell address to `(intrinsic_holder, key, accessor_kind)` for one realm.
    intrinsic_slots_realm: usize,
    intrinsic_slots: HashMap<usize, (RealmIntrinsicObjectId, RecipePropertyKey, AccessorKind), RandomState>,
    /// Reverse lookup from cell address to global object property name for `(realm, global_shape, dict_gen)`.
    global_slots_key: (usize, usize, u32),
    global_slots: HashMap<usize, Utf16FlyString, RandomState>,
    /// Reusable machine-code patch scratch buffer for `try_relink_and_install`.
    code_scratch: Vec<u8>,
}

impl TemplateCaches {
    pub(crate) fn clear_gc_entries(&mut self) {
        self.own_shape_fps.clear();
        self.intrinsic_slots_realm = 0;
        self.intrinsic_slots.clear();
        self.global_slots_key = (0, 0, 0);
        self.global_slots.clear();
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum WellKnownSymbolId {
    AsyncDispose,
    AsyncIterator,
    Dispose,
    HasInstance,
    IsConcatSpreadable,
    Iterator,
    Match,
    MatchAll,
    Replace,
    ReplaceAll,
    Search,
    Species,
    Split,
    ToPrimitive,
    ToStringTag,
    Unscopables,
}

impl WellKnownSymbolId {
    fn find(vm: &Vm, symbol: Gc<Symbol>) -> Option<Self> {
        let syms = vm.well_known_symbols();
        if symbol == syms.async_dispose {
            Some(Self::AsyncDispose)
        } else if symbol == syms.async_iterator {
            Some(Self::AsyncIterator)
        } else if symbol == syms.dispose {
            Some(Self::Dispose)
        } else if symbol == syms.has_instance {
            Some(Self::HasInstance)
        } else if symbol == syms.is_concat_spreadable {
            Some(Self::IsConcatSpreadable)
        } else if symbol == syms.iterator {
            Some(Self::Iterator)
        } else if symbol == syms.match_ {
            Some(Self::Match)
        } else if symbol == syms.match_all {
            Some(Self::MatchAll)
        } else if symbol == syms.replace {
            Some(Self::Replace)
        } else if symbol == syms.replace_all {
            Some(Self::ReplaceAll)
        } else if symbol == syms.search {
            Some(Self::Search)
        } else if symbol == syms.species {
            Some(Self::Species)
        } else if symbol == syms.split {
            Some(Self::Split)
        } else if symbol == syms.to_primitive {
            Some(Self::ToPrimitive)
        } else if symbol == syms.to_string_tag {
            Some(Self::ToStringTag)
        } else if symbol == syms.unscopables {
            Some(Self::Unscopables)
        } else {
            None
        }
    }

    fn resolve(self, vm: &Vm) -> Gc<Symbol> {
        let syms = vm.well_known_symbols();
        match self {
            Self::AsyncDispose => syms.async_dispose,
            Self::AsyncIterator => syms.async_iterator,
            Self::Dispose => syms.dispose,
            Self::HasInstance => syms.has_instance,
            Self::IsConcatSpreadable => syms.is_concat_spreadable,
            Self::Iterator => syms.iterator,
            Self::Match => syms.match_,
            Self::MatchAll => syms.match_all,
            Self::Replace => syms.replace,
            Self::ReplaceAll => syms.replace_all,
            Self::Search => syms.search,
            Self::Species => syms.species,
            Self::Split => syms.split,
            Self::ToPrimitive => syms.to_primitive,
            Self::ToStringTag => syms.to_string_tag,
            Self::Unscopables => syms.unscopables,
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
enum RecipePropertyKey {
    String(Utf16FlyString),
    Number(u32),
    WellKnownSymbol(WellKnownSymbolId),
}

impl RecipePropertyKey {
    fn capture(vm: &Vm, key: &PropertyKey) -> Option<Self> {
        if key.is_string() {
            Some(Self::String(key.as_string().clone()))
        } else if key.is_number() {
            Some(Self::Number(key.as_number()))
        } else if key.is_symbol() {
            Some(Self::WellKnownSymbol(WellKnownSymbolId::find(vm, key.as_symbol())?))
        } else {
            None
        }
    }

    fn to_property_key(&self, vm: &Vm) -> PropertyKey {
        match self {
            Self::String(s) => PropertyKey::from(s.clone()),
            Self::Number(n) => PropertyKey::from_number(u64::from(*n)),
            Self::WellKnownSymbol(sym) => PropertyKey::from_symbol(sym.resolve(vm)),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct NativeSignature {
    is_raw_native: bool,
    entry_addr: usize,
    builtin: Option<Builtin>,
    direct_getter: Option<&'static DirectGetter>,
    is_array_iterator_next: bool,
}

impl NativeSignature {
    fn capture(vm: &Vm, cell: Gc<CellHeader>, expected_realm: Gc<Realm>) -> Option<Self> {
        let native = cell.downcast::<NativeFunction>()?;
        if native.realm() != expected_realm {
            return None;
        }
        if let Some(raw) = native.downcast::<RawNativeFunction>() {
            let entry_addr = raw.native_function(vm).map_or(0, |f| f as usize);
            let direct_getter = raw.downcast::<DirectGetterFunction>().map(|getter| getter.descriptor);
            Some(Self {
                is_raw_native: true,
                entry_addr,
                builtin: raw.builtin(),
                direct_getter,
                is_array_iterator_next: raw.is_array_prototype_next_builtin(),
            })
        } else {
            let entry_addr = native.capturing_call_entry().map_or(0, |f| f as usize);
            Some(Self {
                is_raw_native: false,
                entry_addr,
                builtin: native.builtin(),
                direct_getter: None,
                is_array_iterator_next: native.is_array_prototype_next_builtin(),
            })
        }
    }

    fn matches(&self, vm: &Vm, cell: Gc<CellHeader>, expected_realm: Gc<Realm>) -> bool {
        Self::capture(vm, cell, expected_realm).is_some_and(|actual| actual == *self)
    }
}

#[derive(Clone, PartialEq, Eq)]
enum ShapeStep {
    Put { key: RecipePropertyKey, attributes: u8 },
    NonExtensible,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ShapeRoot {
    IntrinsicShape(RealmIntrinsicShapeId),
    EmptyWithIntrinsicPrototype(RealmIntrinsicObjectId),
}

#[derive(Clone)]
struct ShapeRecipe {
    root: ShapeRoot,
    steps: Box<[ShapeStep]>,
}

#[derive(Clone)]
enum ExpectedPropertyValue {
    Native(NativeSignature),
    JsFunction { code: Weak<ExecutableData> },
    BuiltinJsFunction { name: Utf16FlyString },
    HostObject { class_addr: usize, shape_fp: Option<u64> },
    PrototypeObject { class_addr: usize, shape_fp: u64 },
}

impl ExpectedPropertyValue {
    fn capture(vm: &Vm, cell: Gc<CellHeader>, realm: Gc<Realm>) -> Option<Self> {
        Self::capture_inner(vm, cell, realm, false)
    }

    fn capture_allowing_prototype(vm: &Vm, cell: Gc<CellHeader>, realm: Gc<Realm>) -> Option<Self> {
        Self::capture_inner(vm, cell, realm, true)
    }

    fn capture_inner(vm: &Vm, cell: Gc<CellHeader>, realm: Gc<Realm>, allow_plain_prototype: bool) -> Option<Self> {
        if let Some(sig) = NativeSignature::capture(vm, cell, realm) {
            return Some(Self::Native(sig));
        }
        if let Some(obj) = cell.downcast::<Object>() {
            if let Some(func) = as_ecmascript_function_object(obj) {
                if func.realm() != Some(realm) {
                    return None;
                }
                let exec = func.shared_data().executable()?;
                return Some(Self::JsFunction {
                    code: Arc::downgrade(exec.code()),
                });
            }
            if let Some(builtin) = obj.downcast::<NativeJavaScriptBackedFunction>() {
                if builtin.realm() != realm {
                    return None;
                }
                return Some(Self::BuiltinJsFunction {
                    name: builtin.shared_data().name(),
                });
            }
            if obj.shape().realm() != realm {
                return None;
            }
            let cls = class_of(obj);
            if core::ptr::eq(cls, Object::CLASS) {
                if allow_plain_prototype
                    && obj.shape().is_prototype_shape()
                    && let Some(shape_fp) = shape_chain_fingerprint(vm, obj.shape(), realm)
                {
                    return Some(Self::PrototypeObject {
                        class_addr: core::ptr::from_ref(cls) as usize,
                        shape_fp,
                    });
                }
                return None;
            }
            let shape_fp = shape_chain_fingerprint(vm, obj.shape(), realm);
            return Some(Self::HostObject {
                class_addr: core::ptr::from_ref(cls) as usize,
                shape_fp,
            });
        }
        None
    }

    fn matches(&self, vm: &Vm, cell: Gc<CellHeader>, realm: Gc<Realm>) -> bool {
        match self {
            Self::Native(sig) => sig.matches(vm, cell, realm),
            Self::JsFunction { code } => {
                let Some(expected_code) = code.upgrade() else {
                    return false;
                };
                let Some(obj) = cell.downcast::<Object>() else {
                    return false;
                };
                let Some(func) = as_ecmascript_function_object(obj) else {
                    return false;
                };
                func.realm() == Some(realm)
                    && func
                        .shared_data()
                        .executable()
                        .is_some_and(|exec| Arc::ptr_eq(exec.code(), &expected_code))
            }
            Self::BuiltinJsFunction { name } => {
                let Some(builtin) = cell.downcast::<NativeJavaScriptBackedFunction>() else {
                    return false;
                };
                builtin.realm() == realm && builtin.shared_data().name() == *name
            }
            Self::HostObject { class_addr, shape_fp } => {
                let Some(obj) = cell.downcast::<Object>() else {
                    return false;
                };
                if obj.shape().realm() != realm || core::ptr::from_ref(class_of(obj)) as usize != *class_addr {
                    return false;
                }
                match shape_fp {
                    Some(expected_fp) => shape_chain_fingerprint(vm, obj.shape(), realm) == Some(*expected_fp),
                    None => true,
                }
            }
            Self::PrototypeObject { class_addr, shape_fp } => {
                let Some(obj) = cell.downcast::<Object>() else {
                    return false;
                };
                obj.shape().realm() == realm
                    && obj.shape().is_prototype_shape()
                    && core::ptr::from_ref(class_of(obj)) as usize == *class_addr
                    && shape_chain_fingerprint(vm, obj.shape(), realm) == Some(*shape_fp)
            }
        }
    }
}

#[derive(Clone)]
enum CapturedBindingExpected {
    Native(NativeSignature),
    JsFunction {
        code: Weak<ExecutableData>,
        flags: TemplateExecutableFlags,
    },
    UncompiledJsFunction {
        name: Utf16FlyString,
        formal_parameter_count: u32,
        strict: bool,
    },
    BuiltinJsFunction {
        name: Utf16FlyString,
    },
    Object {
        class_addr: usize,
        shape_fp: Option<u64>,
    },
}

impl CapturedBindingExpected {
    fn capture(vm: &Vm, cell: Gc<CellHeader>, realm: Gc<Realm>) -> Option<Self> {
        if let Some(sig) = NativeSignature::capture(vm, cell, realm) {
            return Some(Self::Native(sig));
        }
        let obj = cell.downcast::<Object>()?;
        if let Some(func) = as_ecmascript_function_object(obj) {
            if func.realm() != Some(realm) {
                return None;
            }
            if let Some(exec) = func.shared_data().executable() {
                return Some(Self::JsFunction {
                    code: Arc::downgrade(exec.code()),
                    flags: TemplateExecutableFlags::capture(&exec, func),
                });
            }
            let shared = func.shared_data();
            return Some(Self::UncompiledJsFunction {
                name: shared.name(),
                formal_parameter_count: shared.formal_parameter_count(),
                strict: shared.strict(),
            });
        }
        if let Some(builtin) = obj.downcast::<NativeJavaScriptBackedFunction>() {
            if builtin.realm() != realm {
                return None;
            }
            return Some(Self::BuiltinJsFunction {
                name: builtin.shared_data().name(),
            });
        }
        if obj.shape().realm() != realm {
            return None;
        }
        let shape_fp = shape_chain_fingerprint(vm, obj.shape(), realm);
        Some(Self::Object {
            class_addr: core::ptr::from_ref(class_of(obj)) as usize,
            shape_fp,
        })
    }

    fn matches(&self, vm: &Vm, cell: Gc<CellHeader>, realm: Gc<Realm>) -> bool {
        match self {
            Self::Native(sig) => sig.matches(vm, cell, realm),
            Self::JsFunction { code, flags } => {
                let Some(expected_code) = code.upgrade() else {
                    return false;
                };
                let Some(obj) = cell.downcast::<Object>() else {
                    return false;
                };
                let Some(func) = as_ecmascript_function_object(obj) else {
                    return false;
                };
                if func.realm() != Some(realm) {
                    return false;
                }
                let Some(exec) = func.shared_data().executable() else {
                    return false;
                };
                Arc::ptr_eq(exec.code(), &expected_code) && flags.matches(&exec, func)
            }
            Self::UncompiledJsFunction {
                name,
                formal_parameter_count,
                strict,
            } => {
                let Some(obj) = cell.downcast::<Object>() else {
                    return false;
                };
                let Some(func) = as_ecmascript_function_object(obj) else {
                    return false;
                };
                if func.realm() != Some(realm) {
                    return false;
                }
                let shared = func.shared_data();
                shared.name() == *name
                    && shared.formal_parameter_count() == *formal_parameter_count
                    && shared.strict() == *strict
            }
            Self::BuiltinJsFunction { name } => {
                let Some(builtin) = cell.downcast::<NativeJavaScriptBackedFunction>() else {
                    return false;
                };
                builtin.realm() == realm && builtin.shared_data().name() == *name
            }
            Self::Object { class_addr, shape_fp } => {
                let Some(obj) = cell.downcast::<Object>() else {
                    return false;
                };
                if obj.shape().realm() != realm || core::ptr::from_ref(class_of(obj)) as usize != *class_addr {
                    return false;
                }
                match shape_fp {
                    Some(expected_fp) => shape_chain_fingerprint(vm, obj.shape(), realm) == Some(*expected_fp),
                    None => obj.shape().is_dictionary(),
                }
            }
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
struct TemplateExecutableFlags {
    is_strict: bool,
    formal_parameter_count: u32,
    uses_this: bool,
    has_own_new_target: bool,
    has_instance_elements: bool,
    keeps_own_environments: bool,
    function_environment_needed: bool,
    mapped_arguments_alias_parameters: bool,
    supports_legacy_arguments: bool,
}

impl TemplateExecutableFlags {
    fn capture(executable: &Executable, function: Gc<EcmascriptFunctionObject>) -> Self {
        let shared = function.shared_data();
        Self {
            is_strict: shared.strict(),
            formal_parameter_count: shared.formal_parameter_count(),
            uses_this: shared.uses_this(),
            has_own_new_target: !shared.is_arrow_function(),
            has_instance_elements: function.fields_count() != 0 || function.private_methods_count() != 0,
            keeps_own_environments: executable.keeps_own_environments(),
            function_environment_needed: function.function_environment_needed(),
            mapped_arguments_alias_parameters: !shared.mapped_argument_names().is_empty(),
            supports_legacy_arguments: function.supports_legacy_caller_or_arguments(),
        }
    }

    fn matches(&self, executable: &Executable, function: Gc<EcmascriptFunctionObject>) -> bool {
        let shared = function.shared_data();
        self.is_strict == shared.strict()
            && self.formal_parameter_count == shared.formal_parameter_count()
            && self.uses_this == shared.uses_this()
            && self.has_own_new_target == !shared.is_arrow_function()
            && self.has_instance_elements == (function.fields_count() != 0 || function.private_methods_count() != 0)
            && self.keeps_own_environments == executable.keeps_own_environments()
            && self.function_environment_needed == function.function_environment_needed()
            && self.mapped_arguments_alias_parameters == !shared.mapped_argument_names().is_empty()
            && self.supports_legacy_arguments == function.supports_legacy_caller_or_arguments()
    }
}

#[derive(Clone)]
enum InlinedCalleeSource {
    CapturedBinding {
        caller_exec_idx: u32,
        coordinate: EnvironmentCoordinate,
    },
    CallFeedback {
        caller_exec_idx: u32,
        call_slot: u32,
        forwarded: bool,
    },
    PrototypeProperty {
        caller_exec_idx: u32,
        cache_idx: u32,
        entry_type: PropertyLookupCacheEntryType,
        property_offset: u32,
        receiver_chain_fp: u64,
        accessor_kind: AccessorKind,
    },
    GlobalObjectProperty {
        key: Utf16FlyString,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AccessorKind {
    Data,
    Getter,
    Setter,
}

#[derive(Clone)]
enum RelinkInlinedExecutable {
    Unused,
    Ecmascript {
        source: InlinedCalleeSource,
        callee_code: Weak<ExecutableData>,
        flags: TemplateExecutableFlags,
        same_script_or_module_as_root: bool,
        property_cache_sizes: Box<[u8]>,
    },
}

#[derive(Clone)]
enum WatchedSlotOwner {
    IntrinsicObject(RealmIntrinsicObjectId),
    EmbeddedCell(u32),
    ShapeProtoChain { shape_cell_idx: u32, proto_depth: u8 },
}

#[derive(Clone)]
enum WatchedSlotExpectedValue {
    EmbeddedCell(u32),
    PropertyValue(ExpectedPropertyValue),
}

#[derive(Clone)]
enum RelinkWatchpoint {
    ArrayIteratorReturn,
    IntrinsicObjectPrototypeChainValidity {
        holder_id: RealmIntrinsicObjectId,
        chain_fp: u64,
    },
    EmbeddedObjectPrototypeChainValidity {
        obj_idx: u32,
        chain_fp: u64,
    },
    EmbeddedShapePrototypeChainValidity {
        shape_cell_idx: u32,
        use_prototype: bool,
        chain_fp: u64,
    },
    WatchedSlot {
        owner: WatchedSlotOwner,
        key: RecipePropertyKey,
        expected_offset: u32,
        expected_value: WatchedSlotExpectedValue,
    },
}

#[derive(Clone)]
enum RelinkCell {
    // Pass 0: zero-warmup direct / intrinsic / deterministic cells
    TargetRealm,
    TargetExecutable,
    TargetFunction,
    TargetFunctionSharedData,
    TargetFunctionEnvironment,
    GlobalDeclarativeEnvironment,
    ExecutableConstant {
        exec_idx: u32,
        const_idx: u32,
    },
    ExecutableSharedFunctionData {
        exec_idx: u32,
        sfd_idx: u32,
        mark_many_closures: bool,
    },
    IntrinsicObject(RealmIntrinsicObjectId),
    IntrinsicShape(RealmIntrinsicShapeId),
    IntrinsicObjectShape {
        holder: RealmIntrinsicObjectId,
        shape_fp: u64,
    },
    ThrowTypeErrorAccessor,
    ArrayIteratorReturnWatchpoint,
    ArrayIteratorNextBuiltin,
    WellKnownSymbol(WellKnownSymbolId),
    PrimitiveString(Utf16FlyString),
    EnvironmentShape {
        cache_idx: Option<u32>,
        layout: Arc<EnvironmentLayout>,
    },
    IntrinsicProperty {
        holder: RealmIntrinsicObjectId,
        key: RecipePropertyKey,
        accessor_kind: AccessorKind,
        expected: ExpectedPropertyValue,
    },
    GlobalObjectProperty {
        key: Utf16FlyString,
        expected: ExpectedPropertyValue,
    },
    CapturedBinding {
        exec_idx: u32,
        coordinate: EnvironmentCoordinate,
        expected: CapturedBindingExpected,
    },
    ShapeRecipe(ShapeRecipe),

    // Pass 1: cache-guided cells (populated after 1-2 profiling calls in target realm)
    InlinedCalleeFunction(u32),
    InlinedCalleeExecutable(u32),
    InlinedCalleeSharedData(u32),
    InlinedCalleeEnvironment(u32),
    PropertyCacheShape {
        exec_idx: u32,
        cache_idx: u32,
        entry_type: PropertyLookupCacheEntryType,
        property_offset: u32,
        writes_data_property: bool,
        is_new_shape: bool,
        chain_fp: u64,
    },
    PropertyCachePrototype {
        exec_idx: u32,
        cache_idx: u32,
        entry_type: PropertyLookupCacheEntryType,
        property_offset: u32,
        receiver_chain_fp: u64,
        proto_shape_fp: u64,
    },
    CallFeedbackNative {
        exec_idx: u32,
        call_slot: u32,
        forwarded: bool,
        signature: NativeSignature,
    },
    CallFeedbackJsFunction {
        exec_idx: u32,
        call_slot: u32,
        forwarded: bool,
        expected_code: Weak<ExecutableData>,
        flags: TemplateExecutableFlags,
    },
    CallFeedbackJsFunctionSharedData {
        exec_idx: u32,
        call_slot: u32,
        forwarded: bool,
        expected_code: Weak<ExecutableData>,
        flags: TemplateExecutableFlags,
    },
    PropertyCacheKey {
        exec_idx: u32,
        cache_idx: u32,
        key: RecipePropertyKey,
    },

    // Pass 2: cells derived from an earlier resolved embedded cell
    JsFunctionExecutable {
        func_cell_idx: u32,
        expected_code: Weak<ExecutableData>,
    },
    JsFunctionSharedData(u32),
    JsFunctionEnvironment(u32),
    SharedDataExecutable {
        sfd_cell_idx: u32,
        expected_code: Weak<ExecutableData>,
    },
    ShapeFromBase {
        base_cell_idx: u32,
        steps: Box<[ShapeStep]>,
    },
    ShapeFromPrototypeCell {
        proto_cell_idx: u32,
        steps: Box<[ShapeStep]>,
    },
    ShapePrototype {
        shape_cell_idx: u32,
        proto_shape_fp: u64,
    },
    ObjectShape {
        object_cell_idx: u32,
        shape_fp: u64,
    },
    ShapeProtoChainProperty {
        shape_cell_idx: u32,
        proto_depth: u8,
        key: RecipePropertyKey,
        expected_offset: u32,
        accessor_kind: AccessorKind,
        expected: ExpectedPropertyValue,
    },
    ObjectSlotProperty {
        holder_cell_idx: u32,
        key: RecipePropertyKey,
        expected_offset: u32,
        accessor_kind: AccessorKind,
        expected: ExpectedPropertyValue,
    },
    Watchpoint(RelinkWatchpoint),
}

impl RelinkCell {
    fn requires_profiling(&self) -> bool {
        match self {
            Self::InlinedCalleeFunction(_)
            | Self::InlinedCalleeExecutable(_)
            | Self::InlinedCalleeSharedData(_)
            | Self::InlinedCalleeEnvironment(_)
            | Self::PropertyCacheShape { .. }
            | Self::PropertyCachePrototype { .. }
            | Self::CallFeedbackNative { .. }
            | Self::CallFeedbackJsFunction { .. }
            | Self::CallFeedbackJsFunctionSharedData { .. }
            | Self::PropertyCacheKey { .. } => true,
            Self::ExecutableConstant { exec_idx, .. }
            | Self::ExecutableSharedFunctionData { exec_idx, .. }
            | Self::CapturedBinding { exec_idx, .. } => *exec_idx > 0,
            _ => false,
        }
    }
}

#[derive(Clone)]
enum GlobalGuardValue {
    EmbeddedCell { cell_idx: u32, tag_mask: u64 },
    IntrinsicObject(RealmIntrinsicObjectId),
    PropertyValue(ExpectedPropertyValue),
    PrimitiveBits(u64),
}

#[derive(Clone)]
struct GlobalPropertyGuard {
    key: Utf16FlyString,
    expected: GlobalGuardValue,
}

#[derive(Clone)]
enum RelinkDependency {
    NoHtmlDdaObjects,
    StableShapeEmbedded(u32),
    StableShapeAux(u32),
    Watchpoint(RelinkWatchpoint),
}

/// GC-free compiled JIT template shared across realms via `ExecutableData`.
pub(crate) struct JitTemplate {
    owner: Weak<()>,
    code: Box<[u8]>,
    data_offset: u32,
    site_index_frame_offset: i32,
    register_dump_frame_offset: i32,
    has_array_iterator_watchpoints: bool,
    tables: Box<[u32]>,
    layout: Layout,
    relocations: Box<[Relocation]>,
    executable_addresses: Box<[(u32, ExecutableAddress)]>,
    source_cell_addresses: Box<[u64]>,
    cells: Box<[RelinkCell]>,
    aux_cells: Box<[RelinkCell]>,
    dependencies: Box<[RelinkDependency]>,
    global_property_guards: Box<[GlobalPropertyGuard]>,
    has_global_declarations_dependency: bool,
    inlined_executables: Box<[RelinkInlinedExecutable]>,
    root_flags: TemplateExecutableFlags,
    root_property_cache_sizes: Box<[u8]>,
    requires_profiling_calls: bool,
    had_hit: AtomicBool,
    consecutive_misses: AtomicU8,
}

const _: () = {
    fn assert_send_sync<T: Send + Sync>() {}
    let _ = assert_send_sync::<JitTemplate>;
};

impl JitTemplate {
    pub(crate) fn requires_profiling_calls(&self) -> bool {
        self.requires_profiling_calls
    }

    pub(crate) fn memory_size(&self) -> usize {
        size_of::<Self>()
            + self.code.len()
            + self.tables.len() * size_of::<u32>()
            + self.relocations.len() * size_of::<Relocation>()
            + size_of_val(&*self.executable_addresses)
            + self.source_cell_addresses.len() * size_of::<u64>()
            + self.cells.len() * size_of::<RelinkCell>()
            + self.aux_cells.len() * size_of::<RelinkCell>()
            + self.dependencies.len() * size_of::<RelinkDependency>()
            + self.global_property_guards.len() * size_of::<GlobalPropertyGuard>()
            + self.inlined_executables.len() * size_of::<RelinkInlinedExecutable>()
            + self.root_property_cache_sizes.len()
    }
}

fn note_relink_miss(target_executable: &Executable, template: &JitTemplate) {
    if !template.had_hit.load(Ordering::Relaxed) {
        let misses = template
            .consecutive_misses
            .fetch_add(1, Ordering::Relaxed)
            .saturating_add(1);
        if misses >= 4 {
            target_executable.code().clear_jit_template();
            target_executable.code().mark_jit_template_skipped();
        }
    }
}

#[inline]
fn fnv_mix(mut hash: u64, value: u64) -> u64 {
    hash ^= value;
    hash.wrapping_mul(0x0000_0100_0000_01b3)
}

#[inline]
fn fnv_mix_fly_string(mut hash: u64, string: &Utf16FlyString) -> u64 {
    match string.as_units() {
        Utf16StringUnits::Ascii(bytes) | Utf16StringUnits::Latin1(bytes) => {
            hash = fnv_mix(hash, bytes.len() as u64);
            let mut chunks = bytes.chunks_exact(8);
            for chunk in &mut chunks {
                let word = u64::from_le_bytes(chunk.try_into().expect("8-byte chunk"));
                hash = fnv_mix(hash, word);
            }
            let rem = chunks.remainder();
            if !rem.is_empty() {
                let mut tail = 0u64;
                for (i, &b) in rem.iter().enumerate() {
                    tail |= u64::from(b) << (i * 8);
                }
                hash = fnv_mix(hash, tail);
            }
            hash
        }
        Utf16StringUnits::Utf16(units) => {
            hash = fnv_mix(hash, (units.len() as u64) | (1u64 << 63));
            let mut chunks = units.chunks_exact(4);
            for chunk in &mut chunks {
                let word = u64::from(chunk[0])
                    | (u64::from(chunk[1]) << 16)
                    | (u64::from(chunk[2]) << 32)
                    | (u64::from(chunk[3]) << 48);
                hash = fnv_mix(hash, word);
            }
            let rem = chunks.remainder();
            if !rem.is_empty() {
                let mut tail = 0u64;
                for (i, &u) in rem.iter().enumerate() {
                    tail |= u64::from(u) << (i * 16);
                }
                hash = fnv_mix(hash, tail);
            }
            hash
        }
    }
}

fn fnv_mix_property_key(vm: &Vm, hash: u64, key: &PropertyKey) -> Option<u64> {
    if key.is_string() {
        Some(fnv_mix_fly_string(fnv_mix(hash, 1), key.as_string()))
    } else if key.is_number() {
        Some(fnv_mix(fnv_mix(hash, 2), u64::from(key.as_number())))
    } else if key.is_symbol() {
        let id = WellKnownSymbolId::find(vm, key.as_symbol())?;
        Some(fnv_mix(fnv_mix(hash, 3), id as u64))
    } else {
        None
    }
}

fn shape_own_fingerprint(vm: &Vm, shape: Gc<Shape>) -> Option<u64> {
    if shape.is_dictionary() {
        return None;
    }
    let key = shape.as_ptr() as usize;
    let property_count = shape.property_count();
    if let Some(&(cached_count, cached_fp)) = vm.jit.template_caches.borrow().own_shape_fps.get(&key)
        && cached_count == property_count
    {
        return cached_fp;
    }
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let flags = u64::from(shape.is_non_extensible())
        | (u64::from(shape.has_parameter_map()) << 1)
        | (u64::from(shape.is_prototype_shape()) << 2);
    hash = fnv_mix(hash, flags);
    hash = fnv_mix(hash, u64::from(property_count));
    let mut ok = true;
    shape.for_each_property_in_insertion_order(|key, metadata| {
        let Some(next) = fnv_mix_property_key(vm, hash, key) else {
            ok = false;
            return ControlFlow::Break(());
        };
        hash = fnv_mix(
            next,
            (u64::from(metadata.offset) << 8) | u64::from(metadata.attributes.bits()),
        );
        ControlFlow::Continue(())
    });
    let result = ok.then_some(hash);
    vm.jit
        .template_caches
        .borrow_mut()
        .own_shape_fps
        .insert(key, (property_count, result));
    result
}

#[inline]
fn fnv_mix_shape_own(vm: &Vm, hash: u64, shape: Gc<Shape>) -> Option<u64> {
    Some(fnv_mix(hash, shape_own_fingerprint(vm, shape)?))
}

/// Computes a structural fingerprint of `shape` and its entire prototype chain (property names, offsets, attributes,
/// prototype `CellClass` identities, intrinsic IDs, and `@@toStringTag` values). Returns `None` for dictionary shapes
/// or shapes containing non-well-known symbol keys.
fn shape_chain_fingerprint(vm: &Vm, shape: Gc<Shape>, realm: Gc<Realm>) -> Option<u64> {
    if shape.realm() != realm {
        return None;
    }
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    hash = fnv_mix_shape_own(vm, hash, shape)?;
    let intrinsics = realm.intrinsics();
    let to_string_tag_key = PropertyKey::from_symbol(vm.well_known_symbols().to_string_tag);
    let mut current_proto = shape.prototype();
    let mut depth = 0usize;
    while let Some(proto) = current_proto {
        if depth >= MAX_PROTO_CHAIN_DEPTH {
            return None;
        }
        depth += 1;
        let proto_shape = proto.shape();
        if proto_shape.realm() != realm {
            return None;
        }
        hash = fnv_mix(hash, 0x9e37_79b9_7f4a_7c15);
        hash = fnv_mix(hash, core::ptr::from_ref(class_of(proto)) as usize as u64);
        if let Some(id) = intrinsics.find_intrinsic_object(proto.upcast()) {
            hash = fnv_mix(hash, 0x517c_c1b7_2722_0a95 ^ (id as u64));
        }
        hash = fnv_mix_shape_own(vm, hash, proto_shape)?;
        if let Some(meta) = proto_shape.lookup(&to_string_tag_key) {
            let val = proto.get_direct(meta.offset);
            if val.is_string() {
                let fly = to_utf16_fly_string(val.as_string().utf16_string_in_place());
                hash = fnv_mix_fly_string(fnv_mix(hash, 0x7461_6721), &fly);
            }
        }
        current_proto = proto_shape.prototype();
    }
    Some(fnv_mix(hash, depth as u64))
}

/// Walks `shape.previous()` backwards to build a deterministic `ShapeRecipe` from an intrinsic root.
fn capture_shape_recipe(vm: &Vm, shape: Gc<Shape>, realm: Gc<Realm>) -> Option<ShapeRecipe> {
    if shape.is_dictionary() || shape.is_prototype_shape() || shape.has_parameter_map() || shape.realm() != realm {
        return None;
    }
    let intrinsics = realm.intrinsics();
    let mut reversed_steps = Vec::new();
    let mut cur = shape;
    loop {
        if let Some(id) = intrinsics.find_intrinsic_shape(cur) {
            reversed_steps.reverse();
            return Some(ShapeRecipe {
                root: ShapeRoot::IntrinsicShape(id),
                steps: reversed_steps.into_boxed_slice(),
            });
        }
        let Some(prev) = cur.previous() else {
            if cur.property_count() == 0 && !cur.is_non_extensible() {
                let proto = cur.prototype()?;
                let proto_id = intrinsics.find_intrinsic_object(proto.upcast())?;
                reversed_steps.reverse();
                return Some(ShapeRecipe {
                    root: ShapeRoot::EmptyWithIntrinsicPrototype(proto_id),
                    steps: reversed_steps.into_boxed_slice(),
                });
            }
            return None;
        };
        if reversed_steps.len() >= MAX_SHAPE_RECIPE_STEPS || prev.is_dictionary() || prev.is_prototype_shape() {
            return None;
        }
        if cur.prototype() != prev.prototype() {
            return None;
        }
        if cur.is_non_extensible() && !prev.is_non_extensible() && cur.property_count() == prev.property_count() {
            reversed_steps.push(ShapeStep::NonExtensible);
        } else if cur.is_non_extensible() == prev.is_non_extensible()
            && cur.property_count() == prev.property_count() + 1
        {
            let added_offset = prev.property_count();
            let key = cur.property_key_at_offset(added_offset)?;
            let meta = cur.property_metadata_at_offset(added_offset)?;
            let recipe_key = RecipePropertyKey::capture(vm, &key)?;
            reversed_steps.push(ShapeStep::Put {
                key: recipe_key,
                attributes: meta.attributes.bits(),
            });
        } else {
            return None;
        }
        cur = prev;
    }
}

/// Checks whether `shape` is a pure transition chain starting from `base_shape`.
fn capture_shape_steps_from(vm: &Vm, shape: Gc<Shape>, base_shape: Gc<Shape>) -> Option<Box<[ShapeStep]>> {
    if shape == base_shape
        || shape.is_dictionary()
        || shape.is_prototype_shape()
        || shape.prototype() != base_shape.prototype()
    {
        return None;
    }
    let mut reversed_steps = Vec::new();
    let mut cur = shape;
    while cur != base_shape {
        let prev = cur.previous()?;
        if reversed_steps.len() >= MAX_SHAPE_RECIPE_STEPS || prev.is_dictionary() || prev.is_prototype_shape() {
            return None;
        }
        if cur.prototype() != prev.prototype() {
            return None;
        }
        if cur.is_non_extensible() && !prev.is_non_extensible() && cur.property_count() == prev.property_count() {
            reversed_steps.push(ShapeStep::NonExtensible);
        } else if cur.is_non_extensible() == prev.is_non_extensible()
            && cur.property_count() == prev.property_count() + 1
        {
            let added_offset = prev.property_count();
            let key = cur.property_key_at_offset(added_offset)?;
            let meta = cur.property_metadata_at_offset(added_offset)?;
            let recipe_key = RecipePropertyKey::capture(vm, &key)?;
            reversed_steps.push(ShapeStep::Put {
                key: recipe_key,
                attributes: meta.attributes.bits(),
            });
        } else {
            return None;
        }
        cur = prev;
    }
    reversed_steps.reverse();
    Some(reversed_steps.into_boxed_slice())
}

/// Checks whether `shape` is a pure transition chain starting from an empty shape whose prototype is `proto`.
fn capture_shape_steps_from_empty_proto(vm: &Vm, shape: Gc<Shape>, proto: Gc<Object>) -> Option<Box<[ShapeStep]>> {
    if shape.is_dictionary()
        || shape.is_prototype_shape()
        || shape.has_parameter_map()
        || shape.prototype() != Some(proto)
    {
        return None;
    }
    let mut reversed_steps = Vec::new();
    let mut cur = shape;
    loop {
        if cur.previous().is_none() {
            if cur.property_count() == 0 && !cur.is_non_extensible() && cur.prototype() == Some(proto) {
                reversed_steps.reverse();
                return Some(reversed_steps.into_boxed_slice());
            }
            return None;
        }
        let prev = cur.previous()?;
        if reversed_steps.len() >= MAX_SHAPE_RECIPE_STEPS || prev.is_dictionary() || prev.is_prototype_shape() {
            return None;
        }
        if cur.prototype() != prev.prototype() {
            return None;
        }
        if cur.is_non_extensible() && !prev.is_non_extensible() && cur.property_count() == prev.property_count() {
            reversed_steps.push(ShapeStep::NonExtensible);
        } else if cur.is_non_extensible() == prev.is_non_extensible()
            && cur.property_count() == prev.property_count() + 1
        {
            let added_offset = prev.property_count();
            let key = cur.property_key_at_offset(added_offset)?;
            let meta = cur.property_metadata_at_offset(added_offset)?;
            let recipe_key = RecipePropertyKey::capture(vm, &key)?;
            reversed_steps.push(ShapeStep::Put {
                key: recipe_key,
                attributes: meta.attributes.bits(),
            });
        } else {
            return None;
        }
        cur = prev;
    }
}

fn replay_shape_steps(vm: &Vm, mut shape: Gc<Shape>, steps: &[ShapeStep]) -> Option<Gc<Shape>> {
    for step in steps {
        match step {
            ShapeStep::Put { key, attributes } => {
                let prop_key = key.to_property_key(vm);
                shape = shape.create_put_transition(vm, &prop_key, PropertyAttributes::new(*attributes));
            }
            ShapeStep::NonExtensible => {
                if shape.is_non_extensible() || shape.is_dictionary() {
                    return None;
                }
                shape = shape.create_non_extensible_transition(vm);
            }
        }
    }
    Some(shape)
}

fn array_iterator_next_builtin(vm: &Vm, realm: Gc<Realm>) -> Option<Gc<FunctionObject>> {
    let next = realm
        .array_iterator_prototype()
        .get_without_side_effects(vm, &NAMES.next);
    if !next.is_function() {
        return None;
    }
    let next = next.as_function();
    (next.as_native_function().is_some() && next.is_array_prototype_next_builtin()).then_some(next)
}

fn find_used_snapshot_executables(artifact: Artifact<'_>, count: usize) -> Vec<bool> {
    let mut used = vec![false; count];
    if !used.is_empty() {
        used[0] = true;
    }
    for site in artifact.sites() {
        for frame in site.frames() {
            let idx = frame.executable() as usize;
            if idx < used.len() {
                used[idx] = true;
            }
        }
    }
    used
}

fn match_prototype_property_entry(
    entry: &PropertyLookupCacheEntryData,
    target_cell: Gc<CellHeader>,
) -> Option<AccessorKind> {
    if !matches!(
        entry.entry_type,
        PropertyLookupCacheEntryType::GetPropertyInPrototypeChain
            | PropertyLookupCacheEntryType::ChangePropertyInPrototypeChain
    ) {
        return None;
    }
    let proto = entry.prototype?;
    if proto.shape().is_dictionary() || entry.property_offset >= proto.shape().property_count() {
        return None;
    }
    let val = proto.get_direct(entry.property_offset);
    if val.is_cell() && val.as_cell() == target_cell {
        return Some(AccessorKind::Data);
    }
    if val.is_accessor() {
        let acc = val.as_accessor();
        if acc
            .getter_if_made()
            .is_some_and(|g| g.upcast::<CellHeader>() == target_cell)
        {
            return Some(AccessorKind::Getter);
        }
        if acc
            .setter_if_made()
            .is_some_and(|s| s.upcast::<CellHeader>() == target_cell)
        {
            return Some(AccessorKind::Setter);
        }
    }
    None
}

fn extract_prototype_property_cell(proto: Gc<Object>, offset: u32, kind: AccessorKind) -> Option<Gc<CellHeader>> {
    if proto.shape().is_dictionary() || offset >= proto.shape().property_count() {
        return None;
    }
    let val = proto.get_direct(offset);
    match kind {
        AccessorKind::Data => val.is_cell().then(|| val.as_cell()),
        AccessorKind::Getter => val
            .is_accessor()
            .then(|| val.as_accessor().getter_if_made().map(Gc::upcast))?,
        AccessorKind::Setter => val
            .is_accessor()
            .then(|| val.as_accessor().setter_if_made().map(Gc::upcast))?,
    }
}

fn find_inlined_callee_source(
    vm: &Vm,
    callee_func: Gc<EcmascriptFunctionObject>,
    callee_idx: usize,
    source_function: Gc<EcmascriptFunctionObject>,
    snapshot_entries: &[SnapshotExecutable],
    resolved_so_far: &[bool],
    source_realm: Gc<Realm>,
) -> Option<InlinedCalleeSource> {
    let target_cell = callee_func.upcast::<CellHeader>();
    // Prefer zero-warmup captured lexical bindings on already-resolved callers first!
    for caller_idx in 0..callee_idx {
        if !resolved_so_far[caller_idx] {
            continue;
        }
        let caller_func = if caller_idx == 0 {
            Some(source_function)
        } else if let Some(InlinedFunction::Ecmascript(f)) = snapshot_entries[caller_idx].function {
            Some(f)
        } else {
            None
        };
        if let Some(caller_func) = caller_func
            && let Some(coord) =
                find_captured_binding_coordinate(&snapshot_entries[caller_idx].executable, caller_func, target_cell)
        {
            return Some(InlinedCalleeSource::CapturedBinding {
                caller_exec_idx: caller_idx as u32,
                coordinate: coord,
            });
        }
    }
    // Search already-resolved caller executables (including root 0) in order so resolution order is strictly acyclic.
    for caller_idx in 0..callee_idx {
        if !resolved_so_far[caller_idx] {
            continue;
        }
        let caller_exec = snapshot_entries[caller_idx].executable;
        if let Some(feedback) = caller_exec.feedback() {
            for (slot_idx, call) in feedback.call_sites().enumerate() {
                if call.target() == Some(target_cell) {
                    return Some(InlinedCalleeSource::CallFeedback {
                        caller_exec_idx: caller_idx as u32,
                        call_slot: slot_idx as u32,
                        forwarded: false,
                    });
                }
                if call.forwarded_target() == Some(target_cell) {
                    return Some(InlinedCalleeSource::CallFeedback {
                        caller_exec_idx: caller_idx as u32,
                        call_slot: slot_idx as u32,
                        forwarded: true,
                    });
                }
            }
        }
        for (cache_idx, cache) in caller_exec.property_lookup_caches().iter().enumerate() {
            for entry in cache.entries() {
                if let Some(accessor_kind) = match_prototype_property_entry(&entry, target_cell)
                    && let Some(shape_key) = entry.shape
                    && let Some(receiver_chain_fp) = shape_chain_fingerprint(vm, shape_key.shape, source_realm)
                {
                    return Some(InlinedCalleeSource::PrototypeProperty {
                        caller_exec_idx: caller_idx as u32,
                        cache_idx: cache_idx as u32,
                        entry_type: entry.entry_type,
                        property_offset: entry.property_offset,
                        receiver_chain_fp,
                        accessor_kind,
                    });
                }
            }
        }
    }
    // Check global object unassigned properties (e.g. top-level `function helper() {}`).
    let global_object = source_realm.global_object();
    let mut global_key = None;
    global_object.shape().for_each_property_in_insertion_order(|key, meta| {
        if key.is_string() {
            let val = global_object.get_direct(meta.offset);
            if val.is_cell() && val.as_cell() == target_cell {
                global_key = Some(key.as_string().clone());
                return ControlFlow::Break(());
            }
        }
        ControlFlow::Continue(())
    });
    if let Some(key) = global_key {
        return Some(InlinedCalleeSource::GlobalObjectProperty { key });
    }
    None
}

fn read_captured_binding_cell(
    function: Gc<EcmascriptFunctionObject>,
    coordinate: EnvironmentCoordinate,
) -> Option<Gc<CellHeader>> {
    let mut env = function.environment();
    for _ in 0..coordinate.hops {
        env = env.and_then(|e| e.outer_environment());
    }
    let env = env?;
    let decl = env.as_declarative_environment()?;
    if (coordinate.index as usize) >= decl.binding_count.get() as usize {
        return None;
    }
    let val = decl.get_initialized_binding_value_direct(coordinate.index as usize);
    val.is_cell().then(|| val.as_cell())
}

fn find_captured_binding_coordinate(
    executable: &Executable,
    function: Gc<EcmascriptFunctionObject>,
    target_cell: Gc<CellHeader>,
) -> Option<EnvironmentCoordinate> {
    if function.allocates_function_environment() || executable.code().captured_bindings_known_empty() {
        return None;
    }
    let loads = executable
        .jit_state_if_created()
        .and_then(|s| s.captured_binding_loads.get().cloned())
        .or_else(|| executable.code().cached_captured_binding_loads())?;
    for &(coord, _) in &*loads {
        if read_captured_binding_cell(function, coord) == Some(target_cell) {
            return Some(coord);
        }
    }
    None
}

fn find_in_intrinsic_holder_slots(
    vm: &Vm,
    source_realm: Gc<Realm>,
    target_cell: Gc<CellHeader>,
) -> Option<(
    RealmIntrinsicObjectId,
    RecipePropertyKey,
    AccessorKind,
    ExpectedPropertyValue,
)> {
    let expected = ExpectedPropertyValue::capture(vm, target_cell, source_realm)?;
    let realm_key = source_realm.as_ptr() as usize;
    let intrinsics = source_realm.intrinsics();
    {
        let mut caches = vm.jit.template_caches.borrow_mut();
        if caches.intrinsic_slots_realm != realm_key {
            caches.intrinsic_slots_realm = realm_key;
            caches.intrinsic_slots.clear();
            let slots = &mut caches.intrinsic_slots;
            intrinsics.find_in_created_intrinsic_holders::<()>(|holder_id, holder| {
                // GlobalObject is handled separately with explicit GlobalObjectProperty guards.
                if holder_id == RealmIntrinsicObjectId::GlobalObject {
                    return None;
                }
                let shape = holder.shape();
                shape.for_each_property_in_insertion_order(|key, meta| {
                    let val = holder.get_direct(meta.offset);
                    if val.is_cell() {
                        let cell_addr = val.as_cell().as_ptr() as usize;
                        if !slots.contains_key(&cell_addr)
                            && let Some(recipe_key) = RecipePropertyKey::capture(vm, key)
                        {
                            slots.insert(cell_addr, (holder_id, recipe_key, AccessorKind::Data));
                        }
                    } else if val.is_accessor() {
                        let acc = val.as_accessor();
                        if let Some(g) = acc.getter_if_made() {
                            let cell_addr = g.as_ptr() as usize;
                            if !slots.contains_key(&cell_addr)
                                && let Some(recipe_key) = RecipePropertyKey::capture(vm, key)
                            {
                                slots.insert(cell_addr, (holder_id, recipe_key, AccessorKind::Getter));
                            }
                        }
                        if let Some(s) = acc.setter_if_made() {
                            let cell_addr = s.as_ptr() as usize;
                            if !slots.contains_key(&cell_addr)
                                && let Some(recipe_key) = RecipePropertyKey::capture(vm, key)
                            {
                                slots.insert(cell_addr, (holder_id, recipe_key, AccessorKind::Setter));
                            }
                        }
                    }
                    ControlFlow::Continue(())
                });
                None
            });
        }
    }
    let cached = vm
        .jit
        .template_caches
        .borrow()
        .intrinsic_slots
        .get(&(target_cell.as_ptr() as usize))
        .cloned()?;
    let (holder_id, key, kind) = cached;
    let holder = intrinsics.resolve_intrinsic_object(vm, holder_id)?;
    let meta = holder.shape().lookup(&key.to_property_key(vm))?;
    if extract_prototype_property_cell(holder, meta.offset, kind) == Some(target_cell) {
        return Some((holder_id, key, kind, expected));
    }
    None
}

fn find_on_global_object(
    vm: &Vm,
    source_realm: Gc<Realm>,
    target_cell: Gc<CellHeader>,
) -> Option<(Utf16FlyString, ExpectedPropertyValue)> {
    let expected = ExpectedPropertyValue::capture(vm, target_cell, source_realm)?;
    let global_object = source_realm.global_object();
    let global_shape = global_object.shape();
    let cache_key = (
        source_realm.as_ptr() as usize,
        global_shape.as_ptr() as usize,
        global_shape.dictionary_generation(),
    );
    {
        let mut caches = vm.jit.template_caches.borrow_mut();
        if caches.global_slots_key != cache_key {
            caches.global_slots_key = cache_key;
            caches.global_slots.clear();
            let slots = &mut caches.global_slots;
            global_shape.for_each_property_in_insertion_order(|key, meta| {
                if key.is_string() {
                    let val = global_object.get_direct(meta.offset);
                    if val.is_cell() {
                        slots
                            .entry(val.as_cell().as_ptr() as usize)
                            .or_insert_with(|| key.as_string().clone());
                    }
                }
                ControlFlow::Continue(())
            });
        }
    }
    let found = vm
        .jit
        .template_caches
        .borrow()
        .global_slots
        .get(&(target_cell.as_ptr() as usize))
        .cloned()?;
    let meta = global_shape.lookup(&PropertyKey::from(found.clone()))?;
    let val = global_object.get_direct(meta.offset);
    (val.is_cell() && val.as_cell() == target_cell).then_some((found, expected))
}

fn classify_watchpoint(
    vm: &Vm,
    ws: Gc<WatchpointSet>,
    source_realm: Gc<Realm>,
    embedded_cells: &[Gc<CellHeader>],
    classified: &[Option<RelinkCell>],
) -> Option<RelinkWatchpoint> {
    if source_realm.array_iterator_return_watchpoint_set.get() == Some(ws) {
        return Some(RelinkWatchpoint::ArrayIteratorReturn);
    }
    // 1. Prototype chain validity of an embedded Shape or its prototype, or an embedded Object.
    for (idx, &cell) in embedded_cells.iter().enumerate() {
        if classified[idx].is_none() {
            continue;
        }
        if let Some(shape) = cell.downcast::<Shape>() {
            if shape.prototype_chain_validity() == Some(ws) {
                return Some(RelinkWatchpoint::EmbeddedShapePrototypeChainValidity {
                    shape_cell_idx: idx as u32,
                    use_prototype: false,
                    chain_fp: shape_chain_fingerprint(vm, shape, source_realm)?,
                });
            }
            if let Some(proto) = shape.prototype()
                && proto.shape().prototype_chain_validity() == Some(ws)
            {
                return Some(RelinkWatchpoint::EmbeddedShapePrototypeChainValidity {
                    shape_cell_idx: idx as u32,
                    use_prototype: true,
                    chain_fp: shape_chain_fingerprint(vm, proto.shape(), source_realm)?,
                });
            }
        }
        if let Some(obj) = cell.downcast::<Object>()
            && obj.shape().prototype_chain_validity() == Some(ws)
        {
            return Some(RelinkWatchpoint::EmbeddedObjectPrototypeChainValidity {
                obj_idx: idx as u32,
                chain_fp: shape_chain_fingerprint(vm, obj.shape(), source_realm)?,
            });
        }
    }
    // 2. Prototype chain validity of an already-created intrinsic holder object.
    let intrinsics = source_realm.intrinsics();
    if let Some((holder_id, shape)) = intrinsics.find_in_created_intrinsic_holders(|id, holder| {
        (holder.shape().prototype_chain_validity() == Some(ws)).then_some((id, holder.shape()))
    }) {
        return Some(RelinkWatchpoint::IntrinsicObjectPrototypeChainValidity {
            holder_id,
            chain_fp: shape_chain_fingerprint(vm, shape, source_realm)?,
        });
    }

    let make_watched_slot = |owner: WatchedSlotOwner, owner_obj: Gc<Object>, offset: u32| -> Option<RelinkWatchpoint> {
        let key = owner_obj.shape().property_key_at_offset(offset)?;
        let recipe_key = RecipePropertyKey::capture(vm, &key)?;
        let val = owner_obj.get_direct(offset);
        if !val.is_cell() {
            return None;
        }
        let val_cell = val.as_cell();
        let expected_value = if let Some(val_idx) = embedded_cells
            .iter()
            .enumerate()
            .find_map(|(i, &c)| (classified[i].is_some() && c == val_cell).then_some(i as u32))
        {
            WatchedSlotExpectedValue::EmbeddedCell(val_idx)
        } else {
            WatchedSlotExpectedValue::PropertyValue(ExpectedPropertyValue::capture(vm, val_cell, source_realm)?)
        };
        Some(RelinkWatchpoint::WatchedSlot {
            owner,
            key: recipe_key,
            expected_offset: offset,
            expected_value,
        })
    };

    // 3. Watched slot on an already-created intrinsic holder (e.g., String.prototype, Array.prototype, Math).
    if let Some((holder_id, holder_obj, offset)) = intrinsics.find_in_created_intrinsic_holders(|id, holder| {
        holder
            .shape()
            .find_watched_slot_offset(ws)
            .map(|offset| (id, holder, offset))
    }) {
        return make_watched_slot(WatchedSlotOwner::IntrinsicObject(holder_id), holder_obj, offset);
    }
    // 4. Watched slot on an embedded Object.
    for (idx, &cell) in embedded_cells.iter().enumerate() {
        if classified[idx].is_none() {
            continue;
        }
        if let Some(obj) = cell.downcast::<Object>()
            && let Some(offset) = obj.shape().find_watched_slot_offset(ws)
        {
            return make_watched_slot(WatchedSlotOwner::EmbeddedCell(idx as u32), obj, offset);
        }
    }
    // 5. Watched slot on a prototype along the prototype chain of an embedded Shape (covers prototypes DCE'd from embedded_cells).
    for (idx, &cell) in embedded_cells.iter().enumerate() {
        if classified[idx].is_none() {
            continue;
        }
        let Some(shape) = cell.downcast::<Shape>() else {
            continue;
        };
        let mut proto = shape.prototype();
        let mut depth = 0u8;
        while let Some(p) = proto {
            if usize::from(depth) >= MAX_PROTO_CHAIN_DEPTH {
                break;
            }
            if let Some(offset) = p.shape().find_watched_slot_offset(ws) {
                return make_watched_slot(
                    WatchedSlotOwner::ShapeProtoChain {
                        shape_cell_idx: idx as u32,
                        proto_depth: depth,
                    },
                    p,
                    offset,
                );
            }
            proto = p.shape().prototype();
            depth += 1;
        }
    }
    None
}

/// Attempts to capture a cross-realm relinkable `JitTemplate` from a freshly compiled function.
#[allow(clippy::too_many_arguments)]
pub(crate) fn capture_template(
    vm: &Vm,
    source_executable: Gc<Executable>,
    source_function: Gc<EcmascriptFunctionObject>,
    source_realm: Gc<Realm>,
    compiled: &Compiled,
    embedded_cells: &[Gc<CellHeader>],
    snapshot_executables: &SnapshotExecutables,
) -> Option<Arc<JitTemplate>> {
    let stats = &vm.jit.template_stats;
    if compiled.non_relinkable_reasons != 0 {
        inc(&stats.skip_non_relinkable);
        if compiled.non_relinkable_reasons & non_relinkable::GLOBAL_SPECULATION != 0 {
            inc(&stats.skip_global_spec);
        }
        if compiled.non_relinkable_reasons & non_relinkable::DIRECT_CALL_ENTRY != 0 {
            inc(&stats.skip_direct_call);
        }
        if compiled.non_relinkable_reasons & non_relinkable::CLOSURE_SAMPLE_SLOT != 0 {
            inc(&stats.skip_closure_sample);
        }
        if compiled.non_relinkable_reasons & non_relinkable::TYPED_ARRAY_CONSTANT != 0 {
            inc(&stats.skip_typed_array);
        }
        source_executable.code().mark_jit_template_skipped();
        return None;
    }
    if compiled.code.len() > MAX_TEMPLATE_CODE_BYTES || embedded_cells.len() > MAX_TEMPLATE_CELLS {
        inc(&stats.skip_size_limit);
        source_executable.code().mark_jit_template_skipped();
        return None;
    }

    let artifact = compiled.artifact();
    let entries = &snapshot_executables.entries;
    let mut used_execs = find_used_snapshot_executables(artifact, entries.len());
    // Some inlined bytecode and property keys are used directly without a corresponding exit frame.
    // Require the same ExecutableData for those too before reusing their raw addresses.
    for &executable in &*compiled.required_executables {
        *used_execs.get_mut(executable as usize)? = true;
    }
    for &(_, reference) in &*compiled.executable_addresses {
        if let ExecutableAddress::PropertyCache { executable, .. } = reference {
            *used_execs.get_mut(executable as usize)? = true;
        }
    }

    // Resolve which inlined executables (indices 1..) are actually used by the artifact and how to find them.
    let mut inlined_executables = Vec::with_capacity(entries.len().saturating_sub(1));
    let mut active_exec_mask = vec![false; entries.len()];
    active_exec_mask[0] = true;
    let root_script_or_module = source_function.shared_data().script_or_module.word();

    for (idx, entry) in entries.iter().enumerate().skip(1) {
        if !used_execs[idx] {
            inlined_executables.push(RelinkInlinedExecutable::Unused);
            continue;
        }
        match entry.function {
            Some(InlinedFunction::Builtin(_)) => {
                inc(&stats.skip_inlined_builtin);
                source_executable.code().mark_jit_template_skipped();
                return None;
            }
            Some(InlinedFunction::Ecmascript(callee_func)) => {
                if callee_func.realm() != Some(source_realm) {
                    inc(&stats.skip_inlined_unresolved);
                    return None;
                }
                let Some(source) = find_inlined_callee_source(
                    vm,
                    callee_func,
                    idx,
                    source_function,
                    entries,
                    &active_exec_mask,
                    source_realm,
                ) else {
                    inc(&stats.skip_inlined_unresolved);
                    return None;
                };
                let start = entry.property_cache_sizes_start as usize;
                let end = start + entry.property_cache_sizes_len as usize;
                let property_cache_sizes = snapshot_executables.property_cache_sizes[start..end]
                    .to_vec()
                    .into_boxed_slice();
                let flags = TemplateExecutableFlags::capture(&entry.executable, callee_func);
                let same_script_or_module_as_root =
                    callee_func.shared_data().script_or_module.word() == root_script_or_module;
                inlined_executables.push(RelinkInlinedExecutable::Ecmascript {
                    source,
                    callee_code: Arc::downgrade(entry.executable.code()),
                    flags,
                    same_script_or_module_as_root,
                    property_cache_sizes,
                });
                active_exec_mask[idx] = true;
            }
            None => {
                inc(&stats.skip_inlined_unresolved);
                return None;
            }
        }
    }

    let intrinsics = source_realm.intrinsics();
    let mut classified: Vec<Option<RelinkCell>> = vec![None; embedded_cells.len()];

    // Pass 0 & Pass 1: classify every embedded cell that doesn't depend on another embedded cell.
    for (idx, &cell) in embedded_cells.iter().enumerate() {
        classified[idx] = classify_primary_cell(
            vm,
            cell,
            source_executable,
            source_function,
            source_realm,
            entries,
            &active_exec_mask,
        );
    }

    // Pass 2 (fixed point, up to 3 iterations): classify derived cells (shape transitions, prototypes, slots, watchpoints).
    for _ in 0..3 {
        let mut progress = false;
        for (idx, &cell) in embedded_cells.iter().enumerate() {
            if classified[idx].is_some() {
                continue;
            }
            if let Some(relink) = classify_derived_cell(vm, cell, source_realm, embedded_cells, &classified) {
                classified[idx] = Some(relink);
                progress = true;
            }
        }
        if !progress {
            break;
        }
    }

    if let Some((first_idx, _)) = classified.iter().enumerate().find(|(_, c)| c.is_none()) {
        inc(&stats.skip_cell_unresolved);
        let missing = embedded_cells[first_idx];
        if missing.downcast::<Shape>().is_some() {
            inc(&stats.skip_cell_shape);
        } else if missing.downcast::<EcmascriptFunctionObject>().is_some() {
            inc(&stats.skip_cell_js_fn);
        } else if missing.downcast::<NativeFunction>().is_some() {
            inc(&stats.skip_cell_native_fn);
        } else if missing.downcast::<Object>().is_some() {
            inc(&stats.skip_cell_object);
        } else if missing.downcast::<SharedFunctionInstanceData>().is_some() {
            inc(&stats.skip_cell_sfd);
        } else if missing.downcast::<Executable>().is_some() {
            inc(&stats.skip_cell_exec);
        } else if missing.downcast::<Environment>().is_some() {
            inc(&stats.skip_cell_env);
        } else if missing.downcast::<WatchpointSet>().is_some() {
            inc(&stats.skip_cell_ws);
        } else {
            inc(&stats.skip_cell_other);
        }
        return None;
    }

    let cells: Box<[RelinkCell]> = classified
        .iter()
        .map(|c| c.clone().expect("all embedded cells classified"))
        .collect();

    // Classify every dependency in `artifact.dependencies()`.
    let mut aux_cells: Vec<RelinkCell> = Vec::new();
    let mut dependencies: Vec<RelinkDependency> = Vec::new();
    let mut global_property_guards: Vec<GlobalPropertyGuard> = Vec::new();
    let mut has_global_declarations_dependency = false;
    let source_global_object = source_realm.global_object();
    let source_global_decl_env = source_realm.global_declarative_environment();

    for dep in artifact.dependencies() {
        match dep {
            Dependency::NoHtmlDdaObjects => {
                dependencies.push(RelinkDependency::NoHtmlDdaObjects);
            }
            Dependency::StableShape(cell_id) => {
                // SAFETY: Every dependency cell is live in this compile job.
                let addr = unsafe { cell_id.address() };
                if let Some(cell_idx) = embedded_cells.iter().position(|c| c.as_ptr() as u64 == addr) {
                    dependencies.push(RelinkDependency::StableShapeEmbedded(cell_idx as u32));
                } else {
                    let cell = unsafe {
                        Gc::from_non_null(NonNull::new(addr as *mut CellHeader).expect("non-null dependency cell"))
                    };
                    let Some(relink) = classify_primary_cell(
                        vm,
                        cell,
                        source_executable,
                        source_function,
                        source_realm,
                        entries,
                        &active_exec_mask,
                    )
                    .or_else(|| classify_derived_cell(vm, cell, source_realm, embedded_cells, &classified)) else {
                        inc(&stats.skip_dep_unresolved);
                        return None;
                    };
                    let aux_idx = aux_cells.len() as u32;
                    aux_cells.push(relink);
                    dependencies.push(RelinkDependency::StableShapeAux(aux_idx));
                }
            }
            Dependency::WatchpointSetValid(cell_id) => {
                // SAFETY: Every dependency cell is live in this compile job.
                let ws = unsafe {
                    Gc::from_non_null(
                        NonNull::new(cell_id.address() as *mut WatchpointSet).expect("non-null watchpoint set"),
                    )
                };
                let Some(relink_ws) = classify_watchpoint(vm, ws, source_realm, embedded_cells, &classified) else {
                    inc(&stats.skip_dep_unresolved);
                    return None;
                };
                dependencies.push(RelinkDependency::Watchpoint(relink_ws));
            }
            Dependency::GlobalDeclarations { environment, .. } => {
                // SAFETY: Every dependency cell is live in this compile job.
                if unsafe { environment.address() } != source_global_decl_env.as_ptr() as u64 {
                    inc(&stats.skip_dep_unresolved);
                    return None;
                }
                has_global_declarations_dependency = true;
            }
            Dependency::GlobalPropertyUnassigned { object, offset } => {
                // SAFETY: Every dependency cell is live in this compile job.
                if unsafe { object.address() } != source_global_object.as_ptr() as u64 {
                    inc(&stats.skip_dep_unresolved);
                    return None;
                }
                let Some(key) = source_global_object.shape().property_key_at_offset(offset) else {
                    inc(&stats.skip_dep_unresolved);
                    return None;
                };
                if !key.is_string() {
                    inc(&stats.skip_dep_unresolved);
                    return None;
                }
                let val = source_global_object.get_direct(offset);
                let expected = if val.is_cell() {
                    let val_cell = val.as_cell();
                    let tag_mask = val.0 & !crate::build_configuration::HEAP_REGION_OFFSET_MASK;
                    if let Some(cell_idx) = embedded_cells.iter().position(|&c| c == val_cell) {
                        GlobalGuardValue::EmbeddedCell {
                            cell_idx: cell_idx as u32,
                            tag_mask,
                        }
                    } else if let Some(id) = intrinsics.find_intrinsic_object(val_cell) {
                        GlobalGuardValue::IntrinsicObject(id)
                    } else if let Some(prop_val) = ExpectedPropertyValue::capture(vm, val_cell, source_realm) {
                        GlobalGuardValue::PropertyValue(prop_val)
                    } else {
                        inc(&stats.skip_dep_unresolved);
                        return None;
                    }
                } else {
                    GlobalGuardValue::PrimitiveBits(val.0)
                };
                global_property_guards.push(GlobalPropertyGuard {
                    key: key.as_string().clone(),
                    expected,
                });
            }
            // These depend on storage or assignment history specific to the source realm. Compile
            // afresh until a template can validate the corresponding target dependencies.
            Dependency::GlobalBindingUnassigned { .. }
            | Dependency::CapturedBindingUnassigned { .. }
            | Dependency::OnlyClosure(_)
            | Dependency::TypedArrayStorage { .. } => {
                inc(&stats.skip_dep_unresolved);
                return None;
            }
        }
    }

    if has_global_declarations_dependency && global_property_guards.is_empty() {
        inc(&stats.skip_dep_unresolved);
        return None;
    }

    let requires_profiling_calls = cells.iter().any(RelinkCell::requires_profiling)
        || aux_cells.iter().any(RelinkCell::requires_profiling)
        || inlined_executables.iter().any(|e| {
            matches!(
                e,
                RelinkInlinedExecutable::Ecmascript {
                    source: InlinedCalleeSource::CallFeedback { .. } | InlinedCalleeSource::PrototypeProperty { .. },
                    ..
                }
            )
        });

    let root_start = entries[0].property_cache_sizes_start as usize;
    let root_end = root_start + entries[0].property_cache_sizes_len as usize;
    let root_property_cache_sizes = snapshot_executables.property_cache_sizes[root_start..root_end]
        .to_vec()
        .into_boxed_slice();

    let source_cell_addresses: Box<[u64]> = embedded_cells.iter().map(|c| c.as_ptr() as u64).collect();
    let relocations: Box<[Relocation]> = artifact.relocations().collect();
    let root_flags = TemplateExecutableFlags::capture(&source_executable, source_function);

    inc(&stats.captured);
    if requires_profiling_calls {
        inc(&stats.captured_cache_guided);
    } else {
        inc(&stats.captured_zero_warmup);
    }

    Some(Arc::new(JitTemplate {
        owner: Arc::downgrade(&vm.jit.template_owner),
        code: compiled.code[..].to_vec().into_boxed_slice(),
        data_offset: compiled.data_offset,
        site_index_frame_offset: compiled.site_index_frame_offset,
        register_dump_frame_offset: compiled.register_dump_frame_offset,
        has_array_iterator_watchpoints: compiled.has_array_iterator_watchpoints,
        tables: compiled.words[..compiled.layout.kept_len()].to_vec().into_boxed_slice(),
        layout: compiled.layout,
        relocations,
        executable_addresses: compiled.executable_addresses[..].to_vec().into_boxed_slice(),
        source_cell_addresses,
        cells,
        aux_cells: aux_cells.into_boxed_slice(),
        dependencies: dependencies.into_boxed_slice(),
        global_property_guards: global_property_guards.into_boxed_slice(),
        has_global_declarations_dependency,
        inlined_executables: inlined_executables.into_boxed_slice(),
        root_flags,
        root_property_cache_sizes,
        requires_profiling_calls,
        had_hit: AtomicBool::new(false),
        consecutive_misses: AtomicU8::new(0),
    }))
}

#[allow(clippy::too_many_arguments)]
fn classify_primary_cell(
    vm: &Vm,
    cell: Gc<CellHeader>,
    source_executable: Gc<Executable>,
    source_function: Gc<EcmascriptFunctionObject>,
    source_realm: Gc<Realm>,
    entries: &[SnapshotExecutable],
    active_exec_mask: &[bool],
) -> Option<RelinkCell> {
    let intrinsics = source_realm.intrinsics();

    // Pass 0: direct realm/executable/function/intrinsic cells
    if cell == source_realm.upcast::<CellHeader>() {
        return Some(RelinkCell::TargetRealm);
    }
    if cell == source_executable.upcast::<CellHeader>() {
        return Some(RelinkCell::TargetExecutable);
    }
    if cell == source_function.upcast::<CellHeader>() {
        return Some(RelinkCell::TargetFunction);
    }
    if cell == source_function.shared_data().upcast::<CellHeader>() {
        return Some(RelinkCell::TargetFunctionSharedData);
    }
    if source_function
        .environment()
        .is_some_and(|env| cell == env.upcast::<CellHeader>())
    {
        return Some(RelinkCell::TargetFunctionEnvironment);
    }
    if cell == source_realm.global_declarative_environment().upcast::<CellHeader>() {
        return Some(RelinkCell::GlobalDeclarativeEnvironment);
    }
    if let Some(const_idx) = source_executable
        .constants()
        .iter()
        .position(|val| val.is_cell() && val.as_cell() == cell)
    {
        return Some(RelinkCell::ExecutableConstant {
            exec_idx: 0,
            const_idx: const_idx as u32,
        });
    }
    if let Some(sfd) = cell.downcast::<SharedFunctionInstanceData>() {
        for sfd_idx in 0..source_executable.shared_function_data_count() {
            if source_executable.shared_function_data(sfd_idx as u32) == sfd {
                return Some(RelinkCell::ExecutableSharedFunctionData {
                    exec_idx: 0,
                    sfd_idx: sfd_idx as u32,
                    mark_many_closures: sfd.closure_count() == ClosureCount::Many,
                });
            }
        }
    }
    if let Some(id) = intrinsics.find_intrinsic_object(cell) {
        return Some(RelinkCell::IntrinsicObject(id));
    }
    if intrinsics.is_throw_type_error_accessor(cell) {
        return Some(RelinkCell::ThrowTypeErrorAccessor);
    }
    if let Some(ws) = cell.downcast::<WatchpointSet>()
        && source_realm.array_iterator_return_watchpoint_set.get() == Some(ws)
    {
        return Some(RelinkCell::ArrayIteratorReturnWatchpoint);
    }
    if let Some(next_fn) = array_iterator_next_builtin(vm, source_realm)
        && cell == next_fn.upcast::<CellHeader>()
    {
        return Some(RelinkCell::ArrayIteratorNextBuiltin);
    }
    if let Some(symbol) = cell.downcast::<Symbol>() {
        return WellKnownSymbolId::find(vm, symbol).map(RelinkCell::WellKnownSymbol);
    }
    if let Some(env_shape) = cell.downcast::<EnvironmentShape>() {
        let mut cache_idx = None;
        for i in 0..source_executable.environment_shape_count() {
            if source_executable.environment_shape(i) == Some(env_shape) {
                cache_idx = Some(i);
                break;
            }
        }
        return Some(RelinkCell::EnvironmentShape {
            cache_idx,
            layout: env_shape.storage.clone(),
        });
    }
    if let Some(shape) = cell.downcast::<Shape>() {
        if let Some(id) = intrinsics.find_intrinsic_shape(shape) {
            return Some(RelinkCell::IntrinsicShape(id));
        }
        if let Some(recipe) = capture_shape_recipe(vm, shape, source_realm) {
            return Some(RelinkCell::ShapeRecipe(recipe));
        }
        if let Some((holder, shape_fp)) = intrinsics.find_in_created_intrinsic_holders(|id, obj| {
            (obj.shape() == shape)
                .then(|| shape_chain_fingerprint(vm, shape, source_realm).map(|fp| (id, fp)))
                .flatten()
        }) {
            return Some(RelinkCell::IntrinsicObjectShape { holder, shape_fp });
        }
    }

    // Captured lexical bindings on root (zero-warmup!) or active inlined executables (e.g. module/IIFE helpers and tables)
    for (exec_idx, entry) in entries.iter().enumerate() {
        if !active_exec_mask[exec_idx] {
            continue;
        }
        let owner_func = if exec_idx == 0 {
            Some(source_function)
        } else if let Some(InlinedFunction::Ecmascript(f)) = entry.function {
            Some(f)
        } else {
            None
        };
        if let Some(owner_func) = owner_func
            && let Some(coordinate) = find_captured_binding_coordinate(&entry.executable, owner_func, cell)
            && let Some(expected) = CapturedBindingExpected::capture(vm, cell, source_realm)
        {
            return Some(RelinkCell::CapturedBinding {
                exec_idx: exec_idx as u32,
                coordinate,
                expected,
            });
        }
    }

    // Pass 1: active inlined executables and their direct cells
    for (exec_idx, entry) in entries.iter().enumerate().skip(1) {
        if !active_exec_mask[exec_idx] {
            continue;
        }
        if let Some(InlinedFunction::Ecmascript(callee)) = entry.function {
            if cell == callee.upcast::<CellHeader>() {
                return Some(RelinkCell::InlinedCalleeFunction(exec_idx as u32));
            }
            if cell == entry.executable.upcast::<CellHeader>() {
                return Some(RelinkCell::InlinedCalleeExecutable(exec_idx as u32));
            }
            if cell == callee.shared_data().upcast::<CellHeader>() {
                return Some(RelinkCell::InlinedCalleeSharedData(exec_idx as u32));
            }
            if callee
                .environment()
                .is_some_and(|env| cell == env.upcast::<CellHeader>())
            {
                return Some(RelinkCell::InlinedCalleeEnvironment(exec_idx as u32));
            }
            if let Some(const_idx) = entry
                .executable
                .constants()
                .iter()
                .position(|val| val.is_cell() && val.as_cell() == cell)
            {
                return Some(RelinkCell::ExecutableConstant {
                    exec_idx: exec_idx as u32,
                    const_idx: const_idx as u32,
                });
            }
            if let Some(sfd) = cell.downcast::<SharedFunctionInstanceData>() {
                for sfd_idx in 0..entry.executable.shared_function_data_count() {
                    if entry.executable.shared_function_data(sfd_idx as u32) == sfd {
                        return Some(RelinkCell::ExecutableSharedFunctionData {
                            exec_idx: exec_idx as u32,
                            sfd_idx: sfd_idx as u32,
                            mark_many_closures: sfd.closure_count() == ClosureCount::Many,
                        });
                    }
                }
            }
        }
    }

    // Property lookup caches of root and active inlined executables (shapes, prototypes, keyed keys)
    if let Some(shape) = cell.downcast::<Shape>()
        && let Some(chain_fp) = shape_chain_fingerprint(vm, shape, source_realm)
    {
        for (exec_idx, entry) in entries.iter().enumerate() {
            if !active_exec_mask[exec_idx] {
                continue;
            }
            for (cache_idx, cache) in entry.executable.property_lookup_caches().iter().enumerate() {
                for data in cache.entries() {
                    if data.entry_type == PropertyLookupCacheEntryType::Empty {
                        continue;
                    }
                    if data.shape.is_some_and(|sk| sk.shape == shape) {
                        return Some(RelinkCell::PropertyCacheShape {
                            exec_idx: exec_idx as u32,
                            cache_idx: cache_idx as u32,
                            entry_type: data.entry_type,
                            property_offset: data.property_offset,
                            writes_data_property: data.writes_data_property,
                            is_new_shape: false,
                            chain_fp,
                        });
                    }
                    if data.new_shape == Some(shape) {
                        return Some(RelinkCell::PropertyCacheShape {
                            exec_idx: exec_idx as u32,
                            cache_idx: cache_idx as u32,
                            entry_type: data.entry_type,
                            property_offset: data.property_offset,
                            writes_data_property: data.writes_data_property,
                            is_new_shape: true,
                            chain_fp,
                        });
                    }
                }
            }
        }
    }

    if let Some(obj) = cell.downcast::<Object>()
        && let Some(proto_shape_fp) = shape_chain_fingerprint(vm, obj.shape(), source_realm)
    {
        for (exec_idx, entry) in entries.iter().enumerate() {
            if !active_exec_mask[exec_idx] {
                continue;
            }
            for (cache_idx, cache) in entry.executable.property_lookup_caches().iter().enumerate() {
                for data in cache.entries() {
                    if data.prototype == Some(obj)
                        && let Some(shape_key) = data.shape
                        && let Some(receiver_chain_fp) = shape_chain_fingerprint(vm, shape_key.shape, source_realm)
                    {
                        return Some(RelinkCell::PropertyCachePrototype {
                            exec_idx: exec_idx as u32,
                            cache_idx: cache_idx as u32,
                            entry_type: data.entry_type,
                            property_offset: data.property_offset,
                            receiver_chain_fp,
                            proto_shape_fp,
                        });
                    }
                }
            }
        }
    }

    // Call feedback native callees (e.g. WebIDL methods like `document.createElement`)
    if let Some(signature) = NativeSignature::capture(vm, cell, source_realm) {
        for (exec_idx, entry) in entries.iter().enumerate() {
            if !active_exec_mask[exec_idx] {
                continue;
            }
            if let Some(feedback) = entry.executable.feedback() {
                for (call_slot, call) in feedback.call_sites().enumerate() {
                    if call.target() == Some(cell) {
                        return Some(RelinkCell::CallFeedbackNative {
                            exec_idx: exec_idx as u32,
                            call_slot: call_slot as u32,
                            forwarded: false,
                            signature,
                        });
                    }
                    if call.forwarded_target() == Some(cell) {
                        return Some(RelinkCell::CallFeedbackNative {
                            exec_idx: exec_idx as u32,
                            call_slot: call_slot as u32,
                            forwarded: true,
                            signature,
                        });
                    }
                }
            }
        }
    }

    // Call feedback ECMAScript callees (e.g. non-inlined direct call targets)
    if let Some(obj) = cell.downcast::<Object>()
        && let Some(func) = as_ecmascript_function_object(obj)
        && func.realm() == Some(source_realm)
        && let Some(callee_exec) = func.shared_data().executable()
    {
        for (exec_idx, entry) in entries.iter().enumerate() {
            if !active_exec_mask[exec_idx] {
                continue;
            }
            if let Some(feedback) = entry.executable.feedback() {
                for (call_slot, call) in feedback.call_sites().enumerate() {
                    if call.target() == Some(cell) {
                        return Some(RelinkCell::CallFeedbackJsFunction {
                            exec_idx: exec_idx as u32,
                            call_slot: call_slot as u32,
                            forwarded: false,
                            expected_code: Arc::downgrade(callee_exec.code()),
                            flags: TemplateExecutableFlags::capture(&callee_exec, func),
                        });
                    }
                    if call.forwarded_target() == Some(cell) {
                        return Some(RelinkCell::CallFeedbackJsFunction {
                            exec_idx: exec_idx as u32,
                            call_slot: call_slot as u32,
                            forwarded: true,
                            expected_code: Arc::downgrade(callee_exec.code()),
                            flags: TemplateExecutableFlags::capture(&callee_exec, func),
                        });
                    }
                }
            }
        }
    }

    // Call feedback closure-polymorphic direct call targets (`target.closures == true` embeds `shared_data`, not `func`)
    if let Some(sfd) = cell.downcast::<SharedFunctionInstanceData>()
        && let Some(callee_exec) = sfd.executable()
    {
        for (exec_idx, entry) in entries.iter().enumerate() {
            if !active_exec_mask[exec_idx] {
                continue;
            }
            if let Some(feedback) = entry.executable.feedback() {
                for (call_slot, call) in feedback.call_sites().enumerate() {
                    for (forwarded, candidate) in [(false, call.target()), (true, call.forwarded_target())] {
                        if let Some(c) = candidate
                            && let Some(obj) = c.downcast::<Object>()
                            && let Some(func) = as_ecmascript_function_object(obj)
                            && func.realm() == Some(source_realm)
                            && func.shared_data() == sfd
                        {
                            return Some(RelinkCell::CallFeedbackJsFunctionSharedData {
                                exec_idx: exec_idx as u32,
                                call_slot: call_slot as u32,
                                forwarded,
                                expected_code: Arc::downgrade(callee_exec.code()),
                                flags: TemplateExecutableFlags::capture(&callee_exec, func),
                            });
                        }
                    }
                }
            }
        }
    }

    // Intrinsic holder properties (cached per-realm O(1) lookup, checked after cheap direct/feedback/cache matches)
    if let Some((holder, key, accessor_kind, expected)) = find_in_intrinsic_holder_slots(vm, source_realm, cell) {
        return Some(RelinkCell::IntrinsicProperty {
            holder,
            key,
            accessor_kind,
            expected,
        });
    }

    // Global object properties (e.g., `document`, `Element`, `HTMLElement`, `performance`, `setTimeout`, global functions)
    if let Some((key, expected)) = find_on_global_object(vm, source_realm, cell) {
        return Some(RelinkCell::GlobalObjectProperty { key, expected });
    }

    // PrimitiveString: check keyed property caches first, else interned string fallback
    if let Some(string) = cell.downcast::<PrimitiveString>() {
        let fly = to_utf16_fly_string(string.utf16_string_in_place());
        for (exec_idx, entry) in entries.iter().enumerate() {
            if !active_exec_mask[exec_idx] {
                continue;
            }
            for (cache_idx, cache) in entry.executable.property_lookup_caches().iter().enumerate() {
                for raw_entry in cache.entries() {
                    let key_bits = raw_entry.key;
                    if key_bits != 0 && Value::from_bits(key_bits).as_cell() == cell {
                        return Some(RelinkCell::PropertyCacheKey {
                            exec_idx: exec_idx as u32,
                            cache_idx: cache_idx as u32,
                            key: RecipePropertyKey::String(fly),
                        });
                    }
                }
            }
        }
        return Some(RelinkCell::PrimitiveString(fly));
    }

    None
}

fn classify_derived_cell(
    vm: &Vm,
    cell: Gc<CellHeader>,
    source_realm: Gc<Realm>,
    embedded_cells: &[Gc<CellHeader>],
    classified: &[Option<RelinkCell>],
) -> Option<RelinkCell> {
    if let Some(ws) = cell.downcast::<WatchpointSet>() {
        return classify_watchpoint(vm, ws, source_realm, embedded_cells, classified).map(RelinkCell::Watchpoint);
    }

    // Derived Executable / SharedFunctionInstanceData / Environment from an already-classified JS function or SFD
    if let Some(exec) = cell.downcast::<Executable>() {
        for (idx, &other) in embedded_cells.iter().enumerate() {
            if classified[idx].is_none() {
                continue;
            }
            if let Some(obj) = other.downcast::<Object>()
                && let Some(func) = as_ecmascript_function_object(obj)
                && func.shared_data().executable() == Some(exec)
            {
                return Some(RelinkCell::JsFunctionExecutable {
                    func_cell_idx: idx as u32,
                    expected_code: Arc::downgrade(exec.code()),
                });
            }
            if let Some(sfd) = other.downcast::<SharedFunctionInstanceData>()
                && sfd.executable() == Some(exec)
            {
                return Some(RelinkCell::SharedDataExecutable {
                    sfd_cell_idx: idx as u32,
                    expected_code: Arc::downgrade(exec.code()),
                });
            }
        }
        return None;
    }

    if let Some(sfd) = cell.downcast::<SharedFunctionInstanceData>() {
        for (idx, &other) in embedded_cells.iter().enumerate() {
            if classified[idx].is_none() {
                continue;
            }
            if let Some(obj) = other.downcast::<Object>()
                && let Some(func) = as_ecmascript_function_object(obj)
                && func.shared_data() == sfd
            {
                return Some(RelinkCell::JsFunctionSharedData(idx as u32));
            }
        }
        return None;
    }

    if let Some(env) = cell.downcast::<Environment>() {
        for (idx, &other) in embedded_cells.iter().enumerate() {
            if classified[idx].is_none() {
                continue;
            }
            if let Some(obj) = other.downcast::<Object>()
                && let Some(func) = as_ecmascript_function_object(obj)
                && func.environment() == Some(env)
            {
                return Some(RelinkCell::JsFunctionEnvironment(idx as u32));
            }
        }
        return None;
    }

    if let Some(shape) = cell.downcast::<Shape>() {
        // Shape transition from an already-classified embedded Shape, or rooted at an embedded prototype Object
        for (base_idx, &other) in embedded_cells.iter().enumerate() {
            if classified[base_idx].is_none() {
                continue;
            }
            if let Some(base_shape) = other.downcast::<Shape>()
                && let Some(steps) = capture_shape_steps_from(vm, shape, base_shape)
            {
                return Some(RelinkCell::ShapeFromBase {
                    base_cell_idx: base_idx as u32,
                    steps,
                });
            }
            if let Some(obj) = other.downcast::<Object>() {
                if obj.shape() == shape
                    && let Some(shape_fp) = shape_chain_fingerprint(vm, shape, source_realm)
                {
                    return Some(RelinkCell::ObjectShape {
                        object_cell_idx: base_idx as u32,
                        shape_fp,
                    });
                }
                if !shape.is_dictionary()
                    && !shape.is_prototype_shape()
                    && !shape.has_parameter_map()
                    && shape.prototype() == Some(obj)
                    && let Some(steps) = capture_shape_steps_from_empty_proto(vm, shape, obj)
                {
                    return Some(RelinkCell::ShapeFromPrototypeCell {
                        proto_cell_idx: base_idx as u32,
                        steps,
                    });
                }
            }
        }
        return None;
    }

    if let Some(obj) = cell.downcast::<Object>() {
        // Prototype of an already-classified embedded Shape
        if let Some(proto_shape_fp) = shape_chain_fingerprint(vm, obj.shape(), source_realm) {
            for (shape_idx, &other) in embedded_cells.iter().enumerate() {
                if classified[shape_idx].is_none() {
                    continue;
                }
                if let Some(shape) = other.downcast::<Shape>()
                    && shape.prototype() == Some(obj)
                {
                    return Some(RelinkCell::ShapePrototype {
                        shape_cell_idx: shape_idx as u32,
                        proto_shape_fp,
                    });
                }
            }
        }

        // Method/accessor/function/prototype stored on an already-classified embedded Object (e.g. DOM/class constructor or prototype)
        if let Some(expected) = ExpectedPropertyValue::capture_allowing_prototype(vm, cell, source_realm) {
            for (holder_idx, &other) in embedded_cells.iter().enumerate() {
                if classified[holder_idx].is_none() {
                    continue;
                }
                let Some(holder) = other.downcast::<Object>() else {
                    continue;
                };
                if let Some((key, offset, accessor_kind)) = find_property_on_object(vm, holder, cell) {
                    return Some(RelinkCell::ObjectSlotProperty {
                        holder_cell_idx: holder_idx as u32,
                        key,
                        expected_offset: offset,
                        accessor_kind,
                        expected,
                    });
                }
            }

            // Method/accessor/function stored on any prototype along the prototype chain of an embedded Shape
            for (shape_idx, &other) in embedded_cells.iter().enumerate() {
                if classified[shape_idx].is_none() {
                    continue;
                }
                let Some(shape) = other.downcast::<Shape>() else {
                    continue;
                };
                let mut proto = shape.prototype();
                let mut depth = 0u8;
                while let Some(p) = proto {
                    if usize::from(depth) >= MAX_PROTO_CHAIN_DEPTH {
                        break;
                    }
                    if let Some((key, offset, accessor_kind)) = find_property_on_object(vm, p, cell) {
                        return Some(RelinkCell::ShapeProtoChainProperty {
                            shape_cell_idx: shape_idx as u32,
                            proto_depth: depth,
                            key,
                            expected_offset: offset,
                            accessor_kind,
                            expected,
                        });
                    }
                    proto = p.shape().prototype();
                    depth += 1;
                }
            }
        }
    }

    None
}

fn find_property_on_object(
    vm: &Vm,
    holder: Gc<Object>,
    target_cell: Gc<CellHeader>,
) -> Option<(RecipePropertyKey, u32, AccessorKind)> {
    let shape = holder.shape();
    if shape.is_dictionary() {
        return None;
    }
    let mut found = None;
    shape.for_each_property_in_insertion_order(|key, meta| {
        let val = holder.get_direct(meta.offset);
        let kind = if val.is_cell() && val.as_cell() == target_cell {
            Some(AccessorKind::Data)
        } else if val.is_accessor() {
            let acc = val.as_accessor();
            if acc
                .getter_if_made()
                .is_some_and(|g| g.upcast::<CellHeader>() == target_cell)
            {
                Some(AccessorKind::Getter)
            } else if acc
                .setter_if_made()
                .is_some_and(|s| s.upcast::<CellHeader>() == target_cell)
            {
                Some(AccessorKind::Setter)
            } else {
                None
            }
        } else {
            None
        };
        if let Some(kind) = kind
            && let Some(recipe_key) = RecipePropertyKey::capture(vm, key)
        {
            found = Some((recipe_key, meta.offset, kind));
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    });
    found
}

struct ResolvedInlined {
    executable: Gc<Executable>,
    function: Gc<EcmascriptFunctionObject>,
}

fn resolve_inlined_callee(
    vm: &Vm,
    source: &InlinedCalleeSource,
    expected_code: &Arc<ExecutableData>,
    flags: &TemplateExecutableFlags,
    same_script_or_module_as_root: bool,
    target_function: Gc<EcmascriptFunctionObject>,
    target_realm: Gc<Realm>,
    root_script_or_module: u64,
    resolved_inlined: &[Option<ResolvedInlined>],
    resolved_execs: &[Option<Gc<Executable>>],
) -> Option<ResolvedInlined> {
    let candidate_cell: Gc<CellHeader> = match source {
        InlinedCalleeSource::CapturedBinding {
            caller_exec_idx,
            coordinate,
        } => {
            let caller_func = if *caller_exec_idx == 0 {
                target_function
            } else {
                resolved_inlined
                    .get((*caller_exec_idx as usize).checked_sub(1)?)?
                    .as_ref()?
                    .function
            };
            read_captured_binding_cell(caller_func, *coordinate)?
        }
        InlinedCalleeSource::CallFeedback {
            caller_exec_idx,
            call_slot,
            forwarded,
        } => {
            let caller = (*resolved_execs.get(*caller_exec_idx as usize)?)?;
            let feedback = caller.feedback()?;
            let slot = u16::try_from(*call_slot).ok()?;
            if usize::from(slot) >= feedback.call().len() {
                return None;
            }
            let call = feedback.call_site(slot);
            if *forwarded {
                call.forwarded_target()?
            } else {
                call.target()?
            }
        }
        InlinedCalleeSource::PrototypeProperty {
            caller_exec_idx,
            cache_idx,
            entry_type,
            property_offset,
            receiver_chain_fp,
            accessor_kind,
        } => {
            let caller = (*resolved_execs.get(*caller_exec_idx as usize)?)?;
            let cache = caller.property_lookup_caches().get(*cache_idx as usize)?;
            let mut found = None;
            for data in cache.entries() {
                if data.entry_type != *entry_type || data.property_offset != *property_offset {
                    continue;
                }
                let Some(shape_key) = data.shape else {
                    continue;
                };
                if shape_chain_fingerprint(vm, shape_key.shape, target_realm) != Some(*receiver_chain_fp) {
                    continue;
                }
                let Some(proto) = data.prototype else {
                    continue;
                };
                if let Some(cell) = extract_prototype_property_cell(proto, *property_offset, *accessor_kind) {
                    found = Some(cell);
                    break;
                }
            }
            found?
        }
        InlinedCalleeSource::GlobalObjectProperty { key } => {
            let global_object = target_realm.global_object();
            let meta = global_object.shape().lookup(&PropertyKey::from(key.clone()))?;
            let val = global_object.get_direct(meta.offset);
            val.is_cell().then(|| val.as_cell())?
        }
    };
    let func = as_ecmascript_function_object(candidate_cell.downcast::<Object>()?)?;
    if func.realm() != Some(target_realm) {
        return None;
    }
    let exec = func.shared_data().executable()?;
    if !Arc::ptr_eq(exec.code(), expected_code) {
        return None;
    }
    if same_script_or_module_as_root && func.shared_data().script_or_module.word() != root_script_or_module {
        return None;
    }
    if !flags.matches(&exec, func) {
        return None;
    }
    Some(ResolvedInlined {
        executable: exec,
        function: func,
    })
}

fn proto_at_depth(shape: Gc<Shape>, depth: u8) -> Option<Gc<Object>> {
    let mut proto = shape.prototype()?;
    for _ in 0..depth {
        proto = proto.shape().prototype()?;
    }
    Some(proto)
}

fn resolve_watchpoint(
    vm: &Vm,
    spec: &RelinkWatchpoint,
    target_realm: Gc<Realm>,
    resolved_cells: &[Option<Gc<CellHeader>>],
) -> Option<Gc<WatchpointSet>> {
    let intrinsics = target_realm.intrinsics();
    // A fresh watchpoint only covers future changes. The chain may already have changed since
    // capture, for instance by gaining an inherited setter for a property the code adds directly.
    let chain_validity = |shape: Gc<Shape>, expected: u64| {
        if shape_chain_fingerprint(vm, shape, target_realm) != Some(expected) {
            return None;
        }
        shape.prototype_chain_validity()
    };
    let ws = match spec {
        RelinkWatchpoint::ArrayIteratorReturn => target_realm
            .array_iterator_return_watchpoint_set
            .get()
            .filter(|ws| ws.is_valid())?,
        RelinkWatchpoint::IntrinsicObjectPrototypeChainValidity { holder_id, chain_fp } => {
            let holder = intrinsics.resolve_intrinsic_object(vm, *holder_id)?;
            holder.convert_to_prototype_if_needed(vm);
            chain_validity(holder.shape(), *chain_fp)?
        }
        RelinkWatchpoint::EmbeddedObjectPrototypeChainValidity { obj_idx, chain_fp } => {
            let obj = (*resolved_cells.get(*obj_idx as usize)?)?.downcast::<Object>()?;
            chain_validity(obj.shape(), *chain_fp)?
        }
        RelinkWatchpoint::EmbeddedShapePrototypeChainValidity {
            shape_cell_idx,
            use_prototype,
            chain_fp,
        } => {
            let shape = (*resolved_cells.get(*shape_cell_idx as usize)?)?.downcast::<Shape>()?;
            let holder = if *use_prototype {
                shape.prototype()?.shape()
            } else {
                shape
            };
            chain_validity(holder, *chain_fp)?
        }
        RelinkWatchpoint::WatchedSlot {
            owner,
            key,
            expected_offset,
            expected_value,
        } => {
            let owner_obj = match owner {
                WatchedSlotOwner::IntrinsicObject(id) => {
                    let obj = intrinsics.resolve_intrinsic_object(vm, *id)?;
                    obj.convert_to_prototype_if_needed(vm);
                    obj
                }
                WatchedSlotOwner::EmbeddedCell(idx) => (*resolved_cells.get(*idx as usize)?)?.downcast::<Object>()?,
                WatchedSlotOwner::ShapeProtoChain {
                    shape_cell_idx,
                    proto_depth,
                } => {
                    let shape = (*resolved_cells.get(*shape_cell_idx as usize)?)?.downcast::<Shape>()?;
                    proto_at_depth(shape, *proto_depth)?
                }
            };
            let shape = owner_obj.shape();
            if !shape.is_prototype_shape() {
                return None;
            }
            let prop_key = key.to_property_key(vm);
            let meta = shape.lookup(&prop_key)?;
            if meta.offset != *expected_offset || shape.was_slot_replaced(*expected_offset) {
                return None;
            }
            let actual_val = owner_obj.get_direct(*expected_offset);
            if !actual_val.is_cell() {
                return None;
            }
            let actual_cell = actual_val.as_cell();
            match expected_value {
                WatchedSlotExpectedValue::EmbeddedCell(val_idx) => {
                    let expected_cell = (*resolved_cells.get(*val_idx as usize)?)?;
                    if actual_cell != expected_cell {
                        return None;
                    }
                }
                WatchedSlotExpectedValue::PropertyValue(expected_prop) => {
                    if !expected_prop.matches(vm, actual_cell, target_realm) {
                        return None;
                    }
                }
            }
            shape.watch_slot_for_replacements(vm, *expected_offset)?
        }
    };
    ws.is_valid().then_some(ws)
}

#[allow(clippy::too_many_arguments)]
fn resolve_relink_cell(
    vm: &Vm,
    spec: &RelinkCell,
    target_executable: Gc<Executable>,
    target_function: Gc<EcmascriptFunctionObject>,
    target_realm: Gc<Realm>,
    resolved_inlined: &[Option<ResolvedInlined>],
    resolved_execs: &[Option<Gc<Executable>>],
    resolved_cells: &[Option<Gc<CellHeader>>],
) -> Option<Gc<CellHeader>> {
    let intrinsics = target_realm.intrinsics();
    match spec {
        RelinkCell::TargetRealm => Some(target_realm.upcast()),
        RelinkCell::TargetExecutable => Some(target_executable.upcast()),
        RelinkCell::TargetFunction => Some(target_function.upcast()),
        RelinkCell::TargetFunctionSharedData => Some(target_function.shared_data().upcast()),
        RelinkCell::TargetFunctionEnvironment => target_function.environment().map(Gc::upcast),
        RelinkCell::GlobalDeclarativeEnvironment => Some(target_realm.global_declarative_environment().upcast()),
        RelinkCell::ExecutableConstant { exec_idx, const_idx } => {
            let exec = (*resolved_execs.get(*exec_idx as usize)?)?;
            let val = *exec.constants().get(*const_idx as usize)?;
            val.is_cell().then(|| val.as_cell())
        }
        RelinkCell::ExecutableSharedFunctionData {
            exec_idx,
            sfd_idx,
            mark_many_closures,
        } => {
            let exec = (*resolved_execs.get(*exec_idx as usize)?)?;
            if (*sfd_idx as usize) >= exec.shared_function_data_count() {
                return None;
            }
            let sfd = exec.shared_function_data(*sfd_idx);
            if *mark_many_closures && sfd.closure_count() != ClosureCount::Many {
                sfd.note_closure_created(vm);
                sfd.note_closure_created(vm);
            }
            Some(sfd.upcast())
        }
        RelinkCell::IntrinsicObject(id) => intrinsics.resolve_intrinsic_object(vm, *id).map(Gc::upcast),
        RelinkCell::IntrinsicShape(id) => intrinsics.resolve_intrinsic_shape(vm, *id).map(Gc::upcast),
        RelinkCell::IntrinsicObjectShape { holder, shape_fp } => {
            let obj = intrinsics.resolve_intrinsic_object(vm, *holder)?;
            let shape = obj.shape();
            (shape_chain_fingerprint(vm, shape, target_realm) == Some(*shape_fp)).then(|| shape.upcast())
        }
        RelinkCell::ThrowTypeErrorAccessor => Some(target_realm.throw_type_error_accessor().upcast()),
        RelinkCell::ArrayIteratorReturnWatchpoint => target_realm
            .array_iterator_return_watchpoint_set
            .get()
            .filter(|ws| ws.is_valid())
            .map(Gc::upcast),
        RelinkCell::ArrayIteratorNextBuiltin => array_iterator_next_builtin(vm, target_realm).map(Gc::upcast),
        RelinkCell::WellKnownSymbol(id) => Some(id.resolve(vm).upcast()),
        RelinkCell::PrimitiveString(fly) => Some(PrimitiveString::create_from_fly_string(vm, fly).upcast()),
        RelinkCell::EnvironmentShape { cache_idx, layout } => {
            if let Some(i) = *cache_idx
                && i < target_executable.environment_shape_count()
                && let Some(existing) = target_executable.environment_shape(i)
                && (Arc::ptr_eq(&existing.storage, layout)
                    || (existing.size() == layout.names.len()
                        && existing.is_catch_environment() == layout.is_catch_environment
                        && (0..layout.names.len()).all(|j| {
                            existing.binding_name(j) == &layout.names[j] && existing.binding_flags(j) == layout.flags[j]
                        })))
            {
                return Some(existing.upcast());
            }
            Some(EnvironmentShape::create(vm, layout).upcast())
        }
        RelinkCell::IntrinsicProperty {
            holder,
            key,
            accessor_kind,
            expected,
        } => {
            let obj = intrinsics.resolve_intrinsic_object(vm, *holder)?;
            let prop_key = key.to_property_key(vm);
            let meta = obj.shape().lookup(&prop_key)?;
            let cell = extract_prototype_property_cell(obj, meta.offset, *accessor_kind)?;
            expected.matches(vm, cell, target_realm).then_some(cell)
        }
        RelinkCell::GlobalObjectProperty { key, expected } => {
            let global_object = target_realm.global_object();
            let meta = global_object.shape().lookup(&PropertyKey::from(key.clone()))?;
            let val = global_object.get_direct(meta.offset);
            let cell = val.is_cell().then(|| val.as_cell())?;
            expected.matches(vm, cell, target_realm).then_some(cell)
        }
        RelinkCell::CapturedBinding {
            exec_idx,
            coordinate,
            expected,
        } => {
            let owner_func = if *exec_idx == 0 {
                target_function
            } else {
                resolved_inlined
                    .get((*exec_idx as usize).checked_sub(1)?)?
                    .as_ref()?
                    .function
            };
            let cell = read_captured_binding_cell(owner_func, *coordinate)?;
            expected.matches(vm, cell, target_realm).then_some(cell)
        }
        RelinkCell::ShapeRecipe(recipe) => {
            let root = match recipe.root {
                ShapeRoot::IntrinsicShape(id) => intrinsics.resolve_intrinsic_shape(vm, id)?,
                ShapeRoot::EmptyWithIntrinsicPrototype(proto_id) => {
                    let proto = intrinsics.resolve_intrinsic_object(vm, proto_id)?;
                    intrinsics
                        .empty_object_shape()
                        .create_prototype_transition(vm, Some(proto))
                }
            };
            replay_shape_steps(vm, root, &recipe.steps).map(Gc::upcast)
        }
        RelinkCell::InlinedCalleeFunction(exec_idx) => {
            let entry = resolved_inlined.get((*exec_idx as usize).checked_sub(1)?)?.as_ref()?;
            Some(entry.function.upcast())
        }
        RelinkCell::InlinedCalleeExecutable(exec_idx) => {
            let entry = resolved_inlined.get((*exec_idx as usize).checked_sub(1)?)?.as_ref()?;
            Some(entry.executable.upcast())
        }
        RelinkCell::InlinedCalleeSharedData(exec_idx) => {
            let entry = resolved_inlined.get((*exec_idx as usize).checked_sub(1)?)?.as_ref()?;
            Some(entry.function.shared_data().upcast())
        }
        RelinkCell::InlinedCalleeEnvironment(exec_idx) => {
            let entry = resolved_inlined.get((*exec_idx as usize).checked_sub(1)?)?.as_ref()?;
            entry.function.environment().map(Gc::upcast)
        }
        RelinkCell::PropertyCacheShape {
            exec_idx,
            cache_idx,
            entry_type,
            property_offset,
            writes_data_property,
            is_new_shape,
            chain_fp,
        } => {
            let exec = (*resolved_execs.get(*exec_idx as usize)?)?;
            let cache = exec.property_lookup_caches().get(*cache_idx as usize)?;
            for data in cache.entries() {
                if data.entry_type != *entry_type
                    || data.property_offset != *property_offset
                    || data.writes_data_property != *writes_data_property
                {
                    continue;
                }
                let candidate = if *is_new_shape {
                    data.new_shape
                } else {
                    data.shape.map(|sk| sk.shape)
                };
                if let Some(shape) = candidate
                    && shape_chain_fingerprint(vm, shape, target_realm) == Some(*chain_fp)
                {
                    return Some(shape.upcast());
                }
            }
            None
        }
        RelinkCell::PropertyCachePrototype {
            exec_idx,
            cache_idx,
            entry_type,
            property_offset,
            receiver_chain_fp,
            proto_shape_fp,
        } => {
            let exec = (*resolved_execs.get(*exec_idx as usize)?)?;
            let cache = exec.property_lookup_caches().get(*cache_idx as usize)?;
            for data in cache.entries() {
                if data.entry_type != *entry_type || data.property_offset != *property_offset {
                    continue;
                }
                let Some(shape_key) = data.shape else {
                    continue;
                };
                let Some(proto) = data.prototype else {
                    continue;
                };
                if shape_chain_fingerprint(vm, shape_key.shape, target_realm) == Some(*receiver_chain_fp)
                    && shape_chain_fingerprint(vm, proto.shape(), target_realm) == Some(*proto_shape_fp)
                {
                    return Some(proto.upcast());
                }
            }
            None
        }
        RelinkCell::CallFeedbackNative {
            exec_idx,
            call_slot,
            forwarded,
            signature,
        } => {
            let exec = (*resolved_execs.get(*exec_idx as usize)?)?;
            let feedback = exec.feedback()?;
            let slot = u16::try_from(*call_slot).ok()?;
            if usize::from(slot) >= feedback.call().len() {
                return None;
            }
            let call = feedback.call_site(slot);
            let candidate = if *forwarded {
                call.forwarded_target()?
            } else {
                call.target()?
            };
            signature.matches(vm, candidate, target_realm).then_some(candidate)
        }
        RelinkCell::CallFeedbackJsFunction {
            exec_idx,
            call_slot,
            forwarded,
            expected_code,
            flags,
        } => {
            let expected_code = expected_code.upgrade()?;
            let exec = (*resolved_execs.get(*exec_idx as usize)?)?;
            let feedback = exec.feedback()?;
            let slot = u16::try_from(*call_slot).ok()?;
            if usize::from(slot) >= feedback.call().len() {
                return None;
            }
            let call = feedback.call_site(slot);
            let candidate = if *forwarded {
                call.forwarded_target()?
            } else {
                call.target()?
            };
            let func = as_ecmascript_function_object(candidate.downcast::<Object>()?)?;
            if func.realm() != Some(target_realm) {
                return None;
            }
            let callee_exec = func.shared_data().executable()?;
            if !Arc::ptr_eq(callee_exec.code(), &expected_code) || !flags.matches(&callee_exec, func) {
                return None;
            }
            Some(func.upcast())
        }
        RelinkCell::CallFeedbackJsFunctionSharedData {
            exec_idx,
            call_slot,
            forwarded,
            expected_code,
            flags,
        } => {
            let expected_code = expected_code.upgrade()?;
            let exec = (*resolved_execs.get(*exec_idx as usize)?)?;
            let feedback = exec.feedback()?;
            let slot = u16::try_from(*call_slot).ok()?;
            if usize::from(slot) >= feedback.call().len() {
                return None;
            }
            let call = feedback.call_site(slot);
            let candidate = if *forwarded {
                call.forwarded_target()?
            } else {
                call.target()?
            };
            let func = as_ecmascript_function_object(candidate.downcast::<Object>()?)?;
            if func.realm() != Some(target_realm) {
                return None;
            }
            let callee_exec = func.shared_data().executable()?;
            if !Arc::ptr_eq(callee_exec.code(), &expected_code) || !flags.matches(&callee_exec, func) {
                return None;
            }
            Some(func.shared_data().upcast())
        }
        RelinkCell::PropertyCacheKey {
            exec_idx,
            cache_idx,
            key,
        } => {
            let exec = (*resolved_execs.get(*exec_idx as usize)?)?;
            let cache = exec.property_lookup_caches().get(*cache_idx as usize)?;
            for raw_entry in cache.entries() {
                let key_bits = raw_entry.key;
                if key_bits == 0 {
                    continue;
                }
                let val = Value::from_bits(key_bits);
                if let RecipePropertyKey::String(expected_fly) = key
                    && val.is_string()
                    && to_utf16_fly_string(val.as_string().utf16_string_in_place()) == *expected_fly
                {
                    return Some(val.as_cell());
                }
            }
            // Fall back to the VM-interned string so constant/interned keys work even before the cache warms.
            match key {
                RecipePropertyKey::String(fly) => Some(PrimitiveString::create_from_fly_string(vm, fly).upcast()),
                RecipePropertyKey::WellKnownSymbol(id) => Some(id.resolve(vm).upcast()),
                RecipePropertyKey::Number(_) => None,
            }
        }
        RelinkCell::JsFunctionExecutable {
            func_cell_idx,
            expected_code,
        } => {
            let expected_code = expected_code.upgrade()?;
            let func =
                as_ecmascript_function_object((*resolved_cells.get(*func_cell_idx as usize)?)?.downcast::<Object>()?)?;
            let exec = func.shared_data().executable()?;
            Arc::ptr_eq(exec.code(), &expected_code).then(|| exec.upcast())
        }
        RelinkCell::JsFunctionSharedData(func_cell_idx) => {
            let func =
                as_ecmascript_function_object((*resolved_cells.get(*func_cell_idx as usize)?)?.downcast::<Object>()?)?;
            Some(func.shared_data().upcast())
        }
        RelinkCell::JsFunctionEnvironment(func_cell_idx) => {
            let func =
                as_ecmascript_function_object((*resolved_cells.get(*func_cell_idx as usize)?)?.downcast::<Object>()?)?;
            func.environment().map(Gc::upcast)
        }
        RelinkCell::SharedDataExecutable {
            sfd_cell_idx,
            expected_code,
        } => {
            let expected_code = expected_code.upgrade()?;
            let sfd = (*resolved_cells.get(*sfd_cell_idx as usize)?)?.downcast::<SharedFunctionInstanceData>()?;
            let exec = sfd.executable()?;
            Arc::ptr_eq(exec.code(), &expected_code).then(|| exec.upcast())
        }
        RelinkCell::ShapeFromBase { base_cell_idx, steps } => {
            let base = (*resolved_cells.get(*base_cell_idx as usize)?)?.downcast::<Shape>()?;
            replay_shape_steps(vm, base, steps).map(Gc::upcast)
        }
        RelinkCell::ShapeFromPrototypeCell { proto_cell_idx, steps } => {
            let proto = (*resolved_cells.get(*proto_cell_idx as usize)?)?.downcast::<Object>()?;
            let root = intrinsics
                .empty_object_shape()
                .create_prototype_transition(vm, Some(proto));
            replay_shape_steps(vm, root, steps).map(Gc::upcast)
        }
        RelinkCell::ShapePrototype {
            shape_cell_idx,
            proto_shape_fp,
        } => {
            let shape = (*resolved_cells.get(*shape_cell_idx as usize)?)?.downcast::<Shape>()?;
            let proto = shape.prototype()?;
            (shape_chain_fingerprint(vm, proto.shape(), target_realm) == Some(*proto_shape_fp)).then(|| proto.upcast())
        }
        RelinkCell::ObjectShape {
            object_cell_idx,
            shape_fp,
        } => {
            let obj = (*resolved_cells.get(*object_cell_idx as usize)?)?.downcast::<Object>()?;
            let shape = obj.shape();
            (shape_chain_fingerprint(vm, shape, target_realm) == Some(*shape_fp)).then(|| shape.upcast())
        }
        RelinkCell::ShapeProtoChainProperty {
            shape_cell_idx,
            proto_depth,
            key,
            expected_offset,
            accessor_kind,
            expected,
        } => {
            let shape = (*resolved_cells.get(*shape_cell_idx as usize)?)?.downcast::<Shape>()?;
            let proto = proto_at_depth(shape, *proto_depth)?;
            let meta = proto.shape().lookup(&key.to_property_key(vm))?;
            if meta.offset != *expected_offset {
                return None;
            }
            let cell = extract_prototype_property_cell(proto, *expected_offset, *accessor_kind)?;
            expected.matches(vm, cell, target_realm).then_some(cell)
        }
        RelinkCell::ObjectSlotProperty {
            holder_cell_idx,
            key,
            expected_offset,
            accessor_kind,
            expected,
        } => {
            let holder = (*resolved_cells.get(*holder_cell_idx as usize)?)?.downcast::<Object>()?;
            let meta = holder.shape().lookup(&key.to_property_key(vm))?;
            if meta.offset != *expected_offset {
                return None;
            }
            let cell = extract_prototype_property_cell(holder, *expected_offset, *accessor_kind)?;
            expected.matches(vm, cell, target_realm).then_some(cell)
        }
        RelinkCell::Watchpoint(ws_spec) => {
            resolve_watchpoint(vm, ws_spec, target_realm, resolved_cells).map(Gc::upcast)
        }
    }
}

/// Attempts to relink `template` for `target_executable` / `target_function` in `target_realm` and install the
/// resulting `JitCode` directly, without running a background JIT compile. Returns `true` on success.
pub(crate) fn try_relink_and_install(
    vm: &Vm,
    target_executable: Gc<Executable>,
    target_function: Gc<EcmascriptFunctionObject>,
    target_realm: Gc<Realm>,
    template: &JitTemplate,
    compile_wait_budget: i32,
) -> bool {
    if vm.debugging_enabled() || target_executable.jit_compile_state() != CompileState::None {
        return false;
    }
    // ExecutableData is shareable across VMs. Code embeds pointers to this VM's stubs and
    // caches, so only its other realms may reuse it, even if a later VM reuses its address.
    if template.owner.as_ptr() != Arc::as_ptr(&vm.jit.template_owner) {
        return false;
    }
    let stats = &vm.jit.template_stats;
    inc(&stats.relink_attempts);

    // Check permanently-global NoHtmlDdaObjects first so stale pre-document.all templates self-evict immediately
    // without counting as permanent skips (they will re-capture once with the post-document.all code).
    if template
        .dependencies
        .iter()
        .any(|d| matches!(d, RelinkDependency::NoHtmlDdaObjects))
        && !super::dependencies::holds(vm, &Dependency::NoHtmlDdaObjects)
    {
        inc(&stats.relink_miss_dep);
        inc(&stats.miss_dep_htmldda);
        target_executable.code().clear_jit_template();
        return false;
    }

    if try_relink_and_install_inner(
        vm,
        target_executable,
        target_function,
        target_realm,
        template,
        compile_wait_budget,
    ) {
        return true;
    }
    note_relink_miss(&target_executable, template);
    false
}

fn try_relink_and_install_inner(
    vm: &Vm,
    target_executable: Gc<Executable>,
    target_function: Gc<EcmascriptFunctionObject>,
    target_realm: Gc<Realm>,
    template: &JitTemplate,
    compile_wait_budget: i32,
) -> bool {
    let stats = &vm.jit.template_stats;

    if !template.root_flags.matches(&target_executable, target_function) {
        inc(&stats.relink_miss_flags);
        return false;
    }

    // Arm array-iterator watchpoints on the target realm before entering DeferGc, matching `compile()`.
    if template.has_array_iterator_watchpoints {
        realm_watchpoints::array_iterators_have_no_return(vm, target_realm);
        realm_watchpoints::array_iterators_have_builtin_next(vm, target_realm);
        realm_watchpoints::arrays_have_builtin_iterator_method(vm, target_realm);
    }

    let defer_gc = DeferGc::new(vm);

    // 1. Resolve inlined executables first (non-allocating checks).
    let root_script_or_module = target_function.shared_data().script_or_module.word();
    let mut resolved_inlined: Vec<Option<ResolvedInlined>> = Vec::with_capacity(template.inlined_executables.len());
    let mut resolved_execs: Vec<Option<Gc<Executable>>> = Vec::with_capacity(template.inlined_executables.len() + 1);
    resolved_execs.push(Some(target_executable));

    for entry in &template.inlined_executables {
        match entry {
            RelinkInlinedExecutable::Unused => {
                resolved_inlined.push(None);
                resolved_execs.push(None);
            }
            RelinkInlinedExecutable::Ecmascript {
                source,
                callee_code,
                flags,
                same_script_or_module_as_root,
                ..
            } => {
                let Some(expected_code) = callee_code.upgrade() else {
                    inc(&stats.relink_miss_inlined);
                    return false;
                };
                let Some(resolved) = resolve_inlined_callee(
                    vm,
                    source,
                    &expected_code,
                    flags,
                    *same_script_or_module_as_root,
                    target_function,
                    target_realm,
                    root_script_or_module,
                    &resolved_inlined,
                    &resolved_execs,
                ) else {
                    inc(&stats.relink_miss_inlined);
                    return false;
                };
                resolved_execs.push(Some(resolved.executable));
                resolved_inlined.push(Some(resolved));
            }
        }
    }

    // 2. Resolve non-allocating cache-guided and captured-binding cells first so misses bail out before allocating.
    let mut resolved_cells: Vec<Option<Gc<CellHeader>>> = vec![None; template.cells.len()];
    for (idx, spec) in template.cells.iter().enumerate() {
        if matches!(
            spec,
            RelinkCell::PropertyCacheShape { .. }
                | RelinkCell::PropertyCachePrototype { .. }
                | RelinkCell::CallFeedbackNative { .. }
                | RelinkCell::CallFeedbackJsFunction { .. }
                | RelinkCell::CallFeedbackJsFunctionSharedData { .. }
                | RelinkCell::GlobalObjectProperty { .. }
                | RelinkCell::CapturedBinding { .. }
        ) {
            let Some(cell) = resolve_relink_cell(
                vm,
                spec,
                target_executable,
                target_function,
                target_realm,
                &resolved_inlined,
                &resolved_execs,
                &resolved_cells,
            ) else {
                inc(&stats.relink_miss_cell);
                return false;
            };
            resolved_cells[idx] = Some(cell);
        }
    }

    // 3. Resolve remaining primary and derived cells (up to 4 passes for chained derivations).
    for _ in 0..4 {
        let mut remaining = 0usize;
        let mut progress = false;
        for (idx, spec) in template.cells.iter().enumerate() {
            if resolved_cells[idx].is_some() {
                continue;
            }
            if let Some(cell) = resolve_relink_cell(
                vm,
                spec,
                target_executable,
                target_function,
                target_realm,
                &resolved_inlined,
                &resolved_execs,
                &resolved_cells,
            ) {
                resolved_cells[idx] = Some(cell);
                progress = true;
            } else {
                remaining += 1;
            }
        }
        if remaining == 0 {
            break;
        }
        if !progress {
            inc(&stats.relink_miss_cell);
            return false;
        }
    }

    if resolved_cells.iter().any(Option::is_none) {
        inc(&stats.relink_miss_cell);
        return false;
    }

    // 4. Resolve auxiliary cells used only by dependencies (e.g. StableShape not in embedded_cells).
    let mut resolved_aux: Vec<Gc<CellHeader>> = Vec::with_capacity(template.aux_cells.len());
    for spec in &template.aux_cells {
        let Some(cell) = resolve_relink_cell(
            vm,
            spec,
            target_executable,
            target_function,
            target_realm,
            &resolved_inlined,
            &resolved_execs,
            &resolved_cells,
        ) else {
            inc(&stats.relink_miss_dep);
            inc(&stats.miss_dep_aux);
            return false;
        };
        resolved_aux.push(cell);
    }

    // 5. Resolve and verify every dependency and global-property guard.
    let mut resolved_deps: Vec<Dependency> =
        Vec::with_capacity(template.dependencies.len() + template.global_property_guards.len() + 1);

    for dep in &template.dependencies {
        let (target_dep, is_stable, is_ws) = match dep {
            RelinkDependency::NoHtmlDdaObjects => (Dependency::NoHtmlDdaObjects, false, false),
            RelinkDependency::StableShapeEmbedded(cell_idx) => {
                let cell = resolved_cells[*cell_idx as usize].expect("all embedded cells resolved");
                (
                    Dependency::StableShape(CellId::from_address(cell.as_ptr() as u64)),
                    true,
                    false,
                )
            }
            RelinkDependency::StableShapeAux(aux_idx) => {
                let cell = resolved_aux[*aux_idx as usize];
                (
                    Dependency::StableShape(CellId::from_address(cell.as_ptr() as u64)),
                    true,
                    false,
                )
            }
            RelinkDependency::Watchpoint(ws_spec) => {
                let Some(ws) = resolve_watchpoint(vm, ws_spec, target_realm, &resolved_cells) else {
                    inc(&stats.relink_miss_dep);
                    inc(&stats.miss_dep_watchpoint);
                    return false;
                };
                (
                    Dependency::WatchpointSetValid(CellId::from_address(ws.as_ptr() as u64)),
                    false,
                    true,
                )
            }
        };
        if !super::dependencies::holds(vm, &target_dep) {
            inc(&stats.relink_miss_dep);
            if is_stable {
                inc(&stats.miss_dep_stable);
            } else if is_ws {
                inc(&stats.miss_dep_watchpoint);
            } else {
                inc(&stats.miss_dep_htmldda);
            }
            return false;
        }
        resolved_deps.push(target_dep);
    }

    let target_global_object = target_realm.global_object();
    let target_global_decl_env = target_realm.global_declarative_environment();
    if template.has_global_declarations_dependency {
        let decl_dep = Dependency::GlobalDeclarations {
            environment: CellId::from_address(target_global_decl_env.as_ptr() as u64),
            serial: target_global_decl_env.environment_serial_number(),
        };
        resolved_deps.push(decl_dep);
    }

    let target_intrinsics = target_realm.intrinsics();
    for guard in &template.global_property_guards {
        if target_global_decl_env.has_binding(&guard.key, None).unwrap_or(true) {
            inc(&stats.relink_miss_dep);
            inc(&stats.miss_dep_global_shadow);
            return false;
        }
        let Some(meta) = target_global_object
            .shape()
            .lookup(&PropertyKey::from(guard.key.clone()))
        else {
            inc(&stats.relink_miss_dep);
            inc(&stats.miss_dep_global_lookup);
            return false;
        };
        let actual_val = target_global_object.get_direct(meta.offset);
        let value_ok = match &guard.expected {
            GlobalGuardValue::EmbeddedCell { cell_idx, tag_mask } => {
                let expected_cell = resolved_cells[*cell_idx as usize].expect("all embedded cells resolved");
                actual_val.is_cell()
                    && actual_val.as_cell() == expected_cell
                    && (actual_val.0 & !crate::build_configuration::HEAP_REGION_OFFSET_MASK) == *tag_mask
            }
            GlobalGuardValue::IntrinsicObject(id) => target_intrinsics
                .resolve_intrinsic_object(vm, *id)
                .is_some_and(|obj| actual_val.is_object() && actual_val.as_object() == obj),
            GlobalGuardValue::PropertyValue(expected_prop) => {
                actual_val.is_cell() && expected_prop.matches(vm, actual_val.as_cell(), target_realm)
            }
            GlobalGuardValue::PrimitiveBits(bits) => actual_val.0 == *bits,
        };
        if !value_ok {
            inc(&stats.relink_miss_dep);
            inc(&stats.miss_dep_global_val);
            return false;
        }
        let prop_dep = Dependency::GlobalPropertyUnassigned {
            object: CellId::from_address(target_global_object.as_ptr() as u64),
            offset: meta.offset,
        };
        if !super::dependencies::holds(vm, &prop_dep) {
            inc(&stats.relink_miss_dep);
            inc(&stats.miss_dep_global_assigned);
            return false;
        }
        resolved_deps.push(prop_dep);
    }

    // 6. Patch scratch machine-code buffer with relocated target cell addresses and allocate ExecutableMemory once.
    let final_cells: Vec<Gc<CellHeader>> = resolved_cells
        .into_iter()
        .map(|cell| cell.expect("all embedded cells resolved"))
        .collect();
    let encoding = super::cell_encoding(vm);
    let perf_map = vm.jit.options.perf_map;
    let name = perf_map.then(|| super::describe_executable(&target_executable));
    let name_str = name.as_deref().unwrap_or("");
    let name_views: &[&str] = if perf_map { &[name_str] } else { &[] };
    let memory = {
        let mut caches = vm.jit.template_caches.borrow_mut();
        let code_bytes = &mut caches.code_scratch;
        code_bytes.clear();
        code_bytes.extend_from_slice(&template.code);
        for &reloc in &template.relocations {
            let cell_idx = reloc.cell as usize;
            let target_addr = final_cells[cell_idx].as_ptr() as u64;
            if target_addr == template.source_cell_addresses[cell_idx] {
                continue;
            }
            let offset = reloc.offset as usize;
            let size = reloc.kind.size();
            assert!(offset + size <= code_bytes.len());
            let mut old_bytes = [0u8; 8];
            old_bytes[..size].copy_from_slice(&code_bytes[offset..offset + size]);
            let new_bytes = relocation::relocated_bytes(reloc.kind, &old_bytes, target_addr, encoding);
            code_bytes[offset..offset + size].copy_from_slice(&new_bytes[..size]);
        }
        for &(offset, reference) in &template.executable_addresses {
            let address = match reference {
                ExecutableAddress::DirectCall(cell) => {
                    let Some(table) = vm.jit.entry_table.as_ref() else {
                        return false;
                    };
                    let Some(callee) = final_cells[cell.0 as usize].downcast::<Executable>() else {
                        inc(&stats.relink_miss_cell);
                        return false;
                    };
                    table.entry_address(callee.head.jit_entry_slot.get())
                }
                ExecutableAddress::PropertyCache {
                    executable,
                    cache_index,
                } => {
                    let Some(owner) = resolved_execs[executable as usize] else {
                        inc(&stats.relink_miss_inlined);
                        return false;
                    };
                    let Some(cache) = owner.property_lookup_caches().get(cache_index as usize) else {
                        inc(&stats.relink_miss_cell);
                        return false;
                    };
                    core::ptr::from_ref(cache) as u64
                }
            };
            let offset = offset as usize;
            code_bytes[offset..offset + 8].copy_from_slice(&address.to_le_bytes());
        }
        let block = CodeBlock {
            bytes: code_bytes,
            executable_len: template.data_offset as usize,
        };
        ExecutableMemory::allocate(vm.jit.code_allocator(), &[block], name_views, perf_map)
            .pop()
            .expect("one code was allocated")
    };

    // 7. Build SnapshotExecutables, JitCode, register dependencies, and install.
    let mut property_cache_sizes = Vec::with_capacity(template.root_property_cache_sizes.len());
    property_cache_sizes.extend_from_slice(&template.root_property_cache_sizes);
    let mut snapshot_entries = Vec::with_capacity(template.inlined_executables.len() + 1);
    snapshot_entries.push(SnapshotExecutable {
        executable: target_executable,
        function: None,
        known_exit_sites: target_executable.jit_exit_site_count(),
        known_builtin_exit_sites: target_executable.jit_builtin_exit_site_count(),
        property_cache_sizes_start: 0,
        property_cache_sizes_len: u32::try_from(template.root_property_cache_sizes.len())
            .expect("property cache sizes fit in u32"),
    });
    for (spec, resolved) in template.inlined_executables.iter().zip(resolved_inlined) {
        match (spec, resolved) {
            (
                RelinkInlinedExecutable::Ecmascript {
                    property_cache_sizes: sizes,
                    ..
                },
                Some(inlined),
            ) => {
                let start = u32::try_from(property_cache_sizes.len()).expect("property cache sizes fit in u32");
                property_cache_sizes.extend_from_slice(sizes);
                snapshot_entries.push(SnapshotExecutable {
                    executable: inlined.executable,
                    function: Some(InlinedFunction::Ecmascript(inlined.function)),
                    known_exit_sites: inlined.executable.jit_exit_site_count(),
                    known_builtin_exit_sites: 0,
                    property_cache_sizes_start: start,
                    property_cache_sizes_len: u32::try_from(sizes.len()).expect("property cache sizes fit in u32"),
                });
            }
            _ => {
                snapshot_entries.push(SnapshotExecutable {
                    executable: target_executable,
                    function: None,
                    known_exit_sites: 0,
                    known_builtin_exit_sites: 0,
                    property_cache_sizes_start: 0,
                    property_cache_sizes_len: 0,
                });
            }
        }
    }
    let snapshot_executables = SnapshotExecutables {
        entries: snapshot_entries,
        property_cache_sizes: property_cache_sizes.into_boxed_slice(),
    };

    let id = vm.jit.next_code_id();
    let mut code = JitCode::new(
        memory,
        DataMemory::allocate(vm.jit.data_allocator(), &template.tables),
        template.layout,
        final_cells,
        snapshot_executables,
        &defer_gc,
    );
    code.set_id(id);
    code.set_frame_offsets(template.site_index_frame_offset, template.register_dump_frame_offset);
    vm.jit.dependents.register(vm, target_executable, id, resolved_deps);

    let executable_head = Some(Executable::head(target_executable));
    vm.for_each_live_execution_context(|frame| {
        if !frame.runs_jit_code.get() && frame.executable.get() == executable_head {
            code.note_interpreted_frame(vm, frame, super::code::FRUITLESS_LOOP_CHECKS_AFTER_INSTALL);
        }
        ControlFlow::Continue(())
    });

    target_function.shared_data().note_jit_compile(vm);
    target_executable.install_jit_code(vm, code, compile_wait_budget, &defer_gc);
    target_executable.jit_state().template_installed.set(true);
    super::hints::note_installed(vm, &target_executable);
    drop(defer_gc);

    template.had_hit.store(true, Ordering::Relaxed);
    inc(&stats.relink_hits);
    if template.requires_profiling_calls {
        inc(&stats.relink_hits_cache_guided);
    } else {
        inc(&stats.relink_hits_zero_warmup);
    }
    true
}
