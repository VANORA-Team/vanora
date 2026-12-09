use std::{io, num::NonZeroUsize};

use crate::runtime::storage::transcript::{EntryId, SessionEntry, SessionSnapshot};
use anyhow::Result;
use serde_json::Value;

/// A contiguous page of one session branch, ordered from ancestor to descendant.
#[derive(Clone, Debug)]
pub struct SessionHistoryPage {
    pub entries: Vec<Value>,
    /// When this page has an older parent, use this first entry's ID as the
    /// exclusive anchor for the preceding page.
    pub older_before: Option<EntryId>,
}

/// Read the newest ancestors strictly before `before`, irrespective of the
/// selected branch. The budget measures compact JSON entry bytes. At least
/// one whole entry is returned when the anchor has a parent.
pub fn session_history_page(
    snapshot: &SessionSnapshot,
    before: EntryId,
    max_entries: NonZeroUsize,
    max_entry_bytes: usize,
) -> Result<SessionHistoryPage> {
    let mut branch = snapshot.branch_to(before)?;
    branch.pop();
    project_history_page(&branch, max_entries, max_entry_bytes)
}

pub(super) fn project_history_page(
    branch: &[&SessionEntry],
    max_entries: NonZeroUsize,
    max_entry_bytes: usize,
) -> Result<SessionHistoryPage> {
    let limit = max_entries.get().min(branch.len());
    let mut entries = Vec::with_capacity(limit);
    let mut remaining = max_entry_bytes;
    for entry in branch.iter().rev().take(limit).copied() {
        let mut size = EntrySize(0);
        serde_json::to_writer(&mut size, entry)?;
        if size.0 > remaining && !entries.is_empty() {
            break;
        }
        entries.push(serde_json::to_value(entry)?);
        remaining = remaining.saturating_sub(size.0);
        if remaining == 0 {
            break;
        }
    }
    let start = branch.len() - entries.len();
    let older_before = (start > 0).then(|| branch[start].id);
    entries.reverse();
    Ok(SessionHistoryPage {
        entries,
        older_before,
    })
}

// A large entry can carry images or tool output. Measure it without allocating
// a second serialized buffer just to decide whether it belongs to this page.
struct EntrySize(usize);

impl io::Write for EntrySize {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 = self.0.saturating_add(bytes.len());
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{
        path::PathBuf,
        sync::{Arc, Mutex},
    };

    use crate::runtime::storage::transcript::{SessionError, SessionId, SessionMetadata};
    use serde_json::json;

    use super::*;
    use crate::runtime::{SessionReadHandle, SessionReadSource, ThinkingSelection};

    fn entry(parent_id: Option<EntryId>, kind: &str, data: Value) -> SessionEntry {
        SessionEntry {
            id: EntryId::new(),
            parent_id,
            created_at_ms: 0,
            kind: kind.to_owned(),
            data,
        }
    }

    fn snapshot(entries: Vec<SessionEntry>, active_leaf: EntryId) -> SessionSnapshot {
        SessionSnapshot {
            id: SessionId::new(),
            created_at_ms: 0,
            metadata: SessionMetadata::new(json!({"name": "Paged session"})),
            entries,
            active_leaf: Some(active_leaf),
        }
    }

    #[test]
    fn older_pages_follow_the_anchor_instead_of_the_active_branch() {
        let root = entry(None, "message", json!("root"));
        let parent = entry(Some(root.id), "message", json!("original branch"));
        let anchor = entry(Some(parent.id), "message", json!("old page anchor"));
        let sibling = entry(Some(root.id), "message", json!("new active branch"));
        let snapshot = snapshot(
            vec![
                root.clone(),
                parent.clone(),
                anchor.clone(),
                sibling.clone(),
            ],
            sibling.id,
        );
        let limit = NonZeroUsize::MIN;

        let page = session_history_page(&snapshot, anchor.id, limit, 1024).unwrap();
        assert_eq!(page.entries, [serde_json::to_value(&parent).unwrap()]);
        assert_eq!(page.older_before, Some(parent.id));

        let page = session_history_page(&snapshot, parent.id, limit, 1024).unwrap();
        assert_eq!(page.entries, [serde_json::to_value(&root).unwrap()]);
        assert_eq!(page.older_before, None);

        let page = session_history_page(&snapshot, root.id, limit, 1024).unwrap();
        assert!(page.entries.is_empty());
        assert_eq!(page.older_before, None);

        let missing = EntryId::new();
        let error = session_history_page(&snapshot, missing, limit, 1024).unwrap_err();
        assert!(matches!(
            error.downcast_ref::<SessionError>(),
            Some(SessionError::EntryNotFound(id)) if *id == missing
        ));
    }

    #[test]
    fn byte_target_splits_pages_without_truncating_an_entry() {
        let root = entry(None, "message", json!("root"));
        let newest = entry(
            Some(root.id),
            "message",
            json!({"type": "user_with_images", "payload": {
                "text": "quoted \" text\n".repeat(240),
                "images": [{"data": "aW1hZ2U=", "mimeType": "image/png"}]
            }}),
        );
        let branch = [&root, &newest];
        let limit = NonZeroUsize::new(3).unwrap();
        let total_size = branch
            .iter()
            .map(|entry| serde_json::to_vec(entry).unwrap().len())
            .sum::<usize>();

        let page = project_history_page(&branch, limit, total_size).unwrap();
        assert_eq!(
            page.entries,
            [
                serde_json::to_value(&root).unwrap(),
                serde_json::to_value(&newest).unwrap(),
            ]
        );
        assert_eq!(page.older_before, None);

        for byte_target in [total_size - 1, 1] {
            let page = project_history_page(&branch, limit, byte_target).unwrap();
            assert_eq!(page.entries, [serde_json::to_value(&newest).unwrap()]);
            assert_eq!(page.older_before, Some(newest.id));
        }
    }

    #[test]
    fn recent_snapshot_projects_the_page_and_reports_full_branch_state() {
        let root = entry(None, "message", json!({"type": "user", "payload": "root"}));
        let thinking = entry(
            Some(root.id),
            "thinking_level_change",
            json!({"thinkingLevel": "off"}),
        );
        let settings = entry(
            Some(thinking.id),
            "agent_settings_change",
            json!({"autoCompactionEnabled": false, "autoRetryEnabled": false}),
        );
        let todos = entry(
            Some(settings.id),
            "todo_state",
            json!({"nextId": 2, "items": [{"id": 1, "title": "Watch provider", "status": "pending"}]}),
        );
        let active = entry(
            Some(todos.id),
            "message",
            json!({"type": "user", "payload": "latest active"}),
        );
        let inactive = entry(
            Some(root.id),
            "message",
            json!({"type": "user", "payload": "later appended sibling"}),
        );
        let snapshot = snapshot(
            vec![root, thinking, settings, todos, active.clone(), inactive],
            active.id,
        );
        let reader = SessionReadHandle {
            source: SessionReadSource::Memory {
                snapshot: Arc::new(Mutex::new(snapshot)),
                id: None,
                saved: None,
                store: None,
            },
            working_directory: PathBuf::new(),
            compaction_active: Arc::new(false.into()),
            image_auto_resize: crate::runtime::ImageAutoResizeHandle::new(true, None),
        };

        let full = reader.load_flat().unwrap();
        let (recent, older_before) = reader.load_recent_active(NonZeroUsize::MIN, 1024).unwrap();
        assert_eq!(full.entries.len(), 6);
        assert_eq!(older_before, Some(active.id));
        assert_eq!(recent.entries, [serde_json::to_value(&active).unwrap()]);
        assert_eq!(recent.messages, [active.data]);
        assert_eq!(recent.fork_messages.len(), 1);
        assert_eq!(recent.fork_messages[0]["entryId"], active.id.to_string());
        assert_eq!(recent.active_leaf, full.active_leaf);
        assert_eq!(recent.session_name, full.session_name);
        assert_eq!(recent.thinking_selection, ThinkingSelection::Off);
        assert!(!recent.auto_compaction_enabled);
        assert!(!recent.auto_retry_enabled);
        assert_eq!(recent.todos, full.todos);
        assert_eq!(recent.message_count, 2);
        assert_eq!(recent.stats, full.stats);
    }
}
