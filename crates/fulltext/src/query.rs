// Copyright (C) 2026 Koimsurai
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.
// Added in the toxomo/Arke fork: the full-text index.

//! What a query asks for: the phrases a document must contain, and the CJK terms that narrow
//! the search down to the documents that can contain them.
//!
//! - [`Mode::All`] (the usual): one phrase per run of Western characters or CJK characters, all
//!   of which the document must contain somewhere.
//! - [`Mode::Any`]: at least one of them.
//! - [`Mode::Phrase`]: the whole query as typed, in one piece.

use crate::tokenize::{fold, is_cjk, is_word, lower};

/// How the words of a query combine.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    /// Every phrase, wherever each is in the document.
    #[default]
    All,
    /// At least one phrase.
    Any,
    /// The whole query as one phrase.
    Phrase,
}

/// What a phrase is made of, which decides how a whole-word match is bounded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PhraseKind {
    /// Only CJK characters: matched as it is, and in one piece.
    Cjk,
    /// Only Western characters: a whole-word match is bounded by non-word characters.
    Word,
    /// A mix, or with punctuation inside: matched as written.
    Mixed,
}

/// One piece of text to find.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Phrase {
    /// The characters to find, in the form [`crate::tokenize`] leaves text in.
    pub text: String,
    /// What it is made of.
    pub kind: PhraseKind,
}

/// A query, read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Query {
    /// The phrases to find, in the order they were typed.
    pub phrases: Vec<Phrase>,
    /// The CJK terms of the query: a document with all of them is the only kind that can match.
    pub cjk_terms: Vec<String>,
}

/// Reads a query. With `case_sensitive`, upper and lower case have to be the same on both sides.
pub fn analyze(query: &str, mode: Mode, case_sensitive: bool) -> Query {
    let composed = crate::tokenize::normalize(query);
    let mut out = Query::default();

    if mode == Mode::Phrase {
        let joined = one_line(&composed);
        if joined.is_empty() {
            return out;
        }
        let text = if case_sensitive {
            joined
        } else {
            joined.to_lowercase()
        };
        let characters: Vec<char> = text.chars().collect();
        out.cjk_terms = cjk_terms(&characters, true);
        out.phrases.push(Phrase {
            kind: phrase_kind(&text),
            text,
        });
        return out;
    }

    for (run, cjk) in runs(&composed, case_sensitive) {
        if cjk {
            out.cjk_terms.extend(cjk_terms(&run, false));
        }
        out.phrases.push(Phrase {
            kind: if cjk {
                PhraseKind::Cjk
            } else {
                PhraseKind::Word
            },
            text: run.iter().collect(),
        });
    }
    out
}

/// What `text` is made of.
pub fn phrase_kind(text: &str) -> PhraseKind {
    let (mut cjk, mut word, mut other) = (false, false, false);
    for c in text.chars() {
        if is_cjk(c) {
            cjk = true;
        } else if is_word(c) {
            word = true;
        } else {
            other = true;
        }
    }
    if cjk && !word && !other {
        PhraseKind::Cjk
    } else if word && !cjk && !other {
        PhraseKind::Word
    } else {
        PhraseKind::Mixed
    }
}

/// `text` without the whitespace at its ends, and one space wherever there was any.
fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The query's runs of characters: a Western run (its letters lower case unless `case_sensitive`)
/// or a CJK run, and whether it is the latter.
fn runs(text: &str, case_sensitive: bool) -> Vec<(Vec<char>, bool)> {
    let mut out = Vec::new();
    let mut run: Vec<char> = Vec::new();
    let mut run_cjk = false;
    for raw in text.chars() {
        let c = fold(raw);
        if let Some(letter) = lower(c).filter(|&l| is_word(l)) {
            if !run.is_empty() && run_cjk {
                out.push((std::mem::take(&mut run), true));
            }
            run_cjk = false;
            run.push(if case_sensitive { c } else { letter });
        } else if is_cjk(c) {
            if !run.is_empty() && !run_cjk {
                out.push((std::mem::take(&mut run), false));
            }
            run_cjk = true;
            run.push(c);
        } else if !run.is_empty() {
            out.push((std::mem::take(&mut run), run_cjk));
        }
    }
    if !run.is_empty() {
        out.push((run, run_cjk));
    }
    out
}

/// The CJK terms of `characters`: each pair of neighbouring CJK characters, a character on its
/// own when it is alone in its run, and with `leading` also the first of every run.
fn cjk_terms(characters: &[char], leading: bool) -> Vec<String> {
    let mut out = Vec::new();
    let mut run: Vec<char> = Vec::new();
    let flush = |run: &mut Vec<char>, out: &mut Vec<String>| {
        if run.is_empty() {
            return;
        }
        if leading || run.len() == 1 {
            out.push(run[0].to_string());
        }
        for pair in run.windows(2) {
            out.push(format!("{}{}", pair[0], pair[1]));
        }
        run.clear();
    };
    for &c in characters {
        if is_cjk(c) {
            run.push(c);
        } else {
            flush(&mut run, &mut out);
        }
    }
    flush(&mut run, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cjk_runs_are_phrases_with_pair_terms() {
        let query = analyze("深度学习 技术", Mode::All, false);
        assert_eq!(
            query
                .phrases
                .iter()
                .map(|p| p.text.as_str())
                .collect::<Vec<_>>(),
            ["深度学习", "技术"]
        );
        assert!(query.phrases.iter().all(|p| p.kind == PhraseKind::Cjk));
        for term in ["深度", "度学", "学习", "技术"] {
            assert!(
                query.cjk_terms.contains(&term.to_owned()),
                "{term} is missing from {:?}",
                query.cjk_terms
            );
        }
    }

    #[test]
    fn a_single_cjk_character_is_its_own_term() {
        let query = analyze("标", Mode::All, false);
        assert_eq!(query.phrases.len(), 1);
        assert_eq!(query.phrases[0].text, "标");
        assert_eq!(query.cjk_terms, ["标"]);
    }

    #[test]
    fn punctuation_alone_asks_for_nothing() {
        assert!(analyze("   ,。!", Mode::All, false).phrases.is_empty());
    }

    #[test]
    fn full_width_query_finds_half_width_text() {
        let query = analyze("ＡＢＣ", Mode::All, false);
        assert_eq!(query.phrases.len(), 1);
        assert_eq!(query.phrases[0].text, "abc");
        assert_eq!(query.phrases[0].kind, PhraseKind::Word);
    }

    #[test]
    fn case_is_kept_when_asked() {
        let query = analyze("Hello", Mode::All, true);
        assert_eq!(query.phrases[0].text, "Hello");
    }

    #[test]
    fn phrase_mode_keeps_the_whole_query() {
        let query = analyze("  drive  shaft ", Mode::Phrase, false);
        assert_eq!(query.phrases.len(), 1);
        assert_eq!(query.phrases[0].text, "drive shaft");
        assert_eq!(query.phrases[0].kind, PhraseKind::Mixed);
    }
}
