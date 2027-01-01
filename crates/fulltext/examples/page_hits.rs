// Copyright (C) 2026 Koimsurai
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.
// Added in the toxomo/Arke fork: the full-text index.

//! Shows where a phrase is on a page of a PDF, as a preview would draw it: to try the
//! locating of hits on a real file.
//!
//! ```text
//! cargo run -p arke-fulltext --example page_hits -- <file.pdf> <page, from 1> [phrase...]
//! ```
//!
//! Each place the phrase is found is printed as the part of the page it takes, across it and
//! down it, from 0 to 1. Without a phrase, the first word of the page that is long enough to
//! look for is the one looked for.

use std::error::Error;
use std::time::Instant;

use arke_fulltext::pdf::page_text_at;

#[expect(clippy::print_stdout, reason = "a diagnostic reports by printing")]
fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(path) = args.first() else {
        println!("usage: page_hits <file.pdf> <page, from 1> [phrase...]");
        return Ok(());
    };
    let page: usize = args.get(1).and_then(|at| at.parse().ok()).unwrap_or(1);
    let at = page.checked_sub(1).ok_or("pages count from 1")?;

    let bytes = std::fs::read(path)?;
    let started = Instant::now();
    let shown = match page_text_at(&bytes, at) {
        Ok(shown) => shown,
        Err(why) => {
            println!("the page couldn't be read: {why:?}");
            return Ok(());
        }
    };
    let read = started.elapsed();
    let (crop, turn) = shown.frame();
    println!(
        "{path}, page {page}: read in {read:?}; shown {:.0} by {:.0}, turned {turn}",
        crop.w, crop.h
    );
    let text = shown.text();
    println!(
        "  {} characters; the first 200: {:?}",
        text.chars().count(),
        text.chars().take(200).collect::<String>()
    );

    let phrase: Vec<String> = args.iter().skip(2).cloned().collect();
    let looked = match phrase.first() {
        Some(_) => phrase.join(" "),
        None => text
            .split_whitespace()
            .find(|word| word.chars().all(char::is_alphanumeric) && word.len() >= 5)
            .unwrap_or("the")
            .to_owned(),
    };
    let started = Instant::now();
    let hits = shown.hits(&looked);
    println!(
        "  {looked:?}: {} place(s), in {:?}",
        hits.len(),
        started.elapsed()
    );
    for (n, hit) in hits.iter().take(12).enumerate() {
        println!(
            "  {:>2}. across {:.1}%, down {:.1}%; {:.1}% wide, {:.1}% tall",
            n + 1,
            hit.x * 100.0,
            hit.y * 100.0,
            hit.w * 100.0,
            hit.h * 100.0
        );
    }
    Ok(())
}
