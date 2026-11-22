//! File-backed mailbox for independent local sessions.
//!
//! Subagents share an in-memory manager; separate sessions need a transport
//! that survives process boundaries. Each session registers under
//! `<data>/team/sessions/<id>.json` and receives messages from
//! `<data>/team/inboxes/<id>.jsonl`.

use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

const SESSION_TTL_SECS: u64 = 300;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct TeamSession {
    pub id: String,
    pub updated_at: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct TeamMessage {
    pub from: String,
    pub text: String,
    #[serde(default = "default_mode")]
    pub mode: String,
}

fn default_mode() -> String {
    "follow_up".to_owned()
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn validate_id(id: &str) -> Result<()> {
    if id.is_empty()
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        bail!("invalid team session id {id:?}");
    }
    Ok(())
}

fn sessions_dir(root: &Path) -> PathBuf {
    root.join("sessions")
}

fn inboxes_dir(root: &Path) -> PathBuf {
    root.join("inboxes")
}

pub(crate) fn register(root: &Path, id: &str) -> Result<()> {
    validate_id(id)?;
    let directory = sessions_dir(root);
    fs::create_dir_all(&directory)
        .with_context(|| format!("create team sessions {}", directory.display()))?;
    let path = directory.join(format!("{id}.json"));
    let temporary = directory.join(format!("{id}.json.tmp"));
    let session = TeamSession {
        id: id.to_owned(),
        updated_at: now(),
    };
    fs::write(&temporary, serde_json::to_vec(&session)?)
        .with_context(|| format!("write team session {}", temporary.display()))?;
    fs::rename(&temporary, &path)
        .with_context(|| format!("publish team session {}", path.display()))?;
    Ok(())
}

pub(crate) fn list(root: &Path) -> Result<Vec<TeamSession>> {
    let directory = sessions_dir(root);
    let entries = match fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("list team sessions {}", directory.display()));
        }
    };
    let cutoff = now().saturating_sub(SESSION_TTL_SECS);
    let mut sessions = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path.extension().is_none_or(|extension| extension != "json") {
            continue;
        }
        let Ok(session) = fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<TeamSession>(&bytes).ok())
            .ok_or(())
        else {
            continue;
        };
        if session.updated_at < cutoff {
            let _ = fs::remove_file(&path);
            continue;
        }
        sessions.push(session);
    }
    sessions.sort_by(|left, right| left.id.cmp(&right.id));
    Ok(sessions)
}

pub(crate) fn send(root: &Path, from: &str, target: &str, text: &str, mode: &str) -> Result<()> {
    validate_id(target)?;
    let known = list(root)?;
    if !known.iter().any(|session| session.id == target) {
        bail!("team session {target:?} is not registered");
    }
    let directory = inboxes_dir(root);
    fs::create_dir_all(&directory)
        .with_context(|| format!("create team inboxes {}", directory.display()))?;
    let path = directory.join(format!("{target}.jsonl"));
    let message = TeamMessage {
        from: from.to_owned(),
        text: text.to_owned(),
        mode: mode.to_owned(),
    };
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("open team inbox {}", path.display()))?;
    writeln!(file, "{}", serde_json::to_string(&message)?)
        .with_context(|| format!("append team inbox {}", path.display()))?;
    Ok(())
}

pub(crate) fn drain(root: &Path, id: &str) -> Result<Vec<TeamMessage>> {
    validate_id(id)?;
    let path = inboxes_dir(root).join(format!("{id}.jsonl"));
    let claimed = inboxes_dir(root).join(format!("{id}.jsonl.claimed"));
    match fs::rename(&path, &claimed) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(error).with_context(|| format!("claim team inbox {}", path.display()));
        }
    }
    let contents = fs::read_to_string(&claimed)
        .with_context(|| format!("read team inbox {}", claimed.display()))?;
    let _ = fs::remove_file(&claimed);
    let mut messages = Vec::new();
    for line in contents.lines().filter(|line| !line.trim().is_empty()) {
        if let Ok(message) = serde_json::from_str::<TeamMessage>(line) {
            messages.push(message);
        }
    }
    Ok(messages)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn register_list_send_and_drain() -> Result<()> {
        let directory = tempfile::tempdir()?;
        register(directory.path(), "session-a")?;
        register(directory.path(), "session-b")?;
        assert_eq!(list(directory.path())?.len(), 2);
        send(
            directory.path(),
            "session-a",
            "session-b",
            "hello",
            "follow_up",
        )?;
        let messages = drain(directory.path(), "session-b")?;
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].from, "session-a");
        assert_eq!(messages[0].text, "hello");
        assert_eq!(messages[0].mode, "follow_up");
        assert!(drain(directory.path(), "session-b")?.is_empty());
        Ok(())
    }

    #[test]
    fn unknown_session_is_refused() -> Result<()> {
        let directory = tempfile::tempdir()?;
        register(directory.path(), "session-a")?;
        assert!(
            send(directory.path(), "session-a", "missing", "hello", "steer").is_err()
        );
        Ok(())
    }
}
