//! Session-persistent TODO items exposed through the built-in `todo` tool.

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

    fn marker(self) -> &'static str {
        match self {
            Self::Pending => " ",
            Self::InProgress => "~",
            Self::Completed => "x",
            Self::Blocked => "!",
        }
    }
}

/// One stable, session-scoped TODO record.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TodoItem {
    pub id: u64,
    pub title: String,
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

    /// Apply one strict JSON action and return a user-visible summary.
    ///
    /// Actions are `add`, `list`, `update`, `remove`, and `clear`. Updates can
    /// change the title, details, or status without replacing the item ID.
    pub fn execute(&mut self, input: &Value) -> Result<String> {
        let object = input
            .as_object()
            .ok_or_else(|| anyhow::anyhow!("TODO action must be a JSON object"))?;
        let action = required_string(object, "action")?;

        match action {
            "add" => {
                allow_fields(object, &["action", "title", "details"])?;
                let title = nonempty_string(object, "title")?.to_owned();
                let details = optional_string(object, "details")?;
                let id = self.allocate_id()?;
                self.items.push(TodoItem {
                    id,
                    title: title.clone(),
                    details,
                    status: TodoStatus::Pending,
                });
                Ok(format!("Added TODO #{id}: {title}"))
            }
            "list" => {
                allow_fields(object, &["action"])?;
                Ok(self.format_list())
            }
            "update" => {
                allow_fields(object, &["action", "id", "title", "details", "status"])?;
                let id = required_id(object)?;
                let title = object
                    .get("title")
                    .map(|_| nonempty_string(object, "title").map(str::to_owned))
                    .transpose()?;
                let details = object
                    .get("details")
                    .map(|_| optional_string(object, "details"))
                    .transpose()?;
                let status = object
                    .get("status")
                    .map(|_| required_string(object, "status").and_then(TodoStatus::parse))
                    .transpose()?;
                if title.is_none() && details.is_none() && status.is_none() {
                    bail!("TODO update must provide title, details, or status");
                }
                let item = self
                    .items
                    .iter_mut()
                    .find(|item| item.id == id)
                    .ok_or_else(|| anyhow::anyhow!("TODO item #{id} does not exist"))?;
                if let Some(title) = title {
                    item.title = title;
                }
                if let Some(details) = details {
                    item.details = details;
                }
                if let Some(status) = status {
                    item.status = status;
                }
                Ok(format!("Updated TODO #{id}: {}", item.title))
            }
            "remove" => {
                allow_fields(object, &["action", "id"])?;
                let id = required_id(object)?;
                let index = self
                    .items
                    .iter()
                    .position(|item| item.id == id)
                    .ok_or_else(|| anyhow::anyhow!("TODO item #{id} does not exist"))?;
                let item = self.items.remove(index);
                Ok(format!("Removed TODO #{id}: {}", item.title))
            }
            "clear" => {
                allow_fields(object, &["action"])?;
                let count = self.items.len();
                self.items.clear();
                Ok(format!("Cleared {count} TODO item(s)."))
            }
            unknown => bail!(
                "unknown TODO action {unknown:?}; expected add, list, update, remove, or clear"
            ),
        }
    }

    fn allocate_id(&mut self) -> Result<u64> {
        // `next_id` is persisted, but also treat the records as authoritative
        // when loading an older or hand-edited session that omitted it or set
        // it behind an existing item. Otherwise an add could reuse a live ID.
        let after_existing = self
            .items
            .iter()
            .map(|item| item.id)
            .max()
            .unwrap_or(0)
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("TODO ID space is exhausted"))?;
        let id = self.next_id.max(1).max(after_existing);
        self.next_id = id
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("TODO ID space is exhausted"))?;
        Ok(id)
    }

    fn format_list(&self) -> String {
        if self.items.is_empty() {
            return "No TODO items.".to_owned();
        }
        let completed = self
            .items
            .iter()
            .filter(|item| item.status == TodoStatus::Completed)
            .count();
        let mut output = format!("TODOs ({completed}/{} completed):", self.items.len());
        for item in &self.items {
            output.push_str(&format!(
                "\n- [{}] #{} {}",
                item.status.marker(),
                item.id,
                item.title
            ));
            if let Some(details) = &item.details {
                output.push_str("\n  ");
                output.push_str(details);
            }
        }
        output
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

fn required_id(object: &Map<String, Value>) -> Result<u64> {
    object
        .get("id")
        .ok_or_else(|| anyhow::anyhow!("TODO action is missing required field \"id\""))?
        .as_u64()
        .filter(|id| *id > 0)
        .ok_or_else(|| anyhow::anyhow!("TODO action field \"id\" must be a positive integer"))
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
