// Copyright (C) 2026 Koimsurai
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.
// Added in the toxomo/Arke fork: the full-text index.

//! The operators of a PDF content stream, read for those that place and show text.
//!
//! A page of a parts manual draws with a hundred thousand operators, nearly all of them paths.
//! lopdf's reader makes an object of every operand of every one, which was four fifths of the
//! time spent on such a page. This reader goes through the stream once, and makes as little
//! as may be of each operator: its numbers are read as numbers, its name is borrowed from the
//! stream, and whatever follows that isn't text is the walker's to pass over.

use std::borrow::Cow;

/// An operator with what is needed of its operands.
pub(crate) struct Op<'a> {
    /// The operator.
    pub(crate) operator: &'a [u8],
    /// Its operands, in order.
    pub(crate) operands: Vec<Term<'a>>,
}

/// An operand.
pub(crate) enum Term<'a> {
    Number(f32),
    Name(Cow<'a, [u8]>),
    String(Vec<u8>),
    Array(Vec<Self>),
    /// A dictionary, a boolean, or `null`.
    Other,
}

impl<'a> Op<'a> {
    pub(crate) fn new(operator: &'a [u8]) -> Self {
        Self {
            operator,
            operands: Vec::new(),
        }
    }

    /// The operand at `at`, if it's a number.
    pub(crate) fn number(&self, at: usize) -> Option<f32> {
        match self.operands.get(at)? {
            Term::Number(number) => Some(*number),
            _ => None,
        }
    }

    /// The first operand, if it's a name.
    pub(crate) fn name(&self) -> Option<&[u8]> {
        match self.operands.first()? {
            Term::Name(name) => Some(name),
            _ => None,
        }
    }

    /// The last operand, if it's a string: the string of `Tj`, `'` and `"`.
    pub(crate) fn string(&self) -> Option<&[u8]> {
        match self.operands.last()? {
            Term::String(bytes) => Some(bytes),
            _ => None,
        }
    }

    /// The first operand, if it's an array: that of `TJ`.
    pub(crate) fn array(&self) -> Option<&[Term<'a>]> {
        match self.operands.first()? {
            Term::Array(items) => Some(items),
            _ => None,
        }
    }
}

impl Term<'_> {
    /// The operand as a number, if it is one.
    pub(crate) fn number(&self) -> Option<f32> {
        match self {
            Self::Number(number) => Some(*number),
            _ => None,
        }
    }
}

/// A content stream being read.
pub(crate) struct Lexer<'a> {
    bytes: &'a [u8],
    at: usize,
}

/// Ten to the power of `n`.
const POW10: [f32; 19] = [
    1.0, 10.0, 100.0, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11, 1e12, 1e13, 1e14, 1e15, 1e16,
    1e17, 1e18,
];

impl<'a> Lexer<'a> {
    pub(crate) fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, at: 0 }
    }

    /// The next operator, read into `op`; `false` at the end of the stream. An operator read
    /// here is good until the stream's end: `op` holds its name and what its operands borrow.
    pub(crate) fn next(&mut self, op: &mut Op<'a>) -> bool {
        op.operands.clear();
        loop {
            self.space();
            let Some(&byte) = self.bytes.get(self.at) else {
                return false;
            };
            match byte {
                b'+' | b'-' | b'.' | b'0'..=b'9' => {
                    let number = self.number();
                    op.operands.push(Term::Number(number));
                }
                b'/' => {
                    let name = self.name();
                    op.operands.push(Term::Name(name));
                }
                b'(' => {
                    let string = self.literal();
                    op.operands.push(Term::String(string));
                }
                b'<' => {
                    if self.bytes.get(self.at + 1) == Some(&b'<') {
                        self.dictionary();
                        op.operands.push(Term::Other);
                    } else {
                        let string = self.hex();
                        op.operands.push(Term::String(string));
                    }
                }
                b'[' => {
                    let items = self.array();
                    op.operands.push(Term::Array(items));
                }
                // A bracket with nothing to close.
                b']' => self.at += 1,
                _ => {
                    let keyword = self.keyword();
                    match keyword {
                        // Nothing of a word: a stray byte.
                        b"" => self.at += 1,
                        b"true" | b"false" | b"null" => op.operands.push(Term::Other),
                        b"BI" => self.image(),
                        b"ID" | b"EI" => {}
                        operator => {
                            op.operator = operator;
                            return true;
                        }
                    }
                }
            }
        }
    }

    /// The whitespace and the comments before what comes next.
    fn space(&mut self) {
        loop {
            while self.bytes.get(self.at).is_some_and(u8::is_ascii_whitespace) {
                self.at += 1;
            }
            if self.bytes.get(self.at) == Some(&b'%') {
                self.comment();
            } else {
                return;
            }
        }
    }

    /// A comment, to the end of its line.
    fn comment(&mut self) {
        self.at += 1;
        while self
            .bytes
            .get(self.at)
            .is_some_and(|byte| *byte != b'\n' && *byte != b'\r')
        {
            self.at += 1;
        }
    }

    #[expect(clippy::cast_precision_loss, reason = "a code has 18 digits at most")]
    fn number(&mut self) -> f32 {
        let bytes = self.bytes;
        let start = self.at;
        let mut at = start;
        let mut sign = 1.0;
        if matches!(bytes.get(at), Some(b'+' | b'-')) {
            sign = if bytes[at] == b'-' { -1.0 } else { 1.0 };
            at += 1;
        }
        let (mut digits, mut decimals, mut count, mut dot) = (0u64, 0usize, 0usize, false);
        while let Some(&byte) = bytes.get(at) {
            match byte {
                b'0'..=b'9' => {
                    digits = digits * 10 + u64::from(byte - b'0');
                    decimals += usize::from(dot);
                    count += 1;
                    at += 1;
                }
                b'.' if !dot => {
                    dot = true;
                    at += 1;
                }
                _ => break,
            }
        }
        self.at = at;
        let read = if count == 0 {
            0.0
        } else if count < POW10.len() {
            digits as f32 / POW10[decimals]
        } else {
            // Longer than need be: left to the one reader that counts every digit.
            std::str::from_utf8(&bytes[start..at])
                .ok()
                .and_then(|text| text.parse().ok())
                .unwrap_or(0.0)
        };
        sign * read
    }

    /// A name, with its `#` escapes read.
    fn name(&mut self) -> Cow<'a, [u8]> {
        self.at += 1;
        let start = self.at;
        while self.bytes.get(self.at).is_some_and(|byte| regular(*byte)) {
            self.at += 1;
        }
        let raw = &self.bytes[start..self.at];
        if !raw.contains(&b'#') {
            return Cow::Borrowed(raw);
        }
        let mut name = Vec::with_capacity(raw.len());
        let mut at = 0;
        while let Some(&byte) = raw.get(at) {
            if byte == b'#'
                && let Some(escaped) = raw.get(at + 1..at + 3).and_then(|pair| {
                    let (high, low) = (nibble(pair[0])?, nibble(pair[1])?);
                    Some(high * 16 + low)
                })
            {
                name.push(escaped);
                at += 3;
            } else {
                name.push(byte);
                at += 1;
            }
        }
        Cow::Owned(name)
    }

    /// A literal string: what's between its brackets, with its escapes read.
    fn literal(&mut self) -> Vec<u8> {
        let mut string = Vec::new();
        self.at += 1;
        let mut depth = 0usize;
        while let Some(&byte) = self.bytes.get(self.at) {
            self.at += 1;
            match byte {
                b'\\' => {
                    let Some(&escaped) = self.bytes.get(self.at) else {
                        break;
                    };
                    self.at += 1;
                    match escaped {
                        b'n' => string.push(b'\n'),
                        b'r' => string.push(b'\r'),
                        b't' => string.push(b'\t'),
                        b'b' => string.push(0x08),
                        b'f' => string.push(0x0c),
                        b'\n' => {}
                        b'\r' => {
                            // One line's end, of either kind.
                            if self.bytes.get(self.at) == Some(&b'\n') {
                                self.at += 1;
                            }
                        }
                        b'0'..=b'7' => {
                            let mut value = u16::from(escaped - b'0');
                            for _ in 0..2 {
                                match self.bytes.get(self.at) {
                                    Some(digit @ b'0'..=b'7') => {
                                        value = value * 8 + u16::from(digit - b'0');
                                        self.at += 1;
                                    }
                                    _ => break,
                                }
                            }
                            string.push(u8::try_from(value & 0xFF).unwrap_or(0));
                        }
                        other => string.push(other),
                    }
                }
                b'(' => {
                    depth += 1;
                    string.push(byte);
                }
                b')' => {
                    if depth == 0 {
                        return string;
                    }
                    depth -= 1;
                    string.push(byte);
                }
                b'\r' => {
                    if self.bytes.get(self.at) == Some(&b'\n') {
                        self.at += 1;
                    }
                    string.push(b'\n');
                }
                other => string.push(other),
            }
        }
        string
    }

    /// A string in angle brackets, as bytes.
    fn hex(&mut self) -> Vec<u8> {
        self.at += 1;
        let mut string = Vec::new();
        let mut high = None;
        while let Some(&byte) = self.bytes.get(self.at) {
            self.at += 1;
            if byte == b'>' {
                break;
            }
            if let Some(digit) = nibble(byte) {
                match high.take() {
                    Some(high) => string.push(high * 16 + digit),
                    None => high = Some(digit),
                }
            }
        }
        // A last digit alone names a byte with a zero after it.
        if let Some(high) = high {
            string.push(high * 16);
        }
        string
    }

    /// An array: what is between its brackets, nested ones included.
    fn array(&mut self) -> Vec<Term<'a>> {
        self.at += 1;
        let mut items = Vec::new();
        loop {
            self.space();
            let Some(&byte) = self.bytes.get(self.at) else {
                return items;
            };
            match byte {
                b']' => {
                    self.at += 1;
                    return items;
                }
                b'+' | b'-' | b'.' | b'0'..=b'9' => {
                    let number = self.number();
                    items.push(Term::Number(number));
                }
                b'/' => {
                    let name = self.name();
                    items.push(Term::Name(name));
                }
                b'(' => {
                    let string = self.literal();
                    items.push(Term::String(string));
                }
                b'<' => {
                    if self.bytes.get(self.at + 1) == Some(&b'<') {
                        self.dictionary();
                        items.push(Term::Other);
                    } else {
                        let string = self.hex();
                        items.push(Term::String(string));
                    }
                }
                b'[' => {
                    let inner = self.array();
                    items.push(Term::Array(inner));
                }
                _ => {
                    let keyword = self.keyword();
                    if keyword.is_empty() {
                        self.at += 1;
                    }
                }
            }
        }
    }

    /// A dictionary, from one bracket to the other.
    fn dictionary(&mut self) {
        let mut depth = 0usize;
        while let Some(&byte) = self.bytes.get(self.at) {
            match byte {
                b'<' if self.bytes.get(self.at + 1) == Some(&b'<') => {
                    depth += 1;
                    self.at += 2;
                }
                b'>' if self.bytes.get(self.at + 1) == Some(&b'>') => {
                    depth = depth.saturating_sub(1);
                    self.at += 2;
                    if depth == 0 {
                        return;
                    }
                }
                // A string in the way is passed over whole: it may hold a bracket.
                b'(' => {
                    self.literal();
                }
                b'<' => {
                    self.hex();
                }
                b'%' => self.comment(),
                _ => self.at += 1,
            }
        }
    }

    /// An inline image: its dictionary, its data, and the `EI` after it.
    fn image(&mut self) {
        loop {
            self.space();
            if self.bytes.get(self.at) == Some(&b'<') {
                if self.bytes.get(self.at + 1) == Some(&b'<') {
                    self.dictionary();
                } else {
                    self.hex();
                }
                continue;
            }
            match self.keyword() {
                b"ID" => break,
                b"" => {
                    if self.bytes.get(self.at).is_none() {
                        return;
                    }
                    self.at += 1;
                }
                _ => {}
            }
        }
        // One whitespace character, or one line's end, and the data.
        if self.bytes.get(self.at) == Some(&b'\r') && self.bytes.get(self.at + 1) == Some(&b'\n') {
            self.at += 2;
        } else if self.bytes.get(self.at).is_some_and(u8::is_ascii_whitespace) {
            self.at += 1;
        }
        // `EI` ends the data when it stands as a word of its own, as far as can be told.
        while self.at < self.bytes.len() {
            let word = self.bytes.get(self.at..self.at + 2) == Some(b"EI")
                && self
                    .bytes
                    .get(self.at.wrapping_sub(1))
                    .is_none_or(u8::is_ascii_whitespace)
                && self
                    .bytes
                    .get(self.at + 2)
                    .is_none_or(|byte| byte.is_ascii_whitespace() || b"()<>[]{}/%".contains(byte));
            if word {
                self.at += 2;
                return;
            }
            self.at += 1;
        }
    }

    /// A keyword: the regular characters from here to the next blank or delimiter.
    fn keyword(&mut self) -> &'a [u8] {
        let start = self.at;
        while self.bytes.get(self.at).is_some_and(|byte| regular(*byte)) {
            self.at += 1;
        }
        &self.bytes[start..self.at]
    }
}

/// Whether `byte` is part of a keyword or a name: neither whitespace nor a delimiter.
fn regular(byte: u8) -> bool {
    !byte.is_ascii_whitespace() && !b"()<>[]{}/%".contains(&byte)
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

#[cfg(test)]
mod tests {
    use super::*;

    /// The operators of a content stream, as `(operator, operands)` in short form.
    fn read(content: &[u8]) -> Vec<(String, String)> {
        let mut lexer = Lexer::new(content);
        let mut op = Op::new(b"");
        let mut read = Vec::new();
        while lexer.next(&mut op) {
            let operands: Vec<String> = op
                .operands
                .iter()
                .map(|operand| match operand {
                    Term::Number(number) => format!("{number}"),
                    Term::Name(name) => format!("/{}", String::from_utf8_lossy(name)),
                    Term::String(bytes) => format!("({})", String::from_utf8_lossy(bytes)),
                    Term::Array(items) => {
                        let items: Vec<String> = items
                            .iter()
                            .map(|item| match item {
                                Term::Number(number) => format!("{number}"),
                                Term::String(bytes) => {
                                    format!("({})", String::from_utf8_lossy(bytes))
                                }
                                _ => String::from("?"),
                            })
                            .collect();
                        format!("[{}]", items.join(" "))
                    }
                    Term::Other => String::from("<<>>"),
                })
                .collect();
            read.push((
                String::from_utf8_lossy(op.operator).into_owned(),
                operands.join(" "),
            ));
        }
        read
    }

    #[test]
    fn numbers_names_and_strings_are_read() {
        assert_eq!(
            read(b"72 700 Td /F#31 12.5 Tf +3 -0.50 .25 Tc (a\\(b\\)c) Tj <41 42> Tj"),
            [
                ("Td".to_owned(), "72 700".to_owned()),
                ("Tf".to_owned(), "/F1 12.5".to_owned()),
                ("Tc".to_owned(), "3 -0.5 0.25".to_owned()),
                ("Tj".to_owned(), "(a(b)c)".to_owned()),
                ("Tj".to_owned(), "(AB)".to_owned()),
            ]
        );
    }

    #[test]
    fn the_rest_is_read_as_what_it_is() {
        // A graphics state, a dash, a comment, paths, a marked-content dictionary: all read,
        // for the walker to pass over.
        assert_eq!(
            read(
                b"q /GS0 gs 0.5 w [3 2] 0 d 1 0 0 1 5 5 cm % a comment\n\
                  0 0 m 10 10 l 5 5 5 5 5 5 c h f* << /MCID 0 >> BDC EMC \
                  BT /F1 1 Tf 0 0 Td (x) Tj ET Q true false null"
            ),
            [
                ("q".to_owned(), String::new()),
                ("gs".to_owned(), "/GS0".to_owned()),
                ("w".to_owned(), "0.5".to_owned()),
                ("d".to_owned(), "[3 2] 0".to_owned()),
                ("cm".to_owned(), "1 0 0 1 5 5".to_owned()),
                ("m".to_owned(), "0 0".to_owned()),
                ("l".to_owned(), "10 10".to_owned()),
                ("c".to_owned(), "5 5 5 5 5 5".to_owned()),
                ("h".to_owned(), String::new()),
                ("f*".to_owned(), String::new()),
                ("BDC".to_owned(), "<<>>".to_owned()),
                ("EMC".to_owned(), String::new()),
                ("BT".to_owned(), String::new()),
                ("Tf".to_owned(), "/F1 1".to_owned()),
                ("Td".to_owned(), "0 0".to_owned()),
                ("Tj".to_owned(), "(x)".to_owned()),
                ("ET".to_owned(), String::new()),
                ("Q".to_owned(), String::new()),
            ]
        );
    }

    #[test]
    fn an_array_holds_its_strings_and_its_numbers() {
        assert_eq!(
            read(b"[(Hello) -400 (World) 12.5 [/nested] << /A 1 >>] TJ"),
            [(
                "TJ".to_owned(),
                "[(Hello) -400 (World) 12.5 ? ?]".to_owned()
            )]
        );
    }

    #[test]
    fn an_inline_image_is_stepped_over() {
        assert_eq!(
            read(b"BI /W 1 /H 1 /BPC 8 ID \x00\xffEI\x00 more EI BT (x) Tj ET"),
            [
                ("BT".to_owned(), String::new()),
                ("Tj".to_owned(), "(x)".to_owned()),
                ("ET".to_owned(), String::new())
            ]
        );
        // A binary `EI` inside the data is not the end of it, as far as can be told.
        assert_eq!(
            read(b"BI /W 2 /H 2 ID \x00\x01EI\x02\x03 EI (x) Tj"),
            [("Tj".to_owned(), "(x)".to_owned())]
        );
    }

    #[test]
    fn escapes_are_read_as_the_spec_says() {
        // An octal escape, a line's end written after a backslash, and a lone digit naming a
        // byte with a zero after it.
        assert_eq!(
            read(b"(a\\nb\\101\\102 \\\nc) Tj <F> Tj"),
            [
                ("Tj".to_owned(), "(a\nbAB c)".to_owned()),
                ("Tj".to_owned(), "(\u{fffd})".to_owned())
            ]
        );
    }

    #[test]
    fn a_stream_cut_short_still_gives_what_was_whole() {
        // A string the stream ends inside is read to its end, and ends there: no going on.
        assert_eq!(
            read(b"BT (whole) Tj (cut of"),
            [
                ("BT".to_owned(), String::new()),
                ("Tj".to_owned(), "(whole)".to_owned())
            ]
        );
    }
}
