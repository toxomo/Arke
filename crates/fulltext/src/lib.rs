// Copyright (C) 2026 Koimsurai
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.
// Added in the toxomo/Arke fork: the full-text index.

//! arke-fulltext: the full-text index of a folder's documents.
//!
//! Arke's own `content:` search reads the documents of a folder again for every query, with
//! limits that leave the largest ones out. This crate keeps what was read once, so that a search
//! is answered from the index: every hit, on its page, from documents of any size.
//!
//! - [`tokenize`] reads text into terms: CJK characters one by one and in pairs, Western runs
//!   whole, everything in one composed, folded form on both sides.
//! - [`query`] reads what was typed into the phrases to find.
//! - [`reader`] reads the text of a document: PDF, Office Open XML, or a file of text.
//! - [`pdf`] is how a PDF is read: with every glyph placed, so that words set apart come out
//!   apart, each code through its font's `/ToUnicode` map.
//! - [`build`] reads a folder into documents, and again when its files change.
//! - [`document`] is what is kept of a document: its text, page by page.
//! - [`search`] finds the phrases in the documents, the most hits first.
//! - [`snippet`] is the piece of a page shown with a hit.
//! - [`store`] saves an index as one file, and reads it.
//!
//! This crate draws nothing: the documents come in read, and what is found goes back as data.
//! It should be driven from a background thread, as Arke's other file work is.

pub mod build;
// A font's `/ToUnicode` map, which `pdf` reads codes through.
mod cmap;
// The operators of a content stream, which `pdf` follows.
mod content;
pub mod document;
pub mod pdf;
pub mod query;
pub mod reader;
pub mod search;
pub mod snippet;
pub mod store;
pub mod tokenize;
