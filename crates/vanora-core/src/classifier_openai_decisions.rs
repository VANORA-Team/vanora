//! OpenAI's structured Decisions API classifier adapter.

use std::{
    collections::{BTreeMap, hash_map::RandomState},
    hash::{BuildHasher, Hash, Hasher},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use indexmap::IndexMap;
use reqwest::{StatusCode, Url, header::HeaderMap};
use serde_json::{Map, Value, json};

use crate::classifier::{
    ClassifierAnswer, ClassifierApi, ClassifierContext, ClassifierModel, ClassifierOptions,
    ClassifierProvider, ClassifierQuestion, ClassifierResult, ClassifierSignal,
    ClassifierStopReason, aborted_result, identity_headers, js_order_classifier_value,
    js_ordered_entries, js_ordered_indexmap, parse_usage,
};
use crate::classifier_transport::{
    ClassifierRequestErrorKind, post_classifier_json, prepare_classifier_payload,
};

const LABEL: &str = "OpenAI Decisions";
const MAX_IMAGES: usize = 128;
const MAX_ERROR_BODY_CHARS: usize = 4000;
const DEFAULT_MAX_RETRIES: u32 = 2;
const DEFAULT_MAX_RETRY_DELAY: Duration = Duration::from_secs(60);

/// Classifies structured state through OpenAI's `/decisions` endpoint.
#[derive(Clone, Copy, Debug, Default)]
pub struct OpenAiDecisionsClassifier;

impl ClassifierProvider for OpenAiDecisionsClassifier {
    fn classify<'a>(
        &'a self,
        model: &'a ClassifierModel,
        context: &'a ClassifierContext,
        options: &'a ClassifierOptions,
    ) -> crate::classifier::ClassifierFuture<'a> {
        let request_timestamp = now_ms();
        Box::pin(async move {
            let mut result = empty_result(model, request_timestamp);
            match classify_request(model, context, options).await {
                Ok(body) => {
                    if let Some(object) = body.as_object() {
                        result.response_id = object
                            .get("id")
                            .and_then(Value::as_str)
                            .filter(|id| !id.is_empty())
                            .map(str::to_owned);
                        // Keep provider usage even when a later answer validation fails.
                        result.usage = parse_usage(object.get("usage"), model);
                        match parse_answers(object.get("answers"), context) {
                            Ok(answers) => result.answers = answers,
                            Err(error) => {
                                result.stop_reason = ClassifierStopReason::Error;
                                result.error_message = Some(error);
                            }
                        }
                    } else {
                        result.stop_reason = ClassifierStopReason::Error;
                        result.error_message =
                            Some(format!("{LABEL} returned an unexpected response"));
                    }
                }
                Err(error) => {
                    if options
                        .signal
                        .as_ref()
                        .is_some_and(ClassifierSignal::is_aborted)
                    {
                        let mut result = aborted_result(model);
                        result.timestamp = request_timestamp;
                        result.error_message = Some(error);
                        return result;
                    }
                    result.stop_reason = ClassifierStopReason::Error;
                    result.error_message = Some(error);
                }
            }
            result
        })
    }
}

async fn classify_request(
    model: &ClassifierModel,
    context: &ClassifierContext,
    options: &ClassifierOptions,
) -> Result<Value, String> {
    if model.api != ClassifierApi::OpenAiDecisions {
        return Err(format!(
            "Unsupported classifier API: {}",
            model.api.as_str()
        ));
    }
    let request_model = copilot_decisions_model(model);
    let endpoint = endpoint(&request_model.base_url)?;
    let input = wire_input(context)?;
    let questions = wire_questions(&context.questions);
    let payload = json!({
        "model": request_model.id,
        "input": input,
        "questions": questions,
    });
    let api_key = options
        .api_key
        .as_deref()
        .filter(|key| !key.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| format!("No API key for provider: {}", model.provider))?;
    // Pi runs onPayload before constructing Fetch's request headers. Keep malformed headers
    // from preventing the hook from observing the logical request.
    let payload = prepare_classifier_payload(&request_model, options, payload)
        .await
        .map_err(|error| error.message)?;
    let headers = request_headers(
        &request_model,
        options,
        &api_key,
        !context.images.is_empty(),
    )?;
    // Share the runtime's default client so repeated classifications reuse
    // warm connections instead of paying a TLS handshake each time.
    let client = crate::provider::http_client::shared_default_client()
        .map_err(|error| format!("build {LABEL} HTTP client: {error}"))?;

    let max_retries = options.max_retries.unwrap_or(DEFAULT_MAX_RETRIES);
    let mut retry_index = 0;
    loop {
        let error = match post_classifier_json(
            &client,
            LABEL,
            endpoint.as_str(),
            &headers,
            &request_model,
            options,
            &payload,
        )
        .await
        {
            Ok(body) => return Ok(body),
            Err(error) if error.kind == ClassifierRequestErrorKind::HttpStatus => error,
            Err(error) if error.kind == ClassifierRequestErrorKind::Timeout => {
                let message = error.message;
                if retry_index >= max_retries {
                    return Err(message);
                }
                pause_before_retry(
                    retry_index,
                    None,
                    options.max_retry_delay,
                    &message,
                    options.signal.as_ref(),
                )
                .await?;
                retry_index += 1;
                continue;
            }
            Err(error) => return Err(error.message),
        };
        let response = error
            .response
            .ok_or_else(|| format!("{LABEL} returned an HTTP error without response metadata"))?;
        let status = StatusCode::from_u16(response.status)
            .map_err(|error| format!("invalid {LABEL} response status: {error}"))?;
        let retry_after = retry_after(&response.headers);
        let should_retry = response.headers.get("x-should-retry").cloned();
        let body_text = error.body.unwrap_or_default();

        if status == StatusCode::GATEWAY_TIMEOUT {
            return Err(format!(
                "{LABEL} error (504): the request timed out at the gateway. Very large inputs (above roughly 600K tokens) currently exceed its time limit."
            ));
        }

        let message = format_http_error(status, &body_text);
        let retryable = match should_retry.as_deref() {
            Some("true") => true,
            Some("false") => false,
            _ => is_retryable(status),
        };
        if retry_index >= max_retries || !retryable {
            return Err(message);
        }
        let provider_error_message = format!("{LABEL} returned {}", status.as_u16());
        pause_before_retry(
            retry_index,
            retry_after,
            options.max_retry_delay,
            &provider_error_message,
            options.signal.as_ref(),
        )
        .await?;
        retry_index += 1;
    }
}

fn empty_result(model: &ClassifierModel, timestamp: u64) -> ClassifierResult {
    ClassifierResult {
        api: model.api,
        provider: model.provider.clone(),
        model: model.id.clone(),
        answers: IndexMap::new(),
        response_id: None,
        usage: None,
        stop_reason: ClassifierStopReason::Stop,
        error_message: None,
        timestamp,
    }
}

fn copilot_decisions_model(model: &ClassifierModel) -> ClassifierModel {
    let mut resolved = model.clone();
    if resolved.provider == "github-copilot" {
        let trimmed = resolved.base_url.trim_end_matches('/');
        if !trimmed.ends_with("/v1") {
            resolved.base_url = format!("{trimmed}/v1");
        }
    }
    resolved
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(u64::MAX as u128) as u64)
        .unwrap_or_default()
}

fn endpoint(base_url: &str) -> Result<Url, String> {
    let base = base_url.trim_end_matches('/');
    let base = Url::parse(&format!("{base}/"))
        .map_err(|error| format!("invalid {LABEL} base URL: {error}"))?;
    if base.scheme() != "http" && base.scheme() != "https" {
        return Err(format!("{LABEL} base URL must use http or https"));
    }
    base.join("decisions")
        .map_err(|error| format!("invalid {LABEL} endpoint: {error}"))
}

fn request_headers(
    model: &ClassifierModel,
    options: &ClassifierOptions,
    api_key: &str,
    has_images: bool,
) -> Result<HeaderMap, String> {
    let mut headers = HeaderMap::new();
    let mut identity = identity_headers(model, options.identity.as_ref());
    let host = Url::parse(&model.base_url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned));
    // Pi's identity helper matches these providers by URL hostname, not substring.
    if model.provider != "nvidia" && host.as_deref() != Some("integrate.api.nvidia.com") {
        identity.retain(|name, _| !name.eq_ignore_ascii_case("x-billing-invoke-origin"));
    }
    if model.provider != "opencode"
        && model.provider != "opencode-go"
        && host.as_deref() != Some("opencode.ai")
    {
        identity.retain(|name, _| !name.eq_ignore_ascii_case("x-opencode-client"));
    }
    for (name, value) in identity {
        insert_header(&mut headers, &name, &value)?;
    }
    insert_header(&mut headers, "authorization", &format!("Bearer {api_key}"))?;
    insert_header(&mut headers, "content-type", "application/json")?;
    for (name, value) in &model.headers {
        insert_header(&mut headers, name, value)?;
    }
    if model.provider == "github-copilot" && has_images {
        insert_header(&mut headers, "Copilot-Vision-Request", "true")?;
    }
    for (name, value) in &options.headers {
        if let Some(value) = value {
            insert_header(&mut headers, name, value)?;
        } else {
            remove_header(&mut headers, name)?;
        }
    }
    Ok(headers)
}

fn insert_header(headers: &mut HeaderMap, name: &str, value: &str) -> Result<(), String> {
    let name = reqwest::header::HeaderName::from_bytes(name.as_bytes())
        .map_err(|error| format!("invalid request header name: {error}"))?;
    let value = reqwest::header::HeaderValue::from_str(value)
        .map_err(|error| format!("invalid value for request header {name}: {error}"))?;
    headers.insert(name, value);
    Ok(())
}

fn remove_header(headers: &mut HeaderMap, name: &str) -> Result<(), String> {
    let name = reqwest::header::HeaderName::from_bytes(name.as_bytes())
        .map_err(|error| format!("invalid request header name: {error}"))?;
    headers.remove(name);
    Ok(())
}

fn wire_input(context: &ClassifierContext) -> Result<Value, String> {
    let state = serde_json::to_string(&js_order_classifier_value(Value::Object(
        context.state.clone(),
    )))
    .map_err(|error| format!("serialize {LABEL} classifier state: {error}"))?;
    if context.images.is_empty() {
        return Ok(Value::String(state));
    }
    if context.images.len() > MAX_IMAGES {
        return Err(format!(
            "{LABEL} accepts at most {MAX_IMAGES} images, got {}",
            context.images.len()
        ));
    }

    let mut content = Vec::with_capacity(context.images.len() + 1);
    content.push(json!({"type": "input_text", "text": state}));
    for image in &context.images {
        content.push(json!({
            "type": "input_image",
            "image_url": format!("data:{};base64,{}", image.mime_type, image.data)
        }));
    }
    Ok(json!([{
        "role": "user",
        "content": content
    }]))
}

fn wire_questions(questions: &IndexMap<String, ClassifierQuestion>) -> Vec<Value> {
    js_ordered_entries(questions.iter())
        .into_iter()
        .map(|(name, question)| match question {
            ClassifierQuestion::Bool {
                instructions,
                criteria,
            } => {
                let meanings = [
                    (!criteria.when_true.is_empty())
                        .then(|| format!("True means: {}", criteria.when_true)),
                    (!criteria.when_false.is_empty())
                        .then(|| format!("False means: {}", criteria.when_false)),
                ]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>();
                let instructions = if meanings.is_empty() {
                    instructions.clone()
                } else {
                    format!("{}\n\n{}", instructions, meanings.join("\n"))
                };
                json!({
                    "type": "predicate",
                    "name": name,
                    "instructions": instructions
                })
            }
            ClassifierQuestion::Choice {
                instructions,
                criteria,
            } => json!({
                "type": "choice",
                "name": name,
                "instructions": instructions,
                "choices": js_ordered_entries(criteria.iter()).into_iter().map(|(value, description)| {
                    if description.is_empty() {
                        json!({"value": value})
                    } else {
                        json!({"value": value, "description": description})
                    }
                }).collect::<Vec<_>>()
            }),
            ClassifierQuestion::Score {
                instructions,
                criteria,
            } => json!({
                "type": "score",
                "name": name,
                "instructions": instructions,
                "levels": criteria.iter().map(|label| json!({"label": label})).collect::<Vec<_>>()
            }),
        })
        .collect()
}

fn parse_answers(
    value: Option<&Value>,
    context: &ClassifierContext,
) -> Result<IndexMap<String, ClassifierAnswer>, String> {
    let values = value
        .and_then(Value::as_array)
        .ok_or_else(|| format!("{LABEL} returned an unexpected response"))?;
    let mut by_name = BTreeMap::<String, &Map<String, Value>>::new();
    for answer in values {
        if let (Some(name), Some(answer)) = (
            answer.get("name").and_then(Value::as_str),
            answer.as_object(),
        ) {
            by_name.insert(name.to_owned(), answer);
        }
    }

    let mut answers = IndexMap::new();
    for (id, question) in js_ordered_entries(context.questions.iter()) {
        let answer = by_name
            .get(id)
            .copied()
            .ok_or_else(|| format!("{LABEL} did not return an answer for {id}"))?;
        let answer_type = answer.get("type").and_then(Value::as_str);
        if answer_type == Some("refusal") {
            return Err(format!("{LABEL} refused to answer {id}"));
        }

        let parsed = match question {
            ClassifierQuestion::Bool { .. } => {
                if answer_type != Some("predicate") {
                    return Err(format!(
                        "{LABEL} did not return a predicate answer for {id}"
                    ));
                }
                ClassifierAnswer::Bool {
                    probability: required_number(
                        answer.get("probability"),
                        &format!("probability for {id}"),
                    )?,
                }
            }
            ClassifierQuestion::Choice { .. } => {
                let choice = answer
                    .get("choice")
                    .and_then(Value::as_str)
                    .filter(|_| answer_type == Some("choice"))
                    .ok_or_else(|| format!("{LABEL} did not return a choice answer for {id}"))?;
                ClassifierAnswer::Choice {
                    choice: choice.to_owned(),
                    probabilities: choice_probabilities(answer.get("probabilities"), id)?,
                    confidence: required_number(
                        answer.get("confidence"),
                        &format!("confidence for {id}"),
                    )?,
                }
            }
            ClassifierQuestion::Score { .. } => {
                if answer_type != Some("score") {
                    return Err(format!("{LABEL} did not return a score answer for {id}"));
                }
                ClassifierAnswer::Score {
                    score: required_number(answer.get("score"), &format!("score for {id}"))?,
                    confidence: required_number(
                        answer.get("confidence"),
                        &format!("confidence for {id}"),
                    )?,
                }
            }
        };
        answers.insert(id.clone(), parsed);
    }
    Ok(answers)
}

fn choice_probabilities(value: Option<&Value>, id: &str) -> Result<IndexMap<String, f64>, String> {
    let probabilities = value
        .and_then(Value::as_array)
        .ok_or_else(|| format!("{LABEL} returned invalid probabilities for {id}"))?;
    let mut parsed = IndexMap::new();
    for entry in probabilities {
        let entry = entry
            .as_object()
            .ok_or_else(|| format!("{LABEL} returned invalid probabilities for {id}"))?;
        let value = entry
            .get("value")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("{LABEL} returned invalid probabilities for {id}"))?;
        let probability = required_number(
            entry.get("probability"),
            &format!("probability for {id}.{value}"),
        )?;
        parsed.insert(value.to_owned(), probability);
    }
    Ok(js_ordered_indexmap(parsed))
}

fn required_number(value: Option<&Value>, field: &str) -> Result<f64, String> {
    value
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite())
        .ok_or_else(|| format!("{LABEL} returned an invalid {field}"))
}

fn is_retryable(status: StatusCode) -> bool {
    status == StatusCode::REQUEST_TIMEOUT
        || status == StatusCode::CONFLICT
        || status == StatusCode::TOO_MANY_REQUESTS
        || status.as_u16() >= 500
}

#[derive(Clone, Copy)]
struct RetryDelay {
    sleep: Duration,
    requested_ms: f64,
}

impl RetryDelay {
    fn from_millis(requested_ms: f64) -> Option<Self> {
        if !requested_ms.is_finite() {
            return None;
        }
        Some(Self {
            sleep: Duration::from_millis(requested_ms.max(0.0).min(u64::MAX as f64) as u64),
            requested_ms,
        })
    }

    fn from_duration(sleep: Duration) -> Self {
        Self {
            requested_ms: sleep.as_secs_f64() * 1000.0,
            sleep,
        }
    }
}

fn retry_after(headers: &BTreeMap<String, String>) -> Option<RetryDelay> {
    if let Some(millis) = headers
        .get("retry-after-ms")
        .map(String::as_str)
        .and_then(parse_finite_f64)
    {
        return RetryDelay::from_millis(millis);
    }
    let retry_after = headers.get("retry-after").map(String::as_str)?;
    if let Some(seconds) = parse_finite_f64(retry_after) {
        return RetryDelay::from_millis(seconds * 1000.0);
    }
    parse_http_date_delay(retry_after).map(RetryDelay::from_duration)
}

fn parse_finite_f64(value: &str) -> Option<f64> {
    let value = value.trim_start();
    value
        .char_indices()
        .map(|(index, _)| index)
        .chain(std::iter::once(value.len()))
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .find_map(|end| {
            value[..end]
                .trim_end()
                .parse::<f64>()
                .ok()
                .filter(|value| value.is_finite())
        })
}

fn parse_http_date_delay(value: &str) -> Option<Duration> {
    // Date.parse in Pi accepts all three HTTP-date forms, including the two
    // obsolete forms that compliant servers may still use.
    let (day, month, year, time) = parse_http_date_parts(value)?;
    let mut time = time.split(':');
    let hour = time.next()?.parse::<i64>().ok()?;
    let minute = time.next()?.parse::<i64>().ok()?;
    let second = time.next()?.parse::<i64>().ok()?;
    if time.next().is_some() || !(1..=31).contains(&day) {
        return None;
    }
    if !(0..=23).contains(&hour) || !(0..=59).contains(&minute) || !(0..=60).contains(&second) {
        return None;
    }

    // Convert the Gregorian date to Unix days without adding a date-time dependency.
    let adjusted_year = year - if month <= 2 { 1 } else { 0 };
    let era = adjusted_year.div_euclid(400);
    let year_of_era = adjusted_year - era * 400;
    let shifted_month = month + if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * shifted_month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let unix_days = era * 146_097 + day_of_era - 719_468;
    let target_seconds = unix_days * 86_400 + hour * 3_600 + minute * 60 + second;
    let now_millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_millis()
        .min(i128::MAX as u128) as i128;
    let target_millis = i128::from(target_seconds) * 1000;
    Some(Duration::from_millis(
        target_millis
            .saturating_sub(now_millis)
            .max(0)
            .min(i128::from(u64::MAX)) as u64,
    ))
}

fn parse_http_date_parts(value: &str) -> Option<(i64, i64, i64, &str)> {
    if let Some((_, date_time)) = value.split_once(", ") {
        let mut fields = date_time.split_ascii_whitespace();
        let date = fields.next()?;
        if let Some((day, month_year)) = date.split_once('-') {
            let (month, year) = month_year.split_once('-')?;
            if year.len() != 2 {
                return None;
            }
            let year = year.parse::<i64>().ok()?;
            let year = if year <= 49 { 2000 + year } else { 1900 + year };
            let time = fields.next()?;
            if fields.next()? != "GMT" || fields.next().is_some() {
                return None;
            }
            Some((
                day.parse::<i64>().ok()?,
                parse_http_month(month)?,
                year,
                time,
            ))
        } else {
            let day = date.parse::<i64>().ok()?;
            let month = parse_http_month(fields.next()?)?;
            let year = fields.next()?.parse::<i64>().ok()?;
            let time = fields.next()?;
            if fields.next()? != "GMT" || fields.next().is_some() {
                return None;
            }
            Some((day, month, year, time))
        }
    } else {
        // asctime-date has no timezone token; HTTP defines it as GMT.
        let mut fields = value.split_ascii_whitespace();
        let _weekday = fields.next()?;
        let month = parse_http_month(fields.next()?)?;
        let day = fields.next()?.parse::<i64>().ok()?;
        let time = fields.next()?;
        let year = fields.next()?.parse::<i64>().ok()?;
        if fields.next().is_some() {
            return None;
        }
        Some((day, month, year, time))
    }
}

fn parse_http_month(value: &str) -> Option<i64> {
    match value {
        "Jan" => Some(1),
        "Feb" => Some(2),
        "Mar" => Some(3),
        "Apr" => Some(4),
        "May" => Some(5),
        "Jun" => Some(6),
        "Jul" => Some(7),
        "Aug" => Some(8),
        "Sep" => Some(9),
        "Oct" => Some(10),
        "Nov" => Some(11),
        "Dec" => Some(12),
        _ => None,
    }
}

fn format_http_error(status: StatusCode, body: &str) -> String {
    let status = status.as_u16();
    let body = truncate_error_body(body.trim_matches(is_javascript_trim_whitespace));
    if body.is_empty() {
        format!("{LABEL} error ({status}): {LABEL} returned {status}")
    } else {
        let message = format!("{LABEL} returned {status}");
        let detail = if message.contains(&body) {
            message
        } else {
            body
        };
        format!("{LABEL} error ({status}): {detail}")
    }
}

fn is_javascript_trim_whitespace(character: char) -> bool {
    matches!(
        character,
        '\u{0009}'
            | '\u{000A}'
            | '\u{000B}'
            | '\u{000C}'
            | '\u{000D}'
            | '\u{0020}'
            | '\u{00A0}'
            | '\u{1680}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202F}'
            | '\u{205F}'
            | '\u{3000}'
            | '\u{FEFF}'
    ) || ('\u{2000}'..='\u{200A}').contains(&character)
}

fn truncate_error_body(body: &str) -> String {
    // Pi measures this cap in JavaScript UTF-16 code units. Rust strings cannot contain an
    // isolated surrogate, so keep complete Unicode scalars while respecting the same cap.
    let total_units = body.encode_utf16().count();
    let mut prefix = String::new();
    let mut used_units = 0;
    for character in body.chars() {
        let units = character.len_utf16();
        if used_units + units > MAX_ERROR_BODY_CHARS {
            break;
        }
        prefix.push(character);
        used_units += units;
    }
    let remaining = total_units.saturating_sub(used_units);
    if remaining == 0 {
        prefix
    } else {
        format!("{prefix}... [truncated {remaining} chars]")
    }
}

async fn pause_before_retry(
    retry_index: u32,
    retry_after: Option<RetryDelay>,
    max_retry_delay: Option<Duration>,
    provider_error_message: &str,
    signal: Option<&ClassifierSignal>,
) -> Result<(), String> {
    let max_delay = max_retry_delay.unwrap_or(DEFAULT_MAX_RETRY_DELAY);
    let delay = match retry_after {
        Some(delay) => {
            if !max_delay.is_zero() && delay.requested_ms > max_delay.as_secs_f64() * 1000.0 {
                return Err(format!(
                    "Server requested {}s retry delay (max: {}s). {provider_error_message}",
                    (delay.requested_ms / 1000.0).ceil(),
                    max_delay.as_secs_f64().ceil()
                ));
            }
            delay.sleep
        }
        None => {
            let seconds = 0.5_f64 * 2_f64.powi(retry_index.min(4) as i32);
            // Pi applies up to 25% downward jitter to exponential backoff.
            let mut hasher = RandomState::new().build_hasher();
            retry_index.hash(&mut hasher);
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
                .hash(&mut hasher);
            let jitter = hasher.finish() as f64 / u64::MAX as f64;
            Duration::from_secs_f64((seconds.min(8.0) * (1.0 - jitter * 0.25)).max(0.0))
        }
    };
    match signal {
        Some(signal) => tokio::select! {
            biased;
            _ = signal.aborted() => Err("Request aborted".to_owned()),
            _ = tokio::time::sleep(delay) => Ok(()),
        },
        None => {
            tokio::time::sleep(delay).await;
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, time::Duration};

    use serde_json::{Map, json};
    use tokio::sync::mpsc;

    use super::*;
    use crate::classifier::test_support::{MockResponse, MockTransport};

    fn model() -> ClassifierModel {
        ClassifierModel {
            id: "gpt-decisions".to_owned(),
            name: "Decisions".to_owned(),
            api: ClassifierApi::OpenAiDecisions,
            provider: "openai".to_owned(),
            base_url: "https://openai.test/v1".to_owned(),
            input: vec![
                crate::classifier::ClassifierInputModality::Text,
                crate::classifier::ClassifierInputModality::Image,
            ],
            context_window: 128_000,
            cost: crate::classifier::ClassifierCost::default(),
            headers: BTreeMap::new(),
            compat: None,
        }
    }

    fn bool_question(instructions: &str, when_true: &str, when_false: &str) -> ClassifierQuestion {
        ClassifierQuestion::Bool {
            instructions: instructions.to_owned(),
            criteria: crate::classifier::ClassifierBoolCriteria::new(when_true, when_false),
        }
    }

    fn choice_question(instructions: &str, criteria: &[(&str, &str)]) -> ClassifierQuestion {
        let criteria = criteria
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect();
        ClassifierQuestion::Choice {
            instructions: instructions.to_owned(),
            criteria,
        }
    }

    fn score_question(instructions: &str, criteria: &[&str]) -> ClassifierQuestion {
        ClassifierQuestion::Score {
            instructions: instructions.to_owned(),
            criteria: criteria.iter().map(|value| (*value).to_owned()).collect(),
        }
    }

    fn test_context(questions: Vec<(&str, ClassifierQuestion)>) -> ClassifierContext {
        let mut state = Map::new();
        state.insert("b".to_owned(), json!(2));
        state.insert("a".to_owned(), json!(1));
        ClassifierContext {
            state,
            images: Vec::new(),
            questions: questions
                .into_iter()
                .map(|(id, question)| (id.to_owned(), question))
                .collect(),
        }
    }

    fn options(transport: std::sync::Arc<MockTransport>) -> ClassifierOptions {
        ClassifierOptions {
            api_key: Some("test-key".to_owned()),
            http_transport: Some(transport),
            ..ClassifierOptions::default()
        }
    }

    fn answers_body() -> Value {
        json!({
            "answers": [
                {"type": "predicate", "name": "is_bad", "probability": 0.8},
                {
                    "type": "choice",
                    "name": "pick",
                    "choice": "beta",
                    "probabilities": [
                        {"value": "beta", "probability": 0.25},
                        {"value": "alpha", "probability": 0.75}
                    ],
                    "confidence": 0.5
                },
                {"type": "score", "name": "grade", "score": 1.25, "confidence": 0.75}
            ],
            "usage": {"input_tokens": 10, "output_tokens": 5}
        })
    }

    #[tokio::test]
    async fn payload_maps_state_questions_and_images() {
        let transport = MockTransport::with_responses(vec![MockResponse::json(&answers_body())]);
        let context = test_context(vec![
            (
                "is_bad",
                bool_question("Is the state bad?", "the state is bad", "the state is good"),
            ),
            (
                "pick",
                choice_question("Pick one", &[("beta", "second"), ("alpha", "")]),
            ),
            ("grade", score_question("Grade it", &["low", "high"])),
        ]);
        OpenAiDecisionsClassifier
            .classify(&model(), &context, &options(transport.clone()))
            .await;

        let request = transport.request(0);
        assert_eq!(request.method, crate::ProviderHttpMethod::Post);
        assert_eq!(request.url, "https://openai.test/v1/decisions");
        assert_eq!(
            request.headers.get("authorization").map(String::as_str),
            Some("Bearer test-key")
        );
        assert_eq!(
            request.headers.get("content-type").map(String::as_str),
            Some("application/json")
        );
        assert_eq!(
            transport.request_body(0),
            json!({
                "model": "gpt-decisions",
                "input": "{\"b\":2,\"a\":1}",
                "questions": [
                    {
                        "type": "predicate",
                        "name": "is_bad",
                        "instructions": "Is the state bad?\n\nTrue means: the state is bad\nFalse means: the state is good"
                    },
                    {
                        "type": "choice",
                        "name": "pick",
                        "instructions": "Pick one",
                        "choices": [
                            {"value": "beta", "description": "second"},
                            {"value": "alpha"}
                        ]
                    },
                    {
                        "type": "score",
                        "name": "grade",
                        "instructions": "Grade it",
                        "levels": [{"label": "low"}, {"label": "high"}]
                    }
                ]
            })
        );

        let image_transport = MockTransport::with_responses(vec![MockResponse::json(&json!({
            "answers": [{"type": "predicate", "name": "is_bad", "probability": 0.5}]
        }))]);
        let mut image_context = test_context(vec![("is_bad", bool_question("Bad?", "", ""))]);
        image_context
            .images
            .push(crate::classifier::ClassifierImage {
                data: "QUJD".to_owned(),
                mime_type: "image/png".to_owned(),
            });
        let result = OpenAiDecisionsClassifier
            .classify(&model(), &image_context, &options(image_transport.clone()))
            .await;
        assert_eq!(result.stop_reason, ClassifierStopReason::Stop);
        assert_eq!(
            image_transport.request_body(0)["input"],
            json!([{
                "role": "user",
                "content": [
                    {"type": "input_text", "text": "{\"b\":2,\"a\":1}"},
                    {"type": "input_image", "image_url": "data:image/png;base64,QUJD"}
                ]
            }])
        );

        let too_many = MockTransport::with_responses(vec![MockResponse::json(&json!({}))]);
        image_context.images = (0..129)
            .map(|_| crate::classifier::ClassifierImage {
                data: "QUJD".to_owned(),
                mime_type: "image/png".to_owned(),
            })
            .collect();
        let result = OpenAiDecisionsClassifier
            .classify(&model(), &image_context, &options(too_many.clone()))
            .await;
        assert_eq!(result.stop_reason, ClassifierStopReason::Error);
        assert_eq!(
            result.error_message.as_deref(),
            Some("OpenAI Decisions accepts at most 128 images, got 129")
        );
        assert_eq!(too_many.request_count(), 0);
    }

    #[tokio::test]
    async fn answers_and_usage_are_mapped_without_losing_billed_usage_on_errors() {
        let transport = MockTransport::with_responses(vec![MockResponse::json(&answers_body())]);
        let context = test_context(vec![
            ("is_bad", bool_question("Bad?", "", "")),
            (
                "pick",
                choice_question("Pick", &[("alpha", ""), ("beta", "")]),
            ),
            ("grade", score_question("Grade", &["low", "high"])),
        ]);
        let result = OpenAiDecisionsClassifier
            .classify(&model(), &context, &options(transport))
            .await;
        assert_eq!(result.stop_reason, ClassifierStopReason::Stop);
        assert_eq!(
            result.answers.get("is_bad"),
            Some(&ClassifierAnswer::Bool { probability: 0.8 })
        );
        match result.answers.get("pick") {
            Some(ClassifierAnswer::Choice {
                choice,
                probabilities,
                confidence,
            }) => {
                assert_eq!(choice, "beta");
                assert_eq!(
                    probabilities.keys().cloned().collect::<Vec<_>>(),
                    vec!["beta", "alpha"]
                );
                assert_eq!(probabilities.get("alpha"), Some(&0.75));
                assert_eq!(*confidence, 0.5);
            }
            other => panic!("unexpected choice answer: {other:?}"),
        }
        assert_eq!(
            result.answers.get("grade"),
            Some(&ClassifierAnswer::Score {
                score: 1.25,
                confidence: 0.75
            })
        );
        let usage = result.usage.expect("usage is parsed");
        assert_eq!(usage.input, 10.0);
        assert_eq!(usage.output, 5.0);
        assert_eq!(usage.total_tokens, 15.0);

        let refusal = MockTransport::with_responses(vec![MockResponse::json(&json!({
            "answers": [{"type": "refusal", "name": "is_bad"}],
            "usage": {"input_tokens": 10, "output_tokens": 5}
        }))]);
        let context = test_context(vec![("is_bad", bool_question("Bad?", "", ""))]);
        let result = OpenAiDecisionsClassifier
            .classify(&model(), &context, &options(refusal))
            .await;
        assert_eq!(result.stop_reason, ClassifierStopReason::Error);
        assert_eq!(
            result.error_message.as_deref(),
            Some("OpenAI Decisions refused to answer is_bad")
        );
        assert!(result.answers.is_empty());
        let usage = result.usage.expect("refusals retain billed usage");
        assert_eq!(usage.total_tokens, 15.0);

        let malformed = MockTransport::with_responses(vec![MockResponse::json(&json!({
            "answers": [{"type": "predicate", "name": "is_bad", "probability": 0.8}],
            "usage": {"input_tokens": 10, "output_tokens": 5}
        }))]);
        let context = test_context(vec![
            ("is_bad", bool_question("Bad?", "", "")),
            ("grade", score_question("Grade", &["low", "high"])),
        ]);
        let result = OpenAiDecisionsClassifier
            .classify(&model(), &context, &options(malformed))
            .await;
        assert_eq!(result.stop_reason, ClassifierStopReason::Error);
        assert_eq!(
            result.error_message.as_deref(),
            Some("OpenAI Decisions did not return an answer for grade")
        );
        assert!(result.answers.is_empty());
        assert_eq!(
            result
                .usage
                .expect("malformed answers retain usage")
                .total_tokens,
            15.0
        );
    }

    #[tokio::test]
    async fn gateway_timeout_is_not_retried() {
        let transport = MockTransport::with_responses(vec![
            MockResponse::new(504, "gateway timeout"),
            MockResponse::json(&json!({
                "answers": [{"type": "predicate", "name": "is_bad", "probability": 0.5}]
            })),
        ]);
        let context = test_context(vec![("is_bad", bool_question("Bad?", "", ""))]);
        let options = ClassifierOptions {
            max_retries: Some(3),
            ..options(transport.clone())
        };
        let result = OpenAiDecisionsClassifier
            .classify(&model(), &context, &options)
            .await;
        assert_eq!(result.stop_reason, ClassifierStopReason::Error);
        assert_eq!(
            result.error_message.as_deref(),
            Some(
                "OpenAI Decisions error (504): the request timed out at the gateway. Very large inputs (above roughly 600K tokens) currently exceed its time limit."
            )
        );
        assert_eq!(transport.request_count(), 1, "504 must not retry");
    }

    #[tokio::test]
    async fn retryable_statuses_and_x_should_retry_follow_the_provider_policy() {
        let transport = MockTransport::with_responses(vec![
            MockResponse::new(429, "rate limited").with_header("retry-after-ms", "0"),
            MockResponse::json(&json!({
                "answers": [{"type": "predicate", "name": "is_bad", "probability": 0.5}]
            })),
        ]);
        let context = test_context(vec![("is_bad", bool_question("Bad?", "", ""))]);
        let result = OpenAiDecisionsClassifier
            .classify(&model(), &context, &options(transport.clone()))
            .await;
        assert_eq!(result.stop_reason, ClassifierStopReason::Stop);
        assert_eq!(transport.request_count(), 2, "429 is retried");

        let transport = MockTransport::with_responses(vec![
            MockResponse::new(500, "server down").with_header("x-should-retry", "false"),
            MockResponse::json(&json!({})),
        ]);
        let result = OpenAiDecisionsClassifier
            .classify(&model(), &context, &options(transport.clone()))
            .await;
        assert_eq!(result.stop_reason, ClassifierStopReason::Error);
        assert_eq!(
            result.error_message.as_deref(),
            Some("OpenAI Decisions error (500): server down")
        );
        assert_eq!(transport.request_count(), 1, "x-should-retry: false wins");

        let transport = MockTransport::with_responses(vec![
            MockResponse::new(400, "bad request")
                .with_header("x-should-retry", "true")
                .with_header("retry-after-ms", "0"),
            MockResponse::json(&json!({
                "answers": [{"type": "predicate", "name": "is_bad", "probability": 0.5}]
            })),
        ]);
        let result = OpenAiDecisionsClassifier
            .classify(&model(), &context, &options(transport.clone()))
            .await;
        assert_eq!(result.stop_reason, ClassifierStopReason::Stop);
        assert_eq!(transport.request_count(), 2, "x-should-retry: true wins");
    }

    #[test]
    fn retryable_status_classification_matches_pi() {
        for status in [
            StatusCode::REQUEST_TIMEOUT,
            StatusCode::CONFLICT,
            StatusCode::TOO_MANY_REQUESTS,
            StatusCode::INTERNAL_SERVER_ERROR,
            StatusCode::BAD_GATEWAY,
            StatusCode::GATEWAY_TIMEOUT,
        ] {
            assert!(is_retryable(status), "{status} should be retryable");
        }
        for status in [
            StatusCode::BAD_REQUEST,
            StatusCode::UNAUTHORIZED,
            StatusCode::FORBIDDEN,
            StatusCode::NOT_FOUND,
        ] {
            assert!(!is_retryable(status), "{status} should not be retryable");
        }
    }

    #[tokio::test]
    async fn abort_during_timeout_retry_reports_request_aborted() {
        let (notify, mut received) = mpsc::unbounded_channel();
        let transport = MockTransport::with_handler(move |_| {
            let _ = notify.send(());
            MockResponse::stalled(200)
        });
        let signal = ClassifierSignal::new();
        let options = ClassifierOptions {
            signal: Some(signal.clone()),
            timeout: Some(Duration::from_millis(5)),
            max_retries: Some(1),
            ..options(transport)
        };
        let model = model();
        let context = test_context(vec![("is_bad", bool_question("Bad?", "", ""))]);
        let task = tokio::spawn(async move {
            OpenAiDecisionsClassifier
                .classify(&model, &context, &options)
                .await
        });
        received.recv().await.expect("first attempt is sent");
        tokio::time::sleep(Duration::from_millis(20)).await;
        signal.abort();
        let result = task.await.expect("classification task completes");
        assert_eq!(result.stop_reason, ClassifierStopReason::Aborted);
        assert_eq!(result.error_message.as_deref(), Some("Request aborted"));
    }

    #[tokio::test]
    async fn captures_response_id_and_copilot_v1_vision_header() {
        let transport = MockTransport::with_responses(vec![MockResponse::json(&json!({
            "id": "dec-resp-42",
            "answers": [{"type": "predicate", "name": "has_logo", "probability": 0.9}]
        }))]);
        let copilot_model = ClassifierModel {
            provider: "github-copilot".to_owned(),
            id: "gpt-6-luna-decisions".to_owned(),
            base_url: "https://api.individual.githubcopilot.com".to_owned(),
            input: vec![
                crate::classifier::ClassifierInputModality::Text,
                crate::classifier::ClassifierInputModality::Image,
            ],
            ..model()
        };
        let mut context = test_context(vec![("has_logo", bool_question("Logo?", "", ""))]);
        context.images.push(crate::classifier::ClassifierImage {
            data: "AA==".to_owned(),
            mime_type: "image/png".to_owned(),
        });
        let result = OpenAiDecisionsClassifier
            .classify(&copilot_model, &context, &options(transport.clone()))
            .await;
        assert_eq!(result.stop_reason, ClassifierStopReason::Stop);
        assert_eq!(result.response_id.as_deref(), Some("dec-resp-42"));
        let requests = transport.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].url,
            "https://api.individual.githubcopilot.com/v1/decisions"
        );
        assert_eq!(
            requests[0]
                .headers
                .get("copilot-vision-request")
                .map(String::as_str),
            Some("true")
        );
    }
}
