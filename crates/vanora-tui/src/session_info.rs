//! The `/session` page: the session's identity, its plan quota and context as progress bars, its
//! conversation and its tokens and spend, shown in place of the transcript until Esc closes it,
//! like the other pages, and never written into the conversation.

use super::*;

/// What the `/session` page shows: the session's identity and statistics as last read.
#[derive(Clone, Debug, Default)]
pub(crate) struct SessionPage {
    pub(crate) name: Option<String>,
    pub(crate) file: Option<PathBuf>,
    /// The statistics read; `None` while they load or when reading them failed.
    pub(crate) stats: Option<vanora_core::runtime::SessionStatsSnapshot>,
    pub(crate) error: Option<String>,
}

impl App {
    /// Shows the `/session` page in place of the transcript, with what it last read until the
    /// fresh read arrives.
    pub(crate) fn open_session_page(&mut self) {
        self.show_info_page = true;
        self.info_page_scroll_from_bottom = 0;
        self.show_todos = false;
        let page = self.session_page.get_or_insert_with(SessionPage::default);
        page.error = None;
        self.status = "Session · ↑/↓ scroll · Esc close".to_owned();
    }

    /// Takes a finished `/session` read: the statistics fill the page and the spend the band
    /// shows; an error is shown on the page instead.
    pub(crate) fn finish_session_page(
        &mut self,
        name: Option<String>,
        file: Option<PathBuf>,
        stats: Option<vanora_core::runtime::SessionStatsSnapshot>,
        error: Option<String>,
    ) {
        match (stats, error) {
            (Some(stats), None) => {
                self.apply_context_usage(&stats);
                self.session_cost = session_cost(&stats);
                self.session_page = Some(SessionPage {
                    name,
                    file,
                    stats: Some(stats),
                    error: None,
                });
            }
            (_, error) => {
                let error = sanitize_single_line(
                    &error.unwrap_or_else(|| "the server returned no statistics".to_owned()),
                );
                self.status = format!("Could not read session information: {error}");
                self.session_page
                    .get_or_insert_with(SessionPage::default)
                    .error = Some(error);
            }
        }
    }
}

/// The session's spend for the status band, or nothing when the statistics carry no usable
/// amount.
pub(crate) fn session_cost(stats: &vanora_core::runtime::SessionStatsSnapshot) -> f64 {
    if stats.cost.is_finite() && stats.cost > 0.0 {
        stats.cost
    } else {
        0.0
    }
}

/// The columns a page row's label takes, so the values line up.
const LABEL_WIDTH: usize = 13;
/// The narrowest and widest a progress bar on the page gets.
const BAR_MIN: usize = 10;
const BAR_MAX: usize = 32;

/// A section heading: a dim bullet and the title in bold.
fn heading(title: &str, note: Option<Span<'static>>) -> Line<'static> {
    let mut spans = vec![
        text::span(theme::fg("dim"), "•"),
        text::plain(" "),
        text::span(
            theme::fg("text").add_modifier(Modifier::BOLD),
            title.to_owned(),
        ),
    ];
    if let Some(note) = note {
        spans.push(text::span(theme::fg("dim"), " · "));
        spans.push(note);
    }
    text::line(spans)
}

/// A row of a section: the tree mark on its first row, the dim label, then `value`.
fn row(first: bool, label: &str, value: Vec<Span<'static>>) -> Line<'static> {
    let mut spans = vec![
        if first {
            text::span(theme::fg("dim"), "  └ ")
        } else {
            text::plain("    ")
        },
        text::span(theme::fg("dim"), format!("{label:<LABEL_WIDTH$}")),
    ];
    spans.extend(value);
    text::line(spans)
}

fn value(token: &str, content: impl Into<String>) -> Span<'static> {
    text::span(theme::fg(token), content.into())
}

/// A progress bar `width` columns wide, `filled` of it (0 to 1) in `token`, the rest in the
/// rule colour.
fn bar(filled: f64, width: usize, token: &str) -> Vec<Span<'static>> {
    let used = ((width as f64) * filled.clamp(0.0, 1.0)).round() as usize;
    let used = used.min(width);
    vec![
        text::span(theme::fg(token), "━".repeat(used)),
        text::span(theme::fg("borderMuted"), "─".repeat(width - used)),
        text::plain("  "),
    ]
}

/// The colour a share left of an allowance reads in: red when nearly gone, yellow when low.
fn remaining_token(left: f64) -> &'static str {
    if left <= 10.0 {
        "error"
    } else if left <= 30.0 {
        "warning"
    } else {
        "success"
    }
}

/// The `/session` page at `width` columns: the session, its plan quota and context as progress
/// bars, the conversation, the tokens and the spend. While the statistics load, or when reading
/// them failed, the page says so under the session's name.
pub(crate) fn render_session_panel(app: &App, width: usize) -> Vec<Line<'static>> {
    let page = app.session_page.clone().unwrap_or_default();
    // The bars take what the label and the text after them leave, within bounds.
    let bar_width = width
        .saturating_sub(4 + LABEL_WIDTH + 34)
        .clamp(BAR_MIN, BAR_MAX);
    let mut lines = Vec::new();

    // The session: its name, identity, file and model.
    lines.push(heading("Session", None));
    let name = page
        .name
        .clone()
        .or_else(|| app.session_name.clone())
        .filter(|name| !name.trim().is_empty());
    let mut rows = vec![(
        "Name",
        vec![match name {
            Some(name) => value("text", sanitize_single_line(&name)),
            None => value("muted", "unnamed · /rename names it"),
        }],
    )];
    if let Some(id) = page
        .stats
        .as_ref()
        .and_then(|stats| stats.session_id.as_deref())
    {
        rows.push(("ID", vec![value("text", sanitize_single_line(id))]));
    }
    let file = page
        .file
        .as_ref()
        .map(|path| path.display().to_string())
        .or_else(|| page.stats.as_ref()?.session_file.clone());
    rows.push((
        "File",
        vec![match file {
            Some(file) => value("muted", sanitize_single_line(&file)),
            None => value("muted", "kept in memory, not saved"),
        }],
    ));
    let model = app
        .current_model_value
        .as_deref()
        .map_or_else(|| sanitize_single_line(&app.model_label), model_value_label);
    rows.push(("Model", vec![value("text", model)]));
    for (index, (label, spans)) in rows.into_iter().enumerate() {
        lines.push(row(index == 0, label, spans));
    }

    if let Some(error) = &page.error {
        lines.push(text::line(Vec::new()));
        lines.push(text::line(vec![
            text::plain("  "),
            value(
                "error",
                format!("Could not read session information: {error}"),
            ),
        ]));
        return lines;
    }
    let Some(stats) = page.stats.as_ref() else {
        lines.push(text::line(Vec::new()));
        lines.push(text::line(vec![
            text::plain("  "),
            text::span(
                theme::fg("dim").add_modifier(Modifier::ITALIC),
                "Reading session information…",
            ),
        ]));
        return lines;
    };

    // The plan's quota, one bar per window, filled with what is used, when the provider reports
    // it.
    if let Some(quota) = app
        .plan_quota
        .as_ref()
        .filter(|quota| !quota.windows.is_empty())
    {
        lines.push(text::line(Vec::new()));
        let plan = quota
            .plan
            .as_deref()
            .map(|plan| value("muted", sanitize_single_line(plan)));
        lines.push(heading("Plan quota", plan));
        let now = i64::try_from(unix_now_ms() / 1_000).unwrap_or(i64::MAX);
        for (index, window) in quota.windows.iter().enumerate() {
            let left = window.remaining_percent();
            let token = remaining_token(left);
            let mut spans = bar(window.used_percent / 100.0, bar_width, token);
            spans.push(value(token, format!("{left:.0}% left")));
            if let Some(resets_at) = window.resets_at {
                spans.push(value(
                    "muted",
                    format!(
                        " · resets in {}",
                        format_reset_in(resets_at.saturating_sub(now))
                    ),
                ));
            }
            let label = if window.window_minutes.is_some() {
                format!("{} window", window.label())
            } else {
                let name = quota
                    .plan
                    .as_deref()
                    .map(sanitize_single_line)
                    .filter(|plan| !plan.is_empty())
                    .unwrap_or_else(|| "Plan".to_owned());
                if display_width(&name) >= LABEL_WIDTH {
                    format!("{name} ")
                } else {
                    name
                }
            };
            lines.push(row(index == 0, &label, spans));
        }
    }

    // The context, as full as the last request left it.
    lines.push(text::line(Vec::new()));
    lines.push(heading("Context", None));
    let mut in_use = match app.context_percent {
        Some(percent) => {
            let token = if percent > 90.0 {
                "error"
            } else if percent > 70.0 {
                "warning"
            } else {
                "borderAccent"
            };
            let mut spans = bar(percent / 100.0, bar_width, token);
            spans.push(value("text", format!("{percent:.0}%")));
            spans
        }
        None => vec![value("muted", "not reported yet")],
    };
    if let Some(window) = app.context_window {
        in_use.push(value(
            "muted",
            format!(" of {} tokens", format_session_tokens(window)),
        ));
    }
    lines.push(row(true, "In use", in_use));
    lines.push(row(
        false,
        "Compaction",
        vec![value(
            "muted",
            if app.auto_compaction_enabled {
                "automatic · /compact compacts now"
            } else {
                "manual · /compact compacts now"
            },
        )],
    ));

    // The conversation.
    lines.push(text::line(Vec::new()));
    lines.push(heading("Conversation", None));
    lines.push(row(
        true,
        "Messages",
        vec![
            value("text", format_session_integer(stats.total_messages as u64)),
            value(
                "muted",
                format!(
                    " · {} from you · {} from the agent",
                    format_session_integer(stats.user_messages as u64),
                    format_session_integer(stats.assistant_messages as u64)
                ),
            ),
        ],
    ));
    lines.push(row(
        false,
        "Tools",
        vec![
            value("text", format_session_integer(stats.tool_calls as u64)),
            value(
                "muted",
                format!(
                    " calls · {} results",
                    format_session_integer(stats.tool_results as u64)
                ),
            ),
        ],
    ));

    // The tokens: the prompt with the share the cache served, then the output.
    lines.push(text::line(Vec::new()));
    lines.push(heading("Tokens", None));
    let tokens = &stats.tokens;
    let prompt = tokens.prompt();
    let mut prompt_spans = vec![value("text", format_session_tokens(prompt))];
    if let Some(rate) = stats.cache_hit_rate() {
        prompt_spans.push(value(
            "muted",
            format!(
                " · {} from the cache ({})",
                format_session_tokens(tokens.cache_read),
                crate::format_cache_rate(rate)
            ),
        ));
        let covered = stats.cache_by_model.values().fold(0_u64, |sum, usage| {
            sum.saturating_add(usage.reported_prompt)
        });
        if covered > 0 && covered < prompt {
            prompt_spans.push(value(
                "muted",
                format!(" · {} reported", format_session_tokens(covered)),
            ));
        }
    } else if !stats.cache_by_model.is_empty() {
        prompt_spans.push(value("muted", " · cache use not reported"));
    }
    lines.push(row(true, "Prompt", prompt_spans));
    if tokens.cache_write > 0 {
        lines.push(row(
            false,
            "Cache write",
            vec![value("text", format_session_tokens(tokens.cache_write))],
        ));
    }
    lines.push(row(
        false,
        "Output",
        vec![value("text", format_session_tokens(tokens.output))],
    ));
    lines.push(row(
        false,
        "Total",
        vec![value("text", format_session_tokens(tokens.total))],
    ));

    for (title, group) in [
        ("Cache by model", &stats.cache_by_model),
        ("Cache by source", &stats.cache_by_source),
    ] {
        if group.len() <= 1 {
            continue;
        }
        lines.push(text::line(Vec::new()));
        lines.push(heading(title, Some(value("muted", "read / prompt"))));
        for (label, usage) in group {
            let read = if usage.known_read {
                format_session_tokens(usage.read)
            } else {
                "?".into()
            };
            lines.push(text::line(vec![
                value("dim", format!("  {}  ", sanitize_single_line(label))),
                value(
                    "text",
                    format!("{read} / {}", format_session_tokens(usage.prompt)),
                ),
            ]));
        }
    }
    // The spend, by model in ascending `provider/model` order so it reads the same every time.
    if stats.cost.is_finite() && stats.cost > 0.0 {
        lines.push(text::line(Vec::new()));
        lines.push(heading(
            "Cost",
            Some(value("warning", format!("${:.3}", stats.cost))),
        ));
        let models = stats
            .cost_by_model
            .iter()
            .map(|(model, cost)| (sanitize_single_line(model), *cost))
            .collect::<Vec<_>>();
        let label_width = models
            .iter()
            .map(|(model, _)| display_width(model))
            .chain(std::iter::once(display_width("Cache re-billed")))
            .max()
            .unwrap_or(0);
        let mut cost_rows = models;
        if stats.cache_rebilled.is_finite() && stats.cache_rebilled > 0.0 {
            cost_rows.push(("Cache re-billed".to_owned(), stats.cache_rebilled));
        }
        for (index, (label, cost)) in cost_rows.into_iter().enumerate() {
            lines.push(text::line(vec![
                if index == 0 {
                    text::span(theme::fg("dim"), "  └ ")
                } else {
                    text::plain("    ")
                },
                text::span(
                    theme::fg("dim"),
                    format!(
                        "{label}{}",
                        " ".repeat(label_width.saturating_sub(display_width(&label)) + 2)
                    ),
                ),
                value("text", format!("${cost:.3}")),
            ]));
        }
    }
    lines
}

pub(crate) fn format_session_integer(value: u64) -> String {
    let digits = value.to_string();
    let mut groups = digits
        .as_bytes()
        .rchunks(3)
        .map(|chunk| std::str::from_utf8(chunk).unwrap_or_default())
        .collect::<Vec<_>>();
    groups.reverse();
    groups.join(",")
}

/// A token count for the `/session` page: exact under a thousand, then in the largest of K, M
/// and B it reaches, to three significant digits with trailing zeros dropped (`1.23K`, `45.6M`,
/// `1.5B`, `200K`), so a long session's totals read at a glance.
pub(crate) fn format_session_tokens(count: u64) -> String {
    const UNITS: [(u64, &str); 3] = [(1_000, "K"), (1_000_000, "M"), (1_000_000_000, "B")];
    let Some(mut index) = UNITS.iter().rposition(|&(scale, _)| count >= scale) else {
        return count.to_string();
    };
    loop {
        let (scale, suffix) = UNITS[index];
        // Two decimals under ten units, one under a hundred, none above: three significant
        // digits whatever the size.
        let decimals: u32 = match count / scale {
            0..=9 => 2,
            10..=99 => 1,
            _ => 0,
        };
        let factor = 10_u128.pow(decimals);
        let scale = u128::from(scale);
        // Integer arithmetic rounds half up exactly, where floats would misround counts that
        // sit on a half.
        let rounded = (u128::from(count) * factor + scale / 2) / scale;
        // A count that rounds up to a thousand of one unit reads as one of the next, so
        // 999,999 is `1M` rather than `1000K`. Past the last unit the whole part just grows.
        if rounded >= 1_000 * factor && index + 1 < UNITS.len() {
            index += 1;
            continue;
        }
        let whole = format_session_integer(u64::try_from(rounded / factor).unwrap_or(u64::MAX));
        let fraction = format!("{:0width$}", rounded % factor, width = decimals as usize);
        let fraction = fraction.trim_end_matches('0');
        return if fraction.is_empty() {
            format!("{whole}{suffix}")
        } else {
            format!("{whole}.{fraction}{suffix}")
        };
    }
}

pub(crate) fn format_token_count(count: u64) -> String {
    if count < 1_000 {
        count.to_string()
    } else if count < 10_000 {
        format!("{:.1}k", count as f64 / 1_000.0)
    } else if count < 1_000_000 {
        format!("{}k", count.saturating_add(500) / 1_000)
    } else if count < 10_000_000 {
        // Keep one decimal for whole tenths, but distinguish 1.05M from 1.1M.
        let hundredths = (count + 5_000) / 10_000;
        let whole = hundredths / 100;
        let fraction = hundredths % 100;
        if fraction.is_multiple_of(10) {
            format!("{whole}.{}M", fraction / 10)
        } else {
            format!("{whole}.{fraction:02}M")
        }
    } else {
        format!("{}M", count.saturating_add(500_000) / 1_000_000)
    }
}
