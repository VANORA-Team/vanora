//! Ratatui render units for the TUI chrome rows.
//!
//! Rows listed here build `Line`s directly instead of ANSI strings. Every other
//! row still goes through `paint::paint_row`; the two paths must paint the same
//! cells, which `equivalence` checks row by row.

pub(crate) mod ansi;
pub(crate) mod composer;
pub(crate) mod footer;
pub(crate) mod header;
pub(crate) mod markdown;
pub(crate) mod overlays;
pub(crate) mod progress;
pub(crate) mod scrollbar;
pub(crate) mod status;
pub(crate) mod tab_strip;
pub(crate) mod text;
pub(crate) mod tool_card;

#[cfg(test)]
pub(crate) mod equivalence;

#[cfg(test)]
pub(crate) mod markdown_legacy;

/// Initializes the built-in dark theme once for the widget tests.
#[cfg(test)]
pub(crate) fn init_test_theme() {
    use std::sync::Once;
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        let _ = crate::theme::initialize(Some("dark"));
    });
}
