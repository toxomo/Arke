// Copyright (C) 2026 Koimsurai
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.
// Added in the toxomo/Arke fork: the full-text index.

//! Dumps what the text of a PDF page is made of: its fonts, and its text operators. To see why
//! a file's text comes out the way it does:
//!
//! ```text
//! cargo run -p arke-fulltext --example pdf_diag -- <file.pdf> [page, from 1] [operators, 80]
//! ```

use std::collections::HashMap;
use std::error::Error;

use lopdf::content::Content;
use lopdf::{Dictionary, Document, Object};

/// A value as a short string.
fn short(value: impl AsRef<str>) -> String {
    value.as_ref().chars().take(48).collect()
}

/// A dictionary's entry as a short string.
fn entry(dict: &Dictionary, key: &[u8]) -> String {
    match dict.get(key) {
        Ok(Object::Name(name)) => short(String::from_utf8_lossy(name)),
        Ok(Object::String(bytes, _)) => short(format!("({})", String::from_utf8_lossy(bytes))),
        Ok(Object::Array(items)) => format!("[{} items]", items.len()),
        Ok(Object::Dictionary(inner)) => format!("{{ {} entries }}", inner.len()),
        Ok(Object::Stream(stream)) => short(format!(
            "stream {}",
            String::from_utf8_lossy(
                stream
                    .dict
                    .get(b"Subtype")
                    .and_then(Object::as_name)
                    .unwrap_or_default()
            )
        )),
        Ok(Object::Reference(id)) => format!("@{id:?}"),
        Ok(other) => short(format!("{other:?}")),
        Err(_) => String::new(),
    }
}

/// An operand, short enough to read.
fn operand(object: &Object) -> String {
    match object {
        Object::String(bytes, _) => short(format!(
            "({})",
            String::from_utf8_lossy(&bytes[..bytes.len().min(40)])
        )),
        Object::Array(items) => format!("[{} items]", items.len()),
        Object::Dictionary(dict) => format!("{{ {} }}", dict.len()),
        other => short(format!("{other:?}")),
    }
}

#[expect(clippy::print_stdout, reason = "a diagnostic reports by printing")]
#[expect(clippy::too_many_lines, reason = "a script, read from top to bottom")]
fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(path) = args.first() else {
        println!("usage: pdf_diag <file.pdf> [page, from 1] [operators, 80]");
        return Ok(());
    };
    let page: usize = args.get(1).and_then(|at| at.parse().ok()).unwrap_or(1);
    let limit: usize = args.get(2).and_then(|at| at.parse().ok()).unwrap_or(80);

    let bytes = std::fs::read(path)?;
    println!("{}: {} bytes", path, bytes.len());
    let doc = match Document::load_mem(&bytes) {
        Ok(doc) => doc,
        Err(why) => {
            println!("can't be parsed: {why}");
            let head = String::from_utf8_lossy(&bytes[..bytes.len().min(2048)]);
            let encrypted: Vec<&str> = head
                .lines()
                .filter(|line| line.contains("Encrypt"))
                .collect();
            println!("  /Encrypt in the first 2 KB: {encrypted:?}");
            return Ok(());
        }
    };
    println!(
        "pages: {}, encrypted after the empty password: {}",
        doc.get_pages().len(),
        doc.is_encrypted()
    );
    let Some((_, id)) = doc
        .get_pages()
        .into_iter()
        .find(|(number, _)| *number as usize == page)
    else {
        println!("no page {page}");
        return Ok(());
    };

    println!("fonts of page {page}:");
    let fonts = doc.get_page_fonts(id).unwrap_or_default();
    for (name, font) in &fonts {
        println!(
            "  {:<8} {:<14} {:<40} encoding={:<28} ToUnicode={} Widths={} W={} FirstChar={}",
            String::from_utf8_lossy(name),
            entry(font, b"Subtype"),
            entry(font, b"BaseFont"),
            entry(font, b"Encoding"),
            font.has(b"ToUnicode"),
            font.has(b"Widths"),
            font.has(b"W"),
            entry(font, b"FirstChar"),
        );
        let first = font
            .get(b"DescendantFonts")
            .ok()
            .and_then(|descendants| match &descendants {
                Object::Reference(id) => doc.get_object(*id).ok().and_then(|object| match object {
                    Object::Array(items) => items.first().cloned(),
                    _ => None,
                }),
                Object::Array(items) => items.first().cloned(),
                _ => None,
            });
        if let Some(first) = first {
            let elsewhere = match &first {
                Object::Reference(id) => doc.get_dictionary(*id).ok(),
                _ => None,
            };
            if let Some(dict) = elsewhere.or_else(|| first.as_dict().ok()) {
                println!(
                    "          descendant: W={} DW={} FontBBox={} Subtype={}",
                    dict.has(b"W"),
                    entry(dict, b"DW"),
                    entry(dict, b"FontBBox"),
                    entry(dict, b"Subtype"),
                );
            }
        }
    }

    let content = doc.get_page_content(id);
    let operations = Content::decode(&content)?.operations;
    println!(
        "operators of page {page}: {} in all; the first {limit} that place or show text:",
        operations.len()
    );
    let page_fonts = doc.get_page_fonts(id).unwrap_or_default();
    let mut encodings: HashMap<Vec<u8>, Result<lopdf::Encoding<'_>, lopdf::Error>> = HashMap::new();
    let mut current: Option<Vec<u8>> = None;
    let mut shown = 0;
    for op in &operations {
        if op.operator == "Tf"
            && let Some(name) = op
                .operands
                .first()
                .and_then(|operand| operand.as_name().ok())
        {
            let name = name.to_vec();
            if !encodings.contains_key(&name) {
                let read = page_fonts.get(&name).map_or_else(
                    || {
                        Err(lopdf::Error::DictKey(
                            String::from_utf8_lossy(&name).into_owned(),
                        ))
                    },
                    |font| font.get_font_encoding(&doc),
                );
                encodings.insert(name.clone(), read);
            }
            current = Some(name);
        }
        let places = matches!(
            op.operator.as_str(),
            "BT" | "ET"
                | "Tf"
                | "Td"
                | "TD"
                | "Tm"
                | "T*"
                | "Tj"
                | "TJ"
                | "'"
                | "\""
                | "cm"
                | "Do"
                | "TL"
                | "Tc"
                | "Tw"
                | "Tz"
        );
        if !places {
            continue;
        }
        // What the strings of a showing operator say, through the map of the font in use.
        let says = op
            .operands
            .iter()
            .filter_map(|operand| match operand {
                lopdf::Object::String(bytes, _) => Some(bytes),
                lopdf::Object::Array(items) => items.iter().find_map(|item| match item {
                    lopdf::Object::String(bytes, _) => Some(bytes),
                    _ => None,
                }),
                _ => None,
            })
            .map(|bytes| {
                let units = bytes.len();
                current
                    .as_ref()
                    .and_then(|name| encodings.get(name))
                    .and_then(|read| {
                        read.as_ref().ok().and_then(|encoding| {
                            let mut text = String::new();
                            encoding.write_to_string(bytes, &mut text).ok()?;
                            (!text.is_empty()).then(|| format!("  = {text:?} ({units} bytes)"))
                        })
                    })
            })
            .collect::<Option<Vec<_>>>()
            .unwrap_or_default();
        let operands: Vec<String> = op.operands.iter().map(operand).collect();
        println!(
            "  {:<4} {}{}",
            op.operator,
            operands.join(" "),
            says.join("")
        );
        shown += 1;
        if shown >= limit {
            break;
        }
    }
    Ok(())
}
