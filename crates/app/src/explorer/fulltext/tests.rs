// Copyright (C) 2026 Koimsurai
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.
// Added in the toxomo/Arke fork: the full-text index.

//! The thread that searches an index: what it lists, and in what order.

use std::sync::atomic::AtomicBool;
use std::time::{Duration, SystemTime};

use arke_core::{EntryKind, RealFs};
use arke_fulltext::document::{Document, PAGE_BREAK};
use arke_fulltext::search::Index;

use super::*;

/// A folder on disk with `files` in it.
fn folder_with(files: &[&str]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for file in files {
        let path = dir.path().join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "on disk").unwrap();
    }
    dir
}

fn document(path: &str, text: &str) -> Document {
    Document {
        path: path.to_owned(),
        pages: u32::try_from(1 + text.matches(PAGE_BREAK).count()).unwrap(),
        text: text.to_owned(),
        ..Document::default()
    }
}

/// A search of an index of `documents` below `folder`, for `needle` in `root`.
fn searching(
    folder: &Path,
    documents: Vec<Document>,
    root: &Path,
    needle: &str,
    cancelled: bool,
) -> Searching {
    Searching {
        fs: Arc::new(RealFs),
        cover: Cover {
            root: Arc::from(folder),
            index: Arc::new(Index::new(documents)),
        },
        root: root.to_path_buf(),
        needle: Arc::<str>::from(needle),
        query: Query {
            content: Some(needle.to_owned()),
            ..Query::default()
        },
        similar: false,
        generation: 7,
        cancel: Arc::new(AtomicBool::new(cancelled)),
    }
}

/// Runs it; what it sent, if anything: the results, and where each file's hit is.
fn run(searching: Searching) -> Option<(SearchResults, FulltextHits)> {
    let (tx, rx) = flume::unbounded();
    searching.run(&tx);
    rx.try_recv().ok()
}

/// Runs it; the results it sent.
fn results(searching: Searching) -> SearchResults {
    run(searching).unwrap().0
}

fn names(results: &SearchResults) -> Vec<&str> {
    results.hits.iter().map(|hit| &*hit.rel).collect()
}

/// What is on disk is listed as the index ranks it, with the page and the text of its hit; what
/// was deleted since the index was made is left out.
#[test]
fn a_hit_is_listed_with_its_page_and_text_as_the_index_ranks_it() {
    let folder = folder_with(&["one.txt", "sub/two.txt"]);
    let results = results(searching(
        folder.path(),
        vec![
            document(
                "one.txt",
                &format!("first page{PAGE_BREAK}the needle is here"),
            ),
            document("sub/two.txt", "the needle, and the needle again"),
            document("gone.txt", "the needle too"),
        ],
        folder.path(),
        "needle",
        false,
    ));
    assert_eq!(results.generation, 7);
    assert!(results.contents);
    assert!(!results.searching);
    // Most hits first; a hit's path is below the folder searched.
    let below = format!("sub{}two.txt", std::path::MAIN_SEPARATOR);
    assert_eq!(names(&results), [below.as_str(), "one.txt"]);
    let snippet = results.hits[1].snippet.as_deref().unwrap();
    assert!(snippet.ends_with("the needle is here"), "{snippet}");
    assert!(snippet.contains('2'), "the page it is on: {snippet}");
}

/// The page each listed file's first hit is on goes with the results, by the file's path: for
/// the preview to open it there, and mark what was looked for.
#[test]
fn the_page_of_each_hit_goes_with_the_results() {
    let folder = folder_with(&["one.txt", "sub/two.txt"]);
    let (listed, hits) = run(searching(
        folder.path(),
        vec![
            document(
                "one.txt",
                &format!("first page{PAGE_BREAK}the needle is here"),
            ),
            document("sub/two.txt", "the needle, and the needle again"),
            document("gone.txt", "the needle too"),
        ],
        folder.path(),
        "needle",
        false,
    ))
    .unwrap();
    assert_eq!(listed.hits.len(), 2);
    assert_eq!(hits.pages.len(), 2, "only of what is listed");
    assert_eq!(hits.needle.as_deref(), Some("needle"));
    let page = |name: &str| hits.at(&folder.path().join(name)).map(|hit| hit.page);
    assert_eq!(page("one.txt"), Some(2), "the page its hit is on");
    assert_eq!(
        page(&format!("sub{}two.txt", std::path::MAIN_SEPARATOR)),
        Some(1)
    );
    assert_eq!(page("gone.txt"), None);
}

/// A search in a folder below the indexed one lists only what is in it.
#[test]
fn a_search_below_the_indexed_folder_lists_only_what_is_in_it() {
    let folder = folder_with(&["one.txt", "sub/two.txt"]);
    let within = folder.path().join("sub");
    let results = results(searching(
        folder.path(),
        vec![
            document("one.txt", "the needle"),
            document("sub/two.txt", "the needle"),
        ],
        &within,
        "needle",
        false,
    ));
    assert_eq!(names(&results), ["two.txt"]);
    assert_eq!(results.root, within);
}

/// A search cancelled before it is done tells nothing.
#[test]
fn a_search_cancelled_tells_nothing() {
    let folder = folder_with(&["one.txt"]);
    assert!(
        run(searching(
            folder.path(),
            vec![document("one.txt", "the needle")],
            folder.path(),
            "needle",
            true,
        ))
        .is_none()
    );
}

/// A file of the folder's list: its name, size and time.
fn file(name: &str, size: u64, modified: SystemTime) -> Entry {
    Entry::new(name, EntryKind::File, size, Some(modified), 0)
}

/// The filter of a folder's list asks the index of a file it knows as it is now, and of no
/// other: one changed since, or not in the index, is read as it would be without it. Of a file
/// that has the text, the page its hit is on goes to the preview.
#[test]
fn a_file_the_index_knows_as_it_is_now_is_answered_from_it() {
    let folder = folder_with(&["one.txt", "sub/two.txt"]);
    let at = SystemTime::UNIX_EPOCH + Duration::from_millis(5_000);
    let document = |path: &str, text: &str| Document {
        path: path.to_owned(),
        size: 3,
        mtime_ms: 5_000,
        text: text.to_owned(),
        ..Document::default()
    };
    let cover = Cover {
        root: Arc::from(folder.path()),
        index: Arc::new(Index::new(vec![
            document("one.txt", &format!("nothing here{PAGE_BREAK}the Needle")),
            document("sub/two.txt", "no such text"),
        ])),
    };
    // The indexed folder's own files, as typed whatever the case.
    let indexed = Indexed::new(&cover, folder.path(), "needle").unwrap();
    assert_eq!(
        indexed.hit(&file("one.txt", 3, at)),
        Some((true, Some(2))),
        "the page its hit is on"
    );
    assert_eq!(indexed.hit(&file("two.txt", 3, at)), None, "not in it");
    assert_eq!(indexed.hit(&file("one.txt", 4, at)), None, "another size");
    assert_eq!(
        indexed.hit(&file("one.txt", 3, at + Duration::from_millis(1))),
        None,
        "changed since it was read"
    );
    assert_eq!(indexed.hit(&file("new.txt", 3, at)), None, "not in it");
    // Below it: its files only; one without the text says so.
    let below = Indexed::new(&cover, &folder.path().join("sub"), "needle").unwrap();
    assert_eq!(below.hit(&file("two.txt", 3, at)), Some((false, None)));
    assert_eq!(below.hit(&file("one.txt", 3, at)), None);
    // Above the indexed folder isn't covered.
    assert!(
        Indexed::new(&cover, folder.path().parent().unwrap(), "needle").is_none(),
        "not covered"
    );
}
