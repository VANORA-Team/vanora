//! Local, account-bound device trust for Vanora OAuth sign-ins.

use std::{path::Path, time::Duration};

use anyhow::{Context, Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use reqwest::{Client, StatusCode, header, redirect};
use serde_json::{Value, json};

use super::super::vanora_api::{ID, issuer, oauth_subject};
use super::{
    AuthFileLock, auth_location_for, auth_location_for_paths, legacy_vanora_auth_path, now_millis,
    oauth_refresh_window_ms, read_auth_data, refresh_provider_credential, vanora_auth_path,
    write_auth_data_atomically,
};

const FIELD: &str = "accountDeviceKey";
const MAX_RESPONSE_BYTES: usize = 4096;

/// Read the signed-in account's key locally, even when its access token has expired.
pub fn account_device_key() -> Result<Option<[u8; 32]>> {
    Ok(device_login()?.1)
}

pub(crate) fn device_login() -> Result<(Option<String>, Option<[u8; 32]>)> {
    let Some(location) = auth_location_for(ID)? else {
        return Ok((None, None));
    };
    let credential = &location.data[ID];
    Ok((
        oauth_access(credential).and_then(oauth_subject),
        cached_key(credential),
    ))
}

/// Backfill pre-upgrade OAuth logins. A cache hit never refreshes a token or contacts the issuer.
pub async fn ensure_account_device_key() -> Result<bool> {
    ensure_at(
        &vanora_auth_path()?,
        &legacy_vanora_auth_path()?,
        request_key,
    )
    .await
}

fn oauth_access(credential: &Value) -> Option<&str> {
    if credential.get("type")?.as_str()? != "oauth" {
        return None;
    }
    credential.get("access")?.as_str()
}

fn bound_cache(credential: &Value) -> Option<&Value> {
    let subject = oauth_subject(oauth_access(credential)?)?;
    let cache = credential.get(FIELD)?;
    (cache.get("subject")?.as_str()? == subject).then_some(cache)
}

fn cached_key(credential: &Value) -> Option<[u8; 32]> {
    let cache = bound_cache(credential)?;
    #[cfg(windows)]
    {
        let protected = STANDARD.decode(cache.get("dpapi")?.as_str()?).ok()?;
        windows_crypt(&protected, cache.get("subject")?.as_str()?, false)
            .ok()?
            .try_into()
            .ok()
    }
    #[cfg(not(windows))]
    decode_key(cache)
}

pub(super) fn retain_for_same_account(previous: Option<&Value>, next: &mut Value) {
    if let Some(cache) = previous.and_then(bound_cache)
        && let Some(subject) = oauth_access(next).and_then(oauth_subject)
        && cache.get("subject").and_then(Value::as_str) == Some(subject.as_str())
    {
        next[FIELD] = cache.clone();
    }
}

pub(crate) async fn refresh_after_login(path: &Path, access: &str) -> Result<bool> {
    let Some(subject) = oauth_subject(access) else {
        return Ok(false);
    };
    let key = request_key(access).await?;
    save_key(path, None, access, &subject, key).await
}

async fn ensure_at(
    path: &Path,
    legacy: &Path,
    fetch: impl AsyncFn(&str) -> Result<[u8; 32]>,
) -> Result<bool> {
    let Some(location) = auth_location_for_paths(path, legacy, ID)? else {
        return Ok(false);
    };
    let credential = &location.data[ID];
    let Some(access) = oauth_access(credential) else {
        return Ok(false);
    };
    if cached_key(credential).is_some() {
        return Ok(true);
    }
    let Some(subject) = oauth_subject(access) else {
        return Ok(false);
    };
    let expires = credential["expires"]
        .as_u64()
        .context("Vanora OAuth credential has invalid expiry")?;
    let mut access = access.to_owned();
    if u128::from(expires) <= now_millis()?.saturating_add(oauth_refresh_window_ms(ID)) {
        let refresh = credential["refresh"]
            .as_str()
            .filter(|token| !token.is_empty())
            .context("Vanora OAuth credential has no refresh token")?;
        access = refresh_provider_credential(&location.path, path, ID, refresh, None, None).await?;
        if oauth_subject(&access).as_deref() != Some(subject.as_str()) {
            return Ok(false);
        }
    }
    let key = fetch(&access).await?;
    save_key(path, Some(legacy), &access, &subject, key).await
}

async fn save_key(
    path: &Path,
    legacy: Option<&Path>,
    access: &str,
    subject: &str,
    key: [u8; 32],
) -> Result<bool> {
    let _lock = AuthFileLock::acquire(path).await?;
    let mut data = read_auth_data(path)?.unwrap_or_else(|| json!({}));
    let credentials = data.as_object_mut().context("invalid credential store")?;
    if !credentials.contains_key(ID)
        && let Some(legacy) = legacy
        && let Some(mut fallback) = read_auth_data(legacy)?
        && let Some(credential) = fallback.get_mut(ID)
    {
        credentials.insert(ID.to_owned(), credential.take());
    }
    let Some(credential) = credentials.get_mut(ID) else {
        return Ok(false);
    };
    if oauth_access(credential) != Some(access) {
        return Ok(false);
    }
    #[cfg(windows)]
    let cache =
        json!({"subject": subject, "dpapi": STANDARD.encode(windows_crypt(&key, subject, true)?)});
    #[cfg(not(windows))]
    let cache = json!({"subject": subject, "key": STANDARD.encode(key)});
    credential[FIELD] = cache;
    write_auth_data_atomically(path, &data)?;
    Ok(true)
}

fn key_request(access: &str) -> Result<reqwest::RequestBuilder> {
    let client = Client::builder()
        .https_only(true)
        .redirect(redirect::Policy::none())
        .timeout(Duration::from_secs(4))
        .build()?;
    Ok(client
        .get(format!(
            "{}/vanora-identity/v1/account/device-key",
            issuer()
        ))
        .header(header::ACCEPT, "application/json")
        .bearer_auth(access))
}

async fn request_key(access: &str) -> Result<[u8; 32]> {
    let mut response = key_request(access)?.send().await?;
    ensure!(
        response.status() == StatusCode::OK,
        "Vanora device key request failed (HTTP {})",
        response.status().as_u16()
    );
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            chunk.len() <= MAX_RESPONSE_BYTES - body.len(),
            "Vanora device key response is too large"
        );
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body)
        .ok()
        .as_ref()
        .and_then(decode_key)
        .context("invalid Vanora device key response")
}

fn decode_key(value: &Value) -> Option<[u8; 32]> {
    STANDARD
        .decode(value.get("key")?.as_str()?)
        .ok()?
        .try_into()
        .ok()
}

#[cfg(windows)]
fn windows_crypt(bytes: &[u8], subject: &str, protect: bool) -> Result<Vec<u8>> {
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::Cryptography::{
            CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
        },
    };

    fn blob(bytes: &[u8]) -> Result<CRYPT_INTEGER_BLOB> {
        Ok(CRYPT_INTEGER_BLOB {
            cbData: bytes.len().try_into()?,
            pbData: bytes.as_ptr().cast_mut(),
        })
    }
    let input = blob(bytes)?;
    let entropy = blob(subject.as_bytes())?;
    let mut output = CRYPT_INTEGER_BLOB::default();
    let result = unsafe {
        if protect {
            CryptProtectData(
                &input,
                null(),
                &entropy,
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        } else {
            CryptUnprotectData(
                &input,
                null_mut(),
                &entropy,
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        }
    };
    if result == 0 {
        return Err(std::io::Error::last_os_error()).context("protect Vanora account device key");
    }
    ensure!(!output.pbData.is_null(), "empty DPAPI response");
    let result = unsafe {
        let buffer = std::slice::from_raw_parts_mut(output.pbData, output.cbData as usize);
        let result = buffer.to_vec();
        buffer.fill(0);
        LocalFree(output.pbData.cast());
        result
    };
    Ok(result)
}

#[cfg(test)]
mod tests {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;

    use super::super::{remove_provider_credential_in, store_provider_credential_at};
    use super::*;
    use crate::runtime::provider::vanora_api::client_id;

    const KEY: [u8; 32] = [0xff; 32];

    fn oauth(subject: &str, session: &str) -> Value {
        let claims = json!({"iss": issuer(), "azp": client_id(), "sub": subject, "sid": session});
        let payload = URL_SAFE_NO_PAD.encode(claims.to_string());
        json!({
            "type": "oauth",
            "access": format!("header.{payload}.signature"),
            "refresh": "fixture",
            "expires": u64::MAX
        })
    }

    async fn unexpected_fetch(_: &str) -> Result<[u8; 32]> {
        panic!("this credential must not cause a request")
    }

    #[tokio::test]
    async fn request_uses_only_the_trusted_identity_endpoint() -> Result<()> {
        let request = key_request("test-access")?.build()?;
        assert_eq!(request.method(), reqwest::Method::GET);
        assert_eq!(
            request.url().as_str(),
            "https://auth.vanora.dev/realms/vanora/vanora-identity/v1/account/device-key"
        );
        assert_eq!(
            request.headers()[header::AUTHORIZATION],
            "Bearer test-access"
        );
        assert!(request.body().is_none());
        Ok(())
    }

    #[test]
    fn only_padded_standard_base64_of_exactly_32_bytes_is_accepted() {
        let encoded = STANDARD.encode(KEY);
        assert_eq!(decode_key(&json!({"key": encoded})), Some(KEY));
        for malformed in [
            encoded.trim_end_matches('=').to_owned(),
            URL_SAFE_NO_PAD.encode(KEY),
            STANDARD.encode([0; 31]),
            STANDARD.encode([0; 33]),
        ] {
            assert!(decode_key(&json!({"key": malformed})).is_none());
        }
    }

    #[tokio::test]
    async fn backfill_and_relogin_keep_an_offline_key_only_for_the_same_account() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("auth.json");
        let legacy = directory.path().join("agent/auth.json");
        let initial = oauth("alice", "original");
        store_provider_credential_at(&legacy, ID, initial.clone()).await?;
        store_provider_credential_at(&path, "other", json!({"type": "api_key"})).await?;
        let fetched = ensure_at(&path, &legacy, async |access| {
            assert_eq!(Some(access), oauth_access(&initial));
            Ok(KEY)
        })
        .await?;
        assert!(fetched);
        let data = read_auth_data(&path)?.unwrap();
        assert_eq!(cached_key(&data[ID]), Some(KEY));
        assert_eq!(data["other"]["type"], "api_key");
        #[cfg(windows)]
        assert!(!data.to_string().contains(&STANDARD.encode(KEY)));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path)?.permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        let mut relogin = oauth("alice", "another-session");
        relogin["expires"] = json!(1);
        store_provider_credential_at(&path, ID, relogin).await?;
        assert!(ensure_at(&path, &legacy, unexpected_fetch).await?);
        let mut data = read_auth_data(&path)?.unwrap();
        assert_eq!(cached_key(&data[ID]), Some(KEY));
        data[ID]["access"] = oauth("bob", "another-session")["access"].clone();
        assert!(cached_key(&data[ID]).is_none());
        store_provider_credential_at(&path, ID, oauth("bob", "new")).await?;
        assert!(read_auth_data(&path)?.unwrap()[ID].get(FIELD).is_none());
        Ok(())
    }

    #[tokio::test]
    async fn static_tokens_and_untrusted_claims_do_not_trigger_backfill() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("auth.json");
        let legacy = directory.path().join("agent/auth.json");
        assert!(!ensure_at(&path, &legacy, unexpected_fetch).await?);
        let mut static_token = oauth("alice", "old");
        static_token["type"] = json!("api_key");
        static_token["key"] = static_token["access"].clone();
        store_provider_credential_at(&path, ID, static_token).await?;
        assert!(!ensure_at(&path, &legacy, unexpected_fetch).await?);
        for claims in [
            json!({"iss": "https://untrusted.invalid", "azp": client_id(), "sub": "alice"}),
            json!({"iss": issuer(), "azp": "other", "sub": "alice"}),
            json!({"iss": issuer(), "azp": client_id(), "sub": ""}),
        ] {
            let payload = URL_SAFE_NO_PAD.encode(claims.to_string());
            let invalid = json!({"type": "oauth", "access": format!("header.{payload}.signature")});
            store_provider_credential_at(&path, ID, invalid).await?;
            assert!(!ensure_at(&path, &legacy, unexpected_fetch).await?);
        }
        Ok(())
    }

    #[tokio::test]
    async fn failed_backfill_is_retryable_and_logout_clears_both_stores() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("auth.json");
        let legacy = directory.path().join("agent/auth.json");
        let login = oauth("alice", "original");
        store_provider_credential_at(&path, ID, login.clone()).await?;
        let failed = ensure_at(&path, &legacy, async |_| anyhow::bail!("offline")).await;
        assert!(failed.is_err());
        assert_eq!(read_auth_data(&path)?.unwrap()[ID], login);
        assert!(ensure_at(&path, &legacy, async |_| Ok(KEY)).await?);
        let cached = read_auth_data(&path)?.unwrap()[ID].clone();
        assert_eq!(cached_key(&cached), Some(KEY));
        store_provider_credential_at(&legacy, ID, cached).await?;
        assert!(remove_provider_credential_in(&path, &legacy, ID).await?);
        assert!(read_auth_data(&path)?.unwrap().get(ID).is_none());
        assert!(read_auth_data(&legacy)?.unwrap().get(ID).is_none());
        assert!(!ensure_at(&path, &legacy, unexpected_fetch).await?);
        Ok(())
    }

    #[tokio::test]
    async fn late_responses_cannot_restore_trust_after_account_switch_or_logout() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("auth.json");
        let legacy = directory.path().join("agent/auth.json");
        store_provider_credential_at(&path, ID, oauth("alice", "first")).await?;
        let switched = ensure_at(&path, &legacy, async |_| {
            store_provider_credential_at(&path, ID, oauth("bob", "second")).await?;
            Ok(KEY)
        })
        .await?;
        assert!(!switched);
        assert!(read_auth_data(&path)?.unwrap()[ID].get(FIELD).is_none());
        let logged_out = ensure_at(&path, &legacy, async |_| {
            assert!(remove_provider_credential_in(&path, &legacy, ID).await?);
            Ok(KEY)
        })
        .await?;
        assert!(!logged_out);
        assert!(read_auth_data(&path)?.unwrap().get(ID).is_none());
        Ok(())
    }
}
