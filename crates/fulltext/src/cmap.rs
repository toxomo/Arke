// Copyright (C) 2026 Koimsurai
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.
// Added in the toxomo/Arke fork: the full-text index.

//! A font's `/ToUnicode` map: what its codes say.
//!
//! A map is a CMap, and lopdf reads CMaps with a parser that wants the whole grammar of one,
//! metadata and all. Maps are written by many tools, and some of what they write is off: of
//! the fonts with a map in one folder of manuals, one in forty had a `CIDSystemInfo` line
//! without its slash, and its map was given up whole, and the font's text with it. So a map
//! is read here for its `bfchar` and `bfrange` sections and nothing else, wherever in it
//! they are, as PDF.js reads them.

use lopdf::Stream;

use crate::pdf::MAX_STREAM;

/// Entries of one kind at most: a map that says more is cut, not believed whole.
const MAX_ENTRIES: usize = 100_000;

/// A `/ToUnicode` map.
pub(crate) struct ToUnicode {
    /// Each `bfchar` entry: its code, code length and count of units packed into a key, and
    /// where its units start in `units`. Sorted by code, one entry to a code.
    chars: Vec<(u64, u32)>,
    /// Each `bfrange` entry, in the order written: its first and last code, their length,
    /// and what they say.
    ranges: Vec<Range>,
    /// The units of every `bfchar` entry, back to back.
    units: Vec<u16>,
    /// The lengths codes have, as bits (`1 << (length - 1)`).
    lengths: u8,
}

/// A `bfrange` entry.
struct Range {
    low: u32,
    high: u32,
    len: u8,
    how: How,
}

/// What the codes of a `bfrange` entry say.
enum How {
    /// One string, its last unit one further for each code after the first.
    Step(Vec<u16>),
    /// One string of a list for each code.
    List(Vec<Vec<u16>>),
}

/// Where what a code says was found.
enum Found<'m> {
    /// A `bfchar` entry's string, or one of a list's.
    Plain(&'m [u16]),
    /// A range's string, with how far its last unit counts up for this code.
    Stepped(&'m [u16], u16),
}

/// The key of a `bfchar` entry: `code`, of `len` bytes, with `count` units.
fn key(code: u32, len: usize, count: usize) -> Option<u64> {
    let (len, count) = (u8::try_from(len).ok()?, u16::try_from(count).ok()?);
    Some(u64::from(code) | u64::from(len) << 32 | u64::from(count) << 40)
}

impl ToUnicode {
    /// The map in `stream`, if it is one and says anything.
    pub(crate) fn read(stream: &Stream) -> Option<Self> {
        Self::parse(&stream.get_plain_content_with_limit(MAX_STREAM).ok()?)
    }

    /// The map in the CMap `bytes`, if it says anything.
    fn parse(bytes: &[u8]) -> Option<Self> {
        let mut map = Self {
            chars: Vec::new(),
            ranges: Vec::new(),
            units: Vec::new(),
            lengths: 0,
        };
        let mut tokens = Tokens::new(bytes);
        // The number before `beginbfchar` or `beginbfrange`: how many entries to read.
        let mut count = None;
        while let Some(token) = tokens.next() {
            match token {
                Token::Word(b"beginbfchar") => {
                    map.chars_of(&mut tokens, count.take().unwrap_or(usize::MAX));
                    count = None;
                }
                Token::Word(b"beginbfrange") => {
                    map.ranges_of(&mut tokens, count.take().unwrap_or(usize::MAX));
                    count = None;
                }
                Token::Word(word) => {
                    count = std::str::from_utf8(word)
                        .ok()
                        .and_then(|word| word.parse().ok());
                }
                _ => {}
            }
        }
        // By code and length, the later of two entries to one code still after the earlier.
        map.chars.sort_by_key(|&(key, _)| key & 0xFF_FFFF_FFFF);
        let mut kept: Vec<(u64, u32)> = Vec::with_capacity(map.chars.len());
        for (at, entry) in map.chars.iter().enumerate() {
            let same_code_next = map
                .chars
                .get(at + 1)
                .is_some_and(|next| next.0 & 0xFF_FFFF_FFFF == entry.0 & 0xFF_FFFF_FFFF);
            if !same_code_next {
                kept.push(*entry);
            }
        }
        map.chars = kept;
        (!map.chars.is_empty() || !map.ranges.is_empty()).then_some(map)
    }

    /// Up to `count` pairs of a `bfchar` section, each a code and what it says.
    fn chars_of(&mut self, tokens: &mut Tokens<'_>, count: usize) {
        for _ in 0..count {
            if self.chars.len() >= MAX_ENTRIES {
                break;
            }
            let (Some(code), Some(says)) = (hex(tokens), hex(tokens)) else {
                break;
            };
            let Some((code, len)) = code_of(&code) else {
                break;
            };
            let units = units_of(&says);
            let Some(key) = key(code, len, units.len()) else {
                break;
            };
            self.lengths |= 1 << (len - 1);
            self.chars
                .push((key, u32::try_from(self.units.len()).unwrap_or(u32::MAX)));
            self.units.extend(units);
        }
    }

    /// Up to `count` entries of a `bfrange` section, each two codes and what they say.
    fn ranges_of(&mut self, tokens: &mut Tokens<'_>, count: usize) {
        for _ in 0..count {
            if self.ranges.len() >= MAX_ENTRIES {
                break;
            }
            let (Some(low), Some(high)) = (hex(tokens), hex(tokens)) else {
                break;
            };
            let (Some((low, len)), Some((high, len_))) = (code_of(&low), code_of(&high)) else {
                break;
            };
            if len != len_ || high < low {
                break;
            }
            // One string, which goes up by one for each code after the first; or a list of
            // strings, one for each code.
            if let Some(first) = hex(tokens) {
                self.ranges.push(Range {
                    low,
                    high,
                    len: u8::try_from(len).unwrap_or(2),
                    how: How::Step(units_of(&first)),
                });
            } else if matches!(tokens.peek(), Some(Token::Open)) {
                tokens.next();
                let mut list = Vec::new();
                while let Some(says) = hex(tokens) {
                    if list.len() >= MAX_ENTRIES {
                        break;
                    }
                    list.push(units_of(&says));
                }
                self.ranges.push(Range {
                    low,
                    high,
                    len: u8::try_from(len).unwrap_or(2),
                    how: How::List(list),
                });
            } else {
                break;
            }
            self.lengths |= 1 << (len - 1);
        }
    }

    /// The shortest length its codes have.
    pub(crate) fn shortest(&self) -> Option<usize> {
        (1..=4).find(|len| self.has_length(*len))
    }

    /// Whether any of its codes has `len` bytes.
    pub(crate) fn has_length(&self, len: usize) -> bool {
        matches!(len, 1..=4) && self.lengths & (1 << (len - 1)) != 0
    }

    /// Whether `code`, of `len` bytes, says anything.
    pub(crate) fn has(&self, code: u32, len: usize) -> bool {
        self.found(code, len).is_some()
    }

    /// What `code`, of `len` bytes, says, added to `out`; `false` if it says nothing.
    pub(crate) fn get(&self, code: u32, len: usize, out: &mut Vec<u16>) -> bool {
        let Some((units, by)) = self.found(code, len).map(|found| match found {
            Found::Plain(units) => (units, 0),
            Found::Stepped(units, by) => (units, by),
        }) else {
            return false;
        };
        out.extend_from_slice(units);
        // A range's string counts up from its first code, in its last unit.
        if by != 0
            && let Some(last) = out.last_mut()
        {
            *last = last.wrapping_add(by);
        }
        true
    }

    fn found(&self, code: u32, len: usize) -> Option<Found<'_>> {
        let Ok(len) = u8::try_from(len) else {
            return None;
        };
        let wanted = u64::from(code) | u64::from(len) << 32;
        let at = self
            .chars
            .partition_point(|&(key, _)| key & 0xFF_FFFF_FFFF < wanted);
        if let Some(&(key, start)) = self.chars.get(at)
            && key & 0xFF_FFFF_FFFF == wanted
        {
            let count = usize::try_from(key >> 40).ok()?;
            let start = usize::try_from(start).ok()?;
            if let Some(units) = self.units.get(start..start + count) {
                return Some(Found::Plain(units));
            }
        }
        self.ranges.iter().rev().find_map(|range| {
            let Range {
                low,
                high,
                len: of,
                how,
            } = range;
            if *of != len || !(*low..=*high).contains(&code) {
                return None;
            }
            let step = u16::try_from(code - low).ok()?;
            Some(match how {
                How::Step(units) => Found::Stepped(units, step),
                How::List(list) => Found::Plain(list.get(usize::from(step))?),
            })
        })
    }
}

/// One token of a CMap.
enum Token<'a> {
    /// A string in angle brackets, as bytes.
    Hex(Vec<u8>),
    /// A keyword, a number, or a name without its slash.
    Word(&'a [u8]),
    /// `[`.
    Open,
    /// `]`.
    Close,
    /// A literal string, or the bracket of a dictionary.
    Other,
}

/// A CMap, as tokens.
struct Tokens<'a> {
    bytes: &'a [u8],
    /// What was read and not taken.
    held: Option<Token<'a>>,
}

impl<'a> Tokens<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, held: None }
    }

    fn next(&mut self) -> Option<Token<'a>> {
        if let Some(token) = self.held.take() {
            return Some(token);
        }
        self.read()
    }

    fn peek(&mut self) -> Option<&Token<'a>> {
        if self.held.is_none() {
            self.held = self.read();
        }
        self.held.as_ref()
    }

    fn read(&mut self) -> Option<Token<'a>> {
        loop {
            while self.bytes.first().is_some_and(u8::is_ascii_whitespace) {
                self.bytes = &self.bytes[1..];
            }
            let (&first, rest) = self.bytes.split_first()?;
            match first {
                // A comment, to the end of its line.
                b'%' => {
                    self.bytes = rest;
                    while self
                        .bytes
                        .first()
                        .is_some_and(|byte| *byte != b'\n' && *byte != b'\r')
                    {
                        self.bytes = &self.bytes[1..];
                    }
                }
                // A string in angle brackets; `<<` opens a dictionary.
                b'<' => {
                    self.bytes = rest;
                    if self.bytes.first() == Some(&b'<') {
                        self.bytes = &self.bytes[1..];
                        return Some(Token::Other);
                    }
                    let end = self.bytes.iter().position(|&byte| byte == b'>')?;
                    let (digits, after) = self.bytes.split_at(end);
                    self.bytes = &after[1..];
                    return Some(Token::Hex(unhex(digits)));
                }
                b'>' => self.bytes = rest,
                b'[' => {
                    self.bytes = rest;
                    return Some(Token::Open);
                }
                b']' => {
                    self.bytes = rest;
                    return Some(Token::Close);
                }
                // A literal string, with its escapes and the strings in it.
                b'(' => {
                    self.bytes = rest;
                    let mut depth = 0usize;
                    while let Some(&byte) = self.bytes.first() {
                        self.bytes = &self.bytes[1..];
                        match byte {
                            b'\\' => self.bytes = self.bytes.get(1..).unwrap_or_default(),
                            b'(' => depth += 1,
                            b')' => {
                                depth = depth.saturating_sub(1);
                                if depth == 0 {
                                    break;
                                }
                            }
                            _ => {}
                        }
                    }
                    return Some(Token::Other);
                }
                // A name: read as the word it is, and passed over.
                b'/' => {
                    self.bytes = rest;
                    return Some(Token::Word(self.word()));
                }
                _ => return Some(Token::Word(self.word())),
            }
        }
    }

    /// The word that starts the map's bytes, and past it.
    fn word(&mut self) -> &'a [u8] {
        let end = self
            .bytes
            .iter()
            .position(|byte| byte.is_ascii_whitespace() || b"<>[]()/%".contains(byte))
            .unwrap_or(self.bytes.len());
        let (word, after) = self.bytes.split_at(end);
        self.bytes = after;
        word
    }
}

/// The next string in angle brackets. A literal string or a dictionary's bracket on the way
/// is passed over; anything else ends the search, and stays to be read.
fn hex(tokens: &mut Tokens<'_>) -> Option<Vec<u8>> {
    loop {
        match tokens.peek() {
            Some(Token::Hex(_)) => {
                if let Token::Hex(bytes) = tokens.next()? {
                    return Some(bytes);
                }
            }
            Some(Token::Other) => {
                tokens.next();
            }
            _ => return None,
        }
    }
}

/// A digit of a hex string.
fn nibble(digit: u8) -> Option<u8> {
    match digit {
        b'0'..=b'9' => Some(digit - b'0'),
        b'a'..=b'f' => Some(digit - b'a' + 10),
        b'A'..=b'F' => Some(digit - b'A' + 10),
        _ => None,
    }
}

/// The bytes a hex string names: two digits to a byte, a last odd one followed by a zero.
fn unhex(digits: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(digits.len() / 2);
    let mut value = 0u8;
    let mut odd = false;
    for digit in digits.iter().filter_map(|&digit| nibble(digit)) {
        value = value * 16 + digit;
        if odd {
            bytes.push(value);
            value = 0;
        }
        odd = !odd;
    }
    if odd {
        bytes.push(value * 16);
    }
    bytes
}

/// A code of one to four bytes.
fn code_of(bytes: &[u8]) -> Option<(u32, usize)> {
    let len = bytes.len();
    (1..=4).contains(&len).then(|| {
        (
            bytes
                .iter()
                .fold(0, |code, &byte| code * 256 + u32::from(byte)),
            len,
        )
    })
}

/// What a string in angle brackets says, as UTF-16 units: two bytes to a unit.
fn units_of(bytes: &[u8]) -> Vec<u16> {
    bytes
        .chunks(2)
        .map(|pair| {
            let high = u16::from(pair[0]);
            pair.get(1)
                .map_or(high << 8, |&low| high << 8 | u16::from(low))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    // A test stops where its own setup fails: that is what these say.
    #![expect(clippy::expect_used, reason = "a test's own setup")]

    use super::*;

    /// The units of what `code`, of two bytes, says through `map`.
    fn says(map: &ToUnicode, code: u32) -> Option<String> {
        let mut units = Vec::new();
        map.get(code, 2, &mut units)
            .then(|| String::from_utf16_lossy(&units))
    }

    #[test]
    fn a_map_is_read_whatever_its_metadata() {
        // As one producer writes it: the name of the system info without its slash, and its
        // dictionary over two lines.
        let map = ToUnicode::parse(
            b"/CIDInit /ProcSet findresource begin\n12 dict begin\nbegincmap\n\
              CIDSystemInfo\n<< /Registry (Adobe)\n/Ordering (UCS) /Supplement 0 >> def\n\
              /CMapName /Adobe-Identity-UCS def\n1 begincodespacerange\n<0000> <FFFF>\nendcodespacerange\n\
              3 beginbfchar\n<0003> <0020>\n% a comment\n<0018> <0032> <0027> <0041>\nendbfchar\n\
              2 beginbfrange\n<0041> <0043> <0061>\n<0050> <0051> [<0021> <0022>]\nendbfrange\n\
              endcmap\nCMapName currentdict /CMap defineresource pop\nend\nend",
        )
        .expect("a map");
        assert_eq!(says(&map, 0x03).as_deref(), Some(" "));
        assert_eq!(says(&map, 0x18).as_deref(), Some("2"));
        assert_eq!(says(&map, 0x27).as_deref(), Some("A"));
        assert_eq!(says(&map, 0x28), None);
        // A range counts up from its first code; a list picks one to a code.
        assert_eq!(says(&map, 0x41).as_deref(), Some("a"));
        assert_eq!(says(&map, 0x43).as_deref(), Some("c"));
        assert_eq!(says(&map, 0x50).as_deref(), Some("!"));
        assert_eq!(says(&map, 0x51).as_deref(), Some("\""));
        assert_eq!(says(&map, 0x52), None);
        assert_eq!(map.shortest(), Some(2));
        assert!(map.has(0x27, 2) && !map.has(0x27, 1));
    }

    #[test]
    fn a_map_with_nothing_to_the_point_is_none() {
        // No sections at all; a section whose count is not kept to.
        assert!(ToUnicode::parse(b"/CIDInit /ProcSet findresource begin\n12 dict begin\nbegincmap\nendcmap\nend\nend").is_none());
        assert!(
            ToUnicode::parse(b"5 beginbfchar\n<0001> <0041>\nendbfchar").is_some_and(|map| says(
                &map, 1
            )
            .as_deref()
                == Some("A"))
        );
        // No `endbfchar`: the next keyword ends the section.
        assert!(
            ToUnicode::parse(b"5 beginbfchar\n<0001> <0041>\nendcmap\n<0002> <0042>")
                .is_some_and(|map| says(&map, 2).is_none())
        );
    }

    #[test]
    fn codes_of_more_than_one_length_are_told_apart() {
        let map = ToUnicode::parse(
            b"2 beginbfchar\n<41> <0061>\n<0041> <0062>\nendbfchar\n1 beginbfrange\n<81 40> <81 41> <4E00>\nendbfrange",
        )
        .expect("a map");
        assert_eq!(says(&map, 0x41).as_deref(), Some("b"));
        let mut units = Vec::new();
        assert!(map.get(0x41, 1, &mut units) && units == [0x61]);
        assert_eq!(says(&map, 0x8140).as_deref(), Some("一"));
        assert_eq!(says(&map, 0x8141).as_deref(), Some("丁"));
        assert_eq!(map.shortest(), Some(1));
    }

    #[test]
    fn written_twice_the_later_entry_is_kept() {
        let map = ToUnicode::parse(
            b"3 beginbfchar\n<0001> <0041>\n<0002> <0042>\n<0001> <0061>\nendbfchar",
        )
        .expect("a map");
        assert_eq!(says(&map, 1).as_deref(), Some("a"));
        assert_eq!(says(&map, 2).as_deref(), Some("B"));
    }

    #[test]
    fn odd_strings_and_escapes_are_read() {
        // Codes of one odd digit, each followed by a zero; a literal string passed over.
        let map =
            ToUnicode::parse(b"2 beginbfchar\n<3> <0041> (a \\) string) <F> <00e9>\nendbfchar")
                .expect("a map");
        let mut units = Vec::new();
        assert!(map.get(0x30, 1, &mut units) && units == [0x41]);
        units.clear();
        assert!(map.get(0xF0, 1, &mut units) && units == [0xE9]);
        assert!(!map.has(0x30, 2));
    }
}
