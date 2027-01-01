// Copyright (C) 2026 Koimsurai
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.
// Added in the toxomo/Arke fork: the full-text index.

//! Where a full-text search hit is on the PDF page it is on, to mark it there.
//!
//! The file is read on a background thread and asked where each character of the page is drawn
//! (`arke_fulltext::pdf`); the places of the needle come back as the page's own, and are drawn
//! over the page as it is shown, in the pane and in Quick Look. One page is read, the one the
//! hit is on: another page shown has no marks.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use arke_core::Fs;
use gpui::{AnyElement, Context, Pixels, div, prelude::*};

use super::super::{AppEvent, spawn_thread};
use super::pane::PreviewPane;
use super::{PdfPage, PreviewBody};
use crate::explorer::FulltextHit;
use crate::theme;

/// A place of the needle on a page, as it is shown: from the page's top-left corner, `x` across
/// and `y` down, `w` wide and `h` tall, each its share of the page, from 0 to 1.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Mark {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

/// The marks of a full-text hit on the PDF on screen.
#[derive(Default)]
pub(super) struct PdfMarks {
    /// What was asked: the file, the page (from 0) and the needle.
    asked: Option<(PathBuf, u32, Arc<str>)>,
    /// The places of the needle on that page once it was read: `None` until then, empty when it
    /// isn't on it.
    found: Option<Arc<[Mark]>>,
    /// Whether the thread reading the page is out.
    reading: bool,
}

impl PdfMarks {
    /// Whether the file at `path`, page `page` (from 0) and the needle are what was asked.
    fn asks(&self, path: &Path, page: u32, needle: &str) -> bool {
        self.asked.as_ref().is_some_and(|(at, asked, looked_for)| {
            at == path && *asked == page && looked_for.as_ref() == needle
        })
    }
}

/// A PDF page read for the places of a hit, on its way to the UI thread.
pub(crate) struct Located {
    pub(super) generation: u64,
    pub(super) path: PathBuf,
    /// The page (from 0) that was read, and what was looked for on it.
    pub(super) page: u32,
    pub(super) needle: Arc<str>,
    pub(super) marks: Vec<Mark>,
}

/// Where `needle` is on page `page` (from 0) of the PDF at `path`, as the page is shown: nowhere,
/// for a page that can't be read.
fn locate(fs: &dyn Fs, path: &Path, page: u32, needle: &str) -> Vec<Mark> {
    let Ok(bytes) = fs.read(path, arke_fulltext::pdf::MAX_FILE) else {
        return Vec::new();
    };
    let at = usize::try_from(page).unwrap_or(usize::MAX);
    let Ok(shown) = arke_fulltext::pdf::page_text_at(&bytes, at) else {
        return Vec::new();
    };
    shown
        .hits(needle)
        .into_iter()
        .map(|rect| Mark {
            x: rect.x,
            y: rect.y,
            w: rect.w,
            h: rect.h,
        })
        .collect()
}

/// A mark over a page drawn from `at`, `size` big: the hit's place, in the color behind the
/// words a search finds. Named `{place}-pdf-mark-N` for the tests.
pub(super) fn mark_view(
    mark: &Mark,
    at: gpui::Point<Pixels>,
    size: gpui::Size<Pixels>,
    place: &'static str,
    n: usize,
) -> impl IntoElement {
    div()
        .absolute()
        .left(at.x + size.width * mark.x)
        .top(at.y + size.height * mark.y)
        .w(size.width * mark.w)
        .h(size.height * mark.h)
        .bg(theme::found_wash())
        .debug_selector(move || format!("{place}-pdf-mark-{n}"))
}

/// The PDF page `render` in `area` as [`PreviewPane::pdf_page_view`] draws it, with `marks` over
/// it, named for `place` as [`mark_view`] does. The page fills the box it is fitted to, so a
/// mark's share of the page is its share of that box.
pub(super) fn marked_page(
    render: &PdfPage,
    area: gpui::Size<Pixels>,
    raised: bool,
    marks: &[Mark],
    place: &'static str,
) -> AnyElement {
    let page = PreviewPane::pdf_page_view(render, area, raised);
    if marks.is_empty() {
        return page;
    }
    // The page centered in the area, as the view draws it.
    let fit = super::zoom::fit_rect(
        gpui::Bounds::new(gpui::Point::default(), area),
        render.width,
        render.height,
    );
    div()
        .size_full()
        .relative()
        .child(page)
        .children(
            marks
                .iter()
                .enumerate()
                .map(|(n, mark)| mark_view(mark, fit.origin, fit.size, place, n)),
        )
        .into_any_element()
}

impl PreviewPane {
    // Added in the toxomo/Arke fork: the marks of a full-text hit (`explorer/fulltext.rs`).

    /// Notes the page (from 1) to show the PDF at `path` at, and the hit to mark there. Asked on
    /// every frame the pane's cursor is on the item, so only another page, or the same for
    /// another path or needle, is a new ask: the preview goes there once, and is scrolled freely
    /// after; the page is read for its marks once it is on screen.
    pub(crate) fn ask_hit(
        &mut self,
        path: &Path,
        hit: Option<&FulltextHit>,
        cx: &mut Context<Self>,
    ) {
        if let Some(hit) = hit {
            let asked = (path.to_path_buf(), hit.page);
            if self.page_asked != Some(asked.clone()) {
                self.page_asked = Some(asked.clone());
                self.page_wanted = Some(asked);
                self.go_to_wanted_page(cx);
            }
            let asked = (
                path.to_path_buf(),
                hit.page.saturating_sub(1),
                Arc::clone(&hit.needle),
            );
            if self.marks.asked.as_ref() != Some(&asked) {
                self.marks = PdfMarks {
                    asked: Some(asked),
                    ..PdfMarks::default()
                };
            }
            // As the PDF comes on screen after the ask, this is where it is read.
            self.read_marks();
        }
        // Another item than the one a page was asked for: nothing is waited for any more.
        if self.page_wanted.as_ref().is_some_and(|(at, _)| at != path) {
            self.page_wanted = None;
        }
    }

    /// The page to show `path` at when it is shown next, and the hit to mark on it: for a file
    /// the cursor goes to in its folder, from a search hit.
    pub(crate) fn ask_hit_at(&mut self, path: PathBuf, hit: FulltextHit, cx: &mut Context<Self>) {
        self.page_asked = Some((path.clone(), hit.page));
        self.page_wanted = Some((path.clone(), hit.page));
        self.marks = PdfMarks {
            asked: Some((path, hit.page.saturating_sub(1), hit.needle)),
            ..PdfMarks::default()
        };
        self.go_to_wanted_page(cx);
        self.read_marks();
    }

    /// Reads the page asked for, for its marks, when its PDF is on screen and the page wasn't
    /// read: the file on a thread, which sends what it found to the pane's channel. Asked on
    /// every frame the hit's item is on; nothing once the page was read.
    pub(super) fn read_marks(&mut self) {
        if self.marks.found.is_some() || self.marks.reading {
            return;
        }
        let Some((path, page, needle)) = self.marks.asked.clone() else {
            return;
        };
        let shown = self
            .preview
            .as_ref()
            .is_some_and(|p| p.path == path && matches!(p.body, PreviewBody::Pdf(_)));
        if !shown {
            return;
        }
        self.marks.reading = true;
        let generation = self.previewer.generation;
        let fs = Arc::clone(&self.services.fs);
        let tx = self.events_tx.clone();
        spawn_thread("pdf-marks", move || {
            let marks = locate(fs.as_ref(), &path, page, &needle);
            let read = Located {
                generation,
                path,
                page,
                needle,
                marks,
            };
            let _ = tx.send(AppEvent::PanePdfMarks(read));
        });
    }

    /// A page read for its marks. One of what was asked for is kept, and of another needle or
    /// page asked meanwhile is not; one of a read before the file was read again is read again.
    pub(crate) fn handle_marks(&mut self, located: Located, cx: &mut Context<Self>) {
        let Located {
            generation,
            path,
            page,
            needle,
            marks,
        } = located;
        if !self.marks.asks(&path, page, &needle) {
            return;
        }
        self.marks.reading = false;
        if generation != self.previewer.generation {
            self.read_marks();
            return;
        }
        self.marks.found = Some(Arc::from(marks));
        cx.notify();
    }

    /// The page (from 0) of the PDF on screen that a hit was asked on, with its marks once read
    /// and none until: for the pane's page list, which asks before it borrows the PDF. `None`
    /// when the PDF on screen isn't the file asked for.
    pub(super) fn marks_on_shown(&self) -> Option<(u32, Arc<[Mark]>)> {
        let (path, page, _) = self.marks.asked.as_ref()?;
        let shown = self.preview.as_ref().map(|p| &p.path) == Some(path);
        shown.then(|| (*page, self.marks.found.clone().unwrap_or_default()))
    }

    /// The marks to draw over page `page` (from 0) of the PDF on screen: a hit's, when it was
    /// asked on that page; none until it was read, on another page, or for another file.
    pub(super) fn marks_on(&self, page: u32) -> Arc<[Mark]> {
        self.marks_on_shown()
            .filter(|(asked, _)| *asked == page)
            .map_or_default(|(_, marks)| marks)
    }

    /// The page (from 0) a hit was asked on and how many places were found on it; `None` until
    /// the page was read, and for no hit asked.
    #[cfg(test)]
    pub(crate) fn marks_for_test(&self) -> Option<(u32, usize)> {
        let (_, page, _) = self.marks.asked.as_ref()?;
        let found = self.marks.found.as_ref()?;
        Some((*page, found.len()))
    }
}
