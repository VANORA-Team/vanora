//! Ratatui render units for the TUI chrome rows.
//!
//! Every row is a `Line` and is painted by `paint::paint_text_line`; `equivalence`
//! checks the rows against the ANSI strings their builders used to produce, row by
//! row.

pub(crate) mod agent_page;
pub(crate) mod agents;
pub(crate) mod ansi;
pub(crate) mod composer;
pub(crate) mod header;
pub(crate) mod markdown;
pub(crate) mod mascot;
pub(crate) mod mermaid;
pub(crate) mod overlays;
pub(crate) mod plan;
pub(crate) mod progress;
pub(crate) mod scrollbar;
pub(crate) mod side_question;
pub(crate) mod status;
pub(crate) mod status_line;
pub(crate) mod tab_strip;
pub(crate) mod text;
pub(crate) mod tips;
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
        let _ = crate::tui::theme::initialize(Some("dark"));
    });
}
