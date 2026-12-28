// Copyright (C) 2026 Koimsurai
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.
// Added in the toxomo/Arke fork: the full-text index.

//! One document of the index, and where in its text the pages are.

use std::ops::Range;

use serde::{Deserialize, Serialize};

/// Between the text of two pages, so that a hit can be placed on its page.
pub const PAGE_BREAK: char = '\u{0c}';

/// What the index keeps of a document.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Document {
    /// Its path below the folder that was indexed, with `/` between the names.
    pub path: String,
    /// Its size in bytes when it was read.
    pub size: u64,
    /// When it was last modified, in milliseconds since the Unix epoch.
    pub mtime_ms: u64,
    /// Its pages, 0 for a document without pages.
    pub pages: u32,
    /// Its text, page after page, with a [`PAGE_BREAK`] between two pages.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub text: String,
    /// Why it couldn't be read, when it couldn't: no text was taken from it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// The page `offset` is on: 1-based, and 1 for text without page breaks.
pub fn page_of(text: &str, offset: usize) -> usize {
    1 + text[..offset.min(text.len())].matches(PAGE_BREAK).count()
}

/// Where the text of the page `offset` is on begins and ends in `text`.
pub fn page_range(text: &str, offset: usize) -> Range<usize> {
    let at = offset.min(text.len());
    let start = text[..at]
        .rfind(PAGE_BREAK)
        .map_or(0, |found| found + PAGE_BREAK.len_utf8());
    let end = text[at..]
        .find(PAGE_BREAK)
        .map_or(text.len(), |found| at + found);
    start..end
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEXT: &str = "one\ntwo\x0cthree\x0cfour";

    fn at(needle: &str) -> usize {
        TEXT.find(needle).unwrap_or(0)
    }

    #[test]
    fn pages_are_counted_from_one() {
        assert_eq!(page_of(TEXT, 0), 1);
        assert_eq!(page_of(TEXT, at("two")), 1);
        assert_eq!(page_of(TEXT, at("three")), 2);
        assert_eq!(page_of(TEXT, at("four")), 3);
    }

    #[test]
    fn a_page_ends_where_the_next_begins() {
        assert_eq!(&TEXT[page_range(TEXT, at("two"))], "one\ntwo");
        assert_eq!(&TEXT[page_range(TEXT, at("three"))], "three");
        assert_eq!(&TEXT[page_range(TEXT, at("four"))], "four");
    }
}
