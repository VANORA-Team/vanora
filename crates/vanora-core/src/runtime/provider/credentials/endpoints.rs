//! Environment overrides for provider authentication and OAuth endpoints.
//!
//! Provider API base URLs are configured through `models.json`. OAuth, token,
//! issuer, and client-id values have no matching provider field, so deployments
//! that use a compatible proxy or a self-hosted identity service can set the
//! variables below. Every accessor keeps the public endpoint as its default and
//! ignores empty values.

use super::super::endpoint_env;

fn endpoint_or(variable: &str, default: String) -> String {
    endpoint_env(variable).unwrap_or(default)
}

fn endpoint(variable: &str, default: &str) -> String {
    endpoint_or(variable, default.to_owned())
}

fn join(base: &str, path: &str) -> String {
    format!("{}{}", base.trim_end_matches('/'), path)
}

const ANTHROPIC_AUTHORIZE_URL: &str = "https://claude.ai/oauth/authorize";
const ANTHROPIC_TOKEN_URL: &str = "https://platform.claude.com/v1/oauth/token";
const ANTHROPIC_CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";

pub(crate) fn anthropic_authorize_url() -> String {
    endpoint("ANTHROPIC_OAUTH_AUTHORIZE_URL", ANTHROPIC_AUTHORIZE_URL)
}

pub(crate) fn anthropic_token_url() -> String {
    endpoint("ANTHROPIC_OAUTH_TOKEN_URL", ANTHROPIC_TOKEN_URL)
}

pub(crate) fn anthropic_client_id() -> String {
    endpoint("ANTHROPIC_OAUTH_CLIENT_ID", ANTHROPIC_CLIENT_ID)
}

const OPENAI_AUTH_BASE_URL: &str = "https://auth.openai.com";
const OPENAI_OAUTH_RESOURCE_URL: &str = "https://api.openai.com/v1";
const OPENAI_CODEX_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";

fn openai_auth_base_url() -> String {
    endpoint("OPENAI_AUTH_BASE_URL", OPENAI_AUTH_BASE_URL)
}

pub(crate) fn openai_oauth_authorize_url() -> String {
    join(&openai_auth_base_url(), "/api/accounts/authorize")
}

pub(crate) fn openai_oauth_token_url() -> String {
    join(&openai_auth_base_url(), "/api/accounts/oauth/token")
}

pub(crate) fn openai_oauth_resource() -> String {
    endpoint("OPENAI_OAUTH_RESOURCE", OPENAI_OAUTH_RESOURCE_URL)
}

pub(crate) fn openai_codex_oauth_authorize_url() -> String {
    join(&openai_auth_base_url(), "/oauth/authorize")
}

pub(crate) fn openai_codex_oauth_token_url() -> String {
    join(&openai_auth_base_url(), "/oauth/token")
}

pub(crate) fn openai_codex_device_authorization_url() -> String {
    join(&openai_auth_base_url(), "/api/accounts/deviceauth/usercode")
}

pub(crate) fn openai_codex_device_token_url() -> String {
    join(&openai_auth_base_url(), "/api/accounts/deviceauth/token")
}

pub(crate) fn openai_codex_device_verification_url() -> String {
    join(&openai_auth_base_url(), "/codex/device")
}

pub(crate) fn openai_codex_device_redirect_url() -> String {
    join(&openai_auth_base_url(), "/deviceauth/callback")
}

pub(crate) fn openai_codex_client_id() -> String {
    endpoint("OPENAI_CODEX_OAUTH_CLIENT_ID", OPENAI_CODEX_CLIENT_ID)
}

const XAI_AUTH_BASE_URL: &str = "https://auth.x.ai";
const XAI_CLIENT_ID: &str = "b1a00492-073a-47ea-816f-4c329264a828";

fn xai_auth_base_url() -> String {
    endpoint("XAI_AUTH_BASE_URL", XAI_AUTH_BASE_URL)
}

pub(crate) fn xai_device_code_url() -> String {
    join(&xai_auth_base_url(), "/oauth2/device/code")
}

pub(crate) fn xai_token_url() -> String {
    join(&xai_auth_base_url(), "/oauth2/token")
}

pub(crate) fn xai_client_id() -> String {
    endpoint("XAI_OAUTH_CLIENT_ID", XAI_CLIENT_ID)
}

const META_AUTH_BASE_URL: &str = "https://auth.meta.com";
const META_CLIENT_ID: &str = "1031625952748946";
const META_API_KEY_MINT_URL: &str = "https://api.meta.ai/muse-code/key";

fn meta_auth_base_url() -> String {
    endpoint("META_AUTH_BASE_URL", META_AUTH_BASE_URL)
}

pub(crate) fn meta_device_authorization_url() -> String {
    join(&meta_auth_base_url(), "/oidc/device/authorization/")
}

pub(crate) fn meta_device_token_url() -> String {
    join(&meta_auth_base_url(), "/oidc/device/token/")
}

pub(crate) fn meta_api_key_mint_url() -> String {
    endpoint("META_API_KEY_MINT_URL", META_API_KEY_MINT_URL)
}

pub(crate) fn meta_client_id() -> String {
    endpoint("META_OAUTH_CLIENT_ID", META_CLIENT_ID)
}

const OPENROUTER_AUTHORIZE_URL: &str = "https://openrouter.ai/auth";
const OPENROUTER_TOKEN_URL: &str = "https://openrouter.ai/api/v1/auth/keys";

pub(crate) fn openrouter_authorize_url() -> String {
    endpoint("OPENROUTER_AUTHORIZE_URL", OPENROUTER_AUTHORIZE_URL)
}

pub(crate) fn openrouter_token_url() -> String {
    endpoint("OPENROUTER_TOKEN_URL", OPENROUTER_TOKEN_URL)
}

const GITHUB_COPILOT_API_BASE_URL: &str = "https://api.individual.githubcopilot.com";
const GITHUB_COPILOT_CLIENT_ID: &str = "Iv1.b507a08c87ecfe98";

pub(crate) fn github_copilot_api_base_url() -> String {
    endpoint("GITHUB_COPILOT_API_BASE_URL", GITHUB_COPILOT_API_BASE_URL)
        .trim_end_matches('/')
        .to_owned()
}

pub(crate) fn github_copilot_client_id() -> String {
    endpoint("GITHUB_COPILOT_OAUTH_CLIENT_ID", GITHUB_COPILOT_CLIENT_ID)
}

const KIMI_OAUTH_HOST: &str = "https://auth.kimi.com";
const KIMI_CLIENT_ID: &str = "17e5f671-d194-4dfb-9706-5516cb48c098";

pub(crate) fn kimi_oauth_host() -> String {
    endpoint_env("KIMI_CODE_OAUTH_HOST")
        .or_else(|| endpoint_env("KIMI_OAUTH_HOST"))
        .unwrap_or_else(|| KIMI_OAUTH_HOST.to_owned())
        .trim_end_matches('/')
        .to_owned()
}

pub(crate) fn kimi_client_id() -> String {
    endpoint("KIMI_CODE_OAUTH_CLIENT_ID", KIMI_CLIENT_ID)
}

const RADIUS_GATEWAY: &str = "https://radius.pi.dev";
const RADIUS_CLIENT_ID: &str = "pi-gateway";

pub(crate) fn radius_gateway(configured: Option<&str>) -> String {
    configured
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| endpoint_env("PI_RADIUS_GATEWAY"))
        .unwrap_or_else(|| RADIUS_GATEWAY.to_owned())
}

pub(crate) fn radius_client_id() -> String {
    endpoint("PI_RADIUS_OAUTH_CLIENT_ID", RADIUS_CLIENT_ID)
}
