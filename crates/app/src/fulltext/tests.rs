// Copyright (C) 2026 Koimsurai
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.
// Added in the toxomo/Arke fork: the full-text index.

//! The list of indexed folders, and each one's index. The work on an index runs where it is asked
//! for, on the test's thread: GPUI's test scheduler has no others.

use std::path::PathBuf;
use std::sync::Arc;

use arke_fulltext::document::Document;
use gpui::TestAppContext;
use parking_lot::Mutex;

use super::*;

/// A start that runs the work at once, where it is asked for.
fn at_once() -> Start {
    Arc::new(|_: &str, work: Box<dyn FnOnce() + Send>| work())
}

/// A store in memory, its cache in a temporary folder.
fn a_store(cx: &mut TestAppContext, start: Start) -> (Entity<FulltextStore>, tempfile::TempDir) {
    let cache = tempfile::tempdir().unwrap();
    let store = cx
        .update(|cx| FulltextStore::with_start(None, Some(cache.path().to_path_buf()), start, cx));
    (store, cache)
}

/// Asks something of the store, from inside it.
fn asking(
    store: &Entity<FulltextStore>,
    cx: &mut TestAppContext,
    ask: impl FnOnce(&mut FulltextStore, &mut Context<FulltextStore>),
) {
    cx.update(|cx| store.update(cx, ask));
}

/// Lets what the work told be kept.
fn settled(cx: &mut TestAppContext) {
    cx.run_until_parked();
}

/// A folder with one text document saying `text`.
fn folder_saying(text: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("one.txt"), text).unwrap();
    dir
}

/// The folder `path` as the file keeps it, with an index of one document of three pages.
fn kept(path: &Path) -> Stored {
    Stored {
        path: path.to_path_buf(),
        generated_at_ms: 9,
        documents: 1,
        pages: 3,
    }
}

/// The id of the work going on for the folder at `at`; 0 when none is.
fn work_id(store: &FulltextStore, at: usize) -> u64 {
    store.folders[at].work.as_ref().map_or(0, |work| work.id)
}

/// What a thread tells of the folder at `at`, as of the work `id`.
fn told(store: &FulltextStore, at: usize, id: u64, outcome: Outcome) -> Done {
    Done {
        key: store.folders[at].key.clone(),
        id,
        outcome,
    }
}

/// Work asked for, not run yet.
type Waiting = Vec<Box<dyn FnOnce() + Send>>;

/// A store whose work waits until [`Self::run`]: what a thread tells comes after it.
struct Held {
    store: Entity<FulltextStore>,
    _cache: tempfile::TempDir,
    waiting: Arc<Mutex<Waiting>>,
}

impl Held {
    fn new(cx: &mut TestAppContext) -> Self {
        let waiting = Arc::new(Mutex::new(Vec::new()));
        let start: Start = {
            let waiting = Arc::clone(&waiting);
            Arc::new(move |_: &str, work: Box<dyn FnOnce() + Send>| waiting.lock().push(work))
        };
        let (store, cache) = a_store(cx, start);
        Self {
            store,
            _cache: cache,
            waiting,
        }
    }

    /// Runs the work asked for since the last call, in that order.
    fn run(&self) {
        for work in self.waiting.lock().drain(..) {
            work();
        }
    }
}

/// Added, a folder's documents are read, and what is below it is answered from them.
#[gpui::test]
fn a_folder_added_is_indexed_and_answers_for_what_is_below_it(cx: &mut TestAppContext) {
    let (store, cache) = a_store(cx, at_once());
    let folder = folder_saying("the text of a page");
    let path = folder.path();
    asking(&store, cx, |store, cx| {
        assert_eq!(store.state(path), None);
        assert!(store.covering(path, cx).is_none());
        assert!(
            store.folders.is_empty(),
            "nothing is read of a folder not asked for"
        );
        store.add(path.to_path_buf(), cx);
    });
    settled(cx);
    asking(&store, cx, |store, cx| {
        assert_eq!(store.state(path), Some(State::Ready(1, 0)));
        assert!(arke_fulltext::store::index_path(cache.path(), path).exists());
        // Below it, the same index answers.
        let below = path.join("one.txt");
        let cover = store.covering(&below, cx).unwrap();
        assert_eq!(cover.index.docs().len(), 1);
        assert_eq!(cover.index.docs()[0].path, "one.txt");
        assert_eq!(cover.index.docs()[0].text, "the text of a page");
        assert_eq!(store.state(path), Some(State::Ready(1, 0)));
        // The file tells of it.
        let written = store.to_write();
        assert_eq!(written.folders.len(), 1);
        assert_eq!(written.folders[0].path, path);
        assert_eq!(written.folders[0].documents, 1);
        assert!(written.folders[0].generated_at_ms > 0);
    });
}

/// The same folder, however its path is written, is in the list once.
#[gpui::test]
fn the_same_folder_is_added_once(cx: &mut TestAppContext) {
    let (store, _) = a_store(cx, at_once());
    let folder = folder_saying("the text");
    let path = folder.path();
    let again = PathBuf::from(format!("{}{}", path.display(), std::path::MAIN_SEPARATOR));
    let other_case = PathBuf::from(path.display().to_string().to_uppercase());
    asking(&store, cx, |store, cx| {
        store.add(path.to_path_buf(), cx);
        store.add(again, cx);
        if cfg!(windows) {
            store.add(other_case, cx);
        }
        assert_eq!(store.folders.len(), 1);
        // Kept as it was added first.
        assert_eq!(root_path(&store.folders[0]), path);
    });
}

/// An index in the cache is read at a start, and not made again.
#[gpui::test]
fn an_index_in_the_cache_is_read_at_a_start(cx: &mut TestAppContext) {
    let (store, cache) = a_store(cx, at_once());
    let folder = folder_saying("the text of a page");
    let path = folder.path();
    // As a start before left it: of a document that isn't there now.
    let saved = Saved {
        version: arke_fulltext::store::VERSION,
        folder: path.display().to_string(),
        generated_at_ms: 9,
        documents: vec![Document {
            path: "gone.pdf".to_owned(),
            pages: 3,
            ..Document::default()
        }],
    };
    let at = arke_fulltext::store::index_path(cache.path(), path);
    arke_fulltext::store::save(&at, &saved).unwrap();
    asking(&store, cx, |store, cx| store.was_read(vec![kept(path)], cx));
    settled(cx);
    asking(&store, cx, |store, cx| {
        assert_eq!(store.state(path), Some(State::Ready(1, 3)));
        assert_eq!(
            store.covering(path, cx).unwrap().index.docs()[0].path,
            "gone.pdf"
        );
        assert_eq!(store.to_write().folders[0].generated_at_ms, 9);
    });
}

/// A folder of the list with no index in the cache: nothing is read until a search wants it.
#[gpui::test]
fn an_index_that_is_nowhere_is_made_when_a_search_wants_it(cx: &mut TestAppContext) {
    let (store, _) = a_store(cx, at_once());
    let folder = folder_saying("the text of a page");
    let path = folder.path();
    asking(&store, cx, |store, cx| store.was_read(vec![kept(path)], cx));
    settled(cx);
    asking(&store, cx, |store, cx| {
        assert_eq!(
            store.state(path),
            Some(State::Missing),
            "nothing is read until something wants it"
        );
        assert!(store.covering(path, cx).is_none());
    });
    settled(cx);
    asking(&store, cx, |store, cx| {
        assert_eq!(store.state(path), Some(State::Ready(1, 0)));
        assert!(store.covering(path, cx).is_some());
    });
}

/// What a stopped build would have told isn't kept, whatever it says; nor is a telling from
/// before the work going on.
#[gpui::test]
fn what_a_stopped_build_tells_is_not_kept(cx: &mut TestAppContext) {
    let held = Held::new(cx);
    let folder = folder_saying("the text of a page");
    let path = folder.path();
    let stale = Arc::new(Index::new(vec![Document {
        path: "stale.pdf".to_owned(),
        ..Document::default()
    }]));
    let built = || Outcome::Built {
        index: Arc::clone(&stale),
        generated_at_ms: 5,
    };
    asking(&held.store, cx, |store, cx| {
        store.add(path.to_path_buf(), cx);
        assert_eq!(store.state(path), Some(State::Building(0, 0)));
        let first = work_id(store, 0);
        store.stop(path, cx);
        assert_eq!(
            store.state(path),
            Some(State::Missing),
            "stopped: as it was"
        );
        store.done(told(store, 0, first, built()), cx);
        assert_eq!(store.state(path), Some(State::Missing));
        // A search wants it again: other work, which the first's telling doesn't end.
        assert!(store.covering(path, cx).is_none());
        assert_ne!(work_id(store, 0), first);
        store.done(told(store, 0, first, built()), cx);
        assert_eq!(store.state(path), Some(State::Building(0, 0)));
    });
    // Both run late: the stopped one tells nothing, the other built.
    held.run();
    settled(cx);
    asking(&held.store, cx, |store, cx| {
        let cover = store.covering(path, cx).unwrap();
        assert_eq!(
            cover.index.docs()[0].path,
            "one.txt",
            "the work that was stopped built nothing"
        );
    });
}

/// A build that fails says why, and is tried again when a search wants the folder.
#[gpui::test]
fn a_build_that_fails_says_why_and_is_tried_again(cx: &mut TestAppContext) {
    let (store, cache) = a_store(cx, at_once());
    // A folder that isn't there.
    let away = cache.path().join("away");
    asking(&store, cx, |store, cx| store.add(away.clone(), cx));
    settled(cx);
    let told = cx.update(|cx| store.read(cx).state(&away));
    assert!(matches!(told, Some(State::Failed(_))), "{told:?}");
    // It comes to be, and a search wants it.
    std::fs::create_dir_all(&away).unwrap();
    std::fs::write(away.join("one.txt"), "the text of a page").unwrap();
    asking(&store, cx, |store, cx| {
        assert!(store.covering(&away, cx).is_none());
    });
    settled(cx);
    asking(&store, cx, |store, cx| {
        assert_eq!(store.state(&away), Some(State::Ready(1, 0)));
        assert!(store.covering(&away, cx).is_some());
    });
}

/// An update reads what changed since the index was made, and keeps the rest.
#[gpui::test]
fn an_update_reads_what_changed(cx: &mut TestAppContext) {
    let (store, _) = a_store(cx, at_once());
    let folder = folder_saying("the old text");
    let path = folder.path();
    asking(&store, cx, |store, cx| store.add(path.to_path_buf(), cx));
    settled(cx);
    std::fs::write(path.join("one.txt"), "the text is new now").unwrap();
    asking(&store, cx, |store, cx| store.update(path, cx));
    settled(cx);
    asking(&store, cx, |store, cx| {
        let cover = store.covering(path, cx).unwrap();
        assert_eq!(cover.index.docs()[0].text, "the text is new now");
    });
}

/// A folder leaves the list, and its index the cache.
#[gpui::test]
fn a_folder_leaves_the_list_with_its_index(cx: &mut TestAppContext) {
    let (store, cache) = a_store(cx, at_once());
    let folder = folder_saying("the text of a page");
    let path = folder.path();
    let at = arke_fulltext::store::index_path(cache.path(), path);
    asking(&store, cx, |store, cx| store.add(path.to_path_buf(), cx));
    settled(cx);
    assert!(at.exists(), "the index is in the cache");
    asking(&store, cx, |store, cx| {
        store.remove(path, cx);
        assert_eq!(store.state(path), None);
        assert!(store.covering(path, cx).is_none());
        assert!(store.to_write().folders.is_empty());
    });
    assert!(!at.exists(), "and went with it");
}

/// A folder added while the file was read stays, once, and keeps what its build told.
#[gpui::test]
fn the_file_is_merged_with_what_was_added_before_it_was_read(cx: &mut TestAppContext) {
    let (store, _) = a_store(cx, at_once());
    let a = folder_saying("a");
    let b = folder_saying("b");
    asking(&store, cx, |store, cx| {
        store.add(b.path().to_path_buf(), cx);
        store.was_read(vec![kept(a.path()), kept(b.path())], cx);
        let keys: Vec<&str> = store
            .folders
            .iter()
            .map(|folder| folder.key.as_str())
            .collect();
        assert_eq!(
            keys,
            [
                arke_core::path::key(a.path()),
                arke_core::path::key(b.path())
            ]
        );
    });
    settled(cx);
    asking(&store, cx, |store, _cx| {
        assert_eq!(
            store.state(b.path()),
            Some(State::Ready(1, 0)),
            "its build's telling was kept"
        );
        assert_eq!(
            store.state(a.path()),
            Some(State::Missing),
            "nothing in the cache for the other"
        );
    });
}

/// A scan in a folder is indexed through Windows' recognizer: a PDF whose page is a picture is
/// found by the words in it, as a document with a text layer is. Where Windows has no
/// recognizer for the user's languages there is nothing to read.
#[test]
#[cfg(windows)]
fn a_scan_is_indexed_through_the_recognizer() {
    if !crate::platform::Recognizer::available() {
        return;
    }
    let dir = tempfile::tempdir().expect("a folder");
    crate::platform::ocr::made::scan_saying(dir.path(), "scan.pdf", "Hello scan")
        .expect("a scan made");
    let (documents, _) =
        build::build(dir.path(), &[], &settings(), &mut || false, &mut |_| {}).expect("a build");
    let [document] = &documents[..] else {
        panic!("the one file of the folder: {documents:?}");
    };
    assert_eq!(document.path, "scan.pdf");
    assert_eq!(document.pages, 1);
    assert!(document.error.is_none(), "{:?}", document.error);
    let text = document.text.to_uppercase();
    assert!(text.contains("HELLO") && text.contains("SCAN"), "{text:?}");
    let found = Index::new(documents).search("scan", &arke_fulltext::search::Options::default());
    assert_eq!(found.len(), 1);
}
