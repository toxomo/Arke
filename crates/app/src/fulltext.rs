// Copyright (C) 2026 Koimsurai
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.
// Added in the toxomo/Arke fork: the full-text index.

//! Folders whose documents' text is indexed, app-wide: the list of them, and each one's index.
//!
//! A folder is added from its context menu. Its documents are read in the background, and their
//! text is kept as a file below the cache folder (`paths::fulltext_dir`), so the next start reads
//! the index, not the documents. A search for contents in the folder, or below it, is answered
//! from the index (`explorer/fulltext.rs`).
//!
//! The list is what stays; an index that isn't in the cache is made again when a search wants it.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use arke_fulltext::build::{self, BuildError, Settings};
use arke_fulltext::search::Index;
use arke_fulltext::store::{self, Saved};
use gpui::{App, AppContext, Context, Entity, Global};
use serde::{Deserialize, Serialize};

use crate::json_store::{self, JsonFile, JsonStore, Parsed};
use crate::platform::{paths, spawn_thread, sys};

/// How long a change to the list is waited for, to become one write.
const SAVE_DELAY: Duration = Duration::from_millis(400);
/// The file's layout.
const FILE_VERSION: u32 = 1;

/// What a build reads: the documents, and the pages of a scan through the system's recognizer
/// (`platform::Recognizer`), where there is one; elsewhere a scanned page gives no text.
fn settings() -> Settings {
    #[cfg(windows)]
    return if crate::platform::Recognizer::available() {
        Settings {
            ocr: Some(Arc::new(crate::platform::Recognizer)),
            ..Settings::default()
        }
    } else {
        log::info!(
            "Windows has no recognizer for this user's languages: the pages of a scan give no text"
        );
        Settings::default()
    };
    #[cfg(not(windows))]
    Settings::default()
}

/// A folder in the list, as its file keeps it.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Stored {
    path: PathBuf,
    /// When its index was made; 0 while it never was.
    #[serde(default)]
    generated_at_ms: u64,
    #[serde(default)]
    documents: usize,
    #[serde(default)]
    pages: u32,
}

/// The file as it is written.
#[derive(Debug, Serialize)]
pub(crate) struct StoredFile {
    version: u32,
    folders: Vec<Stored>,
}

/// A folder whose documents' text is indexed.
struct Folder {
    /// The folder, as it was added.
    root: Arc<Path>,
    /// Its key (`arke_core::path::key`), made once: what a search is matched by.
    key: String,
    /// The documents' text, ready to be searched: `None` until read or made, and while it is.
    index: Option<Arc<Index>>,
    /// When the index was made; 0 while it never was.
    generated_at_ms: u64,
    /// Documents in the index, and their pages.
    documents: usize,
    pages: u32,
    /// A build going on, or the reading of an index.
    work: Option<Work>,
    /// Why the last build or reading failed, when it did.
    error: Option<String>,
}

impl Folder {
    fn kept(stored: Stored) -> Self {
        let key = arke_core::path::key(&stored.path);
        Self {
            root: Arc::from(stored.path),
            key,
            index: None,
            generated_at_ms: stored.generated_at_ms,
            documents: stored.documents,
            pages: stored.pages,
            work: None,
            error: None,
        }
    }
}

/// What goes on for a folder's index.
struct Work {
    /// Which work it is: what a thread tells of a build that was stopped, or replaced, isn't kept.
    id: u64,
    /// Set to end a build.
    stop: Arc<AtomicBool>,
    /// Files read so far, and to read; 0 and 0 while an index is only read.
    done: Arc<AtomicUsize>,
    total: Arc<AtomicUsize>,
}

/// What a thread tells of a folder's index.
struct Done {
    key: String,
    id: u64,
    outcome: Outcome,
}

enum Outcome {
    /// Made from the documents, and written to the cache.
    Built {
        index: Arc<Index>,
        generated_at_ms: u64,
    },
    /// Read from the cache.
    Read {
        index: Arc<Index>,
        generated_at_ms: u64,
    },
    /// Nothing in the cache for it.
    Missing,
    /// The documents couldn't be read.
    Failed(String),
}

/// An index and the folder it is of, for a search on a thread.
pub(crate) struct Cover {
    /// The folder whose documents were read.
    pub(crate) root: Arc<Path>,
    pub(crate) index: Arc<Index>,
}

/// How a folder's index stands, for the menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum State {
    /// Its documents are being read: those read so far, and to read.
    Building(usize, usize),
    /// Ready to be searched: documents in it, and their pages.
    Ready(usize, u32),
    /// In the list, with no index and nothing going on.
    Missing,
    /// In the list; the last build failed, for this reason.
    Failed(String),
}

/// How a thread is started for the work on an index: the app's [`spawn_thread`]. Tests give one
/// that runs the work where it is asked for, on their own thread (GPUI's test scheduler has no
/// others).
type Start = Arc<dyn Fn(&str, Box<dyn FnOnce() + Send>) + Send + Sync>;

/// [`spawn_thread`].
fn direct(name: &str, work: Box<dyn FnOnce() + Send>) {
    spawn_thread(name, work);
}

/// The app-wide list, and each folder's index.
pub(crate) struct FulltextStore {
    folders: Vec<Folder>,
    file: JsonFile<StoredFile>,
    /// Where the indexes are kept; `None` and none is written or read (tests, benchmarks).
    cache: Option<PathBuf>,
    /// What the threads that work on an index are given.
    tx: flume::Sender<Done>,
    start: Start,
    /// The next work's id.
    next_id: u64,
}

struct GlobalFulltext(Entity<FulltextStore>);

impl Global for GlobalFulltext {}

impl JsonStore for FulltextStore {
    const NAME: &'static str = "fulltext";
    const SAVE_DELAY: Option<Duration> = Some(SAVE_DELAY);
    type Read = Vec<Stored>;
    type Written = StoredFile;

    fn parse(mut file: serde_json::Map<String, serde_json::Value>) -> Parsed<Vec<Stored>> {
        json_store::entries(&mut file, "folders")
    }

    fn file(&mut self) -> &mut JsonFile<StoredFile> {
        &mut self.file
    }

    fn to_write(&self) -> StoredFile {
        StoredFile {
            version: FILE_VERSION,
            folders: self
                .folders
                .iter()
                .map(|folder| Stored {
                    path: root_path(folder),
                    generated_at_ms: folder.generated_at_ms,
                    documents: folder.documents,
                    pages: folder.pages,
                })
                .collect(),
        }
    }

    /// Folders added while the file was read are kept, and come after those in it.
    fn was_read(&mut self, read: Vec<Stored>, cx: &mut Context<Self>) {
        let added = std::mem::take(&mut self.folders);
        self.folders = read
            .into_iter()
            .map(Folder::kept)
            .filter(|folder| !added.iter().any(|one| one.key == folder.key))
            .collect();
        self.folders.extend(added);
        json_store::loaded(self, cx);
        self.read_all();
    }
}

/// The folder as a path, for the file.
fn root_path(folder: &Folder) -> PathBuf {
    PathBuf::from(folder.root.as_ref())
}

/// Now, in milliseconds since the Unix epoch.
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|passed| u64::try_from(passed.as_millis()).ok())
        .unwrap_or(0)
}

impl FulltextStore {
    /// Creates the app-wide list and reads its file in the background. `path` is `None` to keep
    /// it in memory only (tests, benchmarks); `cache` is where the indexes are, `None` for none.
    pub(crate) fn init(
        path: Option<PathBuf>,
        cache: Option<PathBuf>,
        cx: &mut App,
    ) -> Entity<Self> {
        Self::with_start(path, cache, Arc::new(direct), cx)
    }

    /// [`Self::init`], with what starts the threads.
    fn with_start(
        path: Option<PathBuf>,
        cache: Option<PathBuf>,
        start: Start,
        cx: &mut App,
    ) -> Entity<Self> {
        let (tx, rx) = flume::unbounded::<Done>();
        let store = cx.new(|_| Self {
            folders: Vec::new(),
            file: JsonFile::default(),
            cache,
            tx,
            start,
            next_id: 0,
        });
        cx.set_global(GlobalFulltext(store.clone()));
        let weak = store.downgrade();
        cx.spawn(async move |cx| {
            while let Ok(done) = rx.recv_async().await {
                if weak.update(cx, |store, cx| store.done(done, cx)).is_err() {
                    return;
                }
            }
        })
        .detach();
        json_store::open(&store, path, cx);
        store
    }

    /// The app-wide list; in memory only if nothing set it up (GPUI tests).
    pub(crate) fn global(cx: &mut App) -> Entity<Self> {
        match cx.try_global::<GlobalFulltext>() {
            Some(g) => g.0.clone(),
            None => Self::init(None, None, cx),
        }
    }

    /// The app-wide list if it was set up, for a menu.
    pub(crate) fn try_global(cx: &App) -> Option<Entity<Self>> {
        cx.try_global::<GlobalFulltext>().map(|g| g.0.clone())
    }

    /// `%APPDATA%\Arke\fulltext.json`, next to the settings.
    pub(crate) fn default_path() -> Option<PathBuf> {
        paths::roaming_file("fulltext.json")
    }

    /// `fulltext` in the cache folder: where the indexes are.
    pub(crate) fn default_cache() -> Option<PathBuf> {
        paths::fulltext_dir()
    }

    /// How the index of the folder `path` stands.
    pub(crate) fn state(&self, path: &Path) -> Option<State> {
        let key = arke_core::path::key(path);
        let folder = self.folders.iter().find(|folder| folder.key == key)?;
        Some(match (&folder.work, &folder.index) {
            (Some(work), _) => State::Building(
                work.done.load(Ordering::Relaxed),
                work.total.load(Ordering::Relaxed),
            ),
            (None, Some(_)) => State::Ready(folder.documents, folder.pages),
            (None, None) => match &folder.error {
                Some(why) => State::Failed(why.clone()),
                None => State::Missing,
            },
        })
    }

    /// Adds `path` and reads its documents. Nothing changes when it is in the list.
    pub(crate) fn add(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let key = arke_core::path::key(&path);
        if self.folders.iter().any(|folder| folder.key == key) {
            return;
        }
        let at = self.folders.len();
        self.folders.push(Folder::kept(Stored {
            path,
            generated_at_ms: 0,
            documents: 0,
            pages: 0,
        }));
        json_store::changed(self, cx);
        self.build(at, cx);
    }

    /// Reads the documents of the folder `path` again, those that changed since its index was
    /// made, keeping the index as it is until the rest is read.
    pub(crate) fn update(&mut self, path: &Path, cx: &mut Context<Self>) {
        if let Some(at) = self.at(path) {
            self.build(at, cx);
        }
    }

    /// Ends the build going on for `path`. The index stays as it was.
    pub(crate) fn stop(&mut self, path: &Path, cx: &mut Context<Self>) {
        if let Some(folder) = self.at(path).map(|at| &mut self.folders[at])
            && let Some(work) = folder.work.take()
        {
            work.stop.store(true, Ordering::Relaxed);
            cx.notify();
        }
    }

    /// Takes `path` out of the list, and its index out of the cache.
    pub(crate) fn remove(&mut self, path: &Path, cx: &mut Context<Self>) {
        let Some(at) = self.at(path) else {
            return;
        };
        let folder = self.folders.remove(at);
        if let Some(work) = &folder.work {
            work.stop.store(true, Ordering::Relaxed);
        }
        if let Some(dir) = self.cache.clone() {
            let at = store::index_path(&dir, &folder.root);
            (Arc::clone(&self.start))(
                "fulltext-forget",
                Box::new(move || {
                    drop(std::fs::remove_file(at));
                }),
            );
        }
        json_store::changed(self, cx);
        cx.notify();
    }

    /// The index that answers for `path`: of the folder in the list that `path` is, or is
    /// below. When that folder has no index and nothing goes on, its documents are read. `None`
    /// when no folder covers `path`, or while its index is being read or made.
    pub(crate) fn covering(&mut self, path: &Path, cx: &mut Context<Self>) -> Option<Cover> {
        let key = arke_core::path::key(path);
        let at = self
            .folders
            .iter()
            .position(|folder| arke_core::path::key_within(&key, &folder.key))?;
        if let Some(index) = &self.folders[at].index {
            let folder = &self.folders[at];
            return Some(Cover {
                root: Arc::clone(&folder.root),
                index: Arc::clone(index),
            });
        }
        if self.folders[at].work.is_none() {
            self.build(at, cx);
        }
        None
    }

    /// Where `path` is in the list.
    fn at(&self, path: &Path) -> Option<usize> {
        let key = arke_core::path::key(path);
        self.folders.iter().position(|folder| folder.key == key)
    }

    /// Reads the index of every folder that has none in memory and nothing going on, from the
    /// cache: one thread, in the order of the list, so the disk isn't asked for all at once.
    fn read_all(&mut self) {
        let todo: Vec<(String, u64, Arc<Path>)> = self
            .folders
            .iter()
            .filter(|folder| folder.index.is_none() && folder.work.is_none())
            .map(|folder| {
                self.next_id += 1;
                let id = self.next_id;
                (folder.key.clone(), id, Arc::clone(&folder.root))
            })
            .collect();
        if todo.is_empty() {
            return;
        }
        for (key, id, _) in &todo {
            let Some(folder) = self.folders.iter_mut().find(|folder| &folder.key == key) else {
                continue;
            };
            folder.work = Some(Work {
                id: *id,
                stop: Arc::default(),
                done: Arc::default(),
                total: Arc::default(),
            });
        }
        let (tx, cache, start) = (self.tx.clone(), self.cache.clone(), Arc::clone(&self.start));
        start(
            "fulltext-read",
            Box::new(move || {
                sys::lower_io_priority();
                for (key, id, root) in todo {
                    let outcome = cache.as_deref().map_or(Outcome::Missing, |dir| {
                        read_index(&store::index_path(dir, &root))
                    });
                    let _ = tx.send(Done { key, id, outcome });
                }
            }),
        );
    }

    /// Reads the documents of the folder at `at`, building on its index as it is. A build going
    /// on for it is stopped first.
    fn build(&mut self, at: usize, cx: &mut Context<Self>) {
        self.next_id += 1;
        let id = self.next_id;
        let folder = &mut self.folders[at];
        if let Some(work) = folder.work.take() {
            work.stop.store(true, Ordering::Relaxed);
        }
        let (stop, done, total) = (Arc::default(), Arc::default(), Arc::default());
        folder.error = None;
        folder.work = Some(Work {
            id,
            stop: Arc::clone(&stop),
            done: Arc::clone(&done),
            total: Arc::clone(&total),
        });
        let key = folder.key.clone();
        let root = Arc::clone(&folder.root);
        let old = folder.index.clone();
        let (tx, cache, start) = (self.tx.clone(), self.cache.clone(), Arc::clone(&self.start));
        start(
            "fulltext-build",
            Box::new(move || {
                sys::lower_io_priority();
                let before = old.as_deref().map_or(&[][..], |index| index.docs());
                let built = build::build(
                    root.as_ref(),
                    before,
                    &settings(),
                    &mut || stop.load(Ordering::Relaxed),
                    &mut |progress: build::Progress| {
                        done.store(progress.done, Ordering::Relaxed);
                        total.store(progress.total, Ordering::Relaxed);
                    },
                );
                let outcome = match built {
                    // Stopped: what there was stays, and nothing is told.
                    Err(BuildError::Stopped) => return,
                    Err(BuildError::Io(why)) => Outcome::Failed(why.to_string()),
                    Ok((documents, _)) => {
                        let generated_at_ms = now_ms();
                        let saved = Saved {
                            version: store::VERSION,
                            folder: root.display().to_string(),
                            generated_at_ms,
                            documents,
                        };
                        // Not written is no loss while Arke runs: the index is in memory, and made
                        // again on a next start.
                        if let Some(dir) = &cache
                            && let Err(why) = store::save(&store::index_path(dir, &root), &saved)
                        {
                            log::warn!(
                                "the full-text index of {} wasn't written: {why}",
                                root.display()
                            );
                        }
                        Outcome::Built {
                            index: Arc::new(Index::new(saved.documents)),
                            generated_at_ms,
                        }
                    }
                };
                let _ = tx.send(Done { key, id, outcome });
            }),
        );
        cx.notify();
    }

    /// A thread told of a folder's index: kept when it is of the work going on.
    fn done(&mut self, done: Done, cx: &mut Context<Self>) {
        let Some(folder) = self
            .folders
            .iter_mut()
            .find(|folder| folder.key == done.key)
        else {
            return;
        };
        if folder.work.as_ref().is_none_or(|work| work.id != done.id) {
            return;
        }
        folder.work = None;
        match done.outcome {
            Outcome::Built {
                index,
                generated_at_ms,
            } => {
                keep(folder, index, generated_at_ms);
                json_store::changed(self, cx);
            }
            Outcome::Read {
                index,
                generated_at_ms,
            } => keep(folder, index, generated_at_ms),
            Outcome::Missing => {}
            Outcome::Failed(why) => {
                folder.error = Some(why);
                json_store::changed(self, cx);
            }
        }
        cx.notify();
    }

    /// The folder `root` as indexed already, with `documents` as they were read: what a build
    /// leaves, without one (which reads the disk, not a test's file system).
    #[cfg(test)]
    pub(crate) fn ready_for_test(
        &mut self,
        root: PathBuf,
        documents: Vec<arke_fulltext::document::Document>,
    ) {
        let mut folder = Folder::kept(Stored {
            path: root,
            generated_at_ms: 0,
            documents: 0,
            pages: 0,
        });
        keep(&mut folder, Arc::new(Index::new(documents)), 0);
        self.folders.retain(|kept| kept.key != folder.key);
        self.folders.push(folder);
    }
}

/// `folder`'s index from now on, with what it holds.
fn keep(folder: &mut Folder, index: Arc<Index>, generated_at_ms: u64) {
    folder.documents = index.docs().len();
    folder.pages = index
        .docs()
        .iter()
        .fold(0, |pages, doc| pages.saturating_add(doc.pages));
    folder.index = Some(index);
    folder.generated_at_ms = generated_at_ms;
}

/// The index at `at`, as far as it can be read.
fn read_index(at: &Path) -> Outcome {
    match store::load(at) {
        Ok(saved) if saved.version == store::VERSION => Outcome::Read {
            index: Arc::new(Index::new(saved.documents)),
            generated_at_ms: saved.generated_at_ms,
        },
        // Of another layout: as good as none, and made again.
        Ok(_) => Outcome::Missing,
        Err(why) if why.kind() == io::ErrorKind::NotFound => Outcome::Missing,
        Err(why) => Outcome::Failed(why.to_string()),
    }
}

#[cfg(test)]
mod tests;
