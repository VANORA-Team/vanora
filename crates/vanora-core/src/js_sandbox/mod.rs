//! Neutral QuickJS sandbox infrastructure shared by script-executing tools.
//!
//! This module provides isolated QuickJS context setup, CPU/memory limits,
//! worker slot admission, `@options` source header parsing, and output
//! truncation without coupling any higher-level tool domains together.

pub(crate) mod engine;
pub(crate) mod output;
pub(crate) mod pool;

use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::Value;
use tokio::time::{Instant as TokioInstant, sleep_until};

pub(crate) use self::pool::normalize_script_workers;
#[cfg(test)]
use self::pool::parse_script_workers;

pub(crate) const MAX_TOOL_QUEUE: usize = 8;
pub(crate) const MAX_OUTPUT_CHARS: usize = 16 * 1024 * 1024;
pub(crate) const MAX_OUTPUT_ITEMS: usize = 100_000;
pub(crate) const STALLED_CHECK_INTERVAL: Duration = Duration::from_millis(25);
pub(crate) const STALLED_IDLE_GRACE: Duration = Duration::from_millis(500);

const MAX_TIMEOUT_MS: u64 = 2_147_483_647;

pub(crate) struct ParsedSource {
    pub(crate) code: String,
    pub(crate) timeout: Option<Duration>,
    pub(crate) max_output_tokens: usize,
}

pub(crate) async fn until_deadline(deadline: Option<TokioInstant>) {
    match deadline {
        Some(deadline) => sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

pub(crate) fn parse_source(source: &str) -> Result<ParsedSource> {
    if source.trim().is_empty() {
        bail!(
            "Expected JavaScript source text (non-empty). Provide JS only, optionally with a first line `// @options: {{\"max_output_tokens\": 1000}}`."
        );
    }
    let lines = source.split('\n').collect::<Vec<_>>();
    if let Some(line) = lines
        .iter()
        .enumerate()
        .skip(1)
        .find(|(_, line)| line.trim_start().starts_with("// @options:"))
        .map(|(index, _)| index + 1)
    {
        bail!(
            "The // @options: line must be the first line of the input; found one on line {line}"
        );
    }

    let first_line = lines[0].trim_end_matches('\r').trim_start();
    let Some(directive) = first_line.strip_prefix("// @options:") else {
        return Ok(ParsedSource {
            code: source.to_owned(),
            timeout: None,
            max_output_tokens: output::DEFAULT_MAX_OUTPUT_TOKENS,
        });
    };
    let newline = source
        .find('\n')
        .context("The @options line must be followed by JavaScript source on subsequent lines")?;
    let code = &source[newline..];
    if code.trim().is_empty() {
        bail!("The @options line must be followed by JavaScript source on subsequent lines");
    }

    let directive = directive.trim();
    if directive.is_empty() {
        bail!(
            "@options must be a JSON object with supported fields `max_output_tokens` and `timeout_ms`"
        );
    }
    let options: Value = serde_json::from_str(directive).map_err(|error| {
        anyhow::anyhow!(
            "@options must be valid JSON with supported fields `max_output_tokens` and `timeout_ms`: {error}"
        )
    })?;
    let fields = options.as_object().context(
        "@options must be a JSON object with supported fields `max_output_tokens` and `timeout_ms`",
    )?;
    for name in fields.keys() {
        if !matches!(name.as_str(), "max_output_tokens" | "timeout_ms") {
            bail!("@options only supports `max_output_tokens` and `timeout_ms`; got `{name}`");
        }
    }
    let max_output_tokens = match fields.get("max_output_tokens") {
        None => output::DEFAULT_MAX_OUTPUT_TOKENS,
        Some(value) => {
            let value = value
                .as_u64()
                .filter(|value| *value <= 9_007_199_254_740_991)
                .context(
                    "@options field `max_output_tokens` must be a non-negative safe integer",
                )?;
            usize::try_from(value).unwrap_or(usize::MAX)
        }
    };
    let timeout = match fields.get("timeout_ms") {
        None => None,
        Some(value) => {
            let millis = value
                .as_u64()
                .filter(|millis| *millis > 0 && *millis <= MAX_TIMEOUT_MS)
                .context(format!(
                    "@options field `timeout_ms` must be a positive integer up to {MAX_TIMEOUT_MS}"
                ))?;
            Some(Duration::from_millis(millis))
        }
    };

    Ok(ParsedSource {
        code: code.to_owned(),
        timeout,
        max_output_tokens,
    })
}

#[cfg(test)]
mod tests {
    use super::parse_script_workers;

    #[test]
    fn worker_count_parsing_is_bounded() {
        assert_eq!(parse_script_workers("1"), Some(1));
        assert_eq!(parse_script_workers(" 7 "), Some(7));
        assert_eq!(parse_script_workers("16"), Some(16));
        assert_eq!(parse_script_workers("0"), Some(1));
        assert_eq!(parse_script_workers("99"), Some(16));
        assert_eq!(parse_script_workers("nope"), None);
    }
}
