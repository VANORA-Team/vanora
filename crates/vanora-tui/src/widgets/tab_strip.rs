//! The session tab strip row and its mouse hit columns.

use ratatui::text::{Line, Span};

use crate::{
    InteractionKind, RunState, Tab, TabActivity, TabHit, UiInteractionRequest, theme, widgets::text,
};

/// Whether `app.spinner_frame` still changes what is on screen, so the frame
/// loop has to repaint without a state change.
///
/// Overflowing tab titles are truncated, not scrolled, so only the running
/// spinner animates. The strip width is still passed by the frame loop but no
/// longer changes the answer.
///
/// A tab waiting for the user's reply is not working, so it does not keep the
/// frame animated: a permission prompt can wait for minutes, and repainting the
/// whole screen at the spinner's rate the whole time bought nothing. Its border
/// spinner holds still until another tab's spinner or an event repaints it.
pub(crate) fn frame_is_animated(tabs: &[Tab], active_tab: usize, _width: usize) -> bool {
    if tabs
        .iter()
        .any(|tab| tab_activity(tab) == TabActivity::Running)
    {
        return true;
    }
    let Some(active) = tabs.get(active_tab) else {
        return false;
    };
    matches!(
        active.app.state,
        RunState::Running | RunState::Cancelling | RunState::Connecting | RunState::Uncertain
    )
}

/// Whether the tab is running, waiting for a reply, failed, or idle.
pub(crate) fn tab_activity(tab: &Tab) -> TabActivity {
    if tab.app.current_interaction().is_some() {
        TabActivity::Waiting
    } else if matches!(
        tab.app.state,
        RunState::Connecting | RunState::Running | RunState::Cancelling
    ) {
        TabActivity::Running
    } else if matches!(tab.app.state, RunState::Uncertain | RunState::Unavailable) {
        TabActivity::Error
    } else {
        TabActivity::Idle
    }
}

/// The activity glyph and its theme token for one tab.
pub(crate) fn tab_status_glyph(tab: &Tab, tick: usize) -> (String, &'static str) {
    match tab_activity(tab) {
        TabActivity::Running => {
            const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
            (SPINNER[tick % SPINNER.len()].to_owned(), "accent")
        }
        TabActivity::Waiting => match tab
            .app
            .current_interaction()
            .map(UiInteractionRequest::kind)
        {
            Some(InteractionKind::Permission { .. } | InteractionKind::PlanApproval { .. }) => {
                ("!".to_owned(), "warning")
            }
            _ => ("?".to_owned(), "warning"),
        },
        TabActivity::Error => ("✗".to_owned(), "error"),
        TabActivity::Idle => ("·".to_owned(), "muted"),
    }
}

/// The title cells a label shows: the title when it fits, otherwise the title
/// clipped to `width` with an ellipsis. The result never depends on the tick, so
/// an overflowing title cannot animate the frame.
///
/// `render_tab_label` builds the clipped cells itself because `truncate_to_width`
/// leaves style resets inside the string it returns, which a span would paint as
/// literal text.
pub(crate) fn tab_title_for_width(title: &str, width: usize) -> String {
    crate::truncate_to_width(title, width, "…", false)
}

/// One tab: rounded borders, the activity glyph, the title, and the close mark.
fn render_tab_label(
    title: &str,
    glyph: String,
    glyph_token: &'static str,
    active: bool,
    tab_width: usize,
) -> Line<'static> {
    let tab_width = tab_width.max(1);
    let title_width = tab_width.saturating_sub(6);
    let border_style = theme::fg(if active { "accent" } else { "borderMuted" });
    let title_style = theme::fg(if active { "text" } else { "muted" });
    let mut spans = vec![
        text::span(border_style, "╭"),
        text::span(theme::fg(glyph_token), glyph),
        text::span(border_style, " "),
    ];
    if crate::display_width(title) <= title_width {
        let title = tab_title_for_width(title, title_width);
        let padding = title_width.saturating_sub(crate::display_width(&title));
        spans.push(text::span(
            title_style,
            format!("{title}{}", " ".repeat(padding)),
        ));
    } else if title_width <= 1 {
        // `truncate_to_width` resets before the fragment when the ellipsis
        // cannot fit, so the fragment keeps the terminal default colors.
        let fragment = text::clip_text(title, title_width);
        spans.push(text::plain(format!(
            "{fragment}{}",
            " ".repeat(title_width.saturating_sub(crate::display_width(&fragment)))
        )));
    } else {
        // `truncate_to_width` resets before the ellipsis, so the ellipsis and
        // the padding after it keep the terminal default colors.
        let fragment = text::clip_text(title, title_width - 1);
        let fragment_width = crate::display_width(&fragment);
        if !fragment.is_empty() {
            spans.push(text::span(title_style, fragment));
        }
        spans.push(text::plain(format!(
            "…{}",
            " ".repeat(title_width.saturating_sub(fragment_width + 1))
        )));
    }
    // The ANSI builder leaves the space before the close mark and the closing
    // corner outside every style, so both keep the terminal default.
    spans.push(text::plain(" "));
    spans.push(text::span(border_style, "×"));
    spans.push(text::plain("╮"));
    text::line(spans)
}

/// The column width of every tab label at `width`.
pub(crate) fn tab_widths(tabs: &[Tab], width: usize) -> Vec<usize> {
    let cap = if tabs.len() > 1 {
        (width / tabs.len()).saturating_sub(1)
    } else {
        width
    };
    let title_cap = cap.saturating_sub(6).clamp(1, 18);
    tabs.iter()
        .map(|tab| {
            let title_width = crate::display_width(&tab.title).max(1).min(title_cap);
            6 + title_width
        })
        .collect()
}

fn compose_tab_window(
    labels: &[Line<'static>],
    left_overflow: usize,
    right_overflow: usize,
) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = Vec::with_capacity(labels.len() * 6 + 2);
    let mut push_separator = false;
    if left_overflow > 0 {
        spans.push(text::span(theme::fg("muted"), format!("‹{left_overflow}")));
        push_separator = true;
    }
    for label in labels {
        if push_separator {
            spans.push(text::plain(" "));
        }
        spans.extend(label.spans.iter().cloned());
        push_separator = true;
    }
    if right_overflow > 0 {
        if push_separator {
            spans.push(text::plain(" "));
        }
        spans.push(text::span(theme::fg("muted"), format!("{right_overflow}›")));
    }
    text::line(spans)
}

/// The columns the tab window `first..=last` occupies, overflow markers
/// included.
pub(crate) fn tab_window_width(widths: &[usize], first: usize, last: usize) -> usize {
    let mut total = widths[first..=last].iter().sum::<usize>();
    total = total.saturating_add(last.saturating_sub(first));
    if first > 0 {
        total = total.saturating_add(1 + first.to_string().len());
    }
    if last + 1 < widths.len() {
        total = total.saturating_add(1 + (widths.len() - last - 1).to_string().len());
    }
    total
}

/// The tab strip row clipped to `width`, plus the mouse hit columns it reports.
pub(crate) fn tab_strip(
    tabs: &[Tab],
    active_tab: usize,
    width: usize,
    tick: usize,
) -> (Line<'static>, Vec<TabHit>) {
    if tabs.is_empty() {
        return (Line::default(), Vec::new());
    }
    let width = width.max(1);
    let selected = active_tab.min(tabs.len() - 1);
    let mut widths = tab_widths(tabs, width);
    if widths[selected] > width {
        widths[selected] = width.max(1);
    }

    let mut first = selected;
    let mut last = selected;
    loop {
        let left_count = selected - first;
        let right_count = last - selected;
        let prefer_left = left_count <= right_count;
        let candidates = if prefer_left {
            [
                first.checked_sub(1).map(|index| (index, last)),
                (last + 1 < tabs.len()).then_some((first, last + 1)),
            ]
        } else {
            [
                (last + 1 < tabs.len()).then_some((first, last + 1)),
                first.checked_sub(1).map(|index| (index, last)),
            ]
        };
        let mut added = false;
        for candidate in candidates.into_iter().flatten() {
            if tab_window_width(&widths, candidate.0, candidate.1) <= width {
                first = candidate.0;
                last = candidate.1;
                added = true;
                break;
            }
        }
        if !added {
            break;
        }
    }

    let labels = (first..=last)
        .map(|index| {
            let (glyph, glyph_token) = tab_status_glyph(&tabs[index], tick);
            render_tab_label(
                &tabs[index].title,
                glyph,
                glyph_token,
                index == selected,
                widths[index],
            )
        })
        .collect::<Vec<_>>();
    let rendered = compose_tab_window(&labels, first, tabs.len() - last - 1);

    let mut hits = Vec::new();
    let mut column = 0usize;
    if first > 0 {
        column = column.saturating_add(1 + first.to_string().len() + 1);
    }
    for (offset, label_width) in widths[first..=last].iter().enumerate() {
        let index = first + offset;
        let label_width = *label_width;
        let close_column = column.saturating_add(label_width.saturating_sub(2));
        hits.push(TabHit {
            index,
            start: column.min(usize::from(u16::MAX)) as u16,
            end: column
                .saturating_add(label_width)
                .saturating_sub(1)
                .min(usize::from(u16::MAX)) as u16,
            close_start: close_column.min(usize::from(u16::MAX)) as u16,
            close_end: close_column.min(usize::from(u16::MAX)) as u16,
        });
        column = column.saturating_add(label_width + 1);
    }
    let width = u16::try_from(width).unwrap_or(u16::MAX);
    (text::clip(rendered, width), hits)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{RunState, widgets::equivalence::test_tab, widgets::init_test_theme};

    fn label_text(line: &Line<'_>) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    #[test]
    fn tab_titles_truncate_without_scrolling() {
        init_test_theme();
        let title = tab_title_for_width("a very long session title", 8);
        assert!(
            crate::display_width(&title) <= 8,
            "{title:?} exceeds the cap"
        );
        assert!(title.contains('…'), "{title:?} lost its ellipsis");
        assert_eq!(tab_title_for_width("short", 8), "short");

        // An overflowing title is truncated once, so a later tick paints the same row.
        let tabs = vec![test_tab(1, "fix the login bug", RunState::Editing)];
        let (first, first_hits) = tab_strip(&tabs, 0, 12, 0);
        let (later, later_hits) = tab_strip(&tabs, 0, 12, 12);
        let text = label_text(&first);
        assert!(text.contains('…'), "{text:?} lost its ellipsis");
        assert_eq!(text, label_text(&later), "{text:?} moved on the next tick");
        assert_eq!(first_hits, later_hits);
    }

    #[test]
    fn frame_animation_follows_the_spinner_only() {
        init_test_theme();
        let long_title = vec![test_tab(1, "fix the login bug", RunState::Editing)];
        assert!(!frame_is_animated(&long_title, 0, 12));

        let running = vec![test_tab(1, "fix the login bug", RunState::Running)];
        assert!(frame_is_animated(&running, 0, 12));

        // A prompt waiting for the user's reply repaints on events, not at the spinner's rate.
        let awaiting = vec![test_tab(1, "waiting", RunState::AwaitingInteraction)];
        assert!(!frame_is_animated(&awaiting, 0, 12));

        // Another tab that is still working keeps its spinner moving.
        let mixed = vec![
            test_tab(1, "waiting", RunState::AwaitingInteraction),
            test_tab(2, "working", RunState::Running),
        ];
        assert!(frame_is_animated(&mixed, 0, 12));
    }

    #[test]
    fn tab_labels_keep_rounded_border_close_and_exact_width() {
        init_test_theme();
        let active = render_tab_label("session title", "·".to_owned(), "muted", true, 14);
        assert_eq!(text::line_width(&active), 14);
        let active_text = label_text(&active);
        assert!(active_text.starts_with('╭'), "{active_text:?}");
        assert!(active_text.ends_with("×╮"), "{active_text:?}");
        assert!(active_text.contains('·'));
        assert!(active_text.contains('…'), "{active_text:?}");

        let inactive = render_tab_label("session title", "·".to_owned(), "muted", false, 14);
        assert_eq!(text::line_width(&inactive), 14);
        assert!(label_text(&inactive).contains('…'));
    }

    #[test]
    fn tab_window_width_counts_overflow_markers() {
        assert_eq!(tab_window_width(&[10, 12, 8], 0, 2), 32);
        assert_eq!(tab_window_width(&[10, 12, 8], 1, 1), 16);
        assert_eq!(tab_window_width(&[10, 12, 8], 2, 2), 10);
    }

    #[test]
    fn a_single_tab_keeps_its_mouse_hit_columns() {
        init_test_theme();
        let tabs = vec![test_tab(1, "Session 1", RunState::Editing)];

        let (line, hits) = tab_strip(&tabs, 0, 80, 0);

        assert_eq!(text::line_width(&line), 15);
        assert_eq!(
            hits,
            vec![TabHit {
                index: 0,
                start: 0,
                end: 14,
                close_start: 13,
                close_end: 13,
            }]
        );
    }

    #[test]
    fn the_active_tab_is_centred_and_the_window_tracks_it() {
        init_test_theme();
        let tabs = (1..=3)
            .map(|id| test_tab(id, &format!("Session {id}"), RunState::Editing))
            .collect::<Vec<_>>();

        let (_line, hits) = tab_strip(&tabs, 1, 40, 0);

        assert_eq!(
            hits.iter().map(|hit| hit.index).collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
        assert!(hits.iter().all(|hit| hit.end < 40));
    }
}
