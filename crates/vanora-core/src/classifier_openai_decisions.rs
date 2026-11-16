//! OpenAI's structured Decisions API classifier adapter.

use std::{
    collections::{BTreeMap, hash_map::RandomState},
    hash::{BuildHasher, Hash, Hasher},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use indexmap::IndexMap;
use reqwest::{Client, StatusCode, Url, header::HeaderMap};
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
    let endpoint = endpoint(&model.base_url)?;
    let input = wire_input(context)?;
    let questions = wire_questions(&context.questions);
    let payload = json!({
        "model": model.id,
        "input": input,
        "questions": questions,
    });
    let api_key = resolve_api_key(model, options)
        .ok_or_else(|| format!("No API key for provider: {}", model.provider))?;
    // Pi runs onPayload before constructing Fetch's request headers. Keep malformed headers
    // from preventing the hook from observing the logical request.
    let payload = prepare_classifier_payload(model, options, payload)
        .await
        .map_err(|error| error.message)?;
    let headers = request_headers(model, options, &api_key)?;
    let client = Client::builder()
        .build()
        .map_err(|error| format!("build {LABEL} HTTP client: {error}"))?;

    let max_retries = options.max_retries.unwrap_or(DEFAULT_MAX_RETRIES);
    let mut retry_index = 0;
    loop {
        let error = match post_classifier_json(
            &client,
            LABEL,
            endpoint.as_str(),
            &headers,
            model,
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
                .await
                .map_err(|error| format!("{error}. {message}"))?;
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
        let provider_error_message = format!("{LABEL} returned {status}");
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
        usage: None,
        stop_reason: ClassifierStopReason::Stop,
        error_message: None,
        timestamp,
    }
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

fn resolve_api_key(model: &ClassifierModel, options: &ClassifierOptions) -> Option<String> {
    if let Some(api_key) = options.api_key.as_deref() {
        // Pi's adapter uses a truthiness check: an empty explicit key fails auth, while a
        // whitespace-only key is still passed through unchanged.
        return (!api_key.is_empty()).then(|| api_key.to_owned());
    }

    // Match provider env-key resolution for direct classifier calls: request-scoped values win
    // over process environment variables.
    let provider = model.provider.parse::<crate::ProviderKind>().ok()?;
    provider.api_key_env().iter().find_map(|name| {
        options
            .env
            .get(*name)
            .filter(|value| !value.is_empty())
            .cloned()
            .or_else(|| std::env::var(name).ok().filter(|value| !value.is_empty()))
    })
}

fn request_headers(
    model: &ClassifierModel,
    options: &ClassifierOptions,
    api_key: &str,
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
        || status.is_server_error()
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
