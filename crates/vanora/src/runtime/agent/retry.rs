//! Agent-level retry policy, response observation, and retry lifecycle events.

use std::sync::{Arc, Mutex, OnceLock};

use anyhow::Result;
use regex::Regex;
use serde_json::Value;

use crate::runtime::{AgentEvent, ProviderRequestOptions, ProviderResponse};

use super::context::is_context_overflow_error;

/// Agent-level automatic retry policy resolved from session settings.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct RetryPolicy {
    pub max_retries: u32,
    pub base_delay_ms: u64,
    pub max_agent_delay_ms: u64,
}
#[derive(Default)]
pub(super) struct RetryResponseObservation {
    pub(super) response: Option<ProviderResponse>,
    response_hook_failed: bool,
}

#[derive(Clone, Default)]
pub(super) struct RetryResponseObserver(Arc<Mutex<RetryResponseObservation>>);

impl RetryResponseObserver {
    pub(super) fn take(&self) -> RetryResponseObservation {
        std::mem::take(
            &mut *self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    fn record(&self, response: &ProviderResponse) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .response = Some(response.clone());
    }

    fn mark_response_hook_failed(&self) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .response_hook_failed = true;
    }
}

pub(super) fn request_options_with_response_observer(
    options: &ProviderRequestOptions,
    observer: RetryResponseObserver,
) -> ProviderRequestOptions {
    let mut options = options.clone();
    let previous_hook = options.on_response.take();
    options.on_response = Some(Arc::new(move |response, context| {
        observer.record(response);
        let observer = observer.clone();
        let previous_hook = previous_hook.clone();
        Box::pin(async move {
            if let Some(previous_hook) = previous_hook
                && let Err(error) = previous_hook(response, context).await
            {
                observer.mark_response_hook_failed();
                return Err(error);
            }
            Ok(())
        })
    }));
    options
}

pub(super) fn retry_delay_ms(
    error_message: &str,
    source_error: Option<&anyhow::Error>,
    observation: &RetryResponseObservation,
    retry_number: u32,
    policy: RetryPolicy,
) -> Option<u64> {
    let mut error_text = error_message.to_ascii_lowercase();
    if let Some(source_error) = source_error {
        for cause in source_error.chain() {
            let cause = cause.to_string().to_ascii_lowercase();
            if !error_text.contains(&cause) {
                error_text.push(' ');
                error_text.push_str(&cause);
            }
        }
    }
    if observation.response_hook_failed
        || is_context_overflow_error(&error_text, observation.response.as_ref())
        || is_permanent_provider_limit_error(&error_text)
    {
        return None;
    }
    let response = observation.response.as_ref();
    let response_override = response
        .and_then(|response| {
            response
                .headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("x-should-retry"))
        })
        .and_then(
            |(_, value)| match value.trim().to_ascii_lowercase().as_str() {
                "true" => Some(true),
                "false" => Some(false),
                _ => None,
            },
        );
    let retryable_status = response.is_some_and(|response| is_retryable_status(response.status));
    let retryable_transport_error = source_error.is_some_and(|source_error| {
        source_error.chain().any(|cause| {
            cause
                .downcast_ref::<reqwest::Error>()
                .is_some_and(|error| error.is_timeout() || error.is_connect())
        })
    });
    let retryable = match response_override {
        Some(false) => false,
        Some(true) => true,
        None => {
            retryable_status || retryable_transport_error || is_retryable_error_text(&error_text)
        }
    };
    if !retryable || retry_number == 0 || retry_number > policy.max_retries {
        return None;
    }

    let exponent = retry_number.saturating_sub(1).min(63);
    let backoff = policy
        .base_delay_ms
        .saturating_mul(1_u64 << exponent)
        .min(policy.max_agent_delay_ms);
    Some(backoff)
}

pub(super) fn emit_retry_start<F>(
    sink: &mut F,
    attempt: u32,
    max_attempts: u32,
    delay_ms: u64,
    error_message: String,
) -> Result<()>
where
    F: FnMut(AgentEvent) -> Result<()> + ?Sized,
{
    // Pi ends the failed pass before scheduling the retry delay.
    sink(AgentEvent::AgentEnd)?;
    sink(AgentEvent::AutoRetryStart {
        attempt,
        max_attempts,
        delay_ms,
        error_message,
    })
}

pub(super) fn emit_retry_exhausted<F>(
    sink: &mut F,
    attempt: u32,
    final_error: Option<String>,
) -> Result<()>
where
    F: FnMut(AgentEvent) -> Result<()> + ?Sized,
{
    // Pi emits the final failed pass before its post-run retry failure.
    sink(AgentEvent::AgentEnd)?;
    sink(AgentEvent::AutoRetryEnd {
        success: false,
        attempt,
        final_error,
    })
}

pub(super) fn emit_retry_aborted<F>(sink: &mut F, attempt: u32, final_error: &str) -> Result<()>
where
    F: FnMut(AgentEvent) -> Result<()> + ?Sized,
{
    sink(AgentEvent::AutoRetryEnd {
        success: false,
        attempt,
        final_error: Some(final_error.to_owned()),
    })
}

pub(crate) fn is_permanent_provider_limit_error(error_text: &str) -> bool {
    // Mirrors pi-ai's NON_RETRYABLE_PROVIDER_LIMIT_ERROR_PATTERN: subscription,
    // quota, and billing limits reset over hours, so retrying them is pointless.
    // A bare 429 is retryable backoff, not a usage limit; only quota or billing
    // wording marks a goal usage-limited.
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    let pattern = PATTERN.get_or_init(|| {
        Regex::new(concat!(
            r"(?i)gousagelimiterror|freeusagelimiterror",
            r"|monthly usage limit reached|available balance",
            r"|insufficient_quota|out of budget|quota exceeded|billing",
            r"|subscription_sharing_usage_limit_exceeded",
            r"|subscription_sharing_workplace_individual_usage_limit_exceeded",
        ))
        .expect("valid permanent provider limit pattern")
    });
    pattern.is_match(error_text) || contains_numeric_provider_error_code(error_text, 1308)
}

fn is_retryable_status(status: u16) -> bool {
    matches!(status, 429 | 500 | 502 | 503 | 504 | 520 | 524)
}

fn is_retryable_error_text(error_text: &str) -> bool {
    // Mirrors pi-ai's RETRYABLE_PROVIDER_ERROR_PATTERN. Status codes and bare socket
    // codes need word boundaries, which the regex crate cannot express as lookaround,
    // so they are matched separately.
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    let pattern = PATTERN.get_or_init(|| {
        Regex::new(concat!(
            r"overloaded|server_busy|servers are currently busy",
            r"|currently experiencing high demand|model is at capacity",
            r"|rate.?limit|too many requests",
            r"|service.?(?:is.?)?(?:temporarily.?)?unavailable",
            r"|server.?error|internal.?error",
            r"|provider.?returned.?(?:an.?)?error",
            r"|exceeded request buffer limit while retrying upstream",
            r"|unable to forward upstream|upstream.?request.?failed",
            r"|upstream_stream_read_error|stream was interrupted|http/?2 stream failed",
            r"|network.?error|connection.?error|connection.?refused|connection.?lost",
            r"|connection.?closed|other side closed|fetch failed",
            r"|request to \S+ failed, reason:|getaddrinfo",
            r"|connection reset by peer|enotfound|eai_again",
            r"|upstream.?connect|reset before headers|socket hang up",
            r"|socket connection was closed|timed? out|timeout|terminated",
            r"|websocket.?closed|websocket.?error",
            r"|websocket.?connection.?limit.?reached",
            r"|ended without|stream ended before message_stop",
            r"|stream ended before a terminal response event",
            r"|http2 request did not get a response",
            r"|stream disconnected before completion",
            r"|cut short after the reply had begun|pending stream has been canceled",
            r"|retry delay|you can retry your request|try your request again",
            r"|please retry your request|resourceexhausted",
            r"|subscription_sharing_usage_unavailable|subscription_sharing_user_unavailable",
        ))
        .expect("valid retryable provider error pattern")
    });
    pattern.is_match(error_text)
        || [429, 500, 502, 503, 504, 520, 524]
            .into_iter()
            .any(|status| contains_bounded_status(error_text, status))
        || [
            "econnreset",
            "econnaborted",
            "econnrefused",
            "etimedout",
            "epipe",
        ]
        .into_iter()
        .any(|code| contains_bounded_token(error_text, code))
}

/// Whether `token` appears in `text` without adjoining alphanumerics or underscores,
/// standing in for the lookaround boundaries pi-ai's patterns use.
fn contains_bounded_token(text: &str, token: &str) -> bool {
    text.match_indices(token).any(|(start, matched)| {
        let before_is_boundary = text[..start]
            .chars()
            .next_back()
            .is_none_or(|character| !character.is_ascii_alphanumeric() && character != '_');
        let end = start + matched.len();
        let after_is_boundary = text[end..]
            .chars()
            .next()
            .is_none_or(|character| !character.is_ascii_alphanumeric() && character != '_');
        before_is_boundary && after_is_boundary
    })
}

fn contains_bounded_status(error_text: &str, status: u16) -> bool {
    let status = status.to_string();
    error_text.match_indices(&status).any(|(start, matched)| {
        let before_is_boundary = error_text[..start]
            .chars()
            .next_back()
            .is_none_or(|character| !character.is_ascii_alphanumeric());
        let end = start + matched.len();
        let after_is_boundary = error_text[end..]
            .chars()
            .next()
            .is_none_or(|character| !character.is_ascii_alphanumeric());
        before_is_boundary && after_is_boundary
    })
}

fn contains_numeric_provider_error_code(error_text: &str, expected: u32) -> bool {
    let Some(object_start) = error_text.find('{') else {
        return false;
    };
    serde_json::from_str::<Value>(&error_text[object_start..])
        .ok()
        .is_some_and(|details| contains_numeric_code(&details, expected))
}

fn contains_numeric_code(value: &Value, expected: u32) -> bool {
    match value {
        Value::Object(object) => object.iter().any(|(key, value)| {
            (key == "code" && value.as_u64() == Some(u64::from(expected)))
                || contains_numeric_code(value, expected)
        }),
        Value::Array(items) => items
            .iter()
            .any(|item| contains_numeric_code(item, expected)),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_lifecycle_ends_the_pass_before_retry_events() {
        let mut events = Vec::new();
        let mut sink = |event| {
            events.push(match event {
                AgentEvent::AgentEnd => "agent_end",
                AgentEvent::AutoRetryStart { .. } => "auto_retry_start",
                AgentEvent::AutoRetryEnd { success, .. } => {
                    if success {
                        "auto_retry_end_success"
                    } else {
                        "auto_retry_end_failure"
                    }
                }
                _ => "other",
            });
            Ok(())
        };

        emit_retry_start(&mut sink, 1, 3, 2_000, "transient failure".to_owned()).unwrap();
        emit_retry_aborted(&mut sink, 1, "Retry was aborted").unwrap();
        emit_retry_exhausted(&mut sink, 2, Some("final failure".to_owned())).unwrap();

        assert_eq!(
            events,
            [
                "agent_end",
                "auto_retry_start",
                "auto_retry_end_failure",
                "agent_end",
                "auto_retry_end_failure",
            ]
        );
    }

    #[test]
    fn retry_policy_uses_configured_attempts_delay_and_cap() {
        let policy = RetryPolicy {
            max_retries: 4,
            base_delay_ms: 125,
            max_agent_delay_ms: 400,
        };
        let observation = RetryResponseObservation::default();

        assert_eq!(
            retry_delay_ms("429 too many requests", None, &observation, 0, policy),
            None
        );
        assert_eq!(
            retry_delay_ms("429 too many requests", None, &observation, 1, policy),
            Some(125)
        );
        assert_eq!(
            retry_delay_ms("429 too many requests", None, &observation, 2, policy),
            Some(250)
        );
        assert_eq!(
            retry_delay_ms("429 too many requests", None, &observation, 3, policy),
            Some(400)
        );
        assert_eq!(
            retry_delay_ms("429 too many requests", None, &observation, 4, policy),
            Some(400)
        );
        assert_eq!(
            retry_delay_ms("429 too many requests", None, &observation, 5, policy),
            None
        );

        assert_eq!(
            retry_delay_ms(
                "429 too many requests",
                None,
                &observation,
                1,
                RetryPolicy {
                    max_retries: 0,
                    ..policy
                }
            ),
            None
        );
    }

    #[test]
    fn retry_start_reports_the_configured_maximum_attempts() {
        let mut events = Vec::new();
        let mut sink = |event| {
            if let AgentEvent::AutoRetryStart { max_attempts, .. } = event {
                events.push(max_attempts);
            }
            Ok(())
        };

        emit_retry_start(&mut sink, 1, 7, 123, "transient failure".to_owned()).unwrap();

        assert_eq!(events, [7]);
    }

    #[test]
    fn bare_429_is_retryable_and_quota_wording_is_usage_limited() {
        assert!(!is_permanent_provider_limit_error("429 Too Many Requests"));
        assert!(!is_permanent_provider_limit_error(
            "rate limit reached, please retry"
        ));
        assert!(is_permanent_provider_limit_error("quota exceeded"));
        assert!(is_permanent_provider_limit_error("insufficient_quota"));
        assert!(is_permanent_provider_limit_error(
            "billing hard limit reached"
        ));
    }
}
