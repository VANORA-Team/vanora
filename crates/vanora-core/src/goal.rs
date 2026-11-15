//! Serializable state for the built-in goal tool.
//!
//! A [`GoalState`] can be stored in a session snapshot with `serde_json::to_value`
//! and restored with `serde_json::from_value`.

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// One outcome contract attached to a Vanora session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Goal {
    /// The outcome the agent is expected to reach.
    pub title: String,
    /// Context that helps the agent pursue the outcome.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// A measurable condition that defines success.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub success_criteria: Option<String>,
    /// The evidence surface that should be checked before completion.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification: Option<String>,
    /// Constraints that must remain true while pursuing the goal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub constraints: Option<String>,
    /// Most recently reported progress.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<String>,
    /// Evidence recorded when the goal is marked complete.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_evidence: Option<String>,
    /// A short summary recorded on completion.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// Current lifecycle state.
    pub status: GoalStatus,
}

/// Lifecycle state of a goal.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalStatus {
    #[default]
    Active,
    Paused,
    Completed,
}

/// Serializable goal lifecycle state owned by one session.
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

    /// Return the current goal even when it is paused or completed.
    pub fn current(&self) -> Option<&Goal> {
        self.goal.as_ref()
    }

    /// Execute a goal action from a JSON object and return a user-facing result.
    ///
    /// Completion requires a concrete evidence statement. Pause, resume, and
    /// clear are intended to run only when the user explicitly requests them.
    pub fn execute(&mut self, input: &Value) -> Result<String> {
        let object = input
            .as_object()
            .ok_or_else(|| anyhow::anyhow!("goal action must be a JSON object"))?;
        let action = required_string(object, "action")?;

        match action {
            "set" => {
                allow_fields(
                    object,
                    &[
                        "action",
                        "title",
                        "description",
                        "success_criteria",
                        "verification",
                        "constraints",
                    ],
                )?;
                let title = nonempty_string(object, "title")?;
                let description = optional_string(object, "description")?;
                let success_criteria = optional_string(object, "success_criteria")?;
                let verification = optional_string(object, "verification")?;
                let constraints = optional_string(object, "constraints")?;
                self.goal = Some(Goal {
                    title: title.to_owned(),
                    description,
                    success_criteria,
                    verification,
                    constraints,
                    progress: None,
                    completion_evidence: None,
                    summary: None,
                    status: GoalStatus::Active,
                });
                Ok(format!("Goal set: {title}"))
            }
            "update" => {
                allow_fields(object, &["action", "progress"])?;
                let progress = optional_string(object, "progress")?;
                let progress = progress
                    .filter(|progress| !progress.is_empty())
                    .ok_or_else(|| anyhow::anyhow!("goal update requires nonempty progress"))?;
                let goal = self
                    .active_goal_mut()
                    .ok_or_else(|| anyhow::anyhow!("cannot update: no active goal"))?;
                goal.progress = Some(progress.clone());
                Ok(format!("Goal progress updated: {progress}"))
            }
            "complete" => {
                allow_fields(object, &["action", "summary", "evidence"])?;
                let summary = optional_string(object, "summary")?;
                let evidence = nonempty_string(object, "evidence")?.to_owned();
                let goal = self
                    .active_goal_mut()
                    .ok_or_else(|| anyhow::anyhow!("cannot complete: no active goal"))?;
                goal.summary = summary;
                goal.completion_evidence = Some(evidence.clone());
                goal.status = GoalStatus::Completed;
                let summary = goal.summary.as_deref().unwrap_or(&goal.title);
                Ok(format!("Goal completed: {summary}\nEvidence: {evidence}"))
            }
            "get" => {
                allow_fields(object, &["action"])?;
                Ok(match self.current() {
                    Some(goal) => format_goal(goal),
                    None => "No current goal.".to_owned(),
                })
            }
            "pause" => {
                allow_fields(object, &["action"])?;
                self.pause()
            }
            "resume" => {
                allow_fields(object, &["action"])?;
                self.resume()
            }
            "clear" => {
                allow_fields(object, &["action"])?;
                self.clear()
            }
            unknown => {
                bail!(
                    "unknown goal action {unknown:?}; expected set, update, complete, get, pause, resume, or clear"
                )
            }
        }
    }

    /// Pause an active goal under user control.
    pub fn pause(&mut self) -> Result<String> {
        let goal = self
            .active_goal_mut()
            .ok_or_else(|| anyhow::anyhow!("cannot pause: no active goal"))?;
        goal.status = GoalStatus::Paused;
        Ok(format!("Goal paused: {}", goal.title))
    }

    /// Resume a goal paused by the user.
    pub fn resume(&mut self) -> Result<String> {
        let goal = self
            .goal
            .as_mut()
            .filter(|goal| goal.status == GoalStatus::Paused)
            .ok_or_else(|| anyhow::anyhow!("cannot resume: no paused goal"))?;
        goal.status = GoalStatus::Active;
        Ok(format!("Goal resumed: {}", goal.title))
    }

    /// Remove the current goal from the session state.
    pub fn clear(&mut self) -> Result<String> {
        let goal = self
            .goal
            .take()
            .ok_or_else(|| anyhow::anyhow!("cannot clear: no current goal"))?;
        Ok(format!("Goal cleared: {}", goal.title))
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
    let status = match goal.status {
        GoalStatus::Active => "active",
        GoalStatus::Paused => "paused",
        GoalStatus::Completed => "completed",
    };
    let mut output = format!("Goal ({status}): {}", goal.title);
    if let Some(description) = &goal.description {
        output.push_str("\nDescription: ");
        output.push_str(description);
    }
    if let Some(success_criteria) = &goal.success_criteria {
        output.push_str("\nSuccess criteria: ");
        output.push_str(success_criteria);
    }
    if let Some(verification) = &goal.verification {
        output.push_str("\nVerification: ");
        output.push_str(verification);
    }
    if let Some(constraints) = &goal.constraints {
        output.push_str("\nConstraints: ");
        output.push_str(constraints);
    }
    if let Some(progress) = &goal.progress {
        output.push_str("\nProgress: ");
        output.push_str(progress);
    }
    if let Some(evidence) = &goal.completion_evidence {
        output.push_str("\nCompletion evidence: ");
        output.push_str(evidence);
    }
    if let Some(summary) = &goal.summary {
        output.push_str("\nSummary: ");
        output.push_str(summary);
    }
    output
}
