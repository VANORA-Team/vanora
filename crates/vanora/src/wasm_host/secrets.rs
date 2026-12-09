//! Host-side secret broker for HTTP header injection.
//!
//! Wasm plugins never receive raw secret values in linear memory. Instead, a
//! guest passes `(header_name, env_or_template)` entries in
//! `http-request.secret-header-envs`, and [`SecretBroker`] validates every
//! referenced environment variable against an explicit allowlist before
//! expanding it on the Rust host side.

use std::collections::HashSet;

use crate::wasm_host::callbacks::{HostHttpRequest, WasmError, WasmResult};

/// Validates and expands secret environment variable references into HTTP headers.
#[derive(Clone, Debug, Default)]
pub struct SecretBroker {
    allowed_envs: HashSet<String>,
}

impl SecretBroker {
    /// Creates a broker permitting only the specified environment variable names.
    pub fn new<I, S>(allowed_envs: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            allowed_envs: allowed_envs.into_iter().map(Into::into).collect(),
        }
    }

    /// Returns `true` if `env_name` is permitted for this plugin.
    pub fn allows(&self, env_name: &str) -> bool {
        self.allowed_envs.contains(env_name)
    }

    /// Returns the configured allowlist of environment variable names.
    pub fn allowed_envs(&self) -> &HashSet<String> {
        &self.allowed_envs
    }

    /// Resolves `req.headers` merged with expanded `req.secret_header_envs` using `lookup_env`.
    pub fn resolve_http_headers<F>(
        &self,
        req: &HostHttpRequest,
        lookup_env: F,
    ) -> WasmResult<Vec<(String, String)>>
    where
        F: FnMut(&str) -> Option<String>,
    {
        resolve_secret_headers(
            &req.headers,
            &req.secret_header_envs,
            &self.allowed_envs,
            lookup_env,
        )
    }

    /// Clones `req`, injects resolved secret headers into `headers`, and clears `secret_header_envs`.
    pub fn apply_to_request<F>(
        &self,
        req: &HostHttpRequest,
        lookup_env: F,
    ) -> WasmResult<HostHttpRequest>
    where
        F: FnMut(&str) -> Option<String>,
    {
        let resolved_headers = self.resolve_http_headers(req, lookup_env)?;
        Ok(HostHttpRequest {
            method: req.method.clone(),
            url: req.url.clone(),
            headers: resolved_headers,
            body: req.body.clone(),
            secret_header_envs: Vec::new(),
            timeout_ms: req.timeout_ms,
        })
    }
}

/// Validates and merges `base_headers` with `secret_header_envs` against `allowed_envs`.
///
/// Each `(header_name, spec)` entry in `secret_header_envs` may be either:
/// - A direct environment variable name such as `"OPENAI_API_KEY"`, or
/// - A template containing `${ENV_VAR}` placeholders such as `"Bearer ${OPENAI_API_KEY}"`.
pub fn resolve_secret_headers<F>(
    base_headers: &[(String, String)],
    secret_header_envs: &[(String, String)],
    allowed_envs: &HashSet<String>,
    mut lookup_env: F,
) -> WasmResult<Vec<(String, String)>>
where
    F: FnMut(&str) -> Option<String>,
{
    let mut merged: Vec<(String, String)> =
        Vec::with_capacity(base_headers.len().saturating_add(secret_header_envs.len()));

    for (name, value) in base_headers {
        validate_header_name(name)?;
        validate_header_value(name, value)?;
        upsert_header(&mut merged, name.clone(), value.clone());
    }

    for (header_name, spec) in secret_header_envs {
        validate_header_name(header_name)?;
        let resolved = expand_secret_spec(spec, allowed_envs, &mut lookup_env)?;
        validate_header_value(header_name, &resolved)?;
        upsert_header(&mut merged, header_name.clone(), resolved);
    }

    Ok(merged)
}

fn upsert_header(headers: &mut Vec<(String, String)>, name: String, value: String) {
    if let Some(existing) = headers
        .iter_mut()
        .find(|(existing_name, _)| existing_name.eq_ignore_ascii_case(&name))
    {
        existing.0 = name;
        existing.1 = value;
    } else {
        headers.push((name, value));
    }
}

fn expand_secret_spec<F>(
    spec: &str,
    allowed_envs: &HashSet<String>,
    lookup_env: &mut F,
) -> WasmResult<String>
where
    F: FnMut(&str) -> Option<String>,
{
    if spec.is_empty() {
        return Err(WasmError::invalid_params(
            "secret header environment specification must not be empty",
        ));
    }

    if !spec.contains('$') {
        validate_env_name(spec)?;
        return resolve_single_env(spec, allowed_envs, lookup_env);
    }

    let mut out = String::with_capacity(spec.len() + 32);
    let mut rest = spec;
    let mut saw_placeholder = false;

    while let Some(dollar_idx) = rest.find('$') {
        out.push_str(&rest[..dollar_idx]);
        let after_dollar = &rest[dollar_idx + 1..];
        let Some(after_open) = after_dollar.strip_prefix('{') else {
            return Err(WasmError::invalid_params(
                "secret header template must use '${ENV_VAR}' syntax",
            ));
        };
        let Some(close_idx) = after_open.find('}') else {
            return Err(WasmError::invalid_params(
                "unclosed '${' in secret header template",
            ));
        };
        let var_name = &after_open[..close_idx];
        validate_env_name(var_name)?;
        let value = resolve_single_env(var_name, allowed_envs, lookup_env)?;
        out.push_str(&value);
        saw_placeholder = true;
        rest = &after_open[close_idx + 1..];
    }

    if !saw_placeholder {
        return Err(WasmError::invalid_params(
            "secret header template did not contain any valid '${ENV_VAR}' reference",
        ));
    }

    out.push_str(rest);
    Ok(out)
}

fn resolve_single_env<F>(
    var_name: &str,
    allowed_envs: &HashSet<String>,
    lookup_env: &mut F,
) -> WasmResult<String>
where
    F: FnMut(&str) -> Option<String>,
{
    // Enforce the allowlist before invoking `lookup_env` so unpermitted plugins
    // cannot probe whether an environment variable is set on the host.
    if !allowed_envs.contains(var_name) {
        return Err(WasmError::permission_denied(format!(
            "secret environment variable '{var_name}' is not permitted for this plugin"
        )));
    }
    lookup_env(var_name).ok_or_else(|| {
        WasmError::invalid_params(format!(
            "required secret environment variable '{var_name}' is not set"
        ))
    })
}

fn validate_env_name(name: &str) -> WasmResult<()> {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return Err(WasmError::invalid_params(
            "secret environment variable name must not be empty",
        ));
    };
    if !(first.is_ascii_alphabetic() || first == '_')
        || !chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
    {
        return Err(WasmError::invalid_params(format!(
            "invalid environment variable name '{name}'"
        )));
    }
    Ok(())
}

fn validate_header_name(name: &str) -> WasmResult<()> {
    if name.is_empty() {
        return Err(WasmError::invalid_params(
            "HTTP header name must not be empty",
        ));
    }
    // RFC 9110 tchar token validation prevents CRLF and header smuggling.
    if !name.bytes().all(is_http_tchar) {
        return Err(WasmError::invalid_params(format!(
            "invalid HTTP header name '{name}'"
        )));
    }
    Ok(())
}

fn validate_header_value(header_name: &str, value: &str) -> WasmResult<()> {
    if value.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
        return Err(WasmError::invalid_params(format!(
            "HTTP header '{header_name}' contains forbidden control bytes"
        )));
    }
    Ok(())
}

const fn is_http_tchar(byte: u8) -> bool {
    matches!(
        byte,
        b'!' | b'#' | b'$' | b'%' | b'&' | b'\'' | b'*' | b'+' | b'-' | b'.' | b'^' | b'_'
            | b'`' | b'|' | b'~' | b'0'..=b'9' | b'A'..=b'Z' | b'a'..=b'z'
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wasm_host::callbacks::WasmErrorCode;

    #[test]
    fn expands_direct_and_templated_secrets_and_overrides_case_insensitively() {
        let broker = SecretBroker::new(["TOKEN_A", "TOKEN_B"]);
        let req = HostHttpRequest {
            method: "GET".to_owned(),
            url: "https://example.com".to_owned(),
            headers: vec![
                ("authorization".to_owned(), "old".to_owned()),
                ("Accept".to_owned(), "application/json".to_owned()),
            ],
            body: None,
            secret_header_envs: vec![
                (
                    "Authorization".to_owned(),
                    "Basic ${TOKEN_A}:${TOKEN_B}".to_owned(),
                ),
                ("X-Raw-Token".to_owned(), "TOKEN_A".to_owned()),
            ],
            timeout_ms: None,
        };

        let applied = broker
            .apply_to_request(&req, |name| match name {
                "TOKEN_A" => Some("alpha".to_owned()),
                "TOKEN_B" => Some("beta".to_owned()),
                _ => None,
            })
            .unwrap();

        assert!(applied.secret_header_envs.is_empty());
        assert_eq!(
            applied.headers,
            vec![
                ("Authorization".to_owned(), "Basic alpha:beta".to_owned()),
                ("Accept".to_owned(), "application/json".to_owned()),
                ("X-Raw-Token".to_owned(), "alpha".to_owned()),
            ]
        );
    }

    #[test]
    fn rejects_disallowed_missing_malformed_and_crlf_headers() {
        let broker = SecretBroker::new(["ALLOWED_VAR"]);

        // Disallowed variable -> PermissionDenied without calling lookup closure.
        let mut called = false;
        let err = resolve_secret_headers(
            &[],
            &[("X-Key".to_owned(), "FORBIDDEN_VAR".to_owned())],
            broker.allowed_envs(),
            |_| {
                called = true;
                Some("secret".to_owned())
            },
        )
        .unwrap_err();
        assert_eq!(err.code, WasmErrorCode::PermissionDenied);
        assert!(!called);

        // Allowed but unset -> InvalidParams without leaking values.
        let missing = resolve_secret_headers(
            &[],
            &[("X-Key".to_owned(), "ALLOWED_VAR".to_owned())],
            broker.allowed_envs(),
            |_| None,
        )
        .unwrap_err();
        assert_eq!(missing.code, WasmErrorCode::InvalidParams);

        // Unclosed `${` -> InvalidParams.
        let malformed = resolve_secret_headers(
            &[],
            &[("X-Key".to_owned(), "Bearer ${ALLOWED_VAR".to_owned())],
            broker.allowed_envs(),
            |_| Some("v".to_owned()),
        )
        .unwrap_err();
        assert_eq!(malformed.code, WasmErrorCode::InvalidParams);

        // CRLF injection in resolved secret value -> InvalidParams.
        let crlf = resolve_secret_headers(
            &[],
            &[("X-Key".to_owned(), "ALLOWED_VAR".to_owned())],
            broker.allowed_envs(),
            |_| Some("bad\r\nX-Injected: 1".to_owned()),
        )
        .unwrap_err();
        assert_eq!(crlf.code, WasmErrorCode::InvalidParams);
    }
}
