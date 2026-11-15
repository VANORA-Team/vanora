//! OpenAI's structured Decisions API classifier adapter.

use std::{
    collections::BTreeMap,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use reqwest::{Client, StatusCode, Url, header::HeaderMap};
use serde_json::{Map, Value, json};

use crate::classifier::{
    ClassifierAnswer, ClassifierApi, ClassifierContext, ClassifierModel, ClassifierOptions,
    ClassifierProvider, ClassifierQuestion, ClassifierResult, ClassifierStopReason, parse_usage,
};

const LABEL: &str = "OpenAI Decisions";
const MAX_IMAGES: usize = 128;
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
        Box::pin(async move {
            let mut result = empty_result(model);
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
    let api_key = options
        .api_key
        .as_deref()
        .filter(|key| !key.trim().is_empty())
        .ok_or_else(|| format!("No API key for provider: {}", model.provider))?;
    let input = wire_input(context)?;
    let questions = wire_questions(&context.questions);
    let payload = json!({
        "model": model.id,
        "input": input,
        "questions": questions,
    });
    let headers = request_headers(model, options, api_key)?;
    let endpoint = endpoint(&model.base_url)?;
    let client = Client::builder()
        .build()
        .map_err(|error| format!("build {LABEL} HTTP client: {error}"))?;

    let max_retries = options.max_retries.unwrap_or(DEFAULT_MAX_RETRIES);
    let mut retry_index = 0;
    loop {
        let mut request = client
            .post(endpoint.clone())
            .headers(headers.clone())
            .json(&payload);
        if let Some(timeout) = options.timeout {
            request = request.timeout(timeout);
        }
        let response = match request.send().await {
            Ok(response) => response,
            Err(error) => {
                let message = format!("{LABEL} API request failed: {error}");
                if retry_index >= max_retries || error.is_builder() {
                    return Err(message);
                }
                pause_before_retry(retry_index, None, options.max_retry_delay)
                    .await
                    .map_err(|error| format!("{error}. {message}"))?;
                retry_index += 1;
                continue;
            }
        };

        if response.status().is_success() {
            let body_text = response
                .text()
                .await
                .map_err(|error| format!("read {LABEL} API response: {error}"))?;
            return serde_json::from_str::<Value>(&body_text)
                .map_err(|error| format!("parse {LABEL} API response: {error}"));
        }

        let status = response.status();
        let retry_after = retry_after(&response.headers());
        let should_retry = response
            .headers()
            .get("x-should-retry")
            .and_then(|value| value.to_str().ok())
            .map(str::to_ascii_lowercase);
        let body_text = response.text().await.unwrap_or_default();

        if status == StatusCode::GATEWAY_TIMEOUT {
            return Err(format!(
                "{LABEL} error (504): the request timed out at the gateway. Very large inputs (above roughly 600K tokens) currently exceed its time limit."
            ));
        }

        let message = if body_text.is_empty() {
            format!("{LABEL} API returned {status}")
        } else {
            format!("{LABEL} API returned {status}: {body_text}")
        };
        let retryable = match should_retry.as_deref() {
            Some("true") => true,
            Some("false") => false,
            _ => is_retryable(status),
        };
        if retry_index >= max_retries || !retryable {
            return Err(message);
        }
        pause_before_retry(retry_index, retry_after, options.max_retry_delay)
            .await
            .map_err(|error| format!("{error}. {message}"))?;
        retry_index += 1;
    }
}

fn empty_result(model: &ClassifierModel) -> ClassifierResult {
    ClassifierResult {
        api: model.api,
        provider: model.provider.clone(),
        model: model.id.clone(),
        answers: BTreeMap::new(),
        usage: None,
        stop_reason: ClassifierStopReason::Stop,
        error_message: None,
        timestamp: now_ms(),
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

fn request_headers(
    model: &ClassifierModel,
    options: &ClassifierOptions,
    api_key: &str,
) -> Result<HeaderMap, String> {
    let mut headers = HeaderMap::new();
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
    let state = serde_json::to_string(&context.state)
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

fn wire_questions(questions: &BTreeMap<String, ClassifierQuestion>) -> Vec<Value> {
    questions
        .iter()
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
                "choices": criteria.iter().map(|(value, description)| {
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
) -> Result<BTreeMap<String, ClassifierAnswer>, String> {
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

    let mut answers = BTreeMap::new();
    for (id, question) in &context.questions {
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
                if answer_type != Some("choice") {
                    return Err(format!("{LABEL} did not return a choice answer for {id}"));
                }
                let choice = answer
                    .get("choice")
                    .and_then(Value::as_str)
                    .ok_or_else(|| format!("{LABEL} returned an invalid choice for {id}"))?;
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

fn choice_probabilities(value: Option<&Value>, id: &str) -> Result<BTreeMap<String, f64>, String> {
    let probabilities = value
        .and_then(Value::as_array)
        .ok_or_else(|| format!("{LABEL} returned invalid probabilities for {id}"))?;
    let mut parsed = BTreeMap::new();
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
    Ok(parsed)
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

fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    if let Some(millis) = headers
        .get("retry-after-ms")
        .and_then(|value| value.to_str().ok())
        .and_then(parse_nonnegative_f64)
    {
        return Some(Duration::from_millis(millis.min(u64::MAX as f64) as u64));
    }
    headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(parse_nonnegative_f64)
        .map(|seconds| Duration::from_millis((seconds * 1000.0).min(u64::MAX as f64) as u64))
}

fn parse_nonnegative_f64(value: &str) -> Option<f64> {
    value
        .parse::<f64>()
        .ok()
        .filter(|value| value.is_finite() && *value >= 0.0)
}

async fn pause_before_retry(
    retry_index: u32,
    retry_after: Option<Duration>,
    max_retry_delay: Option<Duration>,
) -> Result<(), String> {
    let max_delay = max_retry_delay.unwrap_or(DEFAULT_MAX_RETRY_DELAY);
    let delay = retry_after.unwrap_or_else(|| {
        let seconds = 0.5_f64 * 2_f64.powi(retry_index.min(4) as i32);
        Duration::from_secs_f64(seconds.min(8.0))
    });
    if !max_delay.is_zero() && delay > max_delay {
        return Err(format!(
            "Server requested {}s retry delay (max: {}s)",
            delay.as_secs_f64().ceil(),
            max_delay.as_secs_f64().ceil()
        ));
    }
    tokio::time::sleep(delay).await;
    Ok(())
}
