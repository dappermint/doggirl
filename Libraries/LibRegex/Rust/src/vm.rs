/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Backtracking regex VM operating on ASCII or WTF-16 input.
//!
//! Executes the compiled matcher against an input string using an explicit
//! backtrack stack instead of recursion.
//!
//! Spec:
//! - <https://tc39.es/ecma262/#sec-pattern-semantics>
//! - <https://tc39.es/ecma262/#sec-regexpbuiltinexec>
use core::cell::Cell;
use core::sync::atomic::{AtomicBool, Ordering};

use crate::bytecode::*;

/// Maximum number of steps before aborting (prevents ReDoS).
const MATCH_LIMIT: u64 = 10_000_000;

/// How many steps a match runs between looks at the interrupt flag of its thread.
const INTERRUPT_POLL_INTERVAL: u64 = 1 << 20;

thread_local! {
    static INTERRUPT_FLAG: Cell<*const AtomicBool> = const { Cell::new(core::ptr::null()) };
}

/// Makes matches on this thread give up as if they reached their limit once `flag` is set. MATCH_LIMIT only limits one
/// start position, so without this a catastrophic pattern can keep going for as long as its input is long. `flag` may be
/// null, and otherwise must stay valid until it is replaced.
pub fn set_interrupt_flag_of_this_thread(flag: *const AtomicBool) {
    INTERRUPT_FLAG.set(flag);
}

fn is_interrupted() -> bool {
    let flag = INTERRUPT_FLAG.get();
    // SAFETY: The flag stays valid until it is replaced.
    !flag.is_null() && unsafe { &*flag }.load(Ordering::Relaxed)
}

/// Tri-state result from a single VM execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VmResult {
    Match,
    NoMatch,
    LimitExceeded,
    /// Like LimitExceeded, but the search ends here instead of going on at the next start position.
    Interrupted,
}

/// Exact 16-byte NEON nibble-lookup table for any subset of ASCII bytes (`0..128`).
#[cfg(target_arch = "aarch64")]
#[derive(Clone, Copy)]
pub struct AsciiNibbleLut {
    lo: [u8; 16],
}

#[cfg(target_arch = "aarch64")]
impl AsciiNibbleLut {
    pub(crate) fn from_byte_table(table: &[bool; 256]) -> Option<Self> {
        if table[128..].iter().any(|&b| b) {
            return None;
        }
        let mut lo = [0u8; 16];
        for (b, &present) in table[..128].iter().enumerate() {
            if present {
                lo[b & 0x0F] |= 1u8 << (b >> 4);
            }
        }
        Some(Self { lo })
    }

    #[inline(always)]
    pub(crate) fn lo(&self) -> &[u8; 16] {
        &self.lo
    }
}

#[cfg(target_arch = "aarch64")]
#[inline]
fn find_ascii_nibble_lut_bytes_neon<const NEGATED: bool>(slice: &[u8], lo: &[u8; 16]) -> Option<usize> {
    use core::arch::aarch64::*;
    const HI_LUT: [u8; 16] = [1, 2, 4, 8, 16, 32, 64, 128, 0, 0, 0, 0, 0, 0, 0, 0];

    let len = slice.len();
    let ptr = slice.as_ptr();
    let mut offset = 0usize;
    // SAFETY: NEON is always available on aarch64, and every 16-byte load stays within `slice` (`offset + 16 <= len`).
    unsafe {
        let lo_v = vld1q_u8(lo.as_ptr());
        let hi_v = vld1q_u8(HI_LUT.as_ptr());
        let mask_0f = vdupq_n_u8(0x0F);
        while offset + 16 <= len {
            let v = vld1q_u8(ptr.add(offset));
            let lo_bits = vqtbl1q_u8(lo_v, vandq_u8(v, mask_0f));
            let hi_bits = vqtbl1q_u8(hi_v, vshrq_n_u8::<4>(v));
            let mut hit = vtstq_u8(lo_bits, hi_bits);
            if NEGATED {
                hit = vmvnq_u8(hit);
            }
            let mask = vget_lane_u64(vreinterpret_u64_u8(vshrn_n_u16(vreinterpretq_u16_u8(hit), 4)), 0);
            if mask != 0 {
                return Some(offset + (mask.trailing_zeros() / 4) as usize);
            }
            offset += 16;
        }
    }
    while offset < len {
        let byte = slice[offset];
        let in_set = byte < 0x80 && (lo[(byte & 0x0F) as usize] & (1u8 << (byte >> 4))) != 0;
        if in_set != NEGATED {
            return Some(offset);
        }
        offset += 1;
    }
    None
}

#[cfg(target_arch = "aarch64")]
#[inline]
fn find_ascii_nibble_lut_u16_neon<const NEGATED: bool>(slice: &[u16], lo: &[u8; 16]) -> Option<usize> {
    use core::arch::aarch64::*;
    const HI_LUT: [u8; 16] = [1, 2, 4, 8, 16, 32, 64, 128, 0, 0, 0, 0, 0, 0, 0, 0];

    let len = slice.len();
    let ptr = slice.as_ptr();
    let mut offset = 0usize;
    // SAFETY: NEON is always available on aarch64, and every 8-lane load stays within `slice` (`offset + 8 <= len`).
    unsafe {
        let lo_v = vld1q_u8(lo.as_ptr());
        let hi_v = vld1q_u8(HI_LUT.as_ptr());
        let mask_0f = vdup_n_u8(0x0F);
        let max_ascii = vdupq_n_u16(0x7F);
        while offset + 8 <= len {
            let v = vld1q_u16(ptr.add(offset));
            let non_ascii = vmovn_u16(vcgtq_u16(v, max_ascii));
            let narrow = vmovn_u16(v);
            let lo_bits = vqtbl1_u8(lo_v, vand_u8(narrow, mask_0f));
            let hi_bits = vqtbl1_u8(hi_v, vshr_n_u8::<4>(narrow));
            let mut hit = vbic_u8(vtst_u8(lo_bits, hi_bits), non_ascii);
            if NEGATED {
                hit = vmvn_u8(hit);
            }
            let mask = vget_lane_u64(vreinterpret_u64_u8(hit), 0);
            if mask != 0 {
                return Some(offset + (mask.trailing_zeros() / 8) as usize);
            }
            offset += 8;
        }
    }
    while offset < len {
        let cu = slice[offset];
        let in_set = cu < 0x80 && (lo[(cu & 0x0F) as usize] & (1u8 << (cu >> 4))) != 0;
        if in_set != NEGATED {
            return Some(offset);
        }
        offset += 1;
    }
    None
}

#[cfg(target_arch = "aarch64")]
const fn nibble_lo_from_ascii_bitmap(bitmap: [u64; 2]) -> [u8; 16] {
    let mut lo = [0u8; 16];
    let mut b = 0usize;
    while b < 128 {
        if ((bitmap[b / 64] >> (b % 64)) & 1) != 0 {
            lo[b & 0x0F] |= 1u8 << (b >> 4);
        }
        b += 1;
    }
    lo
}

#[cfg(target_arch = "aarch64")]
const ASCII_WORD_NIBBLE_LO: [u8; 16] = nibble_lo_from_ascii_bitmap([
    0x03FF_0000_0000_0000, // '0'..'9' (48..57)
    0x07FF_FFFE_87FF_FFFE, // 'A'..'Z' (65..90), '_' (95), 'a'..'z' (97..122)
]);

#[cfg(target_arch = "aarch64")]
#[inline(never)]
fn find_u16_neon_1(slice: &[u16], a: u16) -> Option<usize> {
    use core::arch::aarch64::*;
    let len = slice.len();
    let ptr = slice.as_ptr();
    let mut offset = 0usize;
    // SAFETY: NEON is always available on aarch64, and every 8-lane load stays within `slice` (`offset + 8 <= len`).
    unsafe {
        let va = vdupq_n_u16(a);
        while offset + 8 <= len {
            let v = vld1q_u16(ptr.add(offset));
            let eq = vceqq_u16(v, va);
            let mask = vget_lane_u64(vreinterpret_u64_u8(vshrn_n_u16(eq, 4)), 0);
            if mask != 0 {
                return Some(offset + (mask.trailing_zeros() / 8) as usize);
            }
            offset += 8;
        }
    }
    while offset < len {
        if slice[offset] == a {
            return Some(offset);
        }
        offset += 1;
    }
    None
}

#[cfg(target_arch = "aarch64")]
#[inline(never)]
fn find_u16_neon_2(slice: &[u16], a: u16, b: u16) -> Option<usize> {
    use core::arch::aarch64::*;
    let len = slice.len();
    let ptr = slice.as_ptr();
    let mut offset = 0usize;
    // SAFETY: NEON is always available on aarch64, and every 8-lane load stays within `slice` (`offset + 8 <= len`).
    unsafe {
        let va = vdupq_n_u16(a);
        let vb = vdupq_n_u16(b);
        while offset + 8 <= len {
            let v = vld1q_u16(ptr.add(offset));
            let eq = vorrq_u16(vceqq_u16(v, va), vceqq_u16(v, vb));
            let mask = vget_lane_u64(vreinterpret_u64_u8(vshrn_n_u16(eq, 4)), 0);
            if mask != 0 {
                return Some(offset + (mask.trailing_zeros() / 8) as usize);
            }
            offset += 8;
        }
    }
    while offset < len {
        let cu = slice[offset];
        if cu == a || cu == b {
            return Some(offset);
        }
        offset += 1;
    }
    None
}

#[cfg(target_arch = "aarch64")]
#[inline(never)]
fn find_u16_neon_3(slice: &[u16], a: u16, b: u16, c: u16) -> Option<usize> {
    use core::arch::aarch64::*;
    let len = slice.len();
    let ptr = slice.as_ptr();
    let mut offset = 0usize;
    // SAFETY: NEON is always available on aarch64, and every 8-lane load stays within `slice` (`offset + 8 <= len`).
    unsafe {
        let va = vdupq_n_u16(a);
        let vb = vdupq_n_u16(b);
        let vc = vdupq_n_u16(c);
        while offset + 8 <= len {
            let v = vld1q_u16(ptr.add(offset));
            let eq = vorrq_u16(vorrq_u16(vceqq_u16(v, va), vceqq_u16(v, vb)), vceqq_u16(v, vc));
            let mask = vget_lane_u64(vreinterpret_u64_u8(vshrn_n_u16(eq, 4)), 0);
            if mask != 0 {
                return Some(offset + (mask.trailing_zeros() / 8) as usize);
            }
            offset += 8;
        }
    }
    while offset < len {
        let cu = slice[offset];
        if cu == a || cu == b || cu == c {
            return Some(offset);
        }
        offset += 1;
    }
    None
}

#[cfg(target_arch = "aarch64")]
#[inline(never)]
fn find_builtin_class_u16_neon(slice: &[u16], class: BuiltinCharacterClass) -> Option<usize> {
    use core::arch::aarch64::*;
    let len = slice.len();
    let ptr = slice.as_ptr();
    let mut offset = 0usize;

    match class {
        BuiltinCharacterClass::Digit | BuiltinCharacterClass::NonDigit => {
            let negated = matches!(class, BuiltinCharacterClass::NonDigit);
            // SAFETY: NEON is always available on aarch64, and every 8-lane load stays within `slice`.
            unsafe {
                let zero = vdupq_n_u16(u16::from(b'0'));
                let nine = vdupq_n_u16(9);
                while offset + 8 <= len {
                    let v = vld1q_u16(ptr.add(offset));
                    let mut hit = vcleq_u16(vsubq_u16(v, zero), nine);
                    if negated {
                        hit = vmvnq_u16(hit);
                    }
                    let mask = vget_lane_u64(vreinterpret_u64_u8(vshrn_n_u16(hit, 4)), 0);
                    if mask != 0 {
                        return Some(offset + (mask.trailing_zeros() / 8) as usize);
                    }
                    offset += 8;
                }
            }
        }
        BuiltinCharacterClass::Whitespace | BuiltinCharacterClass::NonWhitespace => {
            let negated = matches!(class, BuiltinCharacterClass::NonWhitespace);
            // SAFETY: NEON is always available on aarch64, and every 8-lane load stays within `slice`.
            unsafe {
                let tab = vdupq_n_u16(0x09);
                let cr_minus_tab = vdupq_n_u16(0x0D - 0x09);
                let space = vdupq_n_u16(0x20);
                let nbsp = vdupq_n_u16(0xA0);
                let max_latin1 = vdupq_n_u16(0xFF);
                while offset + 8 <= len {
                    let v = vld1q_u16(ptr.add(offset));
                    let is_latin1_ws = vorrq_u16(
                        vorrq_u16(vcleq_u16(vsubq_u16(v, tab), cr_minus_tab), vceqq_u16(v, space)),
                        vceqq_u16(v, nbsp),
                    );
                    let has_non_latin1 = vcgtq_u16(v, max_latin1);
                    let check = if negated {
                        vorrq_u16(vmvnq_u16(is_latin1_ws), has_non_latin1)
                    } else {
                        vorrq_u16(is_latin1_ws, has_non_latin1)
                    };
                    let mask = vget_lane_u64(vreinterpret_u64_u8(vshrn_n_u16(check, 4)), 0);
                    if mask != 0 {
                        let first = (mask.trailing_zeros() / 8) as usize;
                        for lane in first..8 {
                            if match_builtin_class(u32::from(*ptr.add(offset + lane)), class, false) {
                                return Some(offset + lane);
                            }
                        }
                    }
                    offset += 8;
                }
            }
        }
        BuiltinCharacterClass::Word => {
            return find_ascii_nibble_lut_u16_neon::<false>(slice, &ASCII_WORD_NIBBLE_LO);
        }
        BuiltinCharacterClass::NonWord => {
            return find_ascii_nibble_lut_u16_neon::<true>(slice, &ASCII_WORD_NIBBLE_LO);
        }
    }
    while offset < len {
        if match_builtin_class(u32::from(slice[offset]), class, false) {
            return Some(offset);
        }
        offset += 1;
    }
    None
}

#[cfg(target_arch = "aarch64")]
#[inline(never)]
fn find_builtin_class_bytes_neon(slice: &[u8], class: BuiltinCharacterClass) -> Option<usize> {
    use core::arch::aarch64::*;
    let len = slice.len();
    let ptr = slice.as_ptr();
    let mut offset = 0usize;

    match class {
        BuiltinCharacterClass::Digit | BuiltinCharacterClass::NonDigit => {
            let negated = matches!(class, BuiltinCharacterClass::NonDigit);
            // SAFETY: NEON is always available on aarch64, and every 16-byte load stays within `slice`.
            unsafe {
                let zero = vdupq_n_u8(b'0');
                let nine_minus_zero = vdupq_n_u8(9);
                while offset + 16 <= len {
                    let v = vld1q_u8(ptr.add(offset));
                    let mut hit = vcleq_u8(vsubq_u8(v, zero), nine_minus_zero);
                    if negated {
                        hit = vmvnq_u8(hit);
                    }
                    let mask = vget_lane_u64(vreinterpret_u64_u8(vshrn_n_u16(vreinterpretq_u16_u8(hit), 4)), 0);
                    if mask != 0 {
                        return Some(offset + (mask.trailing_zeros() / 4) as usize);
                    }
                    offset += 16;
                }
            }
        }
        BuiltinCharacterClass::Whitespace | BuiltinCharacterClass::NonWhitespace => {
            // In Latin-1 (non-unicode): 0x09..=0x0D, 0x20, and 0xA0 (NBSP).
            let negated = matches!(class, BuiltinCharacterClass::NonWhitespace);
            // SAFETY: NEON is always available on aarch64, and every 16-byte load stays within `slice`.
            unsafe {
                let tab = vdupq_n_u8(0x09);
                let cr_minus_tab = vdupq_n_u8(0x0D - 0x09);
                let space = vdupq_n_u8(0x20);
                let nbsp = vdupq_n_u8(0xA0);
                while offset + 16 <= len {
                    let v = vld1q_u8(ptr.add(offset));
                    let is_ctrl_ws = vcleq_u8(vsubq_u8(v, tab), cr_minus_tab);
                    let mut hit = vorrq_u8(vorrq_u8(is_ctrl_ws, vceqq_u8(v, space)), vceqq_u8(v, nbsp));
                    if negated {
                        hit = vmvnq_u8(hit);
                    }
                    let mask = vget_lane_u64(vreinterpret_u64_u8(vshrn_n_u16(vreinterpretq_u16_u8(hit), 4)), 0);
                    if mask != 0 {
                        return Some(offset + (mask.trailing_zeros() / 4) as usize);
                    }
                    offset += 16;
                }
            }
        }
        BuiltinCharacterClass::Word => {
            return find_ascii_nibble_lut_bytes_neon::<false>(slice, &ASCII_WORD_NIBBLE_LO);
        }
        BuiltinCharacterClass::NonWord => {
            return find_ascii_nibble_lut_bytes_neon::<true>(slice, &ASCII_WORD_NIBBLE_LO);
        }
    }
    while offset < len {
        if match_builtin_class(u32::from(slice[offset]), class, false) {
            return Some(offset);
        }
        offset += 1;
    }
    None
}

pub trait Input: Copy {
    fn len(self) -> usize;
    fn code_unit(self, pos: usize) -> u16;

    #[inline(always)]
    fn is_empty(self) -> bool {
        self.len() == 0
    }

    #[inline(always)]
    fn find_code_unit(self, start: usize, end: usize, ch16: u16) -> Option<usize> {
        let mut pos = start;
        while pos < end {
            if self.code_unit(pos) == ch16 {
                return Some(pos);
            }
            pos += 1;
        }
        None
    }

    #[inline(always)]
    fn find_code_unit2(self, start: usize, end: usize, a: u16, b: u16) -> Option<usize> {
        let mut pos = start;
        while pos < end {
            let cu = self.code_unit(pos);
            if cu == a || cu == b {
                return Some(pos);
            }
            pos += 1;
        }
        None
    }

    #[inline(always)]
    fn find_code_unit3(self, start: usize, end: usize, a: u16, b: u16, c: u16) -> Option<usize> {
        let mut pos = start;
        while pos < end {
            let cu = self.code_unit(pos);
            if cu == a || cu == b || cu == c {
                return Some(pos);
            }
            pos += 1;
        }
        None
    }

    #[inline(always)]
    fn find_byte_in_table(self, start: usize, end: usize, table: &[bool; 256]) -> Option<usize> {
        let mut pos = start;
        while pos < end {
            let cu = self.code_unit(pos);
            if cu < 256 && table[cu as usize] {
                return Some(pos);
            }
            pos += 1;
        }
        None
    }

    #[cfg(target_arch = "aarch64")]
    #[inline(always)]
    fn find_ascii_lut(self, start: usize, end: usize, _lut: &AsciiNibbleLut, table: &[bool; 256]) -> Option<usize> {
        self.find_byte_in_table(start, end, table)
    }

    #[inline(always)]
    fn find_byte_in_bitset(self, start: usize, end: usize, bits: &[u64; 4]) -> Option<usize> {
        let mut pos = start;
        while pos < end {
            let cu = self.code_unit(pos);
            if cu < 256 && (bits[(cu >> 6) as usize] & (1u64 << (cu & 63))) != 0 {
                return Some(pos);
            }
            pos += 1;
        }
        None
    }

    #[cfg(target_arch = "aarch64")]
    #[inline(always)]
    fn find_ascii_lut_bitset(self, start: usize, end: usize, _lut: &AsciiNibbleLut, bits: &[u64; 4]) -> Option<usize> {
        self.find_byte_in_bitset(start, end, bits)
    }

    #[cfg(target_arch = "aarch64")]
    #[inline(always)]
    fn find_ascii_lut_match<F>(
        self,
        start: usize,
        end: usize,
        lut: &AsciiNibbleLut,
        bits: &[u64; 4],
        mut check: F,
    ) -> Option<(usize, usize)>
    where
        F: FnMut(usize) -> Option<usize>,
    {
        let mut pos = start;
        while pos < end {
            let candidate = self.find_ascii_lut_bitset(pos, end, lut, bits)?;
            if let Some(match_len) = check(candidate) {
                return Some((candidate, match_len));
            }
            pos = candidate + 1;
        }
        None
    }

    #[cfg(target_arch = "aarch64")]
    #[inline(always)]
    fn find_multi_offset_ascii_match<F>(
        self,
        start: usize,
        end: usize,
        first_byte: Option<u8>,
        lut0: &AsciiNibbleLut,
        lut1: &AsciiNibbleLut,
        offset2: usize,
        lut2: &AsciiNibbleLut,
        mut check: F,
    ) -> Option<(usize, usize)>
    where
        F: FnMut(usize) -> Option<usize>,
    {
        let lo0 = lut0.lo();
        let lo1 = lut1.lo();
        let lo2 = lut2.lo();
        let mut pos = start;
        while pos < end {
            let c0 = self.code_unit(pos);
            let m0 = match first_byte {
                Some(b) => c0 == u16::from(b),
                None => c0 < 0x80 && (lo0[(c0 & 0x0F) as usize] & (1u8 << (c0 >> 4))) != 0,
            };
            if m0 {
                let c1 = self.code_unit(pos + 1);
                if c1 < 0x80 && (lo1[(c1 & 0x0F) as usize] & (1u8 << (c1 >> 4))) != 0 {
                    let m2 = if offset2 == 0 {
                        true
                    } else {
                        let c2 = self.code_unit(pos + offset2);
                        c2 < 0x80 && (lo2[(c2 & 0x0F) as usize] & (1u8 << (c2 >> 4))) != 0
                    };
                    if m2 && let Some(match_len) = check(pos) {
                        return Some((pos, match_len));
                    }
                }
            }
            pos += 1;
        }
        None
    }

    #[inline(always)]
    fn matches_latin1_at(self, pos: usize, needle: &[u8]) -> bool {
        if pos + needle.len() > self.len() {
            return false;
        }
        for (offset, &expected) in needle.iter().enumerate() {
            if self.code_unit(pos + offset) != u16::from(expected) {
                return false;
            }
        }
        true
    }

    #[inline(always)]
    fn matches_ascii_ignore_case_latin1_at(self, pos: usize, lower_needle: &[u8]) -> bool {
        if pos + lower_needle.len() > self.len() {
            return false;
        }
        for (offset, &expected) in lower_needle.iter().enumerate() {
            let actual = self.code_unit(pos + offset);
            if actual > 0xFF || (actual as u8).to_ascii_lowercase() != expected {
                return false;
            }
        }
        true
    }

    #[inline(always)]
    fn find_builtin_class_non_unicode(self, start: usize, class: BuiltinCharacterClass) -> Option<usize> {
        let len = self.len();
        (start..len).find(|&pos| match_builtin_class(u32::from(self.code_unit(pos)), class, false))
    }

    #[inline(always)]
    fn find_char_class_non_unicode(self, start: usize, ranges: &CharRanges, negated: bool) -> Option<usize> {
        let len = self.len();
        (start..len).find(|&pos| ranges.contains(u32::from(self.code_unit(pos))) != negated)
    }

    #[inline(always)]
    fn next_literal_start(self, start_pos: usize, ch16: u16) -> Option<usize> {
        self.find_code_unit(start_pos, self.len(), ch16)
    }

    #[inline(always)]
    fn matches_u16_at(self, pos: usize, needle: &[u16]) -> bool {
        if pos + needle.len() > self.len() {
            return false;
        }
        for (offset, expected) in needle.iter().enumerate() {
            if self.code_unit(pos + offset) != *expected {
                return false;
            }
        }
        true
    }

    #[inline(always)]
    fn ends_with_u16(self, suffix: &[u16]) -> bool {
        if suffix.len() > self.len() {
            return false;
        }
        self.matches_u16_at(self.len() - suffix.len(), suffix)
    }

    #[inline(always)]
    fn ranges_equal(self, left_start: usize, right_start: usize, len: usize) -> bool {
        if left_start + len > self.len() || right_start + len > self.len() {
            return false;
        }
        for offset in 0..len {
            if self.code_unit(left_start + offset) != self.code_unit(right_start + offset) {
                return false;
            }
        }
        true
    }
}

impl Input for &[u16] {
    #[inline(always)]
    fn len(self) -> usize {
        <[u16]>::len(self)
    }

    #[inline(always)]
    fn code_unit(self, pos: usize) -> u16 {
        self[pos]
    }

    #[inline(always)]
    fn find_code_unit(self, start: usize, end: usize, ch16: u16) -> Option<usize> {
        let slice = self.get(start..end)?;
        #[cfg(target_arch = "aarch64")]
        if slice.len() >= 8 {
            return find_u16_neon_1(slice, ch16).map(|offset| start + offset);
        }
        let offset = slice.iter().position(|&c| c == ch16)?;
        Some(start + offset)
    }

    #[inline(always)]
    fn find_code_unit2(self, start: usize, end: usize, a: u16, b: u16) -> Option<usize> {
        let slice = self.get(start..end)?;
        #[cfg(target_arch = "aarch64")]
        if slice.len() >= 8 {
            return find_u16_neon_2(slice, a, b).map(|offset| start + offset);
        }
        let offset = slice.iter().position(|&c| c == a || c == b)?;
        Some(start + offset)
    }

    #[inline(always)]
    fn find_code_unit3(self, start: usize, end: usize, a: u16, b: u16, c: u16) -> Option<usize> {
        let slice = self.get(start..end)?;
        #[cfg(target_arch = "aarch64")]
        if slice.len() >= 8 {
            return find_u16_neon_3(slice, a, b, c).map(|offset| start + offset);
        }
        let offset = slice.iter().position(|&cu| cu == a || cu == b || cu == c)?;
        Some(start + offset)
    }

    #[cfg(target_arch = "aarch64")]
    #[inline(always)]
    fn find_ascii_lut(self, start: usize, end: usize, lut: &AsciiNibbleLut, table: &[bool; 256]) -> Option<usize> {
        let slice = self.get(start..end)?;
        if slice.len() >= 8 {
            return find_ascii_nibble_lut_u16_neon::<false>(slice, lut.lo()).map(|offset| start + offset);
        }
        self.find_byte_in_table(start, end, table)
    }

    #[cfg(target_arch = "aarch64")]
    #[inline(always)]
    fn find_ascii_lut_bitset(self, start: usize, end: usize, lut: &AsciiNibbleLut, bits: &[u64; 4]) -> Option<usize> {
        let slice = self.get(start..end)?;
        if slice.len() >= 8 {
            return find_ascii_nibble_lut_u16_neon::<false>(slice, lut.lo()).map(|offset| start + offset);
        }
        self.find_byte_in_bitset(start, end, bits)
    }

    #[cfg(target_arch = "aarch64")]
    #[inline]
    fn find_ascii_lut_match<F>(
        self,
        start: usize,
        end: usize,
        lut: &AsciiNibbleLut,
        _bits: &[u64; 4],
        mut check: F,
    ) -> Option<(usize, usize)>
    where
        F: FnMut(usize) -> Option<usize>,
    {
        let slice = self.get(start..end)?;
        let len = slice.len();
        let ptr = slice.as_ptr();
        let lo = lut.lo();
        let mut offset = 0usize;
        if len >= 8 {
            use core::arch::aarch64::*;
            const HI_LUT: [u8; 16] = [1, 2, 4, 8, 16, 32, 64, 128, 0, 0, 0, 0, 0, 0, 0, 0];
            // SAFETY: NEON is always available on aarch64 and every 8-lane load stays within `slice`.
            unsafe {
                let lo_v = vld1q_u8(lo.as_ptr());
                let hi_v = vld1q_u8(HI_LUT.as_ptr());
                let mask_0f = vdup_n_u8(0x0F);
                let max_ascii = vdupq_n_u16(0x7F);
                while offset + 8 <= len {
                    let v = vld1q_u16(ptr.add(offset));
                    let non_ascii = vmovn_u16(vcgtq_u16(v, max_ascii));
                    let narrow = vmovn_u16(v);
                    let lo_bits = vqtbl1_u8(lo_v, vand_u8(narrow, mask_0f));
                    let hi_bits = vqtbl1_u8(hi_v, vshr_n_u8::<4>(narrow));
                    let hit = vbic_u8(vtst_u8(lo_bits, hi_bits), non_ascii);
                    let mut mask = vget_lane_u64(vreinterpret_u64_u8(hit), 0);
                    while mask != 0 {
                        let lane = (mask.trailing_zeros() >> 3) as usize;
                        let pos = start + offset + lane;
                        if let Some(match_len) = check(pos) {
                            return Some((pos, match_len));
                        }
                        mask &= !(0xFFu64 << (lane << 3));
                    }
                    offset += 8;
                }
            }
        }
        while offset < len {
            let cu = slice[offset];
            if cu < 0x80 && (lo[(cu & 0x0F) as usize] & (1u8 << (cu >> 4))) != 0 {
                let pos = start + offset;
                if let Some(match_len) = check(pos) {
                    return Some((pos, match_len));
                }
            }
            offset += 1;
        }
        None
    }

    #[cfg(target_arch = "aarch64")]
    #[inline]
    fn find_multi_offset_ascii_match<F>(
        self,
        start: usize,
        end: usize,
        first_byte: Option<u8>,
        lut0: &AsciiNibbleLut,
        lut1: &AsciiNibbleLut,
        offset2: usize,
        lut2: &AsciiNibbleLut,
        mut check: F,
    ) -> Option<(usize, usize)>
    where
        F: FnMut(usize) -> Option<usize>,
    {
        if start >= end || end > self.len() {
            return None;
        }
        let max_offset = offset2.max(1);
        debug_assert!(end - 1 + max_offset < self.len());
        let len = end - start;
        let ptr = unsafe { self.as_ptr().add(start) };
        let lo0 = lut0.lo();
        let lo1 = lut1.lo();
        let lo2 = lut2.lo();
        let mut offset = 0usize;
        if len >= 8 {
            use core::arch::aarch64::*;
            const HI_LUT: [u8; 16] = [1, 2, 4, 8, 16, 32, 64, 128, 0, 0, 0, 0, 0, 0, 0, 0];
            // SAFETY: NEON is always available on aarch64. Since `offset + 8 <= len` and `end - 1 + max_offset < self.len()`,
            //         every 8-element load at `ptr.add(offset + k)` for `k <= max_offset` stays within `self`.
            unsafe {
                let lo0_v = vld1q_u8(lo0.as_ptr());
                let lo1_v = vld1q_u8(lo1.as_ptr());
                let lo2_v = vld1q_u8(lo2.as_ptr());
                let hi_v = vld1q_u8(HI_LUT.as_ptr());
                let mask_0f = vdup_n_u8(0x0F);
                let max_ascii = vdupq_n_u16(0x7F);
                let first_v = first_byte.map(|b| vdupq_n_u16(u16::from(b)));
                while offset + 8 <= len {
                    let v0 = vld1q_u16(ptr.add(offset));
                    let mut hit = if let Some(b_v) = first_v {
                        vmovn_u16(vceqq_u16(v0, b_v))
                    } else {
                        let non_ascii = vmovn_u16(vcgtq_u16(v0, max_ascii));
                        let narrow = vmovn_u16(v0);
                        let lo_bits = vqtbl1_u8(lo0_v, vand_u8(narrow, mask_0f));
                        let hi_bits = vqtbl1_u8(hi_v, vshr_n_u8::<4>(narrow));
                        vbic_u8(vtst_u8(lo_bits, hi_bits), non_ascii)
                    };
                    if vmaxv_u8(hit) != 0 {
                        let v1 = vld1q_u16(ptr.add(offset + 1));
                        let non_ascii1 = vmovn_u16(vcgtq_u16(v1, max_ascii));
                        let narrow1 = vmovn_u16(v1);
                        let lo1_bits = vqtbl1_u8(lo1_v, vand_u8(narrow1, mask_0f));
                        let hi1_bits = vqtbl1_u8(hi_v, vshr_n_u8::<4>(narrow1));
                        hit = vand_u8(hit, vbic_u8(vtst_u8(lo1_bits, hi1_bits), non_ascii1));
                        if offset2 != 0 && vmaxv_u8(hit) != 0 {
                            let v2 = vld1q_u16(ptr.add(offset + offset2));
                            let non_ascii2 = vmovn_u16(vcgtq_u16(v2, max_ascii));
                            let narrow2 = vmovn_u16(v2);
                            let lo2_bits = vqtbl1_u8(lo2_v, vand_u8(narrow2, mask_0f));
                            let hi2_bits = vqtbl1_u8(hi_v, vshr_n_u8::<4>(narrow2));
                            hit = vand_u8(hit, vbic_u8(vtst_u8(lo2_bits, hi2_bits), non_ascii2));
                        }
                        let mut mask = vget_lane_u64(vreinterpret_u64_u8(hit), 0);
                        while mask != 0 {
                            let lane = (mask.trailing_zeros() >> 3) as usize;
                            let pos = start + offset + lane;
                            if let Some(match_len) = check(pos) {
                                return Some((pos, match_len));
                            }
                            mask &= !(0xFFu64 << (lane << 3));
                        }
                    }
                    offset += 8;
                }
            }
        }
        while offset < len {
            let pos = start + offset;
            let c0 = self[pos];
            let m0 = match first_byte {
                Some(b) => c0 == u16::from(b),
                None => c0 < 0x80 && (lo0[(c0 & 0x0F) as usize] & (1u8 << (c0 >> 4))) != 0,
            };
            if m0 {
                let c1 = self[pos + 1];
                if c1 < 0x80 && (lo1[(c1 & 0x0F) as usize] & (1u8 << (c1 >> 4))) != 0 {
                    let m2 = if offset2 == 0 {
                        true
                    } else {
                        let c2 = self[pos + offset2];
                        c2 < 0x80 && (lo2[(c2 & 0x0F) as usize] & (1u8 << (c2 >> 4))) != 0
                    };
                    if m2 && let Some(match_len) = check(pos) {
                        return Some((pos, match_len));
                    }
                }
            }
            offset += 1;
        }
        None
    }

    #[inline(always)]
    fn find_builtin_class_non_unicode(self, start: usize, class: BuiltinCharacterClass) -> Option<usize> {
        let slice = self.get(start..)?;
        #[cfg(target_arch = "aarch64")]
        if slice.len() >= 8 {
            return find_builtin_class_u16_neon(slice, class).map(|offset| start + offset);
        }
        for (offset, &cu) in slice.iter().enumerate() {
            if match_builtin_class(u32::from(cu), class, false) {
                return Some(start + offset);
            }
        }
        None
    }

    #[inline(always)]
    fn find_char_class_non_unicode(self, start: usize, ranges: &CharRanges, negated: bool) -> Option<usize> {
        let slice = self.get(start..)?;
        #[cfg(target_arch = "aarch64")]
        if slice.len() >= 8 && ranges.is_ascii_only() {
            let found = if negated {
                find_ascii_nibble_lut_u16_neon::<true>(slice, ranges.ascii_nibble_lo())
            } else {
                find_ascii_nibble_lut_u16_neon::<false>(slice, ranges.ascii_nibble_lo())
            };
            return found.map(|offset| start + offset);
        }
        for (offset, &cu) in slice.iter().enumerate() {
            if ranges.contains(u32::from(cu)) != negated {
                return Some(start + offset);
            }
        }
        None
    }

    #[inline(always)]
    fn matches_u16_at(self, pos: usize, needle: &[u16]) -> bool {
        self.get(pos..pos + needle.len()) == Some(needle)
    }

    #[inline(always)]
    fn ends_with_u16(self, suffix: &[u16]) -> bool {
        self.ends_with(suffix)
    }

    #[inline(always)]
    fn ranges_equal(self, left_start: usize, right_start: usize, len: usize) -> bool {
        self.get(left_start..left_start + len) == self.get(right_start..right_start + len)
    }
}

impl Input for &[u8] {
    #[inline(always)]
    fn len(self) -> usize {
        <[u8]>::len(self)
    }

    #[inline(always)]
    fn code_unit(self, pos: usize) -> u16 {
        self[pos] as u16
    }

    #[inline(always)]
    fn find_code_unit(self, start: usize, end: usize, ch16: u16) -> Option<usize> {
        let byte = u8::try_from(ch16).ok()?;
        let offset = memchr::memchr(byte, self.get(start..end)?)?;
        Some(start + offset)
    }

    #[inline(always)]
    fn find_code_unit2(self, start: usize, end: usize, a: u16, b: u16) -> Option<usize> {
        let slice = self.get(start..end)?;
        let offset = match (u8::try_from(a), u8::try_from(b)) {
            (Ok(a), Ok(b)) => memchr::memchr2(a, b, slice)?,
            (Ok(a), Err(_)) => memchr::memchr(a, slice)?,
            (Err(_), Ok(b)) => memchr::memchr(b, slice)?,
            (Err(_), Err(_)) => return None,
        };
        Some(start + offset)
    }

    #[inline(always)]
    fn find_code_unit3(self, start: usize, end: usize, a: u16, b: u16, c: u16) -> Option<usize> {
        let slice = self.get(start..end)?;
        let mut bytes = [0u8; 3];
        let mut count = 0usize;
        for ch in [a, b, c] {
            if let Ok(byte) = u8::try_from(ch) {
                bytes[count] = byte;
                count += 1;
            }
        }
        let offset = match count {
            0 => return None,
            1 => memchr::memchr(bytes[0], slice)?,
            2 => memchr::memchr2(bytes[0], bytes[1], slice)?,
            _ => memchr::memchr3(bytes[0], bytes[1], bytes[2], slice)?,
        };
        Some(start + offset)
    }

    #[inline(always)]
    fn find_byte_in_table(self, start: usize, end: usize, table: &[bool; 256]) -> Option<usize> {
        let slice = self.get(start..end)?;
        for (offset, &byte) in slice.iter().enumerate() {
            if table[byte as usize] {
                return Some(start + offset);
            }
        }
        None
    }

    #[cfg(target_arch = "aarch64")]
    #[inline(always)]
    fn find_ascii_lut(self, start: usize, end: usize, lut: &AsciiNibbleLut, table: &[bool; 256]) -> Option<usize> {
        let slice = self.get(start..end)?;
        if slice.len() >= 16 {
            return find_ascii_nibble_lut_bytes_neon::<false>(slice, lut.lo()).map(|offset| start + offset);
        }
        self.find_byte_in_table(start, end, table)
    }

    #[inline(always)]
    fn find_byte_in_bitset(self, start: usize, end: usize, bits: &[u64; 4]) -> Option<usize> {
        let slice = self.get(start..end)?;
        for (offset, &byte) in slice.iter().enumerate() {
            if (bits[(byte >> 6) as usize] & (1u64 << (byte & 63))) != 0 {
                return Some(start + offset);
            }
        }
        None
    }

    #[cfg(target_arch = "aarch64")]
    #[inline(always)]
    fn find_ascii_lut_bitset(self, start: usize, end: usize, lut: &AsciiNibbleLut, bits: &[u64; 4]) -> Option<usize> {
        let slice = self.get(start..end)?;
        if slice.len() >= 16 {
            return find_ascii_nibble_lut_bytes_neon::<false>(slice, lut.lo()).map(|offset| start + offset);
        }
        self.find_byte_in_bitset(start, end, bits)
    }

    #[cfg(target_arch = "aarch64")]
    #[inline]
    fn find_ascii_lut_match<F>(
        self,
        start: usize,
        end: usize,
        lut: &AsciiNibbleLut,
        _bits: &[u64; 4],
        mut check: F,
    ) -> Option<(usize, usize)>
    where
        F: FnMut(usize) -> Option<usize>,
    {
        let slice = self.get(start..end)?;
        let len = slice.len();
        let ptr = slice.as_ptr();
        let lo = lut.lo();
        let mut offset = 0usize;
        if len >= 16 {
            use core::arch::aarch64::*;
            const HI_LUT: [u8; 16] = [1, 2, 4, 8, 16, 32, 64, 128, 0, 0, 0, 0, 0, 0, 0, 0];
            // SAFETY: NEON is always available on aarch64 and every 16-byte load stays within `slice`.
            unsafe {
                let lo_v = vld1q_u8(lo.as_ptr());
                let hi_v = vld1q_u8(HI_LUT.as_ptr());
                let mask_0f = vdupq_n_u8(0x0F);
                while offset + 16 <= len {
                    let v = vld1q_u8(ptr.add(offset));
                    let lo_bits = vqtbl1q_u8(lo_v, vandq_u8(v, mask_0f));
                    let hi_bits = vqtbl1q_u8(hi_v, vshrq_n_u8::<4>(v));
                    let hit = vtstq_u8(lo_bits, hi_bits);
                    let mut mask = vget_lane_u64(vreinterpret_u64_u8(vshrn_n_u16(vreinterpretq_u16_u8(hit), 4)), 0);
                    while mask != 0 {
                        let lane = (mask.trailing_zeros() >> 2) as usize;
                        let pos = start + offset + lane;
                        if let Some(match_len) = check(pos) {
                            return Some((pos, match_len));
                        }
                        mask &= !(0xFu64 << (lane << 2));
                    }
                    offset += 16;
                }
            }
        }
        while offset < len {
            let byte = slice[offset];
            if byte < 0x80 && (lo[(byte & 0x0F) as usize] & (1u8 << (byte >> 4))) != 0 {
                let pos = start + offset;
                if let Some(match_len) = check(pos) {
                    return Some((pos, match_len));
                }
            }
            offset += 1;
        }
        None
    }

    #[cfg(target_arch = "aarch64")]
    #[inline]
    fn find_multi_offset_ascii_match<F>(
        self,
        start: usize,
        end: usize,
        first_byte: Option<u8>,
        lut0: &AsciiNibbleLut,
        lut1: &AsciiNibbleLut,
        offset2: usize,
        lut2: &AsciiNibbleLut,
        mut check: F,
    ) -> Option<(usize, usize)>
    where
        F: FnMut(usize) -> Option<usize>,
    {
        if start >= end || end > self.len() {
            return None;
        }
        let max_offset = offset2.max(1);
        debug_assert!(end - 1 + max_offset < self.len());
        let len = end - start;
        let ptr = unsafe { self.as_ptr().add(start) };
        let lo0 = lut0.lo();
        let lo1 = lut1.lo();
        let lo2 = lut2.lo();
        let mut offset = 0usize;
        if len >= 16 {
            use core::arch::aarch64::*;
            const HI_LUT: [u8; 16] = [1, 2, 4, 8, 16, 32, 64, 128, 0, 0, 0, 0, 0, 0, 0, 0];
            // SAFETY: NEON is always available on aarch64. Since `offset + 16 <= len` and `end - 1 + max_offset < self.len()`,
            //         every 16-byte load at `ptr.add(offset + k)` for `k <= max_offset` stays within `self`.
            unsafe {
                let lo0_v = vld1q_u8(lo0.as_ptr());
                let lo1_v = vld1q_u8(lo1.as_ptr());
                let lo2_v = vld1q_u8(lo2.as_ptr());
                let hi_v = vld1q_u8(HI_LUT.as_ptr());
                let mask_0f = vdupq_n_u8(0x0F);
                let first_v = first_byte.map(|b| vdupq_n_u8(b));
                while offset + 16 <= len {
                    let v0 = vld1q_u8(ptr.add(offset));
                    let mut hit = if let Some(b_v) = first_v {
                        vceqq_u8(v0, b_v)
                    } else {
                        let lo_bits = vqtbl1q_u8(lo0_v, vandq_u8(v0, mask_0f));
                        let hi_bits = vqtbl1q_u8(hi_v, vshrq_n_u8::<4>(v0));
                        vtstq_u8(lo_bits, hi_bits)
                    };
                    if vmaxvq_u8(hit) != 0 {
                        let v1 = vld1q_u8(ptr.add(offset + 1));
                        let lo1_bits = vqtbl1q_u8(lo1_v, vandq_u8(v1, mask_0f));
                        let hi1_bits = vqtbl1q_u8(hi_v, vshrq_n_u8::<4>(v1));
                        hit = vandq_u8(hit, vtstq_u8(lo1_bits, hi1_bits));
                        if offset2 != 0 && vmaxvq_u8(hit) != 0 {
                            let v2 = vld1q_u8(ptr.add(offset + offset2));
                            let lo2_bits = vqtbl1q_u8(lo2_v, vandq_u8(v2, mask_0f));
                            let hi2_bits = vqtbl1q_u8(hi_v, vshrq_n_u8::<4>(v2));
                            hit = vandq_u8(hit, vtstq_u8(lo2_bits, hi2_bits));
                        }
                        let mut mask = vget_lane_u64(vreinterpret_u64_u8(vshrn_n_u16(vreinterpretq_u16_u8(hit), 4)), 0);
                        while mask != 0 {
                            let lane = (mask.trailing_zeros() >> 2) as usize;
                            let pos = start + offset + lane;
                            if let Some(match_len) = check(pos) {
                                return Some((pos, match_len));
                            }
                            mask &= !(0xFu64 << (lane << 2));
                        }
                    }
                    offset += 16;
                }
            }
        }
        while offset < len {
            let pos = start + offset;
            let c0 = self[pos];
            let m0 = match first_byte {
                Some(b) => c0 == b,
                None => c0 < 0x80 && (lo0[(c0 & 0x0F) as usize] & (1u8 << (c0 >> 4))) != 0,
            };
            if m0 {
                let c1 = self[pos + 1];
                if c1 < 0x80 && (lo1[(c1 & 0x0F) as usize] & (1u8 << (c1 >> 4))) != 0 {
                    let m2 = if offset2 == 0 {
                        true
                    } else {
                        let c2 = self[pos + offset2];
                        c2 < 0x80 && (lo2[(c2 & 0x0F) as usize] & (1u8 << (c2 >> 4))) != 0
                    };
                    if m2 && let Some(match_len) = check(pos) {
                        return Some((pos, match_len));
                    }
                }
            }
            offset += 1;
        }
        None
    }

    #[inline(always)]
    fn matches_latin1_at(self, pos: usize, needle: &[u8]) -> bool {
        self.get(pos..pos + needle.len()) == Some(needle)
    }

    #[inline(always)]
    fn matches_ascii_ignore_case_latin1_at(self, pos: usize, lower_needle: &[u8]) -> bool {
        const ASCII_LOWER_LUT: [u8; 256] = {
            let mut lut = [0u8; 256];
            let mut i = 0;
            while i < 256 {
                lut[i] = if i >= b'A' as usize && i <= b'Z' as usize {
                    (i + 32) as u8
                } else {
                    i as u8
                };
                i += 1;
            }
            lut
        };
        let Some(slice) = self.get(pos..pos + lower_needle.len()) else {
            return false;
        };
        for (&actual, &expected) in slice.iter().zip(lower_needle.iter()) {
            if ASCII_LOWER_LUT[actual as usize] != expected {
                return false;
            }
        }
        true
    }

    #[inline(always)]
    fn find_builtin_class_non_unicode(self, start: usize, class: BuiltinCharacterClass) -> Option<usize> {
        let slice = self.get(start..)?;
        #[cfg(target_arch = "aarch64")]
        if slice.len() >= 16 {
            return find_builtin_class_bytes_neon(slice, class).map(|offset| start + offset);
        }
        for (offset, &byte) in slice.iter().enumerate() {
            if match_builtin_class(u32::from(byte), class, false) {
                return Some(start + offset);
            }
        }
        None
    }

    #[inline(always)]
    fn find_char_class_non_unicode(self, start: usize, ranges: &CharRanges, negated: bool) -> Option<usize> {
        let slice = self.get(start..)?;
        #[cfg(target_arch = "aarch64")]
        if slice.len() >= 16 && ranges.is_ascii_only() {
            let found = if negated {
                find_ascii_nibble_lut_bytes_neon::<true>(slice, ranges.ascii_nibble_lo())
            } else {
                find_ascii_nibble_lut_bytes_neon::<false>(slice, ranges.ascii_nibble_lo())
            };
            return found.map(|offset| start + offset);
        }
        for (offset, &byte) in slice.iter().enumerate() {
            if ranges.contains(u32::from(byte)) != negated {
                return Some(start + offset);
            }
        }
        None
    }

    #[inline(always)]
    fn matches_u16_at(self, pos: usize, needle: &[u16]) -> bool {
        let Some(slice) = self.get(pos..pos + needle.len()) else {
            return false;
        };
        for (actual, expected) in slice.iter().zip(needle.iter()) {
            if u8::try_from(*expected) != Ok(*actual) {
                return false;
            }
        }
        true
    }

    #[inline(always)]
    fn ends_with_u16(self, suffix: &[u16]) -> bool {
        if suffix.len() > self.len() {
            return false;
        }
        self.matches_u16_at(self.len() - suffix.len(), suffix)
    }
}

/// Execute the program, writing captures directly into `out` buffer.
/// Returns true on match. `out` should have `(capture_count + 1) * 2` i32 slots.
/// Copy captures from VM registers to the output buffer.
#[inline(always)]
fn copy_captures_to_out(registers: &[i32], capture_count: u32, out: &mut [i32]) {
    let slots = (capture_count as usize + 1) * 2;
    let copy_len = slots.min(registers.len()).min(out.len());
    out[..copy_len].copy_from_slice(&registers[..copy_len]);
}

#[inline(always)]
fn next_search_position(match_start: i32, match_end: i32) -> usize {
    if match_end == match_start {
        match_end as usize + 1
    } else {
        match_end as usize
    }
}

use crate::bytecode::append_code_point_wtf16;

fn extract_trailing_literal(program: &Program, assert_end_pc: usize) -> Option<Vec<u16>> {
    let instructions = &program.instructions;
    let mut trailing_code_points = Vec::new();
    let mut suffix_start = assert_end_pc;
    let mut pc = assert_end_pc;

    while pc > 0 {
        let prev_pc = pc - 1;
        match &instructions[prev_pc] {
            Instruction::Char(cp) => {
                trailing_code_points.push(*cp);
                suffix_start = prev_pc;
                pc = prev_pc;
            }
            Instruction::Literal {
                first,
                rest_start,
                rest_len,
                ignore_case: false,
            } => {
                let rest = program.literal_rest(*rest_start, *rest_len);
                trailing_code_points.extend(rest.iter().rev().map(|&code_unit| u32::from(code_unit)));
                trailing_code_points.push(u32::from(*first));
                suffix_start = prev_pc;
                pc = prev_pc;
            }
            // Skip zero-width bookkeeping so suffixes after capture boundaries still count.
            Instruction::Save(_) | Instruction::ClearRegister(_) | Instruction::PopModifiers | Instruction::Nop => {
                suffix_start = prev_pc;
                pc = prev_pc;
            }
            _ => break,
        }
    }

    if trailing_code_points.is_empty() {
        return None;
    }
    if !suffix_has_linear_tail(instructions, suffix_start) {
        return None;
    }

    trailing_code_points.reverse();
    let mut suffix = Vec::new();
    for cp in trailing_code_points {
        append_code_point_wtf16(&mut suffix, cp)?;
    }
    Some(suffix)
}

fn suffix_has_linear_tail(instructions: &[Instruction], suffix_start: usize) -> bool {
    if suffix_start + 1 >= instructions.len() {
        return false;
    }

    let mut predecessor_count = vec![0usize; instructions.len()];
    let mut predecessor = vec![usize::MAX; instructions.len()];
    for (pc, instruction) in instructions.iter().enumerate() {
        for_each_successor(instruction, pc, instructions.len(), |successor| {
            predecessor_count[successor] += 1;
            if predecessor[successor] == usize::MAX {
                predecessor[successor] = pc;
            }
        });
    }

    for target in suffix_start + 1..instructions.len() {
        if predecessor_count[target] != 1 || predecessor[target] != target - 1 {
            return false;
        }
    }

    true
}

fn for_each_successor(instruction: &Instruction, pc: usize, instruction_count: usize, mut callback: impl FnMut(usize)) {
    match instruction {
        Instruction::Jump(target) => callback(*target as usize),
        Instruction::Split { prefer, other } => {
            callback(*prefer as usize);
            callback(*other as usize);
        }
        Instruction::RepeatCheck { body, .. } => {
            callback(*body as usize);
            if pc + 1 < instruction_count {
                callback(pc + 1);
            }
        }
        // Conservatively model lookarounds as flowing both into the body and
        // to the continuation after the assertion.
        Instruction::LookStart { end, .. } => {
            callback(*end as usize);
            if pc + 1 < instruction_count {
                callback(pc + 1);
            }
        }
        Instruction::Match | Instruction::Fail | Instruction::LookEnd => {}
        _ => {
            if pc + 1 < instruction_count {
                callback(pc + 1);
            }
        }
    }
}

#[inline(always)]
fn fails_trailing_literal_hint<I: Input>(input: I, hints: &PatternHints) -> bool {
    let Some(suffix) = hints.trailing_literal.as_deref() else {
        return false;
    };
    !input.ends_with_u16(suffix)
}

#[inline(always)]
fn contains_u16_from<I: Input>(input: I, start: usize, needle: &[u16]) -> bool {
    if needle.is_empty() {
        return true;
    }

    if needle.len() == 1 {
        return input.find_code_unit(start, input.len(), needle[0]).is_some();
    }

    if start + needle.len() > input.len() {
        return false;
    }

    let mut pos = start;
    let end = input.len() - needle.len() + 1;
    while pos < end {
        match input.find_code_unit(pos, end, needle[0]) {
            Some(candidate_pos) => pos = candidate_pos,
            None => return false,
        }
        if input.matches_u16_at(pos, needle) {
            return true;
        }
        pos += 1;
    }
    false
}

#[inline(always)]
fn fold_ascii_for_compare(ch: u16) -> u16 {
    match ch {
        0x41..=0x5A => ch + 32,
        _ => ch,
    }
}

#[inline(always)]
fn contains_ascii_case_insensitive_u16_from<I: Input>(input: I, start: usize, needle: &[u16]) -> bool {
    if needle.is_empty() {
        return true;
    }

    let needle_len = needle.len();
    if start + needle_len > input.len() {
        return false;
    }

    let folded_first = fold_ascii_for_compare(needle[0]);
    let mut pos = start;
    let end = input.len() - needle_len + 1;
    while pos < end {
        while pos < end {
            let code_unit = input.code_unit(pos);
            if code_unit <= 0x7F && fold_ascii_for_compare(code_unit) == folded_first {
                break;
            }
            pos += 1;
        }
        if pos >= end {
            return false;
        }
        if matches_ascii_case_insensitive_u16_at(input, pos, needle) {
            return true;
        }
        pos += 1;
    }
    false
}

#[inline(always)]
fn matches_ascii_case_insensitive_u16_at<I: Input>(input: I, pos: usize, needle: &[u16]) -> bool {
    if pos + needle.len() > input.len() {
        return false;
    }
    for (offset, expected) in needle.iter().enumerate() {
        let actual = input.code_unit(pos + offset);
        if actual > 0x7F || fold_ascii_for_compare(actual) != fold_ascii_for_compare(*expected) {
            return false;
        }
    }
    true
}

#[inline(always)]
fn fails_required_literal_hint<I: Input>(input: I, start: usize, hints: &PatternHints) -> bool {
    if hints.starts_with_anchor && !hints.anchor_multiline {
        return false;
    }
    missing_required_literal(input, start, hints)
}

fn missing_required_literal<I: Input>(input: I, start: usize, hints: &PatternHints) -> bool {
    let Some(literal) = hints.required_literal.as_ref() else {
        return false;
    };
    let matched = if literal.ascii_case_insensitive {
        contains_ascii_case_insensitive_u16_from(input, start, &literal.literal)
    } else {
        contains_u16_from(input, start, &literal.literal)
    };
    !matched
}

// Detect a leading input-start assertion even when it is wrapped in the
// non-consuming setup instructions emitted for captures or lookahead.
#[inline(always)]
fn leading_start_anchor_at(instructions: &[Instruction], pc: usize) -> Option<bool> {
    match instructions.get(pc)? {
        Instruction::AssertStart { multiline } => Some(*multiline),
        Instruction::Save(_) | Instruction::Nop | Instruction::ClearRegister(_) | Instruction::PushModifiers { .. } => {
            leading_start_anchor_at(instructions, pc + 1)
        }
        Instruction::LookStart {
            positive: true,
            forward: true,
            ..
        } => leading_start_anchor_at(instructions, pc + 1),
        _ => None,
    }
}

#[inline(always)]
fn first_char_matches<I: Input>(program: &Program, input: I, pos: usize, ch: u32, case_insensitive: bool) -> bool {
    if pos >= input.len() {
        return false;
    }

    let input_cp = if program.unicode
        && is_high_surrogate(input.code_unit(pos))
        && pos + 1 < input.len()
        && is_low_surrogate(input.code_unit(pos + 1))
    {
        0x10000 + ((input.code_unit(pos) as u32 - 0xD800) << 10) + (input.code_unit(pos + 1) as u32 - 0xDC00)
    } else {
        input.code_unit(pos) as u32
    };

    if case_insensitive {
        case_fold_eq(input_cp, ch, program.unicode)
    } else {
        input_cp == ch
    }
}

#[inline(always)]
fn first_filter_matches<I: Input>(program: &Program, input: I, pos: usize, filter: &SimpleMatch) -> bool {
    let cp = decode_code_point(program.unicode, input, pos);
    match filter {
        SimpleMatch::BuiltinClass(class) => match_builtin_class(cp, *class, program.ignore_case && program.unicode),
        SimpleMatch::CharClass { ranges, negated } => ranges.contains(cp) != *negated,
        SimpleMatch::AnyChar { dot_all } => *dot_all || !is_line_terminator(cp),
        SimpleMatch::Char(c) => cp == *c,
        SimpleMatch::CharNoCase(lo, _hi) => case_fold_eq(cp, *lo, program.unicode),
        SimpleMatch::UnicodeProperty(data) => {
            let matched =
                match_unicode_property_resolved(cp, &data.name, data.value.as_deref(), data.resolved.as_ref());
            matched != data.negated
        }
        SimpleMatch::Union(lhs, rhs) => {
            first_filter_matches(program, input, pos, lhs) || first_filter_matches(program, input, pos, rhs)
        }
    }
}

#[inline(always)]
fn next_candidate_start<I: Input>(program: &Program, input: I, hints: &PatternHints, mut pos: usize) -> Option<usize> {
    if !program.unicode && !hints.starts_with_anchor && hints.first_char.is_none() {
        match hints.first_filter.as_ref() {
            Some(SimpleMatch::CharClass { ranges, negated }) => {
                return input.find_char_class_non_unicode(pos, ranges, *negated);
            }
            Some(SimpleMatch::BuiltinClass(class)) => {
                return input.find_builtin_class_non_unicode(pos, *class);
            }
            _ => {}
        }
    }
    while pos <= input.len() {
        if program.unicode
            && pos > 0
            && pos < input.len()
            && is_low_surrogate(input.code_unit(pos))
            && is_high_surrogate(input.code_unit(pos - 1))
        {
            pos += 1;
            continue;
        }

        if hints.starts_with_anchor && pos != 0 && !is_line_terminator(input.code_unit(pos - 1) as u32) {
            pos += 1;
            continue;
        }

        if let Some((ch, case_insensitive)) = hints.first_char
            && !first_char_matches(program, input, pos, ch, case_insensitive)
        {
            if pos >= input.len() {
                return None;
            }
            pos += 1;
            continue;
        }

        if let Some(ref filter) = hints.first_filter {
            if pos >= input.len() {
                return None;
            }
            if !first_filter_matches(program, input, pos, filter) {
                pos += 1;
                continue;
            }
        }

        return Some(pos);
    }

    None
}

/// Execute the program, reusing a provided VmScratch to avoid per-call allocation.
pub fn execute_into_with_scratch<I: Input>(
    program: &Program,
    input: I,
    start_pos: usize,
    hints: &PatternHints,
    out: &mut [i32],
    scratch: &mut VmScratch,
) -> VmResult {
    execute_into_impl(program, input, start_pos, hints, out, scratch)
}

/// Execute the program at exactly `start_pos`.
/// This is used for sticky regexes, which must not scan forward for later
/// match positions.
pub fn execute_anchored_into_with_scratch<I: Input>(
    program: &Program,
    input: I,
    start_pos: usize,
    hints: &PatternHints,
    out: &mut [i32],
    scratch: &mut VmScratch,
) -> VmResult {
    if fails_trailing_literal_hint(input, hints) {
        return VmResult::NoMatch;
    }
    let mut vm = Vm::new(program, input, start_pos, scratch);
    let result = vm.run_at_single_position(hints);
    if result == VmResult::Match {
        copy_captures_to_out(vm.registers, program.capture_count, out);
    }
    result
}

/// Find all non-overlapping matches, writing (start, end) i32 pairs into result_buf.
/// Returns number of matches found, or -1 if buffer is too small, or -2 if step limit exceeded.
/// Keeps the VM alive across matches to avoid per-match setup overhead.
pub fn find_all_with_scratch<I: Input>(
    program: &Program,
    input: I,
    start_pos: usize,
    hints: &PatternHints,
    result_buf: &mut [i32],
    scratch: &mut VmScratch,
) -> i32 {
    if fails_trailing_literal_hint(input, hints) {
        return 0;
    }
    if fails_required_literal_hint(input, start_pos, hints) {
        return 0;
    }

    // Fast path for simple single-matcher patterns: use specialized scan.
    if let Some(ref scan) = hints.simple_scan {
        return find_all_simple_scan(program, input, start_pos, scan, result_buf);
    }

    let mut vm = Vm::new(program, input, start_pos, scratch);
    let capacity = result_buf.len();
    let mut count = 0i32;
    let mut pos = start_pos;

    // Anchored non-multiline: only try the requested start position.
    if hints.starts_with_anchor && !hints.anchor_multiline {
        match vm.run_at_single_position(hints) {
            VmResult::Match => {
                if capacity >= 2 {
                    result_buf[0] = vm.registers[0];
                    result_buf[1] = vm.registers[1];
                    return 1;
                }
                return -1;
            }
            VmResult::LimitExceeded | VmResult::Interrupted => return -2,
            VmResult::NoMatch => return 0,
        }
    }

    if let Some(ref start_hint) = hints.start_position_hint
        && !program.unicode
    {
        while let Some(candidate_pos) = next_literal_start_from_hint(input, pos, start_hint) {
            vm.reset(candidate_pos);
            match vm.run() {
                VmResult::Match => {
                    let match_start = vm.registers[0];
                    let match_end = vm.registers[1];
                    let idx = count as usize * 2;
                    if idx + 1 >= capacity {
                        return -1;
                    }
                    result_buf[idx] = match_start;
                    result_buf[idx + 1] = match_end;
                    count += 1;
                    pos = next_search_position(match_start, match_end);
                }
                VmResult::LimitExceeded | VmResult::Interrupted => return -2,
                VmResult::NoMatch => {
                    pos = candidate_pos + 1;
                }
            }
        }
        return count;
    }

    // Fast path: non-unicode pattern starting with a literal character.
    if let Some((ch, false)) = hints.first_char
        && !program.unicode
        && ch <= 0xFFFF
    {
        let ch16 = ch as u16;
        while let Some(candidate_pos) = input.next_literal_start(pos, ch16) {
            vm.reset(candidate_pos);
            match vm.run() {
                VmResult::Match => {
                    let match_start = vm.registers[0];
                    let match_end = vm.registers[1];
                    let idx = count as usize * 2;
                    if idx + 1 >= capacity {
                        return -1;
                    }
                    result_buf[idx] = match_start;
                    result_buf[idx + 1] = match_end;
                    count += 1;
                    pos = next_search_position(match_start, match_end);
                }
                VmResult::LimitExceeded | VmResult::Interrupted => return -2,
                VmResult::NoMatch => {
                    pos = candidate_pos + 1;
                }
            }
        }
        return count;
    }

    // General loop.
    while let Some(candidate_pos) = next_candidate_start(program, input, hints, pos) {
        vm.reset(candidate_pos);
        match vm.run() {
            VmResult::Match => {
                let match_start = vm.registers[0];
                let match_end = vm.registers[1];
                let idx = count as usize * 2;
                if idx + 1 >= capacity {
                    return -1;
                }
                result_buf[idx] = match_start;
                result_buf[idx + 1] = match_end;
                count += 1;
                pos = next_search_position(match_start, match_end);
            }
            VmResult::LimitExceeded | VmResult::Interrupted => return -2,
            VmResult::NoMatch => {
                pos = candidate_pos + 1;
            }
        }
    }
    count
}

/// Find all matches for simple scan patterns (no VM needed).
#[inline(always)]
fn find_all_greedy_code_units<I: Input, F: Fn(u16) -> bool>(
    input: I,
    start_pos: usize,
    min: u32,
    max: Option<u32>,
    result_buf: &mut [i32],
    predicate: F,
) -> i32 {
    let len = input.len();
    let capacity = result_buf.len();
    let min = min as usize;
    let mut count = 0i32;
    let mut pos = start_pos;
    while pos < len {
        if !predicate(input.code_unit(pos)) {
            pos += 1;
            continue;
        }
        let match_start = pos;
        pos += 1;
        let limit = match max {
            Some(m) => (match_start + m as usize).min(len),
            None => len,
        };
        while pos < limit && predicate(input.code_unit(pos)) {
            pos += 1;
        }
        if (pos - match_start) >= min {
            let idx = count as usize * 2;
            if idx + 1 >= capacity {
                return -1;
            }
            result_buf[idx] = match_start as i32;
            result_buf[idx + 1] = pos as i32;
            count += 1;
        }
    }
    count
}

fn find_all_simple_scan<I: Input>(
    program: &Program,
    input: I,
    start_pos: usize,
    scan: &SimpleScan,
    result_buf: &mut [i32],
) -> i32 {
    if !program.unicode
        && let SimpleScan::GreedyQuantifier { matcher, min, max } = scan
        && *min >= 1
    {
        match matcher {
            SimpleMatch::CharClass { ranges, negated } => {
                let negated = *negated;
                return find_all_greedy_code_units(input, start_pos, *min, *max, result_buf, |cu| {
                    ranges.contains(u32::from(cu)) != negated
                });
            }
            SimpleMatch::BuiltinClass(BuiltinCharacterClass::Whitespace) => {
                return find_all_greedy_code_units(input, start_pos, *min, *max, result_buf, |cu| {
                    is_whitespace(u32::from(cu))
                });
            }
            SimpleMatch::BuiltinClass(BuiltinCharacterClass::NonWhitespace) => {
                return find_all_greedy_code_units(input, start_pos, *min, *max, result_buf, |cu| {
                    !is_whitespace(u32::from(cu))
                });
            }
            SimpleMatch::BuiltinClass(BuiltinCharacterClass::Digit) => {
                return find_all_greedy_code_units(input, start_pos, *min, *max, result_buf, |cu| {
                    is_digit(u32::from(cu))
                });
            }
            SimpleMatch::BuiltinClass(BuiltinCharacterClass::Word) => {
                return find_all_greedy_code_units(input, start_pos, *min, *max, result_buf, |cu| {
                    is_word_char(u32::from(cu))
                });
            }
            SimpleMatch::Char(c) => {
                let target = *c;
                return find_all_greedy_code_units(input, start_pos, *min, *max, result_buf, |cu| {
                    u32::from(cu) == target
                });
            }
            SimpleMatch::CharNoCase(c1, c2) => {
                let (c1, c2) = (*c1, *c2);
                return find_all_greedy_code_units(input, start_pos, *min, *max, result_buf, |cu| {
                    let cp = u32::from(cu);
                    cp == c1 || cp == c2
                });
            }
            _ => {}
        }
    }

    let capacity = result_buf.len();
    let mut count = 0i32;
    let mut pos = start_pos;
    loop {
        if pos > input.len() {
            break;
        }
        let mut out = [-1i32; 2];
        if !execute_simple_scan_into(program, input, pos, scan, &mut out) {
            break;
        }
        let match_start = out[0];
        let match_end = out[1];
        let idx = count as usize * 2;
        if idx + 1 >= capacity {
            return -1;
        }
        result_buf[idx] = match_start;
        result_buf[idx + 1] = match_end;
        count += 1;
        if match_end == match_start {
            pos = match_end as usize + 1;
        } else {
            pos = match_end as usize;
        }
    }
    count
}

fn execute_into_impl<I: Input>(
    program: &Program,
    input: I,
    start_pos: usize,
    hints: &PatternHints,
    out: &mut [i32],
    scratch: &mut VmScratch,
) -> VmResult {
    if fails_trailing_literal_hint(input, hints) {
        return VmResult::NoMatch;
    }
    if fails_required_literal_hint(input, start_pos, hints) {
        return VmResult::NoMatch;
    }

    // Fast path for simple single-matcher patterns.
    // NB: Simple scans never hit the step limit (no backtracking).
    if let Some(ref scan) = hints.simple_scan {
        return if execute_simple_scan_into(program, input, start_pos, scan, out) {
            VmResult::Match
        } else {
            VmResult::NoMatch
        };
    }

    // Reuse a single VM across all starting positions to avoid repeated allocation.
    let mut vm = Vm::new(program, input, start_pos, scratch);
    let mut hit_limit = false;

    // Anchored non-multiline: only try the requested start position.
    if hints.starts_with_anchor && !hints.anchor_multiline {
        let result = vm.run_at_single_position(hints);
        if result == VmResult::Match {
            copy_captures_to_out(vm.registers, program.capture_count, out);
        }
        return result;
    }

    if let Some(ref start_hint) = hints.start_position_hint
        && !program.unicode
    {
        let mut pos = start_pos;
        while let Some(candidate_pos) = next_literal_start_from_hint(input, pos, start_hint) {
            vm.reset(candidate_pos);
            match vm.run() {
                VmResult::Match => {
                    copy_captures_to_out(vm.registers, program.capture_count, out);
                    return VmResult::Match;
                }
                VmResult::LimitExceeded => hit_limit = true,
                VmResult::Interrupted => return VmResult::Interrupted,
                VmResult::NoMatch => {}
            }
            pos = candidate_pos + 1;
        }
        return if hit_limit {
            VmResult::LimitExceeded
        } else {
            VmResult::NoMatch
        };
    }

    // Fast path: non-unicode pattern starting with a literal character.
    // Use iter().position() for bulk scanning (LLVM can auto-vectorize this).
    if let Some((ch, false)) = hints.first_char
        && !program.unicode
        && ch <= 0xFFFF
    {
        let ch16 = ch as u16;
        let mut pos = start_pos;
        while let Some(candidate_pos) = input.next_literal_start(pos, ch16) {
            vm.reset(candidate_pos);
            match vm.run() {
                VmResult::Match => {
                    copy_captures_to_out(vm.registers, program.capture_count, out);
                    return VmResult::Match;
                }
                VmResult::LimitExceeded => hit_limit = true,
                VmResult::Interrupted => return VmResult::Interrupted,
                VmResult::NoMatch => {}
            }
            pos = candidate_pos + 1;
        }
        return if hit_limit {
            VmResult::LimitExceeded
        } else {
            VmResult::NoMatch
        };
    }

    if let Some(ref filter) = hints.first_filter
        && !program.unicode
        && !hints.starts_with_anchor
        && hints.first_char.is_none()
    {
        #[inline(always)]
        fn run_with_first_filter<I: Input, F: Fn(u16) -> bool>(
            vm: &mut Vm<'_, I>,
            program: &Program,
            input: I,
            start_pos: usize,
            out: &mut [i32],
            predicate: F,
        ) -> VmResult {
            let len = input.len();
            let mut hit_limit = false;
            let mut pos = start_pos;
            while pos < len {
                if !predicate(input.code_unit(pos)) {
                    pos += 1;
                    continue;
                }
                vm.reset(pos);
                match vm.run() {
                    VmResult::Match => {
                        copy_captures_to_out(vm.registers, program.capture_count, out);
                        return VmResult::Match;
                    }
                    VmResult::LimitExceeded => hit_limit = true,
                    VmResult::Interrupted => return VmResult::Interrupted,
                    VmResult::NoMatch => {}
                }
                pos += 1;
            }
            if hit_limit {
                VmResult::LimitExceeded
            } else {
                VmResult::NoMatch
            }
        }

        match filter {
            SimpleMatch::CharClass { ranges, negated } => {
                let negated = *negated;
                return run_with_first_filter(&mut vm, program, input, start_pos, out, |cu| {
                    ranges.contains(u32::from(cu)) != negated
                });
            }
            SimpleMatch::BuiltinClass(BuiltinCharacterClass::Whitespace) => {
                return run_with_first_filter(&mut vm, program, input, start_pos, out, |cu| {
                    is_whitespace(u32::from(cu))
                });
            }
            SimpleMatch::BuiltinClass(BuiltinCharacterClass::NonWhitespace) => {
                return run_with_first_filter(&mut vm, program, input, start_pos, out, |cu| {
                    !is_whitespace(u32::from(cu))
                });
            }
            SimpleMatch::BuiltinClass(BuiltinCharacterClass::Digit) => {
                return run_with_first_filter(&mut vm, program, input, start_pos, out, |cu| is_digit(u32::from(cu)));
            }
            SimpleMatch::BuiltinClass(BuiltinCharacterClass::NonDigit) => {
                return run_with_first_filter(&mut vm, program, input, start_pos, out, |cu| !is_digit(u32::from(cu)));
            }
            SimpleMatch::BuiltinClass(BuiltinCharacterClass::Word) => {
                return run_with_first_filter(&mut vm, program, input, start_pos, out, |cu| {
                    is_word_char(u32::from(cu))
                });
            }
            SimpleMatch::BuiltinClass(BuiltinCharacterClass::NonWord) => {
                return run_with_first_filter(&mut vm, program, input, start_pos, out, |cu| {
                    !is_word_char(u32::from(cu))
                });
            }
            SimpleMatch::Char(c) => {
                let target = *c;
                return run_with_first_filter(&mut vm, program, input, start_pos, out, |cu| u32::from(cu) == target);
            }
            SimpleMatch::AnyChar { dot_all } => {
                let dot_all = *dot_all;
                return run_with_first_filter(&mut vm, program, input, start_pos, out, |cu| {
                    dot_all || !is_line_terminator(u32::from(cu))
                });
            }
            _ => {}
        }
    }

    // General start-position loop.
    let mut pos = start_pos;
    while let Some(candidate_pos) = next_candidate_start(program, input, hints, pos) {
        // Reset VM state for this starting position.
        vm.reset(candidate_pos);
        match vm.run() {
            VmResult::Match => {
                copy_captures_to_out(vm.registers, program.capture_count, out);
                return VmResult::Match;
            }
            VmResult::LimitExceeded => hit_limit = true,
            VmResult::Interrupted => return VmResult::Interrupted,
            VmResult::NoMatch => {}
        }
        pos = candidate_pos + 1;
    }

    if hit_limit {
        VmResult::LimitExceeded
    } else {
        VmResult::NoMatch
    }
}

/// Fast path for simple scans that writes directly into caller's buffer.
fn execute_simple_scan_into<I: Input>(
    program: &Program,
    input: I,
    start_pos: usize,
    scan: &SimpleScan,
    out: &mut [i32],
) -> bool {
    match scan {
        SimpleScan::GreedyQuantifier { matcher, min, max } => {
            execute_simple_greedy_scan_into(program, input, start_pos, matcher, *min, *max, out)
        }
        SimpleScan::CharClass { ranges, negated } if !program.unicode => {
            // Without the u and v flags, every code unit is a character of its own.
            let Some(pos) = input.find_char_class_non_unicode(start_pos, ranges, *negated) else {
                return false;
            };
            out[0] = pos as i32;
            out[1] = pos as i32 + 1;
            true
        }
        SimpleScan::BuiltinClass(class) if !program.unicode => {
            let Some(pos) = input.find_builtin_class_non_unicode(start_pos, *class) else {
                return false;
            };
            out[0] = pos as i32;
            out[1] = pos as i32 + 1;
            true
        }
        SimpleScan::Char(target) if !program.unicode => {
            let target = *target;
            if target > u32::from(u16::MAX) {
                return false;
            }
            let Some(pos) = input.find_code_unit(start_pos, input.len(), target as u16) else {
                return false;
            };
            out[0] = pos as i32;
            out[1] = pos as i32 + 1;
            true
        }
        _ => {
            let mut pos = start_pos;
            while pos < input.len() {
                let cp = decode_code_point(program.unicode, input, pos);
                let matched = match_simple_scan(scan, cp);
                if matched {
                    let end = code_point_len(program.unicode, input, pos) + pos;
                    out[0] = pos as i32;
                    out[1] = end as i32;
                    return true;
                }
                pos += code_point_len(program.unicode, input, pos);
            }
            false
        }
    }
}

/// Match a single code point against a SimpleScan pattern.
#[inline(always)]
fn match_simple_scan(scan: &SimpleScan, cp: u32) -> bool {
    match scan {
        SimpleScan::CharClass { ranges, negated } => ranges.contains(cp) != *negated,
        SimpleScan::BuiltinClass(class) => match_builtin_class(cp, *class, false),
        SimpleScan::Char(c) => cp == *c,
        SimpleScan::GreedyQuantifier { .. } => false, // handled separately
    }
}

/// Match a single code point against a SimpleMatch, respecting active modifiers.
#[inline(always)]
fn match_simple_with_modifiers(matcher: &SimpleMatch, cp: u32, modifiers: &ActiveModifiers) -> bool {
    match matcher {
        SimpleMatch::AnyChar { dot_all } => {
            let dot_all = *dot_all || modifiers.dot_all;
            dot_all || !is_line_terminator(cp)
        }
        SimpleMatch::Char(c) => {
            if modifiers.ignore_case {
                case_fold_eq(cp, *c, false)
            } else {
                cp == *c
            }
        }
        SimpleMatch::CharNoCase(lo, _hi) => case_fold_eq(cp, *lo, false),
        SimpleMatch::CharClass { ranges, negated } => {
            let in_class = match_char_class(cp, ranges, modifiers.ignore_case, false, false);
            in_class != *negated
        }
        SimpleMatch::BuiltinClass(class) => match_builtin_class(cp, *class, false),
        SimpleMatch::UnicodeProperty(data) => {
            let matched =
                match_unicode_property_resolved(cp, &data.name, data.value.as_deref(), data.resolved.as_ref());
            matched != data.negated
        }
        SimpleMatch::Union(lhs, rhs) => {
            match_simple_with_modifiers(lhs, cp, modifiers) || match_simple_with_modifiers(rhs, cp, modifiers)
        }
    }
}

/// Match a single code point against a SimpleMatch.
#[inline(always)]
fn match_simple_match(matcher: &SimpleMatch, cp: u32) -> bool {
    match matcher {
        SimpleMatch::AnyChar { dot_all } => *dot_all || !is_line_terminator(cp),
        SimpleMatch::Char(c) => cp == *c,
        SimpleMatch::CharNoCase(c1, c2) => cp == *c1 || cp == *c2,
        SimpleMatch::CharClass { ranges, negated } => ranges.contains(cp) != *negated,
        SimpleMatch::BuiltinClass(class) => match_builtin_class(cp, *class, false),
        SimpleMatch::UnicodeProperty(data) => {
            let matched =
                match_unicode_property_resolved(cp, &data.name, data.value.as_deref(), data.resolved.as_ref());
            matched != data.negated
        }
        SimpleMatch::Union(lhs, rhs) => match_simple_match(lhs, cp) || match_simple_match(rhs, cp),
    }
}

/// Decode a code point at a position, handling surrogate pairs in unicode mode.
#[inline(always)]
pub(crate) fn decode_code_point<I: Input>(unicode: bool, input: I, pos: usize) -> u32 {
    if unicode
        && is_high_surrogate(input.code_unit(pos))
        && pos + 1 < input.len()
        && is_low_surrogate(input.code_unit(pos + 1))
    {
        0x10000 + ((input.code_unit(pos) as u32 - 0xD800) << 10) + (input.code_unit(pos + 1) as u32 - 0xDC00)
    } else {
        input.code_unit(pos) as u32
    }
}

/// Get the length (in code units) of a code point at a position.
#[inline(always)]
pub(crate) fn code_point_len<I: Input>(unicode: bool, input: I, pos: usize) -> usize {
    if unicode
        && is_high_surrogate(input.code_unit(pos))
        && pos + 1 < input.len()
        && is_low_surrogate(input.code_unit(pos + 1))
    {
        2
    } else {
        1
    }
}

#[inline(always)]
fn execute_simple_greedy_scan_units_into<I: Input>(
    input: I,
    start_pos: usize,
    min: u32,
    max: Option<u32>,
    out: &mut [i32],
    matches: impl Fn(u32) -> bool,
) -> bool {
    debug_assert!(min >= 1);
    let len = input.len();
    let max_count = max.map_or(usize::MAX, |m| m as usize);
    let min_count = min as usize;
    let mut pos = start_pos;
    while pos < len {
        if matches(u32::from(input.code_unit(pos))) {
            let match_start = pos;
            let limit = len.min(match_start.saturating_add(max_count));
            let mut end = pos + 1;
            while end < limit && matches(u32::from(input.code_unit(end))) {
                end += 1;
            }
            if end - match_start >= min_count {
                out[0] = match_start as i32;
                out[1] = end as i32;
                return true;
            }
            pos = end;
        } else {
            pos += 1;
        }
    }
    false
}

#[inline(always)]
fn execute_simple_greedy_scan_units_with_finder<I: Input>(
    input: I,
    start_pos: usize,
    min: u32,
    max: Option<u32>,
    out: &mut [i32],
    find_next: impl Fn(usize) -> Option<usize>,
    matches: impl Fn(u32) -> bool,
) -> bool {
    debug_assert!(min >= 1);
    let len = input.len();
    let max_count = max.map_or(usize::MAX, |m| m as usize);
    let min_count = min as usize;
    let mut pos = start_pos;
    while let Some(match_start) = find_next(pos) {
        let limit = len.min(match_start.saturating_add(max_count));
        let mut end = match_start + 1;
        while end < limit && matches(u32::from(input.code_unit(end))) {
            end += 1;
        }
        if end - match_start >= min_count {
            out[0] = match_start as i32;
            out[1] = end as i32;
            return true;
        }
        pos = end;
    }
    false
}

/// Fast path for greedy quantifier patterns like \s+, \d+.
/// Scans for the first position where the matcher matches, then greedily consumes.
fn execute_simple_greedy_scan_into<I: Input>(
    program: &Program,
    input: I,
    start_pos: usize,
    matcher: &SimpleMatch,
    min: u32,
    max: Option<u32>,
    out: &mut [i32],
) -> bool {
    if !program.unicode {
        return match matcher {
            SimpleMatch::CharClass { ranges, negated } => {
                let negated = *negated;
                execute_simple_greedy_scan_units_with_finder(
                    input,
                    start_pos,
                    min,
                    max,
                    out,
                    |pos| input.find_char_class_non_unicode(pos, ranges, negated),
                    |cp| ranges.contains(cp) != negated,
                )
            }
            SimpleMatch::BuiltinClass(class) => {
                let class = *class;
                execute_simple_greedy_scan_units_with_finder(
                    input,
                    start_pos,
                    min,
                    max,
                    out,
                    |pos| input.find_builtin_class_non_unicode(pos, class),
                    |cp| match_builtin_class(cp, class, false),
                )
            }
            SimpleMatch::Char(c) => {
                let c = *c;
                if c > u32::from(u16::MAX) {
                    return false;
                }
                let c16 = c as u16;
                execute_simple_greedy_scan_units_with_finder(
                    input,
                    start_pos,
                    min,
                    max,
                    out,
                    |pos| input.find_code_unit(pos, input.len(), c16),
                    |cp| cp == c,
                )
            }
            SimpleMatch::AnyChar { dot_all } => {
                let dot_all = *dot_all;
                execute_simple_greedy_scan_units_into(input, start_pos, min, max, out, |cp| {
                    dot_all || !is_line_terminator(cp)
                })
            }
            _ => execute_simple_greedy_scan_units_into(input, start_pos, min, max, out, |cp| {
                match_simple_match(matcher, cp)
            }),
        };
    }

    let mut pos = start_pos;
    while pos < input.len() {
        let cp = decode_code_point(program.unicode, input, pos);
        if match_simple_match(matcher, cp) {
            // Found a match start. Greedily consume as many as possible.
            let match_start = pos;
            let mut count = 0u32;
            let mut end = pos;
            while end < input.len() {
                if let Some(m) = max
                    && count >= m
                {
                    break;
                }
                let cp = decode_code_point(program.unicode, input, end);
                if !match_simple_match(matcher, cp) {
                    break;
                }
                end += code_point_len(program.unicode, input, end);
                count += 1;
            }
            if count >= min {
                out[0] = match_start as i32;
                out[1] = end as i32;
                return true;
            }
            // Not enough matches, advance past this position.
            pos = end;
        } else {
            pos += code_point_len(program.unicode, input, pos);
        }
    }
    false
}

/// Hints about the pattern structure for optimizing the starting position loop.
pub struct PatternHints {
    /// First literal character to filter on (char, is_case_insensitive).
    first_char: Option<(u32, bool)>,
    /// First instruction filter: skip positions where the first matcher can't match.
    first_filter: Option<SimpleMatch>,
    /// Leading alternatives that can only begin at position 0 or at one of a
    /// small set of literal code units.
    start_position_hint: Option<StartPositionHint>,
    /// Pattern starts with ^ (AssertStart) — only try at line starts (or input start).
    starts_with_anchor: bool,
    /// Whether the anchor is multiline (^ matches at line starts, not just input start).
    anchor_multiline: bool,
    /// Literal suffix immediately before a non-multiline end anchor.
    trailing_literal: Option<Vec<u16>>,
    /// Literal substring that every match must contain.
    required_literal: Option<RequiredLiteralHint>,
    /// Simple pattern: just a single matcher (Save(0) + matcher + Save(1) + Match).
    /// Can be executed with a fast scan without the full VM.
    simple_scan: Option<SimpleScan>,
}

pub(crate) struct RequiredLiteralHint {
    pub literal: Vec<u16>,
    pub ascii_case_insensitive: bool,
}

struct StartPositionHint {
    includes_input_start: bool,
    literal_code_units: Vec<u16>,
}

/// A simple pattern that can be scanned without the full VM.
enum SimpleScan {
    /// A single character class.
    CharClass { ranges: CharRanges, negated: bool },
    /// A single builtin class.
    BuiltinClass(BuiltinCharacterClass),
    /// A single character.
    Char(u32),
    /// A greedy quantifier of a simple matcher (e.g., \s+, \d+, .+).
    GreedyQuantifier {
        matcher: SimpleMatch,
        min: u32,
        max: Option<u32>,
    },
}

/// Find a common first character across all alternatives in a Split chain.
/// Returns Some((char, case_insensitive)) if all branches start with the same character.
fn find_common_first_char(program: &Program, start: u32) -> Option<(u32, bool)> {
    let instructions = &program.instructions;
    let mut common: Option<(u32, bool)> = None;
    let mut pc = start as usize;
    loop {
        if pc >= instructions.len() {
            return None;
        }
        match &instructions[pc] {
            Instruction::Split { prefer, other } => {
                // Check the preferred branch's first char instruction.
                let prefer_char = first_char_at(program, *prefer as usize)?;
                match common {
                    None => common = Some(prefer_char),
                    Some(c) if c.0 == prefer_char.0 => {}
                    _ => return None,
                }
                // Follow the other branch (which may be another Split or a final alternative).
                pc = *other as usize;
            }
            // The last alternative in the chain (no more Splits).
            _ => {
                let last_char = first_char_at(program, pc)?;
                match common {
                    None => return Some(last_char),
                    Some(c) if c.0 == last_char.0 => return common,
                    _ => return None,
                }
            }
        }
    }
}

/// Get the first character-matching instruction at a given position.
fn first_char_at(program: &Program, pc: usize) -> Option<(u32, bool)> {
    match program.instructions.get(pc)? {
        Instruction::Char(c) => Some((*c, false)),
        Instruction::CharNoCase(c, _) => Some((*c, true)),
        Instruction::Literal { first, ignore_case, .. } => Some((u32::from(*first), *ignore_case)),
        // Skip Save instructions (capture group starts) to find the actual char.
        Instruction::Save(_) => first_char_at(program, pc + 1),
        _ => None,
    }
}

enum LeadingAlternativeStart {
    InputStart,
    LiteralCodeUnit(u16),
}

fn leading_alternative_start_at(program: &Program, pc: usize) -> Option<LeadingAlternativeStart> {
    match program.instructions.get(pc)? {
        Instruction::AssertStart { multiline: false } => Some(LeadingAlternativeStart::InputStart),
        Instruction::Char(c) if *c <= 0xFFFF => Some(LeadingAlternativeStart::LiteralCodeUnit(*c as u16)),
        Instruction::Literal {
            first,
            ignore_case: false,
            ..
        } => Some(LeadingAlternativeStart::LiteralCodeUnit(*first)),
        Instruction::Save(_) | Instruction::Nop => leading_alternative_start_at(program, pc + 1),
        _ => None,
    }
}

fn analyze_start_position_hint(program: &Program, start: usize) -> Option<StartPositionHint> {
    let instructions = &program.instructions;
    let Instruction::Split { .. } = instructions.get(start)? else {
        return None;
    };

    let mut hint = StartPositionHint {
        includes_input_start: false,
        literal_code_units: Vec::new(),
    };
    let mut pc = start;

    loop {
        match instructions.get(pc)? {
            Instruction::Split { prefer, other } => {
                match leading_alternative_start_at(program, *prefer as usize)? {
                    LeadingAlternativeStart::InputStart => hint.includes_input_start = true,
                    LeadingAlternativeStart::LiteralCodeUnit(ch) => {
                        if !hint.literal_code_units.contains(&ch) {
                            hint.literal_code_units.push(ch);
                        }
                    }
                }
                pc = *other as usize;
            }
            _ => {
                match leading_alternative_start_at(program, pc)? {
                    LeadingAlternativeStart::InputStart => hint.includes_input_start = true,
                    LeadingAlternativeStart::LiteralCodeUnit(ch) => {
                        if !hint.literal_code_units.contains(&ch) {
                            hint.literal_code_units.push(ch);
                        }
                    }
                }
                break;
            }
        }
    }

    // Limit the set to two literals so each candidate needs at most two comparisons.
    if (1..=2).contains(&hint.literal_code_units.len()) {
        Some(hint)
    } else {
        None
    }
}

#[inline(always)]
fn next_literal_start_from_hint<I: Input>(input: I, start: usize, hint: &StartPositionHint) -> Option<usize> {
    if hint.includes_input_start && start == 0 {
        return Some(0);
    }

    match hint.literal_code_units.as_slice() {
        [literal] => input.next_literal_start(start, *literal),
        [first, second] => {
            // Scan once for either literal. Searching the remaining suffix separately
            // for each literal would repeatedly rescan it when one literal is absent.
            (start..input.len()).find(|&pos| {
                let code_unit = input.code_unit(pos);
                code_unit == *first || code_unit == *second
            })
        }
        _ => None,
    }
}

/// Analyze the program to extract optimization hints.
pub(crate) fn analyze_pattern(program: &Program, ast_required_literal: Option<RequiredLiteralHint>) -> PatternHints {
    // Pattern typically starts with Save(0), then the first real instruction.
    let skip = if matches!(program.instructions.first(), Some(Instruction::Save(0))) {
        1
    } else {
        0
    };
    let first_inst = program.instructions.get(skip);

    // Determine the first "character-matching" instruction for start-position filtering.
    // If the first instruction is an assertion (\b, \B), look past it to the next instruction.
    let (filter_inst, filter_offset) = match first_inst {
        Some(Instruction::AssertWordBoundary | Instruction::AssertNonWordBoundary) => {
            (program.instructions.get(skip + 1), skip + 1)
        }
        _ => (first_inst, skip),
    };

    let first_char = match filter_inst {
        Some(Instruction::Char(_) | Instruction::CharNoCase(..) | Instruction::Literal { .. }) => {
            first_char_at(program, filter_offset)
        }
        // For disjunctions (Split chains), find the common first character
        // across all alternatives. E.g., /<script|<style|<link/ all start with '<'.
        Some(Instruction::Split { .. }) => find_common_first_char(program, filter_offset as u32),
        _ => None,
    };

    // Extract a filter for the first matching instruction.
    // This allows skipping positions in the start-position loop.
    // Don't use filters for case-insensitive patterns (case folding complicates filtering).
    let first_filter = if first_char.is_none() && !program.ignore_case {
        match filter_inst {
            Some(Instruction::BuiltinClass(class)) => Some(SimpleMatch::BuiltinClass(*class)),
            Some(Instruction::CharClass { class, negated }) => Some(SimpleMatch::CharClass {
                ranges: program.class(*class).clone(),
                negated: *negated,
            }),
            Some(Instruction::GreedyLoop { index, .. }) if program.simple_loop(*index).min >= 1 => {
                Some(program.simple_loop(*index).matcher.clone())
            }
            _ => None,
        }
    } else {
        None
    };

    let start_position_hint = if !program.unicode {
        analyze_start_position_hint(program, filter_offset)
    } else {
        None
    };

    let (starts_with_anchor, anchor_multiline) = match leading_start_anchor_at(&program.instructions, skip) {
        Some(multiline) => (true, multiline || program.multiline),
        _ => (false, false),
    };

    let trailing_literal = match program.instructions.as_slice() {
        [
            ..,
            Instruction::AssertEnd { multiline },
            Instruction::Save(1),
            Instruction::Match,
        ] if !(program.ignore_case || *multiline || program.multiline) => {
            extract_trailing_literal(program, program.instructions.len() - 3)
        }
        _ => None,
    };

    let required_literal = pick_more_selective_required_literal(
        ast_required_literal,
        match program.instructions.as_slice() {
            [.., Instruction::Save(1), Instruction::Match] if !program.ignore_case => {
                extract_trailing_literal(program, program.instructions.len() - 2).map(|literal| RequiredLiteralHint {
                    literal,
                    ascii_case_insensitive: false,
                })
            }
            [
                ..,
                Instruction::AssertEnd { .. },
                Instruction::Save(1),
                Instruction::Match,
            ] if !program.ignore_case => {
                extract_trailing_literal(program, program.instructions.len() - 3).map(|literal| RequiredLiteralHint {
                    literal,
                    ascii_case_insensitive: false,
                })
            }
            _ => None,
        },
    );

    // Detect simple patterns: Save(0) + single_matcher + Save(1) + Match
    let simple_scan = if !program.ignore_case
        && program.instructions.len() == 4
        && matches!(program.instructions.first(), Some(Instruction::Save(0)))
        && matches!(program.instructions.get(2), Some(Instruction::Save(1)))
        && matches!(program.instructions.get(3), Some(Instruction::Match))
    {
        match &program.instructions[1] {
            Instruction::CharClass { class, negated } => Some(SimpleScan::CharClass {
                ranges: program.class(*class).clone(),
                negated: *negated,
            }),
            Instruction::BuiltinClass(class) => Some(SimpleScan::BuiltinClass(*class)),
            Instruction::Char(c) => Some(SimpleScan::Char(*c)),
            // GreedyLoop of a simple matcher: e.g., \s+, \d+, .+
            // Only when min >= 1 (min=0 means every position matches, complicating the scan).
            Instruction::GreedyLoop { index, .. } if program.simple_loop(*index).min >= 1 => {
                let simple_loop = program.simple_loop(*index);
                Some(SimpleScan::GreedyQuantifier {
                    matcher: simple_loop.matcher.clone(),
                    min: simple_loop.min,
                    max: simple_loop.max,
                })
            }
            _ => None,
        }
    } else {
        None
    };

    PatternHints {
        first_char,
        first_filter,
        start_position_hint,
        starts_with_anchor,
        anchor_multiline,
        trailing_literal,
        required_literal,
        simple_scan,
    }
}

fn pick_more_selective_required_literal(
    lhs: Option<RequiredLiteralHint>,
    rhs: Option<RequiredLiteralHint>,
) -> Option<RequiredLiteralHint> {
    match (lhs, rhs) {
        (Some(lhs), Some(rhs)) => {
            if rhs.literal.len() > lhs.literal.len()
                || (rhs.literal.len() == lhs.literal.len() && !rhs.ascii_case_insensitive && lhs.ascii_case_insensitive)
            {
                Some(rhs)
            } else {
                Some(lhs)
            }
        }
        (Some(hint), None) | (None, Some(hint)) => Some(hint),
        (None, None) => None,
    }
}

/// Saved state for backtracking.
#[derive(Clone)]
enum SavedState {
    /// Normal backtrack state with full register snapshot.
    Normal {
        pc: u32,
        pos: usize,
        trail_len: usize,
        /// A register to set after the registers are restored, or u32::MAX for none.
        set_register: u32,
        set_register_value: i32,
        modifiers: ActiveModifiers,
        /// The length of the modifier trail when the state was saved.
        modifier_trail_len: usize,
    },
    /// Greedy loop backtrack: give up one character at a time from the right.
    /// Restores the registers because later failed alternatives may have
    /// mutated captures before we revisit the loop choice point.
    Greedy {
        pc: u32,
        /// Starting position of the greedy consumption.
        start_pos: usize,
        /// Current right edge (position after last consumed char).
        current_pos: usize,
        trail_len: usize,
        /// Minimum number of chars that must be kept.
        min: u32,
        /// Whether this greedy loop was executing in backward mode (lookbehind).
        backward: bool,
        modifiers: ActiveModifiers,
        /// The length of the modifier trail when the state was saved.
        modifier_trail_len: usize,
    },
    /// Lazy loop backtrack: try consuming one more character.
    /// Restores the registers because later failed alternatives may have
    /// mutated captures before we revisit the loop choice point.
    Lazy {
        pc: u32,
        /// Position to try consuming from next.
        pos: usize,
        trail_len: usize,
        /// Maximum total matches allowed.
        max: Option<u32>,
        /// Number of matches consumed so far.
        consumed: u32,
        modifiers: ActiveModifiers,
        /// The length of the modifier trail when the state was saved.
        modifier_trail_len: usize,
    },
}

/// The value a register had before a write, which backtracking to a state saved before that write restores.
#[derive(Clone, Copy)]
struct RegisterUndo {
    register: u32,
    value: i32,
}

/// A change to the modifier stack, which backtracking to a state saved before it undoes.
#[derive(Clone, Copy)]
enum ModifierUndo {
    Pushed,
    Popped(ActiveModifiers),
}

/// Active modifier flags during execution.
#[derive(Clone, Copy)]
struct ActiveModifiers {
    ignore_case: bool,
    multiline: bool,
    dot_all: bool,
}

/// Reusable scratch space for the VM. Cached in the Regex struct to avoid
/// per-call allocation of registers, backtrack stack, and register pool.
#[derive(Default)]
pub struct VmScratch {
    registers: Vec<i32>,
    backtrack_stack: Vec<SavedState>,
    register_trail: Vec<RegisterUndo>,
    modifier_stack: Vec<ActiveModifiers>,
    modifier_trail: Vec<ModifierUndo>,
}

impl VmScratch {
    pub fn new() -> Self {
        Self::default()
    }
}

struct Vm<'a, I: Input> {
    program: &'a Program,
    input: I,
    pc: u32,
    pos: usize,
    registers: &'a mut Vec<i32>,
    backtrack_stack: &'a mut Vec<SavedState>,
    /// The old values of the registers written so far, most recent last. A saved state records the length of this
    /// trail, and backtracking to it undoes the writes after that point, so saving a state costs nothing per register.
    register_trail: &'a mut Vec<RegisterUndo>,
    /// The steps so far, across all start positions.
    steps: u64,
    /// Where the steps reach MATCH_LIMIT for the current start position.
    step_limit: u64,
    /// Where the steps next look at the interrupt flag.
    next_interrupt_poll: u64,
    /// The sooner of the two above, so that a step has one comparison to make.
    next_checkpoint: u64,
    modifiers: ActiveModifiers,
    modifier_stack: &'a mut Vec<ActiveModifiers>,
    /// The changes to the modifier stack so far, most recent last. A saved state records the length of this trail, and
    /// backtracking to it undoes the changes after that point, which may have popped entries the state still needs.
    modifier_trail: &'a mut Vec<ModifierUndo>,
    /// True when executing a lookbehind body (characters consumed right-to-left).
    backward: bool,
    /// Backtrack floor: prevents backtracking past this depth during lookaround bodies.
    bt_floor: usize,
    /// Active lookarounds need undo entries even when there are no pending backtrack states.
    lookaround_depth: usize,
}

impl<'a, I: Input> Vm<'a, I> {
    fn new(program: &'a Program, input: I, start_pos: usize, scratch: &'a mut VmScratch) -> Self {
        let reg_count = program.register_count as usize;
        // Ensure registers are the right size.
        scratch.registers.resize(reg_count, -1);
        scratch.registers.fill(-1);
        scratch.backtrack_stack.clear();
        scratch.register_trail.clear();
        scratch.modifier_stack.clear();
        scratch.modifier_trail.clear();
        Self {
            program,
            input,
            pc: 0,
            pos: start_pos,
            registers: &mut scratch.registers,
            backtrack_stack: &mut scratch.backtrack_stack,
            register_trail: &mut scratch.register_trail,
            steps: 0,
            step_limit: MATCH_LIMIT,
            next_interrupt_poll: INTERRUPT_POLL_INTERVAL,
            next_checkpoint: INTERRUPT_POLL_INTERVAL.min(MATCH_LIMIT),
            modifiers: ActiveModifiers {
                ignore_case: program.ignore_case,
                multiline: program.multiline,
                dot_all: program.dot_all,
            },
            modifier_stack: &mut scratch.modifier_stack,
            modifier_trail: &mut scratch.modifier_trail,
            backward: false,
            bt_floor: 0,
            lookaround_depth: 0,
        }
    }

    #[inline(always)]
    fn input_len(&self) -> usize {
        self.input.len()
    }

    #[inline(always)]
    fn input_code_unit(&self, pos: usize) -> u16 {
        self.input.code_unit(pos)
    }

    /// Reset VM state for a new match attempt at the given position.
    /// Reuses existing allocations.
    #[inline(always)]
    fn reset(&mut self, pos: usize) {
        self.pc = 0;
        self.pos = pos;
        self.registers.fill(-1);
        self.backtrack_stack.clear();
        self.register_trail.clear();
        self.step_limit = self.steps + MATCH_LIMIT;
        self.next_checkpoint = self.next_interrupt_poll.min(self.step_limit);
        self.modifiers = ActiveModifiers {
            ignore_case: self.program.ignore_case,
            multiline: self.program.multiline,
            dot_all: self.program.dot_all,
        };
        self.modifier_stack.clear();
        self.modifier_trail.clear();
        self.backward = false;
        self.bt_floor = 0;
        self.lookaround_depth = 0;
    }

    /// Decides how a match goes on at `next_checkpoint`: it does not if the result says so.
    #[cold]
    fn reach_checkpoint(&mut self) -> Option<VmResult> {
        if self.steps >= self.step_limit {
            return Some(VmResult::LimitExceeded);
        }
        if is_interrupted() {
            return Some(VmResult::Interrupted);
        }
        self.next_interrupt_poll = self.steps + INTERRUPT_POLL_INTERVAL;
        self.next_checkpoint = self.next_interrupt_poll.min(self.step_limit);
        None
    }

    fn run_at_single_position(&mut self, hints: &PatternHints) -> VmResult {
        if hints.required_literal.is_none() {
            return self.run();
        }

        // A single pass through the instructions can settle a prefix mismatch without searching the rest of the input.
        // Keep the literal check for patterns that would otherwise spend their match budget backtracking.
        // NB: A literal costs a step for each of its code units, so the pass gets a step for each code unit of the
        //     literals after their first too.
        let start = self.pos;
        let single_pass_steps = self.program.instructions.len() as u64 + self.program.literals.len() as u64;
        self.step_limit = self.step_limit.min(single_pass_steps + 1);
        self.next_checkpoint = self.next_interrupt_poll.min(self.step_limit);
        let result = self.run();
        if result != VmResult::LimitExceeded {
            return result;
        }
        if missing_required_literal(self.input, start, hints) {
            return VmResult::NoMatch;
        }
        self.reset(start);
        self.run()
    }

    fn run(&mut self) -> VmResult {
        // Use the fast path for non-Unicode, forward-only patterns.
        if !self.program.unicode && !self.backward {
            return self.run_fast();
        }
        self.run_general()
    }

    /// Fast VM loop specialized for non-Unicode, forward-only patterns.
    /// Eliminates surrogate pair checks and backward mode branches.
    fn run_fast(&mut self) -> VmResult {
        let program = self.program;
        let instructions = program.instructions.as_slice();
        let input = self.input;
        let input_len = input.len();
        let mut pc = self.pc;
        let mut pos = self.pos;
        let mut steps = self.steps;
        let mut next_checkpoint = self.next_checkpoint;

        macro_rules! sync_to_self {
            () => {
                self.pc = pc;
                self.pos = pos;
                self.steps = steps;
            };
        }
        macro_rules! sync_from_self {
            () => {
                pc = self.pc;
                pos = self.pos;
                steps = self.steps;
                next_checkpoint = self.next_checkpoint;
            };
        }
        macro_rules! check_limit {
            () => {
                if steps >= next_checkpoint {
                    sync_to_self!();
                    if let Some(result) = self.reach_checkpoint() {
                        return result;
                    }
                    next_checkpoint = self.next_checkpoint;
                }
            };
        }
        macro_rules! do_backtrack {
            () => {{
                sync_to_self!();
                if !self.backtrack() {
                    return VmResult::NoMatch;
                }
                pc = self.pc;
                pos = self.pos;
                check_limit!();
            }};
        }

        check_limit!();
        'vm_loop: loop {
            steps += 1;
            let Some(inst) = instructions.get(pc as usize) else {
                do_backtrack!();
                continue;
            };

            match inst {
                Instruction::Char(c) => {
                    let c = *c;
                    if pos < input_len {
                        let input_cp = input.code_unit(pos) as u32;
                        let matches = if self.modifiers.ignore_case {
                            case_fold_eq(input_cp, c, false)
                        } else {
                            input_cp == c
                        };
                        if matches {
                            pos += 1;
                            pc += 1;
                            continue;
                        }
                    }
                    do_backtrack!();
                }

                Instruction::Literal {
                    first,
                    ignore_case,
                    rest_start,
                    rest_len,
                } => {
                    // NB: Each code unit after the first that is compared costs a step, as the Char instructions of
                    //     the literal did.
                    match literal_matches_at(input, pos, *first, *ignore_case, false, || {
                        program.literal_rest(*rest_start, *rest_len)
                    }) {
                        Ok(()) => {
                            steps += u64::from(*rest_len);
                            pos += 1 + *rest_len as usize;
                            pc += 1;
                            continue;
                        }
                        Err(rest_compared) => {
                            if rest_compared != 0 {
                                steps += rest_compared as u64;
                                check_limit!();
                            }
                        }
                    }
                    do_backtrack!();
                }

                Instruction::CharNoCase(lo, _hi) => {
                    if pos < input_len {
                        let input_cp = input.code_unit(pos) as u32;
                        if case_fold_eq(input_cp, *lo, false) {
                            pos += 1;
                            pc += 1;
                            continue;
                        }
                    }
                    do_backtrack!();
                }

                Instruction::AnyChar { dot_all } => {
                    if pos < input_len {
                        let dot_all = *dot_all || self.modifiers.dot_all;
                        if dot_all || !is_line_terminator(input.code_unit(pos) as u32) {
                            pos += 1;
                            pc += 1;
                            continue;
                        }
                    }
                    do_backtrack!();
                }

                Instruction::CharClass { class, negated } => {
                    let ranges = program.class(*class);
                    if pos < input_len {
                        let cp = input.code_unit(pos) as u32;
                        let in_class = if self.modifiers.ignore_case {
                            ranges.contains_ignore_case_non_unicode(cp)
                        } else {
                            ranges.contains(cp)
                        };
                        if in_class != *negated {
                            pos += 1;
                            pc += 1;
                            continue;
                        }
                    }
                    do_backtrack!();
                }

                Instruction::BuiltinClass(class) => {
                    let class = *class;
                    if pos < input_len {
                        let cp = input.code_unit(pos) as u32;
                        if match_builtin_class(cp, class, false) {
                            pos += 1;
                            pc += 1;
                            continue;
                        }
                    }
                    do_backtrack!();
                }

                Instruction::UnicodeProperty(index) => {
                    let data = program.unicode_property(*index);
                    if pos < input_len {
                        let cp = input.code_unit(pos) as u32;
                        // NB: run_fast is only entered when !unicode, so the
                        // case-insensitive Unicode path never applies here.
                        let result = {
                            let matched = match_unicode_property_resolved(
                                cp,
                                &data.name,
                                data.value.as_deref(),
                                data.resolved.as_ref(),
                            );
                            if data.negated { !matched } else { matched }
                        };
                        if result {
                            pos += 1;
                            pc += 1;
                            continue;
                        }
                    }
                    do_backtrack!();
                }

                Instruction::Jump(target) => {
                    let target = *target;
                    if target <= pc {
                        check_limit!();
                    }
                    pc = target;
                }

                Instruction::Split { prefer, other } => {
                    check_limit!();
                    let prefer = *prefer;
                    let other = *other;
                    // OPTIMIZATION: A preferred path that starts by matching a character the input does not have here
                    //               fails right away, which would backtrack to the other path with nothing changed. So
                    //               take the other path without saving a backtrack state.
                    if !self.modifiers.ignore_case && Self::fails_at_first_code_unit(program, prefer, input, pos) {
                        pc = other;
                        continue;
                    }
                    self.push_backtrack(other, pos);
                    pc = prefer;
                }

                Instruction::Save(reg) => {
                    let reg = *reg as usize;
                    let pos_i32 = pos as i32;
                    if reg < self.registers.len() {
                        self.set_register(reg, pos_i32);
                    }
                    pc += 1;
                    // Fuse consecutive Save/ClearRegister instructions.
                    loop {
                        match instructions.get(pc as usize) {
                            Some(Instruction::Save(r2)) => {
                                let r2 = *r2 as usize;
                                if r2 < self.registers.len() {
                                    self.set_register(r2, pos_i32);
                                }
                                pc += 1;
                            }
                            Some(Instruction::ClearRegister(r2)) => {
                                let r2 = *r2 as usize;
                                if r2 < self.registers.len() {
                                    self.set_register(r2, -1);
                                }
                                pc += 1;
                            }
                            _ => break,
                        }
                    }
                }

                Instruction::ClearRegister(reg) => {
                    let reg = *reg as usize;
                    if reg < self.registers.len() {
                        self.set_register(reg, -1);
                    }
                    pc += 1;
                    // Fuse consecutive ClearRegister/Save instructions.
                    loop {
                        match instructions.get(pc as usize) {
                            Some(Instruction::ClearRegister(r2)) => {
                                let r2 = *r2 as usize;
                                if r2 < self.registers.len() {
                                    self.set_register(r2, -1);
                                }
                                pc += 1;
                            }
                            Some(Instruction::Save(r2)) => {
                                let r2 = *r2 as usize;
                                if r2 < self.registers.len() {
                                    self.set_register(r2, pos as i32);
                                }
                                pc += 1;
                            }
                            _ => break,
                        }
                    }
                }

                Instruction::AssertStart { multiline } => {
                    sync_to_self!();
                    if let Some(result) = self.handle_assert_start(*multiline) {
                        return result;
                    }
                    sync_from_self!();
                }

                Instruction::AssertEnd { multiline } => {
                    sync_to_self!();
                    if let Some(result) = self.handle_assert_end(*multiline, input_len) {
                        return result;
                    }
                    sync_from_self!();
                }

                Instruction::AssertWordBoundary => {
                    sync_to_self!();
                    if let Some(result) = self.handle_word_boundary_assert(true) {
                        return result;
                    }
                    sync_from_self!();
                }

                Instruction::AssertNonWordBoundary => {
                    sync_to_self!();
                    if let Some(result) = self.handle_word_boundary_assert(false) {
                        return result;
                    }
                    sync_from_self!();
                }

                Instruction::Match => {
                    sync_to_self!();
                    return VmResult::Match;
                }

                Instruction::Fail => {
                    do_backtrack!();
                }

                Instruction::Backref(index) => {
                    sync_to_self!();
                    if let Some(result) = self.handle_backref(*index) {
                        return result;
                    }
                    sync_from_self!();
                }

                Instruction::BackrefNamed(index) => {
                    sync_to_self!();
                    if let Some(result) = self.handle_backref_named(program.backref_name(*index)) {
                        return result;
                    }
                    sync_from_self!();
                }

                Instruction::RepeatStart { counter_reg } => {
                    sync_to_self!();
                    self.handle_repeat_start(*counter_reg);
                    sync_from_self!();
                }

                Instruction::RepeatCheck { check, body } => {
                    sync_to_self!();
                    if steps >= next_checkpoint
                        && let Some(result) = self.reach_checkpoint()
                    {
                        return result;
                    }
                    self.handle_repeat_check(program.repeat_check(*check), *body);
                    sync_from_self!();
                }

                Instruction::LookStart { positive, forward, end } => {
                    sync_to_self!();
                    if let Some(result) = self.handle_look_start(*positive, *forward, *end) {
                        return result;
                    }
                    sync_from_self!();
                }

                Instruction::LookEnd => {
                    sync_to_self!();
                    return VmResult::Match;
                }

                Instruction::PushModifiers {
                    ignore_case,
                    multiline,
                    dot_all,
                } => {
                    sync_to_self!();
                    self.handle_push_modifiers(*ignore_case, *multiline, *dot_all);
                    sync_from_self!();
                }

                Instruction::PopModifiers => {
                    sync_to_self!();
                    self.handle_pop_modifiers();
                    sync_from_self!();
                }

                Instruction::Nop => {
                    pc += 1;
                }

                Instruction::StringPropertyMatch(index) => {
                    let string_property = program.string_property(*index);
                    sync_to_self!();
                    if let Some(result) =
                        self.handle_string_property_match(&string_property.strings, &string_property.property)
                    {
                        return result;
                    }
                    sync_from_self!();
                }

                Instruction::ProgressCheck { reg, clear_captures } => {
                    let reg = *reg as usize;
                    let last_pos = self.registers[reg];
                    if last_pos == pos as i32 {
                        // Zero-width match detected. Per ECMA-262, captures from the
                        // body should be cleared to undefined before exiting.
                        for &cap_reg in program.register_list(*clear_captures) {
                            let r = cap_reg as usize;
                            if r < self.registers.len() {
                                self.set_register(r, -1);
                            }
                        }
                        do_backtrack!();
                    } else {
                        self.set_register(reg, pos as i32);
                        pc += 1;
                    }
                }

                Instruction::GreedyLoop { index, .. } => {
                    check_limit!();
                    let SimpleLoop { matcher, min, max, .. } = program.simple_loop(*index);
                    let min = *min;
                    let max = *max;
                    let start_pos = pos;

                    let count = Self::greedy_consume_fast(input, &mut pos, matcher, &self.modifiers, max);

                    if count < min {
                        pos = start_pos;
                        do_backtrack!();
                    } else {
                        if count > min {
                            let greedy_pos = pos;
                            self.push_greedy_backtrack(pc, start_pos, greedy_pos, min);
                        }
                        pc += 1;
                    }
                }

                Instruction::LazyLoop(index) => {
                    check_limit!();
                    let SimpleLoop { matcher, min, max, .. } = program.simple_loop(*index);
                    let min = *min;
                    let max = *max;
                    let start_pos = pos;

                    for _ in 0..min {
                        if pos < input_len {
                            let cp = input.code_unit(pos) as u32;
                            if self.match_simple(cp, matcher) {
                                pos += 1;
                            } else {
                                pos = start_pos;
                                do_backtrack!();
                                continue 'vm_loop;
                            }
                        } else {
                            pos = start_pos;
                            do_backtrack!();
                            continue 'vm_loop;
                        }
                    }

                    self.push_lazy_backtrack(pc, pos, max, min);
                    pc += 1;
                }
            }
        }
    }

    /// General VM loop for Unicode and backward patterns.
    fn run_general(&mut self) -> VmResult {
        let program = self.program;
        let instructions = &program.instructions;
        let num_instructions = instructions.len();
        'vm_loop: loop {
            self.steps += 1;
            if self.steps >= self.next_checkpoint
                && let Some(result) = self.reach_checkpoint()
            {
                return result;
            }

            let pc = self.pc as usize;
            if pc >= num_instructions {
                // Fell off the end — no match.
                if !self.backtrack() {
                    return VmResult::NoMatch;
                }
                continue;
            }

            let inst = &instructions[pc];
            match inst {
                Instruction::Char(c) => {
                    if !self.match_char(*c) {
                        if !self.backtrack() {
                            return VmResult::NoMatch;
                        }
                    } else {
                        self.pc += 1;
                    }
                }

                Instruction::Literal {
                    first,
                    ignore_case,
                    rest_start,
                    rest_len,
                } => {
                    // NB: The compiler emits literals only for forward matching, of code units that are characters of
                    //     their own in Unicode mode too.
                    debug_assert!(!self.backward);
                    // NB: Each code unit after the first that is compared costs a step, as the Char instructions of
                    //     the literal did. A match needs no checkpoint here, as the next instruction looks first.
                    match literal_matches_at(self.input, self.pos, *first, *ignore_case, program.unicode, || {
                        program.literal_rest(*rest_start, *rest_len)
                    }) {
                        Ok(()) => {
                            self.steps += u64::from(*rest_len);
                            self.pos += 1 + *rest_len as usize;
                            self.pc += 1;
                        }
                        Err(rest_compared) => {
                            if rest_compared != 0 {
                                self.steps += rest_compared as u64;
                                if self.steps >= self.next_checkpoint
                                    && let Some(result) = self.reach_checkpoint()
                                {
                                    return result;
                                }
                            }
                            if !self.backtrack() {
                                return VmResult::NoMatch;
                            }
                        }
                    }
                }

                Instruction::CharNoCase(lo, _hi) => {
                    if let Some(input_char) = self.current_code_point() {
                        if case_fold_eq(input_char, *lo, self.program.unicode) {
                            self.advance_char();
                            self.pc += 1;
                        } else if !self.backtrack() {
                            return VmResult::NoMatch;
                        }
                    } else if !self.backtrack() {
                        return VmResult::NoMatch;
                    }
                }

                Instruction::AnyChar { dot_all } => {
                    if let Some(cp) = self.current_code_point() {
                        let dot_all = *dot_all || self.modifiers.dot_all;
                        if !dot_all && is_line_terminator(cp) {
                            if !self.backtrack() {
                                return VmResult::NoMatch;
                            }
                            continue;
                        }
                        self.advance_char();
                        self.pc += 1;
                    } else if !self.backtrack() {
                        return VmResult::NoMatch;
                    }
                }

                Instruction::CharClass { class, negated } => {
                    let ranges = program.class(*class);
                    if let Some(cp) = self.current_code_point() {
                        let in_class = match_char_class(
                            cp,
                            ranges,
                            self.modifiers.ignore_case,
                            self.program.unicode,
                            self.program.unicode_sets,
                        );
                        let matches = in_class != *negated;
                        if matches {
                            self.advance_char();
                            self.pc += 1;
                        } else if !self.backtrack() {
                            return VmResult::NoMatch;
                        }
                    } else if !self.backtrack() {
                        return VmResult::NoMatch;
                    }
                }

                Instruction::BuiltinClass(class) => {
                    let class = *class;
                    if let Some(cp) = self.current_code_point() {
                        let matches =
                            match_builtin_class(cp, class, self.modifiers.ignore_case && self.program.unicode);
                        if matches {
                            self.advance_char();
                            self.pc += 1;
                        } else if !self.backtrack() {
                            return VmResult::NoMatch;
                        }
                    } else if !self.backtrack() {
                        return VmResult::NoMatch;
                    }
                }

                Instruction::UnicodeProperty(index) => {
                    let data = program.unicode_property(*index);
                    if let Some(cp) = self.current_code_point() {
                        let result = if self.modifiers.ignore_case && self.program.unicode {
                            if data.negated && !self.program.unicode_sets {
                                !match_unicode_property_all_case_equivalents(cp, &data.name, data.value.as_deref())
                            } else {
                                let matched =
                                    match_unicode_property_case_insensitive(cp, &data.name, data.value.as_deref());
                                if data.negated { !matched } else { matched }
                            }
                        } else {
                            let matched = match_unicode_property_resolved(
                                cp,
                                &data.name,
                                data.value.as_deref(),
                                data.resolved.as_ref(),
                            );
                            if data.negated { !matched } else { matched }
                        };
                        if result {
                            self.advance_char();
                            self.pc += 1;
                        } else if !self.backtrack() {
                            return VmResult::NoMatch;
                        }
                    } else if !self.backtrack() {
                        return VmResult::NoMatch;
                    }
                }

                Instruction::Jump(target) => {
                    self.pc = *target;
                }

                Instruction::Split { prefer, other } => {
                    let prefer = *prefer;
                    let other = *other;
                    let pos = self.pos;
                    self.push_backtrack(other, pos);
                    self.pc = prefer;
                }

                Instruction::Save(reg) => {
                    let mut reg = *reg as usize;
                    // In backward mode, swap start/end registers for capture groups
                    // since we're traversing right-to-left.
                    let capture_register_count = (self.program.capture_count as usize + 1) * 2;
                    if self.backward && reg < capture_register_count {
                        if reg.is_multiple_of(2) {
                            reg += 1; // start → end
                        } else {
                            reg -= 1; // end → start
                        }
                    }
                    if reg < self.registers.len() {
                        self.set_register(reg, self.pos as i32);
                    }
                    self.pc += 1;
                }

                Instruction::ClearRegister(reg) => {
                    let reg = *reg as usize;
                    if reg < self.registers.len() {
                        self.set_register(reg, -1);
                    }
                    self.pc += 1;
                }

                Instruction::AssertStart { multiline } => {
                    if let Some(result) = self.handle_assert_start(*multiline) {
                        return result;
                    }
                }

                Instruction::AssertEnd { multiline } => {
                    if let Some(result) = self.handle_assert_end(*multiline, self.input.len()) {
                        return result;
                    }
                }

                Instruction::AssertWordBoundary => {
                    if let Some(result) = self.handle_word_boundary_assert(true) {
                        return result;
                    }
                }

                Instruction::AssertNonWordBoundary => {
                    if let Some(result) = self.handle_word_boundary_assert(false) {
                        return result;
                    }
                }

                Instruction::Match => {
                    return VmResult::Match;
                }

                Instruction::Fail => {
                    if !self.backtrack() {
                        return VmResult::NoMatch;
                    }
                }

                Instruction::Backref(index) => {
                    if let Some(result) = self.handle_backref(*index) {
                        return result;
                    }
                }

                Instruction::BackrefNamed(index) => {
                    if let Some(result) = self.handle_backref_named(program.backref_name(*index)) {
                        return result;
                    }
                }

                Instruction::RepeatStart { counter_reg } => {
                    self.handle_repeat_start(*counter_reg);
                }

                Instruction::RepeatCheck { check, body } => {
                    self.handle_repeat_check(program.repeat_check(*check), *body);
                }

                Instruction::LookStart { positive, forward, end } => {
                    if let Some(result) = self.handle_look_start(*positive, *forward, *end) {
                        return result;
                    }
                }

                Instruction::LookEnd => {
                    return VmResult::Match;
                }

                Instruction::PushModifiers {
                    ignore_case,
                    multiline,
                    dot_all,
                } => {
                    self.handle_push_modifiers(*ignore_case, *multiline, *dot_all);
                }

                Instruction::PopModifiers => {
                    self.handle_pop_modifiers();
                }

                Instruction::Nop => {
                    self.pc += 1;
                }

                Instruction::StringPropertyMatch(index) => {
                    let string_property = program.string_property(*index);
                    if let Some(result) =
                        self.handle_string_property_match(&string_property.strings, &string_property.property)
                    {
                        return result;
                    }
                }

                Instruction::ProgressCheck { reg, clear_captures } => {
                    let reg = *reg as usize;
                    let last_pos = self.registers[reg];
                    if last_pos == self.pos as i32 {
                        for &cap_reg in program.register_list(*clear_captures) {
                            let r = cap_reg as usize;
                            if r < self.registers.len() {
                                self.set_register(r, -1);
                            }
                        }
                        if !self.backtrack() {
                            return VmResult::NoMatch;
                        }
                    } else {
                        self.set_register(reg, self.pos as i32);
                        self.pc += 1;
                    }
                }

                Instruction::GreedyLoop { index, .. } => {
                    let SimpleLoop { matcher, min, max, .. } = program.simple_loop(*index);
                    let min = *min;
                    let max = *max;
                    let start_pos = self.pos;

                    // Fast path for common non-unicode matchers.
                    let count = if !self.program.unicode && !self.backward {
                        Self::greedy_consume_fast(self.input, &mut self.pos, matcher, &self.modifiers, max)
                    } else {
                        let mut count: u32 = 0;
                        while max.is_none() || count < max.unwrap() {
                            if let Some(cp) = self.current_code_point() {
                                if self.match_simple(cp, matcher) {
                                    self.advance_char();
                                    count += 1;
                                } else {
                                    break;
                                }
                            } else {
                                break;
                            }
                        }
                        count
                    };

                    if count < min {
                        // Didn't match enough — fail.
                        self.pos = start_pos;
                        if !self.backtrack() {
                            return VmResult::NoMatch;
                        }
                    } else {
                        // Push a greedy backtrack state only if we consumed more than min.
                        if count > min {
                            let greedy_pos = self.pos;
                            self.push_greedy_backtrack(self.pc, start_pos, greedy_pos, min);
                        }
                        self.pc += 1;
                    }
                }

                Instruction::LazyLoop(index) => {
                    let SimpleLoop { matcher, min, max, .. } = program.simple_loop(*index);
                    let min = *min;
                    let max = *max;
                    let start_pos = self.pos;

                    // Consume minimum required matches.
                    for _ in 0..min {
                        if let Some(cp) = self.current_code_point() {
                            if self.match_simple(cp, matcher) {
                                self.advance_char();
                            } else {
                                // Can't even match minimum — fail.
                                self.pos = start_pos;
                                if !self.backtrack() {
                                    return VmResult::NoMatch;
                                }
                                continue 'vm_loop;
                            }
                        } else {
                            self.pos = start_pos;
                            if !self.backtrack() {
                                return VmResult::NoMatch;
                            }
                            continue 'vm_loop;
                        }
                    }

                    // Push lazy backtrack: try matching one more on backtrack.
                    self.push_lazy_backtrack(self.pc, self.pos, max, min);
                    self.pc += 1;
                }
            }
        }
    }

    // Shared opcode handlers used by both VM loops.
    #[inline(always)]
    fn fail_current_path(&mut self) -> Option<VmResult> {
        if self.backtrack() {
            None
        } else {
            Some(VmResult::NoMatch)
        }
    }

    #[inline(always)]
    fn handle_assert_start(&mut self, multiline: bool) -> Option<VmResult> {
        let multiline = multiline || self.modifiers.multiline;
        let at_start = self.pos == 0
            || (multiline && self.pos > 0 && is_line_terminator(self.input_code_unit(self.pos - 1) as u32));
        if at_start {
            self.pc += 1;
            None
        } else {
            self.fail_current_path()
        }
    }

    #[inline(always)]
    fn handle_assert_end(&mut self, multiline: bool, input_len: usize) -> Option<VmResult> {
        let multiline = multiline || self.modifiers.multiline;
        let at_end = self.pos >= input_len || (multiline && is_line_terminator(self.input_code_unit(self.pos) as u32));
        if at_end {
            self.pc += 1;
            None
        } else {
            self.fail_current_path()
        }
    }

    #[inline(always)]
    fn handle_word_boundary_assert(&mut self, should_match_boundary: bool) -> Option<VmResult> {
        if self.at_word_boundary() == should_match_boundary {
            self.pc += 1;
            None
        } else {
            self.fail_current_path()
        }
    }

    #[inline(always)]
    fn handle_backref(&mut self, index: u32) -> Option<VmResult> {
        if self.match_backref(index) {
            self.pc += 1;
            None
        } else {
            self.fail_current_path()
        }
    }

    #[inline(always)]
    fn handle_backref_named(&mut self, name: &str) -> Option<VmResult> {
        if self.match_backref_named(name) {
            self.pc += 1;
            None
        } else {
            self.fail_current_path()
        }
    }

    #[inline(always)]
    fn handle_repeat_start(&mut self, counter_reg: u32) {
        let reg = counter_reg as usize;
        if reg < self.registers.len() {
            self.set_register(reg, 0);
        }
        self.pc += 1;
    }

    #[inline(always)]
    fn handle_repeat_check(&mut self, check: &RepeatCheck, body: u32) {
        let RepeatCheck {
            counter_reg,
            min,
            max,
            greedy,
        } = *check;
        let reg = counter_reg as usize;
        let count = self.registers[reg] as u32;

        if count < min {
            self.set_register(reg, self.registers[reg] + 1);
            self.pc = body;
        } else if max.is_some_and(|m| count >= m) {
            self.pc += 1;
        } else if greedy {
            let pos = self.pos;
            let exit_pc = self.pc + 1;
            self.push_backtrack(exit_pc, pos);
            self.set_register(reg, self.registers[reg] + 1);
            self.pc = body;
        } else {
            let pos = self.pos;
            let new_count = self.registers[reg] + 1;
            self.push_backtrack_modified(body, pos, reg, new_count);
            self.pc += 1;
        }
    }

    fn handle_look_start(&mut self, positive: bool, forward: bool, end: u32) -> Option<VmResult> {
        let saved_pos = self.pos;
        let saved_bt_len = self.backtrack_stack.len();
        let saved_trail_len = self.register_trail.len();
        let saved_modifier_trail_len = self.modifier_trail.len();
        let saved_modifiers = self.modifiers;
        let saved_bt_floor = self.bt_floor;
        let saved_backward = self.backward;

        self.bt_floor = saved_bt_len;
        self.pc += 1; // Skip to body start.
        self.backward = !forward;

        self.lookaround_depth += 1;
        let body_result = self.run();
        self.lookaround_depth -= 1;

        self.bt_floor = saved_bt_floor;
        self.backward = saved_backward;
        self.pos = saved_pos;
        self.backtrack_stack.truncate(saved_bt_len);

        if matches!(body_result, VmResult::LimitExceeded | VmResult::Interrupted) {
            return Some(body_result);
        }
        let body_matched = body_result == VmResult::Match;

        // NB: A body that matched keeps its register writes on the trail, so that backtracking past this assertion
        //     undoes them too.
        if positive {
            if body_matched {
                self.pc = end;
            } else {
                self.undo_register_writes(saved_trail_len);
                self.undo_modifier_changes(saved_modifier_trail_len);
                self.modifiers = saved_modifiers;
                return self.fail_current_path();
            }
        } else {
            self.undo_register_writes(saved_trail_len);
            self.undo_modifier_changes(saved_modifier_trail_len);
            self.modifiers = saved_modifiers;
            if body_matched {
                return self.fail_current_path();
            }
            self.pc = end;
        }

        None
    }

    #[inline(always)]
    fn handle_push_modifiers(&mut self, ignore_case: Option<bool>, multiline: Option<bool>, dot_all: Option<bool>) {
        self.modifier_stack.push(self.modifiers);
        if self.needs_undo_entries() {
            self.modifier_trail.push(ModifierUndo::Pushed);
        } else {
            self.modifier_trail.clear();
        }
        if let Some(v) = ignore_case {
            self.modifiers.ignore_case = v;
        }
        if let Some(v) = multiline {
            self.modifiers.multiline = v;
        }
        if let Some(v) = dot_all {
            self.modifiers.dot_all = v;
        }
        self.pc += 1;
    }

    #[inline(always)]
    fn handle_pop_modifiers(&mut self) {
        if let Some(prev) = self.modifier_stack.pop() {
            if self.needs_undo_entries() {
                self.modifier_trail.push(ModifierUndo::Popped(prev));
            } else {
                self.modifier_trail.clear();
            }
            self.modifiers = prev;
        }
        self.pc += 1;
    }

    fn handle_string_property_match(&mut self, strings: &[u32], property: &UnicodePropertyData) -> Option<VmResult> {
        // Try multi-codepoint strings first (longest match, atomic).
        let mut matched_len = 0usize;
        let mut offset = 0usize;
        while offset < strings.len() {
            let slen = strings[offset] as usize;
            offset += 1;
            if offset + slen > strings.len() {
                break;
            }
            // Try to match this string at current position.
            let mut ok = true;
            let mut try_pos = self.pos;
            for i in 0..slen {
                let expected = strings[offset + i];
                if self.backward {
                    if try_pos == 0 {
                        ok = false;
                        break;
                    }
                    try_pos -= 1;
                    let cu = self.input_code_unit(try_pos) as u32;
                    if self.program.unicode
                        && is_low_surrogate(cu as u16)
                        && try_pos > 0
                        && is_high_surrogate(self.input_code_unit(try_pos - 1))
                    {
                        try_pos -= 1;
                        let hi = self.input_code_unit(try_pos) as u32;
                        let cp = 0x10000 + ((hi - 0xD800) << 10) + (cu - 0xDC00);
                        if cp != expected {
                            ok = false;
                            break;
                        }
                    } else if cu != expected {
                        ok = false;
                        break;
                    }
                } else {
                    if try_pos >= self.input_len() {
                        ok = false;
                        break;
                    }
                    let cu = self.input_code_unit(try_pos) as u32;
                    if self.program.unicode
                        && is_high_surrogate(self.input_code_unit(try_pos))
                        && try_pos + 1 < self.input_len()
                        && is_low_surrogate(self.input_code_unit(try_pos + 1))
                    {
                        let lo = self.input_code_unit(try_pos + 1) as u32;
                        let cp = 0x10000 + ((cu - 0xD800) << 10) + (lo - 0xDC00);
                        if cp != expected {
                            ok = false;
                            break;
                        }
                        try_pos += 2;
                    } else {
                        if cu != expected {
                            ok = false;
                            break;
                        }
                        try_pos += 1;
                    }
                }
            }
            if ok && slen > 0 {
                // Use this match (longest first, atomic).
                matched_len = try_pos.abs_diff(self.pos);
                break;
            }
            offset += slen;
        }

        if matched_len > 0 {
            if self.backward {
                self.pos -= matched_len;
            } else {
                self.pos += matched_len;
            }
            self.pc += 1;
            return None;
        }

        // Fall back to single-codepoint property match.
        if let Some(cp) = self.current_code_point() {
            let result = match_unicode_property_resolved(
                cp,
                &property.name,
                property.value.as_deref(),
                property.resolved.as_ref(),
            );
            if result {
                self.advance_char();
                self.pc += 1;
                None
            } else {
                self.fail_current_path()
            }
        } else {
            self.fail_current_path()
        }
    }

    #[inline(always)]
    fn match_char(&mut self, target_cp: u32) -> bool {
        if let Some(input_cp) = self.current_code_point() {
            let matches = if self.modifiers.ignore_case {
                case_fold_eq(input_cp, target_cp, self.program.unicode)
            } else {
                input_cp == target_cp
            };
            if matches {
                self.advance_char();
                true
            } else {
                false
            }
        } else {
            false
        }
    }

    /// Get the current code point.
    /// In Unicode mode, decodes surrogate pairs into a single code point.
    /// In non-Unicode mode, returns individual code units.
    #[inline(always)]
    fn current_code_point(&self) -> Option<u32> {
        if self.backward {
            // Backward mode: read character to the LEFT of current position.
            if self.pos == 0 {
                return None;
            }
            // NB: A lookbehind that starts between surrogate halves has no
            // complete Unicode code point immediately to its left.
            if self.program.unicode
                && self.pos < self.input_len()
                && is_low_surrogate(self.input_code_unit(self.pos))
                && is_high_surrogate(self.input_code_unit(self.pos - 1))
            {
                return None;
            }
            let cu = self.input_code_unit(self.pos - 1) as u32;
            // In Unicode mode, check for surrogate pair (low surrogate preceded by high).
            if self.program.unicode
                && is_low_surrogate(cu as u16)
                && self.pos >= 2
                && is_high_surrogate(self.input_code_unit(self.pos - 2))
            {
                let hi = self.input_code_unit(self.pos - 2) as u32;
                let lo = cu;
                Some(0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00))
            } else {
                Some(cu)
            }
        } else {
            if self.pos >= self.input_len() {
                return None;
            }
            let cu = self.input_code_unit(self.pos) as u32;
            // Only decode surrogate pairs in Unicode mode.
            if self.program.unicode
                && is_high_surrogate(cu as u16)
                && self.pos + 1 < self.input_len()
                && is_low_surrogate(self.input_code_unit(self.pos + 1))
            {
                let hi = cu;
                let lo = self.input_code_unit(self.pos + 1) as u32;
                Some(0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00))
            } else if self.program.unicode
                && is_low_surrogate(cu as u16)
                && self.pos > 0
                && is_high_surrogate(self.input_code_unit(self.pos - 1))
            {
                None
            } else {
                Some(cu)
            }
        }
    }

    /// Advance past the current character.
    /// In Unicode mode, advances past surrogate pairs (2 code units).
    /// In non-Unicode mode, advances by 1 code unit.
    #[inline(always)]
    fn advance_char(&mut self) {
        if self.backward {
            // Backward mode: move position LEFT.
            if self.pos > 0 {
                self.pos -= 1;
                if self.program.unicode
                    && self.pos > 0
                    && is_low_surrogate(self.input_code_unit(self.pos))
                    && is_high_surrogate(self.input_code_unit(self.pos - 1))
                {
                    self.pos -= 1;
                }
            }
        } else if self.pos < self.input_len() {
            let cu = self.input_code_unit(self.pos);
            self.pos += 1;
            if self.program.unicode
                && is_high_surrogate(cu)
                && self.pos < self.input_len()
                && is_low_surrogate(self.input_code_unit(self.pos))
            {
                self.pos += 1;
            }
        }
    }

    /// Whether the path at `pc` starts with matches of single code units, outside of ignore-case and Unicode mode, one
    /// of which fails on the input from `pos` on. Saves and clears of registers in between change nothing a failure
    /// would not undo.
    #[inline(always)]
    fn fails_at_first_code_unit(program: &Program, mut pc: u32, input: I, mut pos: usize) -> bool {
        const MAX_CODE_UNITS_CHECKED: usize = 4;
        let mut checked = 0;
        while checked < MAX_CODE_UNITS_CHECKED {
            let code_unit = (pos < input.len()).then(|| u32::from(input.code_unit(pos)));
            let matches = match program.instructions.get(pc as usize) {
                Some(Instruction::Char(character)) => code_unit == Some(*character),
                Some(Instruction::Literal {
                    first,
                    rest_start,
                    rest_len,
                    ignore_case: false,
                }) => {
                    if code_unit != Some(u32::from(*first)) {
                        return true;
                    }
                    let rest = program.literal_rest(*rest_start, *rest_len);
                    let budget = MAX_CODE_UNITS_CHECKED - checked - 1;
                    for (offset, &expected) in rest.iter().take(budget).enumerate() {
                        let position = pos + 1 + offset;
                        if position >= input.len() || input.code_unit(position) != expected {
                            return true;
                        }
                    }
                    if rest.len() >= budget {
                        return false;
                    }
                    pc += 1;
                    pos += 1 + rest.len();
                    checked += 1 + rest.len();
                    continue;
                }
                Some(Instruction::CharClass { class, negated }) => {
                    let ranges = program.class(*class);
                    code_unit.is_some_and(|code_unit| ranges.contains(code_unit) != *negated)
                }
                Some(Instruction::Save(_) | Instruction::ClearRegister(_)) => {
                    pc += 1;
                    continue;
                }
                _ => return false,
            };
            if !matches {
                return true;
            }
            pc += 1;
            pos += 1;
            checked += 1;
        }
        false
    }

    /// Push a backtrack state that restores the current registers.
    #[inline(always)]
    fn push_backtrack(&mut self, pc: u32, pos: usize) {
        self.backtrack_stack.push(SavedState::Normal {
            pc,
            pos,
            trail_len: self.register_trail.len(),
            set_register: u32::MAX,
            set_register_value: 0,
            modifiers: self.modifiers,
            modifier_trail_len: self.modifier_trail.len(),
        });
    }

    /// Push a backtrack state that restores the current registers, except that register `mod_index` is set to
    /// `mod_value`.
    #[inline(always)]
    fn push_backtrack_modified(&mut self, pc: u32, pos: usize, mod_index: usize, mod_value: i32) {
        self.backtrack_stack.push(SavedState::Normal {
            pc,
            pos,
            trail_len: self.register_trail.len(),
            set_register: mod_index as u32,
            set_register_value: mod_value,
            modifiers: self.modifiers,
            modifier_trail_len: self.modifier_trail.len(),
        });
    }

    /// Push a greedy loop backtrack state.
    #[inline(always)]
    fn push_greedy_backtrack(&mut self, pc: u32, start_pos: usize, current_pos: usize, min: u32) {
        self.backtrack_stack.push(SavedState::Greedy {
            pc,
            start_pos,
            current_pos,
            trail_len: self.register_trail.len(),
            min,
            backward: self.backward,
            modifiers: self.modifiers,
            modifier_trail_len: self.modifier_trail.len(),
        });
    }

    /// Push a lazy loop backtrack state.
    #[inline(always)]
    fn push_lazy_backtrack(&mut self, pc: u32, pos: usize, max: Option<u32>, consumed: u32) {
        self.backtrack_stack.push(SavedState::Lazy {
            pc,
            pos,
            trail_len: self.register_trail.len(),
            max,
            consumed,
            modifiers: self.modifiers,
            modifier_trail_len: self.modifier_trail.len(),
        });
    }

    /// Undo the changes to the modifier stack recorded after the trail had `trail_len` entries, most recent first.
    fn undo_modifier_changes(&mut self, trail_len: usize) {
        while self.modifier_trail.len() > trail_len {
            match self.modifier_trail.pop() {
                Some(ModifierUndo::Pushed) => {
                    self.modifier_stack.pop();
                }
                Some(ModifierUndo::Popped(modifiers)) => self.modifier_stack.push(modifiers),
                None => break,
            }
        }
    }

    #[inline(always)]
    fn needs_undo_entries(&self) -> bool {
        !self.backtrack_stack.is_empty() || self.lookaround_depth != 0
    }

    /// Write a register, recording its old value when a saved state may need it.
    #[inline(always)]
    fn set_register(&mut self, register: usize, value: i32) {
        let old_value = self.registers[register];
        if old_value == value {
            return;
        }
        if self.needs_undo_entries() {
            self.register_trail.push(RegisterUndo {
                register: register as u32,
                value: old_value,
            });
        } else {
            self.register_trail.clear();
        }
        self.registers[register] = value;
    }

    /// Undo the register writes recorded after the trail had `trail_len` entries, most recent first.
    #[inline(always)]
    fn undo_register_writes(&mut self, trail_len: usize) {
        for undo in self.register_trail.drain(trail_len..).rev() {
            self.registers[undo.register as usize] = undo.value;
        }
    }

    fn count_available_same_matcher_chars(
        &self,
        mut pos: usize,
        matcher: &SimpleMatch,
        max: u32,
        backward: bool,
    ) -> u32 {
        let mut count = 0;

        while count < max {
            let cp = if backward {
                let next_pos = self.retreat_one_char(pos);
                if next_pos == pos {
                    break;
                }
                pos = next_pos;
                decode_code_point(self.program.unicode, self.input, pos)
            } else {
                if pos >= self.input_len() {
                    break;
                }
                let cp = decode_code_point(self.program.unicode, self.input, pos);
                pos = self.advance_one_char(pos);
                cp
            };

            if !self.match_simple(cp, matcher) {
                break;
            }

            count += 1;
        }

        count
    }

    fn same_matcher_loop_suffix_deficit(&self, pc: usize, current_pos: usize, backward: bool) -> Option<u32> {
        let SimpleLoop {
            matcher,
            same_matcher_suffix_min,
            ..
        } = match self.program.instructions.get(pc) {
            Some(Instruction::GreedyLoop {
                index,
                same_matcher_suffix: true,
            }) => self.program.simple_loop(*index),
            _ => return None,
        };

        let suffix_min = (*same_matcher_suffix_min)?;
        let available = self.count_available_same_matcher_chars(current_pos, matcher, suffix_min, backward);
        let deficit = suffix_min.saturating_sub(available);
        (deficit > 0).then_some(deficit)
    }

    fn retreat_n_chars(&self, mut pos: usize, count: u32) -> Option<usize> {
        if !self.program.unicode {
            return pos.checked_sub(count as usize);
        }
        for _ in 0..count {
            let next = self.retreat_one_char(pos);
            if next == pos {
                return None;
            }
            pos = next;
        }
        Some(pos)
    }

    fn advance_n_chars(&self, mut pos: usize, count: u32) -> Option<usize> {
        if !self.program.unicode {
            return pos.checked_add(count as usize);
        }
        for _ in 0..count {
            let next = self.advance_one_char(pos);
            if next == pos {
                return None;
            }
            pos = next;
        }
        Some(pos)
    }

    fn backtrack(&mut self) -> bool {
        if self.backtrack_stack.len() <= self.bt_floor {
            return false;
        }
        if let Some(state) = self.backtrack_stack.pop() {
            match state {
                SavedState::Normal {
                    pc,
                    pos,
                    trail_len,
                    set_register,
                    set_register_value,
                    modifiers,
                    modifier_trail_len,
                } => {
                    self.pc = pc;
                    self.pos = pos;
                    self.undo_register_writes(trail_len);
                    if set_register != u32::MAX {
                        self.set_register(set_register as usize, set_register_value);
                    }
                    self.modifiers = modifiers;
                    self.undo_modifier_changes(modifier_trail_len);
                }
                SavedState::Greedy {
                    pc,
                    start_pos,
                    current_pos,
                    trail_len,
                    min,
                    backward,
                    modifiers,
                    modifier_trail_len,
                } => {
                    self.undo_register_writes(trail_len);
                    self.modifiers = modifiers;
                    self.undo_modifier_changes(modifier_trail_len);

                    let same_matcher_loop_suffix_deficit =
                        self.same_matcher_loop_suffix_deficit(pc as usize, current_pos, backward);

                    if backward {
                        // Backward mode (lookbehind): the greedy loop consumed
                        // leftward from start_pos to current_pos.
                        // start_pos >= current_pos. Backtracking means giving
                        // back characters by moving current_pos to the RIGHT
                        // (toward start_pos). The limit is that we must keep
                        // at least `min` characters consumed, so max_pos is
                        // start_pos retreated left by `min` characters.
                        let max_pos = if self.program.unicode {
                            let mut p = start_pos;
                            for _ in 0..min {
                                p = self.retreat_one_char(p);
                            }
                            p
                        } else {
                            start_pos - min as usize
                        };

                        let next_inst = self.program.instructions.get(pc as usize + 1);
                        let new_pos = if let Some(suffix_deficit) = same_matcher_loop_suffix_deficit {
                            let Some(pos) = self.advance_n_chars(current_pos, suffix_deficit) else {
                                return self.backtrack();
                            };
                            if pos > max_pos {
                                return self.backtrack();
                            }
                            pos
                        } else {
                            match next_inst {
                                Some(Instruction::Char(target)) if !self.modifiers.ignore_case && *target <= 0xFFFF => {
                                    let target = *target as u16;
                                    // In backward mode the next Char reads the code
                                    // point immediately to the left of the current
                                    // position, so scan candidate boundaries and
                                    // check the code unit before each boundary.
                                    let mut scan_pos = self.advance_one_char(current_pos);
                                    loop {
                                        if scan_pos > max_pos {
                                            return self.backtrack();
                                        }
                                        if scan_pos > 0 && self.input_code_unit(scan_pos - 1) == target {
                                            break scan_pos;
                                        }
                                        let next_scan_pos = self.advance_one_char(scan_pos);
                                        if next_scan_pos == scan_pos {
                                            return self.backtrack();
                                        }
                                        scan_pos = next_scan_pos;
                                    }
                                }
                                Some(Instruction::Char(target)) if !self.modifiers.ignore_case && *target > 0xFFFF => {
                                    let hi = ((*target - 0x10000) >> 10) as u16 + 0xD800;
                                    let lo = ((*target - 0x10000) & 0x3FF) as u16 + 0xDC00;
                                    let mut scan_pos = self.advance_one_char(current_pos);
                                    loop {
                                        if scan_pos > max_pos {
                                            return self.backtrack();
                                        }
                                        if scan_pos >= 2
                                            && self.input_code_unit(scan_pos - 2) == hi
                                            && self.input_code_unit(scan_pos - 1) == lo
                                        {
                                            break scan_pos;
                                        }
                                        let next_scan_pos = self.advance_one_char(scan_pos);
                                        if next_scan_pos == scan_pos {
                                            return self.backtrack();
                                        }
                                        scan_pos = next_scan_pos;
                                    }
                                }
                                _ => {
                                    // Give back one character: advance rightward.
                                    let advanced = self.advance_one_char(current_pos);
                                    if advanced > max_pos {
                                        return self.backtrack();
                                    }
                                    advanced
                                }
                            }
                        };

                        // Push updated state if we can still give back more.
                        if new_pos < max_pos {
                            let trail_len = self.register_trail.len();
                            self.backtrack_stack.push(SavedState::Greedy {
                                pc,
                                start_pos,
                                current_pos: new_pos,
                                trail_len,
                                min,
                                backward,
                                modifiers,
                                modifier_trail_len,
                            });
                        }

                        self.pos = new_pos;
                        self.pc = pc + 1;
                    } else {
                        // Forward mode: the greedy loop consumed rightward from
                        // start_pos to current_pos. Backtracking means giving
                        // back characters by moving current_pos LEFT.

                        // Compute minimum position by advancing `min` characters
                        // from start_pos. In Unicode mode supplementary characters
                        // occupy 2 code units, so we cannot simply add `min`.
                        let min_pos = if self.program.unicode {
                            let mut p = start_pos;
                            for _ in 0..min {
                                p = self.advance_one_char(p);
                            }
                            p
                        } else {
                            start_pos + min as usize
                        };

                        // Optimization: peek at the next instruction. If it's a
                        // Char, scan backward for that char to skip positions
                        // that can't match.
                        let next_inst = self.program.instructions.get(pc as usize + 1);
                        let new_pos = if let Some(suffix_deficit) = same_matcher_loop_suffix_deficit {
                            let Some(pos) = self.retreat_n_chars(current_pos, suffix_deficit) else {
                                return self.backtrack();
                            };
                            if pos < min_pos {
                                return self.backtrack();
                            }
                            pos
                        } else {
                            match (next_inst, self.program.leading_code_unit(next_inst)) {
                                (_, Some(target)) if !self.modifiers.ignore_case => {
                                    // BMP char: scan code units directly.
                                    let mut scan_pos = if current_pos > 0 { current_pos - 1 } else { 0 };
                                    loop {
                                        if scan_pos < min_pos {
                                            return self.backtrack();
                                        }
                                        if self.input_code_unit(scan_pos) == target {
                                            break scan_pos;
                                        }
                                        if scan_pos == 0 {
                                            return self.backtrack();
                                        }
                                        scan_pos -= 1;
                                    }
                                }
                                (Some(Instruction::Char(target)), _)
                                    if !self.modifiers.ignore_case && *target > 0xFFFF =>
                                {
                                    // Supplementary char: scan for the surrogate pair.
                                    let hi = ((*target - 0x10000) >> 10) as u16 + 0xD800;
                                    let lo = ((*target - 0x10000) & 0x3FF) as u16 + 0xDC00;
                                    let mut scan_pos = if current_pos > 1 { current_pos - 2 } else { 0 };
                                    loop {
                                        if scan_pos < min_pos {
                                            return self.backtrack();
                                        }
                                        if scan_pos + 1 < self.input_len()
                                            && self.input_code_unit(scan_pos) == hi
                                            && self.input_code_unit(scan_pos + 1) == lo
                                        {
                                            break scan_pos;
                                        }
                                        if scan_pos == 0 {
                                            return self.backtrack();
                                        }
                                        scan_pos -= 1;
                                    }
                                }
                                _ => {
                                    // Default: retreat one character.
                                    let retreated = self.retreat_one_char(current_pos);
                                    if retreated < min_pos {
                                        return self.backtrack();
                                    }
                                    retreated
                                }
                            }
                        };

                        // Push updated greedy state for further backtracking.
                        if new_pos > min_pos {
                            let trail_len = self.register_trail.len();
                            self.backtrack_stack.push(SavedState::Greedy {
                                pc,
                                start_pos,
                                current_pos: new_pos,
                                trail_len,
                                min,
                                backward,
                                modifiers,
                                modifier_trail_len,
                            });
                        }

                        self.pos = new_pos;
                        self.pc = pc + 1;
                    }
                }
                SavedState::Lazy {
                    pc,
                    pos,
                    trail_len,
                    max,
                    consumed,
                    modifiers,
                    modifier_trail_len,
                } => {
                    self.undo_register_writes(trail_len);
                    self.modifiers = modifiers;
                    self.undo_modifier_changes(modifier_trail_len);

                    // Check if we can consume one more.
                    if max.is_some_and(|m| consumed >= m) {
                        // At max — can't consume more.
                        return self.backtrack();
                    }

                    // Try to consume one more character.
                    self.pos = pos;
                    if let Some(cp) = self.current_code_point() {
                        let program = self.program;
                        let matcher = match &program.instructions[pc as usize] {
                            Instruction::LazyLoop(index) => &program.simple_loop(*index).matcher,
                            _ => unreachable!(),
                        };
                        if self.match_simple(cp, matcher) {
                            self.advance_char();
                            let new_pos = self.pos;

                            // Push another lazy state for further backtracking.
                            self.push_lazy_backtrack(pc, new_pos, max, consumed + 1);

                            self.pc = pc + 1; // Continue to instruction after the loop.
                        } else {
                            // Can't match — continue backtracking.
                            return self.backtrack();
                        }
                    } else {
                        return self.backtrack();
                    }
                }
            }
            true
        } else {
            false
        }
    }

    /// Check if a code point matches a SimpleMatch.
    #[inline(always)]
    fn match_simple(&self, cp: u32, matcher: &SimpleMatch) -> bool {
        match matcher {
            SimpleMatch::AnyChar { dot_all } => {
                let dot_all = *dot_all || self.modifiers.dot_all;
                dot_all || !is_line_terminator(cp)
            }
            SimpleMatch::Char(c) => {
                if self.modifiers.ignore_case {
                    case_fold_eq(cp, *c, self.program.unicode)
                } else {
                    cp == *c
                }
            }
            SimpleMatch::CharNoCase(lo, _hi) => case_fold_eq(cp, *lo, self.program.unicode),
            SimpleMatch::CharClass { ranges, negated } => {
                let in_class = match_char_class(
                    cp,
                    ranges,
                    self.modifiers.ignore_case,
                    self.program.unicode,
                    self.program.unicode_sets,
                );
                in_class != *negated
            }
            SimpleMatch::BuiltinClass(class) => {
                match_builtin_class(cp, *class, self.modifiers.ignore_case && self.program.unicode)
            }
            SimpleMatch::UnicodeProperty(data) => {
                if self.modifiers.ignore_case && self.program.unicode {
                    if data.negated && !self.program.unicode_sets {
                        !match_unicode_property_all_case_equivalents(cp, &data.name, data.value.as_deref())
                    } else {
                        let matched = match_unicode_property_case_insensitive(cp, &data.name, data.value.as_deref());
                        if data.negated { !matched } else { matched }
                    }
                } else {
                    let matched =
                        match_unicode_property_resolved(cp, &data.name, data.value.as_deref(), data.resolved.as_ref());
                    matched != data.negated
                }
            }
            SimpleMatch::Union(lhs, rhs) => self.match_simple(cp, lhs) || self.match_simple(cp, rhs),
        }
    }

    /// Move position back by one character (handling surrogate pairs in unicode mode).
    #[inline(always)]
    fn retreat_one_char(&self, pos: usize) -> usize {
        if pos == 0 {
            return 0;
        }
        if self.program.unicode
            && pos >= 2
            && is_low_surrogate(self.input_code_unit(pos - 1))
            && is_high_surrogate(self.input_code_unit(pos - 2))
        {
            pos - 2
        } else {
            pos - 1
        }
    }

    /// Move position forward by one character (handling surrogate pairs in unicode mode).
    #[inline(always)]
    fn advance_one_char(&self, pos: usize) -> usize {
        if pos >= self.input_len() {
            return pos;
        }
        let mut p = pos + 1;
        if self.program.unicode
            && p < self.input_len()
            && is_low_surrogate(self.input_code_unit(p))
            && p >= 1
            && is_high_surrogate(self.input_code_unit(p - 1))
        {
            p += 1;
        }
        p
    }

    /// Fast greedy consume loop for non-unicode, non-backward mode.
    /// Returns the number of characters consumed.
    #[inline(always)]
    fn greedy_consume_fast(
        input: I,
        pos: &mut usize,
        matcher: &SimpleMatch,
        modifiers: &ActiveModifiers,
        max: Option<u32>,
    ) -> u32 {
        let mut count: u32 = 0;
        let len = input.len();
        let limit = max.unwrap_or(u32::MAX);

        match matcher {
            SimpleMatch::AnyChar { dot_all } => {
                let dot_all = *dot_all || modifiers.dot_all;
                if dot_all {
                    // Match everything: just advance to end (or limit).
                    let advance = std::cmp::min(len - *pos, limit as usize);
                    *pos += advance;
                    count = advance as u32;
                } else {
                    // Match everything except line terminators.
                    while *pos < len && count < limit {
                        if is_line_terminator(input.code_unit(*pos) as u32) {
                            break;
                        }
                        *pos += 1;
                        count += 1;
                    }
                }
            }
            SimpleMatch::Char(c) => {
                let c = *c as u16;
                if modifiers.ignore_case {
                    while *pos < len && count < limit {
                        if !case_fold_eq(input.code_unit(*pos) as u32, c as u32, false) {
                            break;
                        }
                        *pos += 1;
                        count += 1;
                    }
                } else {
                    while *pos < len && count < limit {
                        if input.code_unit(*pos) != c {
                            break;
                        }
                        *pos += 1;
                        count += 1;
                    }
                }
            }
            SimpleMatch::CharNoCase(lo, _hi) => {
                while *pos < len && count < limit {
                    if !case_fold_eq(input.code_unit(*pos) as u32, *lo, false) {
                        break;
                    }
                    *pos += 1;
                    count += 1;
                }
            }
            SimpleMatch::CharClass { ranges, negated } => {
                if modifiers.ignore_case {
                    while *pos < len && count < limit {
                        let in_class = match_char_class(input.code_unit(*pos) as u32, ranges, true, false, false);
                        if in_class == *negated {
                            break;
                        }
                        *pos += 1;
                        count += 1;
                    }
                } else {
                    while *pos < len && count < limit {
                        let in_class = ranges.contains(input.code_unit(*pos) as u32);
                        if in_class == *negated {
                            break;
                        }
                        *pos += 1;
                        count += 1;
                    }
                }
            }
            SimpleMatch::BuiltinClass(class) => {
                while *pos < len && count < limit {
                    if !match_builtin_class(input.code_unit(*pos) as u32, *class, false) {
                        break;
                    }
                    *pos += 1;
                    count += 1;
                }
            }
            SimpleMatch::UnicodeProperty(data) => {
                while *pos < len && count < limit {
                    let cp = input.code_unit(*pos) as u32;
                    let matched =
                        match_unicode_property_resolved(cp, &data.name, data.value.as_deref(), data.resolved.as_ref());
                    if matched == data.negated {
                        break;
                    }
                    *pos += 1;
                    count += 1;
                }
            }
            SimpleMatch::Union(lhs, rhs) => {
                while *pos < len && count < limit {
                    let cp = input.code_unit(*pos) as u32;
                    if !match_simple_with_modifiers(lhs, cp, modifiers)
                        && !match_simple_with_modifiers(rhs, cp, modifiers)
                    {
                        break;
                    }
                    *pos += 1;
                    count += 1;
                }
            }
        }
        count
    }

    /// Check the current input position against the ECMA-262 word-boundary
    /// assertion definition.
    /// - <https://tc39.es/ecma262/#sec-compileassertion>
    /// - <https://tc39.es/ecma262/#sec-wordcharacters>
    fn at_word_boundary(&self) -> bool {
        let uic = self.modifiers.ignore_case && self.program.unicode;
        let before = if self.pos > 0 {
            is_word_char_unicode(self.input_code_unit(self.pos - 1) as u32, uic)
        } else {
            false
        };
        let after = if self.pos < self.input_len() {
            is_word_char_unicode(self.input_code_unit(self.pos) as u32, uic)
        } else {
            false
        };
        before != after
    }

    /// Implement `BackreferenceMatcher` for a numbered capture.
    /// <https://tc39.es/ecma262/#sec-backreference-matcher>
    fn match_backref(&mut self, index: u32) -> bool {
        let start = self.registers.get(index as usize * 2).copied().unwrap_or(-1);
        let end = self.registers.get(index as usize * 2 + 1).copied().unwrap_or(-1);
        if start < 0 || end < 0 {
            // Unmatched group — backreference succeeds matching empty string (ECMA-262).
            return true;
        }
        let start = start as usize;
        let end = end as usize;

        if self.program.unicode {
            // Unicode mode: compare code points, not code units.
            return self.match_backref_unicode(start, end);
        }

        let len = end - start;
        if self.backward {
            if self.pos < len {
                return false;
            }
            if self.modifiers.ignore_case {
                for offset in 0..len {
                    if !case_fold_eq(
                        self.input_code_unit(start + offset) as u32,
                        self.input_code_unit(self.pos - len + offset) as u32,
                        false,
                    ) {
                        return false;
                    }
                }
            } else if !self.input.ranges_equal(start, self.pos - len, len) {
                return false;
            }
            self.pos -= len;
        } else {
            if self.pos + len > self.input_len() {
                return false;
            }
            if self.modifiers.ignore_case {
                for offset in 0..len {
                    if !case_fold_eq(
                        self.input_code_unit(start + offset) as u32,
                        self.input_code_unit(self.pos + offset) as u32,
                        false,
                    ) {
                        return false;
                    }
                }
            } else if !self.input.ranges_equal(start, self.pos, len) {
                return false;
            }
            self.pos += len;
        }
        true
    }

    /// Unicode-mode backreference: compare code points instead of raw code
    /// units, matching `BackreferenceMatcher`'s Unicode-aware behavior.
    /// <https://tc39.es/ecma262/#sec-backreference-matcher>
    fn match_backref_unicode(&mut self, cap_start: usize, cap_end: usize) -> bool {
        let mut cap_pos = cap_start;
        let mut inp_pos = self.pos;

        if self.backward {
            // Count code points in captured text.
            let mut cp_count = 0;
            let mut p = cap_start;
            while p < cap_end {
                p += code_point_len(true, self.input, p);
                cp_count += 1;
            }
            // Walk backwards by code points first, then compare forward from
            // that candidate start so surrogate pairs are decoded the same way
            // in both the capture and the input window.
            let mut check_pos = self.pos;
            for _ in 0..cp_count {
                if check_pos == 0 {
                    return false;
                }
                check_pos -= 1;
                if check_pos > 0
                    && is_low_surrogate(self.input_code_unit(check_pos))
                    && is_high_surrogate(self.input_code_unit(check_pos - 1))
                {
                    check_pos -= 1;
                }
            }
            // Compare forward from check_pos against captured text.
            let mut a = cap_start;
            let mut b = check_pos;
            while a < cap_end {
                let cp_a = decode_code_point(true, self.input, a);
                if b >= self.pos {
                    return false;
                }
                let cp_b = decode_code_point(true, self.input, b);
                if self.modifiers.ignore_case {
                    if !case_fold_eq(cp_a, cp_b, true) {
                        return false;
                    }
                } else if cp_a != cp_b {
                    return false;
                }
                a += code_point_len(true, self.input, a);
                b += code_point_len(true, self.input, b);
            }
            self.pos = check_pos;
        } else {
            while cap_pos < cap_end {
                if inp_pos >= self.input_len() {
                    return false;
                }
                let cp_cap = decode_code_point(true, self.input, cap_pos);
                let cp_inp = decode_code_point(true, self.input, inp_pos);
                if self.modifiers.ignore_case {
                    if !case_fold_eq(cp_cap, cp_inp, true) {
                        return false;
                    }
                } else if cp_cap != cp_inp {
                    return false;
                }
                cap_pos += code_point_len(true, self.input, cap_pos);
                inp_pos += code_point_len(true, self.input, inp_pos);
            }
            self.pos = inp_pos;
        }
        true
    }

    /// Match a named backreference, handling duplicate named groups correctly.
    ///
    /// Per ECMA-262, when there are duplicate named capture groups (allowed in
    /// different alternatives), `\k<name>` should match the capture from the
    /// group that actually participated in the match. If none of the groups
    /// with this name participated, the backreference matches the empty string.
    /// <https://tc39.es/ecma262/#sec-backreference-matcher>
    fn match_backref_named(&mut self, name: &str) -> bool {
        // First, find a group with this name that actually captured something.
        let mut captured_index = None;
        let mut any_group_exists = false;
        for ng in &self.program.named_groups {
            if ng.name == name {
                any_group_exists = true;
                let start = self.registers.get(ng.index as usize * 2).copied().unwrap_or(-1);
                let end = self.registers.get(ng.index as usize * 2 + 1).copied().unwrap_or(-1);
                if start >= 0 && end >= 0 {
                    captured_index = Some(ng.index);
                    break;
                }
            }
        }
        if !any_group_exists {
            // No group with this name exists at all — match empty string.
            return true;
        }
        match captured_index {
            Some(index) => self.match_backref(index),
            // All groups with this name are unmatched — match empty string.
            None => true,
        }
    }
}

// -------------------------------------------------------------------
// Helper functions
// -------------------------------------------------------------------

pub(crate) fn is_high_surrogate(cu: u16) -> bool {
    (0xD800..=0xDBFF).contains(&cu)
}

pub(crate) fn is_low_surrogate(cu: u16) -> bool {
    (0xDC00..=0xDFFF).contains(&cu)
}

#[inline(always)]
pub(crate) fn is_line_terminator(cp: u32) -> bool {
    matches!(cp, 0x000A | 0x000D | 0x2028 | 0x2029)
}

/// Fast path for `Canonicalize`.
///
/// In Unicode mode the ASCII shortcut matches simple case folding; in legacy
/// mode it matches the spec's older uppercasing-based canonicalization.
/// <https://tc39.es/ecma262/#sec-runtime-semantics-canonicalize-ch>
#[inline(always)]
fn case_fold(cp: u32, unicode_mode: bool) -> u32 {
    if cp < 128 {
        if unicode_mode {
            // Unicode mode: simple case folding maps uppercase to lowercase.
            if cp >= b'A' as u32 && cp <= b'Z' as u32 {
                return cp + 32;
            }
        } else {
            // Non-unicode mode: Canonicalize uses toUppercase (ECMA-262 22.2.2.7.3).
            if cp >= b'a' as u32 && cp <= b'z' as u32 {
                return cp - 32;
            }
        }
        return cp;
    }
    // Non-ASCII: call FFI which handles both modes correctly.
    libunicode_rust::character_types::simple_case_fold(cp, unicode_mode)
}

/// Whether the input from `pos` on starts with `first` and then the code units of `rest`, compared as `Char`
/// instructions compare each of them. Most attempts fail at the first code unit, so the rest is only fetched after it.
/// On a mismatch, the error is how many code units of `rest` were compared, the failed one included, as that many more
/// `Char` instructions ran. The input ending counts as a failed compare.
#[inline(always)]
fn literal_matches_at<'a, I: Input>(
    input: I,
    pos: usize,
    first: u16,
    ignore_case: bool,
    unicode_mode: bool,
    rest: impl FnOnce() -> &'a [u16],
) -> Result<(), usize> {
    let code_units_match = |actual: u16, expected: u16| {
        actual == expected || (ignore_case && case_fold_eq(u32::from(actual), u32::from(expected), unicode_mode))
    };
    if pos >= input.len() || !code_units_match(input.code_unit(pos), first) {
        return Err(0);
    }
    let rest = rest();
    let comparable = rest.len().min(input.len() - pos - 1);
    for (offset, &expected) in rest[..comparable].iter().enumerate() {
        if !code_units_match(input.code_unit(pos + 1 + offset), expected) {
            return Err(offset + 1);
        }
    }
    if comparable < rest.len() {
        return Err(comparable + 1);
    }
    Ok(())
}

/// Compare two code points for case-insensitive equality.
#[inline(always)]
pub(crate) fn case_fold_eq(a: u32, b: u32, unicode_mode: bool) -> bool {
    if a == b {
        return true;
    }
    case_fold(a, unicode_mode) == case_fold(b, unicode_mode)
}

#[inline(always)]
fn is_word_char(cp: u32) -> bool {
    matches!(cp, 0x30..=0x39 | 0x41..=0x5A | 0x61..=0x7A | 0x5F)
}

/// Check if a code point is a word character using the `WordCharacters`
/// definition, including the Unicode ignore-case extension when requested.
/// <https://tc39.es/ecma262/#sec-wordcharacters>
#[inline(always)]
fn is_word_char_unicode(cp: u32, unicode_ignore_case: bool) -> bool {
    if is_word_char(cp) {
        return true;
    }
    if unicode_ignore_case && is_word_char(case_fold(cp, true)) {
        return true;
    }
    false
}

#[inline(always)]
fn is_digit(cp: u32) -> bool {
    (0x30..=0x39).contains(&cp)
}

#[inline(always)]
fn is_whitespace(cp: u32) -> bool {
    matches!(
        cp,
        0x0009 | 0x000A | 0x000B | 0x000C | 0x000D | 0x0020 | 0x00A0 | 0x1680 | 0x2000
            ..=0x200A | 0x2028 | 0x2029 | 0x202F | 0x205F | 0x3000 | 0xFEFF
    )
}

/// Check if a code point falls within any of the given ranges.
#[inline(always)]
pub(crate) fn char_in_ranges(cp: u32, ranges: &[CharRange]) -> bool {
    if ranges.len() <= 8 {
        ranges.iter().any(|r| cp >= r.start && cp <= r.end)
    } else {
        ranges
            .binary_search_by(|r| {
                if cp < r.start {
                    std::cmp::Ordering::Greater
                } else if cp > r.end {
                    std::cmp::Ordering::Less
                } else {
                    std::cmp::Ordering::Equal
                }
            })
            .is_ok()
    }
}

/// Whether the ASCII code point `cp` matches the character class `ranges` ignoring case, which is whether one of the
/// characters that canonicalize like `cp` is in the class.
// OPTIMIZATION: Those characters are `cp` itself, the other case of a letter, and in unicode mode U+212A KELVIN SIGN
// (folds to k) and U+017F LATIN SMALL LETTER LONG S (folds to s). Checking them directly spares building an ICU case
// closure per range for every character that misses the class.
#[inline(always)]
fn ascii_matches_char_class_ignoring_case(cp: u32, ranges: &CharRanges, unicode_mode: bool) -> bool {
    if ranges.contains(cp) {
        return true;
    }
    let lowercase = cp | 0x20;
    if !(b'a' as u32..=b'z' as u32).contains(&lowercase) {
        return false;
    }
    if ranges.contains(cp ^ 0x20) {
        return true;
    }
    unicode_mode
        && ((lowercase == b'k' as u32 && ranges.contains(0x212A))
            || (lowercase == b's' as u32 && ranges.contains(0x017F)))
}

/// Check if a code point is in a character class.
///
/// This is the VM-level realization of `CharacterSetMatcher`, including the
/// `MaybeSimpleCaseFolding` rules for ignore-case matching.
/// - <https://tc39.es/ecma262/#sec-runtime-semantics-charactersetmatcher-abstract-operation>
/// - <https://tc39.es/ecma262/#sec-maybesimplecasefolding>
#[inline(always)]
pub(crate) fn match_char_class(
    cp: u32,
    ranges: &CharRanges,
    ignore_case: bool,
    unicode_mode: bool,
    unicode_sets: bool,
) -> bool {
    if ignore_case && unicode_sets {
        // v-flag case-insensitive: check full case closure.
        // Get all case-equivalent code points and check if any falls in the ranges.
        let mut closure_buf = [0u32; 16];
        let count = libunicode_rust::character_types::get_case_closure(cp, &mut closure_buf);
        for item in closure_buf.iter().take(count) {
            let equiv = *item;
            if char_in_ranges(equiv, ranges) {
                return true;
            }
        }
        false
    } else if ignore_case {
        if cp < 0x80 {
            return ascii_matches_char_class_ignoring_case(cp, ranges, unicode_mode);
        }
        // Per ECMA-262, the character set is built from un-folded range
        // endpoints, then Canonicalize is applied to each member for
        // comparison. We must not fold the range endpoints because case
        // folding is not order-preserving.
        if ranges.contains(cp) {
            return true;
        }
        let folded = case_fold(cp, unicode_mode);
        if folded != cp && ranges.contains(folded) {
            return true;
        }
        // Canonicalize is many-to-one, so we must also check the inverse:
        // other characters that share the same canonical form as cp.
        // Always use the ICU-based range matcher which correctly handles
        // case folding outside of the ranges (e.g. U+00DF ß matches
        // [\u{1E9E}] in unicode mode, since U+1E9E folds to ß).
        ranges.iter().any(|r| {
            libunicode_rust::character_types::code_point_matches_range_ignoring_case(cp, r.start, r.end, unicode_mode)
        })
    } else {
        ranges.contains(cp)
    }
}

#[inline(always)]
pub(crate) fn match_builtin_class(cp: u32, class: BuiltinCharacterClass, unicode_ignore_case: bool) -> bool {
    match class {
        BuiltinCharacterClass::Digit => is_digit(cp),
        BuiltinCharacterClass::NonDigit => !is_digit(cp),
        BuiltinCharacterClass::Word => is_word_char_unicode(cp, unicode_ignore_case),
        BuiltinCharacterClass::NonWord => !is_word_char_unicode(cp, unicode_ignore_case),
        BuiltinCharacterClass::Whitespace => is_whitespace(cp),
        BuiltinCharacterClass::NonWhitespace => !is_whitespace(cp),
    }
}

/// Match a Unicode property considering case closure for ignore-case matching.
/// <https://tc39.es/ecma262/#sec-maybesimplecasefolding>
pub(crate) fn match_unicode_property_case_insensitive(cp: u32, name: &str, value: Option<&str>) -> bool {
    libunicode_rust::character_types::property_matches_case_insensitive(cp, name, value)
}

/// Check if all case-equivalents of `cp` have the property.
/// <https://tc39.es/ecma262/#sec-maybesimplecasefolding>
pub(crate) fn match_unicode_property_all_case_equivalents(cp: u32, name: &str, value: Option<&str>) -> bool {
    libunicode_rust::character_types::property_all_case_equivalents_match(cp, name, value)
}

/// Match a Unicode property via FFI to C++ LibUnicode.
/// - <https://tc39.es/ecma262/#sec-runtime-semantics-unicodematchproperty-p>
/// - <https://tc39.es/ecma262/#sec-runtime-semantics-unicodematchpropertyvalue-p-v>
fn match_unicode_property(cp: u32, name: &str, value: Option<&str>) -> bool {
    libunicode_rust::character_types::property_matches(cp, name, value)
}

/// Match a Unicode property using a resolved ICU property ID if available,
/// falling back to string-based lookup.
/// - <https://tc39.es/ecma262/#sec-runtime-semantics-unicodematchproperty-p>
/// - <https://tc39.es/ecma262/#sec-runtime-semantics-unicodematchpropertyvalue-p-v>
#[inline(always)]
pub(crate) fn match_unicode_property_resolved(
    cp: u32,
    name: &str,
    value: Option<&str>,
    resolved: Option<&ResolvedProperty>,
) -> bool {
    if let Some(r) = resolved {
        return libunicode_rust::character_types::resolved_property_matches(cp, *r);
    }
    match_unicode_property(cp, name, value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Copy)]
    struct TemplateText;

    impl Input for TemplateText {
        fn len(self) -> usize {
            128
        }

        fn code_unit(self, pos: usize) -> u16 {
            assert_eq!(pos, 0, "a mismatch at the start rules out the match");
            u16::from(b'<')
        }
    }

    #[test]
    fn anchored_mismatch_does_not_search_the_remaining_text() {
        let mut program = Program::new();
        program.instructions = vec![
            Instruction::Save(0),
            Instruction::AssertStart { multiline: false },
            Instruction::Char(u32::from(b'M')),
            Instruction::Char(u32::from(b'!')),
            Instruction::Save(1),
            Instruction::Match,
        ];
        let hints = analyze_pattern(&program, None);
        assert!(!fails_required_literal_hint(TemplateText, 0, &hints));
    }
}
