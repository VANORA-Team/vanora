//! Owner-only Core routes for reading, editing, and verifying IM configuration.
//!
//! Credentials never leave the Core: reads redact `server.token` and every
//! channel `env` value, and writes restore `<redacted>` placeholders from the
//! existing file before validation. A successful write is atomic, keeps a
//! private backup, and reloads the daemon-managed IM accounts when present.

use std::{
    collections::{BTreeMap, HashSet},
    fs,
    io::Write as _,
    path::{Path, PathBuf},
};

use anyhow::Context;
use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde_json::{Map, Value, json};

use crate::im::{ImConfig, setup};
use crate::protocol::PROTOCOL_VERSION;
use crate::server::ServerState;
use crate::server::access::authorize;
use crate::server::http::SESSION_ERROR_CODE_HEADER;

const REDACTED: &str = "<redacted>";

/// Register the IM configuration routes on the Core router.
///
/// The caller wires this alongside `/v2/im` and `/v2/im/test` when managed IM
/// accounts are available.
pub(crate) fn routes(router: Router<ServerState>) -> Router<ServerState> {
    router
        .route("/v2/im/config", get(get_im_config).put(put_im_config))
        .route("/v2/im/config/save", post(save_im_channel))
        .route("/v2/im/config/verify", post(verify_im_config))
}

#[derive(Debug)]
pub(crate) struct ImConfigError {
    status: StatusCode,
    code: &'static str,
    message: String,
    retryable: bool,
    details: Option<Map<String, Value>>,
}

impl ImConfigError {
    fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            retryable: false,
            details: None,
        }
    }

    fn with_details(mut self, details: Map<String, Value>) -> Self {
        self.details = Some(details);
        self
    }

    fn invalid(message: impl Into<String>) -> Self {
        Self::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "im_config_invalid",
            message,
        )
    }
}

impl IntoResponse for ImConfigError {
    fn into_response(self) -> Response {
        let mut error = Map::new();
        error.insert("code".to_owned(), json!(self.code));
        error.insert("message".to_owned(), json!(self.message));
        error.insert("retryable".to_owned(), json!(self.retryable));
        if let Some(details) = self.details {
            for (key, value) in details {
                error.insert(key, value);
            }
        }
        let mut response = (self.status, Json(json!({ "error": error }))).into_response();
        response.headers_mut().insert(
            SESSION_ERROR_CODE_HEADER,
            HeaderValue::from_static(self.code),
        );
        if self.retryable {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
        }
        response
    }
}

fn json_response(value: Value) -> Response {
    ([(header::CACHE_CONTROL, "no-store")], Json(value)).into_response()
}

fn authorize_owner(state: &ServerState, headers: &HeaderMap) -> Result<(), ImConfigError> {
    if headers.contains_key(header::ORIGIN) {
        return Err(ImConfigError::new(
            StatusCode::FORBIDDEN,
            "origin_forbidden",
            "Browser-origin requests are not permitted",
        ));
    }
    authorize(headers, &state.owner_token).map_err(|status| match status {
        StatusCode::UNAUTHORIZED => ImConfigError::new(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "A valid owner bearer token is required",
        ),
        other => ImConfigError::new(other, "owner_auth_failed", "Owner authentication failed"),
    })
}

/// The managed IM configuration lives at the same `im.json` the daemon loads.
fn config_path(state: &ServerState) -> PathBuf {
    let directory = state.sessions.user_config_dir();
    if directory.as_os_str().is_empty() {
        ImConfig::default_path()
    } else {
        directory.join("im.json")
    }
}

fn parse_json_body(body: &Bytes) -> Result<Value, ImConfigError> {
    if body.is_empty() {
        return Err(ImConfigError::new(
            StatusCode::BAD_REQUEST,
            "request_body_required",
            "A JSON request body is required",
        ));
    }
    let value: Value = serde_json::from_slice(body).map_err(|error| {
        ImConfigError::new(
            StatusCode::BAD_REQUEST,
            "request_invalid",
            format!("Invalid JSON request body: {error}"),
        )
    })?;
    if !value.is_object() {
        return Err(ImConfigError::new(
            StatusCode::BAD_REQUEST,
            "request_invalid",
            "The request body must be a JSON object",
        ));
    }
    Ok(value)
}

/// Accept either a raw `im.json` document or `{ "config": <document> }`.
fn extract_config_document(body: Value) -> Result<Value, ImConfigError> {
    let object = body.as_object().ok_or_else(|| {
        ImConfigError::new(
            StatusCode::BAD_REQUEST,
            "request_invalid",
            "The request body must be a JSON object",
        )
    })?;
    if object.len() == 1
        && let Some(config) = object.get("config")
    {
        if config.is_object() {
            return Ok(config.clone());
        }
        return Err(ImConfigError::new(
            StatusCode::BAD_REQUEST,
            "request_invalid",
            "Field \"config\" must be a JSON object",
        ));
    }
    Ok(body)
}

fn read_config_file(path: &Path) -> Result<Option<Value>, ImConfigError> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(ImConfigError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "im_config_read_failed",
                format!(
                    "Could not read IM configuration {}: {error}",
                    path.display()
                ),
            ));
        }
    };
    let mut value: Value = serde_json::from_slice(&bytes).map_err(|error| {
        ImConfigError::invalid(format!(
            "IM configuration {} is not valid JSON: {error}",
            path.display()
        ))
    })?;
    if !value.is_object() {
        return Err(ImConfigError::invalid(format!(
            "IM configuration {} must be a JSON object",
            path.display()
        )));
    }
    crate::im::config::decrypt_im_value_from_disk(path, &mut value).map_err(|error| {
        ImConfigError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "im_config_read_failed",
            format!(
                "Could not unlock IM configuration {}: {error:#}",
                path.display()
            ),
        )
    })?;
    Ok(Some(value))
}

fn collect_config_secrets(value: &Value, secrets: &mut Vec<String>) {
    if let Some(token) = value.pointer("/server/token").and_then(Value::as_str)
        && !token.is_empty()
    {
        secrets.push(token.to_owned());
    }
    if let Some(channels) = value.get("channels").and_then(Value::as_array) {
        for channel in channels {
            if let Some(env) = channel.get("env").and_then(Value::as_object) {
                for value in env.values() {
                    if let Some(secret) = value.as_str()
                        && !secret.is_empty()
                        && secret != REDACTED
                    {
                        secrets.push(secret.to_owned());
                    }
                }
            }
        }
    }
}

/// Scrub any known credential from an error before it crosses the HTTP API.
fn scrub_secrets(message: &str, secrets: &[String]) -> String {
    let mut ordered = secrets.to_vec();
    ordered.sort_by(|left, right| right.len().cmp(&left.len()).then_with(|| left.cmp(right)));
    ordered.dedup();
    let mut scrubbed = message.to_owned();
    for secret in ordered {
        if !secret.is_empty() && secret != REDACTED {
            scrubbed = scrubbed.replace(&secret, REDACTED);
        }
    }
    scrubbed
}

fn redact_config_value(value: &Value) -> Value {
    let mut redacted = value.clone();
    if let Some(server) = redacted.get_mut("server").and_then(Value::as_object_mut)
        && server
            .get("token")
            .and_then(Value::as_str)
            .is_some_and(|token| !token.is_empty())
    {
        server.insert("token".to_owned(), Value::String(REDACTED.to_owned()));
    }
    if let Some(channels) = redacted.get_mut("channels").and_then(Value::as_array_mut) {
        for channel in channels {
            if let Some(env) = channel.get_mut("env").and_then(Value::as_object_mut) {
                for value in env.values_mut() {
                    if value.as_str().is_some_and(|value| !value.is_empty()) {
                        *value = Value::String(REDACTED.to_owned());
                    }
                }
            }
        }
    }
    redacted
}

fn restore_redacted_value(incoming: &mut Value, existing: Option<&Value>) -> Result<(), String> {
    let existing_server_token = existing
        .and_then(|value| value.pointer("/server/token"))
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty());
    if let Some(server) = incoming.get_mut("server").and_then(Value::as_object_mut)
        && server.get("token").and_then(Value::as_str) == Some(REDACTED)
    {
        match existing_server_token {
            Some(token) => {
                server.insert("token".to_owned(), Value::String(token.to_owned()));
            }
            None => {
                return Err(
                    "server.token is redacted but no existing token is available".to_owned(),
                );
            }
        }
    }
    let existing_channels = existing
        .and_then(|value| value.get("channels"))
        .and_then(Value::as_array);
    if let Some(channels) = incoming.get_mut("channels").and_then(Value::as_array_mut) {
        for channel in channels {
            let name = channel
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let existing_env = existing_channels
                .and_then(|channels| {
                    channels.iter().find(|candidate| {
                        candidate.get("name").and_then(Value::as_str) == Some(name.as_str())
                    })
                })
                .and_then(|channel| channel.get("env"))
                .and_then(Value::as_object);
            if let Some(env) = channel.get_mut("env").and_then(Value::as_object_mut) {
                let keys = env.keys().cloned().collect::<Vec<_>>();
                for key in keys {
                    if env.get(&key).and_then(Value::as_str) == Some(REDACTED) {
                        match existing_env
                            .and_then(|env| env.get(&key))
                            .and_then(Value::as_str)
                            .filter(|value| !value.is_empty())
                        {
                            Some(previous) => {
                                env.insert(key, Value::String(previous.to_owned()));
                            }
                            None => {
                                return Err(format!(
                                    "channel {name:?} env {key} is redacted but no existing value is available"
                                ));
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

fn validate_config(value: &Value) -> Result<ImConfig, String> {
    let config: ImConfig = serde_json::from_value(value.clone())
        .map_err(|error| format!("IM configuration does not match the bridge format: {error}"))?;
    config
        .validate()
        .map_err(|error| format!("IM configuration is not valid: {error:#}"))?;
    validate_managed_channels(&config)?;
    Ok(config)
}

/// Match the daemon's managed-account constraints before writing the file, so
/// an update that cannot be reloaded is rejected without changing `im.json`.
fn validate_managed_channels(config: &ImConfig) -> Result<(), String> {
    let mut instances = HashSet::new();
    for channel in config
        .channels
        .iter()
        .filter(|channel| channel.managed && channel.enabled)
    {
        let platform = channel
            .adapter
            .as_deref()
            .and_then(setup::platform)
            .filter(|platform| Some(platform.adapter) == channel.adapter.as_deref())
            .ok_or_else(|| {
                format!(
                    "channel {:?} cannot be managed by the daemon; only built-in accounts can be managed",
                    channel.name
                )
            })?;
        let instance = channel.env.get(platform.instance_env).cloned().or_else(|| {
            if channel.inherit_env {
                std::env::var(platform.instance_env).ok()
            } else {
                None
            }
        });
        let instance = instance
            .as_deref()
            .map(str::trim)
            .filter(|instance| !instance.is_empty())
            .unwrap_or(platform.adapter)
            .to_owned();
        if !instances.insert(instance.clone()) {
            return Err(format!("duplicate managed IM instance {instance:?}"));
        }
    }
    Ok(())
}

fn write_config(path: &Path, value: &Value, created: bool) -> Result<Option<PathBuf>, String> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    crate::im::supervisor::create_private_dir(parent)
        .map_err(|error| format!("prepare {}: {error:#}", parent.display()))?;
    let backup = if created {
        None
    } else {
        let mut name = path.file_name().unwrap_or_default().to_os_string();
        name.push(".bak");
        let backup = path.with_file_name(name);
        let previous =
            fs::read(path).map_err(|error| format!("read {}: {error}", path.display()))?;
        write_private(parent, &backup, &previous)?;
        Some(backup)
    };
    let disk_value = crate::im::config::encrypt_im_value_for_disk(path, value)
        .map_err(|error| format!("encrypt IM configuration: {error:#}"))?;
    let mut bytes = serde_json::to_vec_pretty(&disk_value)
        .map_err(|error| format!("serialize IM configuration: {error}"))?;
    bytes.push(b'\n');
    write_private(parent, path, &bytes)?;
    Ok(backup)
}

fn write_private(parent: &Path, path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut file = tempfile::NamedTempFile::new_in(parent)
        .with_context(|| format!("stage {}", path.display()))
        .map_err(|error| format!("{error:#}"))?;
    file.write_all(bytes)
        .and_then(|()| file.as_file().sync_all())
        .with_context(|| format!("write {}", path.display()))
        .map_err(|error| format!("{error:#}"))?;
    crate::file_replace::persist(file, path)
        .with_context(|| format!("replace {}", path.display()))
        .map_err(|error| format!("{error:#}"))?;
    Ok(())
}

pub(crate) async fn get_im_config(
    State(state): State<ServerState>,
    headers: HeaderMap,
) -> Result<Response, ImConfigError> {
    authorize_owner(&state, &headers)?;
    let path = config_path(&state);
    let existing = read_config_file(&path)?;
    let Some(value) = existing else {
        return Ok(json_response(json!({
            "protocolVersion": PROTOCOL_VERSION,
            "path": path.display().to_string(),
            "exists": false,
            "config": Value::Null,
            "redacted": true,
            "managed": state.im.is_some(),
        })));
    };
    let mut secrets = Vec::new();
    collect_config_secrets(&value, &mut secrets);
    if let Err(message) = validate_config(&value) {
        return Err(ImConfigError::invalid(scrub_secrets(&message, &secrets)));
    }
    let redacted = redact_config_value(&value);
    Ok(json_response(json!({
        "protocolVersion": PROTOCOL_VERSION,
        "path": path.display().to_string(),
        "exists": true,
        "config": redacted,
        "redacted": true,
        "managed": state.im.is_some(),
    })))
}

pub(crate) async fn put_im_config(
    State(state): State<ServerState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ImConfigError> {
    authorize_owner(&state, &headers)?;
    let parsed = parse_json_body(&body)?;
    let mut incoming = extract_config_document(parsed)?;
    let path = config_path(&state);
    let existing = read_config_file(&path)?;
    let mut secrets = Vec::new();
    collect_config_secrets(&incoming, &mut secrets);
    if let Some(existing_value) = &existing {
        collect_config_secrets(existing_value, &mut secrets);
    }
    restore_redacted_value(&mut incoming, existing.as_ref())
        .map_err(|message| ImConfigError::invalid(scrub_secrets(&message, &secrets)))?;
    if let Err(message) = validate_config(&incoming) {
        return Err(ImConfigError::invalid(scrub_secrets(&message, &secrets)));
    }
    let created = existing.is_none();
    let backup = write_config(&path, &incoming, created).map_err(|message| {
        ImConfigError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "im_config_write_failed",
            scrub_secrets(&message, &secrets),
        )
    })?;
    let mut reloaded = false;
    let mut status = None;
    if let Some(im) = &state.im {
        im.reload().await.map_err(|error| {
            eprintln!("vanora im: cannot reload accounts after configuration update: {error:#}");
            ImConfigError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "im_reload_failed",
                scrub_secrets(
                    &format!(
                        "Saved IM configuration, but reloading managed accounts failed: {error:#}"
                    ),
                    &secrets,
                ),
            )
        })?;
        reloaded = true;
        status = Some(im.status().await);
    }
    let redacted = redact_config_value(&incoming);
    let mut response = json!({
        "protocolVersion": PROTOCOL_VERSION,
        "path": path.display().to_string(),
        "exists": true,
        "config": redacted,
        "redacted": true,
        "saved": true,
        "created": created,
        "backup": backup.map(|backup| backup.display().to_string()),
        "reloaded": reloaded,
    });
    if let Some(status) = status {
        response["status"] = json!(status);
    }
    Ok(json_response(response))
}

/// Save one channel from platform/values/owners using Core's setup merge,
/// then validate, write atomically and reload through the normal config path.
pub(crate) async fn save_im_channel(
    State(state): State<ServerState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ImConfigError> {
    authorize_owner(&state, &headers)?;
    let parsed = parse_json_body(&body)?;
    let object = parsed
        .as_object()
        .expect("parse_json_body returns a JSON object");
    let platform_raw = object
        .get("platform")
        .or_else(|| object.get("key"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            ImConfigError::new(
                StatusCode::BAD_REQUEST,
                "im_platform_unsupported",
                "Field \"platform\" is required",
            )
        })?;
    let platform = setup::platform(platform_raw).ok_or_else(|| {
        ImConfigError::new(
            StatusCode::BAD_REQUEST,
            "im_platform_unsupported",
            format!("Unsupported IM platform {platform_raw:?}"),
        )
    })?;
    let mut secrets = Vec::new();
    let values = extract_verify_values(object, &mut secrets)?;
    if let Err((focus, message)) = setup::check_values(platform, &values) {
        let mut details = Map::new();
        details.insert("focus".to_owned(), Value::String(focus.to_owned()));
        details.insert(
            "platform".to_owned(),
            Value::String(platform.adapter.to_owned()),
        );
        return Err(ImConfigError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "im_credentials_invalid",
            scrub_secrets(&message, &secrets),
        )
        .with_details(details));
    }
    let owners = object
        .get("owners")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_owned))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let path = config_path(&state);
    let existing = read_config_file(&path)?;
    let plan = setup::SetupPlan {
        platform,
        values,
        learned: BTreeMap::new(),
        owners,
        storage: setup::SecretStorage::ConfigFile,
    };
    let (mut merged, _, _) = setup::merge(existing, &plan)
        .map_err(|error| ImConfigError::invalid(scrub_secrets(&format!("{error:#}"), &secrets)))?;
    if let Some(channels) = merged.get_mut("channels").and_then(Value::as_array_mut) {
        for channel in channels {
            if channel.get("name").and_then(Value::as_str) == Some(plan.channel_name())
                && let Some(object) = channel.as_object_mut()
            {
                object.insert("managed".to_owned(), Value::Bool(true));
                object.insert("enabled".to_owned(), Value::Bool(true));
            }
        }
    }
    let bytes =
        Bytes::from(serde_json::to_vec(&merged).map_err(|error| {
            ImConfigError::invalid(format!("serialize IM configuration: {error}"))
        })?);
    put_im_config(State(state), headers, bytes).await
}

fn extract_verify_values(
    object: &Map<String, Value>,
    secrets: &mut Vec<String>,
) -> Result<BTreeMap<String, String>, ImConfigError> {
    let mut values = BTreeMap::new();
    match object.get("values") {
        Some(Value::Object(map)) => {
            for (key, value) in map {
                let Some(text) = value.as_str() else {
                    return Err(ImConfigError::new(
                        StatusCode::BAD_REQUEST,
                        "im_verify_request_invalid",
                        format!("Credential value for {key} must be a string"),
                    ));
                };
                if !text.is_empty() && text != REDACTED {
                    secrets.push(text.to_owned());
                }
                values.insert(key.clone(), text.to_owned());
            }
        }
        Some(Value::Null) | None => {
            for (key, value) in object {
                if matches!(
                    key.as_str(),
                    "platform"
                        | "key"
                        | "channel"
                        | "values"
                        | "learned"
                        | "owners"
                        | "storage"
                        | "telegramUsername"
                        | "telegram_username"
                ) {
                    continue;
                }
                if let Some(text) = value.as_str() {
                    if !text.is_empty() && text != REDACTED {
                        secrets.push(text.to_owned());
                    }
                    values.insert(key.clone(), text.to_owned());
                }
            }
        }
        Some(_) => {
            return Err(ImConfigError::new(
                StatusCode::BAD_REQUEST,
                "im_verify_request_invalid",
                "Field \"values\" must be a JSON object",
            ));
        }
    }
    Ok(values)
}

pub(crate) async fn verify_im_config(
    State(state): State<ServerState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ImConfigError> {
    authorize_owner(&state, &headers)?;
    let parsed = parse_json_body(&body)?;
    let object = parsed
        .as_object()
        .expect("parse_json_body returns a JSON object");
    let mut secrets = Vec::new();
    let requested_platform = object
        .get("platform")
        .or_else(|| object.get("key"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|platform| !platform.is_empty())
        .map(str::to_owned);
    let channel_name = object
        .get("channel")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned);
    let mut values = extract_verify_values(object, &mut secrets)?;
    let mut saved_adapter = None;
    if let Some(name) = &channel_name {
        let path = config_path(&state);
        let existing = read_config_file(&path)?;
        let channel = existing
            .as_ref()
            .and_then(|config| config.get("channels"))
            .and_then(Value::as_array)
            .and_then(|channels| {
                channels.iter().find(|channel| {
                    channel.get("name").and_then(Value::as_str) == Some(name.as_str())
                })
            })
            .ok_or_else(|| {
                ImConfigError::new(
                    StatusCode::NOT_FOUND,
                    "im_channel_not_found",
                    format!("No IM channel named {name:?} was found"),
                )
            })?;
        saved_adapter = channel
            .get("adapter")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let env = channel
            .get("env")
            .and_then(Value::as_object)
            .map(|env| {
                env.iter()
                    .filter_map(|(key, value)| Some((key.clone(), value.as_str()?.to_owned())))
                    .collect::<BTreeMap<_, _>>()
            })
            .unwrap_or_default();
        for value in env.values() {
            if !value.is_empty() && value != REDACTED {
                secrets.push(value.clone());
            }
        }
        for (key, value) in values.iter_mut() {
            if value == REDACTED {
                match env.get(key).filter(|saved| !saved.is_empty()) {
                    Some(saved) => *value = saved.clone(),
                    None => {
                        return Err(ImConfigError::new(
                            StatusCode::UNPROCESSABLE_ENTITY,
                            "im_credentials_invalid",
                            format!(
                                "Channel {name:?} has no saved value for {key}; provide the credential before verifying"
                            ),
                        ));
                    }
                }
            }
        }
        let mut merged = env;
        merged.extend(values);
        values = merged;
    } else {
        for (key, value) in &values {
            if value == REDACTED {
                return Err(ImConfigError::new(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "im_credentials_invalid",
                    format!(
                        "Value for {key} is redacted; provide the credential or name a saved channel"
                    ),
                ));
            }
        }
    }
    let platform_key = requested_platform
        .or_else(|| {
            saved_adapter.map(|adapter| {
                if adapter == "feishu"
                    && values
                        .get("FEISHU_API_BASE")
                        .is_some_and(|base| base.contains("larksuite"))
                {
                    "lark".to_owned()
                } else {
                    adapter
                }
            })
        })
        .unwrap_or_default();
    let Some(spec) = setup::platform(&platform_key) else {
        return Err(ImConfigError::new(
            StatusCode::BAD_REQUEST,
            "im_platform_unsupported",
            format!("Unsupported IM platform {platform_key:?}"),
        ));
    };
    if let Err((focus, message)) = setup::check_values(spec, &values) {
        let mut details = Map::new();
        details.insert("platform".to_owned(), json!(spec.key));
        details.insert("focus".to_owned(), json!(focus));
        return Err(ImConfigError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "im_credentials_invalid",
            scrub_secrets(&message, &secrets),
        )
        .with_details(details));
    }
    match setup::verify(spec, &values).await {
        Ok(verified) => {
            let summary = format!("Verified {}", verified.identity);
            Ok(json_response(json!({
                "protocolVersion": PROTOCOL_VERSION,
                "ok": true,
                "platform": spec.key,
                "botName": verified.identity.clone(),
                "identity": verified.identity,
                "summary": summary,
                "notes": verified.notes,
                "telegramUsername": verified.telegram_username,
                "discordInvite": verified.discord_invite,
                "learned": verified.learned,
            })))
        }
        Err(message) => {
            let mut details = Map::new();
            details.insert("platform".to_owned(), json!(spec.key));
            Err(ImConfigError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "im_verify_failed",
                scrub_secrets(&message, &secrets),
            )
            .with_details(details))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::{SessionStore, ThinkingSelection};
    use axum::body::to_bytes;

    fn owner_headers(token: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            format!("Bearer {token}").parse().unwrap(),
        );
        headers
    }

    struct TestState {
        _directory: tempfile::TempDir,
        config_path: PathBuf,
        state: ServerState,
    }

    async fn test_state() -> TestState {
        let directory = tempfile::tempdir().unwrap();
        let workspace = directory.path().join("workspace");
        fs::create_dir_all(&workspace).unwrap();
        let mut config = crate::server::sessions::test_config::test_config(
            &workspace,
            "gpt-4o-mini",
            ThinkingSelection::Unspecified,
        );
        config.agent_user_dir = directory.path().join("user/agents");
        let sessions =
            crate::server::SessionManager::new(SessionStore::project(&workspace), config);
        let state = crate::server::http::lan_state_for_test(
            sessions.clone(),
            &directory.path().join("grants.sqlite"),
        )
        .unwrap();
        let config_path = directory.path().join("user").join("im.json");
        TestState {
            _directory: directory,
            config_path,
            state,
        }
    }

    async fn json_response(response: Response) -> (StatusCode, Value) {
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    async fn error_response(error: ImConfigError) -> (StatusCode, Value) {
        json_response(error.into_response()).await
    }

    fn sample_config() -> Value {
        json!({
            "server": {
                "url": "https://vanora.example:7717",
                "token": "server-secret-token"
            },
            "owners": ["telegram:42"],
            "channels": [{
                "name": "telegram",
                "adapter": "telegram",
                "managed": true,
                "env": {
                    "TELEGRAM_BOT_TOKEN": "123456789:AAHabcdefghijklmnopqrstuvwxyz012345",
                    "TELEGRAM_API_BASE": "https://api.telegram.org"
                }
            }]
        })
    }

    fn write_config_file(path: &Path, value: &Value) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, serde_json::to_vec_pretty(value).unwrap()).unwrap();
    }

    #[tokio::test]
    async fn config_read_redacts_secrets_and_update_restores_them() {
        let test = test_state().await;
        let headers = owner_headers(&test.state.owner_token);
        let original = sample_config();
        write_config_file(&test.config_path, &original);

        let response = get_im_config(State(test.state.clone()), headers.clone())
            .await
            .unwrap();
        let (status, body) = json_response(response).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["exists"], true);
        assert_eq!(body["redacted"], true);
        assert_eq!(body["config"]["server"]["token"], REDACTED);
        assert_eq!(
            body["config"]["channels"][0]["env"]["TELEGRAM_BOT_TOKEN"],
            REDACTED
        );
        assert_eq!(
            body["config"]["channels"][0]["env"]["TELEGRAM_API_BASE"],
            REDACTED
        );
        let encoded = serde_json::to_string(&body).unwrap();
        assert!(!encoded.contains("server-secret-token"));
        assert!(!encoded.contains("telegram-secret-token"));

        // Sending the redacted document back keeps existing credentials.
        let mut updated = body["config"].clone();
        updated["owners"]
            .as_array_mut()
            .unwrap()
            .push(json!("telegram:43"));
        let response = put_im_config(
            State(test.state.clone()),
            headers.clone(),
            Bytes::from(serde_json::to_vec(&updated).unwrap()),
        )
        .await
        .unwrap();
        let (status, saved) = json_response(response).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(saved["saved"], true);
        assert_eq!(saved["created"], false);
        assert_eq!(saved["reloaded"], false);
        assert_eq!(
            saved["config"]["channels"][0]["env"]["TELEGRAM_BOT_TOKEN"],
            REDACTED
        );
        let encoded = serde_json::to_string(&saved).unwrap();
        assert!(!encoded.contains("server-secret-token"));
        assert!(!encoded.contains("telegram-secret-token"));
        let on_disk: Value = serde_json::from_slice(&fs::read(&test.config_path).unwrap()).unwrap();
        assert_eq!(on_disk["server"]["token"], "server-secret-token");
        assert_eq!(
            on_disk["channels"][0]["env"]["TELEGRAM_BOT_TOKEN"],
            "123456789:AAHabcdefghijklmnopqrstuvwxyz012345"
        );
        assert_eq!(
            on_disk["channels"][0]["env"]["TELEGRAM_API_BASE"],
            "https://api.telegram.org"
        );
        assert_eq!(on_disk["owners"], json!(["telegram:42", "telegram:43"]));
        let backup = test.config_path.with_file_name("im.json.bak");
        let backup_value: Value = serde_json::from_slice(&fs::read(&backup).unwrap()).unwrap();
        assert_eq!(backup_value["owners"], json!(["telegram:42"]));

        // A newly supplied credential replaces the saved one and is not echoed.
        let mut with_new_secret = saved["config"].clone();
        with_new_secret["channels"][0]["env"]["TELEGRAM_BOT_TOKEN"] =
            json!("123456789:new-telegram-secret-value");
        let response = put_im_config(
            State(test.state.clone()),
            headers.clone(),
            Bytes::from(serde_json::to_vec(&with_new_secret).unwrap()),
        )
        .await
        .unwrap();
        let (status, saved) = json_response(response).await;
        assert_eq!(status, StatusCode::OK);
        let encoded = serde_json::to_string(&saved).unwrap();
        assert!(!encoded.contains("new-telegram-secret-value"));
        let on_disk: Value = serde_json::from_slice(&fs::read(&test.config_path).unwrap()).unwrap();
        assert_eq!(
            on_disk["channels"][0]["env"]["TELEGRAM_BOT_TOKEN"],
            "123456789:new-telegram-secret-value"
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&test.config_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "the saved configuration must stay private");
        }
    }

    #[tokio::test]
    async fn invalid_config_updates_return_structured_errors_without_writes() {
        let test = test_state().await;
        let headers = owner_headers(&test.state.owner_token);
        let original = sample_config();
        write_config_file(&test.config_path, &original);
        let original_bytes = fs::read(&test.config_path).unwrap();

        let error = get_im_config(State(test.state.clone()), HeaderMap::new())
            .await
            .unwrap_err();
        let (status, body) = error_response(error).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"]["code"], "unauthorized");

        let mut origin = headers.clone();
        origin.insert(header::ORIGIN, "https://example.test".parse().unwrap());
        let error = get_im_config(State(test.state.clone()), origin)
            .await
            .unwrap_err();
        let (status, body) = error_response(error).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["error"]["code"], "origin_forbidden");

        let error = put_im_config(
            State(test.state.clone()),
            headers.clone(),
            Bytes::from_static(b"{"),
        )
        .await
        .unwrap_err();
        let (status, body) = error_response(error).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"]["code"], "request_invalid");
        assert_eq!(body["error"]["retryable"], false);

        let mut invalid = original.clone();
        invalid["owners"] = json!([]);
        invalid["channels"][0]["env"]["TELEGRAM_BOT_TOKEN"] = json!("leaked-secret-value");
        let error = put_im_config(
            State(test.state.clone()),
            headers.clone(),
            Bytes::from(serde_json::to_vec(&invalid).unwrap()),
        )
        .await
        .unwrap_err();
        let (status, body) = error_response(error).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["error"]["code"], "im_config_invalid");
        assert_eq!(body["error"]["retryable"], false);
        let encoded = serde_json::to_string(&body).unwrap();
        assert!(!encoded.contains("leaked-secret-value"));
        assert!(!encoded.contains("server-secret-token"));
        assert!(!encoded.contains("telegram-secret-token"));
        assert_eq!(fs::read(&test.config_path).unwrap(), original_bytes);

        let mut unresolved = original.clone();
        unresolved["channels"][0]["env"]["UNKNOWN_SECRET"] = json!(REDACTED);
        let error = put_im_config(
            State(test.state.clone()),
            headers.clone(),
            Bytes::from(serde_json::to_vec(&unresolved).unwrap()),
        )
        .await
        .unwrap_err();
        let (status, body) = error_response(error).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["error"]["code"], "im_config_invalid");
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap()
                .contains("UNKNOWN_SECRET")
        );
        assert_eq!(fs::read(&test.config_path).unwrap(), original_bytes);

        let mut bad_managed = original.clone();
        bad_managed["channels"] = json!([{
            "name": "custom",
            "command": ["adapter"],
            "managed": true
        }]);
        let error = put_im_config(
            State(test.state.clone()),
            headers.clone(),
            Bytes::from(serde_json::to_vec(&bad_managed).unwrap()),
        )
        .await
        .unwrap_err();
        let (status, body) = error_response(error).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["error"]["code"], "im_config_invalid");
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap()
                .contains("built-in")
        );
        assert_eq!(fs::read(&test.config_path).unwrap(), original_bytes);

        fs::write(&test.config_path, "{ not json").unwrap();
        let error = get_im_config(State(test.state.clone()), headers)
            .await
            .unwrap_err();
        let (status, body) = error_response(error).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["error"]["code"], "im_config_invalid");
    }

    #[tokio::test]
    async fn verify_route_validates_credentials_without_echoing_secrets() {
        let test = test_state().await;
        let headers = owner_headers(&test.state.owner_token);
        let secret = "short-secret-value";

        let error = verify_im_config(
            State(test.state.clone()),
            headers.clone(),
            Bytes::from(
                serde_json::to_vec(&json!({
                    "platform": "telegram",
                    "values": { "TELEGRAM_BOT_TOKEN": secret }
                }))
                .unwrap(),
            ),
        )
        .await
        .unwrap_err();
        let (status, body) = error_response(error).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["error"]["code"], "im_credentials_invalid");
        assert_eq!(body["error"]["focus"], "TELEGRAM_BOT_TOKEN");
        assert_eq!(body["error"]["platform"], "telegram");
        assert_eq!(body["error"]["retryable"], false);
        assert!(!serde_json::to_string(&body).unwrap().contains(secret));

        let error = verify_im_config(
            State(test.state.clone()),
            headers.clone(),
            Bytes::from(
                serde_json::to_vec(&json!({
                    "platform": "unknown",
                    "values": { "SECRET": "unknown-platform-secret" }
                }))
                .unwrap(),
            ),
        )
        .await
        .unwrap_err();
        let (status, body) = error_response(error).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"]["code"], "im_platform_unsupported");
        assert!(
            !serde_json::to_string(&body)
                .unwrap()
                .contains("unknown-platform-secret")
        );

        let error = verify_im_config(
            State(test.state.clone()),
            headers.clone(),
            Bytes::from(
                serde_json::to_vec(&json!({
                    "platform": "telegram",
                    "values": { "TELEGRAM_BOT_TOKEN": 42 }
                }))
                .unwrap(),
            ),
        )
        .await
        .unwrap_err();
        let (status, body) = error_response(error).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"]["code"], "im_verify_request_invalid");

        let mut saved = sample_config();
        saved["channels"][0]["env"]["TELEGRAM_BOT_TOKEN"] = json!("saved-channel-secret-value");
        write_config_file(&test.config_path, &saved);
        let error = verify_im_config(
            State(test.state.clone()),
            headers.clone(),
            Bytes::from_static(br#"{"channel":"telegram"}"#),
        )
        .await
        .unwrap_err();
        let (status, body) = error_response(error).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["error"]["code"], "im_credentials_invalid");
        assert_eq!(body["error"]["focus"], "TELEGRAM_BOT_TOKEN");
        assert!(
            !serde_json::to_string(&body)
                .unwrap()
                .contains("saved-channel-secret-value")
        );

        let error = verify_im_config(
            State(test.state.clone()),
            headers.clone(),
            Bytes::from_static(br#"{"channel":"missing"}"#),
        )
        .await
        .unwrap_err();
        let (status, body) = error_response(error).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"]["code"], "im_channel_not_found");

        let error = verify_im_config(
            State(test.state.clone()),
            headers,
            Bytes::from(
                serde_json::to_vec(&json!({
                    "platform": "telegram",
                    "values": { "TELEGRAM_BOT_TOKEN": REDACTED }
                }))
                .unwrap(),
            ),
        )
        .await
        .unwrap_err();
        let (status, body) = error_response(error).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["error"]["code"], "im_credentials_invalid");
    }

    async fn start_http_server(state: ServerState) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let app = routes(Router::new()).with_state(state);
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{address}"), server)
    }

    async fn assert_http_error(
        response: reqwest::Response,
        status: StatusCode,
        code: &str,
    ) -> Value {
        assert_eq!(response.status().as_u16(), status.as_u16());
        assert_eq!(
            response
                .headers()
                .get(SESSION_ERROR_CODE_HEADER)
                .and_then(|value| value.to_str().ok()),
            Some(code)
        );
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["error"]["code"], code);
        assert_eq!(body["error"]["retryable"], false);
        body
    }

    #[tokio::test]
    async fn http_routes_enforce_owner_auth_redact_secrets_and_verify_without_echo() {
        let test = test_state().await;
        let (base, server) = start_http_server(test.state.clone()).await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let owner = test.state.owner_token.to_string();

        let response = client
            .get(format!("{base}/v2/im/config"))
            .send()
            .await
            .unwrap();
        assert_http_error(response, StatusCode::UNAUTHORIZED, "unauthorized").await;

        let response = client
            .get(format!("{base}/v2/im/config"))
            .bearer_auth("wrong-token")
            .send()
            .await
            .unwrap();
        assert_http_error(response, StatusCode::UNAUTHORIZED, "unauthorized").await;

        let response = client
            .get(format!("{base}/v2/im/config"))
            .bearer_auth(&owner)
            .header(header::ORIGIN, "https://example.test")
            .send()
            .await
            .unwrap();
        let body = assert_http_error(response, StatusCode::FORBIDDEN, "origin_forbidden").await;
        assert_eq!(
            body["error"]["message"],
            "Browser-origin requests are not permitted"
        );

        let response = client
            .put(format!("{base}/v2/im/config"))
            .json(&sample_config())
            .send()
            .await
            .unwrap();
        assert_http_error(response, StatusCode::UNAUTHORIZED, "unauthorized").await;

        let response = client
            .post(format!("{base}/v2/im/config/verify"))
            .json(&json!({"platform": "telegram"}))
            .send()
            .await
            .unwrap();
        assert_http_error(response, StatusCode::UNAUTHORIZED, "unauthorized").await;

        let response = client
            .post(format!("{base}/v2/im/config/verify"))
            .bearer_auth(&owner)
            .header(header::ORIGIN, "https://example.test")
            .json(&json!({"platform": "telegram"}))
            .send()
            .await
            .unwrap();
        assert_http_error(response, StatusCode::FORBIDDEN, "origin_forbidden").await;

        // Missing configuration is reported without creating a file.
        let response = client
            .get(format!("{base}/v2/im/config"))
            .bearer_auth(&owner)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), StatusCode::OK.as_u16());
        assert_eq!(
            response
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|value| value.to_str().ok()),
            Some("no-store")
        );
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["protocolVersion"], PROTOCOL_VERSION);
        assert_eq!(body["path"], test.config_path.display().to_string());
        assert_eq!(body["exists"], false);
        assert_eq!(body["config"], Value::Null);
        assert_eq!(body["redacted"], true);
        assert_eq!(body["managed"], false);

        // A redacted placeholder cannot be saved without an existing credential.
        let mut unresolved = sample_config();
        unresolved["server"]["token"] = json!(REDACTED);
        let response = client
            .put(format!("{base}/v2/im/config"))
            .bearer_auth(&owner)
            .json(&unresolved)
            .send()
            .await
            .unwrap();
        let body = assert_http_error(
            response,
            StatusCode::UNPROCESSABLE_ENTITY,
            "im_config_invalid",
        )
        .await;
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap()
                .contains("server.token")
        );
        assert!(!test.config_path.exists());

        // Creating the file accepts a { "config": ... } wrapper and never echoes secrets.
        let response = client
            .put(format!("{base}/v2/im/config"))
            .bearer_auth(&owner)
            .json(&json!({"config": sample_config()}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), StatusCode::OK.as_u16());
        assert_eq!(
            response
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|value| value.to_str().ok()),
            Some("no-store")
        );
        let created: Value = response.json().await.unwrap();
        assert_eq!(created["saved"], true);
        assert_eq!(created["created"], true);
        assert_eq!(created["backup"], Value::Null);
        assert_eq!(created["reloaded"], false);
        assert_eq!(created["redacted"], true);
        assert_eq!(created["config"]["server"]["token"], REDACTED);
        assert_eq!(
            created["config"]["channels"][0]["env"]["TELEGRAM_BOT_TOKEN"],
            REDACTED
        );
        assert_eq!(
            created["config"]["channels"][0]["env"]["TELEGRAM_API_BASE"],
            REDACTED
        );
        let encoded = created.to_string();
        assert!(!encoded.contains("server-secret-token"));
        assert!(!encoded.contains("telegram-secret-token"));
        let on_disk: Value = serde_json::from_slice(&fs::read(&test.config_path).unwrap()).unwrap();
        assert_eq!(on_disk["server"]["token"], "server-secret-token");
        assert_eq!(
            on_disk["channels"][0]["env"]["TELEGRAM_BOT_TOKEN"],
            "123456789:AAHabcdefghijklmnopqrstuvwxyz012345"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&test.config_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }

        // Updating the redacted document restores credentials and keeps a private backup.
        let mut update = created["config"].clone();
        update["owners"]
            .as_array_mut()
            .unwrap()
            .push(json!("telegram:43"));
        let response = client
            .put(format!("{base}/v2/im/config"))
            .bearer_auth(&owner)
            .json(&update)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), StatusCode::OK.as_u16());
        let saved: Value = response.json().await.unwrap();
        assert_eq!(saved["created"], false);
        assert_eq!(saved["saved"], true);
        let backup_path = test.config_path.with_file_name("im.json.bak");
        assert_eq!(saved["backup"], backup_path.display().to_string());
        let backup: Value = serde_json::from_slice(&fs::read(&backup_path).unwrap()).unwrap();
        assert_eq!(backup["owners"], json!(["telegram:42"]));
        assert_eq!(backup["server"]["token"], "server-secret-token");
        let on_disk: Value = serde_json::from_slice(&fs::read(&test.config_path).unwrap()).unwrap();
        assert_eq!(on_disk["owners"], json!(["telegram:42", "telegram:43"]));
        assert_eq!(on_disk["server"]["token"], "server-secret-token");
        assert_eq!(
            on_disk["channels"][0]["env"]["TELEGRAM_BOT_TOKEN"],
            "123456789:AAHabcdefghijklmnopqrstuvwxyz012345"
        );
        let encoded = saved.to_string();
        assert!(!encoded.contains("server-secret-token"));
        assert!(!encoded.contains("telegram-secret-token"));

        // Reading after update returns the redacted document.
        let response = client
            .get(format!("{base}/v2/im/config"))
            .bearer_auth(&owner)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), StatusCode::OK.as_u16());
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["exists"], true);
        assert_eq!(
            body["config"]["owners"],
            json!(["telegram:42", "telegram:43"])
        );
        assert_eq!(body["config"]["server"]["token"], REDACTED);

        // Verification errors do not echo supplied credentials.
        let supplied_secret = "short-secret-value";
        let response = client
            .post(format!("{base}/v2/im/config/verify"))
            .bearer_auth(&owner)
            .json(&json!({
                "platform": "telegram",
                "values": {"TELEGRAM_BOT_TOKEN": supplied_secret}
            }))
            .send()
            .await
            .unwrap();
        let body = assert_http_error(
            response,
            StatusCode::UNPROCESSABLE_ENTITY,
            "im_credentials_invalid",
        )
        .await;
        assert_eq!(body["error"]["focus"], "TELEGRAM_BOT_TOKEN");
        assert_eq!(body["error"]["platform"], "telegram");
        assert!(!body.to_string().contains(supplied_secret));

        // Saved channel verification restores redacted values without echoing them.
        let mut saved_config = sample_config();
        saved_config["channels"][0]["env"]["TELEGRAM_BOT_TOKEN"] = json!("saved-short-secret");
        write_config_file(&test.config_path, &saved_config);
        let response = client
            .post(format!("{base}/v2/im/config/verify"))
            .bearer_auth(&owner)
            .json(&json!({
                "channel": "telegram",
                "values": {"TELEGRAM_BOT_TOKEN": REDACTED}
            }))
            .send()
            .await
            .unwrap();
        let body = assert_http_error(
            response,
            StatusCode::UNPROCESSABLE_ENTITY,
            "im_credentials_invalid",
        )
        .await;
        assert_eq!(body["error"]["focus"], "TELEGRAM_BOT_TOKEN");
        assert!(!body.to_string().contains("saved-short-secret"));

        let response = client
            .post(format!("{base}/v2/im/config/verify"))
            .bearer_auth(&owner)
            .body("{not json")
            .send()
            .await
            .unwrap();
        assert_http_error(response, StatusCode::BAD_REQUEST, "request_invalid").await;

        server.abort();
        let _ = server.await;
        test.state.sessions.shutdown_workers().await.unwrap();
    }
    #[tokio::test]
    async fn save_channel_route_writes_managed_telegram_env_and_redacts_response() {
        let test = test_state().await;
        let headers = owner_headers(&test.state.owner_token);
        let response = save_im_channel(
            State(test.state.clone()),
            headers,
            Bytes::from(
                json!({
                    "platform": "telegram",
                    "values": {"TELEGRAM_BOT_TOKEN": "123456789:AAHabcdefghijklmnopqrstuvwxyz012345"},
                    "owners": ["telegram:42"]
                })
                .to_string(),
            ),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["saved"], true);
        assert_eq!(
            body["config"]["channels"][0]["env"]["TELEGRAM_BOT_TOKEN"],
            REDACTED
        );
        assert!(!body.to_string().contains("telegram-secret-token"));
        let on_disk: Value = serde_json::from_slice(&fs::read(&test.config_path).unwrap()).unwrap();
        let channel = &on_disk["channels"][0];
        assert_eq!(channel["name"], "telegram");
        assert_eq!(channel["adapter"], "telegram");
        assert_eq!(channel["managed"], true);
        assert_eq!(channel["enabled"], true);
        assert_eq!(
            channel["env"]["TELEGRAM_BOT_TOKEN"],
            "123456789:AAHabcdefghijklmnopqrstuvwxyz012345"
        );
        assert_eq!(on_disk["owners"], json!(["telegram:42"]));
        test.state.sessions.shutdown_workers().await.unwrap();
    }

    #[tokio::test]
    async fn put_im_config_encrypts_secrets_on_disk_and_preserves_redacted_round_trip() {
        let test = test_state().await;
        let headers = owner_headers(&test.state.owner_token);
        let vault_dir = test.config_path.parent().unwrap().to_path_buf();
        let _vault = crate::secret_vault::set_test_vault_key(&vault_dir, Some([0x41u8; 32]));

        let initial = sample_config();
        let response = put_im_config(
            State(test.state.clone()),
            headers.clone(),
            Bytes::from(serde_json::to_vec(&initial).unwrap()),
        )
        .await
        .unwrap();
        let (status, saved) = json_response(response).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(saved["config"]["server"]["token"], REDACTED);

        let raw = fs::read_to_string(&test.config_path).unwrap();
        assert!(!raw.contains("server-secret-token"));
        assert!(!raw.contains("AAHabcdefghijklmnopqrstuvwxyz012345"));
        let on_disk: Value = serde_json::from_str(&raw).unwrap();
        assert!(crate::secret_vault::is_encrypted(
            on_disk["server"]["token"].as_str().unwrap()
        ));
        assert!(crate::secret_vault::is_encrypted(
            on_disk["channels"][0]["env"]["TELEGRAM_BOT_TOKEN"]
                .as_str()
                .unwrap()
        ));
        assert_eq!(
            on_disk["channels"][0]["env"]["TELEGRAM_API_BASE"],
            "https://api.telegram.org"
        );

        // Sending back the redacted document restores and preserves the real credentials.
        let mut updated = saved["config"].clone();
        updated["owners"]
            .as_array_mut()
            .unwrap()
            .push(json!("telegram:99"));
        let response = put_im_config(
            State(test.state.clone()),
            headers,
            Bytes::from(serde_json::to_vec(&updated).unwrap()),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let loaded = ImConfig::load(&test.config_path).unwrap();
        assert_eq!(loaded.server_token().unwrap(), "server-secret-token");
        assert_eq!(
            loaded.channels[0]
                .env
                .get("TELEGRAM_BOT_TOKEN")
                .map(String::as_str),
            Some("123456789:AAHabcdefghijklmnopqrstuvwxyz012345")
        );
        assert_eq!(loaded.owners, ["telegram:42", "telegram:99"]);
        test.state.sessions.shutdown_workers().await.unwrap();
    }
}
