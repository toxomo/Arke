// Copyright (C) 2026 Koimsurai
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.
// Added in the toxomo/Arke fork: the full-text index.

//! Indexes a folder from the command line and searches it, to try the index on a real one:
//!
//! ```text
//! cargo run -p arke-fulltext --example index_folder -- <folder> [--text-files=off] [--compare <index.json.gz>] [query...]
//! ```
//!
//! With `--compare`, the text read here is set against what PDF Manager's pdf.js read from the
//! same files (its `index.json.gz`): characters and words per document.

use std::collections::HashMap;
use std::error::Error;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::time::Instant;

use arke_fulltext::build::{self, Settings};
use arke_fulltext::document::{Document, PAGE_BREAK};
use arke_fulltext::search::{Index, Options};
use arke_fulltext::store::{self, Saved};

/// What PDF Manager kept of a document.
#[derive(serde::Deserialize)]
struct OldDocument {
    /// Its path below the folder.
    #[serde(rename = "p")]
    path: String,
    /// Its pages.
    #[serde(rename = "g", default)]
    pages: u32,
    /// Its text, its pages separated by form feeds.
    #[serde(rename = "t", default)]
    text: String,
}

/// What PDF Manager kept of a folder.
#[derive(serde::Deserialize)]
struct OldIndex {
    /// Its documents.
    #[serde(rename = "docs", default)]
    documents: Vec<OldDocument>,
}

/// Characters of text: page breaks and whitespace left out.
fn chars(text: &str) -> usize {
    text.chars()
        .filter(|&c| c != PAGE_BREAK && c != '\u{0c}' && !c.is_whitespace())
        .count()
}

/// Words of two or more letters that start with a letter.
fn words(text: &str) -> usize {
    text.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| word.len() >= 2 && word.starts_with(|c: char| c.is_ascii_alphabetic()))
        .count()
}

/// The first lines of a text, on one line.
fn head(text: &str, lines: usize) -> String {
    let shown: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .take(lines)
        .collect();
    shown.join(" | ").chars().take(200).collect()
}

/// `a` as a percentage of `b`, 0 when `b` is 0.
fn percent(a: usize, b: usize) -> usize {
    (100 * a).checked_div(b).unwrap_or(0)
}

#[expect(clippy::print_stdout, reason = "an example reports by printing")]
fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let usage =
        "usage: index_folder <folder> [--text-files=off] [--compare <index.json.gz>] [query...]";
    let Some(folder) = args.iter().find(|arg| !arg.starts_with("--")) else {
        println!("{usage}");
        return Ok(());
    };
    let text_files = !args.iter().any(|arg| arg == "--text-files=off");
    let (mut compare, mut queries, mut at) = (None, Vec::new(), 0);
    while let Some(arg) = args.get(at) {
        if arg == "--compare" {
            compare = args.get(at + 1);
            at += 2;
        } else {
            if !arg.starts_with("--") && arg != folder {
                queries.push(arg);
            }
            at += 1;
        }
    }
    let settings = Settings {
        text_files,
        ..Settings::default()
    };
    let folder = PathBuf::from(folder);

    let started = Instant::now();
    let found = build::scan(&folder, &settings)?;
    let mut kinds: HashMap<String, usize> = HashMap::new();
    for file in &found {
        *kinds.entry(format!("{:?}", file.kind)).or_default() += 1;
    }
    println!(
        "scan: {} files in {:?}  {kinds:?}",
        found.len(),
        started.elapsed()
    );

    let started = Instant::now();
    let (documents, report) = build::build(&folder, &[], &settings, &mut || false, &mut |_| ())?;
    println!("build: {report:?} in {:?}", started.elapsed());
    let (mut total_chars, mut pages, mut unreadable) = (0, 0, 0);
    for doc in &documents {
        total_chars += chars(&doc.text);
        pages += doc.pages as usize;
        if let Some(why) = &doc.error {
            unreadable += 1;
            println!("  unreadable: {} ({why})", doc.path);
        }
    }
    println!(
        "kept: {} documents, {pages} pages, {total_chars} characters, {unreadable} unreadable",
        documents.len()
    );

    if let Some(old) = compare {
        compare_with(Path::new(old), &documents)?;
    }

    let mut index = Index::new(documents.clone());
    for query in &queries {
        let started = Instant::now();
        let hits = index.search(query, &Options::default());
        println!(
            "search {query:?}: {} documents in {:?}",
            hits.len(),
            started.elapsed()
        );
        for found in hits.iter().take(5) {
            let page = found.hits.first().map_or(0, |hit| hit.page);
            let snippet: String = found.hits.first().map_or(String::new(), |hit| {
                hit.snippet.text.replace(['\n', '\r'], " / ")
            });
            let snippet: String = snippet.chars().take(150).collect();
            println!(
                "  {}  hits={}  first on page {page}: {snippet}",
                index.docs()[found.doc].path,
                found.total_hits
            );
        }
    }

    let dir = tempfile::tempdir()?;
    let path = store::index_path(dir.path(), &folder);
    let saved = Saved {
        version: store::VERSION,
        folder: folder.display().to_string(),
        generated_at_ms: 0,
        documents,
    };
    let started = Instant::now();
    store::save(&path, &saved)?;
    let saving = started.elapsed();
    let started = Instant::now();
    let loaded = store::load(&path)?;
    println!(
        "store: {} bytes, saved in {saving:?}, loaded in {:?} ({} documents)",
        std::fs::metadata(&path)?.len(),
        started.elapsed(),
        loaded.documents.len()
    );
    Ok(())
}

/// Sets what was read here against what pdf.js read, document by document.
#[expect(clippy::print_stdout, reason = "an example reports by printing")]
fn compare_with(old: &Path, documents: &[Document]) -> Result<(), Box<dyn Error>> {
    let mut json = Vec::new();
    flate2::read::GzDecoder::new(std::fs::File::open(old)?).read_to_end(&mut json)?;
    let old: OldIndex = serde_json::from_slice(&json)?;
    let now: HashMap<&str, &Document> = documents
        .iter()
        .map(|doc| (doc.path.as_str(), doc))
        .collect();
    println!(
        "compare with pdf.js: {} documents there, {} here",
        old.documents.len(),
        documents.len()
    );
    let (mut old_chars, mut new_chars, mut old_words, mut new_words) = (0, 0, 0, 0);
    for (at, before) in old.documents.iter().enumerate() {
        let Some(after) = now.get(before.path.as_str()) else {
            println!("  only there: {}", before.path);
            continue;
        };
        let (oc, nc, ow, nw) = (
            chars(&before.text),
            chars(&after.text),
            words(&before.text),
            words(&after.text),
        );
        old_chars += oc;
        new_chars += nc;
        old_words += ow;
        new_words += nw;
        println!(
            "  {:>3}% of the characters, {:>3}% of the words  pages {} vs {}  {}",
            percent(nc, oc),
            percent(nw, ow),
            before.pages,
            after.pages,
            before.path
        );
        if at == 0 {
            println!("    pdf.js: {}", head(&before.text, 3));
            println!("    arke  : {}", head(&after.text, 3));
        }
    }
    println!(
        "  all: {}% of the characters, {}% of the words",
        percent(new_chars, old_chars),
        percent(new_words, old_words)
    );
    Ok(())
}
