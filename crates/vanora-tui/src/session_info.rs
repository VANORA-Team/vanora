//! The `/session` info report.

use super::*;

#[derive(Clone, Copy, Default)]
pub(crate) struct SessionUsageTotals {
    pub(crate) input: u64,
    pub(crate) output: u64,
    pub(crate) cache_read: u64,
    pub(crate) cache_write: u64,
    pub(crate) cost: f64,
}

pub(crate) fn session_usage_totals(
    stats: &vanora_core::SessionStatsSnapshot,
) -> SessionUsageTotals {
    SessionUsageTotals {
        input: stats.tokens.input,
        output: stats.tokens.output,
        cache_read: stats.tokens.cache_read,
        cache_write: stats.tokens.cache_write,
        cost: if stats.cost.is_finite() && stats.cost > 0.0 {
            stats.cost
        } else {
            0.0
        },
    }
}

pub(crate) fn append_session_info(
    transcript: &mut Transcript,
    session_name: Option<&str>,
    session_file: Option<&Path>,
    stats: &vanora_core::SessionStatsSnapshot,
) {
    fn line(transcript: &mut Transcript, label: &str, value: &str) {
        transcript.begin_theme_style("dim", None);
        transcript.push_str(label);
        transcript.end_theme_style();
        transcript.push(' ');
        transcript.push_str(value);
        transcript.push('\n');
    }

    if !transcript.is_empty() && !transcript.ends_with('\n') {
        transcript.push('\n');
    }
    transcript.push('\n');
    transcript.begin_theme_style("accent", None);
    transcript.push_str("Session Info");
    transcript.end_theme_style();
    transcript.push_str("\n\n");
    if let Some(name) = session_name.filter(|name| !name.is_empty()) {
        line(transcript, "Name:", &sanitize_single_line(name));
    }
    if let Some(path) = session_file {
        line(
            transcript,
            "File:",
            &sanitize_single_line(&path.display().to_string()),
        );
    } else if let Some(path) = stats.session_file.as_deref() {
        line(transcript, "File:", &sanitize_single_line(path));
    } else {
        line(transcript, "File:", "In-memory");
    }
    if let Some(id) = stats.session_id.as_deref() {
        line(transcript, "ID:", &sanitize_single_line(id));
    }

    transcript.push('\n');
    transcript.begin_theme_style("accent", None);
    transcript.push_str("Messages");
    transcript.end_theme_style();
    transcript.push('\n');
    line(
        transcript,
        "Total:",
        &format_session_integer(stats.total_messages as u64),
    );
    line(
        transcript,
        "User:",
        &format_session_integer(stats.user_messages as u64),
    );
    line(
        transcript,
        "Assistant:",
        &format_session_integer(stats.assistant_messages as u64),
    );
    line(
        transcript,
        "Tools:",
        &format!(
            "{} calls, {} results",
            format_session_integer(stats.tool_calls as u64),
            format_session_integer(stats.tool_results as u64)
        ),
    );

    let prompt_tokens = stats
        .tokens
        .input
        .saturating_add(stats.tokens.cache_read)
        .saturating_add(stats.tokens.cache_write);
    transcript.push('\n');
    transcript.begin_theme_style("accent", None);
    transcript.push_str("Tokens");
    transcript.end_theme_style();
    transcript.push('\n');
    line(transcript, "Input:", &format_session_integer(prompt_tokens));
    if prompt_tokens > 0 && (stats.tokens.cache_read > 0 || stats.tokens.cache_write > 0) {
        let cache_rate = (stats.tokens.cache_read as f64 / prompt_tokens as f64) * 100.0;
        line(
            transcript,
            "  Cached:",
            &format!(
                "{} ({cache_rate:.1}%)",
                format_session_integer(stats.tokens.cache_read)
            ),
        );
        let uncached = stats.tokens.input.saturating_add(stats.tokens.cache_write);
        let written = if stats.tokens.cache_write > 0 {
            format!(
                " ({} written to cache)",
                format_session_integer(stats.tokens.cache_write)
            )
        } else {
            String::new()
        };
        line(
            transcript,
            "  Uncached:",
            &format!("{}{written}", format_session_integer(uncached)),
        );
    }
    line(
        transcript,
        "Output:",
        &format_session_integer(stats.tokens.output),
    );
    line(
        transcript,
        "Total:",
        &format_session_integer(stats.tokens.total),
    );
    if stats.cost.is_finite() && stats.cost > 0.0 {
        transcript.push('\n');
        transcript.begin_theme_style("accent", None);
        transcript.push_str("Cost");
        transcript.end_theme_style();
        transcript.push('\n');
        line(transcript, "Total:", &format!("${:.3}", stats.cost));
        // Ascending `provider/model` order keeps the breakdown stable across runs.
        for (model, cost) in &stats.cost_by_model {
            line(
                transcript,
                &format!("  {}:", sanitize_single_line(model)),
                &format!("${cost:.3}"),
            );
        }
        if stats.cache_rebilled.is_finite() && stats.cache_rebilled > 0.0 {
            line(
                transcript,
                "Cache Re-billed:",
                &format!("${:.3}", stats.cache_rebilled),
            );
        }
    }
    transcript.push('\n');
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

pub(crate) fn format_token_count(count: u64) -> String {
    if count < 1_000 {
        count.to_string()
    } else if count < 10_000 {
        format!("{:.1}k", count as f64 / 1_000.0)
    } else if count < 1_000_000 {
        format!("{}k", count.saturating_add(500) / 1_000)
    } else if count < 10_000_000 {
        format!("{:.1}M", count as f64 / 1_000_000.0)
    } else {
        format!("{}M", count.saturating_add(500_000) / 1_000_000)
    }
}
