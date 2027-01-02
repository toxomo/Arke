// Copyright (C) 2026 Koimsurai
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.
// Added in the toxomo/Arke fork: the full-text index.

//! The text of a scanned page of a PDF, read by Windows' own recognizer (`Windows.Media.Ocr`,
//! built into Windows 10 and 11): the page is rendered by `Windows.Data.Pdf` (`pdf.rs`) and
//! recognized in the languages of the user's profile. For the full-text index, which asks for
//! the pages of a PDF that have too little text of their own. Background threads only.

use std::path::Path;

use windows::Data::Pdf::{PdfDocument, PdfPageRenderOptions};
use windows::Graphics::Imaging::BitmapDecoder;
use windows::Media::Ocr::OcrEngine;
use windows::Storage::StorageFile;
use windows::Storage::Streams::InMemoryRandomAccessStream;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::core::HSTRING;

use crate::error::PlatformError;

/// Largest side a page is rendered to be read: about 200 dots to the inch on Letter, as much as
/// the recognizer makes use of.
const SIDE: u32 = 2000;

thread_local! {
    /// COM on this thread, kept for the thread's life. Unlike a rendering (`pdf.rs`), the
    /// recognizer isn't done with the apartment when its engine is dropped: torn down and set up
    /// again on the thread, the next call into Windows crashes. A thread that ever reads a scan
    /// keeps its apartment.
    static COM: ComHere = ComHere::new();
}

/// COM initialized on the thread that first touches this, and never uninitialized: the thread's
/// exit ends the apartment, with nothing of the recognizer left to come after it.
struct ComHere;

impl ComHere {
    fn new() -> Self {
        // SAFETY: this thread's own apartment, as Windows renders PDFs in (`pdf.rs`). A thread
        // already in another kind of apartment stays in it; `Err` says so, not a failure: the
        // recognizer's calls work from either.
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        Self
    }

    /// The thread's apartment, set up on the first call to it.
    fn here() {
        COM.with(|_| ());
    }
}

/// Whether Windows has a recognizer for the user's languages, to read a scan with at all: one
/// of them came with the recognizer.
pub fn available() -> bool {
    ComHere::here();
    OcrEngine::AvailableRecognizerLanguages()
        .and_then(|languages| languages.Size())
        .is_ok_and(|count| count > 0)
}

/// The text of pages `pages` (from 0) of the PDF at `path`, one for each in their order, a line
/// at a time and empty for one that wasn't read: a page the file doesn't have, one `stop` came
/// before, or one that couldn't be rendered or recognized. `Unsupported` where Windows has no
/// recognizer (none of the user's languages came with one), and an error for a file Windows
/// can't open.
pub fn read_pages(
    path: &Path,
    pages: &[u32],
    stop: &mut dyn FnMut() -> bool,
) -> Result<Vec<String>, PlatformError> {
    recognize(path, pages, stop)
}

fn recognize(
    path: &Path,
    pages: &[u32],
    stop: &mut dyn FnMut() -> bool,
) -> Result<Vec<String>, PlatformError> {
    ComHere::here();
    let engine = OcrEngine::TryCreateFromUserProfileLanguages()?;
    let file = StorageFile::GetFileFromPathAsync(&HSTRING::from(path.as_os_str()))?.join()?;
    let document = PdfDocument::LoadFromFileAsync(&file)?.join()?;
    let count = document.PageCount()?;
    let mut said = Vec::with_capacity(pages.len());
    let mut stopped = false;
    for &page in pages {
        // Once `stop` said so, it isn't asked again; a page the file doesn't have isn't read.
        if stopped || page >= count || stop() {
            stopped = true;
            said.push(String::new());
        } else {
            said.push(read_page(&engine, &document, page));
        }
    }
    Ok(said)
}

/// The text of page `page` of `document`, a line at a time; empty when it can't be rendered or
/// read, which costs that page and not the file.
fn read_page(engine: &OcrEngine, document: &PdfDocument, page: u32) -> String {
    let read = || -> windows::core::Result<String> {
        let pdf_page = document.GetPage(page)?;
        let size = pdf_page.Size()?;
        let (width, height) = super::pdf::fit_page(size.Width, size.Height, (SIDE, SIDE));
        let options = PdfPageRenderOptions::new()?;
        options.SetDestinationWidth(width)?;
        options.SetDestinationHeight(height)?;
        let stream = InMemoryRandomAccessStream::new()?;
        pdf_page
            .RenderWithOptionsToStreamAsync(&stream, &options)?
            .join()?;
        let _ = pdf_page.Close();
        let bitmap = BitmapDecoder::CreateAsync(&stream)?
            .join()?
            .GetSoftwareBitmapAsync()?
            .join()?;
        let result = engine.RecognizeAsync(&bitmap)?.join()?;
        let mut text = String::new();
        for line in result.Lines()? {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&line.Text()?.to_string());
        }
        Ok(text)
    };
    read().unwrap_or_else(|why| {
        log::info!("page {page} of a PDF couldn't be read by OCR: {why}");
        String::new()
    })
}

/// Scans for the tests of the index, made the way a scanner makes one: a page as Windows renders
/// it, a picture in a PDF with no text of its own. For the tests of the full-text index in the
/// app, which need a scan without a scanner.
#[cfg(any(test, feature = "test-support"))]
pub mod made {
    use std::io::Write as _;
    use std::path::{Path, PathBuf};

    /// A PDF of the objects `objects`, each its dictionary and, with a body, a stream.
    fn pdf(objects: &[(String, Vec<u8>)]) -> Vec<u8> {
        let mut out = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        for (ix, (head, body)) in objects.iter().enumerate() {
            offsets.push(out.len());
            let _ = write!(out, "{} 0 obj\n{head}", ix + 1);
            if body.is_empty() {
                out.extend_from_slice(b"\nendobj\n");
            } else {
                out.extend_from_slice(b"\nstream\n");
                out.extend_from_slice(body);
                out.extend_from_slice(b"\nendstream\nendobj\n");
            }
        }
        let xref = out.len();
        let _ = write!(out, "xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1);
        for offset in offsets {
            let _ = writeln!(out, "{offset:010} 00000 n ");
        }
        let _ = write!(
            out,
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            objects.len() + 1
        );
        out
    }

    /// A one-page PDF saying `text` in Helvetica 36 on a Letter page.
    pub fn saying(text: &str) -> Vec<u8> {
        let content = format!("BT /F1 36 Tf 72 400 Td ({text}) Tj ET");
        pdf(&[
            ("<< /Type /Catalog /Pages 2 0 R >>".to_owned(), Vec::new()),
            (
                "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
                Vec::new(),
            ),
            (
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R \
                 /Resources << /Font << /F1 5 0 R >> >> >>"
                    .to_owned(),
                Vec::new(),
            ),
            (
                format!("<< /Length {} >>", content.len()),
                content.into_bytes(),
            ),
            (
                "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(),
                Vec::new(),
            ),
        ])
    }

    /// A one-page PDF whose page is the picture `rgba`, `width` by `height`: a scan, with no
    /// text of its own.
    pub fn scan_of(rgba: &[u8], width: u32, height: u32) -> Vec<u8> {
        let rgb: Vec<u8> = rgba
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|px| px[..3].iter().copied())
            .collect();
        let drawn = format!("q {width} 0 0 {height} 0 0 cm /Im0 Do Q");
        pdf(&[
            ("<< /Type /Catalog /Pages 2 0 R >>".to_owned(), Vec::new()),
            (
                "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
                Vec::new(),
            ),
            (
                format!(
                    "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {width} {height}] \
                     /Resources << /XObject << /Im0 5 0 R >> >> /Contents 4 0 R >>"
                ),
                Vec::new(),
            ),
            (format!("<< /Length {} >>", drawn.len()), drawn.into_bytes()),
            (
                format!(
                    "<< /Type /XObject /Subtype /Image /Width {width} /Height {height} \
                     /ColorSpace /DeviceRGB /BitsPerComponent 8 /Length {} >>",
                    rgb.len()
                ),
                rgb,
            ),
        ])
    }

    /// The file `dir`/`name`: a PDF of one page that says `text`, as a scanner would have it,
    /// the page rendered by Windows from a document with a text layer and kept as a picture.
    pub fn scan_saying(dir: &Path, name: &str, text: &str) -> std::io::Result<PathBuf> {
        let source = dir.join("scan-source.pdf");
        std::fs::write(&source, saying(text))?;
        let page = super::super::pdf::render_page(&source, 0, (1600, 2000))
            .map_err(std::io::Error::other)?;
        let _ = std::fs::remove_file(&source);
        let path = dir.join(name);
        std::fs::write(
            &path,
            scan_of(&page.image.rgba, page.image.width, page.image.height),
        )?;
        Ok(path)
    }
}

#[cfg(test)]
mod tests {
    use super::made::{saying, scan_of};
    use super::*;

    fn stop() -> impl FnMut() -> bool {
        || false
    }

    /// Windows' recognizer reads a scan made of a rendered page: the words of the page come back,
    /// where Windows has a recognizer for the user's languages. A page it isn't given is empty.
    #[test]
    fn reads_the_words_of_a_scan() {
        assert!(available(), "a recognizer");
        assert!(available(), "a recognizer, again");
        let tmp_dir = tempfile::tempdir().unwrap();
        // Whether there's a recognizer at all: a Windows without one for its user's languages has
        // nothing to test, and says so before it opens anything.
        match read_pages(Path::new("Z:\\missing\\probe.pdf"), &[0], &mut stop()) {
            Err(PlatformError::Unsupported) => return,
            Err(_) => {}
            Ok(read) => panic!("a file there isn't reads nothing: {read:?}"),
        }

        let dir = tmp_dir.path().to_path_buf();
        let text = dir.join("text.pdf");
        std::fs::write(&text, saying("Hello OCR")).unwrap();
        let page = super::super::pdf::render_page(&text, 0, (1600, 2000)).unwrap();
        assert_eq!(
            page.image.height, 2000,
            "a Letter page rendered to the side read"
        );
        let scan = dir.join("scan.pdf");
        std::fs::write(
            &scan,
            scan_of(&page.image.rgba, page.image.width, page.image.height),
        )
        .unwrap();
        let read = read_pages(&scan, &[0], &mut stop()).expect("a scan read");
        assert_eq!(read.len(), 1);
        let read = read[0].to_uppercase();
        assert!(read.contains("HELLO") && read.contains("OCR"), "{read:?}");
        // A page there isn't, and a stop before the first page: nothing read of it.
        assert_eq!(read_pages(&scan, &[1], &mut stop()).unwrap(), [""]);
        assert_eq!(read_pages(&scan, &[0, 0], &mut || true).unwrap(), ["", ""]);
        // And the scan made for the tests of the index says the same.
        let made = made::scan_saying(&dir, "made.pdf", "Made scan").unwrap();
        let read = read_pages(&made, &[0], &mut stop()).expect("a scan read");
        assert!(read[0].to_uppercase().contains("MADE"), "{read:?}");
    }
}
