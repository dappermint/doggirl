/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The scanner of the fragment fast path.
//!
//! Markup given to innerHTML is very often a small subset of what goes in a body: a few kinds of elements, properly
//! nested, with simple attributes. The scanner writes down what the tree builder would have made of it as a flat
//! list of operations. The host builds nodes directly from those operations, decoding character references only in
//! the strings that contain an ampersand. Anything else goes to the general parser before the host makes any nodes.

use crate::known_names::known_attribute_name;
#[cfg(test)]
use crate::known_names::tag_id;
#[cfg(test)]
use crate::known_names::tag_id_for_name;
use crate::scan;
use crate::scan::CodeUnit;
#[cfg(test)]
use crate::token::TagId;
#[cfg(test)]
use crate::token::TagSet;
#[cfg(test)]
use crate::token::tag_set;
use crate::tokenizer::CharacterReferenceContext;
use ak::Utf16View;
use std::cell::Cell;

#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FragmentStringKind {
    Ascii,
    NonAscii,
    NewlineThenSpaces,
    WithCharacterReferences(CharacterReferenceContext),
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RustFfiHtmlFragmentOperationKind {
    /// Append the element at this tag slot with the attributes at `start..start + length`
    /// of the attribute list. A void element cannot become a parent.
    AppendElement { tag_slot: u8, is_void: bool },
    /// Append the text at `start..start + length` of the input.
    AppendText(FragmentStringKind),
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RustFfiHtmlFragmentTag {
    None = 0,
    A,
    Article,
    Aside,
    B,
    Big,
    Br,
    Button,
    Code,
    Div,
    Em,
    Footer,
    Header,
    I,
    Input,
    Label,
    Li,
    Main,
    Nav,
    Ol,
    S,
    Section,
    Small,
    Span,
    Strike,
    Strong,
    Tt,
    U,
    Ul,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RustFfiHtmlFragmentOperation {
    pub kind: RustFfiHtmlFragmentOperationKind,
    /// The number of elements that end immediately after appending this node.
    pub close_count: u8,
    pub start: u32,
    pub length: u32,
}

/// Compact classification of hot attribute names scanned by the fragment fast path.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RustFfiHtmlFragmentAttributeKind {
    None = 0,
    Class,
    Id,
    Type,
    Value,
    Checked,
    Href,
    Style,
    Name,
    For,
    Title,
    Disabled,
    Placeholder,
    Target,
    Rel,
    Hidden,
    Tabindex,
    Autocomplete,
    DataId,
    OtherData,
}

/// Compact classification of supported `<input type="...">` values scanned by the fragment fast path.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RustFfiHtmlFragmentInputType {
    None = 0,
    Text,
    Checkbox,
}

/// An attribute of an element to make. The name and the value are ranges of code units of the input.
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RustFfiHtmlFragmentAttribute {
    /// The identity of the `Utf16FlyString` with the name if it is one the engine knows, and otherwise 0.
    pub known_name: usize,
    pub name_start: u32,
    pub name_length: u32,
    pub value_start: u32,
    pub value_length: u32,
    pub hot_kind: RustFfiHtmlFragmentAttributeKind,
    pub value_kind: FragmentStringKind,
    pub input_type: RustFfiHtmlFragmentInputType,
}

const TAG_KIND_COUNT: usize = 29;

#[derive(Default)]
struct RustHtmlFragmentTape {
    operations: Vec<RustFfiHtmlFragmentOperation>,
    attributes: Vec<RustFfiHtmlFragmentAttribute>,
    open_elements: Vec<UnclosedElement>,
    /// The tags of the elements to make, once each, and the identity of the fly string of each, by tag slot.
    tags: Vec<ScannedTag>,
    tag_names: Vec<usize>,
    /// One more than the tag slot of each tag in `tags`, by tag kind, and 0 for every other tag.
    tag_slots: [u8; TAG_KIND_COUNT],
}

struct ScannedTag {
    tag: RustFfiHtmlFragmentTag,
    /// Remember the first list so that an intervening tag with different
    /// attributes doesn't evict a repeating one.
    first_attributes: Option<AttributeRun>,
}

/// The input from the first attribute through the closing '>', and the
/// attributes it produced on the tape.
struct AttributeRun {
    markup: std::ops::Range<usize>,
    start: u32,
    length: u32,
}

/// An element whose start tag the scanner has read, and whose end tag it has not read yet.
#[derive(Clone, Copy)]
struct UnclosedElement {
    tag: RustFfiHtmlFragmentTag,
    /// The range of code units of the input with the tag name of the start tag.
    name_start: u32,
    name_length: u32,
}

thread_local! {
    // NB: One tape is kept between fragments, so that scanning a fragment does not allocate.
    static SPARE_TAPE: Cell<Option<Box<RustHtmlFragmentTape>>> = const { Cell::new(None) };
}

// NB: A tape that an unusually large fragment grew past these sizes is freed, so that the spare one stays small.
const MAX_SPARE_TAPE_OPERATIONS: usize = 4096;
const MAX_SPARE_TAPE_ATTRIBUTES: usize = 4096;

fn keep_as_spare_tape(tape: Box<RustHtmlFragmentTape>) {
    if tape.operations.capacity() <= MAX_SPARE_TAPE_OPERATIONS
        && tape.attributes.capacity() <= MAX_SPARE_TAPE_ATTRIBUTES
    {
        SPARE_TAPE.set(Some(tape));
    }
}

/// A fragment that the scanner took for the fast path: the operations that build its nodes, which refer to ranges of
/// the input it was scanned from.
pub struct ScannedFragment {
    tape: Option<Box<RustHtmlFragmentTape>>,
}

impl ScannedFragment {
    /// Scans `input`, which gives nothing if it has anything in it that needs the general parser.
    pub fn scan(input: Utf16View<'_>) -> Option<Self> {
        let mut tape = SPARE_TAPE.take().unwrap_or_default();
        let accepted = match input {
            Utf16View::Latin1(code_units) => scan(code_units, &mut tape),
            Utf16View::Utf16(code_units) => scan(code_units, &mut tape),
        };
        if !accepted {
            keep_as_spare_tape(tape);
            return None;
        }
        Some(Self { tape: Some(tape) })
    }

    fn tape(&self) -> &RustHtmlFragmentTape {
        self.tape
            .as_deref()
            .expect("a scanned fragment has its tape until it is dropped")
    }

    /// The operations that build the nodes, in order.
    pub fn operations(&self) -> &[RustFfiHtmlFragmentOperation] {
        &self.tape().operations
    }

    /// The attributes of the elements, which the operations refer to by range.
    pub fn attributes(&self) -> &[RustFfiHtmlFragmentAttribute] {
        &self.tape().attributes
    }

    /// The identity of the `Utf16FlyString` with each local name of an element to make, once each, by tag slot.
    pub fn tag_names(&self) -> &[usize] {
        &self.tape().tag_names
    }
}

impl Drop for ScannedFragment {
    fn drop(&mut self) {
        if let Some(tape) = self.tape.take() {
            keep_as_spare_tape(tape);
        }
    }
}

/// Lowercase ASCII tag name bytes indexed by `RustFfiHtmlFragmentTag as usize`.
#[cfg(test)]
const TAG_BYTES: [&[u8]; TAG_KIND_COUNT] = [
    b"", b"a", b"article", b"aside", b"b", b"big", b"br", b"button", b"code", b"div", b"em", b"footer", b"header",
    b"i", b"input", b"label", b"li", b"main", b"nav", b"ol", b"s", b"section", b"small", b"span", b"strike", b"strong",
    b"tt", b"u", b"ul",
];

#[cfg(not(test))]
fn tag_name_identities() -> &'static [usize; TAG_KIND_COUNT] {
    static TAG_NAMES: std::sync::OnceLock<[usize; TAG_KIND_COUNT]> = std::sync::OnceLock::new();
    TAG_NAMES.get_or_init(|| {
        use RustFfiHtmlFragmentTag as Kind;
        let mut tag_names = [0; TAG_KIND_COUNT];
        tag_names[Kind::A as usize] = crate::known_names::tag_name!("a").raw_identity();
        tag_names[Kind::Article as usize] = crate::known_names::tag_name!("article").raw_identity();
        tag_names[Kind::Aside as usize] = crate::known_names::tag_name!("aside").raw_identity();
        tag_names[Kind::B as usize] = crate::known_names::tag_name!("b").raw_identity();
        tag_names[Kind::Big as usize] = crate::known_names::tag_name!("big").raw_identity();
        tag_names[Kind::Br as usize] = crate::known_names::tag_name!("br").raw_identity();
        tag_names[Kind::Button as usize] = crate::known_names::tag_name!("button").raw_identity();
        tag_names[Kind::Code as usize] = crate::known_names::tag_name!("code").raw_identity();
        tag_names[Kind::Div as usize] = crate::known_names::tag_name!("div").raw_identity();
        tag_names[Kind::Em as usize] = crate::known_names::tag_name!("em").raw_identity();
        tag_names[Kind::Footer as usize] = crate::known_names::tag_name!("footer").raw_identity();
        tag_names[Kind::Header as usize] = crate::known_names::tag_name!("header").raw_identity();
        tag_names[Kind::I as usize] = crate::known_names::tag_name!("i").raw_identity();
        tag_names[Kind::Input as usize] = crate::known_names::tag_name!("input").raw_identity();
        tag_names[Kind::Label as usize] = crate::known_names::tag_name!("label").raw_identity();
        tag_names[Kind::Li as usize] = crate::known_names::tag_name!("li").raw_identity();
        tag_names[Kind::Main as usize] = crate::known_names::tag_name!("main").raw_identity();
        tag_names[Kind::Nav as usize] = crate::known_names::tag_name!("nav").raw_identity();
        tag_names[Kind::Ol as usize] = crate::known_names::tag_name!("ol").raw_identity();
        tag_names[Kind::S as usize] = crate::known_names::tag_name!("s").raw_identity();
        tag_names[Kind::Section as usize] = crate::known_names::tag_name!("section").raw_identity();
        tag_names[Kind::Small as usize] = crate::known_names::tag_name!("small").raw_identity();
        tag_names[Kind::Span as usize] = crate::known_names::tag_name!("span").raw_identity();
        tag_names[Kind::Strike as usize] = crate::known_names::tag_name!("strike").raw_identity();
        tag_names[Kind::Strong as usize] = crate::known_names::tag_name!("strong").raw_identity();
        tag_names[Kind::Tt as usize] = crate::known_names::tag_name!("tt").raw_identity();
        tag_names[Kind::U as usize] = crate::known_names::tag_name!("u").raw_identity();
        tag_names[Kind::Ul as usize] = crate::known_names::tag_name!("ul").raw_identity();
        tag_names
    })
}

#[cfg(test)]
macro_rules! supported_tags {
    ($($name:tt),+ $(,)?) => {
        const SUPPORTED_TAGS: &TagSet = tag_set![$($name),+];
        const SUPPORTED_TAG_NAMES: &[&str] = &[$($name),+];
    };
}

#[cfg(test)]
supported_tags![
    "a", "article", "aside", "b", "big", "br", "button", "code", "div", "em", "footer", "header", "i", "input",
    "label", "li", "main", "nav", "ol", "s", "section", "small", "span", "strike", "strong", "tt", "u", "ul",
];

const MAX_OPEN_ELEMENTS: usize = 128;
const _: () = assert!(MAX_OPEN_ELEMENTS <= u8::MAX as usize);
const _: () = assert!(size_of::<RustFfiHtmlFragmentOperation>() == 12);
const MAX_ATTRIBUTES: usize = 64;

/// All supported tags consist of at most seven ASCII letters. Fold case while scanning, without
/// changing how attribute names are matched or truncating non-ASCII UTF-16 code units.
#[inline(always)]
fn supported_tag<T: CodeUnit>(input: &[T]) -> Option<(RustFfiHtmlFragmentTag, usize, T)> {
    let mut name = [0; 7];
    let mut length = 0;
    for byte in &mut name {
        let folded = input.get(length).copied()?.into() | 0x20;
        if !(0x61..=0x7a).contains(&folded) {
            break;
        }
        *byte = folded as u8;
        length += 1;
    }
    let next = *input.get(length)?;
    if !matches!(next.into(), 0x2F | 0x3E) && !is_tag_whitespace(next.into()) {
        return None;
    }
    Some((supported_tag_for_name(&name[..length])?, length, next))
}

/// Lookup table for valid lowercase ASCII attribute name characters (`a..=z`, `0..=9`, `-`).
const NAME_CHAR_TABLE: [bool; 256] = {
    let mut table = [false; 256];
    let mut i = b'a' as usize;
    while i <= b'z' as usize {
        table[i] = true;
        i += 1;
    }
    let mut d = b'0' as usize;
    while d <= b'9' as usize {
        table[d] = true;
        d += 1;
    }
    table[b'-' as usize] = true;
    table
};

/// Lookup table for ASCII tag whitespace (`\t`, `\n`, `\x0C`, ` `).
const TAG_WHITESPACE_TABLE: [bool; 256] = {
    let mut table = [false; 256];
    table[0x09] = true;
    table[0x0A] = true;
    table[0x0C] = true;
    table[0x20] = true;
    table
};

/// The whitespace between the parts of a tag.
#[inline(always)]
fn is_tag_whitespace(code_unit: u16) -> bool {
    code_unit <= 0x20 && TAG_WHITESPACE_TABLE[code_unit as usize]
}

#[inline(always)]
fn equals_ascii<T: CodeUnit>(code_units: &[T], ascii: &[u8]) -> bool {
    if code_units.len() != ascii.len() {
        return false;
    }
    if let Some(bytes) = T::as_byte_slice(code_units) {
        return bytes == ascii;
    }
    let mut index = 0;
    while index < ascii.len() {
        if code_units[index].into() != u16::from(ascii[index]) {
            return false;
        }
        index += 1;
    }
    true
}

enum NameKind {
    Tag,
    Attribute,
}

/// Compares a name we've already scanned with a candidate of the same length. Tag names can differ in ASCII case.
/// Attribute names must match exactly since the scanner only takes lowercase ones.
#[inline(always)]
fn names_are_equal<T: CodeUnit>(input: &[T], first: usize, second: usize, length: usize, kind: NameKind) -> bool {
    // OPTIMIZATION: Tag names are short, so for input of one byte per code unit two names that fit in a word are
    //               compared as one word each, instead of with a call to compare memory.
    if let Utf16View::Latin1(bytes) = T::view(input)
        && length <= 8
        && first.max(second) + 8 <= bytes.len()
    {
        let word_at = |offset: usize| u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap());
        // NB: The low `length` bytes of a little-endian word are the first `length` bytes of the input there.
        let mask = u64::MAX.checked_shr(64 - 8 * length as u32).unwrap_or(0);
        let mask = match kind {
            NameKind::Tag => mask & !u64::from_le_bytes([0x20; 8]),
            NameKind::Attribute => mask,
        };
        return (word_at(first) ^ word_at(second)) & mask == 0;
    }
    let first = &input[first..first + length];
    let second = &input[second..second + length];
    match kind {
        NameKind::Tag => first
            .iter()
            .zip(second)
            .all(|(&a, &b)| (a.into() ^ b.into()) & !0x20 == 0),
        NameKind::Attribute => first == second,
    }
}

fn scan<T: CodeUnit>(input: &[T], tape: &mut RustHtmlFragmentTape) -> bool {
    tape.operations.clear();
    tape.attributes.clear();
    tape.open_elements.clear();
    for ScannedTag { tag, .. } in tape.tags.drain(..) {
        tape.tag_slots[tag as usize] = 0;
    }
    tape.tag_names.clear();
    // NB: The tape has offsets into the input as 32-bit numbers.
    if u32::try_from(input.len()).is_err() {
        return false;
    }
    Scanner { input, offset: 0, tape }.scan()
}

struct Scanner<'a, T> {
    input: &'a [T],
    offset: usize,
    tape: &'a mut RustHtmlFragmentTape,
}

/// Scans one text node or attribute value. A character reference cannot change where the string ends, since the
/// tokenizer emits its result without interpreting it as markup.
#[inline(always)]
fn scan_string<T: CodeUnit>(
    input: &[T],
    context: CharacterReferenceContext,
    scan_run: impl Fn(&[T]) -> scan::Run,
) -> (usize, FragmentStringKind) {
    let run = scan_run(input);
    let mut length = run.length;
    let mut kind = if run.is_ascii {
        FragmentStringKind::Ascii
    } else {
        FragmentStringKind::NonAscii
    };
    while input.get(length) == Some(&T::from(b'&')) {
        kind = FragmentStringKind::WithCharacterReferences(context);
        length += 1;
        length += scan_run(&input[length..]).length;
    }
    (length, kind)
}

impl<'a, T: CodeUnit> Scanner<'a, T> {
    fn scan(&mut self) -> bool {
        while self.offset < self.input.len() {
            let scanned = if self.peek() != u16::from(b'<') {
                self.scan_text()
            } else {
                self.offset += 1;
                if self.consume(b'/') {
                    self.scan_end_tag()
                } else {
                    self.scan_start_tag()
                }
            };
            if !scanned {
                return false;
            }
        }
        self.tape.open_elements.is_empty()
    }

    fn scan_text(&mut self) -> bool {
        let input = self.input;
        let start = self.offset;

        // OPTIMIZATION: Markup is often indented with a newline and spaces between tags, and the host shares one string
        //               for each length of such a run. The run is found and marked here, so that the host does not
        //               compare the text with one again.
        let mut spaces_end = start;
        if input[start].into() == u16::from(b'\n') {
            spaces_end += 1 + scan::space_run(&input[start + 1..]);
            if spaces_end == input.len() || input[spaces_end].into() == u16::from(b'<') {
                self.push_text(start, spaces_end, FragmentStringKind::NewlineThenSpaces);
                return true;
            }
        }

        // NB: Leave input preprocessing and unpaired surrogates to the general parser.
        //     The run must end at a tag or at the end of the input. The newline and spaces before spaces_end
        //     are none of those, so the run goes on from there.
        let (length, kind) = scan_string(&input[spaces_end..], CharacterReferenceContext::Data, scan::data_run);
        let end = spaces_end + length;
        if end < input.len() && input[end].into() != u16::from(b'<') {
            return false;
        }
        self.push_text(start, end, kind);
        true
    }

    /// Appends the text at `start..end` of the input, and moves the offset past it.
    #[inline]
    fn push_text(&mut self, start: usize, end: usize, kind: FragmentStringKind) {
        self.tape.operations.push(RustFfiHtmlFragmentOperation {
            kind: RustFfiHtmlFragmentOperationKind::AppendText(kind),
            close_count: 0,
            start: start as u32,
            length: (end - start) as u32,
        });
        self.offset = end;
    }

    #[inline]
    fn scan_end_tag(&mut self) -> bool {
        // OPTIMIZATION: The end tag has to close the innermost open element, so its name is compared with the name in
        //               the start tag of that element, instead of being read and looked up.
        let Some(open_element) = self.tape.open_elements.pop() else {
            return false;
        };
        let input = self.input;
        let name_start = open_element.name_start as usize;
        let name_length = open_element.name_length as usize;
        let name_end = self.offset + name_length;
        if name_end >= input.len() || !names_are_equal(input, name_start, self.offset, name_length, NameKind::Tag) {
            return false;
        }
        // NB: An end tag with a longer name is turned down below, as it has a name character where '>' has to be.
        if input[name_end].into() == u16::from(b'>') {
            self.offset = name_end + 1;
        } else {
            self.offset = name_end;
            self.skip_whitespace();
            if !self.consume(b'>') {
                return false;
            }
        }
        // There is always at least the operation that appended the element we just closed.
        self.tape
            .operations
            .last_mut()
            .expect("an open element is on the tape")
            .close_count += 1;
        true
    }

    fn scan_start_tag(&mut self) -> bool {
        let name_start = self.offset;
        let Some((tag_kind, name_length, delimiter)) = supported_tag(&self.input[self.offset..]) else {
            return false;
        };
        self.offset += name_length;
        let open_elements = &self.tape.open_elements;

        // Leave implicit closing of anchors, buttons, and list items to the general parser.
        if (tag_kind == RustFfiHtmlFragmentTag::A || tag_kind == RustFfiHtmlFragmentTag::Button)
            && open_elements.iter().any(|open_element| open_element.tag == tag_kind)
        {
            return false;
        }
        if tag_kind == RustFfiHtmlFragmentTag::Li {
            for ancestor in open_elements.iter().rev().map(|open_element| open_element.tag) {
                if ancestor == RustFfiHtmlFragmentTag::Li {
                    return false;
                }
                // A nested list stops the in-body rule from closing an outer list item.
                if ancestor == RustFfiHtmlFragmentTag::Ul || ancestor == RustFfiHtmlFragmentTag::Ol {
                    break;
                }
            }
        }
        if open_elements.len() >= MAX_OPEN_ELEMENTS {
            return false;
        }

        let is_void = tag_kind == RustFfiHtmlFragmentTag::Br || tag_kind == RustFfiHtmlFragmentTag::Input;
        let tag_slot = self.tag_slot(tag_kind);
        let Some((start, length)) = self.scan_attributes(tag_slot, is_void, delimiter) else {
            return false;
        };
        self.tape.operations.push(RustFfiHtmlFragmentOperation {
            kind: RustFfiHtmlFragmentOperationKind::AppendElement { tag_slot, is_void },
            close_count: 0,
            start,
            length,
        });
        if !is_void {
            self.tape.open_elements.push(UnclosedElement {
                tag: tag_kind,
                name_start: name_start as u32,
                name_length: name_length as u32,
            });
        }
        true
    }

    fn scan_attributes(&mut self, tag_slot: u8, is_void: bool, delimiter: T) -> Option<(u32, u32)> {
        // OPTIMIZATION: The tag name lookup already read the delimiter.
        if delimiter == T::from(b'>') {
            self.offset += 1;
            return Some((0, 0));
        }
        self.skip_whitespace();
        // OPTIMIZATION: The same start tag often appears in every item of a list.
        //               For the same tag name and identical input through the closing
        //               '>', we can refer to the attributes already on the tape. We
        //               checked the nesting of this element before getting here.
        let slot = usize::from(tag_slot);
        if let Some(run) = &self.tape.tags[slot].first_attributes
            && let Some(candidate) = self.input[self.offset..].get(..run.markup.len())
            && candidate.last().is_some_and(|&last| last.into() == u16::from(b'>'))
            && candidate == &self.input[run.markup.clone()]
        {
            self.offset += run.markup.len();
            return Some((run.start, run.length));
        }
        let tag = self.tape.tags[slot].tag;
        let markup_start = self.offset;
        let first_attribute = self.tape.attributes.len();
        let mut seen_hot_attrs = 0;
        // Even when the values change, the names at the start of the list often stay the same.
        // Each name we recognize this way is distinct from all the ones before it.
        if let Some(run) = &self.tape.tags[slot].first_attributes {
            for index in run.start..run.start + run.length {
                let previous = self.tape.attributes[index as usize];
                let start = self.offset;
                let length = previous.name_length as usize;
                let Some(&next) = self.input[start..].get(length) else {
                    break;
                };
                if next.into() != u16::from(b'=')
                    || !names_are_equal(
                        self.input,
                        previous.name_start as usize,
                        start,
                        length,
                        NameKind::Attribute,
                    )
                {
                    break;
                }
                // Keep the first occurrence of this name on the tape. A later comparison of
                // the ranges can then see that the names match without reading them again.
                let name = previous.name_start as usize;
                self.offset += length + 1;
                if !matches!(
                    previous.hot_kind,
                    RustFfiHtmlFragmentAttributeKind::None | RustFfiHtmlFragmentAttributeKind::OtherData
                ) {
                    seen_hot_attrs |= 1_u32 << (previous.hot_kind as u8);
                }
                if !self.scan_attribute_value(tag, name..name + length, previous.hot_kind, previous.known_name, true) {
                    return None;
                }
                self.skip_whitespace();
            }
        }
        while self.peek() != u16::from(b'>') && self.peek() != u16::from(b'/') {
            if !self.scan_attribute(tag, first_attribute, &mut seen_hot_attrs) {
                return None;
            }
            self.skip_whitespace();
        }
        if self.consume(b'/') && !is_void {
            return None;
        }
        if !self.consume(b'>') {
            return None;
        }
        let length = (self.tape.attributes.len() - first_attribute) as u32;
        let start = first_attribute as u32;
        if length != 0 && self.tape.tags[slot].first_attributes.is_none() {
            self.tape.tags[slot].first_attributes = Some(AttributeRun {
                markup: markup_start..self.offset,
                start,
                length,
            });
        }
        Some((start, length))
    }

    /// Scans one attribute of a start tag of `tag`, whose attributes so far start at `first_attribute`.
    fn scan_attribute(
        &mut self,
        tag: RustFfiHtmlFragmentTag,
        first_attribute: usize,
        seen_hot_attrs: &mut u32,
    ) -> bool {
        let input = self.input;
        let name_start = self.offset;
        let mut name_buf = [core::mem::MaybeUninit::<u8>::uninit(); 32];
        let (name_len, name_bytes) = self.scan_name_into(&mut name_buf);
        // NB: The general parser handles customized built-ins and null custom element registries.
        if name_len == 0
            || name_bytes == Some(b"is".as_slice())
            || name_bytes == Some(b"customelementregistry".as_slice())
            || self.tape.attributes.len() - first_attribute >= MAX_ATTRIBUTES
        {
            return false;
        }

        let (hot_kind, known_name) = match name_bytes {
            Some(bytes) => self.classify_attribute_name_bytes(bytes),
            None => (RustFfiHtmlFragmentAttributeKind::None, 0),
        };

        // NB: The tokenizer drops an attribute whose name the tag already has, which the general parser sees to.
        if hot_kind != RustFfiHtmlFragmentAttributeKind::None && hot_kind != RustFfiHtmlFragmentAttributeKind::OtherData
        {
            let bit = 1_u32 << (hot_kind as u8);
            if *seen_hot_attrs & bit != 0 {
                return false;
            }
            *seen_hot_attrs |= bit;
        } else if self.tape.attributes.len() > first_attribute {
            let name = &input[name_start..name_start + name_len];
            let is_duplicate = self.tape.attributes[first_attribute..].iter().any(|attribute| {
                (attribute.hot_kind == RustFfiHtmlFragmentAttributeKind::None
                    || attribute.hot_kind == RustFfiHtmlFragmentAttributeKind::OtherData)
                    && attribute.name_length as usize == name_len
                    && input[attribute.name_start as usize..attribute.name_start as usize + name_len] == *name
            });
            if is_duplicate {
                return false;
            }
        }

        let range = name_start..self.offset;
        self.skip_whitespace();
        let has_value = self.consume(b'=');
        self.scan_attribute_value(tag, range, hot_kind, known_name, has_value)
    }

    #[inline(always)]
    fn scan_attribute_value(
        &mut self,
        tag_kind: RustFfiHtmlFragmentTag,
        name_range: std::ops::Range<usize>,
        hot_kind: RustFfiHtmlFragmentAttributeKind,
        known_name: usize,
        has_value: bool,
    ) -> bool {
        let input = self.input;
        let name_start = name_range.start;
        let name_len = name_range.len();
        let (mut value_length, mut value_kind) = (0, FragmentStringKind::Ascii);
        let mut value_start = self.offset;
        if has_value {
            self.skip_whitespace();
            let quote = self.peek();
            if quote == u16::from(b'\'') || quote == u16::from(b'"') {
                self.offset += 1;
                value_start = self.offset;
                (value_length, value_kind) =
                    scan_string(&input[value_start..], CharacterReferenceContext::Attribute, |units| {
                        scan::quoted_attribute_value_run(units, quote as u8)
                    });
                self.offset += value_length;
                if !self.consume(quote as u8) {
                    return false;
                }
            } else {
                value_start = self.offset;
                (value_length, value_kind) = scan_string(
                    &input[value_start..],
                    CharacterReferenceContext::Attribute,
                    scan::unquoted_attribute_value_run,
                );
                self.offset += value_length;
                if value_length == 0 || !(is_tag_whitespace(self.peek()) || self.peek() == u16::from(b'>')) {
                    return false;
                }
            }
        }

        // NB: Other input types have insertion steps or children the fast path doesn't cover.
        let mut input_type = RustFfiHtmlFragmentInputType::None;
        if tag_kind == RustFfiHtmlFragmentTag::Input && hot_kind == RustFfiHtmlFragmentAttributeKind::Type {
            let value_code_units = &input[value_start..value_start + value_length];
            if equals_ascii(value_code_units, b"text") {
                input_type = RustFfiHtmlFragmentInputType::Text;
            } else if equals_ascii(value_code_units, b"checkbox") {
                input_type = RustFfiHtmlFragmentInputType::Checkbox;
            } else {
                return false;
            }
        }

        self.tape.attributes.push(RustFfiHtmlFragmentAttribute {
            known_name,
            name_start: name_start as u32,
            name_length: name_len as u32,
            value_start: value_start as u32,
            value_length: value_length as u32,
            hot_kind,
            value_kind,
            input_type,
        });
        true
    }

    #[inline(always)]
    fn scan_name_into<'b>(&mut self, buffer: &'b mut [core::mem::MaybeUninit<u8>]) -> (usize, Option<&'b [u8]>)
    where
        'a: 'b,
    {
        let input = self.input;
        let start = self.offset;
        let mut advance = 0;
        if let Some(bytes) = T::as_byte_slice(&input[start..]) {
            while advance < bytes.len() && NAME_CHAR_TABLE[bytes[advance] as usize] {
                advance += 1;
            }
            self.offset = start + advance;
            let slice = (advance <= buffer.len()).then_some(&bytes[..advance]);
            return (advance, slice);
        }
        let buf_len = buffer.len();
        for &code_unit in &input[start..] {
            let unit = code_unit.into();
            if unit > 0x7A || !NAME_CHAR_TABLE[unit as usize] {
                break;
            }
            if advance < buf_len {
                buffer[advance].write(unit as u8);
            }
            advance += 1;
        }
        self.offset = start + advance;
        let slice = (advance <= buf_len).then(|| {
            // SAFETY: Every element in `buffer[..advance]` was initialized in the loop above.
            unsafe { ak::slice_from_raw_parts(buffer.as_ptr().cast::<u8>(), advance) }
        });
        (advance, slice)
    }

    /// The tag slot of `tag`, which is the next one if the fragment has had no element with this tag yet.
    // OPTIMIZATION: The host finds what it needs to make an element once for each tag slot, and then for each element
    //               takes it by its slot, without looking for it.
    fn tag_slot(&mut self, tag: RustFfiHtmlFragmentTag) -> u8 {
        let index = tag as usize;
        if self.tape.tag_slots[index] == 0 {
            let tag_name = self.tag_name(tag);
            self.tape.tags.push(ScannedTag {
                tag,
                first_attributes: None,
            });
            self.tape.tag_names.push(tag_name);
            // NB: There are fewer supported tags than a byte holds.
            self.tape.tag_slots[index] = self.tape.tags.len() as u8;
        }
        self.tape.tag_slots[index] - 1
    }

    #[inline(always)]
    fn tag_name(&self, tag: RustFfiHtmlFragmentTag) -> usize {
        #[cfg(not(test))]
        {
            tag_name_identities()[tag as usize]
        }
        #[cfg(test)]
        {
            tag_id_for_name(TAG_BYTES[tag as usize]).index()
        }
    }

    /// The code unit at the offset, or U+0000 NULL at the end of the input. Nothing the scanner takes has a NULL in it.
    #[inline(always)]
    fn peek(&self) -> u16 {
        self.input.get(self.offset).map_or(0, |&code_unit| code_unit.into())
    }

    #[inline(always)]
    fn consume(&mut self, byte: u8) -> bool {
        if self
            .input
            .get(self.offset)
            .is_none_or(|&unit| unit.into() != u16::from(byte))
        {
            return false;
        }
        self.offset += 1;
        true
    }

    #[inline(always)]
    fn skip_whitespace(&mut self) {
        if self.offset >= self.input.len() || self.input[self.offset].into() > 0x20 {
            return;
        }
        let mut advance = 0;
        if let Some(bytes) = T::as_byte_slice(&self.input[self.offset..]) {
            while advance < bytes.len() && TAG_WHITESPACE_TABLE[bytes[advance] as usize] {
                advance += 1;
            }
        } else {
            for &code_unit in &self.input[self.offset..] {
                if !is_tag_whitespace(code_unit.into()) {
                    break;
                }
                advance += 1;
            }
        }
        self.offset += advance;
    }

    fn classify_attribute_name_bytes(&self, bytes: &[u8]) -> (RustFfiHtmlFragmentAttributeKind, usize) {
        // No HTML known attribute starts with "data-".
        if bytes.len() >= 5 && &bytes[..5] == b"data-" {
            let kind = if bytes == b"data-id" {
                RustFfiHtmlFragmentAttributeKind::DataId
            } else {
                RustFfiHtmlFragmentAttributeKind::OtherData
            };
            return (kind, 0);
        }
        if let Some(index) = hot_attribute_index(bytes) {
            let kind = HOT_ATTRIBUTE_KINDS[index];
            #[cfg(not(test))]
            let identity = hot_attribute_identities()[index];
            #[cfg(test)]
            let identity = 1;
            return (kind, identity);
        }
        #[cfg(not(test))]
        {
            (
                RustFfiHtmlFragmentAttributeKind::None,
                known_attribute_name(bytes).map_or(0, |name| name.raw_identity()),
            )
        }
        // NB: There are no fly strings in the standalone tests, which only tell known names from other names.
        #[cfg(test)]
        {
            (
                RustFfiHtmlFragmentAttributeKind::None,
                usize::from(known_attribute_name(bytes).is_some()),
            )
        }
    }
}

#[inline]
fn hot_attribute_index(bytes: &[u8]) -> Option<usize> {
    match bytes.len() {
        2 => (bytes == b"id").then_some(1),
        3 => match bytes {
            b"for" => Some(8),
            b"rel" => Some(13),
            _ => None,
        },
        4 => match bytes {
            b"type" => Some(2),
            b"href" => Some(5),
            b"name" => Some(7),
            _ => None,
        },
        5 => match bytes {
            b"class" => Some(0),
            b"value" => Some(3),
            b"style" => Some(6),
            b"title" => Some(9),
            _ => None,
        },
        6 => match bytes {
            b"target" => Some(12),
            b"hidden" => Some(14),
            _ => None,
        },
        7 => (bytes == b"checked").then_some(4),
        8 => match bytes {
            b"disabled" => Some(10),
            b"tabindex" => Some(15),
            _ => None,
        },
        11 => (bytes == b"placeholder").then_some(11),
        12 => (bytes == b"autocomplete").then_some(16),
        _ => None,
    }
}

#[inline(always)]
fn supported_tag_for_name(name: &[u8]) -> Option<RustFfiHtmlFragmentTag> {
    use RustFfiHtmlFragmentTag as Kind;
    match name.len() {
        1 => match name[0] {
            b'a' => Some(Kind::A),
            b'b' => Some(Kind::B),
            b'i' => Some(Kind::I),
            b's' => Some(Kind::S),
            b'u' => Some(Kind::U),
            _ => None,
        },
        2 => match name {
            b"li" => Some(Kind::Li),
            b"ul" => Some(Kind::Ul),
            b"br" => Some(Kind::Br),
            b"em" => Some(Kind::Em),
            b"ol" => Some(Kind::Ol),
            b"tt" => Some(Kind::Tt),
            _ => None,
        },
        3 => match name {
            b"div" => Some(Kind::Div),
            b"nav" => Some(Kind::Nav),
            b"big" => Some(Kind::Big),
            _ => None,
        },
        4 => match name {
            b"span" => Some(Kind::Span),
            b"main" => Some(Kind::Main),
            b"code" => Some(Kind::Code),
            _ => None,
        },
        5 => match name {
            b"input" => Some(Kind::Input),
            b"label" => Some(Kind::Label),
            b"aside" => Some(Kind::Aside),
            b"small" => Some(Kind::Small),
            _ => None,
        },
        6 => match name {
            b"button" => Some(Kind::Button),
            b"footer" => Some(Kind::Footer),
            b"header" => Some(Kind::Header),
            b"strong" => Some(Kind::Strong),
            b"strike" => Some(Kind::Strike),
            _ => None,
        },
        7 => match name {
            b"section" => Some(Kind::Section),
            b"article" => Some(Kind::Article),
            _ => None,
        },
        _ => None,
    }
}

const HOT_ATTRIBUTE_NAMES: [&[u8]; 17] = [
    b"class",
    b"id",
    b"type",
    b"value",
    b"checked",
    b"href",
    b"style",
    b"name",
    b"for",
    b"title",
    b"disabled",
    b"placeholder",
    b"target",
    b"rel",
    b"hidden",
    b"tabindex",
    b"autocomplete",
];

#[cfg(not(test))]
fn hot_attribute_identities() -> &'static [usize; 17] {
    static IDENTITIES: std::sync::OnceLock<[usize; 17]> = std::sync::OnceLock::new();
    IDENTITIES.get_or_init(|| {
        core::array::from_fn(|i| known_attribute_name(HOT_ATTRIBUTE_NAMES[i]).map_or(0, |name| name.raw_identity()))
    })
}

const HOT_ATTRIBUTE_KINDS: [RustFfiHtmlFragmentAttributeKind; 17] = [
    RustFfiHtmlFragmentAttributeKind::Class,
    RustFfiHtmlFragmentAttributeKind::Id,
    RustFfiHtmlFragmentAttributeKind::Type,
    RustFfiHtmlFragmentAttributeKind::Value,
    RustFfiHtmlFragmentAttributeKind::Checked,
    RustFfiHtmlFragmentAttributeKind::Href,
    RustFfiHtmlFragmentAttributeKind::Style,
    RustFfiHtmlFragmentAttributeKind::Name,
    RustFfiHtmlFragmentAttributeKind::For,
    RustFfiHtmlFragmentAttributeKind::Title,
    RustFfiHtmlFragmentAttributeKind::Disabled,
    RustFfiHtmlFragmentAttributeKind::Placeholder,
    RustFfiHtmlFragmentAttributeKind::Target,
    RustFfiHtmlFragmentAttributeKind::Rel,
    RustFfiHtmlFragmentAttributeKind::Hidden,
    RustFfiHtmlFragmentAttributeKind::Tabindex,
    RustFfiHtmlFragmentAttributeKind::Autocomplete,
];

#[cfg(test)]
mod tests {
    use super::RustFfiHtmlFragmentOperationKind::*;
    use super::*;

    /// What the scanner makes of `input`, in tree order with the matching end tags, or `None` if it turns the input down.
    fn scan_to_text<T: CodeUnit>(input: &[T]) -> Option<String> {
        let mut tape = RustHtmlFragmentTape::default();
        if !scan(input, &mut tape) {
            return None;
        }
        let text_of = |start: u32, length: u32, kind: FragmentStringKind| {
            let view = T::view(&input[start as usize..(start + length) as usize]);
            let code_units = match kind {
                FragmentStringKind::WithCharacterReferences(context) => {
                    crate::tokenizer::decode_character_references_in_view(view, context).unwrap()
                }
                _ => view.to_utf16(),
            };
            String::from_utf16(&code_units).unwrap()
        };
        let mut text = String::new();
        for operation in &tape.operations {
            match operation.kind {
                AppendElement { tag_slot, is_void } => {
                    text.push_str(if is_void { "void" } else { "open" });
                    text.push_str(&format!(" #{}", tape.tag_names[tag_slot as usize]));
                    let attributes = &tape.attributes[operation.start as usize..][..operation.length as usize];
                    for attribute in attributes {
                        text.push_str(&format!(
                            " {}{}={:?}{}",
                            text_of(attribute.name_start, attribute.name_length, FragmentStringKind::Ascii),
                            if attribute.known_name != 0 { "!" } else { "" },
                            text_of(attribute.value_start, attribute.value_length, attribute.value_kind),
                            if attribute.value_kind == FragmentStringKind::NonAscii {
                                "~"
                            } else {
                                ""
                            },
                        ));
                    }
                }
                AppendText(kind) => text.push_str(&format!(
                    "text {:?}{}",
                    text_of(operation.start, operation.length, kind),
                    if kind == FragmentStringKind::NonAscii { "~" } else { "" }
                )),
            }
            text.push('\n');
            for _ in 0..operation.close_count {
                text.push_str("close\n");
            }
        }
        Some(text)
    }

    fn scan_str(input: &str) -> Option<String> {
        let utf16: Vec<u16> = input.encode_utf16().collect();
        let from_utf16 = scan_to_text(&utf16);
        if let Some(latin1) = utf16
            .iter()
            .map(|&code_unit| u8::try_from(code_unit).ok())
            .collect::<Option<Vec<u8>>>()
        {
            assert_eq!(scan_to_text(&latin1), from_utf16, "Latin-1 and UTF-16 input scan alike");
        }
        from_utf16
    }

    fn accepts(input: &str) -> bool {
        scan_str(input).is_some()
    }

    #[test]
    fn elements_attributes_and_text_become_operations() {
        let div = tag_id!("div").index();
        let input = tag_id!("input").index();
        assert_eq!(
            scan_str("a<div class=\"x y\" data-id='7' hidden>caf\u{E9}<input type = \"checkbox\" /></div >").unwrap(),
            format!(
                "text \"a\"\nopen #{div} class!=\"x y\" data-id=\"7\" hidden!=\"\"\ntext \"caf\u{E9}\"~\n\
                 void #{input} type!=\"checkbox\"\nclose\n"
            )
        );
        assert_eq!(scan_str("").unwrap(), "");
        assert_eq!(scan_str("x > y").unwrap(), "text \"x > y\"\n");
    }

    #[test]
    fn nested_end_tags_need_no_operations() {
        let mut tape = RustHtmlFragmentTape::default();
        let markup = b"<div><span>one</span><i></i><br></div>two";
        assert!(scan(markup.as_slice(), &mut tape));
        assert_eq!(tape.operations.len(), 6);
        assert_eq!(
            tape.operations.iter().map(|op| op.close_count).collect::<Vec<_>>(),
            [0, 0, 1, 1, 1, 0]
        );
        let deepest = "<div>".repeat(MAX_OPEN_ELEMENTS) + "x" + &"</div>".repeat(MAX_OPEN_ELEMENTS);
        assert!(scan(deepest.as_bytes(), &mut tape));
        assert_eq!(tape.operations.len(), MAX_OPEN_ELEMENTS + 1);
        assert_eq!(tape.operations.last().unwrap().close_count as usize, MAX_OPEN_ELEMENTS);
    }

    #[test]
    fn each_tag_gets_one_slot_per_fragment() {
        let mut tape = RustHtmlFragmentTape::default();
        let slots = |tape: &RustHtmlFragmentTape| {
            tape.operations
                .iter()
                .filter_map(|operation| match operation.kind {
                    AppendElement { tag_slot, .. } => Some(tag_slot),
                    AppendText(_) => None,
                })
                .collect::<Vec<_>>()
        };
        assert!(scan(b"<div><b></b><br></div><div><b></b></div>".as_slice(), &mut tape));
        assert_eq!(slots(&tape), [0, 1, 2, 0, 1]);
        assert_eq!(
            tape.tag_names,
            [tag_id!("div").index(), tag_id!("b").index(), tag_id!("br").index()]
        );
        assert!(!scan(b"<span><i>".as_slice(), &mut tape));
        assert!(scan(b"<i></i><div></div>".as_slice(), &mut tape));
        assert_eq!(slots(&tape), [0, 1]);
        assert_eq!(tape.tag_names, [tag_id!("i").index(), tag_id!("div").index()]);
    }

    #[test]
    fn identical_start_tags_share_attributes_within_one_scan() {
        let mut tape = RustHtmlFragmentTape::default();
        let markup = b"<div class='row'><input checked></div><div class='row'><input type='text'><input checked></div>";
        assert!(scan(markup.as_slice(), &mut tape));
        let attributes = |i: usize| {
            let operation = tape.operations[i];
            (operation.kind, operation.start, operation.length)
        };
        assert_eq!(attributes(0), attributes(2));
        assert_ne!(attributes(1), attributes(3));
        assert_eq!(attributes(1), attributes(4));
        assert_eq!(tape.attributes.len(), 3);
        assert!(scan(b"<div class='row'></div>".as_slice(), &mut tape));
        assert_eq!(tape.attributes.len(), 1);
        let row = scan_str("<div class='café'></div>").unwrap();
        assert_eq!(
            scan_str("<div class='café'></div><div  class='café'></div>").unwrap(),
            row.repeat(2)
        );
        assert!(!accepts("<div type='radio'></div><input type='radio'>"));
        assert!(!accepts("<a href='x'><a href='x'></a></a>"));
        assert!(!accepts("<input checked><input checked checked>"));
        assert!(!accepts("<input checked><input checked"));
    }

    #[test]
    fn repeated_attribute_names_with_different_values() {
        let first = "<input type='text' class='a' data-id='1'>";
        for second in [
            "<input type='checkbox' class='b' data-id='2'>",
            "<input type='checkbox' class='水' disabled>",
            "<input type='text'>",
            "<input type='text' classes='b' class='c'>",
            "<input type='text' class = 'd' hidden>",
            "<input type='text' class='a&amp;b'>",
            "<InPuT type=checkbox class=a&amp;b data-id=&#65;>",
        ] {
            assert_eq!(
                scan_str(&format!("{first}{second}")).unwrap(),
                scan_str(first).unwrap() + &scan_str(second).unwrap()
            );
        }
        for invalid in [
            "<input type='file'>",
            "<input type='checkbox' class='a' type='text'>",
            "<input type='text' class='a' id='b' id='c'>",
            "<input type='t&#101;xt' class='a'>",
            "<input type='text' class='a' is='custom-input'>",
            "<input type='text' class='a' data-id=",
        ] {
            assert!(!accepts(&format!("{first}{invalid}")), "{invalid}");
        }
    }

    #[test]
    fn text_of_a_newline_then_spaces_is_marked() {
        let marks = |input: &str| {
            let mut tape = RustHtmlFragmentTape::default();
            assert!(scan(input.as_bytes(), &mut tape), "{input:?}");
            tape.operations
                .iter()
                .filter_map(|operation| match operation.kind {
                    AppendText(kind) => Some((operation.length, kind == FragmentStringKind::NewlineThenSpaces)),
                    AppendElement { .. } => None,
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(marks("\n  <br>\n"), [(3, true), (1, true)]);
        assert_eq!(marks("\n  x<br> \n<br>\n\n"), [(4, false), (2, false), (2, false)]);
        assert_eq!(scan_str("\n  caf\u{E9}").unwrap(), "text \"\\n  caf\u{E9}\"~\n");
        for spaces in [14, 15, 16, 17, 31, 32, 33, 40] {
            let indent = format!("\n{}", " ".repeat(spaces));
            let length = indent.len() as u32;
            assert_eq!(
                marks(&format!("{indent}<br>{indent}")),
                [(length, true), (length, true)]
            );
            assert_eq!(marks(&format!("{indent}x<br>")), [(length + 1, false)]);
            assert_eq!(
                scan_str(&format!("<b>{indent}</b>")).unwrap(),
                format!("open #{}\ntext {indent:?}\nclose\n", tag_id!("b").index())
            );
        }
    }

    #[test]
    fn markup_the_tree_builder_takes_as_written_is_accepted() {
        for input in [
            "<br>",
            "<br/>",
            "<input>",
            "<li><ul><li></li></ul></li>",
            "<a><b></b></a><a></a>",
            "<div title='a<b>\"'></div>",
            "<div\n\tclass=''\x0C></div\n>",
        ] {
            assert!(accepts(input), "{input:?}");
        }
    }

    #[test]
    fn markup_for_the_general_parser_is_turned_down() {
        for input in [
            "a &amp;\rb",
            "a\rb",
            "a\0b",
            "<p>x</p>",
            "<my-element></my-element>",
            "<DiV></DiB>",
            "<div>",
            "</div>",
            "<div></span>",
            "<div></di>",
            "<div></divx>",
            "<div></div",
            "<div/>",
            "</br>",
            "<div",
            "<div class='a",
            "<div class=></div>",
            "<div Class='a'></div>",
            "<div class='a' class='b'></div>",
            "<div class='a&amp;\0b'></div>",
            "<div class='a\rb'></div>",
            "<div is='x'></div>",
            "<div customelementregistry></div>",
            "<span customelementregistry=''></span>",
            "<a><b><a></a></b></a>",
            "<button><button></button></button>",
            "<li><li></li></li>",
            "<ul><li><b><li></li></b></li></ul>",
            "<input type='radio'>",
            "<input type>",
            "<!-- comment -->",
        ] {
            assert!(!accepts(input), "{input:?}");
        }
        let too_deep = "<div>".repeat(MAX_OPEN_ELEMENTS + 1) + &"</div>".repeat(MAX_OPEN_ELEMENTS + 1);
        assert!(!accepts(&too_deep));
        assert!(accepts(&too_deep["<div>".len()..too_deep.len() - "</div>".len()]));
    }

    #[test]
    fn character_references_keep_their_context_and_text_node() {
        let div = tag_id!("div").index();
        assert_eq!(
            scan_str("<div title='&notit;' data-id=&#65;>a &notit; &lt;b&gt;&#x1f600;&amp;z</div>").unwrap(),
            format!("open #{div} title!=\"&notit;\" data-id=\"A\"\ntext \"a ¬it; <b>😀&z\"\nclose\n")
        );
        assert_eq!(scan_str("a &amp; b&#65;").unwrap(), "text \"a & bA\"\n");
        assert_eq!(scan_str("水 &bogus; &").unwrap(), "text \"水 &bogus; &\"\n");
        assert_eq!(scan_str("\n   &lt;").unwrap(), "text \"\\n   <\"\n");
    }

    #[test]
    fn unquoted_attribute_values_end_at_whitespace_or_a_greater_than_sign() {
        for space in [" ", "\n", "\t", "\u{c}"] {
            let markup = format!("<a href=/path/?q=1{space}title=水>link</a>");
            assert_eq!(
                scan_str(&markup).unwrap(),
                scan_str("<a href='/path/?q=1' title='水'>link</a>").unwrap()
            );
        }
        for (markup, quoted) in [
            ("<input value=x/>", "<input value='x/'>"),
            ("<input type=checkbox checked>", "<input type='checkbox' checked>"),
            (
                "<div class=a></div><div class=b></div>",
                "<div class='a'></div><div class='b'></div>",
            ),
        ] {
            assert_eq!(scan_str(markup).unwrap(), scan_str(quoted).unwrap());
        }
        for markup in [
            "<input type=text/>",
            "<input type=file>",
            "<div class=x\ry></div>",
            "<div class=x\0y></div>",
            "<input value=x",
        ] {
            assert!(!accepts(markup), "{markup:?}");
        }
    }

    #[test]
    fn tag_names_match_in_any_ascii_case() {
        for (mixed, lowercase) in [
            ("<DIV></div>", "<div></div>"),
            ("<sPaN>x</SPAN>", "<span>x</span>"),
            (
                "<UL><lI><InPuT type='text'><BR></LI></Ul>",
                "<ul><li><input type='text'><br></li></ul>",
            ),
            ("<SeCtIoN>水</sEcTiOn>", "<section>水</section>"),
        ] {
            assert_eq!(scan_str(mixed).unwrap(), scan_str(lowercase).unwrap());
        }
        assert!(!accepts("<A><a></a></A>"));
        assert!(!accepts("<div class='x'></div><DIV CLASS='x'></DIV>"));
        assert!(!accepts("<D\u{149}V></div>"));
        assert!(!accepts("<div></D\u{149}V>"));
    }

    #[test]
    fn supported_tag_names_end_at_a_delimiter() {
        for name in ["s", "span", "strong", "strike", "i", "a", "article", "aside"] {
            for space in ["", " ", "\t", "\n", "\u{c}"] {
                assert!(accepts(&format!("<{name}{space}></{name}>")));
            }
            for suffix in ["0", "x", "-a", "É", "字"] {
                assert!(!accepts(&format!("<{name}{suffix}></{name}{suffix}>")));
            }
            assert!(!accepts(&format!("<{name}")));
        }
        assert!(accepts("<br/>"));
        assert!(!accepts("<bravo/>"));
    }

    #[test]
    fn end_tags_match_their_start_tags_wherever_they_are() {
        // NB: The names are compared a word at a time when there is a word of input after both, and otherwise one
        //     code unit at a time, so each name is tried both with and without more input after it.
        for name in ["b", "li", "nav", "span", "small", "strike", "section"] {
            for padding in ["", "x", "xxxxxxxx"] {
                let uppercase = name.to_ascii_uppercase();
                assert!(accepts(&format!("<{name}></{uppercase}>{padding}")));
                assert!(accepts(&format!("<{uppercase}></{name} >{padding}")));
                assert!(accepts(&format!("<{name}></{name}>{padding}")), "{name:?} {padding:?}");
                assert!(accepts(&format!("<{name}>x</{name}>{padding}")), "{name:?} {padding:?}");
                for position in 0..name.len() {
                    let mut other = name.as_bytes().to_vec();
                    other[position] = if other[position] == b'x' { b'y' } else { b'x' };
                    let other = String::from_utf8(other).unwrap();
                    assert!(!accepts(&format!("<{name}></{other}>{padding}")), "{name:?} {other:?}");
                }
            }
        }
    }

    #[test]
    fn surrogates_are_taken_in_pairs_only() {
        let code_units = |text: &str, surrogate: &[u16]| {
            let mut code_units: Vec<u16> = text.encode_utf16().collect();
            let offset = code_units
                .iter()
                .position(|&code_unit| code_unit == u16::from(b'?'))
                .unwrap();
            code_units.splice(offset..offset + 1, surrogate.iter().copied());
            code_units
        };
        for text in ["a?b", "<div title='a?b'></div>"] {
            assert!(scan_to_text(&code_units(text, &[0xD83D, 0xDE00])).is_some());
            assert!(scan_to_text(&code_units(text, &[0xD83D])).is_none());
            assert!(scan_to_text(&code_units(text, &[0xDE00])).is_none());
            assert!(scan_to_text(&code_units(text, &[0xDE00, 0xD83D])).is_none());
        }
        assert_eq!(
            scan_to_text(&code_units("?", &[0xD83D, 0xDE00])).unwrap(),
            "text \"\u{1F600}\"~\n"
        );
    }

    #[test]
    fn direct_supported_tag_match_agrees_with_tag_set() {
        for &name in SUPPORTED_TAG_NAMES.iter().chain(&[
            "p",
            "table",
            "tr",
            "td",
            "script",
            "style",
            "svg",
            "template",
            "form",
            "select",
            "textarea",
            "img",
            "my-element",
            "",
        ]) {
            let expected = {
                let tag = tag_id_for_name(name.as_bytes());
                (tag != TagId::UNKNOWN && SUPPORTED_TAGS.contains(tag)).then_some(tag)
            };
            assert_eq!(
                supported_tag_for_name(name.as_bytes()).map(|kind| tag_id_for_name(TAG_BYTES[kind as usize])),
                expected,
                "{name}"
            );
            let uppercase = format!("{}>", name.to_ascii_uppercase());
            assert_eq!(
                supported_tag(uppercase.as_bytes()).map(|(kind, length, delimiter)| {
                    (tag_id_for_name(TAG_BYTES[kind as usize]), length, delimiter)
                }),
                expected.map(|tag| (tag, name.len(), b'>')),
                "{name}"
            );
        }
        for (expected_index, &name) in HOT_ATTRIBUTE_NAMES.iter().enumerate() {
            assert_eq!(
                hot_attribute_index(name),
                Some(expected_index),
                "{:?}",
                core::str::from_utf8(name)
            );
            assert!(known_attribute_name(name).is_some(), "{:?}", core::str::from_utf8(name));
        }
        assert!(hot_attribute_index(b"data-id").is_none());
        assert!(known_attribute_name(b"data-id").is_none());
    }
}
