//! Git worktree isolation for native subagents.

use std::{
    collections::hash_map::DefaultHasher,
    fs::{self, OpenOptions},
    hash::{Hash, Hasher},
    io::{Read, Write},
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};

use crate::runtime::{
    CancellationToken,
    tool_command::{
        CommandConfinement, DesktopLaunch, ToolCommandCompletion, ToolCommandExecutor,
        ToolCommandFuture, ToolCommandOutput, ToolCommandOutputCallback, ToolCommandRequest,
        ToolCommandSessionSnapshot, ToolCommandSessionStart,
    },
    tool_fs::{ToolPath, ToolWorkspace},
};

const MAX_DELIVERY_PATCH_BYTES: u64 = 32 * 1024 * 1024;
/// Worktrees kept on disk per repository; older terminal worktrees keep their
/// manifest and patch but lose the checkout.
const MAX_RETAINED_WORKTREES: usize = 15;
/// Child build commands share this many permits in one process.
const MAX_CONCURRENT_CHILD_BUILDS: usize = 2;
static CHILD_BUILD_SEMAPHORE: OnceLock<tokio::sync::Semaphore> = OnceLock::new();

fn child_build_semaphore() -> &'static tokio::sync::Semaphore {
    CHILD_BUILD_SEMAPHORE.get_or_init(|| tokio::sync::Semaphore::new(MAX_CONCURRENT_CHILD_BUILDS))
}

fn is_build_command(command: &str) -> bool {
    command
        .split_whitespace()
        .any(|word| matches!(word, "cargo" | "rustc" | "make" | "ninja"))
}
const PRUNED_MARKER: &str = ".pruned";
const SNAPSHOT_EXCLUDES: &[&str] = &[
    ":(exclude,glob)**/.vanora/sessions/**",
    ":(exclude,glob)**/.vanora/grants.sqlite*",
    ":(exclude,glob)**/.vanora/durable.sqlite*",
    // Project-local configuration may contain provider endpoint credentials;
    // the child currently does not consume these files.
    ":(exclude,glob)**/.vanora/mcp.json",
    ":(exclude,glob)**/.vanora/models.json",
    ":(exclude,glob)**/.vanora/models-store.json",
    ":(exclude,glob)**/.vanora/logs/**",
    ":(exclude,glob)**/.vanora/tokens/**",
    ":(exclude,glob)**/.vanora/subagent-worktrees/**",
    ":(exclude,glob)**/.vanora/subagents/**",
    ":(exclude,glob)**/.vanora/*.token",
    ":(exclude,glob)**/.vanora/*token*",
    ":(exclude,glob)**/.vanora/**/*token*",
    ":(exclude,glob)**/.env",
    ":(exclude,glob)**/.env.*",
    ":(exclude,glob)**/.ssh/**",
    ":(exclude,glob)**/auth.json",
    ":(exclude,glob)**/credentials.json",
    ":(exclude,glob)**/tokens.json",
    ":(exclude,glob)**/*.pem",
    ":(exclude,glob)**/*.key",
];
/// The index, in the container, through which delivery reads the worktree.
const DELIVERY_INDEX: &str = "delivery.index";
/// Settings that decide how Git writes and reads working-tree files. The
/// subagent's clone gets the parent's values, so its own Git reads the
/// worktree as delivery does.
const CHECKOUT_CONFIG_PATTERN: &str =
    r"^core\.(autocrlf|eol|safecrlf|symlinks|longpaths|checkroundtripencoding)$";
/// Configuration for Git commands that read the subagent's worktree with the
/// parent's repository: nothing that would start a process for, or write
/// state about, that worktree in the parent's Git directory.
const WORKTREE_GIT_CONFIG: &[&str] = &[
    "-c",
    "core.fsmonitor=false",
    "-c",
    "core.untrackedCache=false",
    "-c",
    "core.splitIndex=false",
    "-c",
    "core.sparseCheckout=false",
    "-c",
    "submodule.recurse=false",
];
/// Diff options for delivery. Ignoring submodules keeps Git out of any
/// repository the subagent nested in its worktree: inspecting a nested
/// repository runs Git there with that repository's configuration.
const DELIVERY_DIFF_OPTIONS: &[&str] = &[
    "--no-color",
    "--no-ext-diff",
    "--no-textconv",
    "--ignore-submodules=all",
];
static NEXT_WORKSPACE_ID: AtomicU64 = AtomicU64::new(1);
const WORKSPACE_ACTIVE: u8 = 0;
const WORKSPACE_FINALIZING: u8 = 1;
const WORKSPACE_FINALIZED: u8 = 2;
const WORKSPACE_INTERRUPTED: u8 = 3;

#[derive(Clone)]
pub(crate) struct IsolatedSubagentWorkspace {
    state: std::sync::Arc<WorkspaceState>,
    command_executor: std::sync::Arc<dyn ToolCommandExecutor>,
    workspace_trusted: bool,
}

pub(crate) struct WorktreeDelivery {
    pub(crate) summary: String,
    pub(crate) metadata: Option<WorktreeDeliveryMetadata>,
}

#[derive(Clone, Debug, serde::Serialize)]
pub(crate) struct WorktreeDeliveryMetadata {
    pub(crate) branch: String,
    pub(crate) path: String,
    pub(crate) patch: String,
    pub(crate) source_snapshot: String,
    pub(crate) changed_paths: Vec<String>,
}

struct WorkspaceState {
    repo_root: PathBuf,
    /// The parent checkout's Git directory: the only repository delivery
    /// runs Git with over the worktree.
    git_dir: PathBuf,
    parent_root: PathBuf,
    worktree_root: PathBuf,
    container: PathBuf,
    branch: String,
    snapshot_commit: String,
    lifecycle: std::sync::atomic::AtomicU8,
}

impl Drop for WorkspaceState {
    fn drop(&mut self) {
        if self
            .lifecycle
            .compare_exchange(
                WORKSPACE_ACTIVE,
                WORKSPACE_INTERRUPTED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
        {
            let _ = write_manifest(
                &self.container,
                &self.repo_root,
                &self.parent_root,
                &self.worktree_root,
                &self.branch,
                &self.snapshot_commit,
                "interrupted",
                None,
                Some("The subagent future was dropped before delivery was finalized."),
            );
        }
    }
}

impl IsolatedSubagentWorkspace {
    pub(crate) async fn prepare(
        parent_root: &Path,
        workspace: &ToolWorkspace,
        command_executor: &std::sync::Arc<dyn ToolCommandExecutor>,
        managed_root: &Path,
    ) -> Result<Self> {
        let parent_root = canonical_path(parent_root)
            .with_context(|| format!("resolve parent tool directory {}", parent_root.display()))?;
        let native_root = workspace.local_root().ok_or_else(|| {
            anyhow::anyhow!(
                "subagent isolation unavailable: filesystem backend does not expose a local Git workspace"
            )
        })?;
        let native_root =
            canonical_path(&native_root).context("resolve native filesystem workspace root")?;
        if native_root != parent_root {
            bail!(
                "subagent isolation unavailable: filesystem root {} does not match agent root {}",
                native_root.display(),
                parent_root.display()
            );
        }
        let managed_root = managed_root.to_path_buf();
        let prepared = tokio::task::spawn_blocking(move || {
            create_worktree_snapshot(&parent_root, &managed_root)
        })
        .await
        .context("subagent workspace preparation task failed")??;
        // Custom executors must opt into per-subagent process/session
        // isolation. The child's commands run in its worktree, so its
        // executor works from the worktree's copy of the tool directory: a
        // sandboxed executor makes that the only folder commands may write,
        // as the parent's makes the parent tool directory. The worktree is
        // a repository of its own, so Git works there too.
        let isolated_executor = match map_task_working_directory(
            &prepared.parent_root,
            &prepared.repo_root,
            &prepared.worktree_root,
            None,
        ) {
            // A sandboxed executor opens the worktree with the broker,
            // synchronously; keep that off the runtime's worker threads.
            Ok(tool_root) => {
                let parent = std::sync::Arc::clone(command_executor);
                let checkout = prepared.worktree_root.clone();
                tokio::task::spawn_blocking(move || parent.isolated_for(&tool_root, &checkout))
                    .await
                    .context("subagent executor task failed")
                    .and_then(|executor| executor)
            }
            Err(error) => Err(error),
        };
        let isolated_executor = match isolated_executor {
            Ok(executor) => executor,
            Err(error) => return Err(discard_prepared_worktree(prepared, error).await),
        };
        write_manifest(
            &prepared.container,
            &prepared.repo_root,
            &prepared.parent_root,
            &prepared.worktree_root,
            &prepared.branch,
            &prepared.snapshot_commit,
            "running",
            None,
            None,
        )
        .context("record isolated subagent workspace start")?;
        let guarded_executor: std::sync::Arc<dyn ToolCommandExecutor> =
            std::sync::Arc::new(GuardedToolCommandExecutor {
                inner: isolated_executor,
                worktree_root: prepared.worktree_root.clone(),
                forbidden_roots: vec![prepared.parent_root.clone(), prepared.repo_root.clone()],
            });

        Ok(Self {
            state: std::sync::Arc::new(WorkspaceState {
                repo_root: prepared.repo_root,
                git_dir: prepared.git_dir,
                parent_root: prepared.parent_root,
                worktree_root: prepared.worktree_root,
                container: prepared.container,
                branch: prepared.branch,
                snapshot_commit: prepared.snapshot_commit,
                lifecycle: std::sync::atomic::AtomicU8::new(WORKSPACE_ACTIVE),
            }),
            command_executor: guarded_executor,
            workspace_trusted: workspace.workspace_trusted,
        })
    }

    /// Reopen a retained worktree from `existing_container` when it is still
    /// present on disk for the same parent workspace, or prepare a fresh one
    /// (recovering a pruned `delivery.patch` when available).
    pub(crate) async fn reopen_or_prepare(
        existing_container: Option<&Path>,
        parent_root: &Path,
        workspace: &ToolWorkspace,
        command_executor: &std::sync::Arc<dyn ToolCommandExecutor>,
        managed_root: &Path,
    ) -> Result<Self> {
        let Some(container) = existing_container else {
            return Self::prepare(parent_root, workspace, command_executor, managed_root).await;
        };
        let canonical_parent = canonical_path(parent_root)
            .with_context(|| format!("resolve parent tool directory {}", parent_root.display()))?;
        let native_root = workspace.local_root().ok_or_else(|| {
            anyhow::anyhow!(
                "subagent isolation unavailable: filesystem backend does not expose a local Git workspace"
            )
        })?;
        let native_root =
            canonical_path(&native_root).context("resolve native filesystem workspace root")?;
        if native_root != canonical_parent {
            bail!(
                "subagent isolation unavailable: filesystem root {} does not match agent root {}",
                native_root.display(),
                canonical_parent.display()
            );
        }

        let container_owned = container.to_path_buf();
        let parent_for_reopen = canonical_parent.clone();
        let reopened = tokio::task::spawn_blocking(move || {
            reopen_worktree_snapshot(&container_owned, &parent_for_reopen)
        })
        .await
        .context("subagent workspace reopen task failed")??;
        let Some((prepared, last_child_tip)) = reopened else {
            let fresh =
                Self::prepare(parent_root, workspace, command_executor, managed_root).await?;
            let patch_path = container.join("delivery.patch");
            if container.join(PRUNED_MARKER).is_file() && patch_path.is_file() {
                let worktree_root = fresh.state.worktree_root.clone();
                tokio::task::spawn_blocking(move || {
                    apply_pruned_delivery_patch(&worktree_root, &patch_path)
                })
                .await
                .context("subagent pruned patch recovery task failed")??;
            }
            return Ok(fresh);
        };

        let tool_root = map_task_working_directory(
            &prepared.parent_root,
            &prepared.repo_root,
            &prepared.worktree_root,
            None,
        )?;
        let parent = std::sync::Arc::clone(command_executor);
        let checkout = prepared.worktree_root.clone();
        let isolated_executor =
            tokio::task::spawn_blocking(move || parent.isolated_for(&tool_root, &checkout))
                .await
                .context("subagent executor task failed")
                .and_then(|executor| executor)?;
        write_manifest_with_child_tip(
            &prepared.container,
            &prepared.repo_root,
            &prepared.parent_root,
            &prepared.worktree_root,
            &prepared.branch,
            &prepared.snapshot_commit,
            "running",
            None,
            None,
            last_child_tip.as_deref(),
        )
        .context("record reopened isolated subagent workspace start")?;
        let guarded_executor: std::sync::Arc<dyn ToolCommandExecutor> =
            std::sync::Arc::new(GuardedToolCommandExecutor {
                inner: isolated_executor,
                worktree_root: prepared.worktree_root.clone(),
                forbidden_roots: vec![prepared.parent_root.clone(), prepared.repo_root.clone()],
            });

        Ok(Self {
            state: std::sync::Arc::new(WorkspaceState {
                repo_root: prepared.repo_root,
                git_dir: prepared.git_dir,
                parent_root: prepared.parent_root,
                worktree_root: prepared.worktree_root,
                container: prepared.container,
                branch: prepared.branch,
                snapshot_commit: prepared.snapshot_commit,
                lifecycle: std::sync::atomic::AtomicU8::new(WORKSPACE_ACTIVE),
            }),
            command_executor: guarded_executor,
            workspace_trusted: workspace.workspace_trusted,
        })
    }

    pub(crate) fn command_executor(&self) -> &std::sync::Arc<dyn ToolCommandExecutor> {
        &self.command_executor
    }

    pub(crate) async fn task_workspace(
        &self,
        requested_cwd: Option<&Path>,
    ) -> Result<(PathBuf, ToolWorkspace)> {
        let parent_root = self.state.parent_root.clone();
        let repo_root = self.state.repo_root.clone();
        let worktree_root = self.state.worktree_root.clone();
        let requested_cwd = requested_cwd.map(Path::to_path_buf);
        let child_root = tokio::task::spawn_blocking(move || {
            map_task_working_directory(
                &parent_root,
                &repo_root,
                &worktree_root,
                requested_cwd.as_deref(),
            )
        })
        .await
        .context("resolve isolated subagent working directory")??;
        let workspace = ToolWorkspace::local_with_trust(&child_root, self.workspace_trusted)?;
        Ok((child_root, workspace))
    }

    pub(crate) async fn finish(&self) -> Result<String> {
        self.finish_delivery()
            .await
            .map(|delivery| delivery.summary)
    }

    pub(crate) async fn finish_delivery(&self) -> Result<WorktreeDelivery> {
        self.state
            .lifecycle
            .compare_exchange(
                WORKSPACE_ACTIVE,
                WORKSPACE_FINALIZING,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .map_err(|_| anyhow::anyhow!("subagent workspace is already being finalized"))?;
        if let Err(error) = write_manifest(
            &self.state.container,
            &self.state.repo_root,
            &self.state.parent_root,
            &self.state.worktree_root,
            &self.state.branch,
            &self.state.snapshot_commit,
            "finalizing",
            None,
            Some("Subagent work is complete; collecting branch and diff delivery details."),
        ) {
            self.state
                .lifecycle
                .store(WORKSPACE_ACTIVE, Ordering::Release);
            return Err(error);
        }
        let state = std::sync::Arc::clone(&self.state);
        let result = tokio::task::spawn_blocking(move || {
            let result = finish_worktree(&state);
            if let Err(error) = &result {
                let _ = write_manifest(
                    &state.container,
                    &state.repo_root,
                    &state.parent_root,
                    &state.worktree_root,
                    &state.branch,
                    &state.snapshot_commit,
                    "delivery_failed",
                    None,
                    Some(&format!(
                        "{error:#}; {}",
                        recovery_summary(&state.repo_root, &state.worktree_root, &state.branch)
                    )),
                );
            }
            state
                .lifecycle
                .store(WORKSPACE_FINALIZED, Ordering::Release);
            result
        })
        .await
        .context("subagent worktree delivery task failed");
        if result.is_err() {
            let _ = write_manifest(
                &self.state.container,
                &self.state.repo_root,
                &self.state.parent_root,
                &self.state.worktree_root,
                &self.state.branch,
                &self.state.snapshot_commit,
                "delivery_failed",
                None,
                Some(&format!(
                    "Delivery finalization task failed; {}",
                    recovery_summary(
                        &self.state.repo_root,
                        &self.state.worktree_root,
                        &self.state.branch
                    )
                )),
            );
            self.state
                .lifecycle
                .store(WORKSPACE_FINALIZED, Ordering::Release);
        }
        result?
    }

    pub(crate) fn failure_delivery(&self, error: &str) -> String {
        format!(
            "Workspace delivery could not be finalized: {error}\nbranch: {}\npath: {}\nsource snapshot: {}\nmanifest: {}\nRecovery: {}. Nothing was merged into the parent workspace.",
            self.state.branch,
            self.state.worktree_root.display(),
            self.state.snapshot_commit,
            self.state.container.join("manifest.json").display(),
            recovery_summary(
                &self.state.repo_root,
                &self.state.worktree_root,
                &self.state.branch
            )
        )
    }

    pub(crate) fn worktree_root(&self) -> &Path {
        &self.state.worktree_root
    }

    pub(crate) fn container_path(&self) -> &Path {
        &self.state.container
    }
}

/// Best-effort command guard for an isolated child. It rejects commands that
/// name the parent checkout or use git redirection flags, and requires the
/// working directory to stay inside the worktree. This is not an OS sandbox.
struct GuardedToolCommandExecutor {
    inner: std::sync::Arc<dyn ToolCommandExecutor>,
    worktree_root: PathBuf,
    forbidden_roots: Vec<PathBuf>,
}

impl GuardedToolCommandExecutor {
    fn check_request(&self, command: &str, working_directory: &ToolPath) -> Result<()> {
        let cwd = Path::new(working_directory.as_str());
        if cwd
            .components()
            .any(|component| matches!(component, Component::ParentDir))
        {
            bail!("subagent command working directory contains `..`");
        }
        if !cwd.starts_with(&self.worktree_root) {
            bail!(
                "subagent command working directory {} is outside the isolated worktree",
                cwd.display()
            );
        }
        let command = command.replace('\\', "/");
        for root in &self.forbidden_roots {
            let root = root.to_string_lossy().replace('\\', "/");
            if !root.is_empty() && command.contains(&root) {
                bail!(
                    "subagent command references the parent checkout at {root}; paths outside the isolated worktree are outside this assignment"
                );
            }
        }
        if command.contains("git")
            && [
                "-C",
                "--git-dir",
                "--work-tree",
                "GIT_DIR",
                "GIT_WORK_TREE",
                "--git-common-dir",
            ]
            .iter()
            .any(|flag| command.contains(flag))
        {
            bail!(
                "subagent git redirection cannot be verified inside the isolated worktree; Git operations are scoped to that worktree"
            );
        }
        Ok(())
    }
}

impl ToolCommandExecutor for GuardedToolCommandExecutor {
    fn set_strip_sensitive_env(&self, strip: bool) {
        self.inner.set_strip_sensitive_env(strip);
    }

    fn confinement(&self) -> CommandConfinement {
        self.inner.confinement()
    }

    fn sandbox_refusal(&self) -> Option<&str> {
        self.inner.sandbox_refusal()
    }

    fn take_sandbox_notice(&self) -> Option<String> {
        self.inner.take_sandbox_notice()
    }

    fn awaits_sandbox(&self) -> bool {
        self.inner.awaits_sandbox()
    }

    fn isolated_for(
        &self,
        local_root: &Path,
        git_checkout: &Path,
    ) -> Result<std::sync::Arc<dyn ToolCommandExecutor>> {
        self.inner.isolated_for(local_root, git_checkout)
    }

    fn for_workflow_step(
        &self,
        root: &Path,
        mode: crate::runtime::SandboxMode,
    ) -> Result<std::sync::Arc<dyn ToolCommandExecutor>> {
        self.inner.for_workflow_step(root, mode)
    }

    fn working_directory<'a>(&'a self, local_path: &'a Path) -> ToolCommandFuture<'a, ToolPath> {
        self.inner.working_directory(local_path)
    }

    fn execute<'a>(
        &'a self,
        request: ToolCommandRequest,
    ) -> ToolCommandFuture<'a, ToolCommandOutput> {
        let validation = self.check_request(&request.command, &request.working_directory);
        let build = is_build_command(&request.command);
        Box::pin(async move {
            validation?;
            let _permit = if build {
                Some(
                    child_build_semaphore()
                        .acquire()
                        .await
                        .map_err(|_| anyhow::anyhow!("child build semaphore closed"))?,
                )
            } else {
                None
            };
            self.inner.execute(request).await
        })
    }

    fn execute_combined<'a>(
        &'a self,
        request: ToolCommandRequest,
    ) -> ToolCommandFuture<'a, (Vec<u8>, Option<i32>)> {
        let validation = self.check_request(&request.command, &request.working_directory);
        let build = is_build_command(&request.command);
        Box::pin(async move {
            validation?;
            let _permit = if build {
                Some(
                    child_build_semaphore()
                        .acquire()
                        .await
                        .map_err(|_| anyhow::anyhow!("child build semaphore closed"))?,
                )
            } else {
                None
            };
            self.inner.execute_combined(request).await
        })
    }

    fn execute_combined_stream<'a>(
        &'a self,
        request: ToolCommandRequest,
        on_output: &'a mut ToolCommandOutputCallback<'a>,
    ) -> ToolCommandFuture<'a, Option<i32>> {
        let validation = self.check_request(&request.command, &request.working_directory);
        let build = is_build_command(&request.command);
        Box::pin(async move {
            validation?;
            let _permit = if build {
                Some(
                    child_build_semaphore()
                        .acquire()
                        .await
                        .map_err(|_| anyhow::anyhow!("child build semaphore closed"))?,
                )
            } else {
                None
            };
            self.inner.execute_combined_stream(request, on_output).await
        })
    }

    fn start_session<'a>(
        &'a self,
        request: ToolCommandSessionStart,
    ) -> ToolCommandFuture<'a, ToolCommandSessionSnapshot> {
        let validation = self.check_request(&request.command, &request.working_directory);
        let build = is_build_command(&request.command);
        Box::pin(async move {
            validation?;
            let _permit = if build {
                Some(
                    child_build_semaphore()
                        .acquire()
                        .await
                        .map_err(|_| anyhow::anyhow!("child build semaphore closed"))?,
                )
            } else {
                None
            };
            self.inner.start_session(request).await
        })
    }

    fn start_session_with_desktop<'a>(
        &'a self,
        request: ToolCommandSessionStart,
        desktop: Option<(&'a DesktopLaunch, &'a CancellationToken)>,
    ) -> ToolCommandFuture<'a, ToolCommandSessionSnapshot> {
        let validation = self.check_request(&request.command, &request.working_directory);
        let build = is_build_command(&request.command);
        Box::pin(async move {
            validation?;
            let _permit = if build {
                Some(
                    child_build_semaphore()
                        .acquire()
                        .await
                        .map_err(|_| anyhow::anyhow!("child build semaphore closed"))?,
                )
            } else {
                None
            };
            self.inner
                .start_session_with_desktop(request, desktop)
                .await
        })
    }

    fn session_available(&self, id: &str) -> bool {
        self.inner.session_available(id)
    }

    fn read_session<'a>(
        &'a self,
        id: &'a str,
        wait: Duration,
    ) -> ToolCommandFuture<'a, ToolCommandSessionSnapshot> {
        self.inner.read_session(id, wait)
    }

    fn write_session<'a>(
        &'a self,
        id: &'a str,
        input: Vec<u8>,
    ) -> ToolCommandFuture<'a, ToolCommandSessionSnapshot> {
        self.inner.write_session(id, input)
    }

    fn terminate_session<'a>(
        &'a self,
        id: &'a str,
    ) -> ToolCommandFuture<'a, ToolCommandSessionSnapshot> {
        self.inner.terminate_session(id)
    }

    fn mark_session_backgrounded(&self, id: &str) {
        self.inner.mark_session_backgrounded(id);
    }

    fn discard_foreground_session(&self, id: &str) {
        self.inner.discard_foreground_session(id);
    }

    fn background_processes(&self) -> Vec<crate::protocol::BackgroundProcessSnapshot> {
        self.inner.background_processes()
    }

    fn stop_background_session(&self, id: &str) -> Result<bool> {
        self.inner.stop_background_session(id)
    }

    fn watch_session_completion<'a>(
        &'a self,
        id: &'a str,
        completion: ToolCommandCompletion,
    ) -> ToolCommandFuture<'a, bool> {
        self.inner.watch_session_completion(id, completion)
    }

    fn reset_sessions(&self) {
        self.inner.reset_sessions();
    }

    fn settle_sessions(&self) -> ToolCommandFuture<'_, ()> {
        self.inner.settle_sessions()
    }

    fn set_sandbox_mode(&self, mode: crate::runtime::SandboxMode) -> bool {
        self.inner.set_sandbox_mode(mode)
    }
}

struct PreparedWorktree {
    repo_root: PathBuf,
    git_dir: PathBuf,
    parent_root: PathBuf,
    worktree_root: PathBuf,
    container: PathBuf,
    branch: String,
    snapshot_commit: String,
}

pub(crate) fn repository_root(directory: &Path) -> Result<PathBuf> {
    let root = git_text(directory, ["rev-parse", "--show-toplevel"])
        .with_context(|| format!("find Git repository for {}", directory.display()))?;
    canonical_path(Path::new(root.trim())).context("resolve Git repository root")
}

/// Whether `directory` lies inside a Git repository with at least one commit,
/// which is the precondition for creating an isolated subagent worktree.
pub(crate) fn supports_worktree_isolation(directory: &Path) -> bool {
    let Ok(directory) = canonical_path(directory) else {
        return false;
    };
    let Ok(repo_root) = repository_root(&directory) else {
        return false;
    };
    directory.starts_with(&repo_root)
        && git_text(&repo_root, ["rev-parse", "--verify", "HEAD^{commit}"]).is_ok()
}

fn create_worktree_snapshot(parent_root: &Path, managed_root: &Path) -> Result<PreparedWorktree> {
    let parent_root = canonical_path(parent_root)
        .with_context(|| format!("resolve parent tool directory {}", parent_root.display()))?;
    let repo_root = repository_root(&parent_root)?;
    if !parent_root.starts_with(&repo_root) {
        bail!("configured tool directory is outside its Git repository");
    }
    let git_dir = PathBuf::from(
        git_text(&repo_root, ["rev-parse", "--absolute-git-dir"])
            .context("locate the parent checkout's Git directory")?
            .trim(),
    );
    let head = git_text(&repo_root, ["rev-parse", "--verify", "HEAD^{commit}"])
        .context("subagent isolation requires a Git repository with an existing commit")?
        .trim()
        .to_owned();
    let parent_relative = parent_root
        .strip_prefix(&repo_root)
        .context("configured tool directory is outside Git root")?;
    let scope_path = snapshot_scope_pathspec(parent_relative)?;

    create_worktree_snapshot_with_scope(
        parent_root,
        repo_root,
        git_dir,
        head,
        managed_root,
        scope_path,
    )
}

/// Build the Git pathspec that limits the snapshot to the agent's tool
/// directory, given that directory relative to the repository root.
fn snapshot_scope_pathspec(parent_relative: &Path) -> Result<String> {
    use std::path::Component;
    if parent_relative.as_os_str().is_empty() {
        return Ok(".".to_owned());
    }
    let mut components = Vec::new();
    for component in parent_relative.components() {
        let Component::Normal(name) = component else {
            bail!(
                "tool directory {} is not a plain path below its Git root",
                parent_relative.display()
            );
        };
        components.push(
            name.to_str()
                .context("non-UTF-8 tool directories cannot be snapshotted safely")?,
        );
    }
    // Preserve arbitrary folder names literally rather than interpreting
    // glob or pathspec-magic characters as Git selection syntax. Pathspecs
    // separate directories with `/` on every platform: under `literal` magic
    // Git for Windows keeps `\` as part of the name, so a native Windows
    // relative path would silently match nothing.
    Ok(format!(":(top,literal){}", components.join("/")))
}

fn repository_workspace_root(managed_root: &Path, repo_root: &Path) -> PathBuf {
    let mut hasher = DefaultHasher::new();
    repo_root.hash(&mut hasher);
    managed_root.join(format!("{:016x}", hasher.finish()))
}

fn create_worktree_snapshot_with_scope(
    parent_root: PathBuf,
    repo_root: PathBuf,
    git_dir: PathBuf,
    head: String,
    managed_root: &Path,
    scope_path: String,
) -> Result<PreparedWorktree> {
    let managed_root = prepare_managed_root(managed_root, &repo_root)?;
    let repository_workspace_root = repository_workspace_root(&managed_root, &repo_root);
    fs::create_dir_all(&repository_workspace_root).with_context(|| {
        format!(
            "create managed subagent directory {}",
            repository_workspace_root.display()
        )
    })?;
    secure_directory(&repository_workspace_root)?;

    let id = next_workspace_id();
    let container = repository_workspace_root.join(&id);
    fs::create_dir(&container)
        .with_context(|| format!("create subagent workspace {}", container.display()))?;
    if let Err(error) = secure_directory(&container) {
        let _ = fs::remove_dir_all(&container);
        return Err(error).context("secure managed subagent workspace directory");
    }
    let worktree_root = container.join("worktree");
    let branch = format!("vanora/subagent/{id}");
    if let Err(error) = write_manifest(
        &container,
        &repo_root,
        &parent_root,
        &worktree_root,
        &branch,
        &head,
        "preparing",
        None,
        Some("Isolated source snapshot is being assembled."),
    ) {
        let _ = fs::remove_dir_all(&container);
        return Err(error).context("record subagent workspace before snapshot creation");
    }
    let alternate_index = container.join("snapshot.index");
    let snapshot_result = create_dirty_snapshot(&repo_root, &head, &alternate_index, &scope_path);
    let _ = fs::remove_file(&alternate_index);
    let _ = fs::remove_file(with_lock_suffix(&alternate_index));
    let snapshot_commit = match snapshot_result {
        Ok(commit) => commit,
        Err(error) => {
            let _ = write_manifest(
                &container,
                &repo_root,
                &parent_root,
                &worktree_root,
                &branch,
                &head,
                "setup_failed",
                None,
                Some(&format!("{error:#}")),
            );
            let _ = fs::remove_dir_all(&container);
            return Err(error);
        }
    };
    if let Err(error) = write_manifest(
        &container,
        &repo_root,
        &parent_root,
        &worktree_root,
        &branch,
        &snapshot_commit,
        "preparing",
        None,
        Some(
            "Parent changes in the configured workspace scope were snapshotted. Known private paths are filtered from the current working-tree snapshot; Git history remains reachable.",
        ),
    ) {
        let _ = fs::remove_dir_all(&container);
        return Err(error).context("record source snapshot before creating worktree");
    }
    // The branch in the parent repository receives the subagent's commits
    // when it finishes; the worktree is a clone of it.
    if let Err(error) = git_output(
        &repo_root,
        ["branch", branch.as_str(), snapshot_commit.as_str()],
    ) {
        let _ = fs::remove_dir_all(&container);
        return Err(error).context("create the subagent's branch");
    }
    if let Err(error) = create_child_checkout(
        &repo_root,
        &git_dir,
        &worktree_root,
        &container.join(DELIVERY_INDEX),
        &branch,
        &snapshot_commit,
    ) {
        if let Err(cleanup_error) =
            cleanup_worktree(&repo_root, &worktree_root, &container, &branch)
        {
            let _ = write_manifest(
                &container,
                &repo_root,
                &parent_root,
                &worktree_root,
                &branch,
                &snapshot_commit,
                "setup_failed",
                None,
                Some(&format!("{error:#}; cleanup failed: {cleanup_error:#}")),
            );
        }
        return Err(error).context("create isolated Git checkout for subagent");
    }
    if let Err(error) = secure_directory(&worktree_root) {
        if let Err(cleanup_error) =
            cleanup_worktree(&repo_root, &worktree_root, &container, &branch)
        {
            let _ = write_manifest(
                &container,
                &repo_root,
                &parent_root,
                &worktree_root,
                &branch,
                &snapshot_commit,
                "setup_failed",
                None,
                Some(&format!("{error:#}; cleanup failed: {cleanup_error:#}")),
            );
            return Err(error).context(format!(
                "restrict permissions; retained failed worktree at {}",
                worktree_root.display()
            ));
        }
        return Err(error).context("restrict permissions on isolated Git worktree");
    }
    if let Err(error) = copy_included_files(&repo_root, &worktree_root) {
        return Err(abandon_failed_setup(
            &repo_root,
            &parent_root,
            &worktree_root,
            &container,
            &branch,
            &snapshot_commit,
            error,
        ))
        .context("copy .worktreeinclude files into the isolated worktree");
    }
    if let Err(error) = copy_submodule_contents(&repo_root, &worktree_root) {
        return Err(abandon_failed_setup(
            &repo_root,
            &parent_root,
            &worktree_root,
            &container,
            &branch,
            &snapshot_commit,
            error,
        ))
        .context("copy Git submodule contents into the isolated worktree");
    }
    if let Err(error) = write_manifest(
        &container,
        &repo_root,
        &parent_root,
        &worktree_root,
        &branch,
        &snapshot_commit,
        "ready",
        None,
        None,
    ) {
        if let Err(cleanup_error) =
            cleanup_worktree(&repo_root, &worktree_root, &container, &branch)
        {
            let _ = write_manifest(
                &container,
                &repo_root,
                &parent_root,
                &worktree_root,
                &branch,
                &snapshot_commit,
                "setup_failed",
                None,
                Some(&format!("{error:#}; cleanup failed: {cleanup_error:#}")),
            );
            return Err(error).context(format!(
                "record worktree state; retained at {}",
                worktree_root.display()
            ));
        }
        return Err(error).context("record isolated subagent worktree state");
    }

    Ok(PreparedWorktree {
        repo_root,
        git_dir,
        parent_root,
        worktree_root,
        container,
        branch,
        snapshot_commit,
    })
}

fn create_dirty_snapshot(
    repo_root: &Path,
    head: &str,
    alternate_index: &Path,
    scope_path: &str,
) -> Result<String> {
    git_output_with_index(repo_root, alternate_index, ["read-tree", head])?;
    // Remove sensitive paths from the snapshot base as well as from local
    // modifications. This keeps tracked runtime/credential artifacts out of
    // the child worktree without filtering ordinary project source files.
    let tracked = git_output(repo_root, ["ls-files", "-z"])?;
    let private_paths = tracked
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty() && is_private_snapshot_path(path))
        .map(|path| String::from_utf8(path.to_vec()))
        .collect::<std::result::Result<Vec<_>, _>>()
        .context("private tracked paths with non-UTF-8 names are unsupported")?;
    for path in private_paths {
        let literal_path = format!(":(literal){path}");
        git_output_with_index_args(
            repo_root,
            alternate_index,
            &[
                "rm",
                "--cached",
                "-r",
                "-f",
                "--ignore-unmatch",
                "--",
                &literal_path,
            ],
        )
        .with_context(|| format!("exclude private tracked path {path:?} from child snapshot"))?;
    }
    // Parent modifications and eligible untracked files are scoped to the
    // configured tool workspace. Excludes are explicit Git pathspecs so they
    // override nested workspace scopes.
    let mut tracked_args = vec!["add", "-u", "--", scope_path];
    tracked_args.extend(SNAPSHOT_EXCLUDES.iter().copied());
    git_output_with_index_args(repo_root, alternate_index, &tracked_args)
        .context("snapshot tracked parent changes")?;
    let mut add_args = vec!["add", "-A", "--", scope_path];
    add_args.extend(SNAPSHOT_EXCLUDES.iter().copied());
    git_output_with_index_args(repo_root, alternate_index, &add_args)
        .context("snapshot non-ignored untracked project files")?;
    // Git ends the printed object name with a newline, and `commit-tree`
    // rejects an object name that still carries it.
    let tree = git_text_with_index(repo_root, alternate_index, ["write-tree"])?;
    Ok(git_text_with_index(
        repo_root,
        alternate_index,
        [
            "commit-tree",
            tree.trim(),
            "-p",
            head,
            "-m",
            "Vanora isolated subagent source snapshot",
        ],
    )?
    .trim()
    .to_owned())
}

/// Clone `branch` into a repository of its own at `worktree_root`, then write
/// its files with the parent's Git and index them in `index` for delivery.
///
/// A sandbox that lets the subagent see only its worktree hides the parent's
/// Git directory, so a linked worktree's Git could not run there. The clone
/// keeps its Git directory inside the worktree, where the sandboxes keep it
/// read-only. Delivery still runs Git with that repository only to fetch
/// from it, because a subagent whose commands run without a sandbox can
/// change it.
fn create_child_checkout(
    repo_root: &Path,
    git_dir: &Path,
    worktree_root: &Path,
    index: &Path,
    branch: &str,
    snapshot_commit: &str,
) -> Result<()> {
    let checkout_config = checkout_config(repo_root)?;
    // `--no-local` copies only what the branch reaches, through
    // `upload-pack`: no hard links into the parent's object files, and none
    // of its other refs, configuration or hooks.
    let mut clone = Command::new("git");
    clone.args([
        "clone",
        "--quiet",
        "--no-local",
        "--no-tags",
        "--single-branch",
        "--no-checkout",
        "--branch",
        branch,
    ]);
    for (key, value) in &checkout_config {
        clone.arg("--config").arg(format!("{key}={value}"));
    }
    clone.arg("--").arg(repo_root).arg(worktree_root);
    let output = clone
        .output()
        .with_context(|| format!("run Git clone into {}", worktree_root.display()))?;
    if !output.status.success() {
        bail!(
            "Git could not clone the subagent's branch into {}: {}",
            worktree_root.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    // The subagent's repository names no other repository.
    git_output(worktree_root, ["remote", "remove", "origin"])
        .context("detach the subagent's clone from the parent repository")?;
    // The parent's Git writes the files, with the parent's filters and line
    // endings, so that delivery compares like with like. The index it
    // writes keeps the files' stat data for delivery.
    worktree_git_output(
        git_dir,
        worktree_root,
        index,
        &["read-tree", "--reset", "-u", snapshot_commit],
    )
    .context("write the subagent's worktree")?;
    git_output(
        worktree_root,
        ["-c", "core.fsmonitor=false", "reset", "--quiet"],
    )
    .context("index the subagent's worktree for its own Git")?;
    Ok(())
}

/// The parent repository's effective values of [`CHECKOUT_CONFIG_PATTERN`],
/// for the subagent's clone. A sandboxed Git may not see the user's global
/// configuration, so the clone records them itself.
fn checkout_config(repo_root: &Path) -> Result<Vec<(String, String)>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["config", "--null", "--get-regexp", CHECKOUT_CONFIG_PATTERN])
        .output()
        .with_context(|| format!("run Git in {}", repo_root.display()))?;
    // `--get-regexp` exits with 1 when nothing matches.
    let nothing_set = output.status.code() == Some(1) && output.stdout.is_empty();
    if !(output.status.success() || nothing_set) {
        bail!(
            "Git could not read the checkout settings of {}: {}",
            repo_root.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let mut values = std::collections::BTreeMap::new();
    for entry in output.stdout.split(|byte| *byte == 0) {
        if entry.is_empty() {
            continue;
        }
        let entry = std::str::from_utf8(entry).context("Git returned a non-UTF-8 setting")?;
        // A setting without `=` is a true boolean. The last one wins.
        let (key, value) = entry.split_once('\n').unwrap_or((entry, "true"));
        values.insert(key.to_owned(), value.to_owned());
    }
    Ok(values.into_iter().collect())
}

/// Git over the subagent's worktree, with the parent's Git directory and an
/// index the subagent cannot see. Git never reads the worktree's own `.git`
/// this way, whatever the subagent put there.
fn worktree_git(git_dir: &Path, worktree_root: &Path, index: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(worktree_root)
        .arg("--git-dir")
        .arg(git_dir)
        .arg("--work-tree")
        .arg(worktree_root)
        .args(WORKTREE_GIT_CONFIG)
        .env("GIT_INDEX_FILE", index);
    command
}

fn worktree_git_output(
    git_dir: &Path,
    worktree_root: &Path,
    index: &Path,
    args: &[&str],
) -> Result<Vec<u8>> {
    let output = worktree_git(git_dir, worktree_root, index)
        .args(args)
        .output()
        .with_context(|| format!("run Git over {}", worktree_root.display()))?;
    if !output.status.success() {
        bail!(
            "Git command failed over {}: {}",
            worktree_root.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(output.stdout)
}

fn is_private_snapshot_path(path: &[u8]) -> bool {
    let path = String::from_utf8_lossy(path);
    let components = path.split('/').collect::<Vec<_>>();
    let vanora_private = components.windows(2).any(|pair| {
        pair[0] == ".vanora"
            && (matches!(
                pair[1],
                "sessions"
                    | "logs"
                    | "tokens"
                    | "subagents"
                    | "subagent-worktrees"
                    | "mcp.json"
                    | "models.json"
                    | "models-store.json"
            ) || pair[1].starts_with("grants.sqlite")
                || pair[1].starts_with("durable.sqlite")
                || pair[1].contains("token"))
    });
    if vanora_private {
        return true;
    }
    components.iter().any(|part| {
        *part == ".env"
            || part.starts_with(".env.")
            || *part == ".ssh"
            || matches!(*part, "auth.json" | "credentials.json" | "tokens.json")
            || part.ends_with(".pem")
            || part.ends_with(".key")
    })
}

fn submodule_paths(repo_root: &Path) -> Result<Vec<PathBuf>> {
    let entries = git_output(repo_root, ["ls-files", "--stage", "-z"])?;
    Ok(submodule_paths_from_index(&entries))
}

fn submodule_paths_from_index(entries: &[u8]) -> Vec<PathBuf> {
    entries
        .split(|byte| *byte == 0)
        .filter_map(|entry| {
            let entry = std::str::from_utf8(entry).ok()?;
            let (metadata, path) = entry.split_once('\t')?;
            metadata.starts_with("160000 ").then(|| PathBuf::from(path))
        })
        .collect()
}

/// Copy the working trees of initialized submodules into the child checkout as
/// plain files. The gitlink itself stays in Git; removing `.git` means the
/// child does not get a nested repository, its hooks, or its configuration.
fn copy_submodule_contents(repo_root: &Path, worktree_root: &Path) -> Result<()> {
    for relative in submodule_paths(repo_root)? {
        let source = repo_root.join(&relative);
        if !source.is_dir() {
            continue;
        }
        copy_submodule_directory(&source, &worktree_root.join(&relative))?;
    }
    Ok(())
}

fn copy_submodule_directory(from: &Path, to: &Path) -> Result<()> {
    fs::create_dir_all(to)
        .with_context(|| format!("create copied submodule directory {}", to.display()))?;
    for entry in fs::read_dir(from)
        .with_context(|| format!("read submodule directory {}", from.display()))?
    {
        let entry = entry?;
        let name = entry.file_name();
        if name == ".git" {
            continue;
        }
        let file_type = entry.file_type()?;
        let target = to.join(&name);
        if file_type.is_dir() {
            copy_submodule_directory(&entry.path(), &target)?;
        } else if file_type.is_file() {
            fs::copy(entry.path(), &target).with_context(|| {
                format!(
                    "copy submodule file {} to {}",
                    entry.path().display(),
                    target.display()
                )
            })?;
        }
    }
    Ok(())
}

fn prepare_managed_root(managed_root: &Path, repo_root: &Path) -> Result<PathBuf> {
    let managed_root = normalize_absolute_path(managed_root)?;
    let mut existing = managed_root.as_path();
    let mut suffix = Vec::new();
    while !existing.exists() {
        let name = existing
            .file_name()
            .context("managed subagent path has no existing ancestor")?;
        suffix.push(name.to_os_string());
        existing = existing
            .parent()
            .context("managed subagent path has no existing ancestor")?;
    }
    let mut candidate = canonical_path(existing)
        .with_context(|| format!("resolve managed path ancestor {}", existing.display()))?;
    for component in suffix.into_iter().rev() {
        candidate.push(component);
    }
    let temp_root = canonical_path(&std::env::temp_dir()).unwrap_or_else(|_| std::env::temp_dir());
    if candidate.starts_with(&temp_root) || repo_root.starts_with(&temp_root) {
        bail!("subagent isolation refuses temporary-directory paths");
    }
    if candidate.starts_with(repo_root) {
        bail!(
            "Vanora-managed subagent directory {} is inside project Git root {}",
            candidate.display(),
            repo_root.display()
        );
    }
    fs::create_dir_all(&candidate).with_context(|| {
        format!(
            "create Vanora-managed subagent directory {}",
            candidate.display()
        )
    })?;
    let managed_root = canonical_path(&candidate)
        .with_context(|| format!("resolve managed directory {}", candidate.display()))?;
    if managed_root.starts_with(&temp_root) {
        bail!("subagent isolation refuses temporary-directory paths");
    }
    secure_directory(&managed_root)?;
    let repo_workspace_root = repository_workspace_root(&managed_root, repo_root);
    if repo_workspace_root.is_dir() {
        prune_managed_worktrees(
            &repo_workspace_root,
            repo_root,
            MAX_RETAINED_WORKTREES.saturating_sub(1),
        )?;
    }
    Ok(managed_root)
}

/// Resolve `path` like [`fs::canonicalize`], but on Windows without the `\\?\`
/// verbatim prefix whenever the plain form names the same file.
///
/// These paths are handed to Git, and Git for Windows rejects verbatim paths
/// (creating `<index>.lock` under one fails with "Invalid argument"). They are
/// also compared with `starts_with`, which treats `\\?\C:\` and `C:\` as
/// different prefixes, so every path compared here must come from this one
/// function.
fn canonical_path(path: &Path) -> std::io::Result<PathBuf> {
    dunce::canonicalize(path)
}

fn prune_managed_worktrees(
    repository_workspace_root: &Path,
    repo_root: &Path,
    max_worktrees: usize,
) -> Result<()> {
    let mut entries = fs::read_dir(repository_workspace_root)
        .with_context(|| {
            format!(
                "list managed subagent workspaces {}",
                repository_workspace_root.display()
            )
        })?
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter_map(|entry| {
            let container = entry.path();
            if container.join(PRUNED_MARKER).exists() {
                return None;
            }
            let manifest = container.join("manifest.json");
            let value = fs::read(&manifest)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())?;
            let status = value.get("status")?.as_str()?;
            if !matches!(
                status,
                "completed" | "failed" | "cancelled" | "interrupted" | "setup_failed"
            ) {
                return None;
            }
            let worktree = PathBuf::from(value.get("worktree")?.as_str()?);
            if !worktree.starts_with(&container) || fs::symlink_metadata(&worktree).is_err() {
                return None;
            }
            let updated = value
                .get("updatedAtMs")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            Some((updated, container, worktree))
        })
        .collect::<Vec<_>>();
    if entries.len() <= max_worktrees {
        return Ok(());
    }
    entries.sort_by_key(|(updated, _, _)| *updated);
    let mut remaining = entries.len();
    for (_, container, worktree) in entries {
        if remaining <= max_worktrees {
            break;
        }
        let removed = git_output(
            repo_root,
            [
                "worktree",
                "remove",
                "--force",
                worktree.to_string_lossy().as_ref(),
            ],
        )
        .is_ok();
        if !removed {
            let _ = fs::remove_dir_all(&worktree);
        }
        let _ = fs::write(container.join(PRUNED_MARKER), b"");
        remaining = remaining.saturating_sub(1);
    }
    Ok(())
}

fn normalize_absolute_path(path: &Path) -> Result<PathBuf> {
    use std::path::Component;
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if normalized.file_name().is_some() {
                    normalized.pop();
                }
            }
            Component::Normal(name) => normalized.push(name),
        }
    }
    Ok(normalized)
}

fn map_task_working_directory(
    parent_root: &Path,
    repo_root: &Path,
    worktree_root: &Path,
    requested_cwd: Option<&Path>,
) -> Result<PathBuf> {
    let candidate = match requested_cwd {
        None => parent_root.to_path_buf(),
        Some(path) if path.is_absolute() => path.to_path_buf(),
        Some(path) => parent_root.join(path),
    };
    let relative = match canonical_path(&candidate) {
        Ok(source_child_root) => {
            if !source_child_root.starts_with(parent_root) {
                bail!(
                    "subagent cwd {} escapes configured tool directory {}",
                    source_child_root.display(),
                    parent_root.display()
                );
            }
            source_child_root
                .strip_prefix(repo_root)
                .context("subagent cwd is outside the Git repository root")?
                .to_path_buf()
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // A previous task in a chain may have created this directory in
            // the shared isolated worktree even though it does not exist in
            // the parent checkout. Without canonicalization, drop a verbatim
            // prefix here so it compares like the canonical parent root.
            let candidate = normalize_absolute_path(dunce::simplified(&candidate))?;
            if !candidate.starts_with(parent_root) {
                bail!(
                    "subagent cwd {} escapes configured tool directory {}",
                    candidate.display(),
                    parent_root.display()
                );
            }
            candidate
                .strip_prefix(repo_root)
                .context("subagent cwd is outside the Git repository root")?
                .to_path_buf()
        }
        Err(error) => {
            return Err(error)
                .with_context(|| format!("resolve subagent cwd {}", candidate.display()));
        }
    };
    let target = worktree_root.join(relative);
    if !target.starts_with(worktree_root) {
        bail!("mapped subagent cwd escapes isolated Git worktree");
    }
    if !target.is_dir() {
        if !candidate.exists() {
            bail!(
                "subagent cwd {} does not exist in the parent workspace or shared chain worktree",
                candidate.display()
            );
        }
        let source_child_root = canonical_path(&candidate)
            .with_context(|| format!("resolve subagent cwd {}", candidate.display()))?;
        let source_has_entries = fs::read_dir(&source_child_root)
            .with_context(|| {
                format!(
                    "inspect requested subagent cwd {}",
                    source_child_root.display()
                )
            })?
            .next()
            .is_some();
        if source_has_entries {
            bail!(
                "subagent cwd {} has no materialized directory in its isolated snapshot; it may contain only ignored or private files, so the task was not started",
                source_child_root.display()
            );
        }
    }
    fs::create_dir_all(&target)
        .with_context(|| format!("create isolated subagent cwd {}", target.display()))?;
    let target = canonical_path(&target)
        .with_context(|| format!("resolve isolated subagent cwd {}", target.display()))?;
    if !target.starts_with(worktree_root) {
        bail!(
            "isolated subagent cwd resolves through a symlink outside the Git worktree: {}",
            target.display()
        );
    }
    Ok(target)
}

/// Deliver the subagent's work: its commits onto its branch in the parent
/// repository, and a summary and patch of its worktree against the source
/// snapshot.
///
/// The subagent could write anything in its worktree, including Git
/// metadata, so Git runs over the worktree only with the parent's Git
/// directory ([`worktree_git`]), and in the subagent's repository only to
/// fetch from it ([`import_child_commits`]).
const WORKTREE_INCLUDE_FILE: &str = ".worktreeinclude";

fn is_excluded_include_name(name: &std::ffi::OsStr) -> bool {
    let lower = name.to_string_lossy().to_ascii_lowercase();
    lower == ".git" || lower == ".vanora" || lower == ".env" || lower.starts_with(".env.")
}

/// Copy ignored files listed in the repository's `.worktreeinclude` into the
/// isolated worktree. Ignored files are not part of the source snapshot, so
/// this is the only way a lane can get test fixtures or local configuration.
///
/// Symlinks and sensitive repository directories (`.git`, `.env*`, `.vanora`)
/// are always skipped without following links.
fn copy_included_files(repo_root: &Path, worktree_root: &Path) -> Result<()> {
    let include_path = repo_root.join(WORKTREE_INCLUDE_FILE);
    let source = match fs::read_to_string(&include_path) {
        Ok(source) => source,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("read worktree include list {}", include_path.display()));
        }
    };
    for line in source.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let relative = Path::new(line);
        if relative.is_absolute()
            || relative.components().any(|component| {
                matches!(
                    component,
                    Component::ParentDir | Component::RootDir | Component::Prefix(_)
                )
            })
        {
            bail!("{WORKTREE_INCLUDE_FILE} entry {line:?} must stay inside the repository");
        }
        if relative.components().any(|component| match component {
            Component::Normal(name) => is_excluded_include_name(name),
            _ => false,
        }) {
            continue;
        }
        // Inspect every path prefix with `symlink_metadata` so an intermediate
        // symlink cannot redirect the copy outside the repository.
        let mut cursor = repo_root.to_path_buf();
        let mut final_meta = None;
        let mut skip = false;
        for component in relative.components() {
            let Component::Normal(name) = component else {
                continue;
            };
            cursor.push(name);
            match fs::symlink_metadata(&cursor) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    skip = true;
                    break;
                }
                Ok(meta) => {
                    final_meta = Some(meta);
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    skip = true;
                    break;
                }
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("inspect included path {}", cursor.display()));
                }
            }
        }
        if skip {
            continue;
        }
        let Some(meta) = final_meta else {
            continue;
        };
        let from = repo_root.join(relative);
        let to = worktree_root.join(relative);
        if fs::symlink_metadata(&to).is_ok() {
            continue;
        }
        if meta.file_type().is_dir() {
            copy_directory(&from, &to)?;
        } else if meta.file_type().is_file() {
            if let Some(parent) = to.parent() {
                fs::create_dir_all(parent).with_context(|| {
                    format!("create included file directory {}", parent.display())
                })?;
            }
            fs::copy(&from, &to).with_context(|| {
                format!("copy included file {} to {}", from.display(), to.display())
            })?;
        }
    }
    Ok(())
}

fn copy_directory(from: &Path, to: &Path) -> Result<()> {
    fs::create_dir_all(to)
        .with_context(|| format!("create included directory {}", to.display()))?;
    for entry in
        fs::read_dir(from).with_context(|| format!("read included directory {}", from.display()))?
    {
        let entry = entry?;
        let name = entry.file_name();
        if is_excluded_include_name(&name) {
            continue;
        }
        let entry_path = entry.path();
        let meta = fs::symlink_metadata(&entry_path)
            .with_context(|| format!("inspect included entry {}", entry_path.display()))?;
        if meta.file_type().is_symlink() {
            continue;
        }
        let target = to.join(&name);
        if meta.file_type().is_dir() {
            copy_directory(&entry_path, &target)?;
        } else if meta.file_type().is_file() {
            fs::copy(&entry_path, &target).with_context(|| {
                format!(
                    "copy included file {} to {}",
                    entry_path.display(),
                    target.display()
                )
            })?;
        }
    }
    Ok(())
}

fn commit_identity(repo_root: &Path) -> (String, String) {
    let name = git_text(repo_root, ["config", "--get", "user.name"])
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "Vanora Subagent".to_owned());
    let email = git_text(repo_root, ["config", "--get", "user.email"])
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "subagent@vanora.local".to_owned());
    (name, email)
}

fn finish_worktree(state: &WorkspaceState) -> Result<WorktreeDelivery> {
    let WorkspaceState {
        repo_root,
        git_dir,
        parent_root,
        worktree_root,
        container,
        branch,
        snapshot_commit,
        ..
    } = state;
    // Fetch any commits the subagent made in its own clone via upload-pack
    // (safe against untrusted repository config and hooks), then index and
    // commit remaining worktree changes exclusively through the parent's
    // trusted Git directory so host Git never executes inside untrusted `.git`.
    let import_problem = import_child_commits(repo_root, worktree_root, branch)
        .err()
        .map(|error| format!("{error:#}"));
    let mut tip = branch_tip(repo_root, branch).unwrap_or_else(|| snapshot_commit.clone());
    // Remember the branch tip before any synthetic delivery commit so reopening
    // this worktree later can reset the branch back here and keep subsequent
    // child commits fast-forwardable.
    let child_tip = tip.clone();
    let index = container.join(DELIVERY_INDEX);
    index_worktree(git_dir, worktree_root, &index, snapshot_commit, &tip)
        .context("include untracked subagent outputs in delivery diff")?;
    if import_problem.is_none() {
        let diff_index_status = worktree_git(git_dir, worktree_root, &index)
            .args(["diff-index", "--cached", "--quiet", &tip])
            .status()
            .with_context(|| {
                format!(
                    "check staged subagent changes over {}",
                    worktree_root.display()
                )
            })?;
        let has_changes = match diff_index_status.code() {
            Some(0) => false,
            Some(1) => true,
            code => bail!(
                "Git diff-index failed over {} with status {code:?}",
                worktree_root.display()
            ),
        };
        if has_changes {
            let tree = String::from_utf8(
                worktree_git_output(git_dir, worktree_root, &index, &["write-tree"])
                    .context("write tree for subagent lane changes")?,
            )
            .context("Git write-tree returned a non-UTF-8 value")?;
            let (user_name, user_email) = commit_identity(repo_root);
            let name_config = format!("user.name={user_name}");
            let email_config = format!("user.email={user_email}");
            let commit = git_text(
                repo_root,
                [
                    "-c",
                    "commit.gpgsign=false",
                    "-c",
                    &name_config,
                    "-c",
                    &email_config,
                    "commit-tree",
                    tree.trim(),
                    "-p",
                    &tip,
                    "-m",
                    "Subagent changes",
                ],
            )
            .context("commit subagent lane changes")?
            .trim()
            .to_owned();
            let branch_ref = format!("refs/heads/{branch}");
            git_output(repo_root, ["update-ref", &branch_ref, &commit, &tip])
                .context("advance subagent branch ref")?;
            tip = commit;
        }
    }
    let diff = |args: &[&str]| -> Result<String> {
        let mut command = vec!["diff"];
        command.extend(DELIVERY_DIFF_OPTIONS);
        command.extend(args);
        command.push("--");
        String::from_utf8(worktree_git_output(
            git_dir,
            worktree_root,
            &index,
            &command,
        )?)
        .context("Git returned a non-UTF-8 value")
    };
    let diff_stat = diff(&["--stat", snapshot_commit])?;
    let diff_names = diff(&["--name-status", snapshot_commit])?;
    if diff_stat.trim().is_empty() {
        cleanup_worktree(repo_root, worktree_root, container, branch)?;
        return Ok(WorktreeDelivery {
            summary: format!(
                "Workspace delivery:\nstatus: no file changes; isolated worktree and branch removed\nsource snapshot: {snapshot_commit}\nNo changes were merged into the parent workspace."
            ),
            metadata: None,
        });
    }
    // What the worktree changes on top of the branch: the subagent's
    // uncommitted work.
    let uncommitted = diff(&["--name-status", &tip])?;
    let status = format!("## {branch}\n{uncommitted}");

    let patch_path = container.join("delivery.patch");
    let mut patch_diff = worktree_git(git_dir, worktree_root, &index);
    patch_diff.arg("diff").args(DELIVERY_DIFF_OPTIONS).args([
        "--binary",
        "--src-prefix=a/",
        "--dst-prefix=b/",
        snapshot_commit,
        "--",
    ]);
    let patch = write_bounded_patch(patch_diff, worktree_root, &patch_path)?;
    let mut commits = git_text(
        repo_root,
        [
            "log",
            "--oneline",
            "--no-decorate",
            "--no-show-signature",
            &format!("{snapshot_commit}..{tip}"),
        ],
    )
    .unwrap_or_else(|_| "(could not list branch commits)".to_owned());
    if let Some(problem) = &import_problem {
        if !commits.is_empty() && !commits.ends_with('\n') {
            commits.push('\n');
        }
        commits.push_str(&format!(
            "(commits in the worktree's own repository are not on the branch: {problem})"
        ));
    }
    let delivery = format!(
        "Workspace delivery:\nbranch: {branch}\npath: {}\nsource snapshot: {snapshot_commit}\nstatus:\n{}\ndiff summary:\n{}\nchanged paths:\n{}\nbranch commits:\n{}\ndiff artifact: {patch}\nNo changes were merged into the parent workspace. The branch and patch are available for review and integration. Known private paths are filtered from the current working-tree snapshot, but Git history remains reachable. This is Git worktree isolation, not an OS sandbox; bash/process can still access the parent checkout, absolute paths, and external resources.",
        worktree_root.display(),
        truncate_lines(&status, 80),
        truncate_lines(&diff_stat, 80),
        truncate_lines(&diff_names, 120),
        truncate_lines(&commits, 80),
    );
    let changed_paths = diff_names
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .take(120)
        .map(str::to_owned)
        .collect::<Vec<_>>();
    write_manifest_with_child_tip(
        container,
        repo_root,
        parent_root,
        worktree_root,
        branch,
        snapshot_commit,
        "completed",
        Some(&patch),
        import_problem.as_deref(),
        Some(&child_tip),
    )?;
    Ok(WorktreeDelivery {
        summary: delivery,
        metadata: Some(WorktreeDeliveryMetadata {
            branch: branch.clone(),
            path: worktree_root.display().to_string(),
            patch,
            source_snapshot: snapshot_commit.clone(),
            changed_paths,
        }),
    })
}

/// Fast-forward `branch` in the parent repository to the commit the
/// subagent's own repository has checked out.
///
/// Fetching runs `git upload-pack` in the subagent's repository, which Git
/// documents as safe in an untrusted repository: it ignores the
/// repository's hooks and dangerous configuration. A checkout that does not
/// descend from the branch is not fetched over it.
fn import_child_commits(repo_root: &Path, worktree_root: &Path, branch: &str) -> Result<()> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args([
            "fetch",
            "--no-tags",
            "--no-write-fetch-head",
            "--no-recurse-submodules",
            "--no-auto-gc",
            "--",
        ])
        .arg(worktree_root)
        .arg(format!("HEAD:refs/heads/{branch}"))
        .output()
        .with_context(|| format!("run Git fetch in {}", repo_root.display()))?;
    if !output.status.success() {
        bail!(
            "Git could not fetch them onto {branch}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

fn branch_tip(repo_root: &Path, branch: &str) -> Option<String> {
    let tip = git_text(
        repo_root,
        [
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}^{{commit}}"),
        ],
    )
    .ok()?;
    let tip = tip.trim();
    (!tip.is_empty()).then(|| tip.to_owned())
}

/// Bring the delivery index from the source snapshot to the branch tip and
/// stage all non-ignored working-tree changes into `index` using the parent's
/// trusted Git directory, so `write-tree` and diffs cover every modified,
/// deleted, and untracked file without ever running Git inside untrusted `.git`.
fn index_worktree(
    git_dir: &Path,
    worktree_root: &Path,
    index: &Path,
    snapshot_commit: &str,
    tip: &str,
) -> Result<()> {
    let run = |args: &[&str]| worktree_git_output(git_dir, worktree_root, index, args).map(drop);
    if !index.is_file() {
        run(&["read-tree", tip])?;
    } else if tip != snapshot_commit {
        // A two-way merge keeps the stat data of the files the commits did
        // not change, so Git rereads only the others.
        if run(&["read-tree", "-m", snapshot_commit, tip]).is_err() {
            run(&["read-tree", tip])?;
        }
    }
    run(&["add", "-A", "--", "."])
}

fn write_bounded_patch(
    mut diff: Command,
    worktree_root: &Path,
    patch_path: &Path,
) -> Result<String> {
    let mut child = diff
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("start Git delivery diff")?;
    let Some(mut stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        bail!("Git delivery diff has no stdout pipe");
    };
    let mut patch = match OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(patch_path)
    {
        Ok(patch) => patch,
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error)
                .with_context(|| format!("create delivery patch {}", patch_path.display()));
        }
    };
    let mut total = 0_u64;
    let mut buffer = [0_u8; 64 * 1024];
    let stream_result = (|| -> Result<bool> {
        loop {
            let read = stdout.read(&mut buffer).context("read Git delivery diff")?;
            if read == 0 {
                return Ok(false);
            }
            total = total.saturating_add(read as u64);
            if total > MAX_DELIVERY_PATCH_BYTES {
                return Ok(true);
            }
            patch
                .write_all(&buffer[..read])
                .context("write Git delivery diff")?;
        }
    })();
    let too_large = match stream_result {
        Ok(too_large) => too_large,
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            drop(patch);
            let _ = fs::remove_file(patch_path);
            return Err(error);
        }
    };
    if too_large {
        let _ = child.kill();
        let _ = child.wait();
        drop(patch);
        let _ = fs::remove_file(patch_path);
        return Ok(format!(
            "omitted (diff exceeds {} MiB; inspect branch at {})",
            MAX_DELIVERY_PATCH_BYTES / (1024 * 1024),
            worktree_root.display()
        ));
    }
    drop(patch);
    let status = match child.wait() {
        Ok(status) => status,
        Err(error) => {
            let _ = fs::remove_file(patch_path);
            return Err(error).context("wait for Git delivery diff");
        }
    };
    if !status.success() {
        let _ = fs::remove_file(patch_path);
        bail!("Git could not produce a delivery diff");
    }
    if total == 0 {
        let _ = fs::remove_file(patch_path);
        Ok("no patch (branch contains no tree changes)".to_owned())
    } else {
        Ok(patch_path.display().to_string())
    }
}

/// Remove the worktree, branch, and container of a subagent that will not
/// start, and return `error`, noting anything the removal left behind.
async fn discard_prepared_worktree(
    prepared: PreparedWorktree,
    error: anyhow::Error,
) -> anyhow::Error {
    let cleanup = tokio::task::spawn_blocking(move || {
        cleanup_worktree(
            &prepared.repo_root,
            &prepared.worktree_root,
            &prepared.container,
            &prepared.branch,
        )
        .map_err(|cleanup_error| {
            format!(
                "{cleanup_error:#}; {}",
                recovery_summary(
                    &prepared.repo_root,
                    &prepared.worktree_root,
                    &prepared.branch
                )
            )
        })
    })
    .await;
    match cleanup {
        Ok(Ok(())) => error,
        Ok(Err(detail)) => {
            anyhow::anyhow!("{error:#}; the isolated worktree was not removed: {detail}")
        }
        Err(join_error) => {
            anyhow::anyhow!("{error:#}; the isolated worktree cleanup task failed: {join_error}")
        }
    }
}

/// Roll back a worktree whose setup failed partway through. A `setup_failed`
/// manifest is only recorded when the cleanup itself fails, because the
/// manifest exists to make a retained worktree recoverable; a fully cleaned
/// attempt leaves nothing behind to recover.
fn abandon_failed_setup(
    repo_root: &Path,
    parent_root: &Path,
    worktree_root: &Path,
    container: &Path,
    branch: &str,
    snapshot_commit: &str,
    error: anyhow::Error,
) -> anyhow::Error {
    if let Err(cleanup_error) = cleanup_worktree(repo_root, worktree_root, container, branch) {
        let _ = write_manifest(
            container,
            repo_root,
            parent_root,
            worktree_root,
            branch,
            snapshot_commit,
            "setup_failed",
            None,
            Some(&format!("{error:#}; cleanup failed: {cleanup_error:#}")),
        );
        return error.context(format!(
            "record worktree state; retained at {}",
            worktree_root.display()
        ));
    }
    error
}

fn cleanup_worktree(
    repo_root: &Path,
    worktree_root: &Path,
    container: &Path,
    branch: &str,
) -> Result<()> {
    // The worktree is a standalone clone: removing the folder removes it.
    // `remove_dir_all` does not follow links out of it.
    if fs::symlink_metadata(worktree_root).is_ok() {
        fs::remove_dir_all(worktree_root)
            .with_context(|| format!("remove isolated worktree {}", worktree_root.display()))?;
    }
    if let Err(error) = git_output(repo_root, ["branch", "-D", branch]) {
        let branch_status = if git_branch_exists(repo_root, branch) {
            format!("branch-only recovery remains available as {branch}")
        } else {
            format!("branch {branch} is not present after the cleanup failure")
        };
        return Err(error).context(format!(
            "worktree {} was removed; {branch_status}",
            worktree_root.display()
        ));
    }
    if container.exists() {
        fs::remove_dir_all(container)
            .with_context(|| format!("remove empty subagent workspace {}", container.display()))?;
    }
    Ok(())
}

fn recovery_summary(repo_root: &Path, worktree_root: &Path, branch: &str) -> String {
    let worktree_exists = worktree_root.is_dir();
    let branch_exists = git_branch_exists(repo_root, branch);
    match (worktree_exists, branch_exists) {
        (true, true) => format!(
            "worktree and branch remain available at {} ({branch})",
            worktree_root.display()
        ),
        (true, false) => format!(
            "worktree directory remains at {}, but branch {branch} could not be found",
            worktree_root.display()
        ),
        (false, true) => format!(
            "worktree directory was removed; branch-only recovery remains available as {branch}"
        ),
        (false, false) => "neither the worktree directory nor branch remains; inspect the manifest for the failure details".to_owned(),
    }
}

fn git_branch_exists(repo_root: &Path, branch: &str) -> bool {
    let reference = format!("refs/heads/{branch}");
    matches!(
        Command::new("git")
            .arg("-C")
            .arg(repo_root)
            .args(["show-ref", "--verify", "--quiet", &reference])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status(),
        Ok(status) if status.success()
    )
}

fn reopen_worktree_snapshot(
    container: &Path,
    expected_parent_root: &Path,
) -> Result<Option<(PreparedWorktree, Option<String>)>> {
    if !container.is_dir() || container.join(PRUNED_MARKER).is_file() {
        return Ok(None);
    }
    let manifest_path = container.join("manifest.json");
    if !manifest_path.is_file() {
        return Ok(None);
    }
    let bytes = match fs::read(&manifest_path) {
        Ok(bytes) => bytes,
        Err(_) => return Ok(None),
    };
    let Ok(manifest) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return Ok(None);
    };
    let field = |key: &str| {
        manifest
            .get(key)
            .and_then(serde_json::Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .map(str::to_owned)
    };
    let (Some(repo), Some(parent), Some(worktree), Some(branch), Some(snapshot_commit)) = (
        field("repository"),
        field("parentWorkspace"),
        field("worktree"),
        field("branch"),
        field("sourceSnapshot"),
    ) else {
        return Ok(None);
    };
    let worktree_root = PathBuf::from(&worktree);
    let repo_root = PathBuf::from(&repo);
    if !worktree_root.is_dir() || !repo_root.is_dir() {
        return Ok(None);
    }
    let Ok(parent_root) = canonical_path(Path::new(&parent)) else {
        return Ok(None);
    };
    if parent_root != expected_parent_root {
        return Ok(None);
    }
    let repo_root = canonical_path(&repo_root)
        .with_context(|| format!("resolve reopened repository root {}", repo_root.display()))?;
    let worktree_root = canonical_path(&worktree_root)
        .with_context(|| format!("resolve reopened worktree {}", worktree_root.display()))?;
    let container = canonical_path(container)
        .with_context(|| format!("resolve reopened container {}", container.display()))?;
    let git_dir = PathBuf::from(
        git_text(&repo_root, ["rev-parse", "--absolute-git-dir"])
            .context("locate the parent checkout's Git directory")?
            .trim(),
    );
    let last_child_tip = field("lastChildTip");
    if let Some(child_tip) = last_child_tip.as_deref()
        && branch_tip(&repo_root, &branch).as_deref() != Some(child_tip)
    {
        let branch_ref = format!("refs/heads/{branch}");
        git_output(&repo_root, ["update-ref", &branch_ref, child_tip])
            .context("reset subagent branch ref before reopening worktree")?;
    }
    // Remove prior delivery artifacts so the resumed run's finalization builds
    // a clean delivery index and writes a fresh patch via `create_new(true)`.
    for stale_name in ["delivery.patch", DELIVERY_INDEX] {
        let stale = container.join(stale_name);
        if let Err(error) = fs::remove_file(&stale)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            return Err(error)
                .with_context(|| format!("remove prior delivery file {}", stale.display()));
        }
    }
    Ok(Some((
        PreparedWorktree {
            repo_root,
            git_dir,
            parent_root,
            worktree_root,
            container,
            branch,
            snapshot_commit,
        },
        last_child_tip,
    )))
}

fn apply_pruned_delivery_patch(worktree_root: &Path, patch_path: &Path) -> Result<()> {
    let contents = fs::read_to_string(patch_path)
        .with_context(|| format!("read pruned delivery patch {}", patch_path.display()))?;
    if contents.trim().is_empty() {
        return Ok(());
    }
    let output = Command::new("git")
        .arg("-C")
        .arg(worktree_root)
        .args(WORKTREE_GIT_CONFIG)
        .args(["apply", "--whitespace=nowarn", "--"])
        .arg(patch_path)
        .output()
        .with_context(|| format!("apply pruned delivery patch {}", patch_path.display()))?;
    if !output.status.success() {
        bail!(
            "could not reapply pruned worktree patch {}: {}",
            patch_path.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn write_manifest(
    container: &Path,
    repo_root: &Path,
    parent_root: &Path,
    worktree_root: &Path,
    branch: &str,
    snapshot_commit: &str,
    status: &str,
    patch: Option<&str>,
    details: Option<&str>,
) -> Result<()> {
    write_manifest_with_child_tip(
        container,
        repo_root,
        parent_root,
        worktree_root,
        branch,
        snapshot_commit,
        status,
        patch,
        details,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn write_manifest_with_child_tip(
    container: &Path,
    repo_root: &Path,
    parent_root: &Path,
    worktree_root: &Path,
    branch: &str,
    snapshot_commit: &str,
    status: &str,
    patch: Option<&str>,
    details: Option<&str>,
    last_child_tip: Option<&str>,
) -> Result<()> {
    let mut value = serde_json::json!({
        "version": 2,
        "status": status,
        "repository": repo_root,
        "parentWorkspace": parent_root,
        "branch": branch,
        "worktree": worktree_root,
        "worktreeRepository": "standalone clone of the branch; the subagent's commits are fetched onto the branch on delivery",
        "sourceSnapshot": snapshot_commit,
        "snapshotExcludes": SNAPSHOT_EXCLUDES,
        "snapshotExcludesScope": "current working-tree snapshot only; Git history is shared and reachable",
        "ignoredFilesIncluded": false,
        "isolationBoundary": "Git worktree only; Bash/process can access Git history, the parent checkout, absolute paths, and external resources",
        "patch": patch,
        "details": details,
        "updatedAtMs": SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            .min(u128::from(u64::MAX)) as u64,
    });
    if let Some(child_tip) = last_child_tip {
        value["lastChildTip"] = serde_json::Value::String(child_tip.to_owned());
    }
    let path = container.join("manifest.json");
    fs::write(&path, serde_json::to_vec_pretty(&value)?)
        .with_context(|| format!("write subagent workspace manifest {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))
            .with_context(|| format!("restrict manifest permissions {}", path.display()))?;
    }
    Ok(())
}

pub(crate) fn list_managed_workspaces(managed_root: &Path) -> Result<String> {
    if !managed_root.exists() {
        return Ok("No persisted isolated subagent workspaces were found.".to_owned());
    }
    let mut rows = Vec::new();
    for repository in fs::read_dir(managed_root).with_context(|| {
        format!(
            "list managed subagent workspaces at {}",
            managed_root.display()
        )
    })? {
        let repository = repository?;
        if !repository.file_type()?.is_dir() {
            continue;
        }
        for workspace in fs::read_dir(repository.path())? {
            let workspace = workspace?;
            if !workspace.file_type()?.is_dir() {
                continue;
            }
            let manifest_path = workspace.path().join("manifest.json");
            if !manifest_path.is_file() {
                continue;
            }
            let data = match fs::read(&manifest_path).and_then(|bytes| {
                serde_json::from_slice::<serde_json::Value>(&bytes).map_err(std::io::Error::other)
            }) {
                Ok(data) => data,
                Err(error) => {
                    rows.push(format!(
                        "manifest unreadable: {} ({error})",
                        manifest_path.display()
                    ));
                    continue;
                }
            };
            let value = |key: &str| {
                data.get(key)
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("(unknown)")
            };
            let repository_path = PathBuf::from(value("repository"));
            let branch = value("branch");
            let worktree_path = PathBuf::from(value("worktree"));
            rows.push(format!(
                "status: {}\nbranch: {}\npath: {}\nrecovery: {}\nrepository: {}\nsource snapshot: {}\npatch: {}\nmanifest: {}\ndetails: {}",
                value("status"),
                branch,
                worktree_path.display(),
                recovery_summary(&repository_path, &worktree_path, branch),
                value("repository"),
                value("sourceSnapshot"),
                data.get("patch")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("(not produced)"),
                manifest_path.display(),
                data.get("details")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("(none)"),
            ));
        }
    }
    if rows.is_empty() {
        Ok("No persisted isolated subagent workspaces were found.".to_owned())
    } else {
        Ok(format!(
            "Persisted isolated subagent workspaces ({}):\n\n{}\n\nNo workspace is merged automatically. Git worktree isolation is not an OS sandbox; Bash/process can access Git history, the parent checkout, absolute paths, and external resources.",
            rows.len(),
            rows.join("\n\n---\n\n")
        ))
    }
}

fn git_text<const N: usize>(root: &Path, args: [&str; N]) -> Result<String> {
    String::from_utf8(git_output(root, args)?).context("Git returned a non-UTF-8 value")
}

fn git_output<const N: usize>(root: &Path, args: [&str; N]) -> Result<Vec<u8>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .with_context(|| format!("run Git in {}", root.display()))?;
    if !output.status.success() {
        bail!(
            "Git command failed in {}: {}",
            root.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(output.stdout)
}

fn git_text_with_index<const N: usize>(
    root: &Path,
    index: &Path,
    args: [&str; N],
) -> Result<String> {
    String::from_utf8(git_output_with_index(root, index, args)?)
        .context("Git returned a non-UTF-8 value")
}

fn git_output_with_index<const N: usize>(
    root: &Path,
    index: &Path,
    args: [&str; N],
) -> Result<Vec<u8>> {
    git_output_with_index_args(root, index, &args)
}

fn git_output_with_index_args(root: &Path, index: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .env("GIT_INDEX_FILE", index)
        .env("GIT_AUTHOR_NAME", "Vanora Subagent Snapshot")
        .env("GIT_AUTHOR_EMAIL", "vanora-subagent@localhost")
        .env("GIT_COMMITTER_NAME", "Vanora Subagent Snapshot")
        .env("GIT_COMMITTER_EMAIL", "vanora-subagent@localhost")
        .output()
        .with_context(|| format!("run Git snapshot command in {}", root.display()))?;
    if !output.status.success() {
        bail!(
            "Git snapshot command failed in {}: {}",
            root.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(output.stdout)
}

fn next_workspace_id() -> String {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let sequence = NEXT_WORKSPACE_ID.fetch_add(1, Ordering::Relaxed);
    format!("{:x}-{:x}-{:x}", std::process::id(), timestamp, sequence)
}

fn with_lock_suffix(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".lock");
    PathBuf::from(name)
}

#[cfg(unix)]
fn secure_directory(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        .with_context(|| format!("restrict permissions on {}", path.display()))
}

#[cfg(not(unix))]
fn secure_directory(_path: &Path) -> Result<()> {
    Ok(())
}

fn truncate_lines(value: &str, max_lines: usize) -> String {
    let total = value.lines().count();
    let mut lines = value.lines().take(max_lines).collect::<Vec<_>>();
    if total > lines.len() {
        lines.push("… truncated");
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_git(root: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .arg("-C")
            .arg(root)
            .args([
                "-c",
                "user.name=Vanora Test",
                "-c",
                "user.email=test@localhost",
            ])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).expect("Git output is UTF-8")
    }

    /// A committed repository whose tracked files were then modified, with
    /// untracked files at the top level and in `sub/dir`, and a private `.env`.
    fn dirty_repository() -> (tempfile::TempDir, PathBuf, String) {
        let directory = tempfile::tempdir().unwrap();
        let root = canonical_path(directory.path()).unwrap();
        run_git(&root, &["init", "--quiet"]);
        fs::create_dir_all(root.join("sub").join("dir")).unwrap();
        fs::write(root.join("top.txt"), "top\n").unwrap();
        fs::write(root.join("sub").join("dir").join("inner.txt"), "inner\n").unwrap();
        run_git(&root, &["add", "--all"]);
        run_git(&root, &["commit", "--quiet", "--message", "base"]);
        let head = run_git(&root, &["rev-parse", "HEAD"]).trim().to_owned();
        fs::write(root.join("top.txt"), "top changed\n").unwrap();
        fs::write(
            root.join("sub").join("dir").join("inner.txt"),
            "inner changed\n",
        )
        .unwrap();
        fs::write(root.join("new.txt"), "new\n").unwrap();
        fs::write(root.join("sub").join("dir").join("new.txt"), "sub new\n").unwrap();
        fs::write(root.join(".env"), "SECRET=1\n").unwrap();
        (directory, root, head)
    }

    fn snapshot(root: &Path, head: &str, scope: &Path) -> String {
        // Like the managed container, the alternate index lives outside the
        // repository, at a canonical path.
        let index_directory = tempfile::tempdir().unwrap();
        let index = canonical_path(index_directory.path())
            .unwrap()
            .join("snapshot.index");
        let scope = snapshot_scope_pathspec(scope).unwrap();
        create_dirty_snapshot(root, head, &index, &scope).unwrap()
    }

    fn snapshot_files(root: &Path, commit: &str) -> Vec<String> {
        run_git(root, &["ls-tree", "-r", "--name-only", commit])
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn blob(root: &Path, commit: &str, path: &str) -> String {
        run_git(root, &["cat-file", "blob", &format!("{commit}:{path}")])
    }

    #[test]
    fn dirty_snapshot_commits_parent_changes_on_top_of_head() {
        let (_directory, root, head) = dirty_repository();

        let commit = snapshot(&root, &head, Path::new(""));

        assert_eq!(
            run_git(&root, &["rev-parse", &format!("{commit}^")]).trim(),
            head
        );
        assert_eq!(blob(&root, &commit, "top.txt"), "top changed\n");
        assert_eq!(blob(&root, &commit, "sub/dir/inner.txt"), "inner changed\n");
        assert_eq!(blob(&root, &commit, "new.txt"), "new\n");
        assert_eq!(blob(&root, &commit, "sub/dir/new.txt"), "sub new\n");
        assert!(
            !snapshot_files(&root, &commit).contains(&".env".to_owned()),
            "private files stay out of the snapshot"
        );
        assert_eq!(
            run_git(&root, &["status", "--porcelain", "--", "top.txt"]).trim(),
            "M top.txt",
            "the parent's own index is untouched"
        );
    }

    #[test]
    fn dirty_snapshot_of_a_nested_tool_directory_takes_only_its_changes() {
        let (_directory, root, head) = dirty_repository();

        let commit = snapshot(&root, &head, &Path::new("sub").join("dir"));

        assert_eq!(blob(&root, &commit, "sub/dir/inner.txt"), "inner changed\n");
        assert_eq!(blob(&root, &commit, "sub/dir/new.txt"), "sub new\n");
        assert_eq!(blob(&root, &commit, "top.txt"), "top\n");
        assert!(!snapshot_files(&root, &commit).contains(&"new.txt".to_owned()));
    }

    #[test]
    fn snapshot_scope_pathspec_separates_directories_with_slashes() {
        assert_eq!(snapshot_scope_pathspec(Path::new("")).unwrap(), ".");
        assert_eq!(
            snapshot_scope_pathspec(&Path::new("sub").join("dir")).unwrap(),
            ":(top,literal)sub/dir"
        );
        assert_eq!(
            snapshot_scope_pathspec(Path::new("glob*[x]")).unwrap(),
            ":(top,literal)glob*[x]"
        );
        assert!(snapshot_scope_pathspec(&Path::new("..").join("outside")).is_err());
    }

    #[test]
    fn managed_root_in_the_temporary_directory_is_refused() {
        let repository_root = canonical_path(Path::new(env!("CARGO_MANIFEST_DIR"))).unwrap();
        let name = format!("vanora-subagent-test-{}", next_workspace_id());
        #[cfg_attr(not(windows), allow(unused_mut))]
        let mut spellings = vec![std::env::temp_dir().join(&name)];
        #[cfg(windows)]
        spellings.push(PathBuf::from(format!(
            r"\\?\{}",
            canonical_path(&std::env::temp_dir())
                .unwrap()
                .join(&name)
                .display()
        )));

        for managed_root in spellings {
            let error = prepare_managed_root(&managed_root, &repository_root).unwrap_err();
            assert!(
                format!("{error:#}").contains("refuses temporary-directory paths"),
                "{}: {error:#}",
                managed_root.display()
            );
            assert!(!managed_root.exists());
        }
    }

    #[test]
    fn task_working_directory_maps_into_the_worktree() {
        let source = tempfile::tempdir().unwrap();
        let parent_root = canonical_path(source.path()).unwrap();
        fs::create_dir_all(parent_root.join("src")).unwrap();
        fs::write(parent_root.join("src").join("lib.rs"), "").unwrap();
        let worktree = tempfile::tempdir().unwrap();
        let worktree_root = canonical_path(worktree.path()).unwrap();
        fs::create_dir_all(worktree_root.join("src")).unwrap();
        // Created by an earlier task in a chain; absent from the parent.
        fs::create_dir_all(worktree_root.join("generated")).unwrap();
        let map = |requested: Option<&Path>| {
            map_task_working_directory(&parent_root, &parent_root, &worktree_root, requested)
        };

        assert_eq!(map(None).unwrap(), worktree_root);
        assert_eq!(
            map(Some(Path::new("src"))).unwrap(),
            worktree_root.join("src")
        );
        assert_eq!(
            map(Some(&parent_root.join("src"))).unwrap(),
            worktree_root.join("src")
        );
        assert_eq!(
            map(Some(Path::new("generated"))).unwrap(),
            worktree_root.join("generated")
        );
        let escape = map(Some(Path::new(".."))).unwrap_err();
        assert!(format!("{escape:#}").contains("escapes"), "{escape:#}");

        #[cfg(windows)]
        {
            assert!(
                !worktree_root.to_string_lossy().starts_with(r"\\?\"),
                "Git for Windows rejects verbatim paths: {}",
                worktree_root.display()
            );
            // The parent's tool workspace shows the agent verbatim paths.
            let verbatim =
                |name: &str| PathBuf::from(format!(r"\\?\{}", parent_root.join(name).display()));
            assert_eq!(
                map(Some(&verbatim("src"))).unwrap(),
                worktree_root.join("src")
            );
            assert_eq!(
                map(Some(&verbatim("generated"))).unwrap(),
                worktree_root.join("generated")
            );
        }
    }

    /// A folder below the build's target folder, which, unlike the OS
    /// temporary folder, isolation accepts for repositories and worktrees.
    /// `None` when the target folder itself is temporary.
    struct ScratchDirectory(PathBuf);

    impl ScratchDirectory {
        fn new() -> Option<Self> {
            // target/<profile>/deps/<test binary>
            let target = std::env::current_exe()
                .ok()?
                .parent()?
                .parent()?
                .to_path_buf();
            let path = target
                .join("subagent-workspace-tests")
                .join(next_workspace_id());
            fs::create_dir_all(&path).ok()?;
            let path = canonical_path(&path).ok()?;
            let temp =
                canonical_path(&std::env::temp_dir()).unwrap_or_else(|_| std::env::temp_dir());
            if path.starts_with(&temp) {
                let _ = fs::remove_dir_all(&path);
                return None;
            }
            Some(Self(path))
        }
    }

    impl Drop for ScratchDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Records each root it is asked to isolate commands to, and refuses
    /// when `refuse` is set. It never runs a command.
    struct RecordingExecutor {
        roots: std::sync::Arc<std::sync::Mutex<Vec<PathBuf>>>,
        refuse: bool,
    }

    impl ToolCommandExecutor for RecordingExecutor {
        fn isolated_for(
            &self,
            local_root: &Path,
            _git_checkout: &Path,
        ) -> Result<std::sync::Arc<dyn ToolCommandExecutor>> {
            self.roots.lock().unwrap().push(local_root.to_path_buf());
            if self.refuse {
                bail!("isolation refused by the test executor");
            }
            Ok(std::sync::Arc::new(Self {
                roots: std::sync::Arc::clone(&self.roots),
                refuse: false,
            }))
        }

        fn execute<'a>(
            &'a self,
            _request: crate::runtime::tool_command::ToolCommandRequest,
        ) -> crate::runtime::tool_command::ToolCommandFuture<
            'a,
            crate::runtime::tool_command::ToolCommandOutput,
        > {
            Box::pin(async { bail!("the test executor runs no commands") })
        }
    }

    /// A committed repository with `sub/dir`, below `scratch`.
    fn committed_repository(scratch: &Path) -> PathBuf {
        let root = scratch.join("repo");
        fs::create_dir_all(root.join("sub").join("dir")).unwrap();
        let root = canonical_path(&root).unwrap();
        run_git(&root, &["init", "--quiet"]);
        fs::write(root.join("top.txt"), "top\n").unwrap();
        fs::write(root.join("sub").join("dir").join("inner.txt"), "inner\n").unwrap();
        run_git(&root, &["add", "--all"]);
        run_git(&root, &["commit", "--quiet", "--message", "base"]);
        root
    }

    fn recording_executor(
        refuse: bool,
    ) -> (
        std::sync::Arc<dyn ToolCommandExecutor>,
        std::sync::Arc<std::sync::Mutex<Vec<PathBuf>>>,
    ) {
        let roots = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let executor: std::sync::Arc<dyn ToolCommandExecutor> =
            std::sync::Arc::new(RecordingExecutor {
                roots: std::sync::Arc::clone(&roots),
                refuse,
            });
        (executor, roots)
    }

    #[tokio::test]
    async fn isolated_commands_work_from_the_worktree_copy_of_the_tool_directory() {
        let Some(scratch) = ScratchDirectory::new() else {
            eprintln!("skipped: the build's target folder is in the temporary folder");
            return;
        };
        let repo = committed_repository(&scratch.0);
        let managed = scratch.0.join("managed");

        for tool_dir in [repo.clone(), repo.join("sub").join("dir")] {
            let (executor, roots) = recording_executor(false);
            let workspace = ToolWorkspace::local(&tool_dir).unwrap();
            let isolated =
                IsolatedSubagentWorkspace::prepare(&tool_dir, &workspace, &executor, &managed)
                    .await
                    .unwrap();
            let relative = tool_dir.strip_prefix(&repo).unwrap();
            let expected = isolated.worktree_root().join(relative);

            // The executor works where the child runs, not in the parent.
            assert_eq!(
                roots.lock().unwrap().as_slice(),
                std::slice::from_ref(&expected)
            );
            assert!(!expected.starts_with(&repo), "{}", expected.display());
            let (child_root, _) = isolated.task_workspace(None).await.unwrap();
            assert_eq!(child_root, expected);
            let _ = isolated.finish().await;
        }
    }

    async fn prepare_for(repo: &Path, managed: &Path) -> IsolatedSubagentWorkspace {
        let (executor, _) = recording_executor(false);
        let workspace = ToolWorkspace::local(repo).unwrap();
        IsolatedSubagentWorkspace::prepare(repo, &workspace, &executor, managed)
            .await
            .unwrap()
    }

    fn branch_of(isolated: &IsolatedSubagentWorkspace) -> String {
        isolated.state.branch.clone()
    }

    fn managed_containers(managed: &Path) -> usize {
        fs::read_dir(managed)
            .unwrap()
            .flat_map(|entry| fs::read_dir(entry.unwrap().path()).into_iter().flatten())
            .count()
    }

    #[tokio::test]
    async fn a_setup_failure_after_checkout_cleans_up_the_worktree_and_branch() {
        let Some(scratch) = ScratchDirectory::new() else {
            eprintln!("skipped: the build's target folder is in the temporary folder");
            return;
        };
        let repo = committed_repository(&scratch.0);
        // A traversal entry fails the include copy after the checkout, branch,
        // and container already exist.
        fs::write(repo.join(".worktreeinclude"), "../outside.txt\n").unwrap();
        let managed = scratch.0.join("managed");

        let (executor, _) = recording_executor(false);
        let workspace = ToolWorkspace::local(&repo).unwrap();
        let result =
            IsolatedSubagentWorkspace::prepare(&repo, &workspace, &executor, &managed).await;

        assert!(result.is_err(), "a traversal entry must fail the setup");
        // Neither the isolated worktree nor the parent's branch leaks.
        assert_eq!(
            managed_containers(&managed),
            0,
            "no isolated worktree remains"
        );
        let branches = run_git(&repo, &["branch", "--format=%(refname:short)"]);
        assert!(!branches.contains("vanora/subagent/"), "{branches}");
    }

    #[tokio::test]
    async fn the_worktree_is_a_repository_of_its_own_with_the_branch_history() {
        let Some(scratch) = ScratchDirectory::new() else {
            eprintln!("skipped: the build's target folder is in the temporary folder");
            return;
        };
        let repo = committed_repository(&scratch.0);
        // Checkout settings of the parent repository reach the clone.
        run_git(&repo, &["config", "core.autocrlf", "true"]);
        fs::write(repo.join("top.txt"), "top dirty\n").unwrap();
        let managed = scratch.0.join("managed");

        let isolated = prepare_for(&repo, &managed).await;
        let worktree = isolated.worktree_root().to_path_buf();
        let branch = branch_of(&isolated);

        // Git finds the repository inside the worktree, so a sandbox that
        // shows only the worktree still has it.
        assert!(worktree.join(".git").is_dir());
        let git_dir =
            PathBuf::from(run_git(&worktree, &["rev-parse", "--absolute-git-dir"]).trim());
        assert_eq!(canonical_path(&git_dir).unwrap(), worktree.join(".git"));
        assert_eq!(run_git(&worktree, &["remote"]).trim(), "");
        assert_eq!(
            run_git(&worktree, &["config", "--local", "core.autocrlf"]).trim(),
            "true"
        );
        // A clean checkout with the parent's history and dirty change.
        assert_eq!(run_git(&worktree, &["status", "--porcelain"]), "");
        assert_eq!(
            run_git(&worktree, &["symbolic-ref", "--short", "HEAD"]).trim(),
            branch
        );
        assert_eq!(
            run_git(&worktree, &["log", "--format=%s"]),
            "Vanora isolated subagent source snapshot\nbase\n"
        );
        assert_eq!(
            run_git(&worktree, &["diff", "--name-only", "HEAD~1"]),
            "top.txt\n"
        );
        assert_eq!(
            fs::read_to_string(worktree.join("top.txt")).unwrap(),
            "top dirty\r\n",
            "the parent's Git wrote the files"
        );
        // The parent repository has the branch but no linked worktree.
        assert_eq!(
            run_git(&repo, &["rev-parse", &branch]),
            run_git(&worktree, &["rev-parse", "HEAD"])
        );
        assert_eq!(
            run_git(&repo, &["worktree", "list", "--porcelain"])
                .lines()
                .filter(|line| line.starts_with("worktree "))
                .count(),
            1
        );

        // Nothing changed: the clone, the branch and the container go.
        let delivery = isolated.finish().await.unwrap();
        assert!(delivery.contains("no file changes"), "{delivery}");
        assert!(!worktree.exists());
        assert_eq!(run_git(&repo, &["branch", "--list", &branch]), "");
        assert_eq!(managed_containers(&managed), 0);
    }

    #[tokio::test]
    async fn delivery_puts_the_subagent_commits_on_its_branch() {
        let Some(scratch) = ScratchDirectory::new() else {
            eprintln!("skipped: the build's target folder is in the temporary folder");
            return;
        };
        let repo = committed_repository(&scratch.0);
        let managed = scratch.0.join("managed");
        let isolated = prepare_for(&repo, &managed).await;
        let worktree = isolated.worktree_root().to_path_buf();
        let branch = branch_of(&isolated);
        let snapshot = isolated.state.snapshot_commit.clone();

        // A subagent whose Git can write commits one change and leaves
        // another, and a new file, uncommitted.
        fs::write(worktree.join("top.txt"), "committed\n").unwrap();
        run_git(
            &worktree,
            &["commit", "--quiet", "--all", "--message", "child commit"],
        );
        let child_head = run_git(&worktree, &["rev-parse", "HEAD"]);
        fs::write(
            worktree.join("sub").join("dir").join("inner.txt"),
            "uncommitted\n",
        )
        .unwrap();
        fs::write(worktree.join("untracked.txt"), "new\n").unwrap();

        let delivery = isolated.finish().await.unwrap();

        assert_eq!(
            run_git(&repo, &["rev-parse", &format!("{branch}^")]),
            child_head,
            "delivery preserves the child commit as the parent of the final commit"
        );
        assert_eq!(
            run_git(&repo, &["log", "-1", "--format=%s", &branch]).trim(),
            "Subagent changes"
        );
        assert!(delivery.contains("child commit"), "{delivery}");
        let status = delivery
            .split("status:\n")
            .nth(1)
            .and_then(|rest| rest.split("diff summary:").next())
            .unwrap();
        assert_eq!(status.trim(), format!("## {branch}"), "{delivery}");
        assert_eq!(
            run_git(&repo, &["show", &format!("{branch}:sub/dir/inner.txt")]),
            "uncommitted\n"
        );
        assert_eq!(
            run_git(&repo, &["show", &format!("{branch}:untracked.txt")]),
            "new\n"
        );
        let changed = delivery
            .split("changed paths:\n")
            .nth(1)
            .and_then(|rest| rest.split("branch commits:").next())
            .unwrap();
        for path in ["top.txt", "sub/dir/inner.txt", "untracked.txt"] {
            assert!(changed.contains(path), "{path}: {delivery}");
        }
        // The patch applies to the source snapshot.
        let patch = isolated.state.container.join("delivery.patch");
        let check = scratch.0.join("check");
        run_git(
            &repo,
            &[
                "worktree",
                "add",
                "--quiet",
                "--detach",
                &check.to_string_lossy(),
                &snapshot,
            ],
        );
        run_git(&check, &["apply", "--check", &patch.to_string_lossy()]);
        // The parent's own checkout and FETCH_HEAD are untouched.
        assert_eq!(run_git(&repo, &["status", "--porcelain"]), "");
        assert!(!repo.join(".git").join("FETCH_HEAD").exists());
    }

    #[tokio::test]
    async fn delivery_leaves_the_branch_when_the_subagent_rewrote_its_history() {
        let Some(scratch) = ScratchDirectory::new() else {
            eprintln!("skipped: the build's target folder is in the temporary folder");
            return;
        };
        let repo = committed_repository(&scratch.0);
        let managed = scratch.0.join("managed");
        let isolated = prepare_for(&repo, &managed).await;
        let worktree = isolated.worktree_root().to_path_buf();
        let branch = branch_of(&isolated);
        let snapshot = isolated.state.snapshot_commit.clone();

        fs::write(worktree.join("top.txt"), "amended\n").unwrap();
        run_git(
            &worktree,
            &[
                "commit",
                "--quiet",
                "--all",
                "--amend",
                "--message",
                "rewritten",
            ],
        );

        let delivery = isolated.finish().await.unwrap();

        assert_eq!(run_git(&repo, &["rev-parse", &branch]).trim(), snapshot);
        assert!(
            delivery.contains("commits in the worktree's own repository are not on the branch"),
            "{delivery}"
        );
        assert!(
            delivery.contains("top.txt"),
            "the files are still delivered: {delivery}"
        );
    }

    /// Runs `command` in `cwd`, propagating executor rejections.
    #[cfg(target_os = "linux")]
    async fn run_sandboxed(
        executor: &dyn ToolCommandExecutor,
        cwd: &Path,
        command: &str,
    ) -> Result<(Option<i32>, String)> {
        let working_directory = executor.working_directory(cwd).await?;
        let output = executor
            .execute(crate::runtime::tool_command::ToolCommandRequest {
                command: command.to_owned(),
                working_directory,
                timeout: Some(std::time::Duration::from_secs(60)),
                sandbox_permissions: crate::runtime::tool_command::SandboxPermissions::UseDefault,
            })
            .await?;
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        Ok((output.exit_code, text))
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "requires unprivileged Linux namespaces and a built linux-sandbox-runner"]
    async fn a_sandboxed_subagent_uses_git_in_its_worktree_and_nothing_outside_it() {
        let Some(runner) = crate::runtime::sandbox::real_runner_path() else {
            return;
        };
        let Some(scratch) = ScratchDirectory::new() else {
            eprintln!("skipped: the build's target folder is in the temporary folder");
            return;
        };
        let repo = committed_repository(&scratch.0);
        fs::write(repo.join("top.txt"), "parent dirty\n").unwrap();
        let managed = scratch.0.join("managed");
        let parent: std::sync::Arc<dyn ToolCommandExecutor> = std::sync::Arc::new(
            crate::runtime::sandbox::SandboxCommandExecutor::with_config(
                crate::runtime::sandbox::SandboxExecutorConfig {
                    workspace_root: repo.clone(),
                    settings: crate::runtime::sandbox::SandboxSettings::default(),
                    settings_file: scratch.0.join("sandbox.json"),
                    runner: Some(runner),
                    git_safe_directories: Vec::new(),
                },
            )
            .unwrap(),
        );
        let workspace = ToolWorkspace::local(&repo).unwrap();
        let isolated = IsolatedSubagentWorkspace::prepare(&repo, &workspace, &parent, &managed)
            .await
            .unwrap();
        let worktree = isolated.worktree_root().to_path_buf();
        let branch = branch_of(&isolated);
        let snapshot = isolated.state.snapshot_commit.clone();
        let (cwd, _) = isolated.task_workspace(None).await.unwrap();
        let child = isolated.command_executor().as_ref();

        // Read-only Git works, with the branch's history.
        let (code, output) = run_sandboxed(
            child,
            &cwd,
            "git status --short --branch && git log --format=%s && git diff --name-only HEAD~1 && git show --stat --format=%H HEAD",
        )
        .await
        .unwrap();
        assert_eq!(code, Some(0), "{output}");
        assert!(output.contains(&format!("## {branch}")), "{output}");
        assert!(
            output.contains("Vanora isolated subagent source snapshot\nbase\n"),
            "{output}"
        );
        assert!(output.contains("top.txt"), "{output}");
        assert!(output.contains(&snapshot), "{output}");

        // The worktree is writable; the parent checkout and the worktree's
        // Git metadata are not.
        let (code, output) = run_sandboxed(child, &cwd, "printf child > child.txt")
            .await
            .unwrap();
        assert_eq!(code, Some(0), "{output}");
        assert_eq!(
            fs::read_to_string(worktree.join("child.txt")).unwrap(),
            "child"
        );
        let escape = repo.join("escaped.txt");
        let error = run_sandboxed(
            child,
            &cwd,
            &format!("printf escaped > '{}'", escape.display()),
        )
        .await
        .expect_err("the executor must reject access to the parent checkout");
        assert!(error.to_string().contains("parent checkout"), "{error:#}");
        assert!(!escape.exists());
        let config_before = fs::read(worktree.join(".git").join("config")).unwrap();
        let (code, output) = run_sandboxed(
            child,
            &cwd,
            "printf '[core]\\n\\tfsmonitor = true\\n' >> .git/config",
        )
        .await
        .unwrap();
        assert_ne!(code, Some(0), "{output}");
        assert_eq!(
            fs::read(worktree.join(".git").join("config")).unwrap(),
            config_before
        );
        let (code, output) = run_sandboxed(child, &cwd, "git add child.txt")
            .await
            .unwrap();
        assert_ne!(code, Some(0), "Git wrote the read-only index: {output}");

        let delivery = isolated.finish().await.unwrap();
        assert!(delivery.contains("child.txt"), "{delivery}");
        // The sandbox's placeholders for protected paths are gone.
        assert!(!delivery.contains(".env"), "{delivery}");
        assert_eq!(
            run_git(&repo, &["rev-parse", &format!("{branch}^")]).trim(),
            snapshot
        );
        assert_eq!(
            run_git(&repo, &["show", &format!("{branch}:child.txt")]),
            "child"
        );
        assert_eq!(
            run_git(&repo, &["status", "--porcelain"]),
            " M top.txt\n",
            "the parent checkout keeps only its own change"
        );
    }

    #[tokio::test]
    async fn delivery_runs_no_git_configuration_the_subagent_wrote() {
        let Some(scratch) = ScratchDirectory::new() else {
            eprintln!("skipped: the build's target folder is in the temporary folder");
            return;
        };
        let repo = committed_repository(&scratch.0);
        let managed = scratch.0.join("managed");
        let (executor, _) = recording_executor(false);
        let workspace = ToolWorkspace::local(&repo).unwrap();
        let isolated = IsolatedSubagentWorkspace::prepare(&repo, &workspace, &executor, &managed)
            .await
            .unwrap();
        let worktree = isolated.worktree_root().to_path_buf();
        // The subagent nests a repository whose configuration runs a
        // command whenever Git refreshes that repository's index.
        let marker = scratch.0.join("hook-ran");
        let hook = scratch.0.join("hook.sh");
        fs::write(
            &hook,
            format!(
                "#!/bin/sh\necho ran > '{}'\nexit 1\n",
                marker.to_string_lossy().replace('\\', "/")
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let nested = worktree.join("nested");
        fs::create_dir_all(&nested).unwrap();
        run_git(&nested, &["init", "--quiet"]);
        fs::write(nested.join("file.txt"), "nested\n").unwrap();
        run_git(&nested, &["add", "--all"]);
        run_git(&nested, &["commit", "--quiet", "--message", "nested"]);
        let hook_command = hook.to_string_lossy().replace('\\', "/");
        run_git(&nested, &["config", "core.fsmonitor", &hook_command]);
        fs::write(worktree.join("top.txt"), "changed\n").unwrap();

        let delivery = isolated.finish().await.unwrap();

        assert!(
            !marker.exists(),
            "delivery ran Git configuration from the subagent's worktree:\n{delivery}"
        );
        assert!(delivery.contains("top.txt"), "{delivery}");
    }

    #[tokio::test]
    async fn delivery_never_executes_child_git_hooks_and_commits_without_identity() {
        let Some(scratch) = ScratchDirectory::new() else {
            eprintln!("skipped: the build's target folder is in the temporary folder");
            return;
        };
        let repo = committed_repository(&scratch.0);
        let managed = scratch.0.join("managed");
        let isolated = prepare_for(&repo, &managed).await;
        let worktree = isolated.worktree_root().to_path_buf();
        let branch = branch_of(&isolated);

        // Poison the child worktree's own .git/hooks and .git/config with
        // commands that would create a marker file if host Git ran there.
        let marker = scratch.0.join("child-hook-ran");
        let hooks_dir = worktree.join(".git").join("hooks");
        fs::create_dir_all(&hooks_dir).unwrap();
        let pre_commit = hooks_dir.join("pre-commit");
        fs::write(
            &pre_commit,
            format!(
                "#!/bin/sh\necho ran > '{}'\nexit 1\n",
                marker.to_string_lossy().replace('\\', "/")
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&pre_commit, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let hook_cmd = pre_commit.to_string_lossy().replace('\\', "/");
        run_git(&worktree, &["config", "core.fsmonitor", &hook_cmd]);
        run_git(
            &worktree,
            &["config", "core.hooksPath", &hooks_dir.to_string_lossy()],
        );

        // Ensure local repo has no user.name / user.email configured.
        let _ = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["config", "--local", "--unset-all", "user.name"])
            .output();
        let _ = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["config", "--local", "--unset-all", "user.email"])
            .output();

        fs::write(worktree.join("top.txt"), "safe commit\n").unwrap();
        fs::write(worktree.join("added.txt"), "brand new\n").unwrap();

        let delivery = isolated.finish().await.unwrap();

        assert!(
            !marker.exists(),
            "delivery executed a hook or config inside the untrusted child worktree:\n{delivery}"
        );
        assert_eq!(
            run_git(&repo, &["show", &format!("{branch}:top.txt")]),
            "safe commit\n"
        );
        assert_eq!(
            run_git(&repo, &["show", &format!("{branch}:added.txt")]),
            "brand new\n"
        );
        assert_eq!(
            run_git(&repo, &["log", "-1", "--format=%s", &branch]).trim(),
            "Subagent changes"
        );

        // Verify fallback commit identity helper returns non-empty defaults
        // when Git cannot read any user.name/user.email configuration.
        let empty_home = tempfile::tempdir().unwrap();
        let bare = scratch.0.join("no-identity-repo");
        fs::create_dir_all(&bare).unwrap();
        run_git(&bare, &["init", "--quiet"]);
        let fallback_commit = Command::new("git")
            .arg("-C")
            .arg(&bare)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", empty_home.path().join("missing"))
            .env_remove("GIT_AUTHOR_NAME")
            .env_remove("GIT_AUTHOR_EMAIL")
            .env_remove("GIT_COMMITTER_NAME")
            .env_remove("GIT_COMMITTER_EMAIL")
            .args([
                "-c",
                "commit.gpgsign=false",
                "-c",
                "user.name=Vanora Subagent",
                "-c",
                "user.email=subagent@vanora.local",
                "commit-tree",
                "4b825dc642cb6eb9a060e54bf8d69288fbee4904",
                "-m",
                "Subagent changes",
            ])
            .output()
            .expect("commit-tree with fallback identity");
        assert!(
            fallback_commit.status.success(),
            "fallback identity commit-tree failed: {}",
            String::from_utf8_lossy(&fallback_commit.stderr)
        );
    }

    #[test]
    fn prepare_managed_root_prunes_oldest_completed_worktrees_at_repo_hash_depth() {
        let Some(scratch) = ScratchDirectory::new() else {
            eprintln!("skipped: the build's target folder is in the temporary folder");
            return;
        };
        let repo = committed_repository(&scratch.0);
        let managed = scratch.0.join("managed");
        fs::create_dir_all(&managed).unwrap();
        let managed_canonical = canonical_path(&managed).unwrap();
        let repo_bucket = repository_workspace_root(&managed_canonical, &repo);
        fs::create_dir_all(&repo_bucket).unwrap();

        let total = MAX_RETAINED_WORKTREES + 2;
        for index in 0..total {
            let container = repo_bucket.join(format!("run-{index:02}"));
            let worktree = container.join("worktree");
            fs::create_dir_all(&worktree).unwrap();
            fs::write(worktree.join("marker.txt"), format!("run {index}")).unwrap();
            let manifest = serde_json::json!({
                "version": 2,
                "status": "completed",
                "repository": repo,
                "worktree": worktree,
                "branch": format!("vanora/subagent/run-{index:02}"),
                "updatedAtMs": (index as u64 + 1) * 1000,
            });
            fs::write(
                container.join("manifest.json"),
                serde_json::to_vec_pretty(&manifest).unwrap(),
            )
            .unwrap();
        }

        prepare_managed_root(&managed, &repo).unwrap();

        // prepare_managed_root retains MAX_RETAINED_WORKTREES - 1 checkouts so
        // the newly created worktree stays within MAX_RETAINED_WORKTREES.
        let expected_pruned = total - MAX_RETAINED_WORKTREES.saturating_sub(1);
        for index in 0..total {
            let container = repo_bucket.join(format!("run-{index:02}"));
            let worktree = container.join("worktree");
            let pruned = container.join(PRUNED_MARKER);
            if index < expected_pruned {
                assert!(
                    !worktree.exists(),
                    "oldest worktree {index} should be pruned"
                );
                assert!(
                    pruned.exists(),
                    "oldest worktree {index} should have .pruned marker"
                );
            } else {
                assert!(worktree.exists(), "newer worktree {index} should remain");
                assert!(
                    !pruned.exists(),
                    "newer worktree {index} should not be pruned"
                );
            }
        }
    }

    #[tokio::test]
    async fn refused_isolation_removes_the_new_worktree_branch_and_container() {
        let Some(scratch) = ScratchDirectory::new() else {
            eprintln!("skipped: the build's target folder is in the temporary folder");
            return;
        };
        let repo = committed_repository(&scratch.0);
        let managed = scratch.0.join("managed");
        let branches_before = run_git(&repo, &["branch", "--format=%(refname)"]);
        let (executor, roots) = recording_executor(true);
        let workspace = ToolWorkspace::local(&repo).unwrap();

        let error = IsolatedSubagentWorkspace::prepare(&repo, &workspace, &executor, &managed)
            .await
            .err()
            .expect("a refused executor fails the preparation");

        assert!(
            format!("{error:#}").contains("isolation refused by the test executor"),
            "{error:#}"
        );
        let attempted = roots.lock().unwrap().clone();
        assert_eq!(attempted.len(), 1);
        assert!(!attempted[0].exists(), "{} remains", attempted[0].display());
        assert_eq!(
            run_git(&repo, &["branch", "--format=%(refname)"]),
            branches_before
        );
        assert_eq!(
            run_git(&repo, &["worktree", "list", "--porcelain"])
                .lines()
                .filter(|line| line.starts_with("worktree "))
                .count(),
            1
        );
        let containers = fs::read_dir(&managed)
            .unwrap()
            .flat_map(|entry| fs::read_dir(entry.unwrap().path()).into_iter().flatten())
            .count();
        assert_eq!(containers, 0, "no subagent container remains");
    }
}

#[cfg(test)]
mod worktree_include_tests {
    use super::*;
    use std::process::Command;

    fn git(root: &Path, args: &[&str]) {
        let output = Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn test_workspace_parent() -> PathBuf {
        let temp_root =
            canonical_path(&std::env::temp_dir()).unwrap_or_else(|_| std::env::temp_dir());
        if let Some(target) = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent()?.parent().map(Path::to_path_buf))
        {
            let candidate = canonical_path(&target).unwrap_or(target);
            if !candidate.starts_with(&temp_root) {
                return candidate;
            }
        }
        // Two levels up from this crate's manifest reaches the workspace target directory.
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target")
    }

    fn repository() -> (tempfile::TempDir, PathBuf) {
        let target = test_workspace_parent();
        fs::create_dir_all(&target).expect("test target directory");
        let root = tempfile::Builder::new()
            .prefix("worktree-include-")
            .tempdir_in(&target)
            .expect("test root");
        let repo = root.path().join("repo");
        fs::create_dir_all(&repo).expect("repository");
        git(&repo, &["init", "-q"]);
        git(&repo, &["config", "user.email", "test@example.com"]);
        git(&repo, &["config", "user.name", "Test"]);
        fs::write(repo.join(".gitignore"), "ignored.txt\n").unwrap();
        fs::write(repo.join("tracked.txt"), "tracked\n").unwrap();
        fs::write(repo.join(".worktreeinclude"), "ignored.txt\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "base"]);
        (root, repo)
    }

    #[test]
    fn recognises_submodule_gitlinks() {
        let entries = b"100644 abc 0\tREADME.md\x00160000 def 0\tvendor/dep\0";
        assert_eq!(
            submodule_paths_from_index(entries),
            vec![PathBuf::from("vendor/dep")]
        );
    }

    #[test]
    fn copies_ignored_files_listed_in_worktreeinclude() -> Result<()> {
        let (root, repository) = repository();
        fs::write(repository.join("ignored.txt"), "fixture\n").unwrap();
        let prepared = create_worktree_snapshot(&repository, &root.path().join("managed"))?;
        assert_eq!(
            fs::read_to_string(prepared.worktree_root.join("ignored.txt"))?,
            "fixture\n"
        );
        assert!(prepared.worktree_root.join("tracked.txt").is_file());
        Ok(())
    }

    #[test]
    fn copies_initialized_submodule_contents_without_git() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let repo = directory.path().join("repo");
        fs::create_dir_all(&repo)?;
        git(&repo, &["init", "-q"]);
        git(&repo, &["config", "user.email", "test@example.com"]);
        git(&repo, &["config", "user.name", "Test"]);
        fs::write(repo.join("README.md"), "base\n")?;
        git(&repo, &["add", "README.md"]);
        git(&repo, &["commit", "-qm", "base"]);
        let head = String::from_utf8(
            Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["rev-parse", "HEAD"])
                .output()?
                .stdout,
        )?;
        git(
            &repo,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{},vendor/dep", head.trim()),
            ],
        );
        fs::create_dir_all(repo.join("vendor/dep"))?;
        fs::write(repo.join("vendor/dep/file.txt"), "dependency\n")?;
        fs::write(repo.join("vendor/dep/.git"), "gitdir: elsewhere\n")?;
        let worktree = directory.path().join("worktree");
        fs::create_dir_all(&worktree)?;
        copy_submodule_contents(&repo, &worktree)?;
        assert_eq!(
            fs::read_to_string(worktree.join("vendor/dep/file.txt"))?,
            "dependency\n"
        );
        assert!(!worktree.join("vendor/dep/.git").exists());
        Ok(())
    }

    #[test]
    fn ignored_files_are_absent_without_an_entry() -> Result<()> {
        let (root, repository) = repository();
        fs::write(repository.join(".worktreeinclude"), "").unwrap();
        fs::write(repository.join("ignored.txt"), "fixture\n").unwrap();
        let prepared = create_worktree_snapshot(&repository, &root.path().join("managed"))?;
        assert!(!prepared.worktree_root.join("ignored.txt").exists());
        Ok(())
    }

    #[test]
    fn worktreeinclude_skips_symlinks_and_sensitive_paths() -> Result<()> {
        let root = tempfile::tempdir()?;
        let repo = root.path().join("repo");
        let worktree = root.path().join("worktree");
        let outside = root.path().join("outside-secret.txt");
        fs::create_dir_all(repo.join("fixtures/.git"))?;
        fs::create_dir_all(repo.join("fixtures/.vanora"))?;
        fs::create_dir_all(repo.join(".vanora"))?;
        fs::create_dir_all(&worktree)?;
        fs::write(&outside, "top-secret\n")?;
        fs::write(repo.join(".env"), "ROOT_SECRET=1\n")?;
        fs::write(repo.join(".env.local"), "LOCAL_SECRET=1\n")?;
        fs::write(repo.join(".vanora/auth.json"), "{}\n")?;
        fs::write(repo.join("fixtures/safe.txt"), "ok\n")?;
        fs::write(repo.join("fixtures/.env"), "NESTED_ENV=1\n")?;
        fs::write(repo.join("fixtures/.env.prod"), "PROD_ENV=1\n")?;
        fs::write(repo.join("fixtures/.git/config"), "[core]\n")?;
        fs::write(repo.join("fixtures/.vanora/state.json"), "{}\n")?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(&outside, repo.join("direct-link.txt"))?;
            symlink(&outside, repo.join("fixtures/nested-link.txt"))?;
            symlink(root.path(), repo.join("dir-link"))?;
        }

        fs::write(
            repo.join(".worktreeinclude"),
            ".env\n.env.local\n.git\n.vanora\ndirect-link.txt\ndir-link/outside-secret.txt\nfixtures\n",
        )?;

        copy_included_files(&repo, &worktree)?;

        assert_eq!(
            fs::read_to_string(worktree.join("fixtures/safe.txt"))?,
            "ok\n"
        );
        assert!(!worktree.join(".env").exists());
        assert!(!worktree.join(".env.local").exists());
        assert!(!worktree.join(".git").exists());
        assert!(!worktree.join(".vanora").exists());
        assert!(!worktree.join("fixtures/.env").exists());
        assert!(!worktree.join("fixtures/.env.prod").exists());
        assert!(!worktree.join("fixtures/.git").exists());
        assert!(!worktree.join("fixtures/.vanora").exists());
        #[cfg(unix)]
        {
            assert!(fs::symlink_metadata(worktree.join("direct-link.txt")).is_err());
            assert!(fs::symlink_metadata(worktree.join("fixtures/nested-link.txt")).is_err());
            assert!(fs::symlink_metadata(worktree.join("dir-link")).is_err());
        }
        Ok(())
    }
}

#[cfg(test)]
mod command_guard_tests {
    use super::*;
    use crate::runtime::tool_command::LocalToolCommandExecutor;

    fn guard() -> GuardedToolCommandExecutor {
        GuardedToolCommandExecutor {
            inner: std::sync::Arc::new(LocalToolCommandExecutor::default()),
            worktree_root: PathBuf::from("/work/tree"),
            forbidden_roots: vec![PathBuf::from("/parent/repo")],
        }
    }

    #[test]
    fn reports_the_inner_command_refusal() {
        let mut guard = guard();
        guard.inner =
            crate::runtime::sandbox::refuse_unconfined_commands(anyhow::anyhow!("not ready"));
        assert!(guard.sandbox_refusal().unwrap().contains("not ready"));
        assert_eq!(guard.sandbox_refusal(), guard.inner.sandbox_refusal());
    }

    #[test]
    fn detects_build_commands() {
        assert!(is_build_command("cargo test --all"));
        assert!(is_build_command("rustc --version"));
        assert!(is_build_command("make check"));
        assert!(!is_build_command("cat Cargo.toml"));
        assert!(!is_build_command("git status"));
    }

    #[test]
    fn blocks_parent_checkout_and_unverifiable_git() {
        let guard = guard();
        let cwd = ToolPath::new("/work/tree/src");
        assert!(guard.check_request("cargo test", &cwd).is_ok());
        assert!(guard.check_request("git status", &cwd).is_ok());
        assert!(
            guard
                .check_request("cat /parent/repo/Cargo.toml", &cwd)
                .is_err()
        );
        assert!(
            guard
                .check_request("git -C /parent/repo status", &cwd)
                .is_err()
        );
        assert!(
            guard
                .check_request("git --git-dir /parent/repo/.git status", &cwd)
                .is_err()
        );
        assert!(
            guard
                .check_request("git --git-dir .git status", &cwd)
                .is_err()
        );
    }

    #[test]
    fn requires_the_worktree_as_the_working_directory() {
        let guard = guard();
        assert!(
            guard
                .check_request("cargo test", &ToolPath::new("/work/other"))
                .is_err()
        );
        assert!(
            guard
                .check_request("cargo test", &ToolPath::new("/work/tree/../other"))
                .is_err()
        );
    }

    #[test]
    fn guarded_executor_delegates_confinement_and_sandbox_mode() {
        struct SandboxedStubExecutor;

        impl ToolCommandExecutor for SandboxedStubExecutor {
            fn confinement(&self) -> CommandConfinement {
                CommandConfinement::Sandbox(crate::runtime::SandboxMode::WorkspaceWrite)
            }

            fn set_sandbox_mode(&self, _mode: crate::runtime::SandboxMode) -> bool {
                true
            }

            fn execute<'a>(
                &'a self,
                _request: ToolCommandRequest,
            ) -> ToolCommandFuture<'a, ToolCommandOutput> {
                Box::pin(async {
                    Ok(ToolCommandOutput {
                        stdout: Vec::new(),
                        stderr: Vec::new(),
                        exit_code: Some(0),
                    })
                })
            }
        }

        let guarded = GuardedToolCommandExecutor {
            inner: std::sync::Arc::new(SandboxedStubExecutor),
            worktree_root: PathBuf::from("/work/tree"),
            forbidden_roots: vec![PathBuf::from("/parent/repo")],
        };
        assert_eq!(
            guarded.confinement(),
            CommandConfinement::Sandbox(crate::runtime::SandboxMode::WorkspaceWrite)
        );
        assert!(guarded.set_sandbox_mode(crate::runtime::SandboxMode::ReadOnly));
    }
}
