//! Host administration messages for interactive provider authentication.

use serde::{Deserialize, Serialize};

pub const PROVIDER_AUTH_SUBPROTOCOL: &str = "vanora.provider-auth.v1";
pub const MAX_PROVIDER_AUTH_MESSAGE_BYTES: usize = 64 * 1024;

/// The first request starts one operation. Answers belong to the current prompt only.
#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ProviderAuthRequest {
    List,
    Login {
        provider: String,
        auth_type: LoginAuthType,
    },
    Logout {
        provider: String,
    },
    Answer {
        id: u64,
        value: String,
    },
}

/// Only display information and credential metadata travel back to the peer.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ProviderAuthEvent {
    Providers { providers: Vec<LoginProviderInfo> },
    Prompt { id: u64, prompt: LoginPrompt },
    Notice { notice: LoginNotice },
    LoggedIn { outcome: LoginOutcome },
    LoggedOut { removed: bool },
    Failed { error: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoginAuthType {
    #[serde(rename = "oauth")]
    OAuth,
    ApiKey,
}

impl LoginAuthType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OAuth => "oauth",
            Self::ApiKey => "api_key",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoginCredentialStatus {
    pub auth_type: LoginAuthType,
    pub source: String,
    /// Whether the stored OAuth credential is expired or inside its refresh window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expired: Option<bool>,
    /// Stored OAuth credential expiry as Unix milliseconds, when present and valid.
    #[serde(
        default,
        rename = "expiresAtMs",
        alias = "expires_at_ms",
        skip_serializing_if = "Option::is_none"
    )]
    pub expires_at_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoginProviderInfo {
    pub id: String,
    pub name: String,
    pub auth_type: LoginAuthType,
    pub status: Option<LoginCredentialStatus>,
    pub subscription: bool,
    pub login_label: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoginPromptOption {
    pub id: String,
    pub label: String,
    pub description: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoginPrompt {
    Secret {
        message: String,
        placeholder: Option<String>,
    },
    Text {
        message: String,
        placeholder: Option<String>,
    },
    Select {
        message: String,
        options: Vec<LoginPromptOption>,
    },
    ManualCode {
        message: String,
        placeholder: Option<String>,
    },
}

impl LoginPrompt {
    pub fn secret(message: impl Into<String>) -> Self {
        Self::Secret {
            message: message.into(),
            placeholder: None,
        }
    }

    pub fn text(message: impl Into<String>) -> Self {
        Self::Text {
            message: message.into(),
            placeholder: None,
        }
    }

    pub fn text_with_placeholder(
        message: impl Into<String>,
        placeholder: impl Into<String>,
    ) -> Self {
        Self::Text {
            message: message.into(),
            placeholder: Some(placeholder.into()),
        }
    }

    pub fn select(message: impl Into<String>, options: &[(&str, &str)]) -> Self {
        Self::Select {
            message: message.into(),
            options: options
                .iter()
                .map(|(id, label)| LoginPromptOption {
                    id: (*id).to_owned(),
                    label: (*label).to_owned(),
                    description: None,
                })
                .collect(),
        }
    }

    pub fn message(&self) -> &str {
        match self {
            Self::Secret { message, .. }
            | Self::Text { message, .. }
            | Self::Select { message, .. }
            | Self::ManualCode { message, .. } => message,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoginInfoLink {
    pub label: Option<String>,
    pub url: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoginNotice {
    Info {
        message: String,
        links: Vec<LoginInfoLink>,
    },
    AuthUrl {
        url: String,
        instructions: Option<String>,
    },
    DeviceCode {
        user_code: String,
        verification_uri: String,
        expires_in_seconds: Option<u64>,
    },
    Progress(String),
    /// The flow stopped waiting for a prompt because an out-of-band event
    /// completed the same step, such as the browser callback.
    ClearPrompt,
}

impl LoginNotice {
    pub fn info(message: impl Into<String>) -> Self {
        Self::Info {
            message: message.into(),
            links: Vec::new(),
        }
    }

    pub fn progress(message: impl Into<String>) -> Self {
        Self::Progress(message.into())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LoginOutcome {
    pub provider_id: String,
    pub provider_name: String,
    pub auth_type: LoginAuthType,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credential_status_expiry_fields_default_and_use_the_wire_name() {
        let legacy: LoginCredentialStatus = serde_json::from_value(serde_json::json!({
            "auth_type": "oauth",
            "source": "stored credential"
        }))
        .unwrap();
        assert_eq!(legacy.expired, None);
        assert_eq!(legacy.expires_at_ms, None);

        let status = LoginCredentialStatus {
            auth_type: LoginAuthType::OAuth,
            source: "stored credential".to_owned(),
            expired: Some(true),
            expires_at_ms: Some(1_700_000_000_000),
        };
        let value = serde_json::to_value(&status).unwrap();
        assert_eq!(value["expired"], serde_json::json!(true));
        assert_eq!(
            value["expiresAtMs"],
            serde_json::json!(1_700_000_000_000_u64)
        );
        let decoded: LoginCredentialStatus = serde_json::from_value(value).unwrap();
        assert_eq!(decoded, status);
        let alias: LoginCredentialStatus = serde_json::from_value(serde_json::json!({
            "auth_type": "oauth",
            "source": "stored credential",
            "expired": true,
            "expires_at_ms": 1_700_000_000_000_u64
        }))
        .unwrap();
        assert_eq!(alias, status);
    }

    #[test]
    fn auth_types_use_the_credential_store_names_on_the_wire() {
        // These names are persisted in credential files and printed by the CLI,
        // so they are a downstream contract rather than an internal mirror.
        for (auth_type, wire) in [
            (LoginAuthType::OAuth, "oauth"),
            (LoginAuthType::ApiKey, "api_key"),
        ] {
            assert_eq!(serde_json::to_value(auth_type).unwrap(), wire);
            assert_eq!(
                serde_json::from_value::<LoginAuthType>(serde_json::json!(wire)).unwrap(),
                auth_type
            );
        }
    }
}
