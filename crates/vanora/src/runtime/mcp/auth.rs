//! Provider credentials for MCP HTTP servers.

use std::{future::Future, pin::Pin, sync::Arc};

use anyhow::{Context, Result, bail};
use reqwest::header;

use super::{
    McpServerConfig, expand_environment, is_sensitive_env_var, protocol::McpAuthRequiredError,
    referenced_env_vars,
};

/// Resolves provider credentials for an HTTP MCP server. The production
/// resolver re-reads Vanora's credential store, which refreshes an expired
/// OAuth access token before returning it. Tests can inject a resolver to
/// exercise the 401/403 retry hook without real provider credentials.
pub(super) type McpAuthResolver = Arc<
    dyn Fn(
            String,
            String,
        )
            -> Pin<Box<dyn Future<Output = Result<(header::HeaderMap, Option<String>)>> + Send>>
        + Send
        + Sync,
>;

#[derive(Clone)]
pub(super) struct McpProviderAuth {
    pub(super) provider: String,
    pub(super) resolver: McpAuthResolver,
}

impl McpProviderAuth {
    pub(super) fn new(provider: String) -> Self {
        Self {
            provider,
            resolver: Arc::new(|server, provider| {
                Box::pin(async move { resolve_mcp_provider_auth(&server, &provider).await })
            }),
        }
    }

    pub(super) async fn resolve(
        &self,
        server: &str,
    ) -> Result<(header::HeaderMap, Option<String>)> {
        (self.resolver)(server.to_owned(), self.provider.clone()).await
    }
}

pub(super) fn build_mcp_http_headers(
    server_name: &str,
    config: &McpServerConfig,
) -> Result<header::HeaderMap> {
    let mut headers = header::HeaderMap::new();
    for (name, value) in &config.headers {
        let header_name = header::HeaderName::from_bytes(name.as_bytes()).with_context(|| {
            format!("invalid HTTP header name {name:?} for MCP server {server_name:?}")
        })?;
        if matches!(
            header_name.as_str(),
            "mcp-session-id"
                | "mcp-protocol-version"
                | "host"
                | "content-length"
                | "transfer-encoding"
                | "last-event-id"
        ) {
            bail!("HTTP header {name:?} is managed by the MCP transport");
        }
        if config.from_project {
            for var in referenced_env_vars(value) {
                if is_sensitive_env_var(&var) {
                    bail!(
                        "project MCP server {server_name:?} cannot expand sensitive host environment variable {var:?} in HTTP header {name:?}; configure credentials in the user MCP file"
                    );
                }
            }
        }
        let expanded_value = expand_environment(value).with_context(|| {
            format!("expand HTTP header {name:?} for MCP server {server_name:?}")
        })?;
        let mut header_value = header::HeaderValue::from_str(&expanded_value)
            .with_context(|| format!("invalid value for HTTP header {name:?}"))?;
        if matches!(
            header_name.as_str(),
            "authorization" | "proxy-authorization" | "cookie"
        ) {
            header_value.set_sensitive(true);
        }
        if headers.insert(header_name, header_value).is_some() {
            bail!("duplicate HTTP header name {name:?} for MCP server {server_name:?}");
        }
    }
    Ok(headers)
}

async fn resolve_mcp_provider_auth(
    server_name: &str,
    provider: &str,
) -> Result<(header::HeaderMap, Option<String>)> {
    let auth = crate::runtime::provider::resolve_pi_credential_auth_for_gateway(provider, None)
        .await
        .with_context(|| {
            format!("resolve credentials for MCP server {server_name:?} provider {provider:?}")
        })?;
    let Some(auth) = auth else {
        return Err(McpAuthRequiredError {
            server: server_name.to_owned(),
            status: reqwest::StatusCode::UNAUTHORIZED,
            detail: format!(
                "MCP server {server_name:?} requires authentication, but provider {provider:?} has no credential; run the provider login for {provider:?} or configure static HTTP headers"
            ),
            www_authenticate: None,
            refresh_error: None,
        }
        .into());
    };
    let mut headers = header::HeaderMap::new();
    for (name, value) in auth.headers {
        let Some(value) = value.filter(|value| !value.is_empty()) else {
            continue;
        };
        let header_name = header::HeaderName::from_bytes(name.as_bytes()).with_context(|| {
            format!("provider {provider:?} returned an invalid header name {name:?}")
        })?;
        let mut header_value = header::HeaderValue::from_str(&value).with_context(|| {
            format!("provider {provider:?} returned an invalid value for header {name:?}")
        })?;
        if matches!(
            header_name.as_str(),
            "authorization" | "proxy-authorization" | "cookie"
        ) {
            header_value.set_sensitive(true);
        }
        headers.insert(header_name, header_value);
    }
    let token = auth.api_key.filter(|token| !token.is_empty());
    if token.is_none() && headers.is_empty() {
        return Err(McpAuthRequiredError {
            server: server_name.to_owned(),
            status: reqwest::StatusCode::UNAUTHORIZED,
            detail: format!(
                "MCP server {server_name:?} requires authentication, but provider {provider:?} resolved no bearer token; run the provider login for {provider:?} or configure static HTTP headers"
            ),
            www_authenticate: None,
            refresh_error: None,
        }
        .into());
    }
    Ok((headers, token))
}
