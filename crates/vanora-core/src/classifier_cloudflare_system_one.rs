//! Cloudflare Workers AI's REST envelope for System One classifiers.

use std::{
    collections::{BTreeMap, hash_map::RandomState},
    hash::{BuildHasher, Hash, Hasher},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use indexmap::IndexMap;
use reqwest::{Client, StatusCode, Url, header::HeaderMap};
use serde_json::{Map, Value, json};

use crate::classifier::{
    ClassifierAnswer, ClassifierApi, ClassifierContext, ClassifierImageInput,
    ClassifierInputModality, ClassifierModel, ClassifierOptions, ClassifierProvider,
    ClassifierQuestion, ClassifierResult, ClassifierSignal, ClassifierStopReason, ClassifierUsage,
    identity_headers, js_order_classifier_value, js_ordered_entries, parse_usage,
};
use crate::classifier_transport::{
    ClassifierRequestErrorKind, post_classifier_json, prepare_classifier_payload,
};

const LABEL: &str = "Cloudflare Workers AI";
const ACCOUNT_ID_PLACEHOLDER: &str = "{CLOUDFLARE_ACCOUNT_ID}";
const GATEWAY_ID_PLACEHOLDER: &str = "{CLOUDFLARE_GATEWAY_ID}";
const DEFAULT_MAX_RETRIES: u32 = 2;
const DEFAULT_MAX_RETRY_DELAY: Duration = Duration::from_secs(60);

/// Classifies System One models through Cloudflare's account-scoped `/ai/run` endpoint.
#[derive(Clone, Copy, Debug, Default)]
pub struct CloudflareWorkersAiSystemOneClassifier;

impl ClassifierProvider for CloudflareWorkersAiSystemOneClassifier {
    fn classify<'a>(
        &'a self,
        model: &'a ClassifierModel,
        context: &'a ClassifierContext,
        options: &'a ClassifierOptions,
    ) -> crate::classifier::ClassifierFuture<'a> {
        let timestamp = now_ms();
        Box::pin(async move {
            let mut result = empty_result(model, timestamp);
            match classify_request(model, context, options).await {
                Ok((answers, usage)) => {
                    result.answers = answers;
                    result.usage = usage;
                }
                Err(error) => {
                    if options
                        .signal
                        .as_ref()
                        .is_some_and(ClassifierSignal::is_aborted)
                    {
                        let mut aborted = aborted_result_at(model, timestamp);
                        aborted.error_message = Some(error.message);
                        aborted.usage = error.usage;
                        return aborted;
                    }
                    result.stop_reason = ClassifierStopReason::Error;
                    result.error_message = Some(error.message);
                    result.usage = error.usage;
                }
            }
            result
        })
    }
}

struct ClassifierError {
    message: String,
    usage: Option<ClassifierUsage>,
}

impl ClassifierError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            usage: None,
        }
    }

    fn with_usage(message: impl Into<String>, usage: Option<ClassifierUsage>) -> Self {
        Self {
            message: message.into(),
            usage,
        }
    }
}

async fn classify_request(
    model: &ClassifierModel,
    context: &ClassifierContext,
    options: &ClassifierOptions,
) -> Result<(IndexMap<String, ClassifierAnswer>, Option<ClassifierUsage>), ClassifierError> {
    if model.api != ClassifierApi::CloudflareWorkersAiSystemOne {
        return Err(ClassifierError::new(format!(
            "Unsupported classifier API: {}",
            model.api.as_str()
        )));
    }
    // Pi's Cloudflare provider wrapper resolves account and gateway placeholders
    // before dispatch, so request hooks and identity headers observe the same
    // effective model that is used to build the URL.
    let request_model = resolve_cloudflare_model(model, options);
    let (payload, send_image_opt_in_header) = make_payload(&request_model, context)?;
    let endpoint = endpoint(&request_model.base_url)?;
    let api_key = options
        .api_key
        .as_deref()
        .filter(|key| !key.is_empty())
        .ok_or_else(|| {
            ClassifierError::new(format!("No API key for provider: {}", model.provider))
        })?;
    // Pi invokes onPayload before Fetch validates the request headers.
    let payload = prepare_classifier_payload(&request_model, options, payload)
        .await
        .map_err(|error| ClassifierError::new(error.message))?;
    let headers = make_headers(&request_model, options, api_key, send_image_opt_in_header)?;
    let client = Client::builder()
        .build()
        .map_err(|error| ClassifierError::new(format!("build {LABEL} HTTP client: {error}")))?;

    let max_retries = options.max_retries.unwrap_or(DEFAULT_MAX_RETRIES);
    let mut retry_index = 0;
    let response_body = loop {
        match post_classifier_json(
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
            Ok(body) => break body,
            Err(error) if error.kind == ClassifierRequestErrorKind::Timeout => {
                if let Some(timeout) = options.timeout {
                    retry_timed_out_request(
                        &mut retry_index,
                        max_retries,
                        timeout,
                        options.max_retry_delay,
                        options.signal.as_ref(),
                    )
                    .await
                    .map_err(ClassifierError::new)?;
                    continue;
                }
                return Err(ClassifierError::new(error.message));
            }
            Err(error) if error.kind == ClassifierRequestErrorKind::HttpStatus => {
                let Some(response) = error.response.as_ref() else {
                    return Err(ClassifierError::new(error.message));
                };
                let status = match StatusCode::from_u16(response.status) {
                    Ok(status) => status,
                    Err(_) => return Err(ClassifierError::new(error.message)),
                };
                let retry_after = retry_after(&response.headers);
                let retry_override = response.headers.get("x-should-retry").map(String::as_str);
                let body_text = error
                    .body
                    .as_deref()
                    .unwrap_or_default()
                    .trim_matches(is_js_trim_character);
                let message = format_http_error(status, body_text);
                if retry_index >= max_retries || !is_retryable(status, retry_override) {
                    return Err(ClassifierError::new(message));
                }
                let retry_error_message = format!("{LABEL} returned {}", status.as_u16());
                pause_before_retry(
                    retry_index,
                    retry_after,
                    options.max_retry_delay,
                    Some(&retry_error_message),
                    options.signal.as_ref(),
                )
                .await
                .map_err(ClassifierError::new)?;
                retry_index += 1;
            }
            Err(error) => return Err(ClassifierError::new(error.message)),
        }
    };

    let inner = unwrap_cloudflare_response(&response_body)?;
    let usage = parse_usage(inner.get("usage"), model);
    let answers = inner
        .get("answers")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            ClassifierError::with_usage(
                format!("{LABEL} returned an unexpected response"),
                usage.clone(),
            )
        })?;
    let answers = parse_answers(answers, context)
        .map_err(|message| ClassifierError::with_usage(message, usage.clone()))?;
    Ok((answers, usage))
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

fn aborted_result_at(model: &ClassifierModel, timestamp: u64) -> ClassifierResult {
    let mut result = empty_result(model, timestamp);
    result.stop_reason = ClassifierStopReason::Aborted;
    result
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(u64::MAX as u128) as u64)
        .unwrap_or_default()
}

fn resolve_cloudflare_model(
    model: &ClassifierModel,
    options: &ClassifierOptions,
) -> ClassifierModel {
    let mut resolved = model.clone();
    for (placeholder, env_name) in [
        (ACCOUNT_ID_PLACEHOLDER, "CLOUDFLARE_ACCOUNT_ID"),
        (GATEWAY_ID_PLACEHOLDER, "CLOUDFLARE_GATEWAY_ID"),
    ] {
        if let Some(value) = options.env.get(env_name) {
            resolved.base_url = resolved.base_url.replace(placeholder, value);
        }
    }
    resolved
}

fn endpoint(base_url: &str) -> Result<Url, ClassifierError> {
    let base = Url::parse(&format!("{}/", base_url.trim_end_matches('/')))
        .map_err(|error| ClassifierError::new(format!("invalid {LABEL} base URL: {error}")))?;
    if base.scheme() != "http" && base.scheme() != "https" {
        return Err(ClassifierError::new(format!(
            "{LABEL} base URL must use http or https"
        )));
    }
    base.join("run")
        .map_err(|error| ClassifierError::new(format!("invalid {LABEL} endpoint: {error}")))
}

fn make_headers(
    model: &ClassifierModel,
    options: &ClassifierOptions,
    api_key: &str,
    image_opt_in: bool,
) -> Result<HeaderMap, ClassifierError> {
    let mut headers = HeaderMap::new();
    for (name, value) in identity_headers(model, options.identity.as_ref()) {
        insert_header(&mut headers, &name, &value)?;
    }
    insert_header(&mut headers, "authorization", &format!("Bearer {api_key}"))?;
    insert_header(&mut headers, "content-type", "application/json")?;
    for (name, value) in &model.headers {
        insert_header(&mut headers, name, value)?;
    }
    if image_opt_in {
        insert_header(&mut headers, "TypeSafe-Danger-Zone-Images", "true")?;
    }
    // These caller overrides match pi-ai's header merge order.
    for (name, value) in &options.headers {
        if let Some(value) = value {
            insert_header(&mut headers, name, value)?;
        } else {
            let name =
                reqwest::header::HeaderName::from_bytes(name.as_bytes()).map_err(|error| {
                    ClassifierError::new(format!("invalid request header name: {error}"))
                })?;
            headers.remove(name);
        }
    }
    Ok(headers)
}

fn insert_header(headers: &mut HeaderMap, name: &str, value: &str) -> Result<(), ClassifierError> {
    let name = reqwest::header::HeaderName::from_bytes(name.as_bytes())
        .map_err(|error| ClassifierError::new(format!("invalid request header name: {error}")))?;
    let value = reqwest::header::HeaderValue::from_str(value).map_err(|error| {
        ClassifierError::new(format!("invalid value for request header {name}: {error}"))
    })?;
    headers.insert(name, value);
    Ok(())
}

fn make_payload(
    model: &ClassifierModel,
    context: &ClassifierContext,
) -> Result<(Value, bool), ClassifierError> {
    let (detected_image_input, detected_opt_in) = detected_image_compat(model);
    let compat = model.compat.as_ref();
    let image_input = compat
        .and_then(|compat| compat.image_input)
        .unwrap_or(detected_image_input);
    let send_image_opt_in = !context.images.is_empty()
        && compat
            .and_then(|compat| compat.send_image_opt_in_header)
            .unwrap_or(detected_opt_in);

    let mut input = Map::new();
    // Match system-one-shared.ts's wireRequest property order. Payload hooks and the encoded
    // request observe insertion order, including when an image form later replaces `state`.
    input.insert("state".to_owned(), Value::Null);
    input.insert("questions".to_owned(), wire_questions(&context.questions)?);
    if !context.images.is_empty() && !model.input.contains(&ClassifierInputModality::Image) {
        return Err(ClassifierError::new(format!(
            "{LABEL} does not support image input for {}",
            model.id
        )));
    }
    let state = js_order_classifier_value(Value::Object(context.state.clone()));
    if context.images.is_empty() {
        input.insert("state".to_owned(), state);
    } else {
        match image_input {
            ClassifierImageInput::Assets => {
                let mut assets = Map::new();
                let mut image_refs = Vec::with_capacity(context.images.len() + 1);
                for (index, image) in context.images.iter().enumerate() {
                    let format = asset_image_format(&image.mime_type, &model.id)?;
                    let name = format!("<image-{}>", index + 1);
                    assets.insert(
                        name.clone(),
                        json!({
                            "type": "image",
                            "format": format,
                            "data_base64": image.data,
                        }),
                    );
                    image_refs.push(Value::String(name));
                }
                image_refs.push(state);
                input.insert("state".to_owned(), Value::Array(image_refs));
                input.insert("assets".to_owned(), Value::Object(assets));
            }
            ClassifierImageInput::Images => {
                if context.images.len() > 4 {
                    return Err(ClassifierError::new(format!(
                        "{LABEL} accepts at most 4 images for {}, got {}",
                        model.id,
                        context.images.len()
                    )));
                }
                let images = context
                    .images
                    .iter()
                    .map(|image| {
                        validate_data_url_image(&image.mime_type, &model.id)?;
                        Ok(Value::String(format!(
                            "data:{};base64,{}",
                            image.mime_type, image.data
                        )))
                    })
                    .collect::<Result<Vec<_>, ClassifierError>>()?;
                input.insert("state".to_owned(), state);
                input.insert("images".to_owned(), Value::Array(images));
            }
            ClassifierImageInput::StateImageUrls => {
                let mut state_parts = Vec::with_capacity(context.images.len() + 1);
                for image in &context.images {
                    state_parts.push(json!({
                        "type": "image_url",
                        "image_url": {
                            "url": format!("data:{};base64,{}", image.mime_type, image.data)
                        }
                    }));
                }
                state_parts.push(state);
                input.insert("state".to_owned(), Value::Array(state_parts));
            }
        }
    }

    Ok((
        json!({
            "model": model.id,
            "input": Value::Object(input),
        }),
        send_image_opt_in,
    ))
}

fn detected_image_compat(model: &ClassifierModel) -> (ClassifierImageInput, bool) {
    if model.id.starts_with("@cf/cloudflare/clef") {
        (ClassifierImageInput::Images, false)
    } else {
        (ClassifierImageInput::Assets, false)
    }
}

fn asset_image_format(mime_type: &str, model_id: &str) -> Result<&'static str, ClassifierError> {
    match mime_type {
        "image/png" => Ok("png"),
        "image/jpeg" => Ok("jpeg"),
        _ => Err(ClassifierError::new(format!(
            "{LABEL} accepts PNG and JPEG images for {model_id}, got {mime_type}"
        ))),
    }
}

fn validate_data_url_image(mime_type: &str, model_id: &str) -> Result<(), ClassifierError> {
    match mime_type {
        "image/png" | "image/jpeg" | "image/webp" => Ok(()),
        _ => Err(ClassifierError::new(format!(
            "{LABEL} accepts PNG, JPEG, and WebP images for {model_id}, got {mime_type}"
        ))),
    }
}

fn wire_questions(
    questions: &IndexMap<String, ClassifierQuestion>,
) -> Result<Value, ClassifierError> {
    let mut wire_questions = Map::new();
    for (id, question) in js_ordered_entries(questions.iter()) {
        let mut value = serde_json::to_value(question).map_err(|error| {
            ClassifierError::new(format!("serialize {LABEL} question {id}: {error}"))
        })?;
        if matches!(question, ClassifierQuestion::Bool { .. }) {
            value["type"] = Value::String("noul".to_owned());
        }
        wire_questions.insert(id.clone(), value);
    }
    Ok(Value::Object(wire_questions))
}

fn unwrap_cloudflare_response(body: &Value) -> Result<&Map<String, Value>, ClassifierError> {
    let body = body
        .as_object()
        .ok_or_else(|| ClassifierError::new(format!("{LABEL} returned an unexpected response")))?;
    if body.get("success") == Some(&Value::Bool(false)) {
        return Err(ClassifierError::new(cloudflare_error_message(
            body.get("errors"),
        )));
    }
    let result = body
        .get("result")
        .and_then(Value::as_object)
        .ok_or_else(|| ClassifierError::new(format!("{LABEL} returned an unexpected response")))?;
    // Clef returns the classifier output directly inside Cloudflare's REST envelope.
    if result.contains_key("answers") {
        return Ok(result);
    }
    // TypeSafe models add a run record around the System One output.
    if result.get("state").and_then(Value::as_str) != Some("Completed") {
        return Err(ClassifierError::new(format!(
            "{LABEL} run did not complete (state: {})",
            js_string(result.get("state"))
        )));
    }
    result
        .get("result")
        .and_then(Value::as_object)
        .ok_or_else(|| ClassifierError::new(format!("{LABEL} returned an unexpected response")))
}

fn cloudflare_error_message(errors: Option<&Value>) -> String {
    let messages = errors
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|error| {
            error
                .as_object()?
                .get("message")?
                .as_str()
                .map(str::to_owned)
        })
        .collect::<Vec<_>>();
    if messages.is_empty() {
        format!("{LABEL} request failed")
    } else {
        format!("{LABEL} error: {}", messages.join("; "))
    }
}

fn js_string(value: Option<&Value>) -> String {
    match value {
        None => "undefined".to_owned(),
        Some(Value::Null) => "null".to_owned(),
        Some(Value::Bool(value)) => value.to_string(),
        Some(Value::String(value)) => value.clone(),
        Some(Value::Number(value)) => value.to_string(),
        Some(Value::Array(values)) => values
            .iter()
            .map(|value| match value {
                Value::Null => String::new(),
                _ => js_string(Some(value)),
            })
            .collect::<Vec<_>>()
            .join(","),
        Some(Value::Object(_)) => "[object Object]".to_owned(),
    }
}

fn parse_answers(
    response_answers: &Map<String, Value>,
    context: &ClassifierContext,
) -> Result<IndexMap<String, ClassifierAnswer>, String> {
    let mut answers = IndexMap::new();
    for (id, question) in js_ordered_entries(context.questions.iter()) {
        let answer = response_answers
            .get(id)
            .and_then(Value::as_object)
            .ok_or_else(|| format!("{LABEL} did not return an answer for {id}"))?;
        let answer_type = answer.get("type").and_then(Value::as_str);
        let parsed = match question {
            ClassifierQuestion::Bool { .. } => {
                if answer_type != Some("noul") {
                    return Err(format!("{LABEL} did not return a bool answer for {id}"));
                }
                ClassifierAnswer::Bool {
                    probability: required_number(
                        answer.get("noul"),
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
                    .ok_or_else(|| format!("{LABEL} did not return a choice answer for {id}"))?;
                let probability_values = answer
                    .get("probabilities")
                    .and_then(Value::as_object)
                    .ok_or_else(|| format!("{LABEL} returned invalid probabilities for {id}"))?;
                let probabilities = js_ordered_entries(probability_values.iter())
                    .into_iter()
                    .map(|(key, value)| {
                        Ok((
                            key.clone(),
                            required_number(Some(value), &format!("probability for {id}.{key}"))?,
                        ))
                    })
                    .collect::<Result<IndexMap<_, _>, String>>()?;
                ClassifierAnswer::Choice {
                    choice: choice.to_owned(),
                    probabilities,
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

fn required_number(value: Option<&Value>, field: &str) -> Result<f64, String> {
    value
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite())
        .ok_or_else(|| format!("{LABEL} returned an invalid {field}"))
}

fn is_retryable(status: StatusCode, override_value: Option<&str>) -> bool {
    match override_value {
        Some("true") => true,
        Some("false") => false,
        _ => {
            status == StatusCode::REQUEST_TIMEOUT
                || status == StatusCode::CONFLICT
                || status == StatusCode::TOO_MANY_REQUESTS
                || status.is_server_error()
        }
    }
}

async fn retry_timed_out_request(
    retry_index: &mut u32,
    max_retries: u32,
    timeout: Duration,
    max_retry_delay: Option<Duration>,
    signal: Option<&ClassifierSignal>,
) -> Result<(), String> {
    if *retry_index >= max_retries {
        return Err(format!("Request timed out after {}ms", timeout.as_millis()));
    }
    pause_before_retry(*retry_index, None, max_retry_delay, None, signal).await?;
    *retry_index += 1;
    Ok(())
}

fn retry_after(headers: &BTreeMap<String, String>) -> Option<Duration> {
    if let Some(millis) = headers
        .get("retry-after-ms")
        .map(String::as_str)
        .and_then(parse_finite_f64)
    {
        return Some(Duration::from_secs_f64(
            (millis.max(0.0) / 1000.0).min(u64::MAX as f64 - 1.0),
        ));
    }
    let value = headers.get("retry-after")?;
    if let Some(seconds) = parse_finite_f64(value) {
        Some(Duration::from_secs_f64(
            seconds.max(0.0).min(u64::MAX as f64 - 1.0),
        ))
    } else {
        parse_http_date_delay(value)
    }
}

fn parse_finite_f64(value: &str) -> Option<f64> {
    // JavaScript's Number.parseFloat accepts the longest numeric prefix rather than requiring the
    // entire header value to be numeric (for example, `"1.5 seconds"` becomes 1.5).
    let value = value.trim_start();
    value
        .char_indices()
        .map(|(index, _)| index)
        .chain(std::iter::once(value.len()))
        .rev()
        .find_map(|end| {
            value[..end]
                .parse::<f64>()
                .ok()
                .filter(|number| number.is_finite())
        })
}

fn parse_http_date_delay(value: &str) -> Option<Duration> {
    // Match Date.parse used by pi-ai: IMF-fixdate plus the two obsolete HTTP-date forms.
    let (day, month, year, time) = parse_http_date_parts(value)?;
    let mut time = time.split(':');
    let hour = time.next()?.parse::<u32>().ok()?;
    let minute = time.next()?.parse::<u32>().ok()?;
    let second = time.next()?.parse::<u32>().ok()?;
    if !(1601..=9999).contains(&year)
        || day == 0
        || day > 31
        || time.next().is_some()
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }

    let timestamp = days_from_civil(year, month, day) * 86_400
        + i64::from(hour) * 3_600
        + i64::from(minute) * 60
        + i64::from(second.min(59));
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_secs_f64();
    Some(Duration::from_secs_f64((timestamp as f64 - now).max(0.0)))
}

fn parse_http_date_parts(value: &str) -> Option<(u32, u32, i64, &str)> {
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
                day.parse::<u32>().ok()?,
                parse_http_month(month)?,
                year,
                time,
            ))
        } else {
            let day = date.parse::<u32>().ok()?;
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
        let day = fields.next()?.parse::<u32>().ok()?;
        let time = fields.next()?;
        let year = fields.next()?.parse::<i64>().ok()?;
        if fields.next().is_some() {
            return None;
        }
        Some((day, month, year, time))
    }
}

fn parse_http_month(value: &str) -> Option<u32> {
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

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = year - i64::from(month <= 2);
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month = i64::from(month);
    let day_of_year = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn pause_before_retry(
    retry_index: u32,
    retry_after: Option<Duration>,
    max_retry_delay: Option<Duration>,
    provider_error_message: Option<&str>,
    signal: Option<&ClassifierSignal>,
) -> impl std::future::Future<Output = Result<(), String>> + Send {
    async move {
        let max_delay = max_retry_delay.unwrap_or(DEFAULT_MAX_RETRY_DELAY);
        let delay = retry_after.unwrap_or_else(|| {
            let seconds = 0.5_f64 * 2_f64.powi(retry_index.min(4) as i32);
            // pi-ai applies up to 25% downward jitter to exponential backoff.
            let mut hasher = RandomState::new().build_hasher();
            retry_index.hash(&mut hasher);
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
                .hash(&mut hasher);
            let jitter = hasher.finish() as f64 / u64::MAX as f64;
            Duration::from_secs_f64((seconds.min(8.0) * (1.0 - jitter * 0.25)).max(0.0))
        });
        if retry_after.is_some() && !max_delay.is_zero() && delay > max_delay {
            let suffix = provider_error_message
                .map(|message| format!(". {message}"))
                .unwrap_or_default();
            return Err(format!(
                "Server requested {}s retry delay (max: {}s){suffix}",
                delay.as_secs_f64().ceil(),
                max_delay.as_secs_f64().ceil()
            ));
        }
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
}

fn format_http_error(status: StatusCode, body: &str) -> String {
    let body = truncate_error_body(body, 4000);
    let status_message = format!("{LABEL} returned {}", status.as_u16());
    // pi-ai's normalizer keeps the SDK error message when it already contains the entire body.
    if body.is_empty() || status_message.contains(&body) {
        format!("{LABEL} error ({}): {status_message}", status.as_u16(),)
    } else {
        format!("{LABEL} error ({}): {body}", status.as_u16())
    }
}

fn is_js_trim_character(character: char) -> bool {
    // Rust's `char::is_whitespace` includes U+0085, which JavaScript's `String.trim` excludes.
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
            | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
    )
}

fn truncate_error_body(body: &str, max_chars: usize) -> String {
    // Pi's error helper caps JavaScript strings by UTF-16 code units. Keep Rust's UTF-8 output at a
    // scalar boundary while using the same unit count for the cap and omitted-length suffix.
    let mut kept_utf16_units = 0;
    let mut end = 0;
    for (index, character) in body.char_indices() {
        let width = character.len_utf16();
        if kept_utf16_units + width > max_chars {
            break;
        }
        kept_utf16_units += width;
        end = index + character.len_utf8();
    }
    let total_utf16_units = body.encode_utf16().count();
    if total_utf16_units <= max_chars {
        body.to_owned()
    } else {
        let rest = total_utf16_units - kept_utf16_units;
        format!("{}... [truncated {rest} chars]", &body[..end])
    }
}
