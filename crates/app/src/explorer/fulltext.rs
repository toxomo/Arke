// Copyright (C) 2026 Koimsurai
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.
// Added in the toxomo/Arke fork: the full-text index.

//! A search for contents in a folder whose documents are indexed ([`crate::fulltext`]): answered
//! from the index, on a thread, without reading the documents again.
//!
//! Only when the folder searched is the indexed one, or below it. Elsewhere, and across the PC,
//! the walk reads the documents as before. The rest of the query (name, type, size, date) narrows
//! what the index found, as it does for tags (`tagging/search.rs`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::UNIX_EPOCH;

use arke_core::index_query::Query;
use arke_core::search::MAX_HITS;
use arke_core::{Entry, Fs, Gen, SearchResults};
use arke_fulltext::document::PAGE_BREAK;
use arke_fulltext::query::Mode;
use arke_fulltext::search::{Index, Options};
use gpui::{Context, ScrollStrategy, Task};
use rust_i18n::t;

use super::Explorer;
use super::search_select::Fresh;
use super::spawn_thread;
use super::tagging::{Listed, results_of};
use crate::fulltext::{Cover, FulltextStore};

/// The page (from 1) a file's first hit is on, by the file's path.
pub(in crate::explorer) type Pages = HashMap<PathBuf, u32>;

/// A hit of the full-text search in a PDF, as the index found it: the page (from 1) its first
/// place is on and what was looked for, for the preview to open the file there and mark the hit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FulltextHit {
    pub page: u32,
    pub needle: Arc<str>,
}

/// Where the hits a search found are: of a search's results, or of a folder's list filtered by
/// `content:` (`filters.rs`). Nothing was looked for without `needle`, and then no file has a hit.
#[derive(Clone, Default)]
pub(in crate::explorer) struct FulltextHits {
    /// What was looked for: the preview marks it on the page it opens a file at.
    pub needle: Option<Arc<str>>,
    /// Of each file found, the page its hit is on: the preview opens the file there.
    pub pages: Pages,
}

impl FulltextHits {
    /// The hit in the file at `path`; `None` when nothing was looked for or the file has no page.
    pub(in crate::explorer) fn at(&self, path: &Path) -> Option<FulltextHit> {
        let page = self.pages.get(path).copied()?;
        Some(FulltextHit {
            page,
            needle: Arc::clone(self.needle.as_ref()?),
        })
    }
}

/// The results on screen come from the index. Dropping it stops its thread.
pub(in crate::explorer) struct FulltextSearch {
    cancel: Arc<AtomicBool>,
    /// Of each file listed, the page its hit is on, and what was looked for.
    hits: FulltextHits,
    _task: Task<()>,
}

impl Drop for FulltextSearch {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// What the thread that searches the index is given.
struct Searching {
    fs: Arc<dyn Fs>,
    cover: Cover,
    /// The folder searched: only what is in it is listed.
    root: PathBuf,
    needle: Arc<str>,
    query: Query,
    similar: bool,
    generation: Gen,
    cancel: Arc<AtomicBool>,
}

impl Searching {
    /// Searches, and sends the results with the page of each file's hit.
    fn run(self, tx: &flume::Sender<(SearchResults, FulltextHits)>) {
        // What `content:` asks for is one phrase, wherever in the document.
        let options = Options {
            mode: Mode::Phrase,
            limit_files: MAX_HITS,
            max_hits_per_file: 1,
            ..Options::default()
        };
        let found = self.cover.index.search(&self.needle, &options);
        if self.cancel.load(Ordering::Relaxed) {
            return;
        }
        let mut found_items: Vec<(PathBuf, Entry, Option<Arc<str>>)> = Vec::new();
        let mut pages = Pages::new();
        for hit in &found {
            if self.cancel.load(Ordering::Relaxed) {
                return;
            }
            let document = &self.cover.index.docs()[hit.doc];
            let path = self.cover.root.join(&document.path);
            if !arke_core::path::is_within(&path, &self.root) {
                continue;
            }
            // Gone or moved since the index was made: left out.
            let Ok(entry) = self.fs.stat(&path) else {
                continue;
            };
            let first = hit.hits.first();
            if let Some(first) = first {
                pages.insert(path.clone(), u32::try_from(first.page).unwrap_or(u32::MAX));
            }
            let line = first.map(|hit| {
                Arc::<str>::from(
                    t!(
                        "search.page_hit",
                        page = hit.page,
                        text = one_line(&hit.snippet.text)
                    )
                    .into_owned(),
                )
            });
            found_items.push((path, entry, line));
        }
        let looked: Vec<(&Path, Entry, Option<Arc<str>>)> = found_items
            .iter()
            .map(|(path, entry, line)| (path.as_path(), entry.clone(), line.clone()))
            .collect();
        let listed = Listed {
            paths: found_items
                .iter()
                .map(|(path, _, _)| path.clone())
                .collect(),
            root: self.root.clone(),
            // As the index ranks them: the most hits first.
            in_order: true,
            revision: None,
        };
        let results = results_of(
            &listed,
            &self.query,
            self.similar,
            self.generation,
            &looked,
            false,
        );
        let _ = tx.send((
            results,
            FulltextHits {
                needle: Some(self.needle),
                pages,
            },
        ));
    }
}

/// `text` on one line: the results show a hit's text in a row.
fn one_line(text: &str) -> String {
    text.split(['\n', '\r'])
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// The documents of a folder's list as the full-text index read them, for the filter of that
/// list (`filters.rs`): asked of the index before a file is read.
pub(in crate::explorer) struct Indexed {
    index: Arc<Index>,
    /// Each document of the folder's, by its name below it.
    docs: HashMap<Box<str>, usize>,
    /// What is looked for, in lower case.
    needle: String,
}

impl Indexed {
    /// Of the files of `dir`, as the index covering it knows them ([`FulltextStore::covering`]
    /// gave `cover` for it); `None` when `dir` isn't the indexed folder or below it.
    pub(in crate::explorer) fn new(cover: &Cover, dir: &Path, needle: &str) -> Option<Self> {
        let depth = cover.root.components().count();
        if dir.components().count() < depth {
            return None;
        }
        let below = dir.components().skip(depth);
        let mut prefix = String::new();
        for part in below {
            prefix.push_str(&part.as_os_str().to_string_lossy());
            prefix.push('/');
        }
        let docs = cover
            .index
            .docs()
            .iter()
            .enumerate()
            .filter_map(|(at, doc)| doc.path.strip_prefix(&prefix).map(|name| (name, at)))
            .map(|(name, at)| (Box::<str>::from(name), at))
            .collect();
        Some(Self {
            index: Arc::clone(&cover.index),
            docs,
            needle: needle.to_lowercase(),
        })
    }

    /// Of the file `entry`, as the index read it: whether it has the text, and the page (from 1)
    /// its first place is on when it does (`None` otherwise). `None` altogether when the index
    /// doesn't know the file as it is now, not in it or changed since: that one is read as any
    /// other.
    pub(in crate::explorer) fn hit(&self, entry: &Entry) -> Option<(bool, Option<u32>)> {
        let at = *self.docs.get(&*entry.name)?;
        let doc = self.index.docs().get(at)?;
        (doc.size == entry.size && doc.mtime_ms == modified_ms(entry)).then(|| {
            // The text is kept a page at a time: the first page with the text has its hit.
            let page = doc
                .text
                .split(PAGE_BREAK)
                .position(|page| page.to_lowercase().contains(&self.needle));
            (
                page.is_some(),
                page.and_then(|at| u32::try_from(at + 1).ok()),
            )
        })
    }
}

/// When `entry` was last modified, as the index notes it of a file (`build::scan`).
fn modified_ms(entry: &Entry) -> u64 {
    entry.modified.map_or(0, |at| {
        at.duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_millis() as u64)
    })
}

impl Explorer {
    /// A folder's menu asked something of its full-text index.
    pub(in crate::explorer) fn fulltext_command(
        command: super::menu::MenuCommand,
        path: PathBuf,
        cx: &mut Context<Self>,
    ) {
        use super::menu::MenuCommand;
        // Made in memory only if nothing set it up (GPUI tests).
        let store = FulltextStore::global(cx);
        store.update(cx, |store, cx| match command {
            MenuCommand::FulltextIndex => {
                if store.state(&path).is_some() {
                    store.update(&path, cx);
                } else {
                    store.add(path, cx);
                }
            }
            MenuCommand::FulltextStop => store.stop(&path, cx),
            MenuCommand::FulltextRemove => store.remove(&path, cx),
            _ => {}
        });
    }

    /// Searches the index of the folder shown, or the one searched in, when that is in the list
    /// and its index is ready; `false` when it isn't, which is left to the walk.
    pub(in crate::explorer) fn search_fulltext(
        &mut self,
        why: Fresh,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.search.global || self.shows_shelf() {
            self.search.fulltext = None;
            return false;
        }
        let query = self.search_query();
        let Some(needle) = query.content_needle().map(Arc::<str>::from) else {
            self.search.fulltext = None;
            return false;
        };
        let root = self
            .search
            .within
            .clone()
            .or_else(|| self.current_path().map(Path::to_path_buf));
        let Some(root) = root else {
            self.search.fulltext = None;
            return false;
        };
        let Some(store) = FulltextStore::try_global(cx) else {
            self.search.fulltext = None;
            return false;
        };
        let cover = store.update(cx, |store, cx| store.covering(&root, cx));
        let Some(cover) = cover else {
            self.search.fulltext = None;
            return false;
        };
        self.search.service.stop();
        self.search.root = None;
        self.pc_query.close();
        let cancel = Arc::new(AtomicBool::new(false));
        let searching = Searching {
            fs: Arc::clone(&self.services.fs),
            cover,
            root,
            needle: Arc::clone(&needle),
            query,
            similar: self.similar_opened(),
            generation: self.search.service.current_gen(),
            cancel: Arc::clone(&cancel),
        };
        let (tx, rx) = flume::unbounded::<(SearchResults, FulltextHits)>();
        spawn_thread("fulltext-search", move || searching.run(&tx));
        let task = cx.spawn(async move |this, cx| {
            while let Ok((results, hits)) = rx.recv_async().await {
                let told = this.update(cx, |this, cx| {
                    // The pages go with their results; the task is this search's own, which is
                    // dropped, and with it the task, when another search takes over.
                    if let Some(search) = this.search.fulltext.as_mut() {
                        search.hits.clone_from(&hits);
                    }
                    if this.show_search_results(results, why) {
                        cx.notify();
                    }
                });
                if told.is_err() {
                    return;
                }
            }
        });
        self.search.fulltext = Some(FulltextSearch {
            cancel,
            hits: FulltextHits::default(),
            _task: task,
        });
        if why == Fresh::Query {
            self.search.scroll.scroll_to_item(0, ScrollStrategy::Top);
            self.search.cursor = None;
            self.similar.unfocus();
        }
        true
    }

    /// The full-text search's hit in the file at `path`: its page (from 1) and what was looked
    /// for, for the preview to open the file there and mark the hit. Of a search's results, or
    /// of the folder shown filtered by `content:` over its index; `None` when neither is the
    /// index's or the file has no page.
    pub(crate) fn fulltext_hit(&self, path: &Path) -> Option<FulltextHit> {
        self.search
            .fulltext
            .as_ref()
            .and_then(|search| search.hits.at(path))
            .or_else(|| {
                self.filter
                    .result
                    .as_ref()
                    .and_then(|found| found.fulltext.at(path))
            })
    }
}

#[cfg(test)]
mod tests;
