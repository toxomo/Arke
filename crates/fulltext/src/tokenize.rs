// Copyright (C) 2026 Koimsurai
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.
// Added in the toxomo/Arke fork: the full-text index.

//! Characters and terms.
//!
//! Both sides of a search read text the same way: composed (NFKC) when it is written, then each
//! character folded on its own here. Full-width ASCII becomes ASCII and upper case becomes lower
//! case, so `ＡＢＣ` finds `abc` whichever side either is on.
//!
//! - Han, kana and hangul characters (together "CJK") give a term each and one more for each
//!   pair of neighbours, so Chinese is searched without a dictionary.
//! - A run of ASCII letters, digits and underscores is one term.
//! - Everything else separates terms.

use unicode_normalization::UnicodeNormalization;

/// Whether `c` is a han, kana or hangul character.
pub fn is_cjk(c: char) -> bool {
    matches!(
        c,
        '\u{3040}'..='\u{30ff}'
            | '\u{31f0}'..='\u{31ff}'
            | '\u{3400}'..='\u{4dbf}'
            | '\u{4e00}'..='\u{9fff}'
            | '\u{f900}'..='\u{faff}'
            | '\u{ac00}'..='\u{d7af}'
            | '\u{1100}'..='\u{11ff}'
    )
}

/// Whether `c` continues a Western term.
pub fn is_word(c: char) -> bool {
    matches!(c, 'a'..='z' | '0'..='9' | '_')
}

/// The text composed (NFKC), its case as written: the form documents are stored in.
pub fn normalize(text: &str) -> String {
    text.nfkc().collect()
}

/// Full-width space and full-width ASCII as their half-width forms.
pub(crate) fn fold(c: char) -> char {
    match c {
        '\u{3000}' => ' ',
        '\u{ff01}'..='\u{ff5e}' => char::from_u32(u32::from(c) - 0xfee0).unwrap_or(c),
        _ => c,
    }
}

/// `c` in lower case where that is one character. `İ` and the like lower to two, and stay as
/// they are, on both sides.
pub(crate) fn lower(c: char) -> Option<char> {
    let mut letters = c.to_lowercase();
    let first = letters.next()?;
    letters.next().is_none().then_some(first)
}

/// Calls `term` for every term of `text`, in order.
pub fn for_each_term(text: &str, term: &mut dyn FnMut(&str)) {
    fn flush(word: &mut String, term: &mut dyn FnMut(&str)) {
        if !word.is_empty() {
            term(word);
            word.clear();
        }
    }

    let mut word = String::new();
    let mut previous_cjk: Option<char> = None;
    let mut buffer = String::with_capacity(8);
    for raw in text.chars() {
        let c = fold(raw);
        if let Some(letter) = lower(c).filter(|&l| is_word(l)) {
            word.push(letter);
            previous_cjk = None;
        } else if is_cjk(c) {
            flush(&mut word, term);
            buffer.clear();
            buffer.push(c);
            term(&buffer);
            if let Some(previous) = previous_cjk {
                buffer.clear();
                buffer.push(previous);
                buffer.push(c);
                term(&buffer);
            }
            previous_cjk = Some(c);
        } else {
            flush(&mut word, term);
            previous_cjk = None;
        }
    }
    flush(&mut word, term);
}

/// Every term of `text`, in order.
pub fn terms(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for_each_term(text, &mut |term| out.push(term.to_owned()));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn western_runs_are_terms() {
        assert_eq!(
            terms("Hello World abc123 PDF-2024!"),
            ["hello", "world", "abc123", "pdf", "2024"]
        );
    }

    #[test]
    fn full_width_ascii_folds() {
        assert_eq!(terms("ＡＢＣ１２３"), ["abc123"]);
    }

    #[test]
    fn cjk_gives_single_and_pair_terms() {
        let found = terms("机器学习");
        for term in ["机", "器", "学", "习", "机器", "器学", "学习"] {
            assert!(
                found.contains(&term.to_owned()),
                "{term} is missing from {found:?}"
            );
        }
        assert_eq!(found.len(), 7);
    }

    #[test]
    fn a_space_ends_cjk_pairs() {
        assert!(!terms("机器 学习").contains(&"器学".to_owned()));
    }
}
