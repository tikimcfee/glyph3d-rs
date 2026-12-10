//! The Practice view: the practice store's files, proposals and changes.

use ui_kit::{Detail, ListView};

use super::ShellInput;

/// The Practice view (its port onto the kit is in progress).
pub(super) fn practice_list(_input: &ShellInput<'_>) -> ListView {
    ListView {
        empty: Some("Practice is moving to this layout.".to_owned()),
        ..ListView::default()
    }
}

/// A practice item's page.
pub(super) fn practice_detail(_input: &ShellInput<'_>, _item: &str) -> Option<Detail> {
    None
}
