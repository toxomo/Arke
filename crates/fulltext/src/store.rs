// Copyright (C) 2026 Koimsurai
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.
// Added in the toxomo/Arke fork: the full-text index.

//! A folder's index as one file: gzip over JSON, written beside itself and then moved into
//! place, so that a crash leaves the index as it was.
//!
//! The file is named after a hash of the folder's path (any path is one file name, and the
//! same folder always the same one); the path is in the file too.

use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::document::Document;

/// What an index file looks like. One of another kind is read as no index.
pub const VERSION: u32 = 1;

/// An index as it is saved.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Saved {
    /// [`VERSION`].
    pub version: u32,
    /// The folder its documents are below, as it was given.
    pub folder: String,
    /// When the index was made: milliseconds since the Unix epoch.
    pub generated_at_ms: u64,
    /// The documents, by path.
    pub documents: Vec<Document>,
}

/// The key of a folder: its path, with `/` between the names and in lower case, hashed.
pub fn key(folder: &Path) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let text = folder.to_string_lossy().replace('\\', "/").to_lowercase();
    let mut key = String::with_capacity(32);
    for byte in Sha256::digest(text.as_bytes()).iter().take(16) {
        key.push(HEX[usize::from(byte >> 4)] as char);
        key.push(HEX[usize::from(byte & 0xf)] as char);
    }
    key
}

/// Where the index of `folder` is, below `dir`.
pub fn index_path(dir: &Path, folder: &Path) -> PathBuf {
    dir.join(format!("{}.json.gz", key(folder)))
}

/// Writes the index to `path`, whole or not at all.
pub fn save(path: &Path, saved: &Saved) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_vec(saved)?;
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(&json)?;
    let bytes = encoder.finish()?;
    let beside = path.with_extension("tmp");
    fs::write(&beside, bytes)?;
    fs::rename(&beside, path)
}

/// Reads the index at `path`.
pub fn load(path: &Path) -> io::Result<Saved> {
    let mut json = Vec::new();
    GzDecoder::new(fs::File::open(path)?).read_to_end(&mut json)?;
    Ok(serde_json::from_slice(&json)?)
}

#[cfg(test)]
mod tests {
    // A test stops where its own setup fails: that is what these say.
    #![expect(clippy::expect_used, reason = "a test's own setup")]

    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    fn saved(documents: Vec<Document>) -> Saved {
        let generated_at_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("after 1970")
            .as_millis() as u64;
        Saved {
            version: VERSION,
            folder: "D:/docs".to_owned(),
            generated_at_ms,
            documents,
        }
    }

    #[test]
    fn an_index_survives_saving() {
        let dir = tempfile::tempdir().expect("a folder");
        let path = index_path(dir.path(), Path::new("D:\\docs"));
        let document = Document {
            path: "sub/a.pdf".to_owned(),
            size: 12,
            mtime_ms: 34,
            pages: 2,
            text: "one\x0ctwo".to_owned(),
            error: None,
        };
        save(&path, &saved(vec![document.clone()])).expect("the index saved");
        let loaded = load(&path).expect("the index loaded");
        assert_eq!(loaded.documents, [document]);
        assert_eq!(loaded.version, VERSION);
        assert!(
            !dir.path()
                .join(path.with_extension("tmp").file_name().expect("a name"))
                .exists()
        );
    }

    #[test]
    fn a_damaged_index_is_an_error_not_a_panic() {
        let dir = tempfile::tempdir().expect("a folder");
        let path = dir.path().join("broken.json.gz");
        fs::write(&path, b"not gzip").expect("a file written");
        assert!(load(&path).is_err());
        assert!(load(&dir.path().join("missing.json.gz")).is_err());
    }

    #[test]
    fn a_folder_has_one_key_whatever_its_case_or_slashes() {
        assert_eq!(key(Path::new("D:\\Docs\\A")), key(Path::new("d:/docs/a")));
        assert_ne!(key(Path::new("D:\\Docs\\A")), key(Path::new("D:\\Docs\\B")));
    }
}
