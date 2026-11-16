//! TypeSafe's native System One classifier adapter.

use std::{
    collections::{BTreeMap, hash_map::RandomState},
    hash::{BuildHasher, Hash, Hasher},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use indexmap::IndexMap;
use reqwest::{Client, StatusCode, Url, header::HeaderMap};
use serde_json::{Map, Value, json};

use crate::classifier::{
    ClassifierAnswer, ClassifierApi, ClassifierClientIdentity, ClassifierContext,
    ClassifierImageInput, ClassifierModel, ClassifierOptions, ClassifierProvider,
    ClassifierQuestion, ClassifierResult, ClassifierSignal, ClassifierStopReason, ClassifierUsage,
    js_ordered_entries, parse_usage,
};
use crate::classifier_transport::{
    ClassifierRequestErrorKind, post_classifier_json, prepare_classifier_payload,
};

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

impl From<String> for ClassifierError {
    fn from(message: String) -> Self {
        Self::new(message)
    }
}

/// Classifies state and questions through TypeSafe's `/systemone` endpoint.
#[derive(Clone, Copy, Debug, Default)]
pub struct TypesafeSystemOneClassifier;

impl ClassifierProvider for TypesafeSystemOneClassifier {
    fn classify<'a>(
        &'a self,
        model: &'a ClassifierModel,
        context: &'a ClassifierContext,
        options: &'a ClassifierOptions,
    ) -> crate::classifier::ClassifierFuture<'a> {
        // Pi records the result timestamp when classify() is called, before the first await.
        let timestamp = now_ms();
        Box::pin(async move {
            let mut result = empty_result(model, timestamp);
            match classify(model, context, options).await {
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
                        result.stop_reason = ClassifierStopReason::Aborted;
                        result.error_message = Some(error.message);
                        result.usage = error.usage;
                        return result;
                    }
                    result.usage = error.usage;
                    result.stop_reason = ClassifierStopReason::Error;
                    result.error_message = Some(error.message);
                }
            }
            result
        })
    }
}

async fn classify(
    model: &ClassifierModel,
    context: &ClassifierContext,
    options: &ClassifierOptions,
) -> Result<(IndexMap<String, ClassifierAnswer>, Option<ClassifierUsage>), ClassifierError> {
    if model.api != ClassifierApi::TypesafeSystemOne {
        return Err(format!("Unsupported classifier API: {}", model.api.as_str()).into());
    }

    // Pi's provider wrapper passes the effective model to the adapter. Keep that
    // same model visible to request hooks and identity handling as well as URL
    // construction (Copilot's System One endpoint is under `/v1`).
    let request_model = copilot_system_one_model(model);
    // Pi constructs and validates the System One image payload and URL before checking
    // credentials. Keep that order so local input/URL errors are not hidden by a missing key.
    let (payload, send_image_opt_in_header) = make_payload(&request_model, context)?;
    let endpoint = endpoint(&request_model.base_url)?;
    let api_key = options
        .api_key
        .as_deref()
        .filter(|key| !key.is_empty())
        .ok_or_else(|| format!("No API key for provider: {}", model.provider))?;

    // pi-ai invokes the payload hook before it materializes request headers.
    let payload = prepare_classifier_payload(&request_model, options, payload)
        .await
        .map_err(|error| ClassifierError::new(error.message))?;
    let headers = make_headers(&request_model, options, api_key, send_image_opt_in_header)?;
    let client = Client::builder()
        .build()
        .map_err(|error| format!("build System One HTTP client: {error}"))?;

    let max_retries = options.max_retries.unwrap_or(2);
    let mut retry_index = 0;
    let body = loop {
        let error = match post_classifier_json(
            &client,
            "System One API",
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
                    .await?;
                    continue;
                }
                return Err(error.message.into());
            }
            Err(error) if error.kind == ClassifierRequestErrorKind::HttpStatus => error,
            Err(error) => return Err(error.message.into()),
        };

        let Some(response) = error.response.as_ref() else {
            return Err(error.message.into());
        };
        let status = StatusCode::from_u16(response.status).map_err(|status_error| {
            format!("invalid System One response status: {status_error}")
        })?;
        let retry_override = response.headers.get("x-should-retry").map(String::as_str);
        let retry_after = retry_after(&response.headers);
        let body_text = trim_error_body(error.body.as_deref().unwrap_or_default());
        let message = format_http_error(status, body_text);

        if retry_index >= max_retries || !is_retryable(status, retry_override) {
            return Err(message.into());
        }
        let provider_error_message = format!("System One API returned {}", status.as_u16());
        pause_before_retry(
            retry_index,
            retry_after,
            options.max_retry_delay,
            Some(&provider_error_message),
            options.signal.as_ref(),
        )
        .await?;
        retry_index += 1;
    };

    let body = body
        .as_object()
        .ok_or_else(|| ClassifierError::new("System One API returned an unexpected response"))?;
    // Usage is retained even if the answer payload is malformed; the request may already have
    // been billed by the provider.
    let usage = parse_usage(body.get("usage"), model);
    let answer_values = body
        .get("answers")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            ClassifierError::with_usage(
                "System One API returned an unexpected response",
                usage.clone(),
            )
        })?;
    let answers = parse_answers(answer_values, context)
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

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(u64::MAX as u128) as u64)
        .unwrap_or_default()
}

fn copilot_system_one_model(model: &ClassifierModel) -> ClassifierModel {
    let mut resolved = model.clone();
    if resolved.provider == "github-copilot" {
        resolved.base_url = format!("{}/v1", resolved.base_url.trim_end_matches('/'));
    }
    resolved
}

fn endpoint(base_url: &str) -> Result<Url, String> {
    let base = base_url.trim_end_matches('/');
    let base = Url::parse(&format!("{base}/"))
        .map_err(|error| format!("invalid System One base URL: {error}"))?;
    base.join("systemone")
        .map_err(|error| format!("invalid System One endpoint: {error}"))
}

fn make_headers(
    model: &ClassifierModel,
    options: &ClassifierOptions,
    api_key: &str,
    image_opt_in: bool,
) -> Result<HeaderMap, String> {
    let mut headers = HeaderMap::new();
    for (name, value) in typesafe_identity_headers(model, options.identity.as_ref()) {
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
    // Caller overrides apply last, like pi-ai's providerHeadersToRecord merge.
    for (name, value) in &options.headers {
        if let Some(value) = value {
            insert_header(&mut headers, name, value)?;
        } else {
            remove_header(&mut headers, name)?;
        }
    }
    Ok(headers)
}

/// Match pi-ai's provider ID and URL-hostname checks for attribution headers within this
/// adapter, leaving the shared classifier identity helper and other adapters unchanged.
fn typesafe_identity_headers(
    model: &ClassifierModel,
    identity: Option<&ClassifierClientIdentity>,
) -> BTreeMap<String, String> {
    let identity = identity.cloned().unwrap_or_default();
    let mut headers = BTreeMap::from([("user-agent".to_owned(), identity.format_user_agent())]);
    let Some(attribution) = identity.attribution else {
        return headers;
    };

    let openrouter = model.provider == "openrouter" || model.base_url.contains("openrouter.ai");
    if openrouter {
        headers.insert("HTTP-Referer".to_owned(), attribution.url);
        headers.insert("X-OpenRouter-Title".to_owned(), attribution.name);
        if !attribution.categories.is_empty() {
            headers.insert(
                "X-OpenRouter-Categories".to_owned(),
                attribution.categories.join(","),
            );
        }
    } else if model.provider == "nvidia"
        || base_url_has_hostname(&model.base_url, "integrate.api.nvidia.com")
    {
        let mut chars = attribution.name.chars();
        let origin = chars
            .next()
            .map(|first| first.to_uppercase().chain(chars).collect())
            .unwrap_or_default();
        headers.insert("X-BILLING-INVOKE-ORIGIN".to_owned(), origin);
    } else if matches!(model.provider.as_str(), "opencode" | "opencode-go")
        || base_url_has_hostname(&model.base_url, "opencode.ai")
    {
        headers.insert("x-opencode-client".to_owned(), attribution.name);
    }
    headers
}

fn base_url_has_hostname(base_url: &str, expected: &str) -> bool {
    Url::parse(base_url)
        .ok()
        .and_then(|url| {
            url.host_str()
                .map(|hostname| hostname.eq_ignore_ascii_case(expected))
        })
        .unwrap_or(false)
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

fn make_payload(
    model: &ClassifierModel,
    context: &ClassifierContext,
) -> Result<(Value, bool), String> {
    let (image_input, default_image_opt_in) = detected_image_compat(model);
    let compat = model.compat.as_ref();
    let image_input = compat
        .and_then(|compat| compat.image_input)
        .unwrap_or(image_input);
    let send_image_opt_in_header = compat
        .and_then(|compat| compat.send_image_opt_in_header)
        .unwrap_or(default_image_opt_in)
        && !context.images.is_empty();

    let mut payload = Map::new();
    payload.insert("model".to_owned(), Value::String(model.id.clone()));
    let questions = wire_questions(&context.questions)?;
    if !context.images.is_empty()
        && !model
            .input
            .contains(&crate::classifier::ClassifierInputModality::Image)
    {
        return Err(format!(
            "System One API does not support image input for {}",
            model.id
        ));
    }
    let state = Value::Object(context.state.clone());
    // Pi lets onPayload observe the original state ordering, then JSON.stringify applies
    // JavaScript's key order. The shared request preparation mirrors that after the hook.
    if context.images.is_empty() {
        payload.insert("state".to_owned(), state);
        payload.insert("questions".to_owned(), questions);
        return Ok((Value::Object(payload), false));
    }

    let mut trailing_field = None;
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
                        "data_base64": image.data
                    }),
                );
                image_refs.push(Value::String(name));
            }
            image_refs.push(state);
            payload.insert("state".to_owned(), Value::Array(image_refs));
            trailing_field = Some(("assets", Value::Object(assets)));
        }
        ClassifierImageInput::Images => {
            if context.images.len() > 4 {
                return Err(format!(
                    "System One API accepts at most 4 images for {}, got {}",
                    model.id,
                    context.images.len()
                ));
            }
            let images = context
                .images
                .iter()
                .map(|image| {
                    validate_image_mime(&image.mime_type, &model.id)?;
                    Ok(Value::String(format!(
                        "data:{};base64,{}",
                        image.mime_type, image.data
                    )))
                })
                .collect::<Result<Vec<_>, String>>()?;
            payload.insert("state".to_owned(), state);
            trailing_field = Some(("images", Value::Array(images)));
        }
        ClassifierImageInput::StateImageUrls => {
            let mut state_parts = Vec::with_capacity(context.images.len() + 1);
            for image in &context.images {
                let data_url = format!("data:{};base64,{}", image.mime_type, image.data);
                state_parts.push(json!({
                    "type": "image_url",
                    "image_url": {"url": data_url}
                }));
            }
            state_parts.push(state);
            payload.insert("state".to_owned(), Value::Array(state_parts));
        }
    }
    payload.insert("questions".to_owned(), questions);
    if let Some((key, value)) = trailing_field {
        payload.insert(key.to_owned(), value);
    }

    Ok((Value::Object(payload), send_image_opt_in_header))
}

fn detected_image_compat(model: &ClassifierModel) -> (ClassifierImageInput, bool) {
    let is_openrouter = model.provider == "openrouter" || model.base_url.contains("openrouter.ai");
    if is_openrouter {
        return (ClassifierImageInput::StateImageUrls, false);
    }
    (ClassifierImageInput::Assets, true)
}

fn asset_image_format(mime_type: &str, model_id: &str) -> Result<&'static str, String> {
    match mime_type {
        "image/png" => Ok("png"),
        "image/jpeg" => Ok("jpeg"),
        _ => Err(format!(
            "System One API accepts PNG and JPEG images for {model_id}, got {mime_type}"
        )),
    }
}

fn validate_image_mime(mime_type: &str, model_id: &str) -> Result<(), String> {
    match mime_type {
        "image/png" | "image/jpeg" | "image/webp" => Ok(()),
        _ => Err(format!(
            "System One API accepts PNG, JPEG, and WebP images for {model_id}, got {mime_type}"
        )),
    }
}

fn wire_questions(questions: &IndexMap<String, ClassifierQuestion>) -> Result<Value, String> {
    let mut wire_questions = Map::new();
    for (id, question) in js_ordered_entries(questions.iter()) {
        let mut value = serde_json::to_value(question)
            .map_err(|error| format!("serialize System One question {id}: {error}"))?;
        if matches!(question, ClassifierQuestion::Bool { .. }) {
            value["type"] = Value::String("noul".to_owned());
        }
        wire_questions.insert(id.clone(), value);
    }
    Ok(Value::Object(wire_questions))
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
            .ok_or_else(|| format!("System One API did not return an answer for {id}"))?;
        let answer_type = answer.get("type").and_then(Value::as_str);
        let parsed = match question {
            ClassifierQuestion::Bool { .. } => {
                if answer_type != Some("noul") {
                    return Err(format!(
                        "System One API did not return a bool answer for {id}"
                    ));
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
                    return Err(format!(
                        "System One API did not return a choice answer for {id}"
                    ));
                }
                let choice = answer
                    .get("choice")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        format!("System One API did not return a choice answer for {id}")
                    })?;
                let probability_values = answer
                    .get("probabilities")
                    .and_then(Value::as_object)
                    .ok_or_else(|| {
                        format!("System One API returned invalid probabilities for {id}")
                    })?;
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
                    return Err(format!(
                        "System One API did not return a score answer for {id}"
                    ));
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
        .ok_or_else(|| format!("System One API returned an invalid {field}"))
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
        .and_then(|value| parse_finite_float_prefix(value))
    {
        return Some(Duration::from_secs_f64(
            (millis.max(0.0) / 1000.0).min(u64::MAX as f64 - 1.0),
        ));
    }
    headers.get("retry-after").and_then(|value| {
        parse_finite_float_prefix(value)
            .map(|seconds| Duration::from_secs_f64(seconds.max(0.0).min(u64::MAX as f64 - 1.0)))
            .or_else(|| parse_http_date_delay(value))
    })
}

/// Match JavaScript's `Number.parseFloat` behavior for Retry-After header values.
fn parse_finite_float_prefix(value: &str) -> Option<f64> {
    let value = value.trim_start_matches(is_ecmascript_whitespace);
    value
        .char_indices()
        .map(|(index, _)| index)
        .chain(std::iter::once(value.len()))
        .rev()
        .find_map(|end| value[..end].trim_end().parse::<f64>().ok())
        .filter(|number| number.is_finite())
}

/// Parse the HTTP-date forms accepted by Pi's `Date.parse` retry handling without a date
/// dependency. In addition to IMF-fixdate, JavaScript accepts the obsolete RFC 850 and asctime
/// forms.
fn parse_http_date_delay(value: &str) -> Option<Duration> {
    let (day, month, year, time) = parse_http_date_parts(value)?;
    let mut clock = time.split(':');
    let hour = clock.next()?.parse::<i64>().ok()?;
    let minute = clock.next()?.parse::<i64>().ok()?;
    let second = clock.next()?.parse::<i64>().ok()?;
    if clock.next().is_some() || !(1..=31).contains(&day) || hour > 23 || minute > 59 || second > 60
    {
        return None;
    }
    let days = days_from_civil(year, month, day)?;
    let epoch_seconds = days
        .checked_mul(86_400)?
        .checked_add(hour * 3600 + minute * 60 + second)?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs() as i64;
    Some(Duration::from_secs(
        epoch_seconds.saturating_sub(now).max(0) as u64,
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
            // Match Date.parse's interpretation of two-digit years.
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
        // The asctime form has no timezone field; HTTP interprets it as GMT.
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

fn days_from_civil(year: i64, month: i64, day: i64) -> Option<i64> {
    let year = year.checked_sub(i64::from(month <= 2))?;
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let adjusted_month = month + if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * adjusted_month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era.checked_mul(146_097)?
        .checked_add(day_of_era)?
        .checked_sub(719_468)
}

async fn pause_before_retry(
    retry_index: u32,
    retry_after: Option<Duration>,
    max_retry_delay: Option<Duration>,
    provider_error_message: Option<&str>,
    signal: Option<&ClassifierSignal>,
) -> Result<(), String> {
    let delay = match retry_after {
        Some(delay) => {
            let max_delay = max_retry_delay.unwrap_or(Duration::from_secs(60));
            if !max_delay.is_zero() && delay > max_delay {
                let suffix = provider_error_message
                    .map(|message| format!(" {message}"))
                    .unwrap_or_default();
                return Err(format!(
                    "Server requested {}s retry delay (max: {}s).{suffix}",
                    delay.as_secs_f64().ceil(),
                    max_delay.as_secs_f64().ceil()
                ));
            }
            delay
        }
        None => {
            let seconds = 0.5_f64 * 2_f64.powi(retry_index.min(4) as i32);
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

fn format_http_error(status: StatusCode, body: &str) -> String {
    let body = truncate_error_body(body, 4_000);
    let status_message = format!("System One API returned {}", status.as_u16());
    if body.is_empty() || status_message.contains(&body) {
        format!(
            "System One API error ({}): {status_message}",
            status.as_u16(),
        )
    } else {
        format!("System One API error ({}): {body}", status.as_u16())
    }
}

/// Rust's `str::trim` includes U+0085 and excludes U+FEFF, unlike JavaScript's `String.trim`.
/// Pi trims provider error bodies with JavaScript whitespace semantics before formatting them.
fn trim_error_body(body: &str) -> &str {
    body.trim_matches(is_ecmascript_whitespace)
}

fn is_ecmascript_whitespace(character: char) -> bool {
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
    // Pi uses JavaScript String.length / slice, which count UTF-16 code units.
    let total_units = body.encode_utf16().count();
    if total_units <= max_chars {
        return body.to_owned();
    }

    let mut prefix = String::new();
    let mut used_units = 0;
    for character in body.chars() {
        let units = character.len_utf16();
        if used_units + units <= max_chars {
            prefix.push(character);
            used_units += units;
        } else {
            // Rust strings cannot hold JavaScript's lone trailing high surrogate. Keep the
            // truncated text at the same UTF-16 length with the Unicode replacement character.
            if units == 2 && used_units + 1 == max_chars {
                prefix.push('\u{FFFD}');
            }
            break;
        }
    }
    format!("{prefix}... [truncated {} chars]", total_units - max_chars)
}
