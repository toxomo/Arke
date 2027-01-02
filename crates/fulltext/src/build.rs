// Copyright (C) 2026 Koimsurai
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.
// Added in the toxomo/Arke fork: the full-text index.

//! Reading a folder into an index, and reading it again when its files change.
//!
//! A file is read again only when its size or modification time changed. One that couldn't be
//! read is tried again each time, except one that needs a password: that waits for the file
//! itself to change.
//!
//! Hidden folders (a dot at the start of the name) and links aren't followed. The files are
//! read one after another on the calling thread, so that thread shouldn't be the interface's;
//! `stop` is polled between them.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use crate::document::Document;
use crate::reader::{self, Kind, ReadError};

/// Deepest a folder is walked.
const MAX_DEPTH: usize = 32;
/// Folders that are never walked, whatever their case.
const SKIPPED: &[&str] = &[
    "$recycle.bin",
    "system volume information",
    "node_modules",
    ".git",
];
/// Most bytes of text kept of one document.
pub const MAX_TEXT: usize = 8 * 1024 * 1024;

/// Reads the pages of a PDF that have no text of their own, as a scan has not: the app gives
/// Windows' own OCR (`arke-platform`); without one the pages are left without text.
pub trait Ocr: Send + Sync {
    /// The text of pages `pages` (from 0) of the PDF at `path`, in their order, each a line at a
    /// time and empty for one that couldn't be read. Asked by `stop` whether to go on before
    /// each page; the pages after it says not to are left empty.
    fn read_pages(
        &self,
        path: &Path,
        pages: &[usize],
        stop: &mut dyn FnMut() -> bool,
    ) -> Vec<String>;
}

/// What a build reads.
#[derive(Clone)]
pub struct Settings {
    /// Whether files of text are read too, or documents only.
    pub text_files: bool,
    /// Most bytes of text kept of one document.
    pub max_text_bytes: usize,
    /// Reads the pages of a PDF that have no text of their own ([`Ocr`]); `None` leaves them as
    /// they are.
    pub ocr: Option<Arc<dyn Ocr>>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            text_files: true,
            max_text_bytes: MAX_TEXT,
            ocr: None,
        }
    }
}

/// A file below a folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    /// Its path below the folder, with `/` between the names.
    pub path: String,
    /// Its size in bytes.
    pub size: u64,
    /// When it was last modified, in milliseconds since the Unix epoch.
    pub mtime_ms: u64,
    /// What reads it, if the index reads its kind: `None` for a file the index leaves out.
    pub kind: Option<Kind>,
}

/// How far a build is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Progress<'a> {
    /// Files read so far.
    pub done: usize,
    /// Files to read.
    pub total: usize,
    /// The file being read, once the build is past its scan.
    pub reading: Option<&'a str>,
}

/// What a build did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Report {
    /// Documents in the index, those read before included.
    pub documents: usize,
    /// Files read this time, those that failed included.
    pub read: usize,
    /// Documents kept from the index as it was.
    pub reused: usize,
    /// Files that couldn't be read this time.
    pub failed: usize,
}

/// Why a build has no index.
#[derive(Debug)]
pub enum BuildError {
    /// Listing or reading the folder failed.
    Io(io::Error),
    /// `stop` fired: nothing of this build is kept.
    Stopped,
}

impl From<io::Error> for BuildError {
    fn from(why: io::Error) -> Self {
        Self::Io(why)
    }
}

impl std::fmt::Display for BuildError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(why) => write!(f, "the folder couldn't be read: {why}"),
            Self::Stopped => f.write_str("stopped"),
        }
    }
}

impl std::error::Error for BuildError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(why) => Some(why),
            Self::Stopped => None,
        }
    }
}

/// Lists the files below `folder` that the index reads, by path.
pub fn scan(folder: &Path, settings: &Settings) -> io::Result<Vec<Found>> {
    let mut out = Vec::new();
    let mut pending = vec![(folder.to_path_buf(), String::new(), 0usize)];
    while let Some((dir, below, depth)) = pending.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            // A folder that can't be listed is left out, not the end of the scan. Not so the
            // root: an index made without it would be an empty one.
            Err(why) if depth == 0 => return Err(why),
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            // A link to a folder elsewhere, or a junction: not followed.
            if kind.is_symlink() {
                continue;
            }
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if name.starts_with('.') {
                continue;
            }
            let path = if below.is_empty() {
                name.to_owned()
            } else {
                format!("{below}/{name}")
            };
            if kind.is_dir() {
                let lower = name.to_ascii_lowercase();
                if depth < MAX_DEPTH && !SKIPPED.contains(&lower.as_str()) {
                    pending.push((dir.join(entry.file_name()), path, depth + 1));
                }
                continue;
            }
            if !kind.is_file() {
                continue;
            }
            let Ok(meta) = entry.metadata() else { continue };
            if placeholder(&meta) {
                continue;
            }
            out.push(Found {
                path,
                size: meta.len(),
                mtime_ms: modified_ms(&meta),
                kind: Kind::of(name, settings.text_files),
            });
        }
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out.retain(|found| found.kind.is_some());
    Ok(out)
}

/// Whether `meta` is a file whose content is only in the cloud: reading it would download it.
#[cfg(windows)]
fn placeholder(meta: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const OFFLINE: u32 = 0x1000;
    const RECALL_ON_DATA_ACCESS: u32 = 0x400_000;
    meta.file_attributes() & (OFFLINE | RECALL_ON_DATA_ACCESS) != 0
}

#[cfg(not(windows))]
fn placeholder(_: &fs::Metadata) -> bool {
    false
}

fn modified_ms(meta: &fs::Metadata) -> u64 {
    meta.modified().map_or(0, |at| {
        at.duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_millis() as u64)
    })
}

/// Whether the document read before is that of the file as it is now.
fn unchanged(before: &Document, found: &Found) -> bool {
    before.size == found.size
        && before.mtime_ms == found.mtime_ms
        && before
            .error
            .as_deref()
            .is_none_or(|why| why == reader::PASSWORD)
}

/// Reads the files of `folder` that changed since `old` was made, keeping the rest of `old`.
/// `progress` is told as the build goes; `stop` is polled between files, and ends the build
/// with nothing kept.
pub fn build(
    folder: &Path,
    old: &[Document],
    settings: &Settings,
    stop: &mut dyn FnMut() -> bool,
    progress: &mut dyn FnMut(Progress),
) -> Result<(Vec<Document>, Report), BuildError> {
    let found = scan(folder, settings)?;
    let before: HashMap<&str, &Document> = old.iter().map(|doc| (doc.path.as_str(), doc)).collect();

    let mut documents = Vec::with_capacity(found.len());
    let mut to_read = Vec::new();
    for file in &found {
        let Some(kind) = file.kind else { continue };
        match before
            .get(file.path.as_str())
            .copied()
            .filter(|doc| unchanged(doc, file))
        {
            Some(doc) => documents.push(doc.clone()),
            None => to_read.push((file, kind)),
        }
    }
    let reused = documents.len();
    let total = to_read.len();
    let mut failed = 0;

    for (done, (file, kind)) in to_read.iter().enumerate() {
        if stop() {
            return Err(BuildError::Stopped);
        }
        progress(Progress {
            done,
            total,
            reading: Some(file.path.as_str()),
        });
        let path = folder.join(&file.path);
        let (pages, text, error) = match reader::read(
            &path,
            *kind,
            settings.max_text_bytes,
            settings.ocr.as_deref(),
            stop,
        ) {
            Ok(read) => (read.pages, read.text, None),
            Err(ReadError::Stopped) => return Err(BuildError::Stopped),
            Err(ReadError::Password) => (0, String::new(), Some(reader::PASSWORD.to_owned())),
            Err(ReadError::Failed(why)) => {
                failed += 1;
                (0, String::new(), Some(why))
            }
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
    progress(Progress {
        done: total,
        total,
        reading: None,
    });

    documents.sort_by(|a, b| a.path.cmp(&b.path));
    Ok((
        documents,
        Report {
            documents: found.len(),
            read: total,
            reused,
            failed,
        },
    ))
}

#[cfg(test)]
mod tests {
    // A test stops where its own setup fails: that is what these say.
    #![expect(clippy::expect_used, reason = "a test's own setup")]

    use std::io::Write as _;

    use tempfile::TempDir;

    use super::*;

    fn write(path: &Path, bytes: &[u8]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("a folder");
        }
        let mut file = fs::File::create(path).expect("a file to write");
        file.write_all(bytes).expect("the file written");
    }

    fn build_once(dir: &TempDir, old: &[Document]) -> (Vec<Document>, Report) {
        let mut steps = 0;
        let built = build(
            dir.path(),
            old,
            &Settings::default(),
            &mut || false,
            &mut |_| steps += 1,
        )
        .expect("a build");
        assert!(steps >= 1);
        built
    }

    fn folder() -> TempDir {
        let dir = tempfile::tempdir().expect("a folder");
        let root = dir.path();
        write(&root.join("a.txt"), b"hello world");
        write(&root.join("b.csv"), "one,two".as_bytes());
        write(&root.join("c.png"), b"\x89PNG not read");
        write(&root.join("d.pdf"), b"%PDF-1.7\nbroken");
        write(&root.join(".hidden/e.txt"), b"not read");
        write(&root.join("sub/f.txt"), "ＦＵＬＬ width".as_bytes());
        dir
    }

    #[test]
    fn a_folder_is_read_once_and_kept() {
        let dir = folder();
        let (documents, report) = build_once(&dir, &[]);
        assert_eq!(
            report,
            Report {
                documents: 4,
                read: 4,
                reused: 0,
                failed: 1
            }
        );
        let paths: Vec<&str> = documents.iter().map(|doc| doc.path.as_str()).collect();
        assert_eq!(paths, ["a.txt", "b.csv", "d.pdf", "sub/f.txt"]);
        assert!(documents[0].text.contains("hello world"));
        assert_eq!(documents[2].error.as_deref(), Some("not a readable PDF"));
        assert_eq!(documents[3].text, "FULL width");

        // Nothing changed: the three that were read are kept, the broken one is tried again.
        let (_, again) = build_once(&dir, &documents);
        assert_eq!(
            again,
            Report {
                documents: 4,
                read: 1,
                reused: 3,
                failed: 1
            }
        );
    }

    #[test]
    fn a_changed_file_is_read_again() {
        let dir = folder();
        let (documents, _) = build_once(&dir, &[]);
        write(&dir.path().join("a.txt"), b"hello again, longer");
        let (documents, report) = build_once(&dir, &documents);
        assert_eq!(report.read, 2);
        assert!(documents[0].text.contains("hello again"));
    }

    #[test]
    fn stop_ends_the_build_with_nothing() {
        let dir = folder();
        let mut calls = 0;
        let stopped = build(
            dir.path(),
            &[],
            &Settings::default(),
            &mut || {
                calls += 1;
                calls > 1
            },
            &mut |_| (),
        );
        assert!(matches!(stopped, Err(BuildError::Stopped)));
    }
}
