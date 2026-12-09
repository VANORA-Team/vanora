use std::{collections::HashSet, fmt::Display};

use crate::protocol::{
    MAX_SESSION_HISTORY_PAGE_ENTRIES, SessionHistoryPageResponse, SessionSnapshotResponse,
    session_search::{
        SessionSearchContext, SessionSearchHit, SessionSearchReadResponse, SessionSearchRequest,
        SessionSearchResponse,
    },
};
use anyhow::{Context, Result, bail};
use reqwest::Url;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::client::{RemoteServerClient, check_protocol_version};

impl RemoteServerClient {
    /// Read session state and the complete persisted tree at one event cursor.
    /// Connect with [`Self::connect_session_after`] and the returned cursor to
    /// receive the events that followed the snapshot.
    pub async fn session_snapshot(&self, session_id: &str) -> Result<SessionSnapshotResponse> {
        let url = self.endpoint(&["v2", "sessions", session_id, "snapshot"])?;
        let snapshot = self.read_session_snapshot(session_id, url).await?;
        if snapshot.recent_history.is_some() {
            bail!("Vanora server returned a recent window for a full session snapshot");
        }
        Ok(snapshot)
    }

    /// Read current state, activity, and a recent page of the active branch at
    /// one event cursor. `state.message_count` covers the full active branch.
    /// Connect with [`Self::connect_session_after`] to receive later events.
    pub async fn session_snapshot_recent(
        &self,
        session_id: &str,
        limit: usize,
    ) -> Result<SessionSnapshotResponse> {
        validate_history_page_limit(limit)?;
        let mut url = self.endpoint(&["v2", "sessions", session_id, "snapshot", "recent"])?;
        url.query_pairs_mut()
            .append_pair("limit", &limit.to_string());
        let snapshot = self.read_session_snapshot(session_id, url).await?;
        let history = snapshot
            .recent_history
            .as_ref()
            .context("Vanora server returned a snapshot without a recent history window")?;
        let leaf = validate_history_page(
            &snapshot.entries.entries,
            history.older_before.as_deref(),
            limit,
            None,
        )?;
        if leaf != snapshot.entries.leaf_id.as_deref() {
            bail!("Vanora server returned recent history that does not end at its active leaf");
        }
        let messages = snapshot
            .entries
            .entries
            .iter()
            .filter(|entry| crate::client::coordinator::is_conversation_entry(entry))
            .count();
        if messages > snapshot.state.message_count
            || (history.older_before.is_none() && messages != snapshot.state.message_count)
        {
            bail!("Vanora server returned recent history inconsistent with its message count");
        }
        Ok(snapshot)
    }

    /// Fetch older entries strictly before a previous page's `older_before`.
    /// The anchor selects the same ancestor path even if the active branch changes.
    pub async fn session_history_before(
        &self,
        session_id: &str,
        before: &str,
        limit: usize,
    ) -> Result<SessionHistoryPageResponse> {
        if session_id.is_empty() {
            bail!("Vanora session ID must not be empty");
        }
        if before.is_empty() {
            bail!("Vanora session history anchor must not be empty");
        }
        validate_history_page_limit(limit)?;
        let mut url = self.endpoint(&["v2", "sessions", session_id, "history"])?;
        url.query_pairs_mut()
            .append_pair("before", before)
            .append_pair("limit", &limit.to_string());
        let page: SessionHistoryPageResponse = self
            .get_json(self.http.get(url))
            .await
            .context("read older Vanora session history")?;
        check_protocol_version(page.protocol_version)?;
        if page.session_id != session_id || page.before != before {
            bail!("Vanora server returned a history page for a different session or anchor");
        }
        validate_history_page(
            &page.entries,
            page.older_before.as_deref(),
            limit,
            Some(before),
        )?;
        Ok(page)
    }

    /// Search saved history in the workspace of this host session.
    pub async fn search_session_history<S: DeserializeOwned, E: DeserializeOwned>(
        &self,
        session_id: &str,
        query: &str,
        limit: Option<usize>,
    ) -> Result<Vec<SessionSearchHit<S, E>>> {
        let url = self.endpoint(&["v2", "sessions", session_id, "history", "search"])?;
        let response: SessionSearchResponse<S, E> = self
            .get_json(self.http.post(url).json(&SessionSearchRequest {
                query: query.to_owned(),
                limit,
            }))
            .await
            .context("search saved history on the Core host")?;
        check_protocol_version(response.protocol_version)?;
        Ok(response
            .hits
            .into_iter()
            .map(|response| {
                let mut hit = response.hit;
                hit.session_preview = response.session_preview;
                hit
            })
            .collect())
    }

    /// Preview a saved search match without opening it as the active session.
    pub async fn read_session_search_match<
        S: DeserializeOwned + Display,
        E: DeserializeOwned + Display,
    >(
        &self,
        session_id: &str,
        match_session_id: &str,
        entry_id: &str,
    ) -> Result<SessionSearchContext<S, E>> {
        let url = self.endpoint(&[
            "v2",
            "sessions",
            session_id,
            "history",
            "search",
            match_session_id,
            entry_id,
        ])?;
        let response: SessionSearchReadResponse<S, E> = self
            .get_json(self.http.get(url))
            .await
            .context("read a history match on the Core host")?;
        check_protocol_version(response.protocol_version)?;
        let context = response.context;
        if context.session_id.to_string() != match_session_id
            || !context
                .entries
                .get(context.selected)
                .is_some_and(|entry| entry.entry_id.to_string() == entry_id)
        {
            bail!("The Core returned a history match for a different session or entry");
        }
        Ok(context)
    }

    async fn read_session_snapshot(
        &self,
        session_id: &str,
        url: Url,
    ) -> Result<SessionSnapshotResponse> {
        if session_id.is_empty() {
            bail!("Vanora session ID must not be empty");
        }
        let snapshot: SessionSnapshotResponse = self
            .get_json(self.http.get(url))
            .await
            .context("read Vanora server session snapshot")?;
        check_protocol_version(snapshot.protocol_version)?;
        if snapshot.state.session_id.as_deref() != Some(session_id) {
            bail!("Vanora server returned a snapshot for a different session");
        }
        Ok(snapshot)
    }
}

pub(super) fn validate_history_page_limit(limit: usize) -> Result<()> {
    if !(1..=MAX_SESSION_HISTORY_PAGE_ENTRIES).contains(&limit) {
        bail!(
            "Vanora session history limit must be between 1 and {MAX_SESSION_HISTORY_PAGE_ENTRIES}"
        );
    }
    Ok(())
}

fn validate_history_page<'a>(
    entries: &'a [Value],
    older_before: Option<&str>,
    limit: usize,
    before: Option<&str>,
) -> Result<Option<&'a str>> {
    if entries.len() > limit {
        bail!("Vanora server returned more history entries than requested");
    }
    let mut ids = HashSet::with_capacity(entries.len());
    let mut last = None;
    let mut older_parent = None;
    let mut expected_cursor = None;
    for entry in entries {
        let id = entry
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .context("Vanora history entry has no ID")?;
        if !ids.insert(id) || before == Some(id) {
            bail!("Vanora history page repeats an entry or includes its excluded anchor");
        }
        if entry.get("kind").and_then(Value::as_str).is_none() || entry.get("data").is_none() {
            bail!("Vanora history entry {id} is missing its kind or data");
        }
        let parent = match entry.get("parent_id") {
            None | Some(Value::Null) => None,
            Some(Value::String(parent)) if !parent.is_empty() => Some(parent.as_str()),
            _ => bail!("Vanora history entry {id} has an invalid parent ID"),
        };
        if last.is_some() {
            if parent != last {
                bail!("Vanora history entry {id} does not follow the preceding entry");
            }
        } else {
            older_parent = parent;
            expected_cursor = parent.map(|_| id);
        }
        last = Some(id);
    }
    if older_before != expected_cursor {
        bail!("Vanora history page has an inconsistent older cursor");
    }
    if older_parent.is_some_and(|parent| ids.contains(parent) || Some(parent) == before) {
        bail!("Vanora history page has a cycle");
    }
    Ok(last)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn page_validation_preserves_linked_windows_and_rejects_inconsistent_cursors() {
        let page = [
            json!({"id": "start", "parent_id": "outside", "kind": "message", "data": "first"}),
            json!({"id": "tail", "parent_id": "start", "kind": "message", "data": "second"}),
        ];
        assert_eq!(
            validate_history_page(&page, Some("start"), 2, Some("next")).unwrap(),
            Some("tail")
        );
        assert!(validate_history_page(&page, None, 2, None).is_err());
        assert!(validate_history_page(&page, Some("start"), 1, None).is_err());
        assert!(validate_history_page(&page, Some("start"), 2, Some("tail")).is_err());
        assert!(validate_history_page(&page, Some("start"), 2, Some("outside")).is_err());
        assert_eq!(
            validate_history_page(&[], None, 2, Some("root")).unwrap(),
            None
        );

        let mut broken = page;
        broken[1]["parent_id"] = json!("elsewhere");
        assert!(validate_history_page(&broken, Some("start"), 2, None).is_err());
    }
}
