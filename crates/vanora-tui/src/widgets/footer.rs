//! The footer rows: working directory, usage stats, context, and model.

use std::{env, path::PathBuf};

use ratatui::text::{Line, Span};

use crate::{
    App, Tab, format_token_count, sanitize_single_line, theme, thinking_selection_label,
    widgets::text,
};

pub(crate) fn footer_lines(
    app: &App,
    tabs: &[Tab],
    active_tab: usize,
    width: usize,
) -> Vec<Line<'static>> {
    let mut pwd = tabs[active_tab]
        .autocomplete_root
        .as_deref()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| "remote session".to_owned());
    if let Some(home) = env::var_os("HOME").map(PathBuf::from)
        && let Some(root) = tabs[active_tab].autocomplete_root.as_deref()
        && let Ok(relative) = root.strip_prefix(&home)
    {
        pwd = if relative.as_os_str().is_empty() {
            "~".to_owned()
        } else {
            format!("~/{}", relative.display())
        };
    }
    if let Some(branch) = &tabs[active_tab].git_branch {
        pwd = format!("{pwd} ({branch})");
    }
    if let Some(name) = &app.session_name {
        pwd = format!("{pwd} • {}", sanitize_single_line(name));
    }

    let usage = app.session_usage.unwrap_or_default();
    let mut stats_parts = Vec::new();
    if usage.input > 0 {
        stats_parts.push(format!("↑{}", format_token_count(usage.input)));
    }
    if usage.output > 0 {
        stats_parts.push(format!("↓{}", format_token_count(usage.output)));
    }
    if usage.cache_read > 0 {
        stats_parts.push(format!("R{}", format_token_count(usage.cache_read)));
    }
    if usage.cache_write > 0 {
        stats_parts.push(format!("W{}", format_token_count(usage.cache_write)));
    }
    if (usage.cache_read > 0 || usage.cache_write > 0)
        && let Some(rate) = app.last_cache_hit_rate
    {
        stats_parts.push(format!("CH{rate:.1}%"));
    }
    if usage.cost > 0.0 || app.subscription_credential {
        let suffix = if app.subscription_credential {
            " (sub)"
        } else {
            ""
        };
        stats_parts.push(format!("${:.3}{suffix}", usage.cost));
    }
    let window = app.context_window.unwrap_or(0);
    let auto = if app.auto_compaction_enabled {
        " (auto)"
    } else {
        ""
    };
    let context_display = match (app.context_percent, window) {
        (Some(percent), window) if window > 0 => {
            format!("{percent:.1}%/{}{auto}", format_token_count(window))
        }
        (None, window) if window > 0 => format!("?/{}{auto}", format_token_count(window)),
        _ => format!("?/?{auto}"),
    };
    let context_color = match app.context_percent {
        Some(percent) if percent > 90.0 => "error",
        Some(percent) if percent > 70.0 => "warning",
        _ => "muted",
    };

    let dim = theme::fg("dim");
    let mut parts = stats_parts
        .into_iter()
        .map(|part| text::span(dim, part))
        .collect::<Vec<_>>();
    parts.push(text::span(theme::fg(context_color), context_display));
    let mut stats_spans = Vec::with_capacity(parts.len() * 2);
    for (index, part) in parts.into_iter().enumerate() {
        if index > 0 {
            stats_spans.push(text::span(dim, " "));
        }
        stats_spans.push(part);
    }
    let stats_left = text::line(truncated_spans(&text::line(stats_spans), width, "..."));
    let stats_left_width = text::line_width(&stats_left);

    let model_right = footer_model_right(app, stats_left_width, width);
    let model_width = crate::display_width(&model_right);
    let min_padding = 2;
    let remainder = if stats_left_width + min_padding + model_width <= width {
        Some(format!(
            "{}{model_right}",
            " ".repeat(width - stats_left_width - model_width)
        ))
    } else {
        let available = width.saturating_sub(stats_left_width + min_padding);
        if available > 0 {
            let truncated = text::clip_text(&model_right, available);
            let truncated_width = crate::display_width(&truncated);
            Some(format!(
                "{}{truncated}",
                " ".repeat(width.saturating_sub(stats_left_width + truncated_width))
            ))
        } else {
            None
        }
    };
    let mut stats_spans = stats_left.spans;
    if let Some(remainder) = remainder {
        stats_spans.push(text::span(dim, remainder));
    }

    vec![
        text::line(truncated_spans(
            &text::line(vec![text::span(dim, pwd)]),
            width,
            "...",
        )),
        text::line(stats_spans),
    ]
}

/// Truncates `line` the way `truncate_to_width(text, width, ellipsis, false)`
/// truncates the ANSI row: the kept columns keep their styles, but the helper
/// resets the style before the ellipsis, so the ellipsis — and the kept columns
/// when the ellipsis itself does not fit — fall back to the terminal default.
fn truncated_spans(
    line: &Line<'static>,
    width: usize,
    ellipsis: &'static str,
) -> Vec<Span<'static>> {
    if width == 0 {
        return Vec::new();
    }
    if text::line_width(line) <= width {
        return line.spans.clone();
    }
    let ellipsis_width = crate::display_width(ellipsis);
    if ellipsis_width >= width {
        let fragment = text::clip(line.clone(), u16::try_from(width).unwrap_or(u16::MAX));
        let fragment_text = span_text(&fragment.spans);
        return if fragment_text.is_empty() {
            Vec::new()
        } else {
            vec![text::plain(fragment_text)]
        };
    }
    let mut spans = text::clip(
        line.clone(),
        u16::try_from(width - ellipsis_width).unwrap_or(u16::MAX),
    )
    .spans;
    spans.push(text::plain(ellipsis));
    spans
}

fn span_text(spans: &[Span<'_>]) -> String {
    spans.iter().map(|span| span.content.as_ref()).collect()
}

fn available_provider_count(app: &App) -> usize {
    app.model_autocomplete_items
        .iter()
        .filter_map(|item| item.value.split_once('/').map(|(provider, _)| provider))
        .collect::<std::collections::HashSet<_>>()
        .len()
}

fn current_model_provider(app: &App) -> Option<&str> {
    app.current_model_value
        .as_deref()
        .and_then(|value| value.split_once('/'))
        .map(|(provider, _)| provider)
        .or_else(|| {
            (!app.provider_label.is_empty() && app.provider_label != "Remote server")
                .then_some(app.provider_label.as_str())
        })
}

/// Match Pi's footer: qualify the model with its provider only when more than
/// one provider is available and the qualified label still fits, and show the
/// provider-routed model after the thinking level.
fn footer_model_right(app: &App, stats_left_width: usize, width: usize) -> String {
    let thinking = match app.thinking_selection {
        crate::ThinkingSelection::Unspecified => String::new(),
        crate::ThinkingSelection::Off => " • thinking off".to_owned(),
        selection => format!(" • {}", thinking_selection_label(selection)),
    };
    let routed = app
        .last_routed_model
        .as_deref()
        .map(|model| format!(" → {model}"))
        .unwrap_or_default();
    let right_side_without_provider = format!(
        "{}{thinking}{routed}",
        sanitize_single_line(&app.model_label)
    );
    if available_provider_count(app) > 1
        && let Some(provider) = current_model_provider(app)
    {
        let qualified = format!("({provider}) {right_side_without_provider}");
        if stats_left_width + 2 + crate::display_width(&qualified) <= width {
            return qualified;
        }
    }
    right_side_without_provider
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ThinkingSelection;
    use crate::widgets::equivalence::{test_app, test_tab};
    use crate::widgets::init_test_theme;

    #[test]
    fn subscription_credentials_mark_the_cost() {
        init_test_theme();
        let mut app = test_app();
        let tabs = vec![test_tab(1, "Session 1", crate::RunState::Editing)];
        app.session_usage = Some(crate::SessionUsageTotals {
            cost: 0.123,
            ..Default::default()
        });

        app.subscription_credential = true;
        let lines = footer_lines(&app, &tabs, 0, 80);
        assert!(
            crate::line_text(&lines[1]).contains("$0.123 (sub)"),
            "a subscription credential marks the cost: {:?}",
            crate::line_text(&lines[1])
        );

        app.subscription_credential = false;
        let lines = footer_lines(&app, &tabs, 0, 80);
        assert!(!crate::line_text(&lines[1]).contains("(sub)"));
    }

    #[test]
    fn footer_qualifies_the_model_only_for_multiple_providers_that_fit() {
        let mut app = test_app();
        app.model_label = "gpt-5".to_owned();
        app.current_model_value = Some("openai/gpt-5".to_owned());
        app.thinking_selection = ThinkingSelection::Off;
        app.model_autocomplete_items = vec![
            crate::prompt_model_autocomplete_item("openai", "gpt-5", Some("GPT-5")),
            crate::prompt_model_autocomplete_item("anthropic", "claude", Some("Claude")),
        ];
        assert_eq!(
            footer_model_right(&app, 10, 80),
            "(openai) gpt-5 • thinking off"
        );
        assert_eq!(
            footer_model_right(&app, 75, 80),
            "gpt-5 • thinking off",
            "the qualifier must drop before truncating the model"
        );

        app.model_autocomplete_items.truncate(1);
        assert_eq!(footer_model_right(&app, 10, 80), "gpt-5 • thinking off");
    }

    #[test]
    fn a_routed_model_follows_the_thinking_level() {
        let mut app = test_app();
        app.model_label = "openrouter/auto".to_owned();
        app.thinking_selection = ThinkingSelection::Level(crate::ThinkingLevel::High);
        assert_eq!(footer_model_right(&app, 10, 80), "openrouter/auto • high");

        app.last_routed_model = Some("anthropic/claude-sonnet-4-5".to_owned());
        assert_eq!(
            footer_model_right(&app, 10, 80),
            "openrouter/auto • high → anthropic/claude-sonnet-4-5"
        );

        app.thinking_selection = ThinkingSelection::Unspecified;
        assert_eq!(
            footer_model_right(&app, 10, 80),
            "openrouter/auto → anthropic/claude-sonnet-4-5"
        );
    }

    #[test]
    fn a_long_working_directory_truncates_with_an_unstyled_ellipsis() {
        init_test_theme();
        let app = test_app();
        let mut tab = test_tab(1, "Session 1", crate::RunState::Editing);
        tab.autocomplete_root = Some(PathBuf::from("/workspace/a-very-long-project-name"));
        let tabs = vec![tab];
        let lines = footer_lines(&app, tabs.as_slice(), 0, 20);

        let pwd_text = span_text(&lines[0].spans);
        assert_eq!(pwd_text, "/workspace/a-very...");
        assert_eq!(text::line_width(&lines[0]), 20);
        assert_eq!(
            lines[0].spans.last().map(|span| span.style),
            Some(crate::theme::style(None, None)),
            "the ellipsis keeps the default style the ANSI reset leaves"
        );
    }
}
