//! `agent_workspaces` tool: list the changes that isolated agents delivered,
//! and settle them.
//!
//! [`integrate`] plans the merge. This tool writes the planned files the way
//! `apply_patch` does: the session's permissions judge every path first, each
//! file is locked, and nothing is written if a file changed in between.

use super::{apply_patch::WriteTargetPolicy, write::write_resolved, *};
use crate::runtime::{
    lease::Lease,
    subagent_runtime::SubagentDeliveryState as State,
    subagent_workspace::{
        CheckoutRetention,
        delivery::{self, Manifest},
        integrate::{Outcome, Plan},
        list_managed_workspaces,
    },
    tool_fs::ToolPath,
};

/// The name under which permission rules, approvals and automatic review see
/// the files that integrating changes writes.
pub(crate) const INTEGRATE_APPROVAL_NAME: &str = "integrate_agent_changes";

/// Most lines of conflicting text one result quotes.
const MAX_CONFLICT_LINES: usize = 200;

/// The parts of the session that settling changes needs.
pub(super) struct SettleContext<'a> {
    pub(super) call_id: &'a str,
    pub(super) root: &'a Path,
    pub(super) workspace: &'a ToolWorkspace,
    pub(super) permissions: &'a mut SessionPermissions,
    pub(super) interaction: Option<&'a InteractionClient>,
    pub(super) session_allowed_tools: &'a mut HashSet<String>,
    pub(super) reviewer: Option<&'a dyn AutoReviewer>,
    pub(super) config: &'a SubagentConfig,
    pub(super) background_subagents: Option<&'a BackgroundSubagentManager>,
    /// Workflow runs that may still use the worktrees of their steps.
    pub(super) active_workflows: Vec<String>,
    pub(super) cancellation: &'a CancellationToken,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    Preview,
    Integrate,
    Discard,
    Defer,
}

struct Request {
    action: Action,
    task: String,
    paths: Option<Vec<String>>,
    /// Write files that conflict, with conflict markers.
    markers: bool,
    reason: Option<String>,
}

/// What one delivery's action did.
struct Settled {
    text: String,
    is_error: bool,
    state: Option<State>,
    paths: Vec<String>,
}

pub(super) async fn run(input: &Value, mut context: SettleContext<'_>) -> Result<ToolResult> {
    let managed_root = context
        .config
        .worktree_directory()
        .context("subagent isolation requires a configured Vanora data directory")?;
    let Some(request) = parse_request(input)? else {
        let listing =
            tokio::task::spawn_blocking(move || list_managed_workspaces(&managed_root)).await?;
        return Ok(finalize_tool_result(ToolResult::text(listing, false)));
    };

    let session = context.config.request_options.session_id.clone();
    let task = request.task.clone();
    let deliveries = tokio::task::spawn_blocking(move || {
        find_deliveries(&managed_root, &task, session.as_deref())
    })
    .await??;
    let mut texts = Vec::new();
    let mut details = Vec::new();
    let mut is_error = false;
    for manifest in deliveries {
        let reference = manifest.reference();
        // The members of a batch are separate deliveries, so one that cannot
        // be settled does not hold back the others.
        let settled = match context.settle(manifest, &request).await {
            Ok(settled) => settled,
            Err(error) => Settled {
                text: format!("{reference}: {error:#}"),
                is_error: true,
                state: None,
                paths: Vec::new(),
            },
        };
        is_error |= settled.is_error;
        if let (Some(state), Some(manager)) = (settled.state, context.background_subagents) {
            manager.set_delivery(&reference, state);
        }
        details.push(json!({
            "task": reference,
            "state": settled.state,
            "paths": settled.paths,
        }));
        texts.push(settled.text);
        if context.cancellation.is_cancelled() {
            break;
        }
    }
    let mut result = ToolResult::text(texts.join("\n\n"), is_error);
    result.details = Some(json!({"deliveries": details}));
    Ok(finalize_tool_result(result))
}

/// The requested action, or `None` to list what there is.
fn parse_request(input: &Value) -> Result<Option<Request>> {
    let text = |key: &str| -> Result<Option<String>> {
        match input.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(text)) if !text.trim().is_empty() => Ok(Some(text.clone())),
            Some(_) => bail!("`{key}` must be a non-empty string"),
        }
    };
    let action = match text("action")?.as_deref() {
        None | Some("list") => return Ok(None),
        Some("preview") => Action::Preview,
        Some("integrate") => Action::Integrate,
        Some("discard") => Action::Discard,
        Some("defer") => Action::Defer,
        Some(other) => bail!("unknown agent_workspaces action {other:?}"),
    };
    let task = text("task")?.context(
        "`task` must name the subagent whose changes to settle; the list action shows them",
    )?;
    let paths = match input.get("paths") {
        None | Some(Value::Null) => None,
        Some(paths) => {
            let paths = serde_json::from_value::<Vec<String>>(paths.clone())
                .context("`paths` must be an array of file paths")?;
            anyhow::ensure!(!paths.is_empty(), "`paths` must name at least one file");
            Some(
                paths
                    .iter()
                    .map(|path| path.replace('\\', "/").trim_start_matches("./").to_owned())
                    .collect(),
            )
        }
    };
    let markers = match text("conflicts")?.as_deref() {
        None | Some("fail") => false,
        Some("markers") => true,
        Some(other) => bail!("`conflicts` must be `fail` or `markers`, not {other:?}"),
    };
    let reason = text("reason")?;
    if action == Action::Defer {
        anyhow::ensure!(
            reason.is_some(),
            "deferring changes requires a `reason`, which is shown when they are due again"
        );
    }
    if paths.is_some() && !matches!(action, Action::Preview | Action::Integrate) {
        bail!("`paths` applies only to preview and integrate");
    }
    Ok(Some(Request {
        action,
        task,
        paths,
        markers,
        reason,
    }))
}

fn find_deliveries(
    managed_root: &Path,
    task: &str,
    session: Option<&str>,
) -> Result<Vec<Manifest>> {
    let mut named = delivery::manifests(managed_root)
        .into_iter()
        .filter(|manifest| manifest.is_named(task))
        .collect::<Vec<_>>();
    anyhow::ensure!(
        !named.is_empty(),
        "no changes of {task:?} are recorded. It worked in place, changed nothing, or its record expired. The list action shows what is left."
    );
    named.retain(|manifest| {
        subagent_belongs_to_session(
            manifest
                .owner
                .as_ref()
                .and_then(|owner| owner.session.as_deref()),
            session,
        )
    });
    anyhow::ensure!(
        !named.is_empty(),
        "the changes of {task:?} belong to another session, which settles them"
    );
    // A dispatch names all of its agents. Those that were settled before need
    // nothing more, unless they are all there is.
    if named
        .iter()
        .any(|manifest| !manifest.state().is_some_and(State::is_settled))
    {
        named.retain(|manifest| !manifest.state().is_some_and(State::is_settled));
    }
    Ok(named)
}

impl SettleContext<'_> {
    async fn settle(&mut self, manifest: Manifest, request: &Request) -> Result<Settled> {
        let reference = manifest.reference();
        if let Some(state) = manifest.state().filter(|state| state.is_settled()) {
            return Ok(Settled {
                text: format!("{reference}: its changes were {} before.", state.as_str()),
                is_error: false,
                state: Some(state),
                paths: Vec::new(),
            });
        }
        if manifest.state() == Some(State::Held)
            && let Some(origin) = manifest
                .owner
                .as_ref()
                .and_then(|owner| owner.origin.as_ref())
            && self.active_workflows.contains(origin)
        {
            bail!("workflow {origin} still runs and may use its changes");
        }
        let action = request.action;
        let (mut manifest, lease, incomplete) =
            tokio::task::spawn_blocking(move || open(manifest, action)).await??;
        match action {
            Action::Preview => preview(manifest, lease, request.paths.clone()).await,
            Action::Integrate => self.integrate(manifest, lease, request).await,
            Action::Discard => {
                let reason = request.reason.clone();
                tokio::task::spawn_blocking(move || {
                    let _lease = lease;
                    let remains = manifest.settle(State::Discarded, reason)?;
                    let mut text = format!("{reference}: discarded.");
                    match (&incomplete, &manifest.patch) {
                        (Some(problem), _) => text.push_str(&format!(
                            " Its unfinished work could not be saved as a patch: {problem}."
                        )),
                        (None, Some(patch)) => {
                            text.push_str(&format!(" The changes stay for a while in {patch}."));
                        }
                        (None, None) => {}
                    }
                    append_remains(&mut text, &remains);
                    Ok(Settled {
                        text,
                        is_error: false,
                        state: Some(State::Discarded),
                        paths: Vec::new(),
                    })
                })
                .await?
            }
            Action::Defer => {
                let reason = request.reason.clone();
                tokio::task::spawn_blocking(move || {
                    let _lease = lease;
                    let mut record = manifest.record_in(State::Deferred);
                    record.reason = reason;
                    manifest.save_record(record)?;
                    Ok(Settled {
                        text: format!(
                            "{reference}: deferred. Its branch {} stays, and the changes are due again when this session reopens.",
                            manifest.branch
                        ),
                        is_error: false,
                        state: Some(State::Deferred),
                        paths: Vec::new(),
                    })
                })
                .await?
            }
        }
    }

    async fn integrate(
        &mut self,
        manifest: Manifest,
        lease: Lease,
        request: &Request,
    ) -> Result<Settled> {
        let reference = manifest.reference();
        let only = request.paths.clone();
        let (manifest, plan) = tokio::task::spawn_blocking(move || {
            let plan = manifest.plan(only.as_deref())?;
            Ok::<_, anyhow::Error>((manifest, plan))
        })
        .await??;
        if !request.markers && plan.conflicts().next().is_some() {
            return Ok(Settled {
                text: format!(
                    "{reference}: nothing was written, because these files conflict with the current ones.\n{}\n\nintegrate accepts `paths` to take only the other files, and `conflicts: \"markers\"` to write the conflicting files with conflict markers for you to resolve.",
                    conflicts_text(&plan)
                ),
                is_error: true,
                state: manifest.state(),
                paths: Vec::new(),
            });
        }

        let mut writes = Vec::new();
        let mut by_hand = Vec::new();
        for file in &plan.files {
            let contents = match &file.outcome {
                Outcome::Applied => continue,
                Outcome::Write(contents) => Some(contents.clone()),
                Outcome::Delete => None,
                Outcome::Conflict {
                    merged: Some(merged),
                    ..
                } => Some(merged.clone()),
                Outcome::Conflict {
                    reason,
                    merged: None,
                } => {
                    by_hand.push(format!("- {}: {reason}", file.path));
                    continue;
                }
            };
            writes.push(FileChange {
                path: file.path.clone(),
                argument: tool_argument(self.root, &manifest.repository, &file.path),
                before: file.current.clone(),
                after: contents,
                executable: file.executable,
            });
        }
        if !writes.is_empty() {
            self.write(&reference, &writes).await?;
        }

        let marked = plan
            .conflicts()
            .filter(|file| {
                matches!(&file.outcome, Outcome::Conflict { merged: Some(merged), .. }
                    if merged.windows(8).any(|window| window == b"<<<<<<< "))
            })
            .map(|file| file.path.clone())
            .collect::<Vec<_>>();
        let taken = plan
            .files
            .iter()
            .filter(|file| !matches!(file.outcome, Outcome::Conflict { merged: None, .. }))
            .map(|file| file.path.clone())
            .collect::<Vec<_>>();
        let written = writes
            .into_iter()
            .map(|change| change.path)
            .collect::<Vec<_>>();
        tokio::task::spawn_blocking(move || {
            let _lease = lease;
            record_integration(manifest, taken, written, marked, by_hand)
        })
        .await?
    }

    /// Write `changes`, all of them or none.
    async fn write(&mut self, reference: &str, changes: &[FileChange]) -> Result<()> {
        let paths = changes
            .iter()
            .map(|change| change.argument.as_str())
            .collect::<Vec<_>>();
        let call = ToolCall {
            id: self.call_id.to_owned(),
            name: INTEGRATE_APPROVAL_NAME.to_owned(),
            input: json!({"task": reference, "paths": paths}),
            arguments_error: None,
        };
        let authorized = authorize(
            &call,
            self.root,
            self.permissions,
            self.interaction,
            self.session_allowed_tools,
            self.cancellation,
            self.reviewer,
        )
        .await
        .context("tool permission error")?;
        let policy = WriteTargetPolicy {
            root: self.root,
            boundary: authorized.boundary,
            additional_roots: &authorized.additional_workspace_roots,
            host_task_checkout: authorized.host_task_checkout.as_deref(),
        };
        let workspace = authorized.file_workspace(self.root, self.workspace);
        let mut targets = Vec::with_capacity(changes.len());
        for change in changes {
            let target = workspace
                .file_system
                .resolve_for_write(&workspace.root, &change.argument)
                .await
                .with_context(|| format!("resolve {}", change.argument))?;
            policy.check(&target)?;
            workspace.check_target(&change.argument, &target)?;
            targets.push(target);
        }
        let _locks = tokio::select! {
            biased;
            _ = self.cancellation.cancelled() => bail!("Operation aborted"),
            locks = self.workspace.lock_paths(&targets) => locks,
        };
        for (change, target) in changes.iter().zip(&targets) {
            // An approval can take a while, and commands do not take the locks.
            anyhow::ensure!(
                self.read(target).await? == change.before,
                "{} changed while its changes were being integrated. Nothing was written; integrate them again.",
                change.path
            );
            let is_text = [&change.before, &change.after]
                .into_iter()
                .flatten()
                .all(|contents| std::str::from_utf8(contents).is_ok());
            if is_text {
                // An editor may have changes that are not on disk.
                self.workspace
                    .editor_write_base(target, None, self.cancellation)
                    .await?;
            }
        }
        if self.cancellation.is_cancelled() {
            bail!("Operation aborted");
        }
        for (index, (change, target)) in changes.iter().zip(&targets).enumerate() {
            let result = self
                .write_file(
                    target,
                    change.before.is_some(),
                    &change.after,
                    self.cancellation,
                )
                .await;
            let Err(error) = result else {
                set_executable(target, change.executable);
                continue;
            };
            let mut message = format!("could not write {}: {error:#}", change.path);
            // The files that were written go back even if the turn was
            // cancelled, which is one way to get here.
            let settle = CancellationToken::new();
            let mut restored = true;
            for (written, target) in changes[..index].iter().zip(&targets).rev() {
                if let Err(error) = self
                    .write_file(target, written.after.is_some(), &written.before, &settle)
                    .await
                {
                    restored = false;
                    message.push_str(&format!(
                        "\n{} has the subagent's changes and could not be restored: {error:#}",
                        written.path
                    ));
                }
            }
            if restored {
                message.push_str("\nThe current files are as they were before.");
            }
            bail!("{message}");
        }
        for (change, target) in changes.iter().zip(&targets) {
            match &change.after {
                Some(contents) => self
                    .workspace
                    .record_file_written_if_tracked(target, contents),
                None => self.workspace.record_file_deleted(target),
            }
        }
        Ok(())
    }

    async fn read(&self, target: &ToolPath) -> Result<Option<Vec<u8>>> {
        use tokio::io::AsyncReadExt;

        let mut file = match self.workspace.file_system.open_read(target).await {
            Ok(file) => file.reader,
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
            {
                return Ok(None);
            }
            Err(error) => {
                return Err(error).with_context(|| format!("read {}", target.as_str()));
            }
        };
        let mut contents = Vec::new();
        file.read_to_end(&mut contents)
            .await
            .with_context(|| format!("read {}", target.as_str()))?;
        Ok(Some(contents))
    }

    async fn write_file(
        &self,
        target: &ToolPath,
        exists: bool,
        contents: &Option<Vec<u8>>,
        cancellation: &CancellationToken,
    ) -> Result<()> {
        match contents {
            Some(contents) => {
                write_resolved(
                    self.workspace,
                    target,
                    contents.clone(),
                    !exists,
                    cancellation,
                )
                .await
            }
            None if exists => {
                self.workspace
                    .file_system
                    .remove(&self.workspace.root, target, cancellation)
                    .await
            }
            None => Ok(()),
        }
    }
}

struct FileChange {
    /// The path below the repository root.
    path: String,
    /// The path as a file tool would take it.
    argument: String,
    before: Option<Vec<u8>>,
    after: Option<Vec<u8>>,
    executable: Option<bool>,
}

/// Take `manifest`'s container for an action, and put work that only its
/// checkout has on its branch first. The last value says why that failed, when
/// the action can do without it.
fn open(manifest: Manifest, action: Action) -> Result<(Manifest, Lease, Option<String>)> {
    let take = |manifest: &Manifest| -> Result<(Manifest, Lease)> {
        let lease = manifest
            .lease()?
            .context("the subagent still works on them, or another session settles them")?;
        // Whoever had the lease before may have changed the record.
        Ok((Manifest::read(&manifest.container)?, lease))
    };
    let (manifest, lease) = take(&manifest)?;
    let Some(state) = manifest.state() else {
        bail!(
            "it delivered nothing yet. A subagent that was interrupted can be resumed, and its worktree is {}",
            manifest.checkout().display()
        );
    };
    anyhow::ensure!(
        !state.is_settled(),
        "its changes were {} by another session",
        state.as_str()
    );
    let retention = match state {
        State::Resumable => CheckoutRetention::ForResume,
        State::Held => CheckoutRetention::UntilWorkflowCompletes,
        _ => return Ok((manifest, lease, None)),
    };
    if action == Action::Defer || !manifest.checkout().is_dir() {
        return Ok((manifest, lease, None));
    }
    // An agent that stopped early, or a later step of its workflow, may have
    // left changes in the checkout that no delivery has collected.
    let delivered = manifest.checkout_is_delivered();
    if matches!(delivered, Ok(true)) {
        return Ok((manifest, lease, None));
    }
    let collected = delivered.and_then(|_| {
        manifest.redeliver(lease, retention)?;
        anyhow::ensure!(
            manifest.container.join("manifest.json").is_file(),
            "the subagent left no changes, so its worktree was removed"
        );
        take(&manifest)
    });
    match collected {
        Ok((manifest, lease)) => Ok((manifest, lease, None)),
        // What cannot be collected can still be dropped.
        Err(error) if action == Action::Discard && manifest.container.exists() => {
            let (manifest, lease) = take(&manifest)?;
            Ok((manifest, lease, Some(format!("{error:#}"))))
        }
        Err(error) => Err(error),
    }
}

async fn preview(manifest: Manifest, lease: Lease, only: Option<Vec<String>>) -> Result<Settled> {
    tokio::task::spawn_blocking(move || {
        let _lease = lease;
        let plan = manifest.plan(only.as_deref())?;
        let mut text = format!(
            "{}: {}",
            manifest.reference(),
            manifest
                .owner
                .as_ref()
                .map_or_else(String::new, |owner| format!(
                    "{}: {}",
                    owner.agent, owner.task
                ))
        );
        for file in &plan.files {
            let effect = match &file.outcome {
                Outcome::Applied => "already in the current file",
                Outcome::Write(_) if file.current.is_none() => "new file",
                Outcome::Write(_) => "merges without conflicts",
                Outcome::Delete => "deletes the file",
                Outcome::Conflict { .. } => continue,
            };
            text.push_str(&format!("\n- {}: {effect}", file.path));
        }
        if plan.conflicts().next().is_some() {
            text.push_str(&format!("\nConflicts:\n{}", conflicts_text(&plan)));
        }
        if let Some(patch) = &manifest.patch {
            text.push_str(&format!("\nThe complete diff is in {patch}."));
        }
        if let Some(kept) = manifest.record().and_then(|record| record.kept) {
            text.push_str(&format!(
                "\nIts worktree {} has more than this, because {kept}.",
                manifest.checkout().display()
            ));
        }
        Ok(Settled {
            text,
            is_error: false,
            state: manifest.state(),
            paths: plan.files.iter().map(|file| file.path.clone()).collect(),
        })
    })
    .await?
}

/// Record what was integrated, and settle the changes once nothing is left.
fn record_integration(
    mut manifest: Manifest,
    taken: Vec<String>,
    written: Vec<String>,
    marked: Vec<String>,
    by_hand: Vec<String>,
) -> Result<Settled> {
    let reference = manifest.reference();
    let mut text = if written.is_empty() {
        format!("{reference}: the current files already contain these changes.")
    } else {
        format!(
            "{reference}: integrated {} file(s) without committing them:\n{}",
            written.len(),
            written
                .iter()
                .map(|path| format!("- {path}"))
                .collect::<Vec<_>>()
                .join("\n")
        )
    };
    let mut record = manifest
        .record()
        .context("the subagent's changes have no record")?;
    for path in taken {
        if !record.integrated.contains(&path) {
            record.integrated.push(path);
        }
    }
    record.unresolved.retain(|path| {
        crate::runtime::subagent_workspace::integrate::has_conflict_marker(
            &manifest.repository.join(path),
        )
    });
    for path in &marked {
        if !record.unresolved.contains(path) {
            record.unresolved.push(path.clone());
        }
    }
    // The parent hears about what is left now, and once more before it stops.
    record.prompted = false;
    if record.state == State::Deferred {
        record.state = State::Pending;
        record.reason = None;
    }
    let kept = record.kept.clone();
    let unresolved = record.unresolved.clone();
    manifest.save_record(record)?;

    if !unresolved.is_empty() {
        text.push_str(&format!(
            "\nConflict markers are left in {}. The changes count as integrated once they are resolved.",
            unresolved.join(", ")
        ));
    }
    if !by_hand.is_empty() {
        text.push_str(&format!(
            "\nThese were not written and need a decision by hand:\n{}\nWhen that is done, discard drops the rest of the changes.",
            by_hand.join("\n")
        ));
    }
    let left = manifest.plan(None)?;
    let state = if !unresolved.is_empty() || !left.is_applied() {
        if by_hand.is_empty() && !left.is_applied() {
            text.push_str(&format!("\nNot integrated yet: {}", left.summary(20)));
        }
        manifest.state().unwrap_or(State::Pending)
    } else if let Some(kept) = kept {
        // Settling them would delete the worktree with the rest of the work.
        let mut record = manifest.record_in(State::Deferred);
        record.reason = Some(format!(
            "the branch is integrated, but its worktree has more because {kept}"
        ));
        manifest.save_record(record)?;
        text.push_str(&format!(
            "\nIts worktree {} has more, because {kept}. Copy what is needed by hand. discard then removes the worktree and its branch.",
            manifest.checkout().display()
        ));
        State::Deferred
    } else {
        let remains = manifest.settle(State::Integrated, None)?;
        text.push_str("\nIts worktree and branch are no longer needed and were removed.");
        append_remains(&mut text, &remains);
        State::Integrated
    };
    Ok(Settled {
        text,
        is_error: false,
        state: Some(state),
        paths: written,
    })
}

fn append_remains(text: &mut String, remains: &[String]) {
    for remains in remains {
        text.push_str(&format!("\n{remains}"));
    }
}

/// The path of `file` as a file tool would take it: relative to the working
/// directory when it is below that.
fn tool_argument(root: &Path, repository: &Path, file: &str) -> String {
    let path = file
        .split('/')
        .fold(repository.to_path_buf(), |path, part| path.join(part));
    let path = dunce::simplified(&path);
    let canonical = dunce::canonicalize(root);
    let root = canonical.as_deref().unwrap_or(root);
    match path.strip_prefix(dunce::simplified(root)) {
        Ok(relative) => relative.to_string_lossy().replace('\\', "/"),
        Err(_) => path.to_string_lossy().into_owned(),
    }
}

/// Every conflicting file with its reason, and the lines that conflict.
fn conflicts_text(plan: &Plan) -> String {
    let mut text = String::new();
    let mut lines_left = MAX_CONFLICT_LINES;
    for file in plan.conflicts() {
        let Outcome::Conflict { reason, merged } = &file.outcome else {
            continue;
        };
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&format!("- {}: {reason}", file.path));
        let Some(merged) = merged else {
            continue;
        };
        let merged = String::from_utf8_lossy(merged);
        let mut inside = false;
        for (number, line) in merged.lines().enumerate() {
            if line.starts_with("<<<<<<< ") {
                inside = true;
                text.push_str(&format!("\n  at line {}:", number + 1));
            }
            if !inside {
                continue;
            }
            if lines_left == 0 {
                text.push_str("\n    ... (more conflicting lines are left out)");
                return text;
            }
            lines_left -= 1;
            text.push_str(&format!("\n    {line}"));
            if line.starts_with(">>>>>>> ") {
                inside = false;
            }
        }
    }
    text
}

/// Give a written file the executable bit the subagent changed. A file system
/// that has none keeps the file as it is.
#[cfg(unix)]
fn set_executable(target: &ToolPath, executable: Option<bool>) {
    use std::os::unix::fs::PermissionsExt;

    let Some(executable) = executable else {
        return;
    };
    let path = Path::new(target.as_str());
    let result = std::fs::metadata(path).and_then(|metadata| {
        let mode = metadata.permissions().mode();
        // Whoever can read the file can run it, as Git does it.
        let mode = if executable {
            mode | ((mode & 0o444) >> 2)
        } else {
            mode & !0o111
        };
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
    });
    if let Err(error) = result {
        log::warn!(
            "vanora: could not change the mode of {}: {error}",
            path.display()
        );
    }
}

#[cfg(not(unix))]
fn set_executable(_target: &ToolPath, _executable: Option<bool>) {}
