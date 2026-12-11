//! Host task admission, access and revocation under a circle publication.

use anyhow::{Context, Result};
use axum::http::StatusCode;
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::protocol::host_task::{
    HostTaskExecution, HostTaskRecord, HostTaskRequest, HostTaskStatus,
};
use crate::protocol::shared_circle::SharedCircleTask;
use crate::server::host_tasks::{
    SHARED_CIRCLE_TASK_SUBMITTER_PREFIX, TaskError, check_task_control_metadata,
    request_task_cancellation, target_directory,
};
use crate::server::sync::mutex_lock;

use super::super::{Store, insert, now_ms, read, update_record};
use super::{Publication, authorize};

pub(in crate::server::host_tasks) struct Admission {
    pub task: SharedCircleTask,
    pub inserted: bool,
}

pub(in crate::server::host_tasks) struct TaskObservation {
    pub task: SharedCircleTask,
    pub stopping: Option<HostTaskRecord>,
}

impl Store {
    pub(in crate::server::host_tasks) fn reserve_circle_task(
        &self,
        circle: Uuid,
        workspace_id: Uuid,
        bearer: &str,
        id: Uuid,
        prompt: String,
    ) -> Result<std::result::Result<Admission, TaskError>> {
        // Authorize and reserve under the same lock used by publication
        // updates. A revoked member cannot leave a task behind a revocation.
        let mut connection = mutex_lock(&self.connection);
        let transaction = connection.transaction()?;
        let Some((account, publication)) = authorize(&transaction, circle, bearer)? else {
            return Ok(Err(StatusCode::UNAUTHORIZED.into()));
        };
        let Some(workspace) = publication.workspaces.get(&workspace_id) else {
            return Ok(Err(StatusCode::NOT_FOUND.into()));
        };
        let task_id = id.to_string();
        let fingerprint: [u8; 32] = Sha256::digest(prompt.as_bytes()).into();
        if let Some(record) = read(&transaction, &task_id)? {
            let Some((old_workspace, old_fingerprint)) =
                task_scope(&transaction, circle, account, id)?
            else {
                return Ok(Err(TaskError::Conflict));
            };
            if old_workspace != workspace_id || old_fingerprint.as_slice() != fingerprint.as_slice()
            {
                return Ok(Err(TaskError::Conflict));
            }
            return Ok(Ok(Admission {
                task: summarize(id, workspace_id, record),
                inserted: false,
            }));
        }
        let validated = target_directory(&workspace.path).and_then(|directory| {
            workspace.identity.verify(&directory)?;
            check_task_control_metadata(&directory, false)
        });
        if let Err(error) = validated {
            return Ok(Err(TaskError::Invalid(format!("{error:#}"))));
        }
        let now = now_ms();
        let record = HostTaskRecord {
            id: task_id,
            submitted_by: format!("{SHARED_CIRCLE_TASK_SUBMITTER_PREFIX}{circle}:{account}"),
            request: HostTaskRequest {
                source_session_id: id.to_string(),
                source_host: "Shared circle".into(),
                workspace: String::new(),
                task: prompt,
                working_directory: String::new(),
                execution: Some(HostTaskExecution::Directory {
                    path: workspace.path.clone(),
                }),
                version: None,
                trust_workspace: false,
                legacy_snapshot: None,
            },
            workspace: workspace.path.clone(),
            checkout: workspace.path.clone(),
            observed_version: None,
            working_directory: None,
            session_id: None,
            status: HostTaskStatus::Queued,
            created_at_ms: now,
            updated_at_ms: now,
            preparing_at_ms: None,
            started_at_ms: None,
            finished_at_ms: None,
            result: None,
            error: None,
            changes_available: false,
        };
        insert(
            &transaction,
            &record,
            &fingerprint,
            Some(workspace.identity),
        )?;
        transaction.execute(
            "INSERT INTO shared_circle_tasks VALUES (?1, ?2, ?3, ?4)",
            params![
                record.id,
                circle.to_string(),
                account.to_string(),
                workspace_id.to_string()
            ],
        )?;
        transaction.commit()?;
        Ok(Ok(Admission {
            task: summarize(id, workspace_id, record),
            inserted: true,
        }))
    }

    pub(in crate::server::host_tasks) fn circle_tasks(
        &self,
        circle: Uuid,
        bearer: &str,
    ) -> Result<Option<Vec<SharedCircleTask>>> {
        let connection = mutex_lock(&self.connection);
        let Some((account, publication)) = authorize(&connection, circle, bearer)? else {
            return Ok(None);
        };
        let mut statement = connection.prepare(
            "SELECT s.workspace_id, h.record FROM shared_circle_tasks s
             JOIN host_tasks h ON h.id=s.task_id
             WHERE s.circle_id=?1 AND s.account_id=?2
             ORDER BY h.updated_at_ms DESC, h.id DESC",
        )?;
        let rows = statement
            .query_map(params![circle.to_string(), account.to_string()], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
        let mut tasks = Vec::new();
        for row in rows {
            let (workspace, record) = row?;
            let workspace = workspace.parse()?;
            if publication.workspaces.contains_key(&workspace) {
                let record: HostTaskRecord = serde_json::from_str(&record)?;
                tasks.push(summarize(record.id.parse()?, workspace, record));
                if tasks.len() == 200 {
                    break;
                }
            }
        }
        Ok(Some(tasks))
    }

    pub(in crate::server::host_tasks) fn circle_task(
        &self,
        circle: Uuid,
        bearer: &str,
        id: Uuid,
        cancel: bool,
    ) -> Result<std::result::Result<TaskObservation, TaskError>> {
        let connection = mutex_lock(&self.connection);
        let Some((account, publication)) = authorize(&connection, circle, bearer)? else {
            return Ok(Err(StatusCode::UNAUTHORIZED.into()));
        };
        let Some((workspace, _)) = task_scope(&connection, circle, account, id)? else {
            return Ok(Err(StatusCode::NOT_FOUND.into()));
        };
        if !publication.workspaces.contains_key(&workspace) {
            return Ok(Err(StatusCode::NOT_FOUND.into()));
        }
        let id_text = id.to_string();
        let record = if cancel {
            update_record(&connection, &id_text, request_task_cancellation)?.0
        } else {
            read(&connection, &id_text)?.context("shared circle task disappeared")?
        };
        let stopping =
            (cancel && record.status == HostTaskStatus::Cancelling).then(|| record.clone());
        Ok(Ok(TaskObservation {
            task: summarize(id, workspace, record),
            stopping,
        }))
    }
}

fn task_scope(
    connection: &Connection,
    circle: Uuid,
    account: Uuid,
    task: Uuid,
) -> Result<Option<(Uuid, Vec<u8>)>> {
    let scope: Option<(String, Vec<u8>)> = connection
        .query_row(
            "SELECT s.workspace_id, h.fingerprint FROM shared_circle_tasks s
             JOIN host_tasks h ON h.id=s.task_id
             WHERE s.task_id=?1 AND s.circle_id=?2 AND s.account_id=?3",
            params![task.to_string(), circle.to_string(), account.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    scope
        .map(|(workspace, fingerprint)| Ok((workspace.parse()?, fingerprint)))
        .transpose()
}

fn summarize(id: Uuid, workspace_id: Uuid, record: HostTaskRecord) -> SharedCircleTask {
    SharedCircleTask {
        id,
        workspace_id,
        prompt: record.request.task,
        status: record.status,
        result: record.result,
    }
}

pub(super) fn cancel_revoked(
    connection: &Connection,
    circle: Uuid,
    previous: Option<&Publication>,
    publication: &Publication,
) -> Result<Vec<HostTaskRecord>> {
    let mut statement = connection.prepare(
        "SELECT s.task_id, s.account_id, s.workspace_id FROM shared_circle_tasks s
         JOIN host_tasks h ON h.id=s.task_id WHERE s.circle_id=?1
         AND h.status IN ('awaiting_input', 'queued', 'preparing', 'running', 'cancelling')",
    )?;
    let active = statement
        .query_map([circle.to_string()], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut revoked = Vec::new();
    for (id, account, workspace_id) in active {
        let workspace_id = workspace_id.parse()?;
        let workspace_unchanged = previous
            .and_then(|old| old.workspaces.get(&workspace_id))
            .zip(publication.workspaces.get(&workspace_id))
            .is_some_and(|(old, current)| {
                old.path == current.path && old.identity == current.identity
            });
        if !workspace_unchanged || !publication.members.contains(&account.parse()?) {
            let (record, _) = update_record(connection, &id, request_task_cancellation)?;
            if record.status == HostTaskStatus::Cancelling {
                revoked.push(record);
            }
        }
    }
    Ok(revoked)
}
