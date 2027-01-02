// Copyright (C) 2026 Koimsurai
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.
// Added in the toxomo/Arke fork: the full-text index.

//! The text of a document, read for the index.
//!
//! PDF and Office Open XML documents are read by Arke's own readers, the ones `content:` search
//! reads them with. A text file is decoded by its byte order mark, or read as UTF-8 without
//! one. The old binary Office formats aren't read, and a scanned PDF without a text layer gives
//! no text of its own: its pages are read by an [`Ocr`] where one is given ([`read`]).
//!
//! What is read is composed ([`crate::tokenize::normalize`]) and cut to a size, so that the
//! index never holds more of a document than a search can use.

use std::convert::Infallible;
use std::fs::File;
use std::io::{BufReader, Read};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;

use arke_core::filetype::{FileKind, kind_for_extension};
use arke_core::office::{OfficeError, OfficeKind, office_kind, search_text};

use crate::build::Ocr;
use crate::document::PAGE_BREAK;
use crate::pdf::{self, ReadError as PdfError};
use crate::tokenize::normalize;

/// Most bytes of a text file that are read.
const MAX_TEXT_FILE: usize = 64 * 1024 * 1024;
/// A file with a NUL byte among its first so many bytes, and no byte order mark, is binary.
const SNIFF: usize = 8 * 1024;
/// What the index keeps of a document that needs a password: it isn't opened again until the
/// file changes.
pub const PASSWORD: &str = "password";
/// Most pages of one PDF read by an [`Ocr`]: a scanned book of a thousand pages would hold up
/// its folder for good; the pages after them are left as they are.
pub const OCR_PAGES: usize = 300;
/// A page with fewer characters than these of its own, not counting spaces, is a scan's: a page
/// number or a stamp on a picture is no text layer. What it says stays, with the OCR's after it.
const SCANNED_BELOW: usize = 16;

/// What reads a document.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Page after page.
    Pdf,
    /// An Office Open XML document, by what is in it.
    Office(OfficeKind),
    /// A file of text, read as it is.
    Text,
}

impl Kind {
    /// What reads the file called `name`, if the index reads its kind at all: documents always,
    /// text files when `text` is on.
    pub fn of(name: &str, text: bool) -> Option<Self> {
        if let Some(office) = office_kind(name) {
            return Some(Self::Office(office));
        }
        let (_, ext) = name.rsplit_once('.')?;
        if ext.eq_ignore_ascii_case("pdf") {
            return Some(Self::Pdf);
        }
        if !text {
            return None;
        }
        let lower = ext.to_ascii_lowercase();
        matches!(kind_for_extension(&lower), FileKind::Code | FileKind::Text).then_some(Self::Text)
    }
}

/// Why a document couldn't be read.
#[derive(Debug, PartialEq, Eq)]
pub enum ReadError {
    /// It needs a password.
    Password,
    /// `stop` fired.
    Stopped,
    /// Anything else, told to the user.
    Failed(String),
}

/// What was read of a document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Extracted {
    /// Its pages, 0 for a document without pages.
    pub pages: u32,
    /// Its text, with a [`PAGE_BREAK`] between two pages.
    pub text: String,
}

fn io_error(why: std::io::Error) -> ReadError {
    ReadError::Failed(why.to_string())
}

/// Reads the document at `path`, keeping at most `max_text_bytes` of its text. The pages of a
/// PDF that have no text of their own are read by `ocr`, when there is one. A reader that
/// panics on a broken file costs that file, not the index.
pub fn read(
    path: &Path,
    kind: Kind,
    max_text_bytes: usize,
    ocr: Option<&dyn Ocr>,
    stop: &mut dyn FnMut() -> bool,
) -> Result<Extracted, ReadError> {
    catch_unwind(AssertUnwindSafe(|| {
        read_document(path, kind, max_text_bytes, ocr, stop)
    }))
    .unwrap_or_else(|_| {
        Err(ReadError::Failed(
            "the document's reader panicked".to_owned(),
        ))
    })
}

fn read_document(
    path: &Path,
    kind: Kind,
    max_text_bytes: usize,
    ocr: Option<&dyn Ocr>,
    stop: &mut dyn FnMut() -> bool,
) -> Result<Extracted, ReadError> {
    let read = match kind {
        Kind::Pdf => read_pdf(path, max_text_bytes, ocr, stop)?,
        Kind::Office(office) => read_office(path, office, max_text_bytes, stop)?,
        Kind::Text => read_text(path)?,
    };
    Ok(Extracted {
        pages: read.pages,
        text: cut(normalize(&read.text), max_text_bytes),
    })
}

/// The text with at most `max` bytes, the last character whole.
fn cut(mut text: String, max: usize) -> String {
    if text.len() > max {
        let mut end = max;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    text
}

fn read_pdf(
    path: &Path,
    max_text_bytes: usize,
    ocr: Option<&dyn Ocr>,
    stop: &mut dyn FnMut() -> bool,
) -> Result<Extracted, ReadError> {
    let mut bytes = Vec::new();
    File::open(path)
        .map_err(io_error)?
        .take(pdf::MAX_FILE + 1)
        .read_to_end(&mut bytes)
        .map_err(io_error)?;
    let mut pages = pdf::page_texts(&bytes, stop).map_err(|why| match why {
        PdfError::Encrypted => ReadError::Password,
        PdfError::Stopped => ReadError::Stopped,
        PdfError::Unreadable => ReadError::Failed("not a readable PDF".to_owned()),
    })?;
    if let Some(ocr) = ocr {
        read_scanned(ocr, path, &mut pages, stop)?;
    }
    // Pages past the size kept are counted, but not kept.
    let mut text = String::new();
    for (at, page) in pages.iter().enumerate() {
        if text.len() >= max_text_bytes {
            break;
        }
        if at > 0 {
            text.push(PAGE_BREAK);
        }
        text.push_str(page);
    }
    Ok(Extracted {
        pages: pages.len() as u32,
        text,
    })
}

/// The pages of `pages` with too little text of their own have the OCR's text after it: at most
/// [`OCR_PAGES`] of them, from the first on, so one scanned book doesn't hold up its folder.
fn read_scanned(
    ocr: &dyn Ocr,
    path: &Path,
    pages: &mut [String],
    stop: &mut dyn FnMut() -> bool,
) -> Result<(), ReadError> {
    let scanned: Vec<usize> = pages
        .iter()
        .enumerate()
        .filter(|(_, page)| page.chars().filter(|c| !c.is_whitespace()).count() < SCANNED_BELOW)
        .map(|(at, _)| at)
        .take(OCR_PAGES)
        .collect();
    if scanned.is_empty() {
        return Ok(());
    }
    let read = ocr.read_pages(path, &scanned, stop);
    for (at, said) in scanned.into_iter().zip(read) {
        // What the page says of its own stays before it: the page number over a scan's text.
        if pages[at].is_empty() {
            pages[at] = said;
        } else {
            pages[at].push('\n');
            pages[at].push_str(&said);
        }
    }
    if stop() {
        return Err(ReadError::Stopped);
    }
    Ok(())
}

fn read_office(
    path: &Path,
    office: OfficeKind,
    max_text_bytes: usize,
    stop: &mut dyn FnMut() -> bool,
) -> Result<Extracted, ReadError> {
    let file = File::open(path).map_err(io_error)?;
    // The reader goes on to the end while `found` asks for nothing.
    let mut text = String::new();
    let read = search_text(BufReader::new(file), office, stop, &mut |line| {
        if text.len() < max_text_bytes {
            text.push_str(line);
            text.push('\n');
        }
        None::<Infallible>
    });
    if let Err(why) = read {
        return Err(match why {
            OfficeError::Protected => ReadError::Password,
            why => ReadError::Failed(why.to_string()),
        });
    }
    Ok(Extracted { pages: 0, text })
}

fn read_text(path: &Path) -> Result<Extracted, ReadError> {
    let file = File::open(path).map_err(io_error)?;
    let mut bytes = Vec::new();
    file.take(MAX_TEXT_FILE as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(io_error)?;
    if bytes.len() > MAX_TEXT_FILE {
        return Err(ReadError::Failed("the file is too large".to_owned()));
    }
    let text = if let Some((encoding, bom)) = encoding_rs::Encoding::for_bom(&bytes) {
        encoding
            .decode_without_bom_handling(&bytes[bom..])
            .0
            .into_owned()
    } else if bytes[..bytes.len().min(SNIFF)].contains(&0) {
        return Err(ReadError::Failed("a binary file".to_owned()));
    } else {
        std::str::from_utf8(&bytes)
            .map_err(|_why| ReadError::Failed("not UTF-8 text, and no byte order mark".to_owned()))?
            .to_owned()
    };
    Ok(Extracted { pages: 0, text })
}

#[cfg(test)]
mod tests {
    // A test stops where its own setup fails: that is what these say.
    #![expect(clippy::expect_used, reason = "a test's own setup")]

    use std::io::Write as _;
    use std::path::PathBuf;

    use lopdf::{Document, Object, Stream, dictionary};
    use parking_lot::Mutex;
    use tempfile::TempDir;

    use super::*;

    fn stop() -> impl FnMut() -> bool {
        || false
    }

    fn write(dir: &TempDir, name: &str, bytes: &[u8]) -> PathBuf {
        let path = dir.path().join(name);
        let mut file = std::fs::File::create(&path).expect("a file to write");
        file.write_all(bytes).expect("the file written");
        path
    }

    /// A PDF of `pages` pages, one line of Helvetica text on each.
    fn pdf(pages: &[&str]) -> Vec<u8> {
        let mut doc = Document::with_version("1.5");
        let font = doc.add_object(dictionary! {
            "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica",
        });
        let kids: Vec<Object> = pages
            .iter()
            .map(|line| {
                let content = format!("BT /F1 24 Tf 72 700 Td ({line}) Tj ET");
                let content = doc.add_object(Stream::new(dictionary! {}, content.into_bytes()));
                let page = doc.add_object(dictionary! {
                    "Type" => "Page", "Contents" => content,
                    "Resources" => dictionary! { "Font" => dictionary! { "F1" => font } },
                });
                Object::Reference(page)
            })
            .collect();
        let tree = doc.add_object(
            dictionary! { "Type" => "Pages", "Kids" => kids, "Count" => i64::try_from(pages.len()).expect("a page count") },
        );
        // The catalog goes last, and the trailer says so.
        let catalog = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => tree });
        doc.trailer.set("Root", catalog);
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).expect("the PDF written");
        bytes
    }

    #[test]
    fn a_pdf_is_read_page_by_page() {
        let dir = tempfile::tempdir().expect("a folder");
        let path = write(&dir, "a.pdf", &pdf(&["hello index", "second page needle"]));
        let read = read(&path, Kind::Pdf, 1 << 20, None, &mut stop()).expect("a PDF that reads");
        assert_eq!(read.pages, 2);
        assert_eq!(read.text.matches(PAGE_BREAK).count(), 1);
        assert!(read.text.contains("hello index") && read.text.contains("second page needle"));
    }

    /// An OCR that says `said` and the page's number of each page it is asked for, while `stop`
    /// lets it, and notes what it was asked.
    struct Scans<'a>(&'a Mutex<Vec<(PathBuf, Vec<usize>)>>, &'static str);

    impl Ocr for Scans<'_> {
        fn read_pages(
            &self,
            path: &Path,
            pages: &[usize],
            stop: &mut dyn FnMut() -> bool,
        ) -> Vec<String> {
            self.0.lock().push((path.to_path_buf(), pages.to_vec()));
            let mut said = Vec::new();
            for page in pages {
                if stop() {
                    break;
                }
                said.push(format!("{} {page}", self.1));
            }
            said
        }
    }

    /// The pages of a PDF with too little text of their own are read by the OCR given, in one
    /// ask for all of them, what they say staying before the OCR's text; a page with text, and
    /// every page without an OCR, is left as it is.
    #[test]
    fn the_pages_of_a_scan_are_read_by_the_ocr_given() {
        let dir = tempfile::tempdir().expect("a folder");
        // Too little to be a text page: a line, nothing, and a page number only.
        let path = write(&dir, "a.pdf", &pdf(&["hello index", "", "12"]));
        let bare = read(&path, Kind::Pdf, 1 << 20, None, &mut stop()).expect("a PDF that reads");
        assert_eq!(bare.text, format!("hello index{PAGE_BREAK}{PAGE_BREAK}12"));
        let asked = Mutex::new(Vec::new());
        let scanned = read(
            &path,
            Kind::Pdf,
            1 << 20,
            Some(&Scans(&asked, "scan")),
            &mut stop(),
        )
        .expect("a PDF that reads");
        assert_eq!(
            scanned.text,
            format!("hello index\nscan 0{PAGE_BREAK}scan 1{PAGE_BREAK}12\nscan 2")
        );
        assert_eq!(asked.into_inner(), vec![(path, vec![0, 1, 2])]);
        // A PDF with a text page on every page asks nothing.
        let asked = Mutex::new(Vec::new());
        let path = write(
            &dir,
            "b.pdf",
            &pdf(&["one two three four five", "six seven eight nine ten"]),
        );
        let whole = read(
            &path,
            Kind::Pdf,
            1 << 20,
            Some(&Scans(&asked, "scan")),
            &mut stop(),
        )
        .expect("a PDF that reads");
        assert_eq!(
            whole.text,
            format!("one two three four five{PAGE_BREAK}six seven eight nine ten")
        );
        assert!(asked.into_inner().is_empty());
    }

    /// At most [`OCR_PAGES`] pages of one PDF are asked for, the first ones; and a stop while
    /// they are read ends the read, as elsewhere.
    #[test]
    fn a_scan_is_read_to_its_limit_and_a_stop_ends_it() {
        let dir = tempfile::tempdir().expect("a folder");
        let blank: Vec<&str> = vec![""; OCR_PAGES + 1];
        let path = write(&dir, "a.pdf", &pdf(&blank));
        let asked = Mutex::new(Vec::new());
        let scanned = read(
            &path,
            Kind::Pdf,
            1 << 30,
            Some(&Scans(&asked, "scan")),
            &mut stop(),
        )
        .expect("a PDF that reads");
        let pages = asked.into_inner().remove(0).1;
        assert_eq!(pages.len(), OCR_PAGES);
        assert_eq!(
            (pages[0], *pages.last().expect("a page")),
            (0, OCR_PAGES - 1)
        );
        assert_eq!(scanned.text.matches("scan").count(), OCR_PAGES);
        // Stopped at the second ask: the read ends as stopped.
        let mut stops = 0;
        let mut stop = || {
            stops += 1;
            stops > 1
        };
        assert_eq!(
            read(
                &path,
                Kind::Pdf,
                1 << 30,
                Some(&Scans(&Mutex::new(Vec::new()), "scan")),
                &mut stop
            ),
            Err(ReadError::Stopped)
        );
    }

    #[test]
    fn a_pdf_needing_a_password_says_so_and_a_broken_one_fails() {
        let dir = tempfile::tempdir().expect("a folder");
        let broken = write(&dir, "b.pdf", b"%PDF-1.7\nnot really a pdf");
        assert_eq!(
            read(&broken, Kind::Pdf, 1 << 20, None, &mut stop()),
            Err(ReadError::Failed("not a readable PDF".to_owned()))
        );
    }

    #[test]
    fn text_files_are_read_by_their_byte_order_mark() {
        let dir = tempfile::tempdir().expect("a folder");
        let plain = write(&dir, "a.txt", "ＨＥＬＬＯ world".as_bytes());
        let utf16 = write(
            &dir,
            "b.txt",
            b"\xff\xfeh\x00i\x00 \x00t\x00h\x00e\x00r\x00e\x00",
        );
        let binary = write(&dir, "c.txt", b"text\x00with a NUL");
        let gbk = write(&dir, "d.txt", [0xd6, 0xd0, 0xce, 0xc4].as_slice());
        // Composed, so full-width ASCII comes out as ASCII.
        assert_eq!(
            read(&plain, Kind::Text, 1 << 20, None, &mut stop())
                .expect("a text file")
                .text,
            "HELLO world"
        );
        assert_eq!(
            read(&utf16, Kind::Text, 1 << 20, None, &mut stop())
                .expect("a text file")
                .text,
            "hi there"
        );
        assert_eq!(
            read(&binary, Kind::Text, 1 << 20, None, &mut stop()),
            Err(ReadError::Failed("a binary file".to_owned()))
        );
        assert!(matches!(
            read(&gbk, Kind::Text, 1 << 20, None, &mut stop()),
            Err(ReadError::Failed(_))
        ));
    }

    #[test]
    fn text_is_cut_to_the_size_kept() {
        let dir = tempfile::tempdir().expect("a folder");
        let path = write(&dir, "a.txt", "é".repeat(1000).as_bytes());
        let read = read(&path, Kind::Text, 101, None, &mut stop()).expect("a text file");
        assert!(read.text.len() <= 101);
        assert_eq!(read.text.chars().count(), 50);
    }

    #[test]
    fn kinds_come_from_the_name() {
        assert_eq!(Kind::of("a.PDF", false), Some(Kind::Pdf));
        assert_eq!(
            Kind::of("b.docx", false),
            Some(Kind::Office(OfficeKind::Document))
        );
        assert_eq!(
            Kind::of("c.pptx", false),
            Some(Kind::Office(OfficeKind::Presentation))
        );
        assert_eq!(Kind::of("d.doc", true), None);
        assert_eq!(Kind::of("e.png", true), None);
        assert_eq!(Kind::of("f.csv", true), Some(Kind::Text));
        assert_eq!(Kind::of("g.md", true), Some(Kind::Text));
        assert_eq!(Kind::of("g.md", false), None);
        assert_eq!(Kind::of("no extension", true), None);
    }
}
