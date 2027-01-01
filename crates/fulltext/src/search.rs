// Copyright (C) 2026 Koimsurai
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.
// Added in the toxomo/Arke fork: the full-text index.

//! The documents of a folder, ready to be searched, and the search in them.
//!
//! Only CJK terms are posted: each one, and the documents that contain it. The terms of a query
//! narrow the search down to the documents that contain all of them. Western terms are not
//! posted, because one is often part of another (`learn` in `learning`) and a query should find
//! it there: those queries read every document. A document that passes is then read for the
//! phrases themselves: where each is, on which page, and how often.
//!
//! The lower-case text of the documents read is kept for the next search, up to a budget.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;

use parking_lot::Mutex;

use crate::document::{Document, page_of, page_range};
use crate::query::{Mode, PhraseKind, analyze};
use crate::snippet::{self, Snippet};
use crate::tokenize::{for_each_term, is_cjk};

/// Bytes of lower-case document text kept between searches.
const LOWER_BUDGET: usize = 64 * 1024 * 1024;
/// Most occurrences of one phrase that are counted in a document.
const MAX_OCCURRENCES: usize = 5000;
/// What a hit in the document's name is worth, in hits of its text.
const NAME_WEIGHT: usize = 8;

/// How a search is made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Options {
    /// How the phrases of the query combine.
    pub mode: Mode,
    /// Whether Western phrases have to be whole words.
    pub whole_word: bool,
    /// Whether upper and lower case have to be the same on both sides.
    pub case_sensitive: bool,
    /// Most documents returned.
    pub limit_files: usize,
    /// Most hits listed for a document.
    pub max_hits_per_file: usize,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            mode: Mode::All,
            whole_word: false,
            case_sensitive: false,
            limit_files: 200,
            max_hits_per_file: 20,
        }
    }
}

/// One place a phrase of the query is in a document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hit {
    /// The page it is on: 1-based.
    pub page: usize,
    /// The text around it, with the phrases marked.
    pub snippet: Snippet,
}

/// A document the query was found in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileHits {
    /// The document, as an index into [`Index::docs`].
    pub doc: usize,
    /// Its hits in the text, and those in its name times [`NAME_WEIGHT`]: what orders results.
    pub score: usize,
    /// How many times the phrases are in its text.
    pub total_hits: usize,
    /// The first hits, in the order they are in the text.
    pub hits: Vec<Hit>,
}

/// The documents of a folder, ready to be searched. Searched from more than one thread at once:
/// the lower-case text is made as a document is first asked for.
#[derive(Debug, Default)]
pub struct Index {
    docs: Vec<Document>,
    /// CJK term → the documents that contain it, ascending.
    postings: HashMap<Box<str>, Vec<u32>>,
    /// Lower-case text by document: what case-insensitive searches read.
    lower: Mutex<Lower>,
}

/// The lower-case text of the documents read so far.
#[derive(Debug, Default)]
struct Lower {
    texts: HashMap<usize, Arc<str>>,
    /// Bytes in `texts`.
    bytes: usize,
}

impl Index {
    /// Indexes `docs` for searching.
    pub fn new(docs: Vec<Document>) -> Self {
        let mut postings: HashMap<Box<str>, Vec<u32>> = HashMap::new();
        for (id, doc) in docs.iter().enumerate() {
            for text in [doc.path.as_str(), doc.text.as_str()] {
                for_each_term(text, &mut |term| post(&mut postings, term, id as u32));
            }
        }
        Self {
            docs,
            postings,
            lower: Mutex::default(),
        }
    }

    /// The documents, in the order they were given.
    pub fn docs(&self) -> &[Document] {
        &self.docs
    }

    /// The documents the query is in, the ones with the most hits first, then by path.
    pub fn search(&self, query: &str, opts: &Options) -> Vec<FileHits> {
        let analyzed = analyze(query, opts.mode, opts.case_sensitive);
        if analyzed.phrases.is_empty() {
            return Vec::new();
        }

        let mut results = Vec::new();
        for id in self.candidates(&analyzed.cjk_terms) {
            let doc = &self.docs[id];
            let name_folded = (!opts.case_sensitive).then(|| doc.path.to_lowercase());
            let name = name_folded.as_deref().unwrap_or(doc.path.as_str());
            let folded = (!opts.case_sensitive).then(|| self.keep_lower(id));
            let text = folded.as_deref().unwrap_or(doc.text.as_str());

            let mut offsets: Vec<usize> = Vec::new();
            let (mut name_hits, mut any, mut all) = (0usize, false, true);
            for phrase in &analyzed.phrases {
                let in_name = occurrences(name, &phrase.text, opts.whole_word, phrase.kind);
                let in_text = occurrences(text, &phrase.text, opts.whole_word, phrase.kind);
                if in_name.is_empty() && in_text.is_empty() {
                    all = false;
                } else {
                    any = true;
                }
                name_hits += in_name.len();
                offsets.extend(in_text);
            }
            let found = match opts.mode {
                Mode::Any => any,
                Mode::All | Mode::Phrase => all,
            };
            if !found {
                continue;
            }

            offsets.sort_unstable();
            offsets.dedup();
            let hits = offsets
                .iter()
                .take(opts.max_hits_per_file)
                .map(|&at| {
                    let Range { start, end } = page_range(&doc.text, at);
                    Hit {
                        page: page_of(&doc.text, at),
                        snippet: snippet::make(
                            &doc.text[start..end],
                            &analyzed.phrases,
                            Some(at - start),
                            opts.case_sensitive,
                        ),
                    }
                })
                .collect();
            results.push(FileHits {
                doc: id,
                score: offsets.len() + NAME_WEIGHT * name_hits,
                total_hits: offsets.len(),
                hits,
            });
        }

        results.sort_by(|a, b| {
            b.score
                .cmp(&a.score)
                .then_with(|| self.docs[a.doc].path.cmp(&self.docs[b.doc].path))
        });
        results.truncate(opts.limit_files);
        results
    }

    /// The documents that contain every one of `terms`: all of them when there are none.
    fn candidates(&self, terms: &[String]) -> Vec<usize> {
        let mut found: Option<Vec<usize>> = None;
        for term in terms {
            let Some(posted) = self.postings.get(term.as_str()) else {
                return Vec::new();
            };
            let posted: Vec<usize> = posted.iter().map(|&id| id as usize).collect();
            found = Some(match found {
                None => posted,
                Some(before) => before
                    .into_iter()
                    .filter(|id| posted.binary_search(id).is_ok())
                    .collect(),
            });
        }
        found.unwrap_or_else(|| (0..self.docs.len()).collect())
    }

    /// Makes sure the lower-case text of document `id` is kept.
    /// The lower-case text of document `id`, made if it wasn't yet. Kept for the next search up to
    /// a budget.
    fn keep_lower(&self, id: usize) -> Arc<str> {
        if let Some(text) = self.lower.lock().texts.get(&id) {
            return Arc::clone(text);
        }
        let folded: Arc<str> = self.docs[id].text.to_lowercase().into();
        let mut lower = self.lower.lock();
        if lower.bytes + folded.len() > LOWER_BUDGET {
            lower.texts.clear();
            lower.bytes = 0;
        }
        lower.bytes += folded.len();
        lower.texts.insert(id, Arc::clone(&folded));
        folded
    }
}

/// Notes that document `id` has the CJK term `term`; Western terms are not posted.
fn post(postings: &mut HashMap<Box<str>, Vec<u32>>, term: &str, id: u32) {
    if !term.chars().any(is_cjk) {
        return;
    }
    let documents = postings.entry(term.into()).or_default();
    if documents.last() != Some(&id) {
        documents.push(id);
    }
}

/// Where `needle` is in `text`: each place, or only those bounded by non-word characters when
/// `whole_word` and the needle is Western. At most [`MAX_OCCURRENCES`].
fn occurrences(text: &str, needle: &str, whole_word: bool, kind: PhraseKind) -> Vec<usize> {
    let mut found = Vec::new();
    if needle.is_empty() {
        return found;
    }
    let bounded = whole_word && matches!(kind, PhraseKind::Word | PhraseKind::Mixed);
    let mut from = 0;
    while let Some(at) = text[from..].find(needle) {
        let (start, end) = (from + at, from + at + needle.len());
        from = end;
        if bounded && !between_words(text, start, end) {
            continue;
        }
        found.push(start);
        if found.len() == MAX_OCCURRENCES {
            break;
        }
    }
    found
}

/// Whether `text[start..end]` has no letter, digit or `_` right beside it.
fn between_words(text: &str, start: usize, end: usize) -> bool {
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    !text[..start].chars().next_back().is_some_and(word)
        && !text[end..].chars().next().is_some_and(word)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(path: &str, text: &str) -> Document {
        Document {
            path: path.to_owned(),
            size: 100,
            mtime_ms: 1_700_000_000_000,
            pages: 3,
            text: text.to_owned(),
            error: None,
        }
    }

    fn search(docs: Vec<Document>, query: &str) -> (Index, Vec<String>) {
        let index = Index::new(docs);
        let found = index.search(query, &Options::default());
        let paths = found
            .iter()
            .map(|hits| index.docs()[hits.doc].path.clone())
            .collect();
        (index, paths)
    }

    #[test]
    fn a_cjk_phrase_has_to_be_in_one_piece() {
        let (_, paths) = search(
            vec![
                doc("a.pdf", "机器学习很有趣，值得深入研究"),
                doc("b.pdf", "机器很聪明，学习要靠自己"),
                doc("c.pdf", "今天天气不错"),
            ],
            "机器学习",
        );
        assert_eq!(paths, ["a.pdf"]);
    }

    #[test]
    fn a_single_cjk_character_and_a_western_substring_are_found() {
        let docs = vec![
            doc("a.pdf", "关键词提取是搜索的基础"),
            doc("b.pdf", "The learner studies learning algorithms"),
            doc("c.pdf", "nothing here"),
        ];
        assert_eq!(search(docs.clone(), "键").1, ["a.pdf"]);
        assert_eq!(search(docs, "learn").1, ["b.pdf"]);
    }

    #[test]
    fn a_hit_in_the_name_outranks_many_in_the_text() {
        let (_, paths) = search(
            vec![
                doc("报销制度.pdf", "公司差旅与费用说明"),
                doc("随便.pdf", "报销流程 报销标准 报销单据 报销审批 报销指南"),
            ],
            "报销",
        );
        // Both have the phrase; the one hit in the first file's name counts for more than the
        // five in the second file's text.
        assert_eq!(paths.len(), 2);
        assert_eq!(paths[0], "报销制度.pdf");
    }

    #[test]
    fn every_word_of_a_query_has_to_be_there() {
        let docs = vec![
            doc("a.pdf", "apple banana cherry"),
            doc("b.pdf", "apple only"),
        ];
        assert_eq!(search(docs.clone(), "apple banana").1, ["a.pdf"]);
        let index = Index::new(docs);
        let found = index.search(
            "apple cherry",
            &Options {
                mode: Mode::Any,
                ..Options::default()
            },
        );
        assert_eq!(found.len(), 2);
    }

    #[test]
    fn a_cjk_file_name_is_found() {
        let (_, paths) = search(vec![doc("项目计划书.pdf", "空的正文")], "计划");
        assert_eq!(paths, ["项目计划书.pdf"]);
    }

    #[test]
    fn whole_words_and_case_when_asked() {
        let docs = vec![
            doc("a.pdf", "The learner studies learning algorithms"),
            doc("b.pdf", "Hello there"),
        ];
        let whole = Options {
            whole_word: true,
            ..Options::default()
        };
        assert!(Index::new(docs.clone()).search("learn", &whole).is_empty());
        assert_eq!(Index::new(docs.clone()).search("learning", &whole).len(), 1);
        let cased = Options {
            case_sensitive: true,
            ..Options::default()
        };
        assert_eq!(Index::new(docs.clone()).search("hello", &cased).len(), 0);
        assert_eq!(Index::new(docs).search("Hello", &cased).len(), 1);
    }

    #[test]
    fn hits_are_on_their_pages_with_a_snippet() {
        let index = Index::new(vec![doc(
            "a.pdf",
            "first page\x0csecond page\x0cthe needle is here",
        )]);
        let found = index.search("needle", &Options::default());
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].total_hits, 1);
        assert_eq!(found[0].hits[0].page, 3);
        assert!(found[0].hits[0].snippet.text.contains("needle"));
    }
}
