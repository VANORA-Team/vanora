//! Session-persistent TODO items exposed through the built-in `todo` tool.

use std::collections::{HashMap, HashSet};

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Progress state for one TODO item.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    #[default]
    Pending,
    InProgress,
    Completed,
    Blocked,
}

impl TodoStatus {
    fn parse(value: &str) -> Result<Self> {
        match value {
            "pending" => Ok(Self::Pending),
            "in_progress" => Ok(Self::InProgress),
            "completed" => Ok(Self::Completed),
            "blocked" => Ok(Self::Blocked),
            _ => bail!("TODO status must be pending, in_progress, completed, or blocked"),
        }
    }
}

/// One stable, session-scoped TODO record.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TodoItem {
    pub id: u64,
    pub title: String,
    /// Present-tense label shown while the item is in progress.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_form: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<String>,
    #[serde(default)]
    pub status: TodoStatus,
}

/// The durable TODO list attached to one conversation session.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct TodoState {
    next_id: u64,
    items: Vec<TodoItem>,
}

impl TodoState {
    /// Return the current items in stable ID order.
    pub fn items(&self) -> &[TodoItem] {
        &self.items
    }

    /// Replace the list with the caller's steps and return a one-line summary.
    ///
    /// The caller always sends the complete list, so no step has an addressable ID: the
    /// stored IDs are only there to keep the rendered list stable between calls.
    pub fn execute(&mut self, input: &Value) -> Result<String> {
        let object = input
            .as_object()
            .ok_or_else(|| anyhow::anyhow!("TODO call must be a JSON object"))?;
        allow_fields(object, &["todos"])?;
        let entries = object
            .get("todos")
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow::anyhow!("TODO call must provide a `todos` array"))?;

        let mut parsed = Vec::with_capacity(entries.len());
        let mut in_progress = 0;
        for (index, entry) in entries.iter().enumerate() {
            let entry = entry.as_object().ok_or_else(|| {
                anyhow::anyhow!("TODO item {index} must be an object with a title and a status")
            })?;
            allow_fields(entry, &["title", "activeForm", "details", "status"])?;
            let title = nonempty_string(entry, "title")?.to_owned();
            let status = TodoStatus::parse(required_string(entry, "status")?)?;
            if status == TodoStatus::InProgress {
                in_progress += 1;
            }
            parsed.push((
                title,
                optional_string(entry, "activeForm")?,
                optional_string(entry, "details")?,
                status,
            ));
        }
        if in_progress > 1 {
            bail!("at most one TODO item may be in progress; {in_progress} were given");
        }

        self.replace(parsed)?;
        Ok(self.summary())
    }

    /// Rebuild the list, keeping the ID of an item whose title did not change.
    fn replace(
        &mut self,
        entries: Vec<(String, Option<String>, Option<String>, TodoStatus)>,
    ) -> Result<()> {
        let mut by_title = HashMap::<&str, Vec<u64>>::new();
        for item in self.items.iter().rev() {
            by_title.entry(&item.title).or_default().push(item.id);
        }
        // Older snapshots may omit nextId or already contain duplicate IDs. Match each
        // prior occurrence once and allocate above the entire original list.
        let highest = self.items.iter().map(|item| item.id).max().unwrap_or(0);
        let mut next_id = self.next_id.max(highest.saturating_add(1));
        let mut used = HashSet::new();
        let mut items = Vec::with_capacity(entries.len());
        for (title, active_form, details, status) in entries {
            let previous = by_title.get_mut(title.as_str()).and_then(Vec::pop);
            let id = match previous.filter(|id| used.insert(*id)) {
                Some(id) => id,
                None => {
                    let id = next_id;
                    next_id = id
                        .checked_add(1)
                        .ok_or_else(|| anyhow::anyhow!("TODO ID space is exhausted"))?;
                    id
                }
            };
            items.push(TodoItem {
                id,
                title,
                active_form,
                details,
                status,
            });
        }
        self.items = items;
        self.next_id = next_id;
        Ok(())
    }

    fn summary(&self) -> String {
        if self.items.is_empty() {
            return "Plan updated · no steps".to_owned();
        }
        let count = |status: TodoStatus| {
            self.items
                .iter()
                .filter(|item| item.status == status)
                .count()
        };
        let mut parts = Vec::new();
        for (status, label) in [
            (TodoStatus::InProgress, "in progress"),
            (TodoStatus::Completed, "completed"),
            (TodoStatus::Blocked, "blocked"),
            (TodoStatus::Pending, "pending"),
        ] {
            let count = count(status);
            if count > 0 {
                parts.push(format!("{count} {label}"));
            }
        }
        format!(
            "Plan updated · {} step{} ({})",
            self.items.len(),
            if self.items.len() == 1 { "" } else { "s" },
            parts.join(", ")
        )
    }
}

fn required_string<'a>(object: &'a Map<String, Value>, field: &str) -> Result<&'a str> {
    object
        .get(field)
        .ok_or_else(|| anyhow::anyhow!("TODO action is missing required field {field:?}"))?
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("TODO action field {field:?} must be a string"))
}

fn nonempty_string<'a>(object: &'a Map<String, Value>, field: &str) -> Result<&'a str> {
    let value = required_string(object, field)?.trim();
    if value.is_empty() {
        bail!("TODO action field {field:?} must not be empty");
    }
    Ok(value)
}

fn optional_string(object: &Map<String, Value>, field: &str) -> Result<Option<String>> {
    match object.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => {
            let value = value.trim();
            Ok((!value.is_empty()).then(|| value.to_owned()))
        }
        Some(_) => bail!("TODO action field {field:?} must be a string or null"),
    }
}

fn allow_fields(object: &Map<String, Value>, allowed: &[&str]) -> Result<()> {
    if let Some(field) = object
        .keys()
        .find(|field| !allowed.contains(&field.as_str()))
    {
        bail!("unexpected TODO action field {field:?}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn replace(state: &mut TodoState, todos: Value) -> Result<String> {
        state.execute(&json!({ "todos": todos }))
    }

    #[test]
    fn a_call_replaces_the_whole_list_and_keeps_the_steps_that_did_not_change() {
        let mut state = TodoState::default();
        replace(
            &mut state,
            json!([
                {"title": "Read", "status": "completed"},
                {"title": "Write", "status": "in_progress"},
            ]),
        )
        .unwrap();
        let ids = state.items().iter().map(|item| item.id).collect::<Vec<_>>();
        assert_eq!(ids, vec![1, 2]);

        replace(
            &mut state,
            json!([
                {"title": "Write", "status": "completed"},
                {"title": "Test", "status": "pending"},
            ]),
        )
        .unwrap();
        let items = state.items();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].title, "Write");
        assert_eq!(items[0].id, 2, "an unchanged title keeps its id");
        assert_eq!(items[1].id, 3, "a new step takes the next id");
    }

    #[test]
    fn repeated_titles_keep_distinct_ids_across_replacements() {
        let mut state = TodoState::default();
        let list = json!([
            {"title": "Check", "status": "completed"},
            {"title": "Check", "status": "pending"},
        ]);
        replace(&mut state, list.clone()).unwrap();
        let first = state.clone();
        replace(&mut state, list).unwrap();
        assert_eq!(state, first);
        assert_ne!(state.items[0].id, state.items[1].id);
    }

    #[test]
    fn a_new_step_before_a_restored_step_cannot_claim_its_id() {
        let mut state: TodoState = serde_json::from_value(json!({
            "items": [{"id": 1, "title": "Existing"}]
        }))
        .unwrap();
        replace(
            &mut state,
            json!([
                {"title": "New", "status": "pending"},
                {"title": "Existing", "status": "completed"}
            ]),
        )
        .unwrap();
        assert_eq!([state.items[0].id, state.items[1].id], [2, 1]);
    }

    #[test]
    fn id_exhaustion_leaves_the_previous_list_intact() {
        let mut state: TodoState = serde_json::from_value(json!({
            "nextId": u64::MAX, "items": [{"id": 1, "title": "Existing"}]
        }))
        .unwrap();
        let previous = state.clone();
        assert!(replace(&mut state, json!([{"title": "New", "status": "pending"}])).is_err());
        assert_eq!(state, previous);
    }

    #[test]
    fn an_empty_list_clears_the_checklist() {
        let mut state = TodoState::default();
        replace(&mut state, json!([{"title": "One", "status": "pending"}])).unwrap();
        let summary = replace(&mut state, json!([])).unwrap();
        assert!(state.items().is_empty());
        assert_eq!(summary, "Plan updated · no steps");
    }

    #[test]
    fn two_steps_cannot_be_in_progress_at_once() {
        let mut state = TodoState::default();
        let error = replace(
            &mut state,
            json!([
                {"title": "One", "status": "in_progress"},
                {"title": "Two", "status": "in_progress"},
            ]),
        )
        .expect_err("two in-progress steps are rejected");
        assert!(error.to_string().contains("at most one"), "{error:#}");
        assert!(state.items().is_empty(), "a rejected list changes nothing");
    }

    #[test]
    fn a_step_needs_a_title_a_status_and_no_unknown_fields() {
        let mut state = TodoState::default();
        let missing_title = replace(&mut state, json!([{"status": "pending"}]))
            .expect_err("a step without a title is rejected");
        assert!(
            missing_title.to_string().contains("title"),
            "{missing_title:#}"
        );

        let missing_status = replace(&mut state, json!([{"title": "One"}]))
            .expect_err("a step without a status is rejected");
        assert!(
            missing_status.to_string().contains("status"),
            "{missing_status:#}"
        );

        let unknown = replace(
            &mut state,
            json!([{"title": "One", "status": "pending", "owner": "me"}]),
        )
        .expect_err("an unknown field is rejected");
        assert!(unknown.to_string().contains("owner"), "{unknown:#}");

        let bad_status = replace(&mut state, json!([{"title": "One", "status": "doing"}]))
            .expect_err("an unknown status is rejected");
        assert!(bad_status.to_string().contains("status"), "{bad_status:#}");
    }

    #[test]
    fn the_summary_counts_the_states_and_the_active_form_is_kept() {
        let mut state = TodoState::default();
        let summary = replace(
            &mut state,
            json!([
                {"title": "Run the tests", "activeForm": "Running the tests", "status": "in_progress"},
                {"title": "Write the note", "status": "completed"},
                {"title": "Ship it", "status": "blocked"},
            ]),
        )
        .unwrap();
        assert_eq!(
            summary,
            "Plan updated · 3 steps (1 in progress, 1 completed, 1 blocked)"
        );
        assert_eq!(
            state.items()[0].active_form.as_deref(),
            Some("Running the tests")
        );
        assert_eq!(state.items()[1].active_form, None);
    }
}
