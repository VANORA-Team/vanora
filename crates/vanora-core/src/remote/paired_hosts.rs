//! Saved LAN and Relay peers shared by Vanora clients.

use std::{
    collections::{BTreeMap, HashSet},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use zeroize::Zeroizing;

use super::{
    LanHostCredentials, RemoteOptions, RemotePeer,
    relay::{RelayHostCredentials, RelaySettings},
};
use crate::runtime::storage::state;

#[derive(Clone, Deserialize, Serialize)]
#[serde(untagged)]
pub enum PairedHost {
    Lan(LanHostCredentials),
    Relay(RelayHostCredentials),
}

impl PairedHost {
    pub fn certificate(&self) -> &str {
        match self {
            Self::Lan(credentials) => credentials.certificate(),
            Self::Relay(credentials) => credentials.certificate(),
        }
    }

    pub fn peer(&self) -> Result<RemotePeer> {
        match self {
            Self::Lan(credentials) => credentials.peer(),
            Self::Relay(credentials) => {
                let options = RemoteOptions::load()?;
                let settings = RelaySettings::from_configured_url(options.relay_url.as_deref())?;
                credentials.peer(&settings, || {
                    Box::pin(crate::runtime::resolve_vanora_relay_token())
                })
            }
        }
    }

    fn same_host(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Lan(left), Self::Lan(right)) => left.same_host(right),
            (Self::Relay(left), Self::Relay(right)) => left.same_host(right),
            _ => false,
        }
    }
}

fn paired_hosts_database() -> Result<PathBuf> {
    Ok(state::path(&crate::runtime::resolve_agent_dir()?))
}

fn vault_dir_for_connection(connection: &rusqlite::Connection) -> PathBuf {
    if let Some(db_path) = connection.path().filter(|path| !path.is_empty())
        && let Some(parent) = Path::new(db_path)
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
    {
        return parent.to_path_buf();
    }
    crate::runtime::resolve_agent_dir().unwrap_or_else(|_| PathBuf::from("."))
}

fn encrypt_paired_host_json(vault_dir: &Path, credentials: &PairedHost) -> Result<String> {
    let mut value = serde_json::to_value(credentials).context("encode paired host credentials")?;
    let certificate = credentials.certificate();
    if let Some(object) = value.as_object_mut() {
        if let Some(raw_token) = object
            .get("bearer_token")
            .and_then(Value::as_str)
            .map(str::to_owned)
        {
            let aad = format!("vanora:paired_host:v1:{certificate}:bearer_token");
            let encrypted =
                crate::secret_vault::encrypt_string_if_available(vault_dir, &aad, &raw_token)?;
            if encrypted != raw_token {
                object.insert("bearer_token".to_owned(), Value::String(encrypted));
            }
        }
        if let Some(seed_array) = object.get("device_seed").and_then(Value::as_array)
            && seed_array.len() == 32
        {
            let mut seed = Zeroizing::new([0u8; 32]);
            let mut valid = true;
            for (index, item) in seed_array.iter().enumerate() {
                let Some(byte) = item.as_u64().and_then(|value| u8::try_from(value).ok()) else {
                    valid = false;
                    break;
                };
                seed[index] = byte;
            }
            if valid {
                let aad = format!("vanora:paired_host:v1:{certificate}:device_seed");
                if let Some(encrypted) =
                    crate::secret_vault::encrypt_bytes_if_available(vault_dir, &aad, &*seed)?
                {
                    object.insert("device_seed".to_owned(), Value::String(encrypted));
                }
            }
        }
    }
    serde_json::to_string(&value).context("serialize paired host credentials")
}

fn decrypt_paired_host_json(vault_dir: &Path, raw: &str) -> Result<PairedHost> {
    let mut value: Value = serde_json::from_str(raw).context("decode paired host credentials")?;
    let certificate = value
        .get("certificate")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    if let Some(object) = value.as_object_mut() {
        if let Some(raw_token) = object
            .get("bearer_token")
            .and_then(Value::as_str)
            .map(str::to_owned)
            && crate::secret_vault::is_encrypted(&raw_token)
        {
            let aad = format!("vanora:paired_host:v1:{certificate}:bearer_token");
            let decrypted =
                crate::secret_vault::decrypt_string_if_encrypted(vault_dir, &aad, &raw_token)?;
            object.insert("bearer_token".to_owned(), Value::String(decrypted));
        }
        if let Some(raw_seed) = object
            .get("device_seed")
            .and_then(Value::as_str)
            .map(str::to_owned)
            && crate::secret_vault::is_encrypted(&raw_seed)
        {
            let aad = format!("vanora:paired_host:v1:{certificate}:device_seed");
            let bytes = crate::secret_vault::decrypt_bytes(vault_dir, &aad, &raw_seed)?;
            ensure!(
                bytes.len() == 32,
                "invalid encrypted Relay device seed length"
            );
            object.insert(
                "device_seed".to_owned(),
                Value::Array(bytes.iter().copied().map(Value::from).collect()),
            );
        }
    }
    serde_json::from_value(value).context("decode paired host credentials")
}

pub fn read_paired_hosts() -> Result<BTreeMap<String, PairedHost>> {
    let Some(connection) = state::open_existing(&paired_hosts_database()?)? else {
        return Ok(BTreeMap::new());
    };
    paired_hosts_in(&connection)
}

fn paired_hosts_in(connection: &rusqlite::Connection) -> Result<BTreeMap<String, PairedHost>> {
    let vault_dir = vault_dir_for_connection(connection);
    let mut statement =
        connection.prepare("SELECT name, credentials FROM paired_hosts ORDER BY name")?;
    let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get::<_, String>(1)?)))?;
    rows.map(|row| {
        let (name, credentials) = row?;
        Ok((name, decrypt_paired_host_json(&vault_dir, &credentials)?))
    })
    .collect()
}

/// Remove saved LAN and Relay entries for the same computer together.
pub fn forget_paired_host(certificate: &str) -> Result<()> {
    let Some(mut connection) = state::open_existing(&paired_hosts_database()?)? else {
        return Ok(());
    };
    forget_paired_host_in(&mut connection, certificate)
}

fn forget_paired_host_in(connection: &mut rusqlite::Connection, certificate: &str) -> Result<()> {
    let transaction =
        connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    // Match against the cleartext `certificate` field directly so users can
    // forget a host even while the secret vault is locked.
    let mut names_to_delete = Vec::new();
    {
        let mut statement = transaction.prepare("SELECT name, credentials FROM paired_hosts")?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (name, raw) = row?;
            let value: Value =
                serde_json::from_str(&raw).context("decode paired host credentials")?;
            if value.get("certificate").and_then(Value::as_str) == Some(certificate) {
                names_to_delete.push(name);
            }
        }
    }
    for name in names_to_delete {
        transaction.execute("DELETE FROM paired_hosts WHERE name = ?1", [name])?;
    }
    transaction.commit()?;
    Ok(())
}

pub fn save_paired_host(
    base: String,
    credentials: &PairedHost,
    reserved: &HashSet<String>,
) -> Result<String> {
    let mut connection = state::open(&paired_hosts_database()?)?;
    save_paired_host_in(&mut connection, base, credentials, reserved)
}

fn save_paired_host_in(
    connection: &mut rusqlite::Connection,
    base: String,
    credentials: &PairedHost,
    reserved: &HashSet<String>,
) -> Result<String> {
    let vault_dir = vault_dir_for_connection(connection);
    let transaction =
        connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let hosts = paired_hosts_in(&transaction)?;
    let available_name = |name: &str| {
        !reserved.contains(name)
            && hosts
                .get(name)
                .is_none_or(|previous| previous.same_host(credentials))
    };
    let name = if available_name(&base) {
        base
    } else {
        (2..)
            .map(|index| format!("{base}-{index}"))
            .find(|candidate| available_name(candidate))
            .context("no available paired host name")?
    };
    let payload = encrypt_paired_host_json(&vault_dir, credentials)?;
    transaction.execute(
        "INSERT INTO paired_hosts (name, credentials) VALUES (?1, ?2)
         ON CONFLICT(name) DO UPDATE SET credentials = excluded.credentials",
        rusqlite::params![name, payload],
    )?;
    transaction.commit()?;
    Ok(name)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn lan_host(cert: &str, token: &str) -> PairedHost {
        serde_json::from_value(json!({
            "url": "https://127.0.0.1:7717",
            "certificate": cert,
            "bearer_token": token,
        }))
        .expect("valid LAN host fixture")
    }

    fn relay_host(cert: &str, token: &str, seed: [u8; 32]) -> PairedHost {
        serde_json::from_value(json!({
            "route": {
                "relay": "wss://relay.vanora.dev",
                "host_id": "host-1"
            },
            "device_seed": seed.to_vec(),
            "certificate": cert,
            "bearer_token": token,
        }))
        .expect("valid Relay host fixture")
    }

    #[test]
    fn paired_host_secrets_encrypt_in_sqlite_validate_certificate_aad_and_allow_locked_forget()
    -> Result<()> {
        let directory = tempfile::tempdir()?;
        let db_path = state::path(directory.path());
        let mut connection = state::open(&db_path)?;

        // Seed one legacy plaintext row before turning on the vault key.
        let legacy_cert = "-----BEGIN CERTIFICATE-----\nLEGACY\n-----END CERTIFICATE-----";
        let legacy_host = lan_host(legacy_cert, "legacy-plain-token");
        connection.execute(
            "INSERT INTO paired_hosts (name, credentials) VALUES (?1, ?2)",
            rusqlite::params!["legacy", serde_json::to_string(&legacy_host)?],
        )?;

        let _vault = crate::secret_vault::set_test_vault_key(directory.path(), Some([0x6Du8; 32]));
        let lan_cert = "-----BEGIN CERTIFICATE-----\nLAN\n-----END CERTIFICATE-----";
        let relay_cert = "-----BEGIN CERTIFICATE-----\nRELAY\n-----END CERTIFICATE-----";
        let seed = [0x99u8; 32];

        save_paired_host_in(
            &mut connection,
            "office".to_owned(),
            &lan_host(lan_cert, "lan-bearer-secret"),
            &HashSet::new(),
        )?;
        save_paired_host_in(
            &mut connection,
            "cloud".to_owned(),
            &relay_host(relay_cert, "relay-bearer-secret", seed),
            &HashSet::new(),
        )?;

        // Stored SQLite rows keep route/url/certificate readable while encrypting secrets.
        let office_raw: String = connection.query_row(
            "SELECT credentials FROM paired_hosts WHERE name = 'office'",
            [],
            |row| row.get(0),
        )?;
        assert!(!office_raw.contains("lan-bearer-secret"));
        let office_json: Value = serde_json::from_str(&office_raw)?;
        assert_eq!(office_json["certificate"], lan_cert);
        assert!(crate::secret_vault::is_encrypted(
            office_json["bearer_token"].as_str().unwrap()
        ));

        let cloud_raw: String = connection.query_row(
            "SELECT credentials FROM paired_hosts WHERE name = 'cloud'",
            [],
            |row| row.get(0),
        )?;
        assert!(!cloud_raw.contains("relay-bearer-secret"));
        let cloud_json: Value = serde_json::from_str(&cloud_raw)?;
        assert_eq!(cloud_json["certificate"], relay_cert);
        assert!(crate::secret_vault::is_encrypted(
            cloud_json["bearer_token"].as_str().unwrap()
        ));
        assert!(crate::secret_vault::is_encrypted(
            cloud_json["device_seed"].as_str().unwrap()
        ));

        // Reading back decrypts both encrypted rows and the legacy plaintext row.
        let hosts = paired_hosts_in(&connection)?;
        assert_eq!(hosts.len(), 3);
        match &hosts["legacy"] {
            PairedHost::Lan(creds) => assert_eq!(creds.parts().2, "legacy-plain-token"),
            PairedHost::Relay(_) => panic!("expected LAN host"),
        }
        match &hosts["office"] {
            PairedHost::Lan(creds) => assert_eq!(creds.parts().2, "lan-bearer-secret"),
            PairedHost::Relay(_) => panic!("expected LAN host"),
        }
        match &hosts["cloud"] {
            PairedHost::Relay(creds) => {
                assert_eq!(creds.parts().2, &seed);
                assert_eq!(creds.parts().4, "relay-bearer-secret");
            }
            PairedHost::Lan(_) => panic!("expected Relay host"),
        }

        // Tampering with the stored certificate invalidates the AAD authentication tag.
        let mut tampered = office_json;
        tampered["certificate"] =
            json!("-----BEGIN CERTIFICATE-----\nEVIL\n-----END CERTIFICATE-----");
        assert!(decrypt_paired_host_json(directory.path(), &tampered.to_string()).is_err());

        // Forgetting a host still works when the vault is locked.
        let _locked = crate::secret_vault::set_test_vault_key(directory.path(), None);
        assert!(paired_hosts_in(&connection).is_err());
        forget_paired_host_in(&mut connection, lan_cert)?;
        forget_paired_host_in(&mut connection, relay_cert)?;
        let remaining = paired_hosts_in(&connection)?;
        assert_eq!(remaining.keys().collect::<Vec<_>>(), vec!["legacy"]);
        Ok(())
    }
}
