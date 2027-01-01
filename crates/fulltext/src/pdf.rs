// Copyright (C) 2026 Koimsurai
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.
// Added in the toxomo/Arke fork: the full-text index.

//! The text of a PDF's pages, read where it is placed.
//!
//! Arke's own reader (`arke_core::pdf_text`) follows text down the page and tells lines apart
//! by their height. A file that places each word at its own position, as many manuals are made,
//! comes out of it run together (`Updatedthemanual`). This reader keeps the text matrix, so it
//! knows where one string ends and the next begins: a gap as wide as a space is one.
//!
//! - How far a glyph carries comes from its font: `/Widths`, or the `/W` of a CID font's
//!   descendant.
//! - Codes are decoded through the font's [`ToUnicode`] map, read for what it says of them
//!   ([`crate::cmap`]); where a map says nothing, as lopdf reads the font's encoding. A CID
//!   font without a map has glyph numbers, not characters: its text is left out, not put in
//!   as noise.
//! - A file whose cross-reference table is broken is read again with the table rebuilt from the
//!   objects in the file, as other readers do.
//! - Text comes in the order the file draws it in; a change of line is a new line.

use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;

use lopdf::dictionary;
use lopdf::{Dictionary, Document, Encoding, LoadOptions, Object, ObjectId};
use unicode_normalization::UnicodeNormalization as _;

use crate::cmap::ToUnicode;
use crate::content::{Lexer, Op, Term};
use crate::tokenize::is_cjk;

/// Largest PDF read.
pub const MAX_FILE: u64 = 256 * 1024 * 1024;
/// Bytes any one stream (content, form) may decompress to.
pub(crate) const MAX_STREAM: usize = 32 * 1024 * 1024;
/// Forms followed into one another.
const MAX_FORM_DEPTH: usize = 8;
/// Operators between two polls of `stop`.
const STOP_EVERY: usize = 4096;
/// A gap wider than this share of the font's height is a space.
const SPACE: f32 = 0.12;
/// Between two CJK characters, as they are often tracked apart on purpose.
const CJK_SPACE: f32 = 0.5;
/// A move of the baseline by more than this share of the font's height starts a new line.
const NEW_LINE: f32 = 0.5;
/// Two strings drawn within this share of the font's height of one another are at one place.
const SAME: f32 = 0.05;
/// A glyph's width, in thousandths of the text space unit, when its font says nothing.
const GUESS_WIDTH: f32 = 500.0;
/// What stands in for a unit that is no character.
const REPLACEMENT: char = '\u{fffd}';

/// Why a PDF's pages couldn't be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadError {
    /// Not a PDF, too large, or broken past reading.
    Unreadable,
    /// It needs a password.
    Encrypted,
    /// `stop` fired.
    Stopped,
}

/// Where a glyph is on a page: from its left edge `x` and its bottom `y`, `w` wide and `h` tall,
/// in the page's points, up from the page's bottom-left corner.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    /// Its left edge.
    pub x: f32,
    /// Its bottom.
    pub y: f32,
    /// How wide it is.
    pub w: f32,
    /// How tall it is.
    pub h: f32,
}

impl Rect {
    /// This one and `other` as one.
    fn with(self, other: Self) -> Self {
        let (x, y) = (self.x.min(other.x), self.y.min(other.y));
        Self {
            x,
            y,
            w: (self.x + self.w).max(other.x + other.w) - x,
            h: (self.y + self.h).max(other.y + other.h) - y,
        }
    }

    /// How far `other` is from this one, edge to edge: 0 where they touch or overlap.
    fn gap(self, other: Self) -> f32 {
        let across = (self.x - other.x - other.w)
            .max(other.x - self.x - self.w)
            .max(0.0);
        let along = (self.y - other.y - other.h)
            .max(other.y - self.y - self.h)
            .max(0.0);
        (across * across + along * along).sqrt()
    }
}

/// One page of a PDF with where each character of its text is drawn, to show a search hit
/// where it is: the page as a viewer shows it, cropped and turned.
#[derive(Debug, PartialEq)]
pub struct PageText {
    /// The page's text, composed as the index keeps it: a `spots` entry for each character.
    text: String,
    /// For each character of `text`, where its glyph is in the page's points; `None` for a
    /// space or a line break the reader put in.
    spots: Vec<Option<Rect>>,
    /// The part of the page that is shown.
    crop: Rect,
    /// How far the page is turned to be shown: clockwise, in degrees.
    turn: u16,
}

impl PageText {
    /// The page's text, composed as the index keeps it.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// The part of the page that is shown, in its points, and how far it is turned to be
    /// shown: clockwise, in degrees.
    pub fn frame(&self) -> (Rect, u16) {
        (self.crop, self.turn)
    }

    /// Where `needle` is on the page, as it is shown: each place a rectangle or a few, for a
    /// phrase over the end of a line, from 0 to 1 across the page and down it. Whether a
    /// character is the needle's is asked as a search asks it: of the lower case.
    pub fn hits(&self, needle: &str) -> Vec<Rect> {
        let fold = |c: char| crate::tokenize::lower(c).unwrap_or(c);
        let needle: Vec<char> = needle.nfkc().map(fold).collect();
        let text: Vec<char> = self.text.chars().map(fold).collect();
        let mut found = Vec::new();
        if needle.is_empty() || needle.len() > text.len() {
            return found;
        }
        let mut from = 0;
        while let Some(at) = text[from..].windows(needle.len()).position(|w| w == needle) {
            let at = from + at;
            found.extend(self.runs(at..at + needle.len()));
            from = at + needle.len();
        }
        found
    }

    /// The characters in `range` as they are drawn: a rectangle for each run of glyphs that
    /// touch, on the page as shown.
    fn runs(&self, range: Range<usize>) -> Vec<Rect> {
        let mut runs: Vec<Rect> = Vec::new();
        for &spot in self.spots[range].iter().flatten() {
            // The glyphs of a word touch, or nearly; another word, or another line, is off.
            let touches = runs
                .last()
                .is_some_and(|last| last.gap(spot) <= 0.5 * last.h.max(spot.h));
            if touches && let Some(last) = runs.last_mut() {
                *last = last.with(spot);
            } else {
                runs.push(spot);
            }
        }
        runs.into_iter().filter_map(|run| self.shown(run)).collect()
    }

    /// A rectangle of the page's points in the page as shown: across it and down it, each from
    /// 0 to 1; `None` for what isn't shown of the page.
    fn shown(&self, rect: Rect) -> Option<Rect> {
        let Rect { x, y, w, h } = rect;
        let (x0, y0) = (self.crop.x, self.crop.y);
        let (x1, y1) = (x0 + self.crop.w, y0 + self.crop.h);
        // Clipped to what is shown.
        let (left, bottom) = (x.max(x0), y.max(y0));
        let (right, top) = ((x + w).min(x1), (y + h).min(y1));
        if left >= right || bottom >= top {
            return None;
        }
        let (wide, tall) = (x1 - x0, y1 - y0);
        // A corner as shown: across and down, in points, from the corner of the part shown.
        // A quarter turn clockwise takes the page's bottom edge to its shown left, and one the
        // other way takes its left edge to its shown bottom.
        let shown = |across: f32, up: f32| match self.turn {
            90 => (up, across),
            180 => (wide - across, up),
            270 => (tall - up, wide - across),
            _ => (across, tall - up),
        };
        let ((al, dl), (ar, dr)) = (shown(left - x0, bottom - y0), shown(right - x0, top - y0));
        let (left, right) = (al.min(ar), al.max(ar));
        let (top, bottom) = (dl.min(dr), dl.max(dr));
        // The page on its side is shown wider than tall.
        let (wide, tall) = if self.turn.is_multiple_of(180) {
            (wide, tall)
        } else {
            (tall, wide)
        };
        Some(Rect {
            x: left / wide,
            y: top / tall,
            w: (right - left) / wide,
            h: (bottom - top) / tall,
        })
    }
}

/// An affine matrix as PDFs write them: a row vector `[x y 1]` times `[a b c d e f]`.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Matrix {
    a: f32,
    b: f32,
    c: f32,
    d: f32,
    e: f32,
    f: f32,
}

impl Matrix {
    const IDENTITY: Self = Self {
        a: 1.0,
        b: 0.0,
        c: 0.0,
        d: 1.0,
        e: 0.0,
        f: 0.0,
    };

    fn translate(x: f32, y: f32) -> Self {
        Self {
            e: x,
            f: y,
            ..Self::IDENTITY
        }
    }

    /// This one, then `next`.
    fn then(self, next: Self) -> Self {
        Self {
            a: self.a * next.a + self.b * next.c,
            b: self.a * next.b + self.b * next.d,
            c: self.c * next.a + self.d * next.c,
            d: self.c * next.b + self.d * next.d,
            e: self.e * next.a + self.f * next.c + next.e,
            f: self.e * next.b + self.f * next.d + next.f,
        }
    }

    /// Where `(x, y)` of this space is in the next one.
    fn apply(self, x: f32, y: f32) -> (f32, f32) {
        (
            self.a * x + self.c * y + self.e,
            self.b * x + self.d * y + self.f,
        )
    }

    /// How long one unit along this matrix's `y` is, in the next space.
    fn height(self) -> f32 {
        (self.b * self.b + self.d * self.d).sqrt()
    }
}

/// How far each glyph carries, in thousandths of the text space unit.
#[derive(Clone, Debug, PartialEq)]
enum Widths {
    /// A simple font: by code, from `FirstChar` on.
    Simple {
        first: u32,
        widths: Vec<f32>,
        default: f32,
    },
    /// A CID font: `/W`'s ranges, each code in one as wide.
    Cid {
        ranges: Vec<(u32, u32, f32)>,
        default: f32,
    },
}

impl Widths {
    fn of(&self, code: u32) -> f32 {
        match self {
            Self::Simple {
                first,
                widths,
                default,
            } => usize::try_from(code.saturating_sub(*first))
                .ok()
                .and_then(|at| widths.get(at).copied())
                .unwrap_or(*default),
            Self::Cid { ranges, default } => ranges
                .iter()
                .find(|(from, to, _)| code >= *from && code <= *to)
                .map_or(*default, |(_, _, width)| *width),
        }
    }
}

/// A font, as far as placing and decoding its text goes.
struct Font<'a> {
    /// The font's `/ToUnicode` map, when it has one that says anything.
    map: Option<ToUnicode>,
    /// How codes the map says nothing of are read.
    rest: Rest<'a>,
    /// How many bytes a code has.
    code_len: usize,
    widths: Widths,
}

/// How a font's codes are read where its `/ToUnicode` map says nothing.
enum Rest<'a> {
    /// Through a one-byte encoding, with its `/Differences`.
    Bytes(Encoding<'a>),
    /// As UTF-16: the two predefined CMaps whose codes are Unicode.
    Utf16,
    /// As the numbers of the glyphs of Arial: a font embedded whole whose codes say nothing
    /// else still has its glyphs where every TrueType font's printable ASCII is.
    Glyphs,
    /// Not at all: they are glyph numbers.
    Nothing,
}

impl<'a> Font<'a> {
    fn new(doc: &'a Document, dict: &'a Dictionary) -> Self {
        let map = dict
            .get_deref(b"ToUnicode", doc)
            .ok()
            .and_then(|to| to.as_stream().ok())
            .and_then(ToUnicode::read);
        // The map goes first; what it says nothing of is read as lopdf reads a simple font's
        // encoding, with its `/Differences`.
        if !dict
            .get(b"Subtype")
            .and_then(Object::as_name)
            .is_ok_and(|subtype| subtype == b"Type0")
        {
            let rest = if numbered_glyphs(dict) {
                Rest::Nothing
            } else {
                dict.get_font_encoding_with_limit(doc, MAX_STREAM)
                    .ok()
                    .map_or(Rest::Nothing, Rest::Bytes)
            };
            return Self {
                map,
                rest,
                code_len: 1,
                widths: simple_widths(doc, dict),
            };
        }
        // An Identity encoding has two-byte codes, whatever its map says; any other is asked
        // of its map, and has two-byte codes when it says nothing.
        let identity = encoded(dict, &[b"Identity-H", b"Identity-V"]);
        let code_len = match (&map, identity) {
            (Some(map), false) => map.shortest().unwrap_or(2),
            _ => 2,
        };
        let rest = if encoded(dict, &[b"UniGB-UCS2-H", b"UniGB-UTF16-H"]) {
            Rest::Utf16
        } else if identity && map.is_none() && arial_whole(doc, dict) {
            Rest::Glyphs
        } else {
            Rest::Nothing
        };
        Self {
            map,
            rest,
            code_len,
            widths: cid_widths(doc, dict),
        }
    }

    /// The first code in `bytes`, and how many bytes it takes. A map that has nothing for a
    /// code this long may be written for an encoding whose codes are of more than one length:
    /// the longer ones are tried next.
    fn code(&self, bytes: &[u8]) -> Option<(u32, usize)> {
        if bytes.len() < self.code_len {
            return None;
        }
        let value = |len: usize| {
            bytes[..len]
                .iter()
                .fold(0, |value, &byte| value * 256 + u32::from(byte))
        };
        let Some(map) = &self.map else {
            return Some((value(self.code_len), self.code_len));
        };
        for len in self.code_len..=4 {
            if bytes.len() < len || !map.has_length(len) {
                continue;
            }
            let code = value(len);
            if map.has(code, len) {
                return Some((code, len));
            }
        }
        // Mapped by nothing: a code of its own length, which the map says nothing of.
        Some((value(self.code_len), self.code_len))
    }

    /// How far `code` carries, in the text space unit.
    fn advance(&self, code: u32) -> f32 {
        self.widths.of(code) / 1000.0
    }

    /// What `code`, of `len` bytes, says, as UTF-16; nothing when it can't be read.
    fn decode(&self, code: u32, len: usize, out: &mut Vec<u16>) {
        if self.map.as_ref().is_some_and(|map| map.get(code, len, out)) {
            return;
        }
        match &self.rest {
            Rest::Bytes(encoding) => {
                let bytes = code.to_be_bytes();
                let mut text = String::new();
                let _ = encoding.write_to_string(&bytes[4 - len..], &mut text);
                out.extend(text.encode_utf16());
            }
            Rest::Utf16 => {
                if let Ok(unit) = u16::try_from(code) {
                    out.push(unit);
                }
            }
            Rest::Glyphs => {
                // The glyph that follows `.notdef`, `.null` and `nonmarkingreturn` is the
                // space, and the printable ASCII goes on from there in its order.
                if let Ok(code) = u8::try_from(code)
                    && (3..=97).contains(&code)
                {
                    out.push(u16::from(code - 3 + b' '));
                }
            }
            Rest::Nothing => {}
        }
    }
}

/// Whether a simple font's codes are the numbers of a subset's glyphs, which say nothing. As a
/// CAD program's PDF driver writes them: the font embedded as a subset, with no map and no
/// encoding, and its first code below the space a character code starts at. Read as the
/// standard encoding, they would come out as characters that aren't there.
fn numbered_glyphs(font: &Dictionary) -> bool {
    if font.has(b"ToUnicode") || font.has(b"Encoding") {
        return false;
    }
    let subset = font
        .get(b"BaseFont")
        .ok()
        .and_then(|base| base.as_name().ok())
        .is_some_and(|base| base.contains(&b'+'));
    let first = font
        .get(b"FirstChar")
        .ok()
        .and_then(|first| first.as_i64().ok());
    subset && first.is_none_or(|first| first < i64::from(b' '))
}

/// Whether the font is Arial embedded whole. Its codes, which say nothing else, are then the
/// numbers of Arial's glyphs, in the order they have in every TrueType font for the printable
/// ASCII. One parts list was made this way, with no map for its fonts: PDF.js reads it as the
/// numbers themselves.
fn arial_whole(doc: &Document, font: &Dictionary) -> bool {
    let base = font
        .get(b"BaseFont")
        .ok()
        .and_then(|base| base.as_name().ok())
        .unwrap_or_default();
    // The subset's tag goes: `ABCDEF+Arial-BoldMT`.
    let name = base
        .iter()
        .rposition(|&byte| byte == b'+')
        .and_then(|at| base.get(at + 1..))
        .unwrap_or(base);
    // And the rest of the name: `Arial-BoldMT`, `Arial,Bold`.
    let family = name
        .split(|&byte| byte == b'-' || byte == b',')
        .next()
        .unwrap_or_default();
    if ![b"arial".as_slice(), b"arialmt", b"arialnarrow"]
        .iter()
        .any(|known| family.eq_ignore_ascii_case(known))
    {
        return false;
    }
    let Some(descendant) = descendant(doc, font) else {
        return false;
    };
    // Glyph numbers that stand for outlines of their own: not mapped on to others.
    let own = match descendant.get(b"CIDToGIDMap") {
        Ok(Object::Name(name)) => name == b"Identity",
        Err(_) => true,
        _ => false,
    };
    let program = descendant
        .get_deref(b"FontDescriptor", doc)
        .ok()
        .and_then(|described| described.as_dict().ok())
        .and_then(|described| described.get(b"FontFile2").ok())
        .and_then(|file| file.as_reference().ok())
        .and_then(|id| doc.get_object(id).ok())
        .and_then(|object| object.as_stream().ok())
        .and_then(|stream| stream.get_plain_content_with_limit(MAX_STREAM).ok());
    own && program.is_some_and(|program| glyphs_in(&program) >= 258)
}

/// How many glyphs the TrueType program has, from its `maxp` table; 0 if it has none.
fn glyphs_in(program: &[u8]) -> u32 {
    let Some(header) = program.get(..12) else {
        return 0;
    };
    let u16_at = |bytes: &[u8]| u16::from_be_bytes([bytes[0], bytes[1]]);
    let u32_at = |bytes: &[u8]| u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    for table in 0..u16_at(&header[4..]) {
        let Some(entry) = program
            .get(12 + usize::from(table) * 16..)
            .and_then(|rest| rest.get(..16))
        else {
            break;
        };
        if &entry[..4] == b"maxp" {
            let start = u32_at(&entry[8..]) as usize;
            let Some(maxp) = program.get(start..).and_then(|rest| rest.get(..6)) else {
                break;
            };
            // Version 1.0 counts its glyphs from the fourth byte on, 0.5 (CFF outlines) from
            // the second.
            let at = if u32_at(maxp) == 0x0000_5000 { 2 } else { 4 };
            return u32::from(u16_at(&maxp[at..]));
        }
    }
    0
}

/// Whether the font's `/Encoding` is one of `names`.
fn encoded(font: &Dictionary, names: &[&[u8]]) -> bool {
    font.get(b"Encoding")
        .and_then(Object::as_name)
        .is_ok_and(|name| names.contains(&name))
}

/// A simple font's `/Widths`, and what a code outside them carries.
fn simple_widths(doc: &Document, font: &Dictionary) -> Widths {
    let widths = match font.get(b"Widths").ok() {
        Some(Object::Array(items)) => items
            .iter()
            .map(|item| item.as_float().unwrap_or(0.0))
            .collect(),
        _ => Vec::new(),
    };
    let missing = match font.get(b"FontDescriptor").ok() {
        Some(Object::Reference(id)) => doc
            .get_dictionary(*id)
            .ok()
            .and_then(|described| described.get(b"MissingWidth").ok())
            .and_then(|width| width.as_float().ok()),
        Some(Object::Dictionary(described)) => described
            .get(b"MissingWidth")
            .ok()
            .and_then(|width| width.as_float().ok()),
        _ => None,
    };
    let first = font
        .get(b"FirstChar")
        .ok()
        .and_then(|first| first.as_i64().ok())
        .and_then(|first| u32::try_from(first).ok())
        .unwrap_or(0);
    Widths::Simple {
        first,
        widths,
        default: missing.unwrap_or(GUESS_WIDTH),
    }
}

/// A Type0 font's descendant: its dictionary, resolved.
fn descendant(doc: &Document, font: &Dictionary) -> Option<Dictionary> {
    let first = match font.get(b"DescendantFonts").ok()? {
        Object::Reference(id) => match doc.get_object(*id).ok()? {
            Object::Array(items) => items.first().cloned(),
            _ => None,
        },
        Object::Array(items) => items.first().cloned(),
        _ => None,
    };
    match first? {
        Object::Reference(id) => doc.get_dictionary(id).ok().cloned(),
        Object::Dictionary(dict) => Some(dict),
        _ => None,
    }
}

/// A Type0 font's descendant's `/W` and `/DW`.
fn cid_widths(doc: &Document, font: &Dictionary) -> Widths {
    let Some(descendant) = descendant(doc, font) else {
        return Widths::Cid {
            ranges: Vec::new(),
            default: 1000.0,
        };
    };
    let default = descendant
        .get(b"DW")
        .ok()
        .and_then(|width| width.as_float().ok())
        .unwrap_or(1000.0);
    let ranges = match descendant.get(b"W").ok() {
        Some(Object::Reference(id)) => doc
            .get_object(*id)
            .ok()
            .and_then(|listed| listed.as_array().ok())
            .map(|items| cid_ranges(items)),
        Some(Object::Array(items)) => Some(cid_ranges(items)),
        _ => None,
    }
    .unwrap_or_default();
    Widths::Cid { ranges, default }
}

/// `/W` as ranges: `c [w …]`, or `c c w`.
fn cid_ranges(items: &[Object]) -> Vec<(u32, u32, f32)> {
    let code = |object: &Object| {
        object
            .as_i64()
            .ok()
            .and_then(|code| u32::try_from(code).ok())
    };
    let mut out = Vec::new();
    let mut at = 0;
    while let Some(first) = items.get(at).and_then(code) {
        match items.get(at + 1) {
            Some(Object::Array(widths)) => {
                for (step, width) in widths.iter().enumerate() {
                    if let (Ok(step), Ok(width)) = (u32::try_from(step), width.as_float()) {
                        let code = first.saturating_add(step);
                        out.push((code, code, width));
                    }
                }
                at += 2;
            }
            Some(last) => {
                if let (Some(last), Some(width)) = (
                    code(last),
                    items.get(at + 2).and_then(|width| width.as_float().ok()),
                ) {
                    out.push((first, last, width));
                }
                at += 3;
            }
            None => break,
        }
    }
    out
}

/// The text state a form's content starts from, and that the page goes on with after it.
#[derive(Clone)]
struct State<'a> {
    /// From the page's space to the page.
    ctm: Matrix,
    /// Saved by `q`, for `Q`.
    saved: Vec<Matrix>,
    /// The text matrix, and the one at the start of the line.
    tm: Matrix,
    tlm: Matrix,
    size: f32,
    char_spacing: f32,
    word_spacing: f32,
    /// `/Tz`, in percent.
    scale: f32,
    leading: f32,
    font: Option<Rc<Font<'a>>>,
}

impl State<'_> {
    fn new() -> Self {
        Self {
            ctm: Matrix::IDENTITY,
            saved: Vec::new(),
            tm: Matrix::IDENTITY,
            tlm: Matrix::IDENTITY,
            size: 0.0,
            char_spacing: 0.0,
            word_spacing: 0.0,
            scale: 100.0,
            leading: 0.0,
            font: None,
        }
    }
}

/// Where the last string was, in the page's space: where it started and ended, how tall it
/// was, which way it went, and how many characters it wrote.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Pen {
    /// Where it started.
    start: (f32, f32),
    /// Where it ended.
    x: f32,
    y: f32,
    height: f32,
    /// The way its glyphs carried on, as a unit vector.
    along: (f32, f32),
    /// How many characters it wrote.
    written: usize,
}

/// The fonts of one scope (a page's, a form's), by resource name.
type Fonts<'a> = HashMap<Vec<u8>, Rc<Font<'a>>>;

/// The fonts of a document, each read once, by where its dictionary is.
type Known<'a> = HashMap<ObjectId, Rc<Font<'a>>>;

struct Walker<'a, 's> {
    doc: &'a Document,
    /// Font scopes, innermost last.
    fonts: Vec<Fonts<'a>>,
    /// The document's fonts, for the forms to name theirs in.
    known: &'s mut Known<'a>,
    text: String,
    state: State<'a>,
    pen: Option<Pen>,
    /// Where the last string on the line's own baseline ended.
    base: Option<Pen>,
    /// Whether the string being written is on that baseline, and will be the line's new end.
    on_base: bool,
    /// The last character written.
    last: Option<char>,
    /// A code's characters, on their way to `text`.
    units: Vec<u16>,
    /// The high half of a character split over two glyphs, waiting for the other.
    high: Option<u16>,
    ops: usize,
    stop: &'s mut dyn FnMut() -> bool,
    stopped: bool,
    /// Whether where each character is drawn is noted too ([`Self::spots`]).
    locate: bool,
    /// For each character of `text`, where its glyph is on the page; `None` for a space or a
    /// line break the reader put in. Kept only when [`Self::locate`].
    spots: Vec<Option<Rect>>,
}

impl<'a, 's> Walker<'a, 's> {
    fn new(
        doc: &'a Document,
        fonts: Fonts<'a>,
        known: &'s mut Known<'a>,
        stop: &'s mut dyn FnMut() -> bool,
        locate: bool,
    ) -> Self {
        Self {
            doc,
            fonts: vec![fonts],
            known,
            text: String::new(),
            state: State::new(),
            pen: None,
            base: None,
            on_base: false,
            last: None,
            units: Vec::new(),
            high: None,
            ops: 0,
            stop,
            stopped: false,
            locate,
            spots: Vec::new(),
        }
    }

    /// Follows a content stream: the text it shows, where it places it.
    fn walk<'c>(&mut self, lexer: &mut Lexer<'c>, resources: &[&'a Dictionary], depth: usize) {
        let mut op = Op::new(b"");
        while lexer.next(&mut op) {
            self.ops += 1;
            if self.ops.is_multiple_of(STOP_EVERY) && (self.stop)() {
                self.stopped = true;
            }
            if self.stopped {
                return;
            }
            match op.operator {
                b"Tj" => {
                    if let Some(bytes) = op.string() {
                        self.string(bytes);
                    }
                }
                b"'" => {
                    self.next_line();
                    if let Some(bytes) = op.string() {
                        self.string(bytes);
                    }
                }
                b"\"" => {
                    if let (Some(word), Some(char_)) = (op.number(0), op.number(1)) {
                        self.state.word_spacing = word;
                        self.state.char_spacing = char_;
                    }
                    self.next_line();
                    if let Some(bytes) = op.string() {
                        self.string(bytes);
                    }
                }
                // The strings of a `TJ`, with the moves between them: in thousandths of the
                // text space unit, and whether one is a space apart is for `string` to see.
                b"TJ" => {
                    if let Some(items) = op.array() {
                        for item in items {
                            match item {
                                Term::String(bytes) => self.string(bytes),
                                Term::Number(apart) => {
                                    let step = -apart / 1000.0 * self.state.size * self.state.scale
                                        / 100.0;
                                    self.state.tm =
                                        Matrix::translate(step, 0.0).then(self.state.tm);
                                }
                                _ => {}
                            }
                        }
                    }
                }
                b"Do" if depth < MAX_FORM_DEPTH => self.form(&op, resources, depth),
                _ => self.place(&op),
            }
        }
    }

    /// The operators that move text or set it up.
    fn place(&mut self, op: &Op<'_>) {
        match op.operator {
            b"Tf" => {
                self.state.size = op.number(1).unwrap_or(0.0);
                self.state.font = op.name().and_then(|name| self.font(name));
            }
            b"T*" => self.next_line(),
            _ => self.move_(op),
        }
    }

    /// The operators other than `Tf` and `T*`.
    fn move_(&mut self, op: &Op<'_>) {
        let state = &mut self.state;
        match op.operator {
            b"cm" => {
                if let Some(matrix) = matrix(op) {
                    state.ctm = matrix.then(state.ctm);
                }
            }
            b"q" => state.saved.push(state.ctm),
            b"Q" => {
                if let Some(ctm) = state.saved.pop() {
                    state.ctm = ctm;
                }
            }
            b"BT" => {
                state.tm = Matrix::IDENTITY;
                state.tlm = state.tm;
            }
            b"Td" | b"TD" => {
                if let (Some(x), Some(y)) = (op.number(0), op.number(1)) {
                    if op.operator == b"TD" {
                        state.leading = -y;
                    }
                    state.tlm = Matrix::translate(x, y).then(state.tlm);
                    state.tm = state.tlm;
                }
            }
            b"Tm" => {
                if let Some(matrix) = matrix(op) {
                    state.tlm = matrix;
                    state.tm = matrix;
                }
            }
            b"TL" => {
                if let Some(leading) = op.number(0) {
                    state.leading = leading;
                }
            }
            b"Tc" => {
                if let Some(spacing) = op.number(0) {
                    state.char_spacing = spacing;
                }
            }
            b"Tw" => {
                if let Some(spacing) = op.number(0) {
                    state.word_spacing = spacing;
                }
            }
            b"Tz" => {
                if let Some(scale) = op.number(0) {
                    state.scale = scale;
                }
            }
            _ => {}
        }
    }

    /// The font called `name` in the innermost scope that has it.
    fn font(&self, name: &[u8]) -> Option<Rc<Font<'a>>> {
        self.fonts
            .iter()
            .rev()
            .find_map(|scope| scope.get(name).cloned())
    }

    /// The operators `T*`, `'` and `"`: a new line, one leading down.
    fn next_line(&mut self) {
        self.state.tlm = Matrix::translate(0.0, -self.state.leading).then(self.state.tlm);
        self.state.tm = self.state.tlm;
        self.break_line();
    }

    fn break_line(&mut self) {
        // The line is over: the next string on a baseline of its own starts the next one.
        self.base = None;
        if !self.text.is_empty() && !self.text.ends_with('\n') {
            self.push('\n');
        }
    }

    /// One string, in the current font at the current position.
    fn string(&mut self, bytes: &[u8]) {
        let font = self.state.font.clone();
        let place = self.state.tm.then(self.state.ctm);
        let (x, y) = place.apply(0.0, 0.0);
        // How tall a glyph is here: the font's size, through the matrices.
        let height = self.state.size.abs() * place.height();
        // What its codes say, decoded before any is written: whether the string is the one
        // before it drawn again is asked of all of it. The text matrix moves on as the glyphs
        // would, whether the string is written or not.
        self.units.clear();
        // When asked where each character is: each code's box, and where its characters begin.
        let mut codes: Vec<(Rect, usize)> = Vec::new();
        let mut rest = bytes;
        while let Some((code, len)) = next_code(font.as_deref(), rest) {
            rest = &rest[len..];
            if self.locate {
                codes.push((self.glyph_box(code, len), self.units.len()));
            }
            match font.as_deref() {
                Some(font) => font.decode(code, len, &mut self.units),
                // No font to read it with: the bytes are most likely Latin text.
                None => self
                    .units
                    .push(u16::from(u8::try_from(code).unwrap_or(b'?'))),
            }
            self.advance(code, len);
        }
        let before = self.pen;
        let place = self.state.tm.then(self.state.ctm);
        let (end, end_y) = place.apply(0.0, 0.0);
        let now = Pen {
            start: (x, y),
            x: end,
            y: end_y,
            height,
            along: self.along(),
            written: 0,
        };
        let units = std::mem::take(&mut self.units);
        let was_high = self.high;
        let (said, high) = spell(&units, was_high);
        // The text before it, drawn where it was and saying what it said: again, for bold or
        // for a shadow, and not a second time in the text.
        if Self::again(before, now, &said, &self.text) {
            return;
        }
        // With the pen where the last string left it, what separates this one from it.
        self.separate(x, y, height, said.chars().next());
        self.high = high;
        if self.locate {
            // Each character is where the code, or codes, it was decoded from is drawn.
            let total = units.len();
            let mut at = 0;
            let mut put = |c: char, units: Range<usize>| {
                if units.is_empty() {
                    self.push_at(c, None);
                    return;
                }
                let mut spot: Option<Rect> = None;
                while let Some(&(glyph, from)) = codes.get(at) {
                    at += 1;
                    let to = codes.get(at).map_or(total, |next| next.1);
                    if from < units.end && units.start < to {
                        spot = Some(spot.map_or(glyph, |spot| spot.with(glyph)));
                    }
                    if to >= units.end {
                        break;
                    }
                }
                self.push_at(c, spot);
            };
            spell_spans(&units, was_high, &mut put);
        } else {
            for c in said.chars() {
                self.push(c);
            }
        }
        self.pen = Some(Pen {
            written: said.chars().count(),
            ..now
        });
        if self.on_base {
            self.base = self.pen;
        }
    }

    /// Whether the string about to be written is the last string, `before`, over again:
    /// drawn from where that one started, and saying what it wrote.
    fn again(before: Option<Pen>, now: Pen, said: &str, text: &str) -> bool {
        let Some(before) = before else {
            return false;
        };
        let tall = now.height.max(before.height);
        let (sx, sy) = before.start;
        let (x, y) = now.start;
        let same_start = (sx - x).abs() <= SAME * tall && (sy - y).abs() <= SAME * tall;
        same_start && said.chars().count() == before.written && text.ends_with(said)
    }

    /// The way a glyph carries on from here, in the page's space.
    fn along(&self) -> (f32, f32) {
        let place = self.state.tm.then(self.state.ctm);
        // The step is the font's size times `/Tz`, either of which may be negative, along
        // the text space's `x`.
        let sign = (self.state.size * self.state.scale).signum();
        let length = (place.a * place.a + place.b * place.b).sqrt();
        if length > 0.0 && sign != 0.0 {
            (place.a * sign / length, place.b * sign / length)
        } else {
            (1.0, 0.0)
        }
    }

    /// Moves past the glyph `code`, of `len` bytes.
    fn advance(&mut self, code: u32, len: usize) {
        let step = self.step(code, len);
        self.state.tm = Matrix::translate(step, 0.0).then(self.state.tm);
    }

    /// How far the glyph `code`, of `len` bytes, carries the text on, in the text space's units.
    fn step(&self, code: u32, len: usize) -> f32 {
        let state = &self.state;
        let word = if len == 1 && code == u32::from(b' ') {
            state.word_spacing
        } else {
            0.0
        };
        (state.font.as_ref().map_or(0.5, |font| font.advance(code)) * state.size
            + state.char_spacing
            + word)
            * state.scale
            / 100.0
    }

    /// Where the glyph `code`, of `len` bytes, is drawn from where the text is now: as far as it
    /// carries the text on, from a fifth of its height under its baseline to four fifths over.
    fn glyph_box(&self, code: u32, len: usize) -> Rect {
        const UNDER: f32 = -0.2;
        const OVER: f32 = 0.8;
        let place = self.state.tm.then(self.state.ctm);
        let (x, y) = place.apply(0.0, 0.0);
        // The way the glyph carries on, and which way is up for the text, in the page's space.
        let step = self.step(code, len);
        let along = (place.a * step, place.b * step);
        let tall = self.state.size.abs();
        let corner = |along_by: f32, up_by: f32| {
            (
                x + along.0 * along_by + place.c * tall * up_by,
                y + along.1 * along_by + place.d * tall * up_by,
            )
        };
        let points = [
            corner(0.0, UNDER),
            corner(1.0, UNDER),
            corner(0.0, OVER),
            corner(1.0, OVER),
        ];
        let left = points.iter().map(|p| p.0).fold(f32::MAX, f32::min);
        let bottom = points.iter().map(|p| p.1).fold(f32::MAX, f32::min);
        let right = points.iter().map(|p| p.0).fold(f32::MIN, f32::max);
        let top = points.iter().map(|p| p.1).fold(f32::MIN, f32::max);
        Rect {
            x: left,
            y: bottom,
            w: right - left,
            h: top - bottom,
        }
    }

    /// What separates the text about to be written at `(x, y)`, whose glyphs are `height`
    /// tall and whose first character is `next`, from the text before it: nothing, a space
    /// or a new line.
    fn separate(&mut self, x: f32, y: f32, height: f32, next: Option<char>) {
        self.on_base = true;
        let Some(pen) = self.pen else {
            return;
        };
        // The move from where the last string ended, along the way it went and across it.
        let (along, aside) = from(pen, x, y);
        // After a superscript or a subscript, the line goes on from where it was left: its
        // text is on the baseline the line started with.
        let (last, gap, raised_by) = match self.base {
            Some(base) if base != pen && on_line(base, x, y, height) => {
                let (gap, raised_by) = from(base, x, y);
                (base, gap, raised_by)
            }
            _ => (pen, along, aside),
        };
        if raised_by.abs() > NEW_LINE * height.min(last.height) {
            // A superscript or a subscript has a baseline of its own, right where the last
            // string ended; anything else off the line's baseline starts a line.
            let beside = aside.abs() <= NEW_LINE * height.max(pen.height)
                && along.abs() <= SPACE * height.max(pen.height);
            if beside {
                self.on_base = false;
            } else {
                self.break_line();
                self.base = None;
            }
            return;
        }
        // CJK characters are often tracked apart on purpose: between two, only a wide gap is a
        // space. `/Tz` squeezes a space as it squeezes everything.
        let cjk = self.last.is_some_and(is_cjk) && next.is_some_and(is_cjk);
        let tall = height.max(last.height) * (self.state.scale / 100.0).abs();
        let limit = if cjk { CJK_SPACE } else { SPACE } * tall;
        // A string drawn from well behind where the last one ended is another word, which the
        // file draws out of its order on the line, as a table's headings from the right.
        if (gap > limit || gap < -tall) && !self.text.ends_with(char::is_whitespace) {
            self.push(' ');
        }
    }

    fn push(&mut self, c: char) {
        self.text.push(c);
        self.last = Some(c);
        if self.locate {
            self.spots.push(None);
        }
    }

    /// [`Self::push`] for a character drawn at `spot`.
    fn push_at(&mut self, c: char, spot: Option<Rect>) {
        self.push(c);
        if let Some(last) = self.spots.last_mut() {
            *last = spot;
        }
    }

    /// A form XObject: its own matrix, resources and text state, in the page's text.
    fn form(&mut self, op: &Op<'_>, resources: &[&'a Dictionary], depth: usize) {
        let Some(name) = op.name() else {
            return;
        };
        let shown = resources
            .iter()
            .find_map(|res| xobject(self.doc, res, name));
        let shown = match shown {
            Some(Object::Reference(id)) => self.doc.get_object(*id).ok(),
            direct => direct,
        };
        let Some(Object::Stream(stream)) = shown else {
            return;
        };
        if !stream
            .dict
            .get(b"Subtype")
            .and_then(Object::as_name)
            .is_ok_and(|subtype| subtype == b"Form")
        {
            return;
        }
        let Ok(bytes) = stream.decompressed_content_with_limit(MAX_STREAM) else {
            return;
        };
        // The form's own matrix, if it has one.
        let matrix = match stream.dict.get(b"Matrix").ok() {
            Some(Object::Array(items)) => {
                let values: Vec<f32> = items
                    .iter()
                    .map(|item| item.as_float().unwrap_or(0.0))
                    .collect();
                matrix_of(&values)
            }
            _ => None,
        };
        let own = stream
            .dict
            .get_deref(b"Resources", self.doc)
            .ok()
            .and_then(|resources| resources.as_dict().ok());
        let mut scope: Vec<&'a Dictionary> = own.into_iter().collect();
        scope.extend_from_slice(resources);
        self.fonts
            .push(own.map_or_else(HashMap::new, |res| fonts_in(self.doc, res, self.known)));
        let saved = (
            self.state.clone(),
            self.pen,
            self.base,
            self.on_base,
            self.last,
        );
        self.state.ctm = matrix.unwrap_or(Matrix::IDENTITY).then(self.state.ctm);
        self.state.tm = Matrix::IDENTITY;
        self.state.tlm = Matrix::IDENTITY;
        self.walk(&mut Lexer::new(&bytes), &scope, depth + 1);
        self.fonts.pop();
        (self.state, self.pen, self.base, self.on_base, self.last) = saved;
    }
}

/// The first code in `bytes`: read with `font`, or as one byte when there's no font.
fn next_code(font: Option<&Font<'_>>, bytes: &[u8]) -> Option<(u32, usize)> {
    match font {
        Some(font) => font.code(bytes),
        None => bytes.first().map(|&byte| (u32::from(byte), 1)),
    }
}

/// What `units` say, as characters: a control character is a space. A character beyond the
/// Basic Multilingual Plane is two units, which a `/ToUnicode` map may split over two glyphs:
/// the high half, `high`, from the glyph before waits for the low one, and one left at the
/// end is given back to wait for the next glyph.
fn spell(units: &[u16], high: Option<u16>) -> (String, Option<u16>) {
    let mut said = String::new();
    let pending = spell_spans(units, high, |c, _| said.push(c));
    (said, pending)
}

/// [`spell`], giving each character with the units of `units` it was made of: none, for the
/// half of a character that came with the glyph before.
fn spell_spans(
    units: &[u16],
    high: Option<u16>,
    mut say: impl FnMut(char, Range<usize>),
) -> Option<u16> {
    let mut said = |at: Range<usize>, c: char| say(if c.is_control() { ' ' } else { c }, at);
    let low = |unit: &u16| (0xDC00..=0xDFFF).contains(unit);
    let mut at = 0;
    if let Some(high) = high {
        match units.first().copied().filter(low) {
            Some(unit) => {
                said(0..1, paired(high, unit));
                at = 1;
            }
            None => said(0..0, REPLACEMENT),
        }
    }
    while at < units.len() {
        let unit = units[at];
        if (0xD800..=0xDBFF).contains(&unit) {
            match units.get(at + 1).copied().filter(low) {
                Some(other) => {
                    said(at..at + 2, paired(unit, other));
                    at += 2;
                    continue;
                }
                // Nothing more came: it waits for the next glyph.
                None if at + 1 == units.len() => return Some(unit),
                None => said(at..at + 1, REPLACEMENT),
            }
        } else {
            said(
                at..at + 1,
                char::from_u32(u32::from(unit)).unwrap_or(REPLACEMENT),
            );
        }
        at += 1;
    }
    None
}

/// The move from where the text at `pen` ended to `(x, y)`: along the way that text went, and
/// across it.
fn from(pen: Pen, x: f32, y: f32) -> (f32, f32) {
    let (dx, dy) = (x - pen.x, y - pen.y);
    (
        dx * pen.along.0 + dy * pen.along.1,
        dx * pen.along.1 - dy * pen.along.0,
    )
}

/// Whether text `height` tall at `(x, y)` is on the baseline the text at `base` is on.
fn on_line(base: Pen, x: f32, y: f32, height: f32) -> bool {
    from(base, x, y).1.abs() <= NEW_LINE * height.min(base.height)
}

/// The character of the two units it's written as.
fn paired(high: u16, low: u16) -> char {
    char::from_u32(0x10000 + ((u32::from(high) - 0xD800) << 10) + u32::from(low) - 0xDC00)
        .unwrap_or(REPLACEMENT)
}

/// The six numbers of a `cm` or `Tm`.
fn matrix(op: &Op<'_>) -> Option<Matrix> {
    if op.operands.len() < 6 {
        return None;
    }
    let mut values = [0.0; 6];
    for (value, term) in values.iter_mut().zip(op.operands.iter()) {
        *value = term.number()?;
    }
    matrix_of(&values)
}

/// The first six numbers as a matrix.
fn matrix_of(values: &[f32]) -> Option<Matrix> {
    match values {
        [a, b, c, d, e, f] => Some(Matrix {
            a: *a,
            b: *b,
            c: *c,
            d: *d,
            e: *e,
            f: *f,
        }),
        _ => None,
    }
}

/// The XObject called `name` in a resource dictionary.
fn xobject<'a>(doc: &'a Document, resources: &'a Dictionary, name: &[u8]) -> Option<&'a Object> {
    let Object::Dictionary(objects) = resources.get_deref(b"XObject", doc).ok()? else {
        return None;
    };
    objects.get_deref(name, doc).ok()
}

/// The fonts of a resource dictionary, wherever its `/Font` is kept. A font that is its own
/// object is read once for the document: `known` has those read before.
fn fonts_in<'a>(doc: &'a Document, resources: &'a Dictionary, known: &mut Known<'a>) -> Fonts<'a> {
    let mut fonts = HashMap::new();
    let Ok(Object::Dictionary(listed)) = resources.get_deref(b"Font", doc) else {
        return fonts;
    };
    for (name, font) in listed {
        let read = match font {
            // Read once for the document, and kept by where its dictionary is.
            Object::Reference(id) => match known.get(id) {
                Some(font) => Some(Rc::clone(font)),
                None => doc.get_dictionary(*id).ok().map(|dict| {
                    let font = Rc::new(Font::new(doc, dict));
                    known.insert(*id, Rc::clone(&font));
                    font
                }),
            },
            Object::Dictionary(dict) => Some(Rc::new(Font::new(doc, dict))),
            _ => None,
        };
        if let Some(font) = read {
            fonts.insert(name.clone(), font);
        }
    }
    fonts
}

/// Images aren't read: they're dropped while the file loads, as Arke's own reader does.
///
/// `None` drops the object. Of a directly stored object, the loader keeps `object` as this
/// leaves it, and uses what is returned only for the objects of an object stream, which are
/// never streams: so a stream that stays is given back as nothing.
fn drop_images(id: ObjectId, object: &mut Object) -> Option<(ObjectId, Object)> {
    match object {
        Object::Stream(stream) => {
            let image = stream
                .dict
                .get(b"Subtype")
                .and_then(Object::as_name)
                .is_ok_and(|subtype| subtype == b"Image");
            (!image).then_some((id, Object::Null))
        }
        other => Some((id, other.clone())),
    }
}

/// A PDF header in the first kilobyte (some writers put junk before it).
fn is_pdf(bytes: &[u8]) -> bool {
    bytes[..bytes.len().min(1024)]
        .windows(5)
        .any(|window| window == b"%PDF-")
}

/// The document in `bytes`, and whether it took mending a cut-off file to read it.
fn load(bytes: &[u8]) -> Option<(Document, bool)> {
    // A cross-reference table that reads but points past its objects leaves no page tree, and
    // one that doesn't read fails the load: read again with the table rebuilt from the objects
    // in the file.
    [false, true]
        .into_iter()
        .find_map(|reconstruct| {
            let doc = Document::load_mem_with_options(bytes, options(reconstruct)).ok()?;
            (reconstruct || doc.is_encrypted() || has_page_tree(&doc)).then_some((doc, false))
        })
        // A file cut off before its end, its catalog in an object stream.
        .or_else(|| load_cut(bytes).map(|doc| (doc, true)))
}

fn options(reconstruct: bool) -> LoadOptions {
    LoadOptions {
        force_reconstruct: reconstruct,
        filter: Some(drop_images),
        max_decompressed_size: Some(MAX_STREAM),
        ..LoadOptions::default()
    }
}

/// Whether the document's catalog leads to a page tree.
fn has_page_tree(doc: &Document) -> bool {
    doc.catalog()
        .and_then(|catalog| catalog.get(b"Pages"))
        .is_ok_and(|pages| match pages {
            Object::Reference(id) => doc.get_dictionary(*id).is_ok_and(|tree| tree.has(b"Kids")),
            Object::Dictionary(tree) => tree.has(b"Kids"),
            _ => false,
        })
}

/// The highest object number lopdf rebuilds a table for.
const MAX_OBJECT: u32 = 1_000_000;

/// A file cut off before its end has no cross-reference section and no trailer left, and with
/// its catalog in an object stream, as its pages then are too, lopdf's rebuilding of the table
/// finds no root to read it by. A catalog of its own goes at the end of the file for lopdf to
/// find, which reads every object there is; then the document's own catalog is made its root,
/// or a page tree of its pages, in the order of their numbers.
fn load_cut(bytes: &[u8]) -> Option<Document> {
    let highest = object_numbers(bytes).max()?;
    let (pages, catalog) = (highest.checked_add(1)?, highest.checked_add(2)?);
    if catalog >= MAX_OBJECT {
        return None;
    }
    let mut whole = bytes.to_vec();
    whole.extend_from_slice(
        format!(
            "\nendstream\nendobj\n\
             {pages} 0 obj\n<< /Type /Pages /Kids [] /Count 0 >>\nendobj\n\
             {catalog} 0 obj\n<< /Type /Catalog /Pages {pages} 0 R >>\nendobj\n"
        )
        .as_bytes(),
    );
    let mut doc = Document::load_mem_with_options(&whole, options(true)).ok()?;
    let own = doc
        .objects
        .iter()
        .find(|(id, object)| {
            **id != (catalog, 0)
                && object
                    .as_dict()
                    .is_ok_and(|dict| dict.has_type(b"Catalog") && dict.has(b"Pages"))
        })
        .map(|(id, _)| *id);
    if let Some(own) = own {
        doc.trailer.set("Root", Object::Reference(own));
        // Its own page tree may have been cut off with the end of the file.
        if has_page_tree(&doc) {
            return Some(doc);
        }
    }
    let mut kids: Vec<ObjectId> = doc
        .objects
        .iter()
        .filter(|(_, object)| object.as_dict().is_ok_and(|dict| dict.has_type(b"Page")))
        .map(|(id, _)| *id)
        .collect();
    kids.sort_unstable();
    let count = i64::try_from(kids.len()).ok()?;
    (!kids.is_empty()).then(|| {
        doc.objects.insert(
            (pages, 0),
            Object::Dictionary(dictionary! {
                "Type" => "Pages", "Count" => count,
                "Kids" => kids.into_iter().map(Object::Reference).collect::<Vec<Object>>(),
            }),
        );
        doc
    })
}

/// The numbers of the indirect objects whose headers start a line, the contents of streams
/// left out.
fn object_numbers(bytes: &[u8]) -> impl Iterator<Item = u32> {
    let mut in_stream = false;
    bytes.split(|&byte| byte == b'\n').filter_map(move |line| {
        let line = line.trim_ascii();
        if in_stream {
            in_stream = !line.starts_with(b"endstream");
            return None;
        }
        in_stream = line.ends_with(b"stream");
        let mut words = line
            .split(|byte: &u8| byte.is_ascii_whitespace())
            .filter(|word| !word.is_empty());
        let header = (words.next(), words.next(), words.next());
        if header.2 != Some(b"obj") {
            return None;
        }
        std::str::from_utf8(header.0?).ok()?.parse().ok()
    })
}

/// The text of every page of the PDF in `bytes`, its lines separated by `\n`. A page that can't
/// be read is an empty one.
pub fn page_texts(bytes: &[u8], stop: &mut dyn FnMut() -> bool) -> Result<Vec<String>, ReadError> {
    if bytes.len() as u64 > MAX_FILE || !is_pdf(bytes) {
        return Err(ReadError::Unreadable);
    }
    let Some((doc, mended)) = load(bytes) else {
        return Err(ReadError::Unreadable);
    };
    // Still encrypted after loading: the empty password didn't open it.
    if doc.is_encrypted() {
        return Err(ReadError::Encrypted);
    }
    if stop() {
        return Err(ReadError::Stopped);
    }
    let pages = doc.get_pages();
    let mut known: Known<'_> = HashMap::new();
    let mut texts = Vec::with_capacity(pages.len());
    for (_, page) in pages {
        if stop() {
            return Err(ReadError::Stopped);
        }
        texts.push(
            page_text(&doc, page, &mut known, stop, false)
                .map_or_else(String::default, |(text, _)| text),
        );
    }
    // A mended file whose pages say nothing lost what they draw with, as its fonts: there is
    // nothing of it to index, and it says so rather than pass for a document read.
    if mended && texts.iter().all(|text| text.trim().is_empty()) {
        return Err(ReadError::Unreadable);
    }
    Ok(texts)
}

/// Page `page` (from 0) of the PDF in `bytes`: its text, and where each character of it is
/// drawn, to show a search hit in its place.
pub fn page_text_at(bytes: &[u8], page: usize) -> Result<PageText, ReadError> {
    if bytes.len() as u64 > MAX_FILE || !is_pdf(bytes) {
        return Err(ReadError::Unreadable);
    }
    let Some((doc, _)) = load(bytes) else {
        return Err(ReadError::Unreadable);
    };
    // Still encrypted after loading: the empty password didn't open it.
    if doc.is_encrypted() {
        return Err(ReadError::Encrypted);
    }
    let Some((_, id)) = doc.get_pages().into_iter().nth(page) else {
        return Err(ReadError::Unreadable);
    };
    let (crop, turn) = page_frame(&doc, id);
    let (text, spots) = page_text(&doc, id, &mut HashMap::new(), &mut || false, true)
        .ok_or(ReadError::Unreadable)?;
    // Composed as the index keeps it: what a character comes to keeps its place.
    let mut composed = String::with_capacity(text.len());
    let mut placed = Vec::with_capacity(spots.len());
    for (c, spot) in text.chars().zip(spots) {
        for c in c.nfkc() {
            composed.push(c);
            placed.push(spot);
        }
    }
    Ok(PageText {
        text: composed,
        spots: placed,
        crop,
        turn,
    })
}

/// The page's box as a viewer shows it, and how far it is turned to be shown: clockwise, in
/// degrees, one of 0, 90, 180 and 270.
fn page_frame(doc: &Document, page: ObjectId) -> (Rect, u16) {
    // Letter, for a page that says nothing of its size.
    const LETTER: Rect = Rect {
        x: 0.0,
        y: 0.0,
        w: 612.0,
        h: 792.0,
    };
    let media = inherited(doc, page, b"MediaBox")
        .and_then(box_of)
        .unwrap_or(LETTER);
    let crop = inherited(doc, page, b"CropBox")
        .and_then(box_of)
        .unwrap_or(media);
    let turn = inherited(doc, page, b"Rotate")
        .and_then(|rotate| rotate.as_i64().ok())
        .unwrap_or(0)
        .rem_euclid(360);
    let turn = u16::try_from(turn).unwrap_or(0);
    (crop, turn)
}

/// The page's own `key`, or the one it has from the pages above it in the tree.
fn inherited(doc: &Document, page: ObjectId, key: &[u8]) -> Option<Object> {
    let mut at = page;
    for _ in 0..64 {
        let dict = doc.get_dictionary(at).ok()?;
        if let Ok(found) = dict.get(key) {
            return Some(found.clone());
        }
        at = parent_of(doc, at)?;
    }
    None
}

/// The node above `page` in the page tree: the one it names, or else the one under the catalog
/// that lists it, for a file that leaves the link out.
fn parent_of(doc: &Document, page: ObjectId) -> Option<ObjectId> {
    if let Ok(Object::Reference(parent)) = doc.get_dictionary(page).ok()?.get(b"Parent") {
        return Some(*parent);
    }
    let mut below = vec![
        doc.catalog()
            .ok()?
            .get(b"Pages")
            .ok()?
            .as_reference()
            .ok()?,
    ];
    while let Some(node) = below.pop() {
        let Object::Array(kids) = doc.get_dictionary(node).ok()?.get(b"Kids").ok()? else {
            return None;
        };
        let kids: Vec<ObjectId> = kids
            .iter()
            .filter_map(|kid| kid.as_reference().ok())
            .collect();
        for kid in kids {
            if kid == page {
                return Some(node);
            }
            below.push(kid);
        }
    }
    None
}

/// The rectangle an array `[x0 y0 x1 y1]` names, from whichever corner it starts.
fn box_of(object: Object) -> Option<Rect> {
    let sides: Vec<f32> = object
        .as_array()
        .ok()?
        .iter()
        .map(|side| side.as_f32().ok())
        .collect::<Option<_>>()?;
    let [x0, y0, x1, y1] = <[f32; 4]>::try_from(sides).ok()?;
    let (x, w) = if x0 <= x1 {
        (x0, x1 - x0)
    } else {
        (x1, x0 - x1)
    };
    let (y, h) = if y0 <= y1 {
        (y0, y1 - y0)
    } else {
        (y1, y0 - y1)
    };
    Some(Rect { x, y, w, h })
}

/// The text of one page, in the order the page draws it in, and with `locate` where each of
/// its characters is drawn.
fn page_text<'a>(
    doc: &'a Document,
    page: ObjectId,
    known: &mut Known<'a>,
    stop: &mut dyn FnMut() -> bool,
    locate: bool,
) -> Option<(String, Vec<Option<Rect>>)> {
    let (own, inherited) = doc.get_page_resources(page).ok()?;
    let mut resources: Vec<&Dictionary> = own.into_iter().collect();
    resources.extend(
        inherited
            .iter()
            .filter_map(|id| doc.get_dictionary(*id).ok()),
    );
    // The fonts of every scope, from the outermost in: the nearest has the last word on a name.
    let mut fonts = HashMap::new();
    for res in resources.iter().rev() {
        fonts.extend(fonts_in(doc, res, known));
    }
    let content = doc.get_page_content_with_limit(page, MAX_STREAM).ok()?;
    let mut walker = Walker::new(doc, fonts, known, stop, locate);
    walker.walk(&mut Lexer::new(&content), &resources, 0);
    (!walker.stopped).then_some((walker.text, walker.spots))
}

#[cfg(test)]
mod tests {
    // A test stops where its own setup fails: that is what these say.
    #![expect(clippy::expect_used, reason = "a test's own setup")]

    use std::fmt::Write as _;

    use lopdf::{Dictionary, Object, Stream, dictionary};

    use super::*;

    /// A font or a form as a page's resources name it: the name, and where it is.
    #[derive(Clone)]
    struct Face(Vec<u8>, ObjectId);

    /// A font dictionary naming each of `faces`.
    fn named(faces: &[Face]) -> Dictionary {
        faces
            .iter()
            .map(|Face(name, id)| (name.clone(), Object::Reference(*id)))
            .collect()
    }

    /// The one face of `face`.
    fn one(face: &Face) -> &[Face] {
        std::slice::from_ref(face)
    }

    /// Six numbers as one operand.
    fn numbers(values: &[f32]) -> Object {
        Object::Array(values.iter().map(|value| (*value).into()).collect())
    }

    /// A PDF in the making, with the fonts and forms its pages draw with.
    struct Pdf(Document);

    impl Pdf {
        fn new() -> Self {
            Self(Document::with_version("1.5"))
        }

        /// Helvetica without `/Widths`: every code is taken to be 500 wide, 5 units at the
        /// size 10.
        fn simple_font(&mut self) -> Face {
            let id = self.0.add_object(dictionary! {
                "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica",
            });
            Face(b"F1".to_vec(), id)
        }

        /// Helvetica that says its code `code` is the letter `c`.
        fn font_saying(&mut self, code: u8, c: char) -> Face {
            let id = self.0.add_object(dictionary! {
                "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica",
                "Encoding" => dictionary! {
                    "Type" => "Encoding",
                    "Differences" => vec![Object::from(i64::from(code)), Object::Name(c.to_string().into_bytes())],
                },
            });
            Face(b"F1".to_vec(), id)
        }

        /// A Type0 font with a glyph for each of `glyphs`: its code, what it says it is
        /// through a `/ToUnicode` map, and its width in thousandths.
        fn cid_font(&mut self, glyphs: &[(u32, char, u32)]) -> Face {
            let mut entries = String::new();
            let mut widths = Vec::new();
            for &(code, c, width) in glyphs {
                let _ = writeln!(entries, "<{code:04x}> <{:04x}>", u32::from(c));
                widths.push((code, width));
            }
            self.cid_font_mapped(&widths, &entries)
        }

        /// A Type0 font whose `/ToUnicode` map is the `bfchar` lines `entries`, for the codes
        /// of `glyphs`: code and width. With no entries there's no map, and the codes are
        /// glyph numbers, which say nothing.
        fn cid_font_mapped(&mut self, glyphs: &[(u32, u32)], entries: &str) -> Face {
            // `/W` as `c c w`, a range of one code each.
            let mut widths = Vec::new();
            for &(code, width) in glyphs {
                widths.extend([
                    i64::from(code).into(),
                    i64::from(code).into(),
                    i64::from(width).into(),
                ]);
            }
            let descendant = self.0.add_object(dictionary! {
                "Type" => "Font", "Subtype" => "CIDFontType2", "BaseFont" => "Test",
                "CIDSystemInfo" => dictionary! {
                    "Registry" => "Adobe", "Ordering" => "Identity", "Supplement" => 0,
                },
                "DW" => 1000, "W" => Object::Array(widths),
            });
            let mut font = dictionary! {
                "Type" => "Font", "Subtype" => "Type0", "BaseFont" => "Test",
                "Encoding" => "Identity-H",
                "DescendantFonts" => Object::Array(vec![Object::Reference(descendant)]),
            };
            if !entries.is_empty() {
                let map = format!(
                    "/CIDInit /ProcSet findresource begin\n12 dict begin\nbegincmap\n\
                     1 begincodespacerange\n<0000> <FFFF>\nendcodespacerange\n\
                     {} beginbfchar\n{entries}endbfchar\n\
                     endcmap\nCMapName currentdict /CMap defineresource pop\nend\nend\n",
                    entries.lines().count()
                );
                let stream = self
                    .0
                    .add_object(Stream::new(dictionary! {}, map.into_bytes()));
                font.set("ToUnicode", stream);
            }
            Face(b"F2".to_vec(), self.0.add_object(font))
        }

        /// A form XObject drawn through `matrix`, which draws `content` with `fonts`.
        fn form(&mut self, content: &str, fonts: &[Face], matrix: [f32; 6]) -> Face {
            let id = self.0.add_object(Stream::new(
                dictionary! {
                    "Type" => "XObject", "Subtype" => "Form",
                    "BBox" => numbers(&[0.0, 0.0, 200.0, 200.0]),
                    "Matrix" => numbers(&matrix),
                    "Resources" => dictionary! { "Font" => named(fonts) },
                },
                content.as_bytes().to_vec(),
            ));
            Face(b"Fm1".to_vec(), id)
        }

        /// A Type0 font with no map, called `base` and embedding `program` as a TrueType
        /// font, if it has one: its codes are glyph numbers.
        fn bare_font(&mut self, base: &str, program: Option<&[u8]>) -> Face {
            let mut described = dictionary! { "Type" => "FontDescriptor", "FontName" => base };
            if let Some(bytes) = program {
                described.set(
                    "FontFile2",
                    self.0
                        .add_object(Stream::new(dictionary! {}, bytes.to_vec())),
                );
            }
            let descendant = self.0.add_object(dictionary! {
                "Type" => "Font", "Subtype" => "CIDFontType2", "BaseFont" => base,
                "CIDSystemInfo" => dictionary! {
                    "Registry" => "Adobe", "Ordering" => "Identity", "Supplement" => 0,
                },
                "DW" => 1000,
                "FontDescriptor" => described,
            });
            let id = self.0.add_object(dictionary! {
                "Type" => "Font", "Subtype" => "Type0", "BaseFont" => base,
                "Encoding" => "Identity-H",
                "DescendantFonts" => Object::Array(vec![Object::Reference(descendant)]),
            });
            Face(b"F2".to_vec(), id)
        }

        /// One page that draws `content` with `fonts`.
        fn page(&mut self, content: &str, fonts: &[Face]) -> ObjectId {
            self.page_in(content, dictionary! { "Font" => named(fonts) })
        }

        /// One page that draws `content` with `resources`.
        fn page_in(&mut self, content: &str, resources: Dictionary) -> ObjectId {
            let stream = self
                .0
                .add_object(Stream::new(dictionary! {}, content.as_bytes().to_vec()));
            self.0.add_object(dictionary! {
                "Type" => "Page", "Contents" => stream, "Resources" => resources,
            })
        }

        /// The page tree over `pages`, with `resources` of its own.
        fn tree(&mut self, pages: &[ObjectId], resources: Object) -> ObjectId {
            let kids: Vec<Object> = pages.iter().map(|id| Object::Reference(*id)).collect();
            self.0.add_object(dictionary! {
                "Type" => "Pages", "Kids" => kids,
                "Count" => i64::try_from(pages.len()).expect("a page count"),
                "Resources" => resources,
            })
        }

        /// The PDF with the page tree `tree`: the catalog goes last, and the trailer says so.
        fn finish_tree(mut self, tree: ObjectId) -> Vec<u8> {
            let catalog = self
                .0
                .add_object(dictionary! { "Type" => "Catalog", "Pages" => tree });
            let mut doc = self.0;
            doc.trailer.set("Root", catalog);
            let mut bytes = Vec::new();
            doc.save_to(&mut bytes).expect("the PDF written");
            bytes
        }

        fn finish(mut self, pages: &[ObjectId]) -> Vec<u8> {
            let tree = self.tree(pages, dictionary! {}.into());
            self.finish_tree(tree)
        }
    }

    fn stop() -> impl FnMut() -> bool {
        || false
    }

    fn read(bytes: &[u8]) -> Vec<String> {
        page_texts(bytes, &mut stop()).expect("a PDF that reads")
    }

    /// A one-page PDF that draws `content` with `font`, Helvetica.
    fn helvetica(content: &str) -> Vec<u8> {
        let mut pdf = Pdf::new();
        let font = pdf.simple_font();
        let page = pdf.page(content, one(&font));
        pdf.finish(&[page])
    }

    #[test]
    fn words_set_apart_come_out_apart() {
        // "Hello" ends at 97, "World" starts at 102: a space between them. A move is from the
        // start of the line, so "!" starts at 127, where "World" ends: nothing between them.
        assert_eq!(
            read(&helvetica(
                "BT /F1 10 Tf 72 700 Td (Hello) Tj 30 0 Td (World) Tj 25 0 Td (!) Tj ET"
            )),
            ["Hello World!"]
        );
    }

    #[test]
    fn text_lower_down_is_a_new_line() {
        let mut pdf = Pdf::new();
        let font = pdf.simple_font();
        let stepped = pdf.page(
            "BT /F1 10 Tf 72 700 Td (one) Tj 12 TL T* (two) Tj ET",
            one(&font),
        );
        let beside = pdf.page(
            "BT /F1 10 Tf 72 700 Td (one) Tj ET BT /F1 10 Tf 100 700 Td (again) Tj ET",
            one(&font),
        );
        // A `T*` is a new line. A text object that starts further along the same line goes on
        // with a space.
        assert_eq!(
            read(&pdf.finish(&[stepped, beside])),
            ["one\ntwo", "one again"]
        );
    }

    #[test]
    fn a_tj_move_wide_enough_is_a_space() {
        let mut pdf = Pdf::new();
        let font = pdf.simple_font();
        let apart = pdf.page(
            "BT /F1 10 Tf 72 700 Td [(Hello) -400 (World)] TJ ET",
            one(&font),
        );
        // 4 units apart is a space; 0.6 is kerning.
        let together = pdf.page(
            "BT /F1 10 Tf 72 700 Td [(Hello) -60 (World)] TJ ET",
            one(&font),
        );
        assert_eq!(
            read(&pdf.finish(&[apart, together])),
            ["Hello World", "HelloWorld"]
        );
    }

    #[test]
    fn spaces_are_told_apart_by_the_font_s_size() {
        let mut pdf = Pdf::new();
        let font = pdf.simple_font();
        // At the size 2, "one" ends at 75 and "two" starts at 76: a gap of one unit is half a
        // character, a space.
        let small = pdf.page(
            "BT /F1 2 Tf 72 700 Td (one) Tj 4 0 Td (two) Tj ET",
            one(&font),
        );
        // At the size 20, "one" ends at 102 and "two" starts at 103: the same gap is a
        // twentieth of a character, kerning.
        let large = pdf.page(
            "BT /F1 20 Tf 72 700 Td (one) Tj 31 0 Td (two) Tj ET",
            one(&font),
        );
        assert_eq!(read(&pdf.finish(&[small, large])), ["one two", "onetwo"]);
    }

    #[test]
    fn a_smaller_line_under_a_big_one_is_its_own() {
        // A title 30 tall, then a line 15 tall from the margin, its baseline 11 lower: within
        // half of the big one's height, but back where lines start.
        let bytes = helvetica(concat!(
            "BT /F1 30 Tf 20 700 Td (Title here) Tj ET ",
            "BT /F1 15 Tf 20 689 Td (Small line) Tj ET"
        ));
        assert_eq!(read(&bytes), ["Title here\nSmall line"]);
    }

    #[test]
    fn a_superscript_stays_on_its_line() {
        // "x", its square 3.3 up and right where "x" ended, then the line going on from there.
        let bytes = helvetica(concat!(
            "BT /F1 10 Tf 72 700 Td (x) Tj ET ",
            "BT /F1 6 Tf 77 703.3 Td (2) Tj ET ",
            "BT /F1 10 Tf 83 700 Td (is) Tj ET"
        ));
        assert_eq!(read(&bytes), ["x2 is"]);
    }

    #[test]
    fn text_going_up_is_read_along_its_own_way() {
        // Rotated 90 degrees: a gap of 3 upwards is a space, and text 12 to the right is
        // another line, though on the page it is neither lower nor further along.
        let bytes = helvetica(concat!(
            "BT /F1 10 Tf 0 1 -1 0 100 100 Tm (one) Tj ET ",
            "BT /F1 10 Tf 0 1 -1 0 100 118 Tm (two) Tj ET ",
            "BT /F1 10 Tf 0 1 -1 0 112 100 Tm (side) Tj ET"
        ));
        assert_eq!(read(&bytes), ["one two\nside"]);
    }

    #[test]
    fn a_negative_tz_does_not_turn_the_rule_upside_down() {
        // Glyphs going on the usual way (a negative size and a negative `/Tz` cancel out):
        // 3 apart is a space, and 1 back is kerning.
        let bytes = helvetica(concat!(
            "BT /F1 -10 Tf -100 Tz 200 700 Td (one) Tj ",
            "18 0 Td (two) Tj 14 0 Td (three) Tj ET"
        ));
        assert_eq!(read(&bytes), ["one twothree"]);
    }

    #[test]
    fn a_word_drawn_behind_the_last_one_is_its_own() {
        // A table's headings drawn from the right: each starts far behind where the one
        // before it ended. They are words apart, whatever order the file draws them in.
        let bytes = helvetica(concat!(
            "BT /F1 10 Tf 1 0 0 1 200 700 Tm (REMARKS) Tj ",
            "1 0 0 1 130 700 Tm (QTY) Tj 1 0 0 1 40 700 Tm (ITEM) Tj ET"
        ));
        assert_eq!(read(&bytes), ["REMARKS QTY ITEM"]);
    }

    #[test]
    fn text_drawn_again_where_it_is_is_written_once() {
        // For bold: the same string, from the same place, twice. Once in the text.
        let bytes = helvetica(concat!(
            "BT /F1 10 Tf 1 0 0 1 72 700 Tm (Hello) Tj ",
            "1 0 0 1 72 700 Tm (Hello) Tj 1 0 0 1 100 700 Tm (world) Tj ET"
        ));
        assert_eq!(read(&bytes), ["Hello world"]);
    }

    #[test]
    fn a_cid_font_reads_through_its_to_unicode() {
        let mut pdf = Pdf::new();
        let glyphs = [(0x21, 'A', 500), (0x22, 'B', 500)];
        let mapped = pdf.cid_font(&glyphs);
        let numbers = pdf.cid_font_mapped(&[(0x21, 500), (0x22, 500)], "");
        let mapped_page = pdf.page(
            "BT /F2 10 Tf 72 700 Td <0021> Tj 8 0 Td <0022> Tj ET",
            one(&mapped),
        );
        let numbers_page = pdf.page("BT /F2 10 Tf 72 700 Td <0021> Tj ET", one(&numbers));
        // Glyph numbers without a map say nothing: not garbage.
        assert_eq!(read(&pdf.finish(&[mapped_page, numbers_page])), ["A B", ""]);
    }

    /// A TrueType program that says it has `glyphs` glyphs, and nothing else: enough for the
    /// reader to tell a font embedded whole from a subset.
    fn truetype(glyphs: u16) -> Vec<u8> {
        // The header, and the table directory's one entry: `maxp` at 28, six bytes long.
        let mut program = vec![0, 1, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0];
        program.extend_from_slice(b"maxp");
        program.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 28, 0, 0, 0, 6]);
        // The table: version 1.0, which counts its glyphs from the fourth byte on.
        program.extend_from_slice(&[0, 1, 0, 0]);
        program.extend_from_slice(&glyphs.to_be_bytes());
        program
    }

    #[test]
    fn an_arial_embedded_whole_without_a_map_reads_as_its_glyphs() {
        let whole = truetype(3421);
        let subset = truetype(90);
        let drawn = "BT /F2 10 Tf 72 700 Td <0025 0019 0011 0024 0055 0011 0062 0025> Tj ET";
        // B 6 . A r . (nothing: beyond the printable ASCII) B.
        let mut pdf = Pdf::new();
        let arial = pdf.bare_font("MKONNO+Arial-BoldMT", Some(&whole));
        let other = pdf.bare_font("MBBCIN+Wingdings-Regular", Some(&whole));
        let unembedded = pdf.bare_font("CKYMBU+ArialNarrow", None);
        let cut = pdf.bare_font("GLBKKM+Arial", Some(&subset));
        let arial_page = pdf.page(drawn, one(&arial));
        let other_page = pdf.page(drawn, one(&other));
        let unembedded_page = pdf.page(drawn, one(&unembedded));
        let cut_page = pdf.page(drawn, one(&cut));
        // Only Arial, embedded whole, is read: a subset's numbers are its own.
        assert_eq!(
            read(&pdf.finish(&[arial_page, other_page, unembedded_page, cut_page])),
            ["B6.Ar.B", "", "", ""]
        );
    }

    #[test]
    fn a_subset_s_numbered_glyphs_say_nothing() {
        let mut pdf = Pdf::new();
        let numbered = pdf.0.add_object(dictionary! {
            "Type" => "Font", "Subtype" => "TrueType", "BaseFont" => "QFLMBO+Tahoma,Bold",
            "FirstChar" => 1, "LastChar" => 60,
        });
        let coded = pdf.0.add_object(dictionary! {
            "Type" => "Font", "Subtype" => "TrueType", "BaseFont" => "QFLMBO+Tahoma",
            "FirstChar" => 32, "LastChar" => 126,
        });
        let content = "BT /F1 10 Tf 72 700 Td (Parts) Tj ET";
        let numbered_page = pdf.page(content, &[Face(b"F1".to_vec(), numbered)]);
        let coded_page = pdf.page(content, &[Face(b"F1".to_vec(), coded)]);
        // Codes from 1 up are the glyphs' numbers, and say nothing; from the space on, they
        // are characters', and read.
        assert_eq!(
            read(&pdf.finish(&[numbered_page, coded_page])),
            ["", "Parts"]
        );
    }

    #[test]
    fn cjk_characters_tracked_apart_stay_together() {
        let mut pdf = Pdf::new();
        // Two characters 1000 wide: as wide as CJK characters are.
        let font = pdf.cid_font(&[(0x21, '故', 1000), (0x22, '障', 1000)]);
        // The first ends at 82; the second starts at 84, or at 90.
        let tracked = pdf.page(
            "BT /F2 10 Tf 72 700 Td <0021> Tj 12 0 Td <0022> Tj ET",
            one(&font),
        );
        let apart = pdf.page(
            "BT /F2 10 Tf 72 700 Td <0021> Tj 18 0 Td <0022> Tj ET",
            one(&font),
        );
        // Between CJK characters, 0.2 em of tracking is nothing; 0.8 em is a space.
        assert_eq!(read(&pdf.finish(&[tracked, apart])), ["故障", "故 障"]);
    }

    #[test]
    fn a_character_split_over_two_glyphs_is_one() {
        let mut pdf = Pdf::new();
        // U+10000, written as its two UTF-16 units over two glyphs, and an A after the first
        // of them.
        let glyphs = [(0x23, 500), (0x24, 500), (0x25, 500)];
        let font = pdf.cid_font_mapped(&glyphs, "<0023> <D800>\n<0024> <DC00>\n<0025> <0041>\n");
        let one_string = pdf.page("BT /F2 10 Tf 72 700 Td <00230024> Tj ET", one(&font));
        let two_strings = pdf.page(
            "BT /F2 10 Tf 72 700 Td <0023> Tj 5 0 Td <0024> Tj ET",
            one(&font),
        );
        let unpaired = pdf.page(
            "BT /F2 10 Tf 72 700 Td <0023> Tj 5 0 Td <0025> Tj ET",
            one(&font),
        );
        assert_eq!(
            read(&pdf.finish(&[one_string, two_strings, unpaired])),
            ["\u{10000}", "\u{10000}", "\u{fffd}A"]
        );
    }

    #[test]
    fn text_in_a_form_is_read_where_the_form_puts_it() {
        let mut pdf = Pdf::new();
        let font = pdf.simple_font();
        let drawn = "BT /F1 10 Tf 10 10 Td (form) Tj ET";
        // Twice as large, with "form" starting at (110, 100), where "page" (ending at 92)
        // has its baseline; and at (100, 50).
        let beside = pdf.form(drawn, one(&font), [2.0, 0.0, 0.0, 2.0, 90.0, 80.0]);
        let below = pdf.form(drawn, one(&font), [2.0, 0.0, 0.0, 2.0, 80.0, 30.0]);
        let content = "BT /F1 10 Tf 72 100 Td (page) Tj ET /Fm1 Do";
        let on_line = pdf.page_in(
            content,
            dictionary! { "Font" => named(one(&font)), "XObject" => named(one(&beside)) },
        );
        let under = pdf.page_in(
            content,
            dictionary! { "Font" => named(one(&font)), "XObject" => named(one(&below)) },
        );
        assert_eq!(
            read(&pdf.finish(&[on_line, under])),
            ["page form", "page\nform"]
        );
    }

    #[test]
    fn a_page_s_own_fonts_are_asked_before_the_shared_ones() {
        let mut pdf = Pdf::new();
        let own = pdf.font_saying(b'a', 'a');
        let shared = pdf.font_saying(b'a', 'b');
        let page = pdf.page_in(
            "BT /F1 10 Tf 72 700 Td (aa) Tj ET",
            dictionary! { "Font" => named(one(&own)) },
        );
        // The page tree's resources are their own object, as a producer's shared ones are.
        let resources = pdf
            .0
            .add_object(dictionary! { "Font" => named(one(&shared)) });
        let tree = pdf.tree(&[page], Object::Reference(resources));
        if let Some(Object::Dictionary(page)) = pdf.0.objects.get_mut(&page) {
            page.set("Parent", tree);
        }
        assert_eq!(read(&pdf.finish_tree(tree)), ["aa"]);
    }

    #[test]
    fn images_are_dropped_and_nothing_else() {
        let mut pdf = Pdf::new();
        let font = pdf.simple_font();
        let image = pdf.0.add_object(Stream::new(
            dictionary! { "Type" => "XObject", "Subtype" => "Image", "Width" => 2, "Height" => 2 },
            vec![0; 12],
        ));
        let page = pdf.page_in(
            "BT /F1 10 Tf 72 700 Td (Hello) Tj ET /Im1 Do",
            dictionary! {
                "Font" => named(one(&font)),
                "XObject" => dictionary! { "Im1" => image },
            },
        );
        let bytes = pdf.finish(&[page]);
        let doc = load(&bytes).map(|(doc, _)| doc).expect("a PDF that loads");
        assert!(doc.get_object(image).is_err());
        assert_eq!(read(&bytes), ["Hello"]);
    }

    /// The PDF without its last three objects, the page tree, the catalog and the table
    /// after them: as a file cut off before its end.
    fn cut_off(whole: &[u8]) -> &[u8] {
        let mut ends = Vec::new();
        let mut at = 0;
        while let Some(found) = whole[at..]
            .windows(6)
            .position(|window| window == b"endobj")
        {
            at += found + b"endobj".len();
            ends.push(at);
        }
        &whole[..ends[ends.len() - 3]]
    }

    #[test]
    fn a_damaged_cross_reference_table_still_reads() {
        let bytes = helvetica("BT /F1 10 Tf 72 700 Td (Hello) Tj ET");
        // No `startxref` to follow: the table has to be rebuilt from the objects in the file.
        let at = bytes
            .windows(b"startxref".len())
            .position(|window| window == b"startxref")
            .expect("a startxref");
        let mut damaged = bytes;
        damaged[at..at + b"startxref".len()].copy_from_slice(b"startxrey");
        assert_eq!(read(&damaged), ["Hello"]);
    }

    #[test]
    fn a_catalog_the_table_does_not_point_to_is_found_again() {
        let bytes = helvetica("BT /F1 10 Tf 72 700 Td (Hello) Tj ET");
        // The trailer's `/Root` names an object that isn't there. The table reads, so nothing
        // fails: the page tree is simply missing, and the table has to be rebuilt.
        let at = bytes
            .windows(b"/Root ".len())
            .position(|window| window == b"/Root ")
            .expect("a trailer");
        let mut stray = bytes;
        stray[at + b"/Root ".len()] = b'9';
        assert_eq!(read(&stray), ["Hello"]);
    }

    #[test]
    fn a_file_cut_off_before_its_end_still_reads() {
        let mut pdf = Pdf::new();
        let font = pdf.simple_font();
        let first = pdf.page("BT /F1 10 Tf 72 700 Td (one) Tj ET", one(&font));
        let second = pdf.page("BT /F1 10 Tf 72 700 Td (two) Tj ET", one(&font));
        let whole = pdf.finish(&[first, second]);
        assert_eq!(read(cut_off(&whole)), ["one", "two"]);
    }

    #[test]
    fn a_cut_off_file_whose_pages_say_nothing_is_not_read() {
        // A page drawing two-byte codes with a font its resources no longer name, as one
        // whose resources were cut off with the end of the file: mended, and with nothing to
        // read, which is said.
        let mut pdf = Pdf::new();
        let page = pdf.page_in("BT /F1 10 Tf 72 700 Td <00030004> Tj ET", dictionary! {});
        let whole = pdf.finish(&[page]);
        assert_eq!(
            page_texts(cut_off(&whole), &mut stop()),
            Err(ReadError::Unreadable)
        );
        // The same page in a whole file is a blank one, and read.
        let texts = read(&whole);
        assert!(texts.len() == 1 && texts[0].trim().is_empty());
    }

    #[test]
    fn what_is_not_a_pdf_is_not_read() {
        assert_eq!(
            page_texts(b"not a pdf", &mut stop()),
            Err(ReadError::Unreadable)
        );
        assert_eq!(
            page_texts(b"%PDF-1.7\nbroken", &mut stop()),
            Err(ReadError::Unreadable)
        );
        assert_eq!(
            page_texts(
                &helvetica("BT /F1 10 Tf 72 700 Td (Hello) Tj ET"),
                &mut || true
            ),
            Err(ReadError::Stopped)
        );
    }

    /// The first page of a PDF, with where each of its characters is.
    fn locate(bytes: &[u8]) -> PageText {
        page_text_at(bytes, 0).expect("a PDF that reads")
    }

    fn near(a: f32, b: f32) -> bool {
        (a - b).abs() < 0.001
    }

    #[test]
    fn each_character_is_where_its_glyph_is_drawn() {
        // Helvetica without widths: every glyph 5 wide at the size 10.
        let page = locate(&helvetica("BT /F1 10 Tf 72 700 Td (Hello) Tj ET"));
        assert_eq!(page.text(), "Hello");
        let spots: Vec<Rect> = page
            .spots
            .iter()
            .map(|spot| spot.expect("a glyph"))
            .collect();
        assert_eq!(spots.len(), 5);
        for (at, spot) in spots.iter().enumerate() {
            assert!(near(spot.x, 72.0 + 5.0 * at as f32), "{spot:?}");
            assert!(near(spot.w, 5.0), "{spot:?}");
            // From a fifth of its height under its baseline to four fifths over.
            assert!(near(spot.y, 698.0), "{spot:?}");
            assert!(near(spot.h, 10.0), "{spot:?}");
        }
        // A space the reader puts in, and a line break, are nowhere.
        let page = locate(&helvetica(
            "BT /F1 10 Tf 72 700 Td (Hello) Tj 30 0 Td (World) Tj 0 -20 Td (again) Tj ET",
        ));
        assert_eq!(page.text(), "Hello World\nagain");
        assert_eq!(page.spots.len(), 17);
        assert_eq!((page.spots[5], page.spots[11]), (None, None));
        // A move is from the start of the line, as "World" was: "again" is under its "W".
        let again = page.spots[12].expect("a glyph");
        assert!(near(again.x, 102.0) && near(again.y, 678.0), "{again:?}");
    }

    #[test]
    fn a_hit_is_shown_where_it_is_drawn() {
        let page = locate(&helvetica(
            "BT /F1 10 Tf 100 700 Td (the needle) Tj 0 -20 Td (and the needle again) Tj ET",
        ));
        assert_eq!(page.text(), "the needle\nand the needle again");
        // Letter, 612 by 792, shown whole and not turned: across and down, each from 0 to 1.
        // A space drawn as a glyph is one with its word.
        let hits = page.hits("NEEDLE");
        assert_eq!(hits.len(), 2, "{hits:?}");
        assert!(
            near(hits[0].x, 120.0 / 612.0) && near(hits[0].w, 30.0 / 612.0),
            "{hits:?}"
        );
        assert!(
            near(hits[0].y, 84.0 / 792.0) && near(hits[0].h, 10.0 / 792.0),
            "{hits:?}"
        );
        assert!(
            near(hits[1].x, 140.0 / 612.0) && near(hits[1].y, 104.0 / 792.0),
            "{hits:?}"
        );
        let whole = page.hits("the needle again");
        assert_eq!(whole.len(), 1, "{whole:?}");
        assert!(near(whole[0].x, 120.0 / 612.0) && near(whole[0].w, 80.0 / 612.0));
        assert!(page.hits("nothing").is_empty());
        assert!(page.hits("").is_empty());
        // Over a space the reader put in, between two strings set apart, a phrase is two runs:
        // "the" ends at 87 and "needle" starts at 102.
        let page = locate(&helvetica(
            "BT /F1 10 Tf 72 700 Td (the) Tj 30 0 Td (needle) Tj ET",
        ));
        assert_eq!(page.text(), "the needle");
        let hits = page.hits("the needle");
        assert_eq!(hits.len(), 2, "{hits:?}");
        assert!(near(hits[0].x, 72.0 / 612.0) && near(hits[0].w, 15.0 / 612.0));
        assert!(near(hits[1].x, 102.0 / 612.0) && near(hits[1].w, 30.0 / 612.0));
        // Set so close that the glyphs nearly touch, they are one run.
        let page = locate(&helvetica(
            "BT /F1 10 Tf 72 700 Td (the) Tj 18 0 Td (needle) Tj ET",
        ));
        let hits = page.hits("the needle");
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert!(near(hits[0].x, 72.0 / 612.0) && near(hits[0].w, 48.0 / 612.0));
    }

    #[test]
    fn a_character_made_of_two_keeps_the_place_of_its_glyph() {
        // A glyph whose map says it is the "fi" ligature, composed to two characters.
        let mut pdf = Pdf::new();
        let font = pdf.cid_font(&[(1, '\u{fb01}', 500), (2, 'n', 500), (3, 'e', 500)]);
        let page = pdf.page("BT /F2 10 Tf 72 700 Td <000100020003> Tj ET", one(&font));
        let page = page_text_at(&pdf.finish(&[page]), 0).expect("a PDF that reads");
        assert_eq!(page.text(), "fine");
        assert_eq!(page.spots.len(), 4);
        assert_eq!(page.spots[0], page.spots[1]);
        let hits = page.hits("in");
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert!(near(hits[0].x, 72.0 / 612.0) && near(hits[0].w, 10.0 / 612.0));
    }

    #[test]
    fn a_page_cropped_and_turned_is_shown_as_it_is() {
        // The page says nothing of its box or its turn: the pages node above it does, which it
        // names as files do, or doesn't, as a file mended by hand may not.
        let page_turned = |turn: i64, link: bool| {
            let mut pdf = Pdf::new();
            let font = pdf.simple_font();
            let stream = pdf.0.add_object(Stream::new(
                dictionary! {},
                b"BT /F1 10 Tf 300 700 Td (Hello) Tj ET".to_vec(),
            ));
            let page = pdf.0.add_object(dictionary! {
                "Type" => "Page", "Contents" => stream,
                "Resources" => dictionary! { "Font" => named(one(&font)) },
            });
            let tree = pdf.0.add_object(dictionary! {
                "Type" => "Pages", "Kids" => vec![Object::Reference(page)], "Count" => 1,
                "MediaBox" => numbers(&[100.0, 100.0, 712.0, 892.0]),
                "CropBox" => numbers(&[200.0, 200.0, 612.0, 892.0]),
                "Rotate" => turn,
            });
            if link && let Some(Object::Dictionary(page)) = pdf.0.objects.get_mut(&page) {
                page.set("Parent", tree);
            }
            page_text_at(&pdf.finish_tree(tree), 0).expect("a PDF that reads")
        };
        // "Hello" at (300, 700) is 100 across and 498 up in the part shown, 412 by 692, and
        // 25 wide and 10 tall. Turned, the part is 692 by 412: the text runs down the page, and
        // what was its height is its width.
        let (over, down) = (412.0, 692.0);
        let places = [
            (
                0,
                Rect {
                    x: 100.0 / over,
                    y: 184.0 / down,
                    w: 25.0 / over,
                    h: 10.0 / down,
                },
            ),
            (
                90,
                Rect {
                    x: 498.0 / down,
                    y: 100.0 / over,
                    w: 10.0 / down,
                    h: 25.0 / over,
                },
            ),
            (
                180,
                Rect {
                    x: 287.0 / over,
                    y: 498.0 / down,
                    w: 25.0 / over,
                    h: 10.0 / down,
                },
            ),
            (
                270,
                Rect {
                    x: 184.0 / down,
                    y: 287.0 / over,
                    w: 10.0 / down,
                    h: 25.0 / over,
                },
            ),
        ];
        for (turn, place) in places {
            for link in [true, false] {
                let shown = page_turned(turn, link);
                assert_eq!(shown.turn, u16::try_from(turn).expect("a quarter or less"));
                assert_eq!(
                    shown.crop,
                    Rect {
                        x: 200.0,
                        y: 200.0,
                        w: over,
                        h: down
                    }
                );
                let hits = shown.hits("hello");
                assert_eq!(hits.len(), 1, "{hits:?}");
                let hit = hits[0];
                assert!(
                    near(hit.x, place.x)
                        && near(hit.y, place.y)
                        && near(hit.w, place.w)
                        && near(hit.h, place.h),
                    "{hit:?}"
                );
            }
        }
    }

    #[test]
    fn what_is_outside_the_part_shown_is_not_a_hit() {
        let mut pdf = Pdf::new();
        let font = pdf.simple_font();
        let stream = pdf.0.add_object(Stream::new(
            dictionary! {},
            b"BT /F1 10 Tf 90 700 Td (Hello) Tj ET".to_vec(),
        ));
        let page = pdf.0.add_object(dictionary! {
            "Type" => "Page", "Contents" => stream,
            "Resources" => dictionary! { "Font" => named(one(&font)) },
            "MediaBox" => numbers(&[100.0, 0.0, 612.0, 792.0]),
        });
        let bytes = pdf.finish(&[page]);
        let shown = page_text_at(&bytes, 0).expect("a PDF that reads");
        assert_eq!(shown.text(), "Hello");
        // Drawn from 90, under the box's left edge at 100: the two first glyphs aren't shown,
        // and the rest starts at the edge.
        let hits = shown.hits("Hello");
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert!(
            near(hits[0].x, 0.0) && near(hits[0].w, 15.0 / 512.0),
            "{hits:?}"
        );
        // A page that isn't there isn't read.
        assert_eq!(page_text_at(&bytes, 1).err(), Some(ReadError::Unreadable));
    }
}
