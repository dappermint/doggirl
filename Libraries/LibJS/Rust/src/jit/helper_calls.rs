/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The runtime helpers of the builtins JIT code calls without a native frame (`libjs_jit::snapshot::HelperCall`).
//! Each takes the VM, the `this` value and the arguments of the kinds its `HelperCall` lists (strings as values, int32
//! values as `i32`), runs no code, and returns what its `HelperResult` says, in 64 bits: the empty value where it
//! declines, having done nothing observable.

use ak::Utf16FlyString;
use libjs_jit::snapshot::Intrinsic;
use libjs_runtime_macros::{jit_abi, jit_function_address};

use crate::bytecode::executable::PropertyLookupCacheEntryType;
use crate::interpreter::vm::Vm;
use crate::layout::object::{IndexedStorageKind, Object};
use crate::layout::value::Value;
use crate::runtime::abstract_operations::{
    can_be_held_weakly, max_js_string_length, preserve_identity_of_value_held_weakly,
};
use crate::runtime::array::Array;
use crate::runtime::array_prototype::{
    array_join_has_seen, can_use_holey_shift_fast_path, can_use_packed_or_empty_array_fast_path,
    can_use_packed_shift_fast_path,
};
use crate::runtime::completion::Must;
use crate::runtime::keyed_collections::canonicalize_keyed_collection_key;
use crate::runtime::map::Map;
use crate::runtime::object::ORDINARY_OBJECT_METHODS;
use crate::runtime::object_constructor::{
    object_assign_running_no_code, object_entries_running_no_code, object_values_running_no_code,
};
use crate::runtime::primitive_string::PrimitiveString;
use crate::runtime::proxy_object::ProxyObject;
use crate::runtime::realm_watchpoints;
use crate::runtime::regexp_prototype::{regexp_builtin_exec_running_no_code, regexp_builtin_test_running_no_code};
use crate::runtime::set::Set;
use crate::runtime::shape::ShapeKey;
use crate::runtime::special_property_cache;
use crate::runtime::string_prototype::{StringPrototype, trim_primitive_string};
use crate::runtime::value::append_number_to_string;
use crate::runtime::weak_map::WeakMap;
use crate::runtime::weak_set::WeakSet;
use crate::utf16::{TrimMode, Utf16StringBuilder, Utf16View};

/// The address of the runtime helper of `intrinsic`, or 0 if JIT code calls it in another way. Every intrinsic with a
/// `HelperCall` has a helper here.
pub fn address(intrinsic: Intrinsic) -> u64 {
    match intrinsic {
        Intrinsic::StringPrototypeIndexOf => jit_function_address!(string_index_of),
        Intrinsic::StringPrototypeLastIndexOf => jit_function_address!(string_last_index_of),
        Intrinsic::StringPrototypeIncludes => jit_function_address!(string_includes),
        Intrinsic::StringPrototypeStartsWith => jit_function_address!(string_starts_with),
        Intrinsic::StringPrototypeEndsWith => jit_function_address!(string_ends_with),
        Intrinsic::StringPrototypeSlice => jit_function_address!(string_slice),
        Intrinsic::StringPrototypeSubstring => jit_function_address!(string_substring),
        Intrinsic::StringPrototypeToLowerCase => jit_function_address!(string_to_lowercase),
        Intrinsic::StringPrototypeToUpperCase => jit_function_address!(string_to_uppercase),
        Intrinsic::StringPrototypeTrim => jit_function_address!(string_trim),
        Intrinsic::StringPrototypeTrimStart => jit_function_address!(string_trim_start),
        Intrinsic::StringPrototypeTrimEnd => jit_function_address!(string_trim_end),
        Intrinsic::StringPrototypeSplit => jit_function_address!(string_split),
        Intrinsic::StringPrototypeReplace => jit_function_address!(string_replace),
        Intrinsic::ArrayIsArray => jit_function_address!(array_is_array),
        Intrinsic::ArrayPrototypePop => jit_function_address!(array_pop),
        Intrinsic::ArrayPrototypeShift => jit_function_address!(array_shift),
        Intrinsic::ArrayPrototypeSlice => jit_function_address!(array_slice),
        Intrinsic::ArrayPrototypeIndexOf => jit_function_address!(array_index_of),
        Intrinsic::ArrayPrototypeIncludes => jit_function_address!(array_includes),
        Intrinsic::ArrayPrototypeJoin => jit_function_address!(array_join),
        Intrinsic::RegExpPrototypeExec => jit_function_address!(regexp_exec),
        Intrinsic::RegExpPrototypeTest => jit_function_address!(regexp_test),
        Intrinsic::MapPrototypeGet => jit_function_address!(map_get),
        Intrinsic::NumberConstructor => jit_function_address!(number_constructor),
        Intrinsic::ObjectIs => jit_function_address!(object_is),
        Intrinsic::ObjectKeys => jit_function_address!(object_keys),
        Intrinsic::ObjectKeysLength => jit_function_address!(object_keys_length),
        Intrinsic::MapPrototypeHas => jit_function_address!(map_has),
        Intrinsic::MapPrototypeSet => jit_function_address!(map_set),
        Intrinsic::MapPrototypeDelete => jit_function_address!(map_delete),
        Intrinsic::SetPrototypeHas => jit_function_address!(set_has),
        Intrinsic::SetPrototypeAdd => jit_function_address!(set_add),
        Intrinsic::SetPrototypeDelete => jit_function_address!(set_delete),
        Intrinsic::WeakMapPrototypeGet => jit_function_address!(weak_map_get),
        Intrinsic::WeakMapPrototypeHas => jit_function_address!(weak_map_has),
        Intrinsic::WeakMapPrototypeSet => jit_function_address!(weak_map_set),
        Intrinsic::WeakMapPrototypeDelete => jit_function_address!(weak_map_delete),
        Intrinsic::WeakSetPrototypeHas => jit_function_address!(weak_set_has),
        Intrinsic::WeakSetPrototypeAdd => jit_function_address!(weak_set_add),
        Intrinsic::WeakSetPrototypeDelete => jit_function_address!(weak_set_delete),
        Intrinsic::ObjectValues => jit_function_address!(object_values),
        Intrinsic::ObjectEntries => jit_function_address!(object_entries),
        Intrinsic::ObjectCreate => jit_function_address!(object_create),
        Intrinsic::ObjectGetPrototypeOf => jit_function_address!(object_get_prototype_of),
        Intrinsic::ObjectPrototypeToString => jit_function_address!(object_to_string),
        Intrinsic::ObjectAssign => jit_function_address!(object_assign),
        Intrinsic::ReflectGet => jit_function_address!(reflect_get),
        Intrinsic::FunctionPrototypeApply
        | Intrinsic::FunctionPrototypeCall
        | Intrinsic::ArrayPrototypePush
        | Intrinsic::ArrayPrototypeSplice
        | Intrinsic::ObjectPrototypeHasOwnProperty
        | Intrinsic::ObjectHasOwn
        | Intrinsic::StringFromCharCode
        | Intrinsic::StringConstructor
        | Intrinsic::ArrayConstructor
        | Intrinsic::ObjectConstructor
        | Intrinsic::BooleanConstructor
        | Intrinsic::TypedArrayPrototypeLength
        | Intrinsic::MathMax
        | Intrinsic::MathMin
        | Intrinsic::GlobalIsNaN
        | Intrinsic::NumberIsNaN
        | Intrinsic::MathImul => 0,
    }
}

/// Number(value) agrees with ToNumber for these primitives. Leave observable coercion,
/// Symbol errors and the special BigInt conversion to the native call.
#[jit_abi]
extern "C" fn number_constructor(vm: &Vm, _receiver: u64, argument: u64) -> u64 {
    let argument = Value::from_bits(argument);
    if argument.is_object() || argument.is_symbol() || argument.is_bigint() {
        return Value::EMPTY.0;
    }
    argument.to_number(vm).must().0
}

/// Object.keys(argument) when enumeration only needs the shape. The builder checks
/// that the builtin belongs to the calling realm, which supplies the array prototype.
#[jit_abi]
extern "C" fn object_keys(vm: &Vm, _receiver: u64, argument: u64) -> u64 {
    let argument = Value::from_bits(argument);
    if !argument.is_object() {
        return Value::EMPTY.0;
    }
    let realm = vm.current_realm().expect("JIT code runs in a realm");
    crate::runtime::object_constructor::try_keys_from_shape(vm, realm, argument.as_object())
        .unwrap_or(Value::EMPTY)
        .0
}

/// Object.keys(argument).length, or -1 to resume at the call without running any user code.
#[jit_abi]
extern "C" fn object_keys_length(_vm: &Vm, _receiver: u64, argument: u64) -> u64 {
    let argument = Value::from_bits(argument);
    if argument.is_object() {
        let object = argument.as_object();
        if object.own_property_keys_are_those_of_its_shape()
            && let Some(count) = object.shape().cached_enumerable_string_key_count()
        {
            return count as u64;
        }
    }
    u64::from(u32::MAX)
}

/// Object.is compares even NaN to itself. Identical bits always suffice, including for signed zero.
#[jit_abi]
extern "C" fn object_is(_vm: &Vm, _receiver: u64, lhs: u64, rhs: u64) -> u64 {
    if lhs == rhs {
        return 1;
    }
    let (lhs, rhs) = (Value::from_bits(lhs), Value::from_bits(rhs));
    if lhs.is_string() && rhs.is_string() {
        return u64::from(*lhs.as_string() == *rhs.as_string());
    }
    u64::from(crate::runtime::value::same_value(lhs, rhs))
}

/// The string of a value JIT code checked to be a string.
fn string(value: u64) -> Value {
    let value = Value::from_bits(value);
    assert!(value.is_string());
    value
}

/// An int32 result, zero-extended.
fn int32(value: Value) -> u64 {
    // NB: Strings are shorter than 2^31 code units, so their indices are int32 values.
    u64::from(value.as_i32() as u32)
}

/// `string.indexOf(search_string, position)`.
#[jit_abi]
extern "C" fn string_index_of(_vm: &Vm, string_value: u64, search_string: u64, position: i32) -> u64 {
    let (string_value, search_string) = (string(string_value), string(search_string));
    int32(StringPrototype::index_of_string(
        string_value.as_string(),
        search_string.as_string(),
        f64::from(position),
    ))
}

/// `string.toLowerCase()`.
#[jit_abi]
extern "C" fn string_to_lowercase(vm: &Vm, string_value: u64) -> u64 {
    StringPrototype::to_lowercase_string(vm, string(string_value).as_string()).0
}

/// `string.toUpperCase()`.
#[jit_abi]
extern "C" fn string_to_uppercase(vm: &Vm, string_value: u64) -> u64 {
    StringPrototype::to_uppercase_string(vm, string(string_value).as_string()).0
}

/// `string.lastIndexOf(search_string, position)`.
#[jit_abi]
extern "C" fn string_last_index_of(_vm: &Vm, string_value: u64, search_string: u64, position: i32) -> u64 {
    let (string_value, search_string) = (string(string_value), string(search_string));
    int32(StringPrototype::last_index_of_string(
        string_value.as_string(),
        search_string.as_string(),
        f64::from(position),
    ))
}

/// `string.includes(search_string, position)`.
#[jit_abi]
extern "C" fn string_includes(_vm: &Vm, string_value: u64, search_string: u64, position: i32) -> u64 {
    let (string_value, search_string) = (string(string_value), string(search_string));
    u64::from(StringPrototype::includes_string(
        string_value.as_string(),
        search_string.as_string(),
        f64::from(position),
    ))
}

/// `string.startsWith(search_string, position)`.
#[jit_abi]
extern "C" fn string_starts_with(_vm: &Vm, string_value: u64, search_string: u64, position: i32) -> u64 {
    let (string_value, search_string) = (string(string_value), string(search_string));
    u64::from(StringPrototype::starts_with_string(
        string_value.as_string(),
        search_string.as_string(),
        f64::from(position),
    ))
}

/// `string.endsWith(search_string, end_position)`.
#[jit_abi]
extern "C" fn string_ends_with(_vm: &Vm, string_value: u64, search_string: u64, end_position: i32) -> u64 {
    let (string_value, search_string) = (string(string_value), string(search_string));
    u64::from(StringPrototype::ends_with_string(
        string_value.as_string(),
        search_string.as_string(),
        f64::from(end_position),
    ))
}

/// `string.slice(start, end)`.
#[jit_abi]
extern "C" fn string_slice(vm: &Vm, string_value: u64, start: i32, end: i32) -> u64 {
    StringPrototype::slice_string(vm, string(string_value).as_string(), start, end).0
}

/// `string.substring(start, end)`.
#[jit_abi]
extern "C" fn string_substring(vm: &Vm, string_value: u64, start: i32, end: i32) -> u64 {
    StringPrototype::substring_string(vm, string(string_value).as_string(), f64::from(start), f64::from(end)).0
}

/// `string.trim()`.
#[jit_abi]
extern "C" fn string_trim(vm: &Vm, string_value: u64) -> u64 {
    trim_primitive_string(vm, string(string_value).as_string(), TrimMode::Both).0
}

/// `string.trimStart()`.
#[jit_abi]
extern "C" fn string_trim_start(vm: &Vm, string_value: u64) -> u64 {
    trim_primitive_string(vm, string(string_value).as_string(), TrimMode::Left).0
}

/// `string.trimEnd()`.
#[jit_abi]
extern "C" fn string_trim_end(vm: &Vm, string_value: u64) -> u64 {
    trim_primitive_string(vm, string(string_value).as_string(), TrimMode::Right).0
}

/// `string.split(separator, limit)` for primitive strings and an undefined or int32 limit; declines otherwise.
#[jit_abi]
extern "C" fn string_split(vm: &Vm, string_value: u64, separator_value: u64, limit_value: u64) -> u64 {
    let limit_val = Value::from_bits(limit_value);
    let limit = if limit_val.is_undefined() {
        u32::MAX
    } else if limit_val.is_int32() {
        limit_val.as_i32() as u32
    } else {
        return Value::EMPTY.0;
    };
    let Some(realm) = vm.current_realm() else {
        return Value::EMPTY.0;
    };
    StringPrototype::split_string(
        vm,
        realm,
        string(string_value).as_string(),
        string(separator_value).as_string(),
        limit,
    )
    .0
}

/// `string.replace(search, replace)` for primitive strings.
#[jit_abi]
extern "C" fn string_replace(vm: &Vm, string_value: u64, search_value: u64, replace_value: u64) -> u64 {
    StringPrototype::replace_string(
        vm,
        string(string_value).as_string(),
        string(search_value).as_string(),
        string(replace_value).as_string(),
    )
    .unwrap_or(Value::EMPTY)
    .0
}

fn optional_integer_or_infinity(value: Value, default: f64) -> Option<f64> {
    if value.is_undefined() {
        Some(default)
    } else if value.is_int32() {
        Some(f64::from(value.as_i32()))
    } else if value.is_number() {
        let number = value.as_f64();
        Some(if number.is_nan() || number == 0.0 {
            0.0
        } else if number.is_infinite() {
            number
        } else {
            number.trunc()
        })
    } else {
        None
    }
}

fn is_empty_simple_array(array: &Array) -> bool {
    array.indexed_storage_kind() == IndexedStorageKind::None
        && array.indexed_array_like_size() == 0
        && !array.is_proxy_target()
        && !array.may_interfere_with_indexed_property_access()
}

/// `Array.isArray(arg)` for non-Proxy values; declines on Proxy so the slow path validates revocation.
#[jit_abi]
extern "C" fn array_is_array(_vm: &Vm, _receiver: u64, argument: u64) -> u64 {
    let value = Value::from_bits(argument);
    if !value.is_object() {
        return Value::FALSE.0;
    }
    let object = value.as_object();
    if object.is::<Array>() {
        return Value::TRUE.0;
    }
    if object.is::<ProxyObject>() {
        return Value::EMPTY.0;
    }
    Value::FALSE.0
}

/// `array.pop()` for packed or empty simple arrays with writable length; declines otherwise.
#[jit_abi]
extern "C" fn array_pop(_vm: &Vm, this_value: u64) -> u64 {
    let value = Value::from_bits(this_value);
    if !value.is_object() {
        return Value::EMPTY.0;
    }
    let Some(array) = value.as_object().downcast::<Array>() else {
        return Value::EMPTY.0;
    };
    if !array.length_is_writable() {
        return Value::EMPTY.0;
    }
    if is_empty_simple_array(&array) {
        return Value::UNDEFINED.0;
    }
    if array.is_simple_packed_array() {
        if array.indexed_array_like_size() == 0 {
            return Value::UNDEFINED.0;
        }
        let last = array.indexed_take_last();
        return if last.value.is_empty() {
            Value::UNDEFINED.0
        } else {
            last.value.0
        };
    }
    Value::EMPTY.0
}

/// `array.shift()` for packed/holey/empty simple arrays with writable length; declines otherwise.
#[jit_abi]
extern "C" fn array_shift(_vm: &Vm, this_value: u64) -> u64 {
    let value = Value::from_bits(this_value);
    if !value.is_object() {
        return Value::EMPTY.0;
    }
    let Some(array) = value.as_object().downcast::<Array>() else {
        return Value::EMPTY.0;
    };
    if !array.length_is_writable() {
        return Value::EMPTY.0;
    }
    if array.indexed_array_like_size() == 0 {
        if is_empty_simple_array(&array) || array.is_simple_packed_array() || can_use_holey_shift_fast_path(&array) {
            return Value::UNDEFINED.0;
        }
        return Value::EMPTY.0;
    }
    if can_use_packed_shift_fast_path(&array) || can_use_holey_shift_fast_path(&array) {
        let first = array.indexed_take_first().value;
        return if first.is_empty() { Value::UNDEFINED.0 } else { first.0 };
    }
    Value::EMPTY.0
}

/// `array.slice(start, end)` for packed or empty arrays with unchanged Array species and numeric/undefined bounds.
#[jit_abi]
extern "C" fn array_slice(vm: &Vm, this_value: u64, start_arg: u64, end_arg: u64) -> u64 {
    let value = Value::from_bits(this_value);
    if !value.is_object() {
        return Value::EMPTY.0;
    }
    let Some(array) = value.as_object().downcast::<Array>() else {
        return Value::EMPTY.0;
    };
    if !can_use_packed_or_empty_array_fast_path(&array) {
        return Value::EMPTY.0;
    }
    let Some(realm) = vm.current_realm() else {
        return Value::EMPTY.0;
    };
    if array.shape().prototype() != Some(realm.array_prototype())
        || array.shape().lookup(&vm.names.constructor).is_some()
        || !realm_watchpoints::array_species_is_unchanged(vm, realm)
    {
        return Value::EMPTY.0;
    }
    let initial_length = f64::from(array.indexed_array_like_size());
    let Some(relative_start) = optional_integer_or_infinity(Value::from_bits(start_arg), 0.0) else {
        return Value::EMPTY.0;
    };
    let Some(relative_end) = optional_integer_or_infinity(Value::from_bits(end_arg), initial_length) else {
        return Value::EMPTY.0;
    };
    let actual_start = if relative_start == f64::NEG_INFINITY {
        0.0
    } else if relative_start < 0.0 {
        (initial_length + relative_start).max(0.0)
    } else {
        relative_start.min(initial_length)
    };
    let final_ = if relative_end == f64::NEG_INFINITY {
        0.0
    } else if relative_end < 0.0 {
        (initial_length + relative_end).max(0.0)
    } else {
        relative_end.min(initial_length)
    };
    let start = actual_start as u32;
    let end = final_ as u32;
    let result_array = Array::create_empty(vm, realm);
    if start < end {
        array.copy_packed_elements_range_to(start, end, &result_array);
    }
    Value::from_object(result_array).0
}

/// `array.indexOf(searchElement, fromIndex)` for packed or empty simple arrays.
#[jit_abi]
extern "C" fn array_index_of(_vm: &Vm, this_value: u64, search_element: u64, from_index: u64) -> u64 {
    let value = Value::from_bits(this_value);
    if !value.is_object() {
        return Value::EMPTY.0;
    }
    let Some(array) = value.as_object().downcast::<Array>() else {
        return Value::EMPTY.0;
    };
    if is_empty_simple_array(&array) {
        return Value::from_i32(-1).0;
    }
    if !array.is_simple_packed_array() {
        return Value::EMPTY.0;
    }
    let length = array.indexed_array_like_size();
    if length == 0 {
        return Value::from_i32(-1).0;
    }
    let Some(n) = optional_integer_or_infinity(Value::from_bits(from_index), 0.0) else {
        return Value::EMPTY.0;
    };
    if n == f64::INFINITY || n >= f64::from(length) {
        return Value::from_i32(-1).0;
    }
    let k = if n == f64::NEG_INFINITY {
        0
    } else if n >= 0.0 {
        n as u32
    } else {
        (f64::from(length) + n).max(0.0) as u32
    };
    match array.indexed_packed_index_of(Value::from_bits(search_element), k) {
        Some(index) => Value::from_f64(f64::from(index)).0,
        None => Value::from_i32(-1).0,
    }
}

/// `array.includes(searchElement, fromIndex)` for packed or empty simple arrays.
#[jit_abi]
extern "C" fn array_includes(_vm: &Vm, this_value: u64, search_element: u64, from_index: u64) -> u64 {
    let value = Value::from_bits(this_value);
    if !value.is_object() {
        return Value::EMPTY.0;
    }
    let Some(array) = value.as_object().downcast::<Array>() else {
        return Value::EMPTY.0;
    };
    if is_empty_simple_array(&array) {
        return Value::FALSE.0;
    }
    if !array.is_simple_packed_array() {
        return Value::EMPTY.0;
    }
    let length = array.indexed_array_like_size();
    if length == 0 {
        return Value::FALSE.0;
    }
    let Some(n) = optional_integer_or_infinity(Value::from_bits(from_index), 0.0) else {
        return Value::EMPTY.0;
    };
    if n == f64::INFINITY || n >= f64::from(length) {
        return Value::FALSE.0;
    }
    let k = if n == f64::NEG_INFINITY {
        0
    } else if n >= 0.0 {
        n as u32
    } else {
        (f64::from(length) + n).max(0.0) as u32
    };
    Value::from_bool(array.indexed_packed_includes(Value::from_bits(search_element), k)).0
}

/// `array.join(separator)` for packed or empty simple arrays containing only primitive values (excluding Symbol/BigInt).
#[jit_abi]
extern "C" fn array_join(vm: &Vm, this_value: u64, separator_arg: u64) -> u64 {
    let value = Value::from_bits(this_value);
    if !value.is_object() {
        return Value::EMPTY.0;
    }
    let this_object = value.as_object();
    let Some(array) = this_object.downcast::<Array>() else {
        return Value::EMPTY.0;
    };
    if array_join_has_seen(this_object) || !(is_empty_simple_array(&array) || array.is_simple_packed_array()) {
        return Value::EMPTY.0;
    }
    let separator_val = Value::from_bits(separator_arg);
    if !separator_val.is_undefined() && !separator_val.is_string() {
        return Value::EMPTY.0;
    }
    let length = array.indexed_array_like_size();
    if length == 0 {
        return Value::from_string(vm.empty_string()).0;
    }
    for index in 0..length {
        let element = array.indexed_element(index);
        if !(element.is_string() || element.is_number() || element.is_nullish() || element.is_boolean()) {
            return Value::EMPTY.0;
        }
    }
    if length == 1 {
        let element = array.indexed_element(0);
        if element.is_string() {
            return element.0;
        }
        if element.is_nullish() {
            return Value::from_string(vm.empty_string()).0;
        }
    }
    let separator_string = (length > 1 && !separator_val.is_undefined()).then(|| separator_val.as_string());
    // Coercion is side-effect free for the primitives checked above. On overflow, let the
    // ordinary join throw its RangeError before flattening a rope that cannot fit.
    let limit = max_js_string_length();
    let separator_length = separator_string.as_ref().map_or(1, |s| s.length_in_utf16_code_units());
    if (length as usize - 1).saturating_mul(separator_length) > limit {
        return Value::EMPTY.0;
    }
    let separator = separator_string
        .as_ref()
        .map_or(Utf16View::Ascii(b","), |string| string.utf16_string_view());
    let element_capacity = (length as usize).min(1024) * 8;
    let separator_capacity = (length as usize).saturating_sub(1).min(1024) * separator.length_in_code_units().min(8);
    let mut builder = Utf16StringBuilder::with_capacity(element_capacity + separator_capacity);
    for index in 0..length {
        if index > 0 {
            if separator_length > limit - builder.len() {
                return Value::EMPTY.0;
            }
            builder.append(separator);
        }
        let element = array.indexed_element(index);
        if element.is_nullish() {
            continue;
        }
        if element.is_string() {
            let string = element.as_string();
            if string.length_in_utf16_code_units() > limit - builder.len() {
                return Value::EMPTY.0;
            }
            builder.append(string.utf16_string_view());
        } else {
            if element.is_number() {
                append_number_to_string(&mut builder, element.as_f64());
            } else {
                builder.append(Utf16View::Ascii(if element.as_bool() { b"true" } else { b"false" }));
            }
            if builder.len() > limit {
                return Value::EMPTY.0;
            }
        }
    }
    Value::from_string(PrimitiveString::create(vm, builder.to_utf16_string())).0
}

/// `regexp.exec(string)`, for a RegExp object `regexp` whose exec runs no code (see
/// `regexp_builtin_exec_running_no_code()`).
#[jit_abi]
extern "C" fn regexp_exec(vm: &Vm, regexp: u64, string_value: u64) -> u64 {
    regexp_builtin_exec_running_no_code(vm, Value::from_bits(regexp), string(string_value).as_string())
        .map_or(Value::EMPTY.0, |result| result.0)
}

/// `regexp.test(string)`, for an unmodified RegExp object whose test runs no code (see
/// `regexp_builtin_test_running_no_code()`).
#[jit_abi]
extern "C" fn regexp_test(vm: &Vm, regexp: u64, string_value: u64) -> u64 {
    regexp_builtin_test_running_no_code(vm, Value::from_bits(regexp), string(string_value).as_string())
        .map_or(Value::EMPTY.0, |result| result.0)
}

/// The Map a `this` value is, if it is one.
fn map(value: u64) -> Option<crate::layout::cell::Gc<Map>> {
    let value = Value::from_bits(value);
    if !value.is_object() {
        return None;
    }
    value.as_object().downcast::<Map>()
}

/// `map.get(key)`, or the empty value if the `this` value is no Map.
#[jit_abi]
extern "C" fn map_get(_vm: &Vm, map_value: u64, key: u64) -> u64 {
    let Some(map) = map(map_value) else {
        return Value::EMPTY.0;
    };
    map.map_get(canonicalize_keyed_collection_key(Value::from_bits(key)))
        .unwrap_or(Value::UNDEFINED)
        .0
}

/// `map.has(key)`, or the empty value if the `this` value is no Map.
#[jit_abi]
extern "C" fn map_has(_vm: &Vm, map_value: u64, key: u64) -> u64 {
    let Some(map) = map(map_value) else {
        return Value::EMPTY.0;
    };
    Value::from_bool(map.map_has(canonicalize_keyed_collection_key(Value::from_bits(key)))).0
}

/// `map.set(key, value)`, or the empty value if the `this` value is no Map.
#[jit_abi]
extern "C" fn map_set(vm: &Vm, map_value: u64, key: u64, value: u64) -> u64 {
    let Some(map) = map(map_value) else {
        return Value::EMPTY.0;
    };
    map.map_set(
        vm,
        canonicalize_keyed_collection_key(Value::from_bits(key)),
        Value::from_bits(value),
    );
    map_value
}

/// The Set a `this` value is, if it is one.
fn set(value: u64) -> Option<crate::layout::cell::Gc<Set>> {
    let value = Value::from_bits(value);
    if !value.is_object() {
        return None;
    }
    value.as_object().downcast::<Set>()
}

/// `set.has(key)`, or the empty value if the `this` value is no Set.
#[jit_abi]
extern "C" fn set_has(_vm: &Vm, set_value: u64, key: u64) -> u64 {
    let Some(set) = set(set_value) else {
        return Value::EMPTY.0;
    };
    Value::from_bool(set.set_has(canonicalize_keyed_collection_key(Value::from_bits(key)))).0
}

/// `set.add(key)`, or the empty value if the `this` value is no Set.
#[jit_abi]
extern "C" fn set_add(vm: &Vm, set_value: u64, key: u64) -> u64 {
    let Some(set) = set(set_value) else {
        return Value::EMPTY.0;
    };
    set.set_add(vm, canonicalize_keyed_collection_key(Value::from_bits(key)));
    set_value
}

/// `map.delete(key)`, or the empty value if the `this` value is no Map.
#[jit_abi]
extern "C" fn map_delete(vm: &Vm, map_value: u64, key: u64) -> u64 {
    let Some(map) = map(map_value) else {
        return Value::EMPTY.0;
    };
    Value::from_bool(map.map_remove(vm, canonicalize_keyed_collection_key(Value::from_bits(key)))).0
}

/// `set.delete(key)`, or the empty value if the `this` value is no Set.
#[jit_abi]
extern "C" fn set_delete(vm: &Vm, set_value: u64, key: u64) -> u64 {
    let Some(set) = set(set_value) else {
        return Value::EMPTY.0;
    };
    Value::from_bool(set.set_remove(vm, canonicalize_keyed_collection_key(Value::from_bits(key)))).0
}

fn weak_map(value: u64) -> Option<crate::layout::cell::Gc<WeakMap>> {
    let value = Value::from_bits(value);
    if !value.is_object() {
        return None;
    }
    value.as_object().downcast::<WeakMap>()
}

#[jit_abi]
extern "C" fn weak_map_get(_vm: &Vm, weak_map_value: u64, key: u64) -> u64 {
    let Some(weak_map) = weak_map(weak_map_value) else {
        return Value::EMPTY.0;
    };
    let key = Value::from_bits(key);
    if !can_be_held_weakly(key) {
        return Value::UNDEFINED.0;
    }
    weak_map.weak_map_get(key.as_cell()).unwrap_or(Value::UNDEFINED).0
}

#[jit_abi]
extern "C" fn weak_map_has(_vm: &Vm, weak_map_value: u64, key: u64) -> u64 {
    let Some(weak_map) = weak_map(weak_map_value) else {
        return Value::EMPTY.0;
    };
    let key = Value::from_bits(key);
    if !can_be_held_weakly(key) {
        return Value::FALSE.0;
    }
    Value::from_bool(weak_map.weak_map_has(key.as_cell())).0
}

#[jit_abi]
extern "C" fn weak_map_set(vm: &Vm, weak_map_value: u64, key: u64, value: u64) -> u64 {
    let Some(weak_map) = weak_map(weak_map_value) else {
        return Value::EMPTY.0;
    };
    let key = Value::from_bits(key);
    if !can_be_held_weakly(key) {
        return Value::EMPTY.0;
    }
    preserve_identity_of_value_held_weakly(key);
    weak_map.weak_map_set(vm, key.as_cell(), Value::from_bits(value));
    weak_map_value
}

#[jit_abi]
extern "C" fn weak_map_delete(vm: &Vm, weak_map_value: u64, key: u64) -> u64 {
    let Some(weak_map) = weak_map(weak_map_value) else {
        return Value::EMPTY.0;
    };
    let key = Value::from_bits(key);
    if !can_be_held_weakly(key) {
        return Value::FALSE.0;
    }
    Value::from_bool(weak_map.weak_map_remove(vm, key.as_cell())).0
}

fn weak_set(value: u64) -> Option<crate::layout::cell::Gc<WeakSet>> {
    let value = Value::from_bits(value);
    if !value.is_object() {
        return None;
    }
    value.as_object().downcast::<WeakSet>()
}

#[jit_abi]
extern "C" fn weak_set_has(_vm: &Vm, weak_set_value: u64, key: u64) -> u64 {
    let Some(weak_set) = weak_set(weak_set_value) else {
        return Value::EMPTY.0;
    };
    let key = Value::from_bits(key);
    if !can_be_held_weakly(key) {
        return Value::FALSE.0;
    }
    Value::from_bool(weak_set.weak_set_has(key.as_cell())).0
}

#[jit_abi]
extern "C" fn weak_set_add(vm: &Vm, weak_set_value: u64, key: u64) -> u64 {
    let Some(weak_set) = weak_set(weak_set_value) else {
        return Value::EMPTY.0;
    };
    let key = Value::from_bits(key);
    if !can_be_held_weakly(key) {
        return Value::EMPTY.0;
    }
    preserve_identity_of_value_held_weakly(key);
    weak_set.weak_set_add(vm, key.as_cell());
    weak_set_value
}

#[jit_abi]
extern "C" fn weak_set_delete(vm: &Vm, weak_set_value: u64, key: u64) -> u64 {
    let Some(weak_set) = weak_set(weak_set_value) else {
        return Value::EMPTY.0;
    };
    let key = Value::from_bits(key);
    if !can_be_held_weakly(key) {
        return Value::FALSE.0;
    }
    Value::from_bool(weak_set.weak_set_remove(vm, key.as_cell())).0
}

/// `Object.values(value)` for an ordinary non-dictionary object with no own accessors; declines with empty otherwise.
#[jit_abi]
extern "C" fn object_values(vm: &Vm, _receiver: u64, value: u64) -> u64 {
    let value = Value::from_bits(value);
    if !value.is_object() {
        return Value::EMPTY.0;
    }
    let Some(realm) = vm.current_realm() else {
        return Value::EMPTY.0;
    };
    object_values_running_no_code(vm, realm, value.as_object()).map_or(Value::EMPTY.0, |result| result.0)
}

/// `Object.entries(value)` for an ordinary non-dictionary object with contiguous enumerable non-accessor properties;
/// declines with empty otherwise.
#[jit_abi]
extern "C" fn object_entries(vm: &Vm, _receiver: u64, value: u64) -> u64 {
    let value = Value::from_bits(value);
    if !value.is_object() {
        return Value::EMPTY.0;
    }
    let Some(realm) = vm.current_realm() else {
        return Value::EMPTY.0;
    };
    object_entries_running_no_code(vm, realm, value.as_object()).map_or(Value::EMPTY.0, |result| result.0)
}

/// `Object.create(prototype, properties)` when `prototype` is an object or null and `properties` is undefined.
#[jit_abi]
extern "C" fn object_create(vm: &Vm, _receiver: u64, prototype: u64, properties: u64) -> u64 {
    let prototype = Value::from_bits(prototype);
    let properties = Value::from_bits(properties);
    if !properties.is_undefined() || (!prototype.is_object() && !prototype.is_null()) {
        return Value::EMPTY.0;
    }
    let Some(realm) = vm.current_realm() else {
        return Value::EMPTY.0;
    };
    Value::from_object(Object::create(
        vm,
        realm,
        (!prototype.is_null()).then(|| prototype.as_object()),
    ))
    .0
}

/// `Object.getPrototypeOf(value)` for objects with ordinary `[[GetPrototypeOf]]`; declines otherwise.
#[jit_abi]
extern "C" fn object_get_prototype_of(_vm: &Vm, _receiver: u64, value: u64) -> u64 {
    let value = Value::from_bits(value);
    if !value.is_object() {
        return Value::EMPTY.0;
    }
    let object = value.as_object();
    if !object.has_ordinary_get_prototype_of() {
        return Value::EMPTY.0;
    }
    object.shape().prototype().map_or(Value::NULL, Value::from_object).0
}

/// `Object.prototype.toString.call(this_value)` for nullish values and cache-hit objects; declines otherwise.
#[jit_abi]
extern "C" fn object_to_string(vm: &Vm, this_value: u64) -> u64 {
    let value = Value::from_bits(this_value);
    if value.is_object() {
        return special_property_cache::object_to_string(&value.as_object())
            .map_or(Value::EMPTY.0, |string| Value::from_string(string).0);
    }
    if value.is_undefined() {
        return Value::from_string(PrimitiveString::create_from_fly_string(
            vm,
            &Utf16FlyString::from_utf8("[object Undefined]"),
        ))
        .0;
    }
    if value.is_null() {
        return Value::from_string(PrimitiveString::create_from_fly_string(
            vm,
            &Utf16FlyString::from_utf8("[object Null]"),
        ))
        .0;
    }
    if let Some(string) = crate::runtime::object_prototype::primitive_object_to_string(vm, value) {
        return Value::from_string(string).0;
    }
    Value::EMPTY.0
}

/// `Object.assign(target, src1, src2, src3)` for ordinary cached shapes without running any JS code; declines with
/// empty otherwise.
#[jit_abi]
extern "C" fn object_assign(vm: &Vm, _receiver: u64, target: u64, src1: u64, src2: u64, src3: u64) -> u64 {
    object_assign_running_no_code(
        vm,
        Value::from_bits(target),
        Value::from_bits(src1),
        Value::from_bits(src2),
        Value::from_bits(src3),
    )
    .map_or(Value::EMPTY.0, |result| result.0)
}

/// `Reflect.get(target, key [, receiver])` for ordinary packed array indices and VM-cached non-accessor string
/// lookups without running any JS code; declines with empty otherwise so the slow path runs with all arguments.
#[jit_abi]
extern "C" fn reflect_get(vm: &Vm, _this: u64, target: u64, key: u64) -> u64 {
    let target = Value::from_bits(target);
    if !target.is_object() {
        return Value::EMPTY.0;
    }
    let target_object = target.as_object();
    if !core::ptr::fn_addr_eq(
        target_object.methods().internal_get,
        ORDINARY_OBJECT_METHODS.internal_get,
    ) {
        return Value::EMPTY.0;
    }
    let key = Value::from_bits(key);
    if key.is_non_negative_int32() {
        if !target_object.may_interfere_with_indexed_property_access()
            && target_object.indexed_storage_kind() == IndexedStorageKind::Packed
        {
            let index = key.as_i32() as u32;
            if index < target_object.indexed_packed_element_count() {
                return target_object.indexed_element(index).0;
            }
        }
        return Value::EMPTY.0;
    }
    if !key.is_string() || !target_object.is_cacheable_across_realms() {
        return Value::EMPTY.0;
    }
    let is_array = target_object.is::<Array>();
    if !is_array
        && !core::ptr::fn_addr_eq(
            target_object.methods().internal_get_own_property,
            ORDINARY_OBJECT_METHODS.internal_get_own_property,
        )
    {
        return Value::EMPTY.0;
    }
    let key_string = key.as_string();
    let Some(resolved) = key_string.resolved_utf16_string() else {
        return Value::EMPTY.0;
    };
    let name_identity = resolved.raw_identity();
    if is_array && name_identity == vm.names.length.as_string().raw_identity() {
        return Value::from_f64(f64::from(target_object.indexed_array_like_size())).0;
    }
    let shape = target_object.shape();
    let Some((entry, _)) = vm
        .keyed_property_lookup_cache()
        .lookup_by_name_identity_with_getter(shape, name_identity)
    else {
        return Value::EMPTY.0;
    };
    if entry.shape_key() != Some(ShapeKey::of(shape)) {
        return Value::EMPTY.0;
    }
    match entry.entry_type {
        PropertyLookupCacheEntryType::GetOwnProperty => {
            let value = target_object.get_direct(entry.property_offset);
            if value.is_accessor() { Value::EMPTY.0 } else { value.0 }
        }
        PropertyLookupCacheEntryType::GetPropertyInPrototypeChain => {
            if !entry
                .prototype_chain_validity
                .is_some_and(|validity| validity.is_valid())
            {
                return Value::EMPTY.0;
            }
            let prototype = entry.prototype.expect("an inherited property has a holder");
            let value = prototype.get_direct(entry.property_offset);
            if value.is_accessor() { Value::EMPTY.0 } else { value.0 }
        }
        PropertyLookupCacheEntryType::GetMissingProperty
            if target_object.is_cacheable_for_property_absence()
                && (shape.prototype().is_none()
                    || entry
                        .prototype_chain_validity
                        .is_some_and(|validity| validity.is_valid())) =>
        {
            Value::UNDEFINED.0
        }
        _ => Value::EMPTY.0,
    }
}
