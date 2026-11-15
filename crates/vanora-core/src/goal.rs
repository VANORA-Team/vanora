//! Serializable state for the built-in goal tool.
//!
//! A [`GoalState`] can be stored in a session snapshot with `serde_json::to_value`
//! and restored with `serde_json::from_value`.

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// The current or most recently completed goal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Goal {
    /// Short description of the objective.
    pub title: String,
    /// Optional additional context for the objective.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Most recently reported progress.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<String>,
    /// Optional completion summary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// Whether this goal is still active.
    pub status: GoalStatus,
}

/// Lifecycle state of a goal.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalStatus {
    Active,
    Completed,
}

/// Serializable state owned by one session.
///
/// A completed goal is retained in `goal` for session history, while [`Self::active`]
/// and the `get` action only expose goals whose status is active. A subsequent `set`
/// starts a new goal and replaces the retained one.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GoalState {
    pub goal: Option<Goal>,
}

impl GoalState {
    /// Return the active goal, if one exists.
    pub fn active(&self) -> Option<&Goal> {
        self.goal
            .as_ref()
            .filter(|goal| goal.status == GoalStatus::Active)
    }

    /// Execute a goal action from a JSON object and return a user-facing result.
    ///
    /// Supported inputs are `{"action":"set","title":"..."}` (with an
    /// optional `description`), `{"action":"update","progress":"..."}`,
    /// `{"action":"complete"}` (with an optional `summary`), and
    /// `{"action":"get"}`.
    pub fn execute(&mut self, input: &Value) -> Result<String> {
        let object = input
            .as_object()
            .ok_or_else(|| anyhow::anyhow!("goal action must be a JSON object"))?;
        let action = required_string(object, "action")?;

        match action {
            "set" => {
                allow_fields(object, &["action", "title", "description"])?;
                let title = nonempty_string(object, "title")?;
                let description = optional_string(object, "description")?;
                self.goal = Some(Goal {
                    title: title.to_owned(),
                    description,
                    progress: None,
                    summary: None,
                    status: GoalStatus::Active,
                });
                Ok(format!("Goal set: {title}"))
            }
            "update" => {
                allow_fields(object, &["action", "progress"])?;
                let progress = nonempty_string(object, "progress")?;
                let goal = self
                    .active_goal_mut()
                    .ok_or_else(|| anyhow::anyhow!("cannot update: no active goal"))?;
                goal.progress = Some(progress.to_owned());
                Ok(format!("Goal progress updated: {progress}"))
            }
            "complete" => {
                allow_fields(object, &["action", "summary"])?;
                let summary = optional_string(object, "summary")?;
                let goal = self
                    .active_goal_mut()
                    .ok_or_else(|| anyhow::anyhow!("cannot complete: no active goal"))?;
                goal.summary = summary;
                goal.status = GoalStatus::Completed;
                Ok(match goal.summary.as_deref() {
                    Some(summary) => format!("Goal completed: {summary}"),
                    None => format!("Goal completed: {}", goal.title),
                })
            }
            "get" => {
                allow_fields(object, &["action"])?;
                Ok(match self.active() {
                    Some(goal) => format_goal(goal),
                    None => "No active goal.".to_owned(),
                })
            }
            unknown => {
                bail!("unknown goal action {unknown:?}; expected set, update, complete, or get")
            }
        }
    }

    fn active_goal_mut(&mut self) -> Option<&mut Goal> {
        self.goal
            .as_mut()
            .filter(|goal| goal.status == GoalStatus::Active)
    }
}

fn required_string<'a>(object: &'a Map<String, Value>, field: &str) -> Result<&'a str> {
    object
        .get(field)
        .ok_or_else(|| anyhow::anyhow!("goal action is missing required field {field:?}"))?
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("goal action field {field:?} must be a string"))
}

fn nonempty_string<'a>(object: &'a Map<String, Value>, field: &str) -> Result<&'a str> {
    let value = required_string(object, field)?;
    let value = value.trim();
    if value.is_empty() {
        bail!("goal action field {field:?} must not be empty");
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
        Some(_) => bail!("goal action field {field:?} must be a string or null"),
    }
}

fn allow_fields(object: &Map<String, Value>, allowed: &[&str]) -> Result<()> {
    if let Some(field) = object
        .keys()
        .find(|field| !allowed.contains(&field.as_str()))
    {
        bail!("unexpected goal action field {field:?}");
    }
    Ok(())
}

fn format_goal(goal: &Goal) -> String {
    let mut output = format!("Active goal: {}", goal.title);
    if let Some(description) = &goal.description {
        output.push_str("\nDescription: ");
        output.push_str(description);
    }
    if let Some(progress) = &goal.progress {
        output.push_str("\nProgress: ");
        output.push_str(progress);
    }
    output
}
