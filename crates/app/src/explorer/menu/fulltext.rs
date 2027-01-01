// Copyright (C) 2026 Koimsurai
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.
// Added in the toxomo/Arke fork: the full-text index.

//! A folder's rows for its full-text index ([`crate::fulltext`]): under "Search in this folder",
//! in the menu of one folder.

use std::path::PathBuf;

use gpui::App;
use rust_i18n::t;

use super::{MenuCommand, MenuEntry, item, lab};
use crate::fulltext::{FulltextStore, State};

/// Adds the folder's rows for its full-text index to `entries`, after its search row. Only the
/// menu of one folder has them, and once the list of indexed folders is set up.
pub(super) fn add_rows(entries: &mut Vec<MenuEntry>, targets: &[(PathBuf, bool)], cx: &App) {
    let Some((path, true)) = targets.first() else {
        return;
    };
    let Some(store) = FulltextStore::try_global(cx) else {
        return;
    };
    let state = store.read(cx).state(path);
    let at = entries
        .iter()
        .position(|entry| {
            matches!(entry, MenuEntry::Item(item) if item.command == MenuCommand::SearchInFolder)
        })
        .map_or(entries.len(), |at| at + 1);
    entries.splice(at..at, rows(state.as_ref()));
}

/// The rows for a folder whose index stands as `state`: `None` when the folder isn't in the list.
pub(super) fn rows(state: Option<&State>) -> Vec<MenuEntry> {
    use MenuCommand as C;
    let mut rows = Vec::new();
    match state {
        None | Some(State::Missing | State::Failed(_)) => {
            rows.push(item(
                lab("fulltext_index", t!("menu.fulltext_index")),
                None,
                C::FulltextIndex,
            ));
        }
        Some(State::Ready(..)) => {
            rows.push(item(
                lab("fulltext_update", t!("menu.fulltext_update")),
                None,
                C::FulltextIndex,
            ));
        }
        Some(State::Building(done, total)) => {
            rows.push(item(
                lab(
                    "fulltext_stop",
                    t!(
                        "menu.fulltext_stop",
                        done = arke_core::format::format_count(*done),
                        total = arke_core::format::format_count(*total)
                    ),
                ),
                None,
                C::FulltextStop,
            ));
        }
    }
    if state.is_some() {
        rows.push(item(
            lab("fulltext_remove", t!("menu.fulltext_remove")),
            None,
            C::FulltextRemove,
        ));
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The commands of the rows for a folder whose index stands as `state`.
    fn commands(state: Option<&State>) -> Vec<MenuCommand> {
        rows(state)
            .into_iter()
            .filter_map(|entry| match entry {
                MenuEntry::Item(item) => Some(item.command),
                _ => None,
            })
            .collect()
    }

    /// A folder not in the list is only asked for; one of it is read again, or stopped, and can
    /// leave.
    #[test]
    fn a_folder_has_the_rows_its_index_calls_for() {
        use MenuCommand as C;
        assert_eq!(commands(None), [C::FulltextIndex]);
        for state in [
            State::Missing,
            State::Failed("away".to_owned()),
            State::Ready(3, 40),
        ] {
            assert_eq!(
                commands(Some(&state)),
                [C::FulltextIndex, C::FulltextRemove],
                "{state:?}"
            );
        }
        assert_eq!(
            commands(Some(&State::Building(1, 5))),
            [C::FulltextStop, C::FulltextRemove]
        );
    }
}
