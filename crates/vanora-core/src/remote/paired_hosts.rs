//! Saved LAN and Relay peers shared by Vanora clients.

use std::{
    collections::{BTreeMap, HashSet},
    path::PathBuf,
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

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

pub fn read_paired_hosts() -> Result<BTreeMap<String, PairedHost>> {
    let Some(connection) = state::open_existing(&paired_hosts_database()?)? else {
        return Ok(BTreeMap::new());
    };
    paired_hosts_in(&connection)
}

fn paired_hosts_in(connection: &rusqlite::Connection) -> Result<BTreeMap<String, PairedHost>> {
    let mut statement =
        connection.prepare("SELECT name, credentials FROM paired_hosts ORDER BY name")?;
    let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get::<_, String>(1)?)))?;
    rows.map(|row| {
        let (name, credentials) = row?;
        Ok((
            name,
            serde_json::from_str(&credentials).context("decode paired host credentials")?,
        ))
    })
    .collect()
}

/// Remove saved LAN and Relay entries for the same computer together.
pub fn forget_paired_host(certificate: &str) -> Result<()> {
    let Some(mut connection) = state::open_existing(&paired_hosts_database()?)? else {
        return Ok(());
    };
    let transaction =
        connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    for (name, credentials) in paired_hosts_in(&transaction)? {
        if credentials.certificate() == certificate {
            transaction.execute("DELETE FROM paired_hosts WHERE name = ?1", [name])?;
        }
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
    transaction.execute(
        "INSERT INTO paired_hosts (name, credentials) VALUES (?1, ?2)
         ON CONFLICT(name) DO UPDATE SET credentials = excluded.credentials",
        rusqlite::params![name, serde_json::to_string(credentials)?],
    )?;
    transaction.commit()?;
    Ok(name)
}
