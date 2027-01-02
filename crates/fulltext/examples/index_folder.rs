// Copyright (C) 2026 Koimsurai
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.
// Added in the toxomo/Arke fork: the full-text index.

//! Indexes a folder from the command line and searches it, to try the index on a real one:
//!
//! ```text
//! cargo run -p arke-fulltext --example index_folder -- <folder> [--text-files=off]
//!     [--compare <index.json.gz>] [--sample=<part of a document's name>]
//!     [--only=<part of a file's name>] [--page=<n, from 1>] [query...]
//! ```
//!
//! With `--compare`, the text read here is set against what PDF Manager's pdf.js read from the
//! same files (its `index.json.gz`): characters and words per document, words run together and
//! letters cut loose, and with `--sample`, a page of one document from both. With `--only`,
//! just the files whose name has that part are read, to look at a few closely; `--page` shows
//! one page of each.

use std::collections::HashMap;
use std::error::Error;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use arke_fulltext::build::{self, Settings};
use arke_fulltext::document::{Document, PAGE_BREAK};
use arke_fulltext::reader;
use arke_fulltext::search::{Index, Options};
use arke_fulltext::store::{self, Saved};

/// What was asked on the command line.
struct Ask {
    folder: PathBuf,
    settings: Settings,
    /// PDF Manager's index, to compare with.
    compare: Option<String>,
    /// Part of a document's name: a page of it is shown from both readings.
    sample: Option<String>,
    /// Part of a file's name: only the files with it are read.
    only: Option<String>,
    /// A page of the files read with `only`, from 1: its text is shown.
    page: Option<usize>,
    queries: Vec<String>,
}

impl Ask {
    #[expect(clippy::print_stdout, reason = "an example reports by printing")]
    fn of_args() -> Option<Self> {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let usage = "usage: index_folder <folder> [--text-files=off] [--compare <index.json.gz>] \
                     [--sample=<part of a document's name>] [--only=<part of a file's name>] \
                     [--page=<n, from 1>] [query...]";
        let Some(folder) = args.iter().find(|arg| !arg.starts_with("--")) else {
            println!("{usage}");
            return None;
        };
        let part = |prefix: &str| {
            args.iter()
                .find_map(|arg| arg.strip_prefix(prefix))
                .map(str::to_owned)
        };
        let (mut compare, mut queries, mut at) = (None, Vec::new(), 0);
        while let Some(arg) = args.get(at) {
            if arg == "--compare" {
                compare = args.get(at + 1).cloned();
                at += 2;
            } else {
                if !arg.starts_with("--") && arg != folder {
                    queries.push(arg.clone());
                }
                at += 1;
            }
        }
        Some(Self {
            folder: PathBuf::from(folder),
            settings: Settings {
                text_files: !args.iter().any(|arg| arg == "--text-files=off"),
                ..Settings::default()
            },
            compare,
            sample: part("--sample="),
            only: part("--only="),
            page: part("--page=").and_then(|page| page.parse().ok()),
            queries,
        })
    }
}

/// What PDF Manager kept of a document.
#[derive(serde::Deserialize)]
struct OldDocument {
    /// Its path below the folder.
    #[serde(rename = "p")]
    path: String,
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

/// Latin words of `length` letters or more: text run together.
fn glued(text: &str, length: usize) -> usize {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| word.len() >= length && word.chars().all(|c| c.is_ascii_alphabetic()))
        .count()
}

/// Letters on their own: text cut too fine.
fn singles(text: &str) -> usize {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| word.len() == 1 && word.starts_with(|c: char| c.is_alphabetic()))
        .count()
}

/// The Latin words of `length` letters or more in a text, the first few.
fn run_together(text: &str, length: usize, most: usize) -> Vec<&str> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| word.len() >= length && word.chars().all(|c| c.is_ascii_alphabetic()))
        .take(most)
        .collect()
}

/// `a` as a percentage of `b`, 0 when `b` is 0.
fn percent(a: usize, b: usize) -> usize {
    (100 * a).checked_div(b).unwrap_or(0)
}

/// The page in the middle of a text, its pages separated by form feeds.
fn middle(text: &str) -> String {
    let pages: Vec<&str> = text.split('\u{0c}').collect();
    pages
        .get(pages.len() / 2)
        .copied()
        .unwrap_or("")
        .chars()
        .take(700)
        .collect()
}

#[expect(clippy::print_stdout, reason = "an example reports by printing")]
fn main() -> Result<(), Box<dyn Error>> {
    let Some(ask) = Ask::of_args() else {
        return Ok(());
    };
    let started = Instant::now();
    let found = build::scan(&ask.folder, &ask.settings)?;
    let mut kinds: HashMap<String, usize> = HashMap::new();
    for file in &found {
        *kinds.entry(format!("{:?}", file.kind)).or_default() += 1;
    }
    println!(
        "scan: {} files in {:?}  {kinds:?}",
        found.len(),
        started.elapsed()
    );
    if ask.only.is_some() {
        return a_few(&ask, &found);
    }
    all(&ask)
}

/// Every file read into an index, searched, saved and loaded.
#[expect(clippy::print_stdout, reason = "an example reports by printing")]
fn all(ask: &Ask) -> Result<(), Box<dyn Error>> {
    // How long each file took to read: the slowest are listed.
    let mut slow: Vec<(Duration, String)> = Vec::new();
    let mut last = Instant::now();
    let mut reading = String::new();
    let started = last;
    let (documents, report) = build::build(
        &ask.folder,
        &[],
        &ask.settings,
        &mut || false,
        &mut |progress| {
            slow.push((last.elapsed(), std::mem::take(&mut reading)));
            last = Instant::now();
            if let Some(file) = progress.reading {
                file.clone_into(&mut reading);
            }
        },
    )?;
    slow.push((last.elapsed(), reading));
    slow.sort_by_key(|(took, _)| std::cmp::Reverse(*took));
    println!("build: {report:?} in {:?}", started.elapsed());
    for (took, file) in slow.iter().take(12) {
        let (pages, bytes) = documents
            .iter()
            .find(|doc| doc.path == *file)
            .map_or((0, 0), |doc| (doc.pages as usize, doc.text.len()));
        println!("  {took:>12?}  {pages:>5} pages  {bytes:>9} bytes of text  {file}");
    }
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

    if let Some(old) = &ask.compare {
        compare_with(Path::new(old), &documents, ask.sample.as_deref())?;
    }

    let index = Index::new(documents.clone());
    for query in &ask.queries {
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
    let path = store::index_path(dir.path(), &ask.folder);
    let saved = Saved {
        version: store::VERSION,
        folder: ask.folder.display().to_string(),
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

/// Only the files with the asked part in their name, read one by one: to look at a few
/// closely.
#[expect(clippy::print_stdout, reason = "an example reports by printing")]
fn a_few(ask: &Ask, found: &[build::Found]) -> Result<(), Box<dyn Error>> {
    let only = ask.only.as_deref().unwrap_or_default();
    let started = Instant::now();
    let mut documents = Vec::new();
    for file in found.iter().filter(|file| file.path.contains(only)) {
        let Some(kind) = file.kind else { continue };
        let (pages, text, error) = match reader::read(
            &ask.folder.join(&file.path),
            kind,
            ask.settings.max_text_bytes,
            ask.settings.ocr.as_deref(),
            &mut || false,
        ) {
            Ok(read) => (read.pages, read.text, None),
            Err(reader::ReadError::Stopped) => return Err("stopped".into()),
            Err(reader::ReadError::Password) => {
                (0, String::new(), Some(reader::PASSWORD.to_owned()))
            }
            Err(reader::ReadError::Failed(why)) => (0, String::new(), Some(why)),
        };
        documents.push(Document {
            path: file.path.clone(),
            size: file.size,
            mtime_ms: file.mtime_ms,
            pages,
            text,
            error,
        });
    }
    println!(
        "read: {} documents in {:?}",
        documents.len(),
        started.elapsed()
    );
    for doc in &documents {
        println!(
            "  {} pages, {} characters{}",
            doc.pages,
            chars(&doc.text),
            doc.error
                .as_ref()
                .map_or_else(String::new, |why| format!("  unreadable: {why}"))
        );
        if let Some(page) = ask.page
            && let Some(text) = doc.text.split(PAGE_BREAK).nth(page.saturating_sub(1))
        {
            let shown: String = text.chars().take(900).collect();
            println!("{}: page {page}:\n{shown}", doc.path);
        }
    }
    if let Some(old) = &ask.compare {
        compare_with(Path::new(old), &documents, ask.sample.as_deref())?;
    }
    Ok(())
}

/// Sets what was read here against what pdf.js read, document by document; the page in the
/// middle of the document called `sample`, for both.
#[expect(clippy::print_stdout, reason = "an example reports by printing")]
fn compare_with(
    old: &Path,
    documents: &[Document],
    sample: Option<&str>,
) -> Result<(), Box<dyn Error>> {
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
    let (mut old_glued, mut new_glued, mut old_singles, mut new_singles) = (0, 0, 0, 0);
    for before in &old.documents {
        let Some(after) = now.get(before.path.as_str()) else {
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
        let (og, ng, os, ns) = (
            glued(&before.text, 16),
            glued(&after.text, 16),
            singles(&before.text),
            singles(&after.text),
        );
        old_glued += og;
        new_glued += ng;
        old_singles += os;
        new_singles += ns;
        println!(
            "  {:>3}% of the characters, {:>3}% of the words; words of 16 letters or more {ng} vs {og}, letters on their own {ns} vs {os}  {}",
            percent(nc, oc),
            percent(nw, ow),
            before.path
        );
        if sample.is_some_and(|name| before.path.contains(name)) {
            println!(
                "    pdf.js, the page in the middle:\n{}",
                middle(&before.text)
            );
            println!("    arke, the same page:\n{}", middle(&after.text));
            println!(
                "    arke, words run together: {:?}",
                run_together(&after.text, 16, 24)
            );
        }
    }
    println!(
        "  all: {}% of the characters, {}% of the words; words of 16 letters or more {new_glued} vs {old_glued}, letters on their own {new_singles} vs {old_singles}",
        percent(new_chars, old_chars),
        percent(new_words, old_words)
    );
    Ok(())
}
