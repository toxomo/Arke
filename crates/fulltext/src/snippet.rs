// Copyright (C) 2026 Koimsurai
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.
// Added in the toxomo/Arke fork: the full-text index.

//! The piece of a page's text shown with a hit, and where in it the phrases are.
//!
//! The hit's line is in the middle, with what comes before and after it on that line around it.
//! The end of the line above and the start of the line below are added, so that the hit is in
//! the first two lines of the snippet whatever the list cuts off: a parts table has dozens of
//! short lines, and the hit is often far down the page.
//!
//! Offsets are in bytes, at character boundaries.

use std::ops::Range;

use crate::query::Phrase;
use crate::tokenize::lower;

/// Characters of the hit's line kept before and after the hit.
const BEFORE: usize = 55;
const AFTER: usize = 110;
/// Characters of the lines above and below that are shown.
const ABOVE: usize = 45;
const BELOW: usize = 60;
/// Characters a cut is moved, at most, to keep a word whole.
const ALIGN: usize = 16;
/// Characters shown when there is nothing to centre on.
const HEAD: usize = 200;

/// A piece of text with the phrases marked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snippet {
    /// The text, its lines separated by `\n`.
    pub text: String,
    /// Where in [`Self::text`] the phrases are, in order and not overlapping.
    pub ranges: Vec<Range<usize>>,
}

/// Whether a cut beside `c` would split a word.
fn word_char(c: char) -> bool {
    matches!(
        c,
        'A'..='Z'
            | 'a'..='z'
            | '0'..='9'
            | '_'
            | '\u{c0}'..='\u{24f}'
            | '\u{3040}'..='\u{30ff}'
            | '\u{3400}'..='\u{9fff}'
            | '\u{f900}'..='\u{faff}'
            | '\u{ac00}'..='\u{d7af}'
    )
}

/// `text` to match in: as it is, or every character in lower case.
fn to_match(text: &[char], case_sensitive: bool) -> Vec<char> {
    if case_sensitive {
        text.to_vec()
    } else {
        text.iter().map(|&c| lower(c).unwrap_or(c)).collect()
    }
}

/// The byte offset of every character of `chars`, and of its end.
fn byte_offsets(chars: &[char]) -> Vec<usize> {
    let mut out = Vec::with_capacity(chars.len() + 1);
    let mut at = 0;
    for &c in chars {
        out.push(at);
        at += c.len_utf8();
    }
    out.push(at);
    out
}

/// The first place `needle` is in `hay`, from `from` on.
fn find(hay: &[char], needle: &[char], from: usize) -> Option<usize> {
    (from..=hay.len().saturating_sub(needle.len())).find(|&at| hay[at..].starts_with(needle))
}

/// The snippet of `page` around the hit at `center` (a byte offset), or around the first place a
/// phrase is in it when `center` is `None`. Nothing found gives the start of the page.
pub fn make(
    page: &str,
    phrases: &[Phrase],
    center: Option<usize>,
    case_sensitive: bool,
) -> Snippet {
    let chars: Vec<char> = page.chars().collect();
    let offsets = byte_offsets(&chars);
    let hay = to_match(&chars, case_sensitive);
    let needles: Vec<Vec<char>> = phrases
        .iter()
        .map(|p| to_match(&p.text.chars().collect::<Vec<_>>(), case_sensitive))
        .collect();
    let first = center
        .and_then(|byte| offsets.binary_search(&byte).ok())
        .or_else(|| {
            needles
                .iter()
                .filter_map(|needle| find(&hay, needle, 0))
                .min()
        });
    let Some(first) = first else {
        return Snippet {
            text: chars.iter().take(HEAD).collect(),
            ranges: Vec::new(),
        };
    };

    // Where each line begins; the lines are numbered from 0, as `split('\n')` numbers them.
    let mut starts = vec![0];
    for (at, &c) in chars.iter().enumerate() {
        if c == '\n' {
            starts.push(at + 1);
        }
    }
    let end_of = |line: usize| starts.get(line + 1).map_or(chars.len(), |&start| start - 1);
    let line = chars[..first].iter().filter(|&&c| c == '\n').count();
    let (line_start, line_end) = (starts[line], end_of(line));

    // The hit's line, from `BEFORE` the hit to `AFTER` it, then moved off words.
    let mut frag_start = line_start.max(first.saturating_sub(BEFORE));
    let mut frag_end = line_end.min(first + AFTER);
    for _ in 0..ALIGN {
        if frag_start == line_start
            || !word_char(chars[frag_start - 1])
            || !word_char(chars[frag_start])
        {
            break;
        }
        frag_start -= 1;
    }
    for _ in 0..ALIGN {
        if frag_end == line_end || !word_char(chars[frag_end - 1]) || !word_char(chars[frag_end]) {
            break;
        }
        frag_end += 1;
    }

    let mut parts: Vec<String> = Vec::new();
    if line > 0 {
        // The end of the line above.
        let (above_start, above_end) = (starts[line - 1], end_of(line - 1));
        let mut from = above_start.max(above_end.saturating_sub(ABOVE));
        for _ in 0..ALIGN {
            if from == above_start || !word_char(chars[from - 1]) || !word_char(chars[from]) {
                break;
            }
            from -= 1;
        }
        let mut part = String::new();
        if from > above_start {
            part.push('…');
        }
        part.extend(&chars[from..above_end]);
        parts.push(part);
    }
    {
        let mut part = String::new();
        if frag_start > line_start {
            part.push('…');
        }
        part.extend(&chars[frag_start..frag_end]);
        if frag_end < line_end {
            part.push('…');
        }
        parts.push(part);
    }
    if let Some(below_start) = starts.get(line + 1).copied() {
        // The start of the line below.
        let below_end = end_of(line + 1);
        let mut to = below_end.min(below_start + BELOW);
        for _ in 0..ALIGN {
            if to == below_end || !word_char(chars[to - 1]) || !word_char(chars[to]) {
                break;
            }
            to += 1;
        }
        let mut part = String::new();
        part.extend(&chars[below_start..to]);
        if to < below_end {
            part.push('…');
        }
        parts.push(part);
    }

    let text = parts.join("\n");
    Snippet {
        ranges: ranges_in(&text, &needles, case_sensitive),
        text,
    }
}

/// Where `needles` (folded as `to_match` folds them) are in `text`: in order, none inside another.
fn ranges_in(text: &str, needles: &[Vec<char>], case_sensitive: bool) -> Vec<Range<usize>> {
    let chars: Vec<char> = text.chars().collect();
    let hay = to_match(&chars, case_sensitive);
    let mut found = Vec::new();
    for needle in needles {
        let mut from = 0;
        while let Some(at) = find(&hay, needle, from) {
            found.push((at, at + needle.len()));
            from = at + needle.len();
        }
    }
    found.sort_unstable();
    let offsets = byte_offsets(&chars);
    let mut end = 0;
    let mut ranges = Vec::new();
    for (start, stop) in found {
        if start < end {
            continue;
        }
        ranges.push(offsets[start]..offsets[stop]);
        end = stop;
    }
    ranges
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::{Mode, analyze};

    fn phrases(query: &str) -> Vec<Phrase> {
        analyze(query, Mode::All, false).phrases
    }

    #[test]
    fn the_hit_is_marked_in_a_long_line() {
        let page = format!("{}深度学习改变世界{}", "A".repeat(200), "B".repeat(300));
        let snippet = make(&page, &phrases("深度学习"), None, false);
        assert!(snippet.text.contains("深度学习"));
        assert_eq!(snippet.ranges.len(), 1);
        assert_eq!(&snippet.text[snippet.ranges[0].clone()], "深度学习");
        assert!(snippet.text.starts_with('…') && snippet.text.ends_with('…'));
    }

    #[test]
    fn a_hit_far_down_a_table_is_in_the_first_two_lines() {
        let lines = [
            "PRIMARY PAN FEEDER ASSEMBLY",
            "H9940000 CLAMP STRIP 1 17",
            "HF654X COMPRESSION SPRING 8",
            "BB00275056 FASTENER SUB KIT 12",
            "HS0510617 PLATE 1",
            "VIBRATOR UNIT, HYDRAULIC SCREW IN MEMBER",
            "Copyright Sandvik",
        ];
        let page = lines.join("\n");
        let center = page.find("HYDRAULIC");
        let snippet = make(&page, &phrases("hydraulic"), center, false);
        let shown: Vec<&str> = snippet.text.split('\n').collect();
        assert!(shown.len() >= 2);
        assert!(
            shown[..2].join("\n").contains("HYDRAULIC"),
            "{}",
            snippet.text
        );
        assert!(snippet.text.contains("VIBRATOR UNIT"));
        assert_eq!(snippet.ranges.len(), 1);
    }

    #[test]
    fn every_marked_range_is_a_phrase() {
        let page = "intro line\nthe drive shaft transmits power\noutro line";
        let snippet = make(page, &phrases("drive"), page.find("drive"), false);
        assert!(snippet.text.contains("drive"));
        for range in snippet.ranges {
            assert_eq!(snippet.text[range].to_lowercase(), "drive");
        }
    }

    #[test]
    fn without_a_hit_the_start_of_the_page_is_shown() {
        let page = "nothing to see".repeat(20);
        let snippet = make(&page, &phrases("needle"), None, false);
        assert_eq!(snippet.text.chars().count(), HEAD);
        assert!(snippet.ranges.is_empty());
    }
}
