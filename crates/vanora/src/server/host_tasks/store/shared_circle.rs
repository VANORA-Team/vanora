//! Durable host publications and scoped credentials for shared circles.

mod tasks;

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use anyhow::{Context, Result};
use ring::rand::{SecureRandom, SystemRandom};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::protocol::host_task::HostTaskRecord;
use crate::protocol::shared_circle::{
    SharedCircleCredential, SharedCirclePublication, SharedWorkspace, SharedWorkspacePublication,
};
use crate::server::{grants::token_digest, sync::mutex_lock};

use super::{DirectoryIdentity, Store, now_ms};
use crate::server::host_tasks::{
    TaskError, check_task_control_metadata, ensure_separate_directory, path_string,
    target_directory,
};

const CREDENTIAL_PREFIX: &str = "vsc_";
const CREDENTIAL_LIFETIME_MS: u64 = 5 * 60 * 1000;

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS relay_workspace_policy (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    workspaces TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS shared_circle_publications (
    circle_id TEXT PRIMARY KEY NOT NULL,
    publication TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS shared_circle_credentials (
    token_hash BLOB PRIMARY KEY NOT NULL,
    circle_id TEXT NOT NULL,
    account_id TEXT NOT NULL,
    expires_at_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS shared_circle_credentials_by_circle
    ON shared_circle_credentials(circle_id, account_id);
CREATE TABLE IF NOT EXISTS shared_circle_tasks (
    task_id TEXT PRIMARY KEY NOT NULL REFERENCES host_tasks(id),
    circle_id TEXT NOT NULL,
    account_id TEXT NOT NULL,
    workspace_id TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS shared_circle_tasks_by_member
    ON shared_circle_tasks(circle_id, account_id, workspace_id);
";

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct Publication {
    revision: u64,
    #[serde(default)]
    follow_relay_workspaces: bool,
    members: BTreeSet<Uuid>,
    workspaces: BTreeMap<Uuid, Workspace>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct Workspace {
    name: String,
    path: String,
    identity: DirectoryIdentity,
}

pub(in crate::server::host_tasks) enum PublicationChange {
    Conflict,
    Applied(Vec<HostTaskRecord>),
}

impl Store {
    pub(in crate::server::host_tasks) fn circle_revision(&self, circle: Uuid) -> Result<u64> {
        let connection = mutex_lock(&self.connection);
        Ok(read_publication(&connection, circle)?.map_or(0, |publication| publication.revision))
    }

    pub(in crate::server::host_tasks) fn validate_circle_workspaces(
        &self,
        circle: Uuid,
        workspaces: Vec<SharedWorkspacePublication>,
        control_dir: &Path,
    ) -> Result<()> {
        let connection = mutex_lock(&self.connection);
        let previous = read_publication(&connection, circle)?;
        prepare_publication(
            SharedCirclePublication {
                revision: 0,
                member_account_ids: Default::default(),
                workspaces,
            },
            previous.as_ref(),
            control_dir,
        )?;
        Ok(())
    }

    pub(in crate::server::host_tasks) fn relay_workspaces(
        &self,
    ) -> Result<Option<Vec<SharedWorkspacePublication>>> {
        let connection = mutex_lock(&self.connection);
        Ok(read_relay_workspaces(&connection)?.map(|workspaces| {
            workspaces
                .into_iter()
                .map(|(id, workspace)| SharedWorkspacePublication {
                    id,
                    name: workspace.name,
                    path: workspace.path,
                })
                .collect()
        }))
    }

    pub(in crate::server::host_tasks) fn set_relay_workspaces(
        &self,
        selections: Vec<(String, String)>,
        control_dir: &Path,
    ) -> Result<(Vec<SharedWorkspacePublication>, Vec<HostTaskRecord>)> {
        let mut connection = mutex_lock(&self.connection);
        let transaction = connection.transaction()?;
        let previous = read_relay_workspaces(&transaction)?;
        let mut seen = BTreeSet::new();
        let shares = selections
            .into_iter()
            .map(|(name, path)| {
                let canonical = path_string(&target_directory(&path)?)?;
                anyhow::ensure!(
                    seen.insert(canonical.clone()),
                    "duplicate Relay workspace directory"
                );
                let id = previous
                    .iter()
                    .flatten()
                    .find_map(|(id, workspace)| (workspace.path == canonical).then_some(*id))
                    .unwrap_or_else(Uuid::new_v4);
                Ok(SharedWorkspacePublication {
                    id,
                    name,
                    path: canonical,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let next = prepare_publication(
            SharedCirclePublication {
                revision: 0,
                member_account_ids: BTreeSet::new(),
                workspaces: shares.clone(),
            },
            None,
            control_dir,
        )?
        .workspaces;
        let mut revoked = Vec::new();
        {
            let mut statement = transaction
                .prepare("SELECT circle_id, publication FROM shared_circle_publications")?;
            let mut rows = statement.query([])?;
            while let Some(row) = rows.next()? {
                let circle = row.get::<_, String>(0)?.parse()?;
                let publication: Publication = serde_json::from_str(&row.get::<_, String>(1)?)?;
                let before = publication.clone().effective(previous.as_ref());
                let after = publication.effective(Some(&next));
                revoked.extend(tasks::cancel_revoked(
                    &transaction,
                    circle,
                    Some(&before),
                    &after,
                )?);
            }
        }
        transaction.execute(
            "INSERT INTO relay_workspace_policy VALUES (1, ?1)
             ON CONFLICT(singleton) DO UPDATE SET workspaces=excluded.workspaces",
            [serde_json::to_string(&next)?],
        )?;
        transaction.commit()?;
        Ok((shares, revoked))
    }

    /// Preserve the latest revision even when a circle has no shares. This
    /// prevents an earlier controller update from re-publishing a removed host.
    pub(in crate::server::host_tasks) fn publish_circle(
        &self,
        circle: Uuid,
        request: SharedCirclePublication,
        follow_relay_workspaces: bool,
        control_dir: &Path,
    ) -> Result<std::result::Result<PublicationChange, TaskError>> {
        let mut connection = mutex_lock(&self.connection);
        let transaction = connection.transaction()?;
        let previous = read_publication(&transaction, circle)?;
        // After the initial publication, apply changes in order. A revision
        // that removes a member must take effect even if the member rejoins.
        if previous.as_ref().is_some_and(|previous| {
            request.revision != previous.revision
                && previous.revision.checked_add(1) != Some(request.revision)
        }) {
            return Ok(Ok(PublicationChange::Conflict));
        }
        let mut publication = match prepare_publication(request, previous.as_ref(), control_dir) {
            Ok(publication) => publication,
            Err(error) => return Ok(Err(TaskError::Invalid(format!("{error:#}")))),
        };
        publication.follow_relay_workspaces = follow_relay_workspaces;
        let policy = read_relay_workspaces(&transaction)?;
        let previous_effective = previous
            .clone()
            .map(|record| record.effective(policy.as_ref()));
        let effective = publication.clone().effective(policy.as_ref());
        if let Some(previous) = &previous {
            if publication.revision == previous.revision && &publication != previous {
                return Ok(Ok(PublicationChange::Conflict));
            }
            for account in previous.members.difference(&publication.members) {
                transaction.execute(
                    "DELETE FROM shared_circle_credentials WHERE circle_id=?1 AND account_id=?2",
                    params![circle.to_string(), account.to_string()],
                )?;
            }
        }
        if effective.workspaces.is_empty() {
            transaction.execute(
                "DELETE FROM shared_circle_credentials WHERE circle_id=?1",
                [circle.to_string()],
            )?;
        }
        transaction.execute(
            "INSERT INTO shared_circle_publications (circle_id, publication) VALUES (?1, ?2)
             ON CONFLICT (circle_id) DO UPDATE SET publication=excluded.publication",
            params![circle.to_string(), serde_json::to_string(&publication)?],
        )?;
        let revoked = tasks::cancel_revoked(
            &transaction,
            circle,
            previous_effective.as_ref(),
            &effective,
        )?;
        transaction.commit()?;
        Ok(Ok(PublicationChange::Applied(revoked)))
    }

    pub(in crate::server::host_tasks) fn circle_credential(
        &self,
        circle: Uuid,
        account: Uuid,
    ) -> Result<Option<SharedCircleCredential>> {
        let connection = mutex_lock(&self.connection);
        let Some(publication) = read_publication(&connection, circle)? else {
            return Ok(None);
        };
        let policy = read_relay_workspaces(&connection)?;
        let publication = publication.effective(policy.as_ref());
        if publication.workspaces.is_empty() || !publication.members.contains(&account) {
            return Ok(None);
        }

        let now = now_ms();
        let expires_at_ms = now + CREDENTIAL_LIFETIME_MS;
        let mut secret = [0; 32];
        SystemRandom::new()
            .fill(&mut secret)
            .map_err(|_| anyhow::anyhow!("generate shared circle credential"))?;
        let bearer_token = format!(
            "{CREDENTIAL_PREFIX}{}",
            data_encoding::HEXLOWER.encode(&secret)
        );
        connection.execute(
            "DELETE FROM shared_circle_credentials WHERE expires_at_ms<=?1",
            [now],
        )?;
        connection.execute(
            "INSERT INTO shared_circle_credentials VALUES (?1, ?2, ?3, ?4)",
            params![
                token_digest(&bearer_token),
                circle.to_string(),
                account.to_string(),
                expires_at_ms
            ],
        )?;
        Ok(Some(SharedCircleCredential {
            bearer_token,
            expires_at_ms,
        }))
    }

    pub(in crate::server::host_tasks) fn circle_workspaces(
        &self,
        circle: Uuid,
        bearer: &str,
    ) -> Result<Option<Vec<SharedWorkspace>>> {
        let connection = mutex_lock(&self.connection);
        let Some((_, publication)) = authorize(&connection, circle, bearer)? else {
            return Ok(None);
        };
        Ok(Some(
            publication
                .workspaces
                .into_iter()
                .map(|(id, workspace)| SharedWorkspace {
                    id,
                    name: workspace.name,
                })
                .collect(),
        ))
    }
}

impl Publication {
    fn effective(mut self, policy: Option<&BTreeMap<Uuid, Workspace>>) -> Self {
        if self.follow_relay_workspaces {
            self.workspaces = policy.cloned().unwrap_or_default();
        } else if let Some(policy) = policy {
            self.workspaces.retain(|_, workspace| {
                policy.values().any(|allowed| {
                    allowed.path == workspace.path && allowed.identity == workspace.identity
                })
            });
        }
        self
    }
}

fn read_relay_workspaces(connection: &Connection) -> Result<Option<BTreeMap<Uuid, Workspace>>> {
    let stored: Option<String> = connection
        .query_row(
            "SELECT workspaces FROM relay_workspace_policy WHERE singleton=1",
            [],
            |row| row.get(0),
        )
        .optional()?;
    stored
        .map(|policy| Ok(serde_json::from_str(&policy)?))
        .transpose()
}

fn prepare_publication(
    request: SharedCirclePublication,
    previous: Option<&Publication>,
    control_dir: &Path,
) -> Result<Publication> {
    let mut workspaces = BTreeMap::new();
    for workspace in request.workspaces {
        anyhow::ensure!(
            !workspace.name.trim().is_empty()
                && workspace.name.len() <= 128
                && !workspace.name.chars().any(char::is_control),
            "invalid published workspace name"
        );
        let old_workspace = previous
            .and_then(|record| record.workspaces.get(&workspace.id))
            .filter(|old| old.path == workspace.path);
        let config = if let Some(old) = old_workspace {
            // A membership update must still work if a disk is offline. Keep
            // the original directory identity so it cannot grant a replacement.
            Workspace {
                name: workspace.name,
                path: old.path.clone(),
                identity: old.identity,
            }
        } else {
            let directory = target_directory(&workspace.path)?;
            ensure_separate_directory(&directory, control_dir)?;
            check_task_control_metadata(&directory, false)?;
            Workspace {
                name: workspace.name,
                path: path_string(&directory)?,
                identity: DirectoryIdentity::read(&directory)?,
            }
        };
        anyhow::ensure!(
            workspaces.insert(workspace.id, config).is_none(),
            "duplicate published workspace ID"
        );
    }
    Ok(Publication {
        revision: request.revision,
        follow_relay_workspaces: false,
        members: request.member_account_ids,
        workspaces,
    })
}

fn authorize(
    connection: &Connection,
    circle: Uuid,
    bearer: &str,
) -> Result<Option<(Uuid, Publication)>> {
    if !bearer
        .strip_prefix(CREDENTIAL_PREFIX)
        .is_some_and(|secret| secret.len() == 64)
    {
        return Ok(None);
    }
    let account: Option<String> = connection
        .query_row(
            "SELECT account_id FROM shared_circle_credentials
             WHERE token_hash=?1 AND circle_id=?2 AND expires_at_ms>?3",
            params![token_digest(bearer), circle.to_string(), now_ms()],
            |row| row.get(0),
        )
        .optional()?;
    let Some(account) = account else {
        return Ok(None);
    };
    let account = account
        .parse()
        .context("invalid stored member account ID")?;
    let policy = read_relay_workspaces(connection)?;
    Ok(read_publication(connection, circle)?
        .map(|publication| publication.effective(policy.as_ref()))
        .filter(|publication| publication.members.contains(&account))
        .map(|publication| (account, publication)))
}

fn read_publication(connection: &Connection, circle: Uuid) -> Result<Option<Publication>> {
    let json: Option<String> = connection
        .query_row(
            "SELECT publication FROM shared_circle_publications WHERE circle_id=?1",
            [circle.to_string()],
            |row| row.get(0),
        )
        .optional()?;
    json.map(|json| Ok(serde_json::from_str(&json)?))
        .transpose()
}

#[cfg(test)]
mod tests {

    use super::*;

    #[test]
    fn shared_circle_credentials_follow_membership_and_survive_restart() -> Result<()> {
        let root = tempfile::tempdir()?;
        let database = root.path().join("tasks.sqlite");
        let workspace_root = tempfile::tempdir()?;
        let workspace_path =
            crate::runtime::workspace_trust::resolve_workspace(workspace_root.path())?;
        let circle = Uuid::new_v4();
        let workspace = Uuid::new_v4();
        let alice = Uuid::new_v4();
        let bob = Uuid::new_v4();
        let publish = |store: &Store, revision, members: &[Uuid]| {
            let publication = SharedCirclePublication {
                revision,
                member_account_ids: members.iter().copied().collect(),
                workspaces: vec![SharedWorkspacePublication {
                    id: workspace,
                    name: "Development".into(),
                    path: path_string(&workspace_path)?,
                }],
            };
            let result = store
                .publish_circle(circle, publication, false, root.path())?
                .map_err(|_| anyhow::anyhow!("could not publish circle"))?;
            Ok::<_, anyhow::Error>(matches!(result, PublicationChange::Applied(_)))
        };
        let alice_token = {
            let store = Store::open(&database)?;
            assert!(publish(&store, 1, &[alice, bob])?);
            assert!(store.circle_credential(circle, Uuid::new_v4())?.is_none());
            store
                .circle_credential(circle, alice)?
                .unwrap()
                .bearer_token
        };
        let store = Store::open(&database)?;
        let bob_token = store.circle_credential(circle, bob)?.unwrap().bearer_token;
        assert_eq!(
            store.circle_workspaces(circle, &alice_token)?.unwrap()[0].id,
            workspace
        );
        assert!(
            store
                .circle_workspaces(Uuid::new_v4(), &bob_token)?
                .is_none()
        );
        assert!(!publish(&store, 3, &[alice, bob])?);
        assert!(publish(&store, 2, &[bob])?);
        assert!(store.circle_workspaces(circle, &alice_token)?.is_none());
        assert!(store.circle_workspaces(circle, &bob_token)?.is_some());
        assert!(!publish(&store, 1, &[alice, bob])?);
        assert!(publish(&store, 3, &[alice, bob])?);
        assert!(store.circle_workspaces(circle, &alice_token)?.is_none());
        assert!(store.circle_credential(circle, alice)?.is_some());
        Ok(())
    }
}
