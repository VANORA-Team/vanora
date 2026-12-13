//! How much of a subscription plan's usage quota an account has left.
//!
//! Subscription plans meter use in rolling windows (five hours, a week) rather than per token.
//! Providers that serve such plans report each window's use: Anthropic on every response to a
//! subscription request, in its `anthropic-ratelimit-unified-*` headers, and the ChatGPT Codex
//! backend through its `wham/usage` endpoint. A provider that reports neither has no quota to
//! show, and frontends fall back to the session's cost.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One rolling window of a plan: how much of it is used, how long it is, and when it resets.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanQuotaWindow {
    /// The share of the window's allowance already used, from 0 to 100.
    pub used_percent: f64,
    /// The window's length, when the provider says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_minutes: Option<u64>,
    /// When the window resets, in Unix seconds, when the provider says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<i64>,
}

impl PlanQuotaWindow {
    /// The share of the window's allowance still left, from 0 to 100.
    pub fn remaining_percent(&self) -> f64 {
        (100.0 - self.used_percent).clamp(0.0, 100.0)
    }

    /// The window's name by its length, the way the plans' own headers name them: `5h`, `7d`.
    pub fn label(&self) -> String {
        match self.window_minutes {
            Some(minutes) if minutes >= 1_440 && minutes % 1_440 == 0 => {
                format!("{}d", minutes / 1_440)
            }
            Some(minutes) if minutes >= 60 && minutes % 60 == 0 => format!("{}h", minutes / 60),
            Some(minutes) => format!("{minutes}m"),
            None => "plan".to_owned(),
        }
    }
}

/// What an account's plan has left, window by window.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanQuota {
    /// The plan's name, when the provider says (`plus`, `pro`, …).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    pub windows: Vec<PlanQuotaWindow>,
}

impl PlanQuota {
    /// The window closest to running out: the one whose limit the account meets first.
    pub fn tightest(&self) -> Option<&PlanQuotaWindow> {
        self.windows.iter().min_by(|left, right| {
            left.remaining_percent()
                .total_cmp(&right.remaining_percent())
        })
    }
}

/// A finite percentage, clamped to 0..=100.
fn percent(value: f64) -> Option<f64> {
    value.is_finite().then(|| value.clamp(0.0, 100.0))
}

/// The plan quota an Anthropic subscription response reports in its headers, keyed by lowercase
/// name: each window's utilization as a fraction, and its reset in Unix seconds.
pub fn plan_quota_from_headers(headers: &BTreeMap<String, String>) -> Option<PlanQuota> {
    let windows = [("5h", 300), ("7d", 10_080)]
        .into_iter()
        .filter_map(|(window, minutes)| {
            let utilization = headers
                .get(&format!("anthropic-ratelimit-unified-{window}-utilization"))?
                .trim()
                .parse::<f64>()
                .ok()?;
            Some(PlanQuotaWindow {
                used_percent: percent(utilization * 100.0)?,
                window_minutes: Some(minutes),
                resets_at: headers
                    .get(&format!("anthropic-ratelimit-unified-{window}-reset"))
                    .and_then(|reset| reset.trim().parse::<i64>().ok()),
            })
        })
        .collect::<Vec<_>>();
    (!windows.is_empty()).then_some(PlanQuota {
        plan: None,
        windows,
    })
}

/// The first of `keys` an object has, so a field reads the same in its snake and camel case.
fn field<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    keys.iter().find_map(|key| value.get(key))
}

/// One window of a `wham/usage` reply. The backend reports the length in seconds, the Codex
/// protocol in minutes; either names its reset in Unix seconds.
fn codex_window(value: &Value) -> Option<PlanQuotaWindow> {
    let used = field(value, &["used_percent", "usedPercent"])?.as_f64()?;
    let window_minutes = field(value, &["limit_window_seconds", "limitWindowSeconds"])
        .and_then(Value::as_u64)
        .map(|seconds| seconds.div_ceil(60))
        .or_else(|| {
            field(
                value,
                &[
                    "window_duration_mins",
                    "windowDurationMins",
                    "window_minutes",
                ],
            )
            .and_then(Value::as_u64)
        });
    Some(PlanQuotaWindow {
        used_percent: percent(used)?,
        window_minutes,
        resets_at: field(value, &["reset_at", "resetAt", "resets_at", "resetsAt"])
            .and_then(Value::as_i64),
    })
}

/// The plan quota a ChatGPT Codex `wham/usage` reply reports: the plan and its primary (5h) and
/// secondary (weekly) windows.
pub fn plan_quota_from_codex_usage(body: &Value) -> Option<PlanQuota> {
    let limits = field(
        body,
        &["rate_limit", "rateLimit", "rate_limits", "rateLimits"],
    )?;
    let windows = [
        ["primary_window", "primaryWindow", "primary"],
        ["secondary_window", "secondaryWindow", "secondary"],
    ]
    .iter()
    .filter_map(|keys| field(limits, keys).and_then(codex_window))
    .collect::<Vec<_>>();
    (!windows.is_empty()).then(|| PlanQuota {
        plan: field(body, &["plan_type", "planType"])
            .and_then(Value::as_str)
            .filter(|plan| !plan.is_empty())
            .map(str::to_owned),
        windows,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn anthropic_subscription_headers_give_both_windows() {
        let headers = BTreeMap::from([
            (
                "anthropic-ratelimit-unified-5h-utilization".to_owned(),
                "0.23".to_owned(),
            ),
            (
                "anthropic-ratelimit-unified-5h-reset".to_owned(),
                "1764000000".to_owned(),
            ),
            (
                "anthropic-ratelimit-unified-7d-utilization".to_owned(),
                "0.61".to_owned(),
            ),
        ]);
        let quota = plan_quota_from_headers(&headers).expect("a quota");
        assert_eq!(quota.windows.len(), 2);
        assert_eq!(quota.windows[0].label(), "5h");
        assert!((quota.windows[0].remaining_percent() - 77.0).abs() < 1e-9);
        assert_eq!(quota.windows[0].resets_at, Some(1_764_000_000));
        let tightest = quota.tightest().expect("a tightest window");
        assert_eq!(tightest.label(), "7d");
        assert!((tightest.remaining_percent() - 39.0).abs() < 1e-9);

        assert_eq!(
            plan_quota_from_headers(&BTreeMap::new()),
            None,
            "an API-key response reports no plan"
        );
    }

    #[test]
    fn a_codex_usage_reply_gives_the_plan_and_its_windows() {
        let backend = json!({
            "plan_type": "plus",
            "rate_limit": {
                "allowed": true,
                "primary_window": {
                    "used_percent": 12,
                    "limit_window_seconds": 18000,
                    "reset_at": 1764003600
                },
                "secondary_window": {
                    "used_percent": 4.5,
                    "limit_window_seconds": 604800,
                    "reset_at": 1764500000
                }
            }
        });
        let quota = plan_quota_from_codex_usage(&backend).expect("a quota");
        assert_eq!(quota.plan.as_deref(), Some("plus"));
        assert_eq!(
            quota
                .windows
                .iter()
                .map(PlanQuotaWindow::label)
                .collect::<Vec<_>>(),
            ["5h", "7d"]
        );
        assert_eq!(
            quota.tightest().map(PlanQuotaWindow::label).as_deref(),
            Some("5h")
        );
        assert_eq!(quota.windows[0].resets_at, Some(1_764_003_600));

        // The Codex protocol's own shape names the same fields in camel case and minutes.
        let protocol = json!({
            "rateLimits": {
                "primary": {"usedPercent": 150.0, "windowDurationMins": 300, "resetsAt": 1}
            }
        });
        let quota = plan_quota_from_codex_usage(&protocol).expect("a quota");
        assert_eq!(
            quota.windows[0].remaining_percent(),
            0.0,
            "clamped to nothing left"
        );
        assert_eq!(quota.windows[0].label(), "5h");

        assert_eq!(
            plan_quota_from_codex_usage(&json!({"plan_type": "free"})),
            None
        );
    }
}
