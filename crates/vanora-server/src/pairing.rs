//! Pairing and revocation for the explicitly enabled LAN listener.

use anyhow::{Result, anyhow};
use axum::{
    Json, Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    routing::{delete, get, post},
};
use rusqlite::{OptionalExtension, params};
use uuid::Uuid;
use vanora_protocol::lan::{
    INVITE_TTL_SECONDS, PairedDevice, PairingChallenge, PairingRequest, PairingResponse,
};

use crate::{
    ServerState,
    access::{authorize, bearer},
    grants::{SessionGrantStore, now_ms, token_digest},
};

pub(crate) const DEVICE_TOKEN_PREFIX: &str = "vlan_";
pub(crate) const SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS lan_invitation (
    slot INTEGER PRIMARY KEY CHECK (slot = 1),
    code_hash BLOB NOT NULL,
    expires_ms INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS lan_devices (
    id TEXT PRIMARY KEY NOT NULL,
    name TEXT NOT NULL,
    token_hash BLOB NOT NULL UNIQUE
);";

pub(crate) fn routes(router: Router<ServerState>) -> Router<ServerState> {
    router
        .route("/v2/lan/invitations", post(invite))
        .route("/v2/lan/pair", post(pair))
        .route("/v2/lan/devices", get(list))
        .route("/v2/lan/devices/{id}", delete(revoke))
}

fn secret() -> String {
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

impl SessionGrantStore {
    fn issue_invitation(&self) -> Result<PairingChallenge> {
        let code = secret();
        let expires_ms = now_ms()?
            .checked_add(INVITE_TTL_SECONDS as i64 * 1000)
            .ok_or_else(|| anyhow!("LAN invitation expiration overflow"))?;
        self.connection()?.execute(
            "INSERT OR REPLACE INTO lan_invitation (slot, code_hash, expires_ms) VALUES (1, ?1, ?2)",
            params![token_digest(&code), expires_ms],
        )?;
        Ok(PairingChallenge { code })
    }

    fn redeem_invitation(
        &self,
        code: &str,
        device_name: String,
    ) -> Result<Option<PairingResponse>> {
        let mut connection = self.connection()?;
        let transaction = connection.transaction()?;
        let deleted = transaction.execute(
            "DELETE FROM lan_invitation WHERE code_hash = ?1 AND expires_ms > ?2",
            params![token_digest(code), now_ms()?],
        )?;
        if deleted == 0 {
            return Ok(None);
        }
        let device = PairedDevice {
            id: Uuid::new_v4().to_string(),
            name: device_name,
        };
        let bearer_token = format!("{DEVICE_TOKEN_PREFIX}{}", secret());
        transaction.execute(
            "INSERT INTO lan_devices (id, name, token_hash) VALUES (?1, ?2, ?3)",
            params![device.id, device.name, token_digest(&bearer_token)],
        )?;
        transaction.commit()?;
        Ok(Some(PairingResponse {
            device,
            bearer_token,
        }))
    }

    pub(crate) fn lookup_lan_device(&self, token: &str) -> Result<Option<String>> {
        Ok(self
            .connection()?
            .query_row(
                "SELECT id FROM lan_devices WHERE token_hash = ?1",
                [token_digest(token)],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub(crate) fn lan_device_active(&self, id: &str) -> Result<bool> {
        Ok(self.connection()?.query_row(
            "SELECT EXISTS(SELECT 1 FROM lan_devices WHERE id = ?1)",
            [id],
            |row| row.get(0),
        )?)
    }
}

type PrivateJson<T> = ([(header::HeaderName, &'static str); 1], Json<T>);

async fn invite(
    State(state): State<ServerState>,
    headers: HeaderMap,
) -> Result<PrivateJson<PairingChallenge>, StatusCode> {
    authorize(&headers, &state.owner_token)?;
    let challenge = blocking(move || state.grants.issue_invitation()).await?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(challenge)))
}

async fn pair(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Json(request): Json<PairingRequest>,
) -> Result<PrivateJson<PairingResponse>, StatusCode> {
    if headers.contains_key(header::ORIGIN) {
        return Err(StatusCode::FORBIDDEN);
    }
    let code = bearer(&headers)?.to_owned();
    let name = request.device_name.trim().to_owned();
    if name.is_empty() || name.len() > 128 || name.chars().any(char::is_control) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let response = blocking(move || state.grants.redeem_invitation(&code, name))
        .await?
        .ok_or(StatusCode::UNAUTHORIZED)?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(response)))
}

async fn list(
    State(state): State<ServerState>,
    headers: HeaderMap,
) -> Result<Json<Vec<PairedDevice>>, StatusCode> {
    authorize(&headers, &state.owner_token)?;
    blocking(move || {
        let conn = state.grants.connection()?;
        let mut query = conn.prepare("SELECT id, name FROM lan_devices ORDER BY name, id")?;
        Ok(query
            .query_map([], |row| {
                Ok(PairedDevice {
                    id: row.get(0)?,
                    name: row.get(1)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    })
    .await
    .map(Json)
}

async fn revoke(
    State(state): State<ServerState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<StatusCode, StatusCode> {
    authorize(&headers, &state.owner_token)?;
    if blocking(move || {
        Ok(state
            .grants
            .connection()?
            .execute("DELETE FROM lan_devices WHERE id = ?1", [id])?)
    })
    .await?
        == 0
    {
        Err(StatusCode::NOT_FOUND)
    } else {
        Ok(StatusCode::NO_CONTENT)
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T, StatusCode> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invitation_is_single_use_and_device_is_revocable() -> Result<()> {
        let root = tempfile::tempdir()?;
        let store = SessionGrantStore::open(root.path().join("grants.sqlite"))?;
        let challenge = store.issue_invitation()?;
        assert!(
            store
                .redeem_invitation("wrong", "Test device".into())?
                .is_none()
        );
        let paired = store
            .redeem_invitation(&challenge.code, "Test device".into())?
            .unwrap();
        assert!(
            store
                .redeem_invitation(&challenge.code, "Other device".into())?
                .is_none()
        );
        assert_eq!(
            store.lookup_lan_device(&paired.bearer_token)?.as_deref(),
            Some(paired.device.id.as_str())
        );
        store
            .connection()?
            .execute("DELETE FROM lan_devices WHERE id = ?1", [&paired.device.id])?;
        assert!(!store.lan_device_active(&paired.device.id)?);
        assert!(store.lookup_lan_device(&paired.bearer_token)?.is_none());
        let expired = store.issue_invitation()?;
        store
            .connection()?
            .execute("UPDATE lan_invitation SET expires_ms = 0", [])?;
        assert!(
            store
                .redeem_invitation(&expired.code, "Late device".into())?
                .is_none()
        );
        Ok(())
    }
}
