//! Retry timing shared by the HTTP provider adapters.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Result, bail};

/// The SDK-style exponential backoff for retry `retry_index` (zero-based):
/// 0.5s doubling up to 8s, minus up to 25% jitter.
pub(super) fn backoff_delay(retry_index: u32) -> Duration {
    let base_ms = (500.0 * 2_f64.powi(retry_index.min(4) as i32)).min(8_000.0);
    let clock_nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos();
    let jitter_fraction = f64::from(clock_nanos % 250_000_000) / 1_000_000_000.0;
    Duration::from_millis((base_ms * (1.0 - jitter_fraction)).ceil() as u64)
}

/// Sleep for `delay`, failing with `aborted` if `signal` is cancelled first.
pub(super) async fn sleep_unless_aborted(
    delay: Duration,
    signal: Option<&crate::runtime::CancellationToken>,
    aborted: &str,
) -> Result<()> {
    match signal {
        Some(signal) => tokio::select! {
            biased;
            _ = signal.cancelled() => bail!("{aborted}"),
            _ = tokio::time::sleep(delay) => Ok(()),
        },
        None => {
            tokio::time::sleep(delay).await;
            Ok(())
        }
    }
}

/// Milliseconds until the HTTP date in a `Retry-After` header, or zero when
/// it is in the past. Accepts the IMF-fixdate, obsolete RFC 850, and ANSI C
/// asctime formats. Callers trim the header value with their SDK's rules.
pub(crate) fn http_date_delay_ms(value: &str) -> Option<f64> {
    let (day, month, time, year) = if let Some((_, date_and_time)) = value.split_once(", ") {
        let fields = date_and_time.split_ascii_whitespace().collect::<Vec<_>>();
        if fields.first().is_some_and(|date| date.contains('-')) {
            // Obsolete RFC 850: Sunday, 06-Nov-94 08:49:37 GMT.
            if fields.len() != 3 || !fields[2].eq_ignore_ascii_case("GMT") {
                return None;
            }
            let mut date = fields[0].split('-');
            let day = date.next()?.parse::<i64>().ok()?;
            let month = http_date_month(date.next()?)?;
            let short_year = date.next()?.parse::<i64>().ok()?;
            if date.next().is_some() || !(0..=99).contains(&short_year) {
                return None;
            }
            let year = if short_year < 50 {
                2_000 + short_year
            } else {
                1_900 + short_year
            };
            (day, month, fields[1], year)
        } else {
            // IMF-fixdate: Sun, 06 Nov 1994 08:49:37 GMT.
            if fields.len() != 5 || !fields[4].eq_ignore_ascii_case("GMT") {
                return None;
            }
            (
                fields[0].parse::<i64>().ok()?,
                http_date_month(fields[1])?,
                fields[3],
                fields[2].parse::<i64>().ok()?,
            )
        }
    } else {
        // ANSI C asctime: Sun Nov  6 08:49:37 1994.
        let fields = value.split_ascii_whitespace().collect::<Vec<_>>();
        if fields.len() != 5 {
            return None;
        }
        (
            fields[2].parse::<i64>().ok()?,
            http_date_month(fields[1])?,
            fields[3],
            fields[4].parse::<i64>().ok()?,
        )
    };
    let mut time_parts = time.split(':');
    let hour = time_parts.next()?.parse::<i64>().ok()?;
    let minute = time_parts.next()?.parse::<i64>().ok()?;
    let second = time_parts.next()?.parse::<i64>().ok()?;
    let leap_year = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days_in_month = match month {
        2 if leap_year => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    if time_parts.next().is_some()
        || !(1601..=9999).contains(&year)
        || !(1..=days_in_month).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&minute)
        || !(0..=60).contains(&second)
    {
        return None;
    }

    // Days since the Unix epoch for a proleptic Gregorian date; the year is
    // validated as positive above, so plain division is exact.
    let year_adjusted = year - i64::from(month <= 2);
    let era = year_adjusted / 400;
    let year_of_era = year_adjusted - era * 400;
    let shifted_month = month + if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * shifted_month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days_since_epoch = era * 146_097 + day_of_era - 719_468;
    let target_seconds = days_since_epoch * 86_400 + hour * 3_600 + minute * 60 + second;
    let now_seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_secs_f64();
    Some(((target_seconds as f64 - now_seconds).max(0.0)) * 1000.0)
}

fn http_date_month(value: &str) -> Option<i64> {
    Some(match value {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_to_eight_seconds_with_bounded_jitter() {
        for (retry_index, base_ms) in [(0, 500), (1, 1_000), (2, 2_000), (3, 4_000), (4, 8_000)] {
            let delay = backoff_delay(retry_index).as_millis() as u64;
            assert!(
                delay <= base_ms && delay >= base_ms * 3 / 4,
                "retry {retry_index}: {delay}ms"
            );
        }
        assert!(backoff_delay(30) <= Duration::from_millis(8_000));
    }

    #[test]
    fn past_http_dates_in_every_format_mean_no_delay() {
        for value in [
            "Sun, 06 Nov 1994 08:49:37 GMT",
            "Sunday, 06-Nov-94 08:49:37 GMT",
            "Sun Nov  6 08:49:37 1994",
        ] {
            assert_eq!(http_date_delay_ms(value), Some(0.0), "{value}");
        }
    }

    #[test]
    fn future_http_dates_report_the_remaining_time() {
        let delay = http_date_delay_ms("Fri, 31 Dec 9999 23:59:59 GMT").expect("valid date");
        assert!(delay > 0.0);
    }

    #[test]
    fn malformed_http_dates_are_rejected() {
        for value in [
            "",
            "soon",
            "Sun, 31 Feb 2021 00:00:00 GMT",
            "Sun, 06 Nov 1994 08:49:37 UTC",
            "Sun, 06 Foo 1994 08:49:37 GMT",
            "Sun, 06 Nov 1994 24:00:00 GMT",
            "Sun, 06 Nov 1600 08:49:37 GMT",
        ] {
            assert_eq!(http_date_delay_ms(value), None, "{value}");
        }
    }

    #[tokio::test]
    async fn sleep_reports_the_callers_abort_message() {
        let signal = crate::runtime::CancellationToken::new();
        signal.cancel();
        let error = sleep_unless_aborted(Duration::from_secs(60), Some(&signal), "Request aborted")
            .await
            .expect_err("cancelled sleep fails");
        assert_eq!(error.to_string(), "Request aborted");
        sleep_unless_aborted(Duration::ZERO, None, "unused")
            .await
            .expect("uncancelled sleep completes");
    }
}
