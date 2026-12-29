//! Git worktree isolation for native subagents.

pub(crate) mod delivery;
pub(crate) mod integrate;
pub(crate) mod reaper;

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
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};

pub(crate) use delivery::DeliveryOwner;
use delivery::{DeliveryRecord, Manifest, OWNER_LEASE};

use crate::runtime::{
    CancellationToken,
    command_words::{command_starts, program_name, same_program, unquoted},
    lease::Lease,
    subagent_runtime::SubagentDeliveryState,
    tool_command::{
        CommandConfinement, DesktopLaunch, ToolCommandCompletion, ToolCommandExecutor,
        ToolCommandFuture, ToolCommandOutput, ToolCommandOutputCallback, ToolCommandRequest,
        ToolCommandSessionSnapshot, ToolCommandSessionStart,
    },
    tool_fs::{ToolPath, ToolWorkspace},
};

const MAX_DELIVERY_PATCH_BYTES: u64 = 32 * 1024 * 1024;
/// Checkouts kept on disk per repository although their branch holds all of
/// their work, for a resume or for later workflow steps. Creating another one
/// removes the oldest of them, and a resume recreates it. Checkouts that hold
/// anything else do not count and are never removed for being old.
const MAX_RETAINED_WORKTREES: usize = 15;
/// How long removing a checkout waits for processes that still use it.
const CHECKOUT_REMOVAL_WAIT: Duration = Duration::from_secs(3);
/// Child build commands share this many permits in one process.
const MAX_CONCURRENT_CHILD_BUILDS: usize = 2;
/// How long a running command keeps its permit. One that never ends, such as
/// a server behind a `make` target that does not say so, would otherwise hold
/// back the builds of all other children.
const MAX_BUILD_PERMIT_TIME: Duration = Duration::from_secs(30 * 60);
/// Cargo commands that compile and then end. `cargo run` is not one of them:
/// the program it starts can run for as long as the child works.
const CARGO_BUILDS: &[&str] = &[
    "b", "bench", "build", "c", "check", "clippy", "d", "doc", "install", "llvm-cov", "miri",
    "nextest", "package", "publish", "rustc", "rustdoc", "t", "test",
];
/// Words in the name of a `make` target that starts something which stays.
const RUNNING_TARGETS: &[&str] = &["dev", "run", "serve", "server", "start", "up", "watch"];
static CHILD_BUILD_SEMAPHORE: OnceLock<tokio::sync::Semaphore> = OnceLock::new();

fn child_build_semaphore() -> &'static tokio::sync::Semaphore {
    CHILD_BUILD_SEMAPHORE.get_or_init(|| tokio::sync::Semaphore::new(MAX_CONCURRENT_CHILD_BUILDS))
}

/// Wait until `command` may run, if it is a build.
async fn build_permit(command: &str) -> Result<Option<tokio::sync::SemaphorePermit<'static>>> {
    if !is_build_command(command) {
        return Ok(None);
    }
    child_build_semaphore()
        .acquire()
        .await
        .map(Some)
        .map_err(|_| anyhow::anyhow!("child build semaphore closed"))
}

/// Whether `command` compiles something and ends when that is done. Mentioning
/// a build tool is not enough, since a build can have to wait for others.
fn is_build_command(command: &str) -> bool {
    command.split([';', '|', '&', '\n', '(', ')']).any(|part| {
        // The parts of a script in quotes have a quote on one side only.
        let words = shell_words::split(part)
            .unwrap_or_else(|_| part.split_whitespace().map(str::to_owned).collect());
        let Some((program, arguments)) = command_starts(&words)
            .last()
            .and_then(|start| start.split_first())
        else {
            return false;
        };
        let program = program_name(program);
        let mut arguments = arguments.iter().map(|argument| unquoted(argument));
        if same_program(program, "cargo") {
            arguments
                .find(|argument| !argument.starts_with(['+', '-']))
                .is_some_and(|name| CARGO_BUILDS.contains(&name))
        } else if same_program(program, "make") {
            !arguments.any(|target| {
                target
                    .split(['-', '_', ':'])
                    .any(|word| RUNNING_TARGETS.contains(&word))
            })
        } else {
            same_program(program, "rustc") || same_program(program, "ninja")
        }
    })
}

/// Marks a container whose checkout is no longer needed. It is written before
/// the checkout is deleted, so one that could not be deleted completely is
/// never reopened, and the next worktree created for the repository removes
/// what is left.
const PRUNED_MARKER: &str = ".pruned";
/// What the name of a subagent's branch starts with. The name of its container
/// follows.
const SUBAGENT_BRANCHES: &str = "vanora/subagent/";
/// The status of a container whose removed checkout is being recreated.
const RESTORING_STATUS: &str = "restoring";
/// What the submodule copies in a checkout looked like when it was created.
const SUBMODULE_BASELINE: &str = "submodules.json";
const SNAPSHOT_EXCLUDES: &[&str] = &[
    ":(exclude,glob)**/.vanora/sessions/**",
    ":(exclude,glob)**/.vanora/grants.sqlite*",
    ":(exclude,glob)**/.vanora/state.sqlite*",
    ":(exclude,glob)**/.vanora/durable.sqlite*",
    ":(exclude,glob)**/.vanora/run/**",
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
/// Inherited variables that make Git use another repository, index, object
/// store, set of paths or output than its arguments say, and the dates of a
/// commit that somebody is making.
///
/// Git sets many of them for its hooks and aliases, and a Core that one of
/// those started has them for as long as it runs. What people set themselves
/// is not listed and keeps working: an identity, configuration, and variables
/// such as `GIT_SSH_COMMAND` and `GIT_ASKPASS`, which Git and its filters need
/// for files that they still have to fetch.
pub const REDIRECTING_GIT_VARIABLES: &[&str] = &[
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_ATTR_SOURCE",
    "GIT_AUTHOR_DATE",
    "GIT_COMMITTER_DATE",
    "GIT_COMMON_DIR",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_DIR",
    "GIT_GLOB_PATHSPECS",
    "GIT_GRAFT_FILE",
    "GIT_ICASE_PATHSPECS",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_LITERAL_PATHSPECS",
    "GIT_NAMESPACE",
    "GIT_NOGLOB_PATHSPECS",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_OBJECT_DIRECTORY",
    "GIT_PREFIX",
    "GIT_QUARANTINE_PATH",
    "GIT_REDIRECT_STDERR",
    "GIT_REDIRECT_STDIN",
    "GIT_REDIRECT_STDOUT",
    "GIT_REPLACE_REF_BASE",
    "GIT_SHALLOW_FILE",
    "GIT_WORK_TREE",
];
/// Settings that mark a partial clone, which leaves objects on the server.
const PARTIAL_CLONE_PATTERN: &str =
    r"^(extensions\.partialclone|remote\..*\.(promisor|partialclonefilter))$";
/// Follows the names of files that are not part of a snapshot or a delivery.
const UNSTORABLE: &str =
    "Git cannot store a nested repository without a commit, or a name that Windows reserves";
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

/// What delivery does with the checkout once the subagent's branch holds all
/// of its work. A checkout holding anything else is always kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CheckoutRetention {
    /// The subagent finished, so nothing needs the checkout any more.
    Remove,
    /// Later steps of the workflow may work in the checkout. The workflow
    /// releases it with [`delivery::release_held`] when it completes.
    UntilWorkflowCompletes,
    /// The subagent stopped early, and resuming it continues in the checkout.
    ForResume,
}

pub(crate) struct WorktreeDelivery {
    pub(crate) summary: String,
    pub(crate) metadata: Option<WorktreeDeliveryMetadata>,
    /// What the parent can do with the changes, if there are any.
    pub(crate) state: Option<SubagentDeliveryState>,
}

#[derive(Clone, Debug, serde::Serialize)]
pub(crate) struct WorktreeDeliveryMetadata {
    pub(crate) branch: String,
    /// The checkout, unless delivery removed it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) path: Option<String>,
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
    /// Tells other processes that the subagent still works here. It ends with
    /// this state, or with the process.
    _lease: Lease,
}

impl WorkspaceState {
    fn failure_delivery(&self, error: &str) -> String {
        format!(
            "Workspace delivery could not be finalized: {error}\nbranch: {}\npath: {}\nsource snapshot: {}\nmanifest: {}\nRecovery: {}. Nothing was merged into the parent workspace.",
            self.branch,
            self.worktree_root.display(),
            self.snapshot_commit,
            self.container.join("manifest.json").display(),
            recovery_summary(&self.repo_root, &self.worktree_root, &self.branch)
        )
    }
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
            // Opening a sandbox on the worktree can block on the platform probe.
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
                _lease: prepared.lease,
            }),
            command_executor: guarded_executor,
            workspace_trusted: workspace.workspace_trusted,
        })
    }

    /// Record whose changes this worktree holds, for whoever settles them.
    pub(crate) fn set_owner(&self, owner: &DeliveryOwner) -> Result<()> {
        delivery::update(&self.state.container, |value| {
            value["owner"] = serde_json::to_value(owner)?;
            Ok(())
        })
    }

    /// Reopen the worktree of `existing_container` for the same parent
    /// workspace, recreating it from its branch if delivery removed it, or
    /// prepare a fresh one (recovering a pruned `delivery.patch` when
    /// available and not integrated).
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
        let managed = managed_root.to_owned();
        let reopened = tokio::task::spawn_blocking(move || {
            reopen_worktree_snapshot(&container_owned, &parent_for_reopen, &managed)
        })
        .await
        .context("subagent workspace reopen task failed")??;
        let Some((prepared, last_child_tip)) = reopened else {
            let fresh =
                Self::prepare(parent_root, workspace, command_executor, managed_root).await?;
            let patch_path = container.join("delivery.patch");
            if container.join(PRUNED_MARKER).is_file()
                && patch_path.is_file()
                && !is_integrated(container)
            {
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
        write_manifest_with_tips(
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
            None,
            None,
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
                _lease: prepared.lease,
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

    /// Deliver the subagent's work onto its branch and, as `retention` says,
    /// remove its checkout. An error describes how to recover the work.
    ///
    /// This consumes the workspace because the checkout cannot be removed on
    /// Windows while the command executor keeps processes open in it.
    pub(crate) async fn finish_delivery(
        self,
        retention: CheckoutRetention,
    ) -> Result<WorktreeDelivery> {
        let Self {
            state,
            command_executor,
            ..
        } = self;
        // Processes the subagent left running could change the checkout while
        // it is delivered. One that does not stop in time is no reason to
        // withhold the work.
        let _ = command_executor.settle_sessions().await;
        drop(command_executor);

        let failure = |error: anyhow::Error| {
            anyhow::Error::msg(state.failure_delivery(&format!("{error:#}")))
        };
        state
            .lifecycle
            .compare_exchange(
                WORKSPACE_ACTIVE,
                WORKSPACE_FINALIZING,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .map_err(|_| {
                failure(anyhow::anyhow!(
                    "subagent workspace is already being finalized"
                ))
            })?;
        if let Err(error) = write_manifest(
            &state.container,
            &state.repo_root,
            &state.parent_root,
            &state.worktree_root,
            &state.branch,
            &state.snapshot_commit,
            "finalizing",
            None,
            Some("Subagent work is complete; collecting branch and diff delivery details."),
        ) {
            state.lifecycle.store(WORKSPACE_ACTIVE, Ordering::Release);
            return Err(failure(error));
        }
        let task_state = std::sync::Arc::clone(&state);
        let result = tokio::task::spawn_blocking(move || {
            let state = task_state;
            let result = finish_worktree(&state, retention);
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
                &state.container,
                &state.repo_root,
                &state.parent_root,
                &state.worktree_root,
                &state.branch,
                &state.snapshot_commit,
                "delivery_failed",
                None,
                Some(&format!(
                    "Delivery finalization task failed; {}",
                    recovery_summary(&state.repo_root, &state.worktree_root, &state.branch)
                )),
            );
            state
                .lifecycle
                .store(WORKSPACE_FINALIZED, Ordering::Release);
        }
        result.and_then(|delivery| delivery).map_err(failure)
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

/// Whether `command` names `folder`, both written with `/`. On Windows, letter
/// case makes no difference, and a bash also takes `C:/repo` as `/c/repo`.
fn names_folder(command: &str, folder: &str) -> bool {
    if folder.is_empty() {
        return false;
    }
    if !cfg!(windows) {
        return command.contains(folder);
    }
    let (command, folder) = (command.to_lowercase(), folder.to_lowercase());
    command.contains(&folder)
        || folder
            .split_once(":/")
            .is_some_and(|(drive, rest)| command.contains(&format!("/{drive}/{rest}")))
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
            let root = dunce::simplified(root).to_string_lossy().replace('\\', "/");
            if names_folder(&command, &root) {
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

    fn sandbox_network(&self) -> Option<agent_sandbox::NetworkMode> {
        self.inner.sandbox_network()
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
        Box::pin(async move {
            validation?;
            let _permit = build_permit(&request.command).await?;
            self.inner.execute(request).await
        })
    }

    fn execute_combined<'a>(
        &'a self,
        request: ToolCommandRequest,
    ) -> ToolCommandFuture<'a, (Vec<u8>, Option<i32>)> {
        let validation = self.check_request(&request.command, &request.working_directory);
        Box::pin(async move {
            validation?;
            let _permit = build_permit(&request.command).await?;
            self.inner.execute_combined(request).await
        })
    }

    fn execute_combined_stream<'a>(
        &'a self,
        request: ToolCommandRequest,
        on_output: &'a mut ToolCommandOutputCallback<'a>,
    ) -> ToolCommandFuture<'a, Option<i32>> {
        let validation = self.check_request(&request.command, &request.working_directory);
        Box::pin(async move {
            validation?;
            let _permit = build_permit(&request.command).await?;
            self.inner.execute_combined_stream(request, on_output).await
        })
    }

    fn start_session<'a>(
        &'a self,
        request: ToolCommandSessionStart,
    ) -> ToolCommandFuture<'a, ToolCommandSessionSnapshot> {
        self.start_session_with_desktop(request, None)
    }

    fn start_session_with_desktop<'a>(
        &'a self,
        request: ToolCommandSessionStart,
        desktop: Option<(&'a DesktopLaunch, &'a CancellationToken)>,
    ) -> ToolCommandFuture<'a, ToolCommandSessionSnapshot> {
        let validation = self.check_request(&request.command, &request.working_directory);
        Box::pin(async move {
            validation?;
            let permit = build_permit(&request.command).await?;
            let started = self
                .inner
                .start_session_with_desktop(request, desktop)
                .await?;
            if let Some(permit) = permit {
                // The call returns while the command runs, so the permit goes
                // with the command.
                let ended = self.inner.session_ended(&started.id);
                tokio::spawn(async move {
                    let _ = tokio::time::timeout(MAX_BUILD_PERMIT_TIME, ended).await;
                    drop(permit);
                });
            }
            Ok(started)
        })
    }

    fn session_available(&self, id: &str) -> bool {
        self.inner.session_available(id)
    }

    fn session_ended(&self, id: &str) -> ToolCommandFuture<'static, ()> {
        self.inner.session_ended(id)
    }

    fn read_session<'a>(
        &'a self,
        id: &'a str,
        wait: Duration,
    ) -> ToolCommandFuture<'a, ToolCommandSessionSnapshot> {
        self.inner.read_session(id, wait)
    }

    fn wait_session<'a>(
        &'a self,
        id: &'a str,
        wait: Duration,
    ) -> ToolCommandFuture<'a, ToolCommandSessionSnapshot> {
        self.inner.wait_session(id, wait)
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

    fn has_completion_watcher(&self, id: &str) -> bool {
        self.inner.has_completion_watcher(id)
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
    lease: Lease,
}

pub(crate) fn repository_root(directory: &Path) -> Result<PathBuf> {
    let mut command = git_within(directory);
    let root = checked_output(command.args(["rev-parse", "--show-toplevel"]), directory)
        .with_context(|| format!("find Git repository for {}", directory.display()))?;
    let root = String::from_utf8(root).context("Git returned a non-UTF-8 value")?;
    canonical_path(Path::new(root.trim())).context("resolve Git repository root")
}

fn git_directory(repo_root: &Path) -> Result<PathBuf> {
    let git_dir = git_text(repo_root, ["rev-parse", "--absolute-git-dir"])
        .context("locate the parent checkout's Git directory")?;
    Ok(PathBuf::from(git_dir.trim()))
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
    let git_dir = git_directory(&repo_root)?;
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
    if canonical_path(&repository_workspace_root)? != repository_workspace_root {
        bail!("managed repository directory was redirected");
    }
    secure_directory(&repository_workspace_root)?;

    let id = next_workspace_id();
    let container = repository_workspace_root.join(&id);
    fs::create_dir(&container)
        .with_context(|| format!("create subagent workspace {}", container.display()))?;
    if let Err(error) = secure_directory(&container) {
        let _ = fs::remove_dir_all(&container);
        return Err(error).context("secure managed subagent workspace directory");
    }
    // Nobody else knows the container yet, so its lease is free.
    let lease = match Lease::acquire(&container.join(OWNER_LEASE))
        .and_then(|lease| lease.context("another process uses the new subagent workspace"))
    {
        Ok(lease) => lease,
        Err(error) => {
            let _ = fs::remove_dir_all(&container);
            return Err(error).context("take the lease of the subagent workspace");
        }
    };
    let worktree_root = container.join("worktree");
    let branch = format!("{SUBAGENT_BRANCHES}{id}");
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
    let snapshot_result = create_dirty_snapshot(&repo_root, &head, &alternate_index, &scope_path)
        .map_err(|error| explain_partial_clone(&repo_root, error));
    let _ = fs::remove_file(&alternate_index);
    let _ = fs::remove_file(with_lock_suffix(&alternate_index));
    let (snapshot_commit, omitted) = match snapshot_result {
        Ok(snapshot) => snapshot,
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
    let recorded = write_manifest(
        &container,
        &repo_root,
        &parent_root,
        &worktree_root,
        &branch,
        &snapshot_commit,
        "preparing",
        None,
        Some(
            "Parent changes in the configured workspace scope were snapshotted. Known private files are missing from the worktree; Git history still contains them.",
        ),
    )
    .and_then(|()| {
        delivery::update(&container, |value| {
            value["snapshotOmitted"] = omitted.into();
            Ok(())
        })
    });
    if let Err(error) = recorded {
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
        return Err(explain_partial_clone(&repo_root, error))
            .context("create isolated Git checkout for subagent");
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
    if let Err(error) = copy_submodules(&repo_root, &worktree_root, &container) {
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
        lease,
    })
}

/// Commit the parent's files as they are now on top of `head`. Returns the
/// commit, and the new files that Git cannot store.
///
/// Private files stay as they are in `head`. A commit without them would tell
/// Git that the subagent deleted them, and a merge would delete them, too. The
/// checkout leaves them out instead, see [`withhold_private_files`].
fn create_dirty_snapshot(
    repo_root: &Path,
    head: &str,
    alternate_index: &Path,
    scope_path: &str,
) -> Result<(String, Vec<String>)> {
    git_output_with_index(repo_root, alternate_index, ["read-tree", head])?;
    // Parent modifications and eligible untracked files are scoped to the
    // configured tool workspace. Excludes are explicit Git pathspecs so they
    // override nested workspace scopes.
    let mut tracked_args = vec!["add", "-u", "--", scope_path];
    tracked_args.extend(SNAPSHOT_EXCLUDES.iter().copied());
    git_output_with_index_args(repo_root, alternate_index, &tracked_args)
        .context("snapshot tracked parent changes")?;
    let mut paths = vec![scope_path];
    paths.extend(SNAPSHOT_EXCLUDES.iter().copied());
    let omitted = stage_all(
        |args| git_output_with_index_args(repo_root, alternate_index, args),
        &paths,
    )
    .context("snapshot non-ignored untracked project files")?;
    // Git ends the printed object name with a newline, and `commit-tree`
    // rejects an object name that still carries it.
    let tree = git_text_with_index(repo_root, alternate_index, ["write-tree"])?;
    let commit = git_text_with_index(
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
    )?;
    Ok((commit.trim().to_owned(), omitted))
}

/// Stage every change below `paths`, new files included, and return the new
/// ones that Git cannot store. `run` runs Git with the index to fill.
///
/// Git stages nothing at all when it meets one of those: a nested repository
/// without a commit, or a name that Windows reserves, such as the file that
/// `2>nul` creates in Git Bash.
fn stage_all(run: impl Fn(&[&str]) -> Result<Vec<u8>>, paths: &[&str]) -> Result<Vec<String>> {
    let stage = |omitted: &[String]| {
        let omitted = omitted
            .iter()
            .map(|path| format!(":(exclude,literal){path}"))
            .collect::<Vec<_>>();
        let mut args = vec!["add", "-A", "--"];
        args.extend(paths);
        args.extend(omitted.iter().map(String::as_str));
        run(&args)
    };
    let Err(error) = stage(&[]) else {
        return Ok(Vec::new());
    };
    let mut list = vec!["ls-files", "--others", "--exclude-standard", "-z", "--"];
    list.extend(paths);
    let Ok(untracked) = run(&list) else {
        return Err(error);
    };
    // Git lists a nested repository as a folder. If that has a commit, Git
    // stores a link to it.
    let has_no_commit = |path: &str| {
        path.ends_with('/') && run(&["add", "--", &format!(":(literal){path}")]).is_err()
    };
    let omitted = untracked
        .split(|byte| *byte == 0)
        .filter_map(|path| std::str::from_utf8(path).ok())
        .filter(|path| path.split('/').any(is_reserved_windows_name) || has_no_commit(path))
        .map(str::to_owned)
        .collect::<Vec<_>>();
    if omitted.is_empty() {
        return Err(error);
    }
    stage(&omitted)?;
    Ok(omitted)
}

/// Whether Windows reserves `name` for a device, with or without an extension,
/// or ignores how it ends. Git for Windows refuses these names.
fn is_reserved_windows_name(name: &str) -> bool {
    if !cfg!(windows) {
        return false;
    }
    let device = name.split('.').next().unwrap_or_default().to_lowercase();
    let device = device.trim_end_matches(' ');
    let port = device
        .strip_prefix("com")
        .or_else(|| device.strip_prefix("lpt"));
    matches!(device, "aux" | "con" | "conin$" | "conout$" | "nul" | "prn")
        || port.is_some_and(|number| {
            let mut digits = number.chars();
            matches!(
                (digits.next(), digits.next()),
                (Some('1'..='9' | '¹' | '²' | '³'), None)
            )
        })
        || name.ends_with(['.', ' '])
}

/// Whether `path` is the file that a Git Bash command creates when it is told
/// to discard its output as other Windows shells do, with `nul`.
fn is_discarded_output(path: &Path) -> bool {
    cfg!(windows)
        && path
            .file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case("nul"))
}

/// Clone `branch`, which is at `tip`, into a repository of its own at
/// `worktree_root`, then write its files with the parent's Git and index them
/// in `index` for delivery.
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
    tip: &str,
    snapshot_commit: &str,
) -> Result<()> {
    let checkout_config = config_values(repo_root, CHECKOUT_CONFIG_PATTERN)?;
    // `--no-local` copies only what the branch reaches, through
    // `upload-pack`: no hard links into the parent's object files, and none
    // of its other refs, configuration or hooks.
    let mut clone = git(repo_root);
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
    if is_partial_clone(repo_root)? {
        // The complete history needs file versions that only the server has.
        // The clone gets the branch's own commits and the one they start from.
        let before = format!("^{snapshot_commit}^");
        let commits = git_text(repo_root, ["rev-list", "--count", tip, &before])?
            .trim()
            .parse::<u64>()
            .context("Git returned an invalid number of commits")?;
        clone.arg(format!("--depth={}", commits + 1));
        // A sparse checkout can lack files of these as well. `upload-pack`
        // fetches them only when it is told to trust the repository.
        clone.env("GIT_NO_LAZY_FETCH", "0");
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
    let parents_git = || worktree_git(git_dir, worktree_root, index);
    let write = |args: &[&str]| worktree_git_output(git_dir, worktree_root, index, args);
    write(&["read-tree", "--reset", tip])
        .and_then(|_| withhold_private_files(parents_git, snapshot_commit))
        .and_then(|()| write(&["read-tree", "--reset", "-u", tip]))
        .context("write the subagent's worktree")?;
    let own_git = || {
        let mut command = git(worktree_root);
        command.args(["-c", "core.fsmonitor=false"]);
        command
    };
    checked_output(own_git().args(["reset", "--quiet"]), worktree_root)
        .and_then(|_| withhold_private_files(own_git, snapshot_commit))
        .context("index the subagent's worktree for its own Git")?;
    Ok(())
}

/// Tell the index of a worktree that the private files it lacks are missing on
/// purpose. Git then neither writes them nor takes them for deleted, and new
/// commits keep them as they are. One that the subagent changed since
/// `snapshot_commit` is a file like any other. `git` runs Git with that index.
fn withhold_private_files(git: impl Fn() -> Command, snapshot_commit: &str) -> Result<()> {
    let run = |args: &[&str], input: Vec<u8>| -> Result<Vec<u8>> {
        let mut child = git()
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("run Git")?;
        let mut stdin = child.stdin.take().expect("piped standard input");
        // Git reports why it stopped reading.
        let written = stdin.write_all(&input);
        drop(stdin);
        let output = child.wait_with_output().context("run Git")?;
        if !output.status.success() {
            bail!(
                "Git could not leave private files out: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        written.context("send file names to Git")?;
        Ok(output.stdout)
    };
    let private = |args: &[&str]| -> Result<std::collections::BTreeSet<Vec<u8>>> {
        Ok(run(args, Vec::new())?
            .split(|byte| *byte == 0)
            .filter(|path| is_private_snapshot_path(path))
            .map(<[u8]>::to_vec)
            .collect())
    };
    let mark = |flag: &str, paths: std::collections::BTreeSet<Vec<u8>>| {
        let paths = paths.into_iter().collect::<Vec<_>>().join(&0);
        run(&["update-index", "-z", flag, "--stdin"], paths)
    };
    let tracked = private(&["ls-files", "-z"])?;
    if tracked.is_empty() {
        return Ok(());
    }
    mark("--no-skip-worktree", tracked)?;
    let mut missing = private(&["ls-files", "--deleted", "-z"])?;
    let changed = [
        "diff-index",
        "--cached",
        "--name-only",
        "-z",
        snapshot_commit,
    ];
    for path in private(&changed)? {
        missing.remove(&path);
    }
    mark("--skip-worktree", missing)?;
    Ok(())
}

/// Whether the repository leaves some of its objects on the server.
fn is_partial_clone(repo_root: &Path) -> Result<bool> {
    let settings = config_values(repo_root, PARTIAL_CLONE_PATTERN)?;
    Ok(settings.iter().any(|(_, value)| value != "false"))
}

/// Add to `error`, from a Git command that needed the parent's files, what a
/// partial clone needs for that.
fn explain_partial_clone(repo_root: &Path, error: anyhow::Error) -> anyhow::Error {
    if !is_partial_clone(repo_root).unwrap_or(false) {
        return error;
    }
    error.context(
        "the repository is a partial clone, so Git has to reach its remote for files that are not on this machine. Without that, only isolation \"direct\" works",
    )
}

/// The parent repository's effective values of the settings that match
/// `pattern`. A sandboxed Git may not see the user's global configuration, so
/// the subagent's clone records those of [`CHECKOUT_CONFIG_PATTERN`] itself.
fn config_values(repo_root: &Path, pattern: &str) -> Result<Vec<(String, String)>> {
    let output = git(repo_root)
        .args(["config", "--null", "--get-regexp", pattern])
        .output()
        .with_context(|| format!("run Git in {}", repo_root.display()))?;
    // `--get-regexp` exits with 1 when nothing matches.
    let nothing_set = output.status.code() == Some(1) && output.stdout.is_empty();
    if !(output.status.success() || nothing_set) {
        bail!(
            "Git could not read the settings of {}: {}",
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
    let mut command = git(worktree_root);
    command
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
                    | "run"
                    | "logs"
                    | "tokens"
                    | "subagents"
                    | "subagent-worktrees"
                    | "mcp.json"
                    | "models.json"
                    | "models-store.json"
            ) || pair[1].starts_with("grants.sqlite")
                || pair[1].starts_with("state.sqlite")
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

/// Copy the submodules into the child checkout and record what the copies look
/// like, so delivery can tell whether the subagent changed them.
fn copy_submodules(repo_root: &Path, worktree_root: &Path, container: &Path) -> Result<()> {
    let paths = copy_submodule_contents(repo_root, worktree_root)?;
    let baseline = SubmoduleBaseline {
        fingerprint: submodule_fingerprint(worktree_root, &paths)?,
        paths,
    };
    let path = container.join(SUBMODULE_BASELINE);
    fs::write(&path, serde_json::to_vec(&baseline)?)
        .with_context(|| format!("record submodule copies in {}", path.display()))
}

/// Copy the working trees of initialized submodules into the child checkout as
/// plain files, and return the paths of all submodules. The gitlink itself
/// stays in Git; removing `.git` means the child does not get a nested
/// repository, its hooks, or its configuration.
fn copy_submodule_contents(repo_root: &Path, worktree_root: &Path) -> Result<Vec<PathBuf>> {
    let paths = submodule_paths(repo_root)?;
    for relative in &paths {
        let source = repo_root.join(relative);
        if !source.is_dir() {
            continue;
        }
        copy_submodule_directory(&source, &worktree_root.join(relative))?;
    }
    Ok(paths)
}

#[derive(serde::Serialize, serde::Deserialize)]
struct SubmoduleBaseline {
    paths: Vec<PathBuf>,
    fingerprint: String,
}

/// Summarize the names, sizes and modification times of the files in the
/// submodule copies of a checkout. Git does not look into a gitlink's folder,
/// so this is the only way to notice that the subagent wrote there.
fn submodule_fingerprint(worktree_root: &Path, submodules: &[PathBuf]) -> Result<String> {
    let mut hasher = DefaultHasher::new();
    let mut pending = submodules
        .iter()
        .map(|relative| worktree_root.join(relative))
        .collect::<Vec<_>>();
    while let Some(directory) = pending.pop() {
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("read submodule copy {}", directory.display()));
            }
        };
        let mut paths = entries
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<std::io::Result<Vec<_>>>()
            .with_context(|| format!("read submodule copy {}", directory.display()))?;
        paths.sort();
        for path in paths {
            if is_discarded_output(&path) {
                continue;
            }
            let metadata = fs::symlink_metadata(&path)
                .with_context(|| format!("inspect submodule copy {}", path.display()))?;
            if metadata.is_dir() {
                pending.push(path);
                continue;
            }
            path.strip_prefix(worktree_root)
                .unwrap_or(&path)
                .hash(&mut hasher);
            metadata.is_symlink().hash(&mut hasher);
            metadata.len().hash(&mut hasher);
            metadata.modified()?.hash(&mut hasher);
        }
    }
    Ok(format!("{:016x}", hasher.finish()))
}

fn submodule_copies_changed(
    repo_root: &Path,
    worktree_root: &Path,
    container: &Path,
) -> Result<bool> {
    let path = container.join(SUBMODULE_BASELINE);
    let baseline = match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice::<SubmoduleBaseline>(&bytes)
            .with_context(|| format!("read submodule record {}", path.display()))?,
        // An earlier version created this checkout without a record, so only
        // a repository without submodules is known to be unchanged.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(!submodule_paths(repo_root)?.is_empty());
        }
        Err(error) => {
            return Err(error).with_context(|| format!("read submodule record {}", path.display()));
        }
    };
    Ok(submodule_fingerprint(worktree_root, &baseline.paths)? != baseline.fingerprint)
}

fn copy_submodule_directory(from: &Path, to: &Path) -> Result<()> {
    fs::create_dir_all(to)
        .with_context(|| format!("create copied submodule directory {}", to.display()))?;
    for entry in fs::read_dir(from)
        .with_context(|| format!("read submodule directory {}", from.display()))?
    {
        let entry = entry?;
        let name = entry.file_name();
        // Windows opens the device instead of a file with a reserved name.
        if name == ".git" || is_reserved_windows_name(&name.to_string_lossy()) {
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
                // A process may have kept the checkout from being deleted
                // completely when it was due.
                let _ = remove_checkout_directory(&container.join("worktree"), Instant::now());
                return None;
            }
            let manifest = Manifest::read(&container).ok()?;
            // Only the branch of a delivered subagent holds all of its work,
            // and an interrupted one may have added to its checkout since.
            // The workflow of a held one may still have steps that need it.
            if manifest.status != "completed"
                || manifest.delivered_tip.is_none()
                || manifest.state() == Some(SubagentDeliveryState::Held)
                || !manifest.checkout().is_dir()
            {
                return None;
            }
            Some(manifest)
        })
        .collect::<Vec<_>>();
    if entries.len() <= max_worktrees {
        return Ok(());
    }
    entries.sort_by_key(|manifest| manifest.updated_at_ms);
    let mut remaining = entries.len();
    for manifest in entries {
        if remaining <= max_worktrees {
            break;
        }
        let (container, worktree) = (&manifest.container, manifest.checkout());
        // Somebody uses this one, or worked in it after its delivery.
        let Ok(Some(_lease)) = manifest.lease() else {
            continue;
        };
        if !manifest.checkout_is_delivered().unwrap_or(false) {
            continue;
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
        if removed {
            let _ = fs::write(container.join(PRUNED_MARKER), b"");
        } else {
            // What cannot be deleted now is retried for the next worktree.
            let _ = remove_checkout(container, Instant::now());
        }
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
    lower == ".git"
        || lower == ".vanora"
        || lower == ".env"
        || lower.starts_with(".env.")
        || is_reserved_windows_name(&lower)
}

/// Copy ignored files listed in the repository's `.worktreeinclude` into the
/// isolated worktree. Ignored files are not part of the source snapshot, so
/// this is the only way a lane can get test fixtures or local configuration.
///
/// Symlinks, sensitive repository directories (`.git`, `.env*`, `.vanora`) and
/// names that Windows reserves are always skipped without following links.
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

fn finish_worktree(
    state: &WorkspaceState,
    retention: CheckoutRetention,
) -> Result<WorktreeDelivery> {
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
    let mut tip = branch_tip(repo_root, branch)?.unwrap_or_else(|| snapshot_commit.clone());
    // Remember the branch tip before any synthetic delivery commit so reopening
    // this worktree later can reset the branch back here and keep subsequent
    // child commits fast-forwardable.
    let child_tip = tip.clone();
    let index = container.join(DELIVERY_INDEX);
    let omitted = index_worktree(git_dir, worktree_root, &index, snapshot_commit, &tip)
        .context("include untracked subagent outputs in delivery diff")?;
    if import_problem.is_none() && index_differs(git_dir, worktree_root, &index, &tip)? {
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
    // Work the branch does not hold exists only in the checkout, which then
    // has to stay whatever happened to the subagent.
    let undelivered = if import_problem.is_some() {
        Some("its own repository has commits that could not be added to the branch".to_owned())
    } else {
        undelivered_work(
            repo_root,
            git_dir,
            worktree_root,
            container,
            snapshot_commit,
            &tip,
            &omitted,
        )
        .unwrap_or_else(|error| Some(format!("it could not be checked for other work: {error:#}")))
    };
    let manifest = Manifest::read(container).ok();
    let mut notes = String::new();
    if !omitted.is_empty() {
        notes.push_str(&format!(
            "\nnot delivered: {} ({UNSTORABLE})",
            delivery::listed(&omitted)
        ));
    }
    if let Some(manifest) = &manifest
        && !manifest.snapshot_omitted.is_empty()
    {
        notes.push_str(&format!(
            "\nnot in the source snapshot: {} ({UNSTORABLE})",
            delivery::listed(&manifest.snapshot_omitted)
        ));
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
    if diff_stat.trim().is_empty() && undelivered.is_none() {
        let status = match cleanup_worktree(repo_root, worktree_root, container, branch) {
            Ok(()) => "no file changes; isolated worktree and branch removed".to_owned(),
            // The subagent's answer does not depend on the cleanup.
            Err(error) => {
                let _ = fs::write(container.join(PRUNED_MARKER), b"");
                let problem = format!("the isolated worktree was not fully removed: {error:#}");
                let _ = write_manifest(
                    container,
                    repo_root,
                    parent_root,
                    worktree_root,
                    branch,
                    snapshot_commit,
                    "completed",
                    None,
                    Some(&problem),
                );
                format!("no file changes; {problem}")
            }
        };
        return Ok(WorktreeDelivery {
            summary: format!(
                "Workspace delivery:\nstatus: {status}{notes}\nsource snapshot: {snapshot_commit}\nNo changes were merged into the parent workspace."
            ),
            metadata: None,
            state: None,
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
    let patch = write_bounded_patch(patch_diff, &patch_path)?;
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
    let changed_paths = diff_names
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .take(120)
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let state = match retention {
        CheckoutRetention::Remove => SubagentDeliveryState::Pending,
        CheckoutRetention::UntilWorkflowCompletes => SubagentDeliveryState::Held,
        CheckoutRetention::ForResume => SubagentDeliveryState::Resumable,
    };
    // Commits that could not be added to the branch leave it incomplete.
    // Otherwise it has every change to a tracked file, even when the checkout
    // holds something that no branch can.
    let delivered_tip = import_problem.is_none().then_some(tip.as_str());
    write_manifest_with_tips(
        container,
        repo_root,
        parent_root,
        worktree_root,
        branch,
        snapshot_commit,
        "completed",
        Some(&patch),
        import_problem.as_deref().or(undelivered.as_deref()),
        Some(&child_tip),
        delivered_tip,
        Some(&DeliveryRecord {
            kept: undelivered.clone(),
            ..DeliveryRecord::new(state)
        }),
    )?;
    // The manifest now says that the branch holds everything, so a resume
    // can recreate the checkout even if this process stops while removing it.
    let path = worktree_root.display();
    let (checkout, checkout_path) = match (&undelivered, retention) {
        (Some(reason), _) => (format!("path: {path} (kept because {reason})"), true),
        (None, CheckoutRetention::ForResume) => (
            format!("path: {path} (kept so that the subagent can resume)"),
            true,
        ),
        (None, CheckoutRetention::UntilWorkflowCompletes) => (
            format!(
                "path: {path} (removed when the workflow completes, after adding what later steps changed to the branch)"
            ),
            true,
        ),
        (None, CheckoutRetention::Remove) => {
            let checkout = match remove_checkout(container, Instant::now() + CHECKOUT_REMOVAL_WAIT)
            {
                Ok(()) => "checkout: removed, since the branch holds all changes".to_owned(),
                Err(error) => {
                    log::warn!(
                        "vanora: could not remove a finished subagent's worktree yet: {error:#}"
                    );
                    format!(
                        "checkout: no longer needed, but still in use at {path}; the next worktree for this repository removes it"
                    )
                }
            };
            (checkout, false)
        }
    };
    let reference = manifest
        .as_ref()
        .map(Manifest::reference)
        .unwrap_or_default();
    let integration = match (state, delivered_tip) {
        (SubagentDeliveryState::Held, _) => {
            "integration: the workflow reports the changes when it completes".to_owned()
        }
        (_, None) => format!(
            "integration: the branch is incomplete, so copy what is needed from the worktree by hand, then discard {reference} with agent_workspaces"
        ),
        (SubagentDeliveryState::Resumable, _) => format!(
            "integration: resume {reference} to continue, or settle the partial changes with agent_workspaces"
        ),
        (_, Some(tip)) => {
            let fits = match integrate::plan(repo_root, snapshot_commit, tip, None) {
                Ok(plan) => match plan.conflicts().count() {
                    0 => "The changes merge into the current files without conflicts.".to_owned(),
                    count => format!("{count} file(s) conflict with the current files."),
                },
                Err(error) => {
                    format!("They could not be compared with the current files: {error:#}")
                }
            };
            format!(
                "integration: pending. {fits} agent_workspaces with task {reference} settles them: \"integrate\" merges them without committing and preserves uncommitted work, \"discard\" drops them, \"defer\" keeps them for later. A Git merge of the branch would include a snapshot of the parent's uncommitted work"
            )
        }
    };
    let delivery = format!(
        "Workspace delivery:\nbranch: {branch}\n{checkout}\n{integration}{notes}\nsource snapshot: {snapshot_commit}\nstatus:\n{}\ndiff summary:\n{}\nchanged paths:\n{}\nbranch commits:\n{}\ndiff artifact: {patch}\nNo changes were merged into the parent workspace. The branch and patch are available for review and integration. Known private files are missing from the worktree, but Git history still contains them. This is Git worktree isolation, not an OS sandbox; bash/process can still access the parent checkout, absolute paths, and external resources.",
        truncate_lines(&status, 80),
        truncate_lines(&diff_stat, 80),
        truncate_lines(&diff_names, 120),
        truncate_lines(&commits, 80),
    );
    Ok(WorktreeDelivery {
        summary: delivery,
        metadata: Some(WorktreeDeliveryMetadata {
            branch: branch.clone(),
            path: checkout_path.then(|| path.to_string()),
            patch,
            source_snapshot: snapshot_commit.clone(),
            changed_paths,
        }),
        state: Some(state),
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
    let output = git(repo_root)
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

/// The commit that `branch` points to, or `None` if there is no such branch.
///
/// Git lists branches with the same success whether it finds this one or not.
/// The commands that look up a single name fail with exit code 1 when the name
/// does not exist, but so does a `git` that cannot start, as on a Mac that
/// waits for its developer tools after an update.
fn branch_tip(repo_root: &Path, branch: &str) -> Result<Option<String>> {
    let reference = format!("refs/heads/{branch}");
    // Asking for the whole folder keeps the name of the branch out of what
    // `GIT_TRACE` prints.
    let folder = reference
        .rsplit_once('/')
        .map_or(reference.as_str(), |(folder, _)| folder);
    let output = git(repo_root)
        .args(["for-each-ref", "--format=%(refname) %(objectname)", folder])
        .output()
        .with_context(|| format!("run Git in {}", repo_root.display()))?;
    let tip = String::from_utf8_lossy(&output.stdout)
        .lines()
        .find_map(|line| line.strip_prefix(&reference)?.strip_prefix(' '))
        .map(str::to_owned);
    // Git skips a damaged reference with a warning that names it.
    let problem = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() || tip.is_none() && problem.contains(&reference) {
        bail!(
            "Git could not look up branch {branch} in {}: {}",
            repo_root.display(),
            problem.trim()
        );
    }
    Ok(tip)
}

/// Whether the repository still has `commit`. Git deletes one that is on no
/// branch after a while.
fn has_commit(repo_root: &Path, commit: &str) -> Result<bool> {
    // This looks only at the objects on this machine, and also succeeds when
    // it finds none.
    let found = git_text(
        repo_root,
        ["rev-parse", &format!("--disambiguate={commit}")],
    )?;
    Ok(!found.trim().is_empty())
}

/// Bring the delivery index from the source snapshot to the branch tip and
/// stage all non-ignored working-tree changes into `index` using the parent's
/// trusted Git directory, so `write-tree` and diffs cover every modified,
/// deleted, and untracked file without ever running Git inside untrusted `.git`.
/// Returns the untracked files that Git cannot store.
fn index_worktree(
    git_dir: &Path,
    worktree_root: &Path,
    index: &Path,
    snapshot_commit: &str,
    tip: &str,
) -> Result<Vec<String>> {
    let run = |args: &[&str]| worktree_git_output(git_dir, worktree_root, index, args);
    if !index.is_file() {
        run(&["read-tree", tip])?;
    } else if tip != snapshot_commit {
        // A two-way merge keeps the stat data of the files the commits did
        // not change, so Git rereads only the others.
        if run(&["read-tree", "-m", snapshot_commit, tip]).is_err() {
            run(&["read-tree", tip])?;
        }
    }
    let parents_git = || worktree_git(git_dir, worktree_root, index);
    withhold_private_files(parents_git, snapshot_commit)?;
    // With `.` as the path, Git fails if it has no files but withheld ones.
    stage_all(run, &[])
}

/// Whether the files staged in `index` differ from `commit`.
fn index_differs(git_dir: &Path, worktree_root: &Path, index: &Path, commit: &str) -> Result<bool> {
    let status = worktree_git(git_dir, worktree_root, index)
        .args(["diff-index", "--cached", "--quiet", commit])
        .status()
        .with_context(|| {
            format!(
                "check staged subagent changes over {}",
                worktree_root.display()
            )
        })?;
    match status.code() {
        Some(0) => Ok(false),
        Some(1) => Ok(true),
        code => bail!(
            "Git diff-index failed over {} with status {code:?}",
            worktree_root.display()
        ),
    }
}

/// Why the checkout holds work besides the files its delivery index
/// describes, which `tip` contains, or `None` when it can be removed.
/// `omitted` names the files that did not fit into that index.
///
/// Like delivery, this runs Git in the subagent's repository only through
/// `upload-pack` (see [`import_child_commits`]).
fn undelivered_work(
    repo_root: &Path,
    git_dir: &Path,
    worktree_root: &Path,
    container: &Path,
    snapshot_commit: &str,
    tip: &str,
    omitted: &[String],
) -> Result<Option<String>> {
    // A repository nested in the worktree is delivered as a link to a
    // commit that no other repository has, or not at all without a commit.
    let index = container.join(DELIVERY_INDEX);
    let changes = worktree_git_output(
        git_dir,
        worktree_root,
        &index,
        &[
            "diff-index",
            "--cached",
            "--raw",
            "-z",
            "--ignore-submodules=none",
            snapshot_commit,
        ],
    )?;
    // Each change is `:<old mode> <new mode> …`, followed by its path.
    if changes
        .split(|byte| *byte == 0)
        .any(|field| field.starts_with(b":") && field.get(8..14) == Some(b"160000".as_slice()))
        || omitted.iter().any(|path| path.ends_with('/'))
    {
        return Ok(Some("it contains another Git repository".to_owned()));
    }
    if omitted
        .iter()
        .any(|path| !is_discarded_output(Path::new(path)))
    {
        return Ok(Some(
            "it has files with names that Windows reserves, which Git cannot store".to_owned(),
        ));
    }
    if submodule_copies_changed(repo_root, worktree_root, container)? {
        return Ok(Some(
            "files in a Git submodule changed, and a branch cannot hold those".to_owned(),
        ));
    }
    // Only the commit the subagent had checked out was fetched. Others may
    // be on branches it made or in its stash.
    let references = git(repo_root)
        .args(["ls-remote", "--"])
        .arg(worktree_root)
        .output()
        .with_context(|| format!("list the commits in {}", worktree_root.display()))?;
    if !references.status.success() {
        bail!(
            "Git could not list the commits in {}: {}",
            worktree_root.display(),
            String::from_utf8_lossy(&references.stderr).trim()
        );
    }
    let commits = String::from_utf8_lossy(&references.stdout)
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .filter(|commit| *commit != tip && *commit != snapshot_commit)
        .map(str::to_owned)
        .collect::<std::collections::BTreeSet<_>>();
    if !commits.is_empty() {
        // Git fails when the parent repository does not have a commit. In a
        // partial clone, it would ask the server for the commit first.
        let missing = git(repo_root)
            .args(["rev-list", "--max-count=1"])
            .args(&commits)
            .args(["--not", tip, "--"])
            .env("GIT_NO_LAZY_FETCH", "1")
            .output()
            .with_context(|| format!("compare commits in {}", repo_root.display()))?;
        if !missing.status.success() || !missing.stdout.is_empty() {
            return Ok(Some(
                "its own repository has commits that are not on the branch".to_owned(),
            ));
        }
    }
    Ok(None)
}

/// Remove the checkout of `container`, which keeps its manifest and patch.
fn remove_checkout(container: &Path, deadline: Instant) -> Result<()> {
    let marker = container.join(PRUNED_MARKER);
    fs::write(&marker, b"")
        .with_context(|| format!("mark the removed worktree in {}", marker.display()))?;
    remove_checkout_directory(&container.join("worktree"), deadline)
}

/// Delete a checkout, trying again until `deadline`. The subagent's sandbox
/// and language servers exit shortly after it finishes, and Windows does not
/// delete a folder that a running process works in.
fn remove_checkout_directory(worktree_root: &Path, deadline: Instant) -> Result<()> {
    let mut pause = Duration::from_millis(20);
    loop {
        // The checkout is a standalone clone: removing the folder removes it.
        // `remove_dir_all` does not follow links out of it.
        let Err(error) = fs::remove_dir_all(worktree_root) else {
            return Ok(());
        };
        if fs::symlink_metadata(worktree_root)
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        {
            return Ok(());
        }
        if Instant::now() + pause > deadline {
            return Err(error)
                .with_context(|| format!("remove isolated worktree {}", worktree_root.display()));
        }
        std::thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_millis(320));
    }
}

fn write_bounded_patch(mut diff: Command, patch_path: &Path) -> Result<String> {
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
            "omitted (diff exceeds {} MiB; inspect the branch)",
            MAX_DELIVERY_PATCH_BYTES / (1024 * 1024)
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
    remove_checkout_directory(worktree_root, Instant::now() + CHECKOUT_REMOVAL_WAIT)?;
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
    matches!(branch_tip(repo_root, branch), Ok(Some(_)))
}

/// Whether a checkout of the repository is on the branch `branch_ref`.
fn is_checked_out(repo_root: &Path, branch_ref: &str) -> Result<bool> {
    let worktrees = git_text(repo_root, ["worktree", "list", "--porcelain"])?;
    Ok(worktrees
        .lines()
        .any(|line| line.strip_prefix("branch ") == Some(branch_ref)))
}

fn reopen_worktree_snapshot(
    container: &Path,
    expected_parent_root: &Path,
    managed_root: &Path,
) -> Result<Option<(PreparedWorktree, Option<String>)>> {
    if !container.is_dir() {
        return Ok(None);
    }
    // The manifest describes the retained checkout. Its contents must never
    // select the directory that receives the host's managed checkout access.
    let expected_repo = repository_root(expected_parent_root)?;
    let managed = canonical_path(managed_root)?;
    let expected_parent = repository_workspace_root(&managed, &expected_repo);
    let actual = canonical_path(container)?;
    if actual.parent() != Some(expected_parent.as_path()) || actual != container {
        bail!("retained worktree is outside its managed repository directory");
    }
    let manifest_path = container.join("manifest.json");
    if !manifest_path.is_file() {
        return Ok(None);
    }
    // The previous run of this subagent can still be releasing the lease.
    let deadline = Instant::now() + CHECKOUT_REMOVAL_WAIT;
    let lease = loop {
        match Lease::acquire(&container.join(OWNER_LEASE))? {
            Some(lease) => break lease,
            None if Instant::now() < deadline => {}
            None => bail!(
                "the subagent's worktree is in use: it still runs, or another session settles its changes"
            ),
        }
    };
    let bytes = match fs::read(&manifest_path) {
        Ok(bytes) => bytes,
        Err(_) => return Ok(None),
    };
    let Ok(manifest) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return Ok(None);
    };
    if is_integrated(container) {
        return Ok(None);
    }
    let field = |key: &str| manifest_field(&manifest, key).map(str::to_owned);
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
    // A marked or half-restored checkout may lack files that delivery would
    // then report as deleted, so what is left of it is never reused.
    let removed = container.join(PRUNED_MARKER).is_file()
        || field("status").as_deref() == Some(RESTORING_STATUS)
        || !worktree_root.is_dir();
    if !repo_root.is_dir() {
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
    let worktree_root = if removed {
        worktree_root
    } else {
        canonical_path(&worktree_root)
            .with_context(|| format!("resolve reopened worktree {}", worktree_root.display()))?
    };
    let container = actual;
    if repo_root != expected_repo || worktree_root != container.join("worktree") {
        bail!("retained worktree does not match its managed checkout");
    }
    let git_dir = git_directory(&repo_root)?;
    let checkout = PreparedWorktree {
        repo_root,
        git_dir,
        parent_root,
        worktree_root,
        container,
        branch,
        snapshot_commit,
        lease,
    };
    let last_child_tip = if removed {
        let Some(tip) = restorable_tip(&checkout, field("deliveredTip").as_deref())? else {
            return Ok(None);
        };
        restore_checkout(&checkout, &tip)?;
        Some(tip)
    } else {
        let last_child_tip = field("lastChildTip");
        if let Some(child_tip) = last_child_tip.as_deref() {
            return_branch(&checkout, child_tip, field("deliveredTip").as_deref())?;
        }
        last_child_tip
    };
    // Remove prior delivery artifacts so the resumed run's finalization builds
    // a clean delivery index and writes a fresh patch via `create_new(true)`.
    for stale_name in ["delivery.patch", DELIVERY_INDEX] {
        let stale = checkout.container.join(stale_name);
        if let Err(error) = fs::remove_file(&stale)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            return Err(error)
                .with_context(|| format!("remove prior delivery file {}", stale.display()));
        }
    }
    Ok(Some((checkout, last_child_tip)))
}

/// Whether the parent took everything the subagent of `container` delivered.
/// Its files may have moved on since, so a subagent that resumes continues
/// from them in a new worktree. Its old checkout would deliver the same
/// changes again, against a snapshot that is out of date.
fn is_integrated(container: &Path) -> bool {
    Manifest::read(container)
        .is_ok_and(|manifest| manifest.state() == Some(SubagentDeliveryState::Integrated))
}

/// Move the branch of a kept checkout back to `child_tip`, the subagent's own
/// last commit, so that its next ones fast-forward the branch. Delivery adds a
/// commit to the branch that the checkout does not have.
///
/// The branch is moved only from a commit that Vanora recorded. If it is at
/// another one, somebody else worked on it, and their commits would be on no
/// branch any more.
fn return_branch(
    checkout: &PreparedWorktree,
    child_tip: &str,
    delivered_tip: Option<&str>,
) -> Result<()> {
    let PreparedWorktree {
        repo_root,
        branch,
        snapshot_commit,
        ..
    } = checkout;
    let tip = branch_tip(repo_root, branch)?;
    if tip.as_deref() == Some(child_tip) {
        return Ok(());
    }
    if let Some(tip) = tip.as_deref()
        && delivered_tip != Some(tip)
        && snapshot_commit != tip
    {
        let left_at = delivered_tip.unwrap_or(child_tip);
        let commits = git_text(
            repo_root,
            [
                "log",
                "--oneline",
                "--no-decorate",
                "--no-show-signature",
                &format!("{left_at}..{tip}"),
            ],
        )
        .unwrap_or_else(|_| "(could not list the commits)".to_owned());
        let commits = if commits.trim().is_empty() {
            String::new()
        } else {
            format!(
                " Resuming would take these commits off it:\n{}\nKeep them with `git branch <name> {branch}`.",
                truncate_lines(commits.trim_end(), 20)
            )
        };
        bail!(
            "branch {branch} is not where the subagent left it.{commits} Return it with `git branch --force {branch} {left_at}` while another branch is checked out, then resume again"
        );
    }
    let branch_ref = format!("refs/heads/{branch}");
    if is_checked_out(repo_root, &branch_ref)? {
        bail!(
            "branch {branch} is checked out, and resuming the subagent moves it. Check out another branch, then resume again"
        );
    }
    // Git compares the old value while it holds the lock. An empty one means
    // that the branch must not exist.
    let old_tip = tip.as_deref().unwrap_or_default();
    git_output(repo_root, ["update-ref", &branch_ref, child_tip, old_tip])
        .context("reset subagent branch ref before reopening worktree")?;
    Ok(())
}

/// The commit to recreate a removed checkout from: its branch as it is now,
/// or `delivered_tip` if the branch was deleted, as after merging it.
///
/// `None` if delivery did not record that the branch held all of the work, or
/// Git no longer has the commit.
fn restorable_tip(
    checkout: &PreparedWorktree,
    delivered_tip: Option<&str>,
) -> Result<Option<String>> {
    let Some(delivered_tip) = delivered_tip else {
        return Ok(None);
    };
    if let Some(tip) = branch_tip(&checkout.repo_root, &checkout.branch)? {
        return Ok(Some(tip));
    }
    Ok(has_commit(&checkout.repo_root, delivered_tip)?.then(|| delivered_tip.to_owned()))
}

/// Recreate the removed checkout of a delivered subagent at `tip`. Its
/// ignored files are those a new worktree would get.
fn restore_checkout(checkout: &PreparedWorktree, tip: &str) -> Result<()> {
    let PreparedWorktree {
        repo_root,
        git_dir,
        parent_root,
        worktree_root,
        container,
        branch,
        snapshot_commit,
        lease: _,
    } = checkout;
    remove_checkout_directory(worktree_root, Instant::now() + CHECKOUT_REMOVAL_WAIT)
        .context("clear what is left of the subagent's previous worktree")?;
    // The status replaces the marker before there is a checkout: creating
    // another worktree would delete a marked one, and a restoration cut
    // short has to be redone.
    write_manifest_with_tips(
        container,
        repo_root,
        parent_root,
        worktree_root,
        branch,
        snapshot_commit,
        RESTORING_STATUS,
        None,
        Some("The removed worktree is being recreated from its branch."),
        Some(tip),
        Some(tip),
        None,
    )?;
    if let Err(error) = fs::remove_file(container.join(PRUNED_MARKER))
        && error.kind() != std::io::ErrorKind::NotFound
    {
        return Err(error).context("unmark the removed worktree");
    }
    if branch_tip(repo_root, branch)?.is_none() {
        let branch_ref = format!("refs/heads/{branch}");
        git_output(repo_root, ["update-ref", &branch_ref, tip, ""])
            .context("recreate the subagent's branch")?;
    }
    let restored = create_child_checkout(
        repo_root,
        git_dir,
        worktree_root,
        &container.join(DELIVERY_INDEX),
        branch,
        tip,
        snapshot_commit,
    )
    .map_err(|error| explain_partial_clone(repo_root, error))
    .and_then(|()| secure_directory(worktree_root))
    .and_then(|()| copy_included_files(repo_root, worktree_root))
    .and_then(|()| copy_submodules(repo_root, worktree_root, container));
    if restored.is_err() {
        let _ = fs::remove_dir_all(worktree_root);
    }
    restored.context("recreate the subagent's worktree from its branch")
}

fn manifest_field<'a>(manifest: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    manifest
        .get(key)
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.trim().is_empty())
}

fn apply_pruned_delivery_patch(worktree_root: &Path, patch_path: &Path) -> Result<()> {
    let contents = fs::read_to_string(patch_path)
        .with_context(|| format!("read pruned delivery patch {}", patch_path.display()))?;
    if contents.trim().is_empty() {
        return Ok(());
    }
    let output = git(worktree_root)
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
    // The checkout has work that a resume can continue and deliver.
    let unfinished = matches!(status, "interrupted" | "delivery_failed")
        .then(|| DeliveryRecord::new(SubagentDeliveryState::Resumable));
    write_manifest_with_tips(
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
        None,
        unfinished.as_ref(),
    )
}

/// `last_child_tip` is the subagent's own last commit, where its checkout
/// stands. `delivered_tip` is the commit that also has what it left
/// uncommitted, from which a removed checkout can be recreated. `delivery`
/// says what became of that work, and why the checkout holds more than the
/// commit if it does. The caller holds the container's lease.
#[allow(clippy::too_many_arguments)]
fn write_manifest_with_tips(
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
    delivered_tip: Option<&str>,
    delivery: Option<&DeliveryRecord>,
) -> Result<()> {
    let mut value = serde_json::json!({
        "version": 2,
        "leased": true,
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
    if let Some(delivered_tip) = delivered_tip {
        value["deliveredTip"] = serde_json::Value::String(delivered_tip.to_owned());
    }
    if let Some(delivery) = delivery {
        value["delivery"] = serde_json::to_value(delivery)?;
    }
    // Whose changes these are, and what their snapshot lacks, does not depend
    // on how far the subagent got.
    if let Ok(previous) = Manifest::read(container) {
        if let Some(owner) = previous.owner {
            value["owner"] = serde_json::to_value(owner)?;
        }
        value["snapshotOmitted"] = previous.snapshot_omitted.into();
    }
    delivery::write_value(container, &value)
}

pub(crate) fn list_managed_workspaces(managed_root: &Path) -> String {
    let mut rows = Vec::new();
    let mut settled = 0;
    for container in delivery::containers(managed_root) {
        let manifest_path = container.join("manifest.json");
        if !manifest_path.is_file() {
            continue;
        }
        let manifest = match Manifest::read(&container) {
            Ok(manifest) => manifest,
            Err(error) => {
                rows.push(format!("manifest unreadable: {error:#}"));
                continue;
            }
        };
        let record = manifest.record();
        if record
            .as_ref()
            .is_some_and(|record| record.state.is_settled())
        {
            settled += 1;
            continue;
        }
        let mut row = format!("task: {}\n", manifest.reference());
        if let Some(owner) = &manifest.owner {
            row.push_str(&format!("assignment: {}: {}\n", owner.agent, owner.task));
        }
        if let Some(record) = &record {
            row.push_str(&format!("changes: {}", record.state.as_str()));
            for note in [&record.reason, &record.kept].into_iter().flatten() {
                row.push_str(&format!(" ({note})"));
            }
            row.push('\n');
        }
        let checkout = manifest.checkout();
        row.push_str(&format!(
            "status: {}\nbranch: {}\npath: {}\nrecovery: {}\nrepository: {}\nsource snapshot: {}\npatch: {}\nmanifest: {}\ndetails: {}",
            manifest.status,
            manifest.branch,
            checkout.display(),
            recovery_summary(&manifest.repository, &checkout, &manifest.branch),
            manifest.repository.display(),
            manifest.source_snapshot,
            manifest.patch.as_deref().unwrap_or("(not produced)"),
            manifest_path.display(),
            manifest.details.as_deref().unwrap_or("(none)"),
        ));
        rows.push(row);
    }
    let mut output = if rows.is_empty() {
        "No subagent changes or worktrees are waiting to be settled.".to_owned()
    } else {
        format!(
            "Persisted isolated subagent workspaces ({}):\n\n{}\n\nNo workspace is merged automatically. Git worktree isolation is not an OS sandbox; Bash/process can access Git history, the parent checkout, absolute paths, and external resources.",
            rows.len(),
            rows.join("\n\n---\n\n")
        )
    };
    if settled > 0 {
        output.push_str(&format!(
            "\n{settled} settled delivery record(s) keep a patch until they expire."
        ));
    }
    output
}

/// Git for the repository that contains `directory`, whichever one Vanora's
/// own environment names. Every Git command for a subagent's workspace starts
/// here. A folder that only looks like a bare repository is not one to use,
/// because a sandboxed command can write its configuration.
fn git_within(directory: &Path) -> Command {
    let mut command = Command::new("git");
    for name in REDIRECTING_GIT_VARIABLES {
        command.env_remove(name);
    }
    command
        .args(["-c", "safe.bareRepository=explicit", "-C"])
        .arg(directory);
    command
}

/// Git for the repository at `root` and no other: when that one is damaged,
/// Git would otherwise go on to a repository that contains it.
fn git(root: &Path) -> Command {
    let mut command = git_within(root);
    if let Some(parent) = root.parent() {
        command.env("GIT_CEILING_DIRECTORIES", parent);
    }
    command
}

fn git_text<const N: usize>(root: &Path, args: [&str; N]) -> Result<String> {
    String::from_utf8(git_output(root, args)?).context("Git returned a non-UTF-8 value")
}

fn git_output<const N: usize>(root: &Path, args: [&str; N]) -> Result<Vec<u8>> {
    checked_output(git(root).args(args), root)
}

fn checked_output(command: &mut Command, root: &Path) -> Result<Vec<u8>> {
    let output = command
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
    let output = git(root)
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

    mod settling;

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
    /// untracked files at the top level and in `sub/dir`, a private `.env`, and
    /// a private key that the next commit will no longer track.
    fn dirty_repository() -> (tempfile::TempDir, PathBuf, String) {
        let directory = tempfile::tempdir().unwrap();
        let root = canonical_path(directory.path()).unwrap();
        run_git(&root, &["init", "--quiet"]);
        fs::create_dir_all(root.join("sub").join("dir")).unwrap();
        fs::write(root.join("top.txt"), "top\n").unwrap();
        fs::write(root.join("sub").join("dir").join("inner.txt"), "inner\n").unwrap();
        fs::write(root.join("server.key"), "key\n").unwrap();
        run_git(&root, &["add", "--all"]);
        run_git(&root, &["commit", "--quiet", "--message", "base"]);
        run_git(&root, &["rm", "--quiet", "--cached", "server.key"]);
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
        fs::write(root.join("server.key"), "key changed\n").unwrap();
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
        create_dirty_snapshot(root, head, &index, &scope).unwrap().0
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
            "an untracked private file stays out of the snapshot"
        );
        assert_eq!(blob(&root, &commit, "server.key"), "key\n");
        assert_eq!(
            run_git(&root, &["status", "--porcelain", "--", "top.txt"]).trim(),
            "M top.txt",
            "the parent's own index is untouched"
        );
    }

    #[test]
    fn managed_root_in_the_temporary_directory_is_refused() {
        let repository_root = canonical_path(Path::new(env!("CARGO_MANIFEST_DIR"))).unwrap();
        let name = format!("vanora-subagent-test-{}", next_workspace_id());
        let spellings = [
            std::env::temp_dir().join(&name),
            #[cfg(windows)]
            PathBuf::from(format!(
                r"\\?\{}",
                canonical_path(&std::env::temp_dir())
                    .unwrap()
                    .join(&name)
                    .display()
            )),
        ];

        for managed_root in spellings {
            prepare_managed_root(&managed_root, &repository_root).unwrap_err();
            assert!(!managed_root.exists());
        }
    }

    #[tokio::test]
    async fn task_working_directory_maps_into_the_worktree() {
        let Some(scratch) = ScratchDirectory::new() else {
            eprintln!("skipped: the build's target folder is in the temporary folder");
            return;
        };
        let repo = committed_repository(&scratch.0);
        let managed = scratch.0.join("managed");
        let isolated = prepare_for(&repo, &managed).await;
        let worktree_root = isolated.worktree_root().to_path_buf();

        let (root, _) = isolated.task_workspace(None).await.unwrap();
        assert_eq!(root, worktree_root);
        let (relative, _) = isolated
            .task_workspace(Some(Path::new("sub/dir")))
            .await
            .unwrap();
        assert_eq!(relative, worktree_root.join("sub").join("dir"));
        let (absolute, _) = isolated
            .task_workspace(Some(&repo.join("sub").join("dir")))
            .await
            .unwrap();
        assert_eq!(absolute, worktree_root.join("sub").join("dir"));

        // Created by an earlier task in a chain; absent from the parent.
        fs::create_dir_all(worktree_root.join("generated")).unwrap();
        let (generated, _) = isolated
            .task_workspace(Some(Path::new("generated")))
            .await
            .unwrap();
        assert_eq!(generated, worktree_root.join("generated"));

        assert!(
            isolated
                .task_workspace(Some(Path::new("..")))
                .await
                .is_err()
        );
        let _ = isolated.finish_delivery(CheckoutRetention::Remove).await;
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
            let _ = isolated.finish_delivery(CheckoutRetention::Remove).await;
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

    /// Git sets these variables for hooks and aliases, and a Core that one of
    /// those started keeps them. They apply to a whole process, so the subagent
    /// runs in one of its own.
    #[tokio::test]
    async fn an_inherited_git_environment_does_not_reach_another_repository() {
        const REPOSITORY: &str = "VANORA_TEST_SUBAGENT_REPOSITORY";
        if let Some(repo) = std::env::var_os(REPOSITORY).map(PathBuf::from) {
            let executor: std::sync::Arc<dyn ToolCommandExecutor> = std::sync::Arc::new(
                crate::runtime::tool_command::LocalToolCommandExecutor::default(),
            );
            let isolated = IsolatedSubagentWorkspace::prepare(
                &repo,
                &ToolWorkspace::local(&repo).unwrap(),
                &executor,
                &repo.with_file_name("managed"),
            )
            .await
            .unwrap();
            let worktree = isolated.worktree_root().to_path_buf();
            fs::write(worktree.join("top.txt"), "subagent\n").unwrap();
            let staged = isolated
                .command_executor()
                .execute(ToolCommandRequest {
                    command: "git add top.txt".to_owned(),
                    working_directory: ToolPath::new(worktree.to_string_lossy().into_owned()),
                    timeout: None,
                    sandbox_permissions: Default::default(),
                })
                .await
                .unwrap();
            assert_eq!(staged.exit_code, Some(0), "{staged:?}");
            isolated
                .finish_delivery(CheckoutRetention::Remove)
                .await
                .unwrap();
            return;
        }

        let Some(scratch) = ScratchDirectory::new() else {
            eprintln!("skipped: the build's target folder is in the temporary folder");
            return;
        };
        let repo = committed_repository(&scratch.0);
        let other = scratch.0.join("other");
        fs::create_dir_all(&other).unwrap();
        run_git(&other, &["init", "--quiet"]);
        fs::write(other.join("file.txt"), "committed\n").unwrap();
        run_git(&other, &["add", "--all"]);
        run_git(&other, &["commit", "--quiet", "--message", "other"]);
        run_git(
            &other,
            &["remote", "add", "origin", "https://example.invalid"],
        );
        fs::write(other.join("file.txt"), "staged\n").unwrap();
        run_git(&other, &["add", "--all"]);
        let state = || {
            [
                run_git(&other, &["remote"]),
                run_git(&other, &["status", "--porcelain"]),
                run_git(&other, &["for-each-ref"]),
            ]
        };
        let before = state();

        let output = Command::new(std::env::current_exe().unwrap())
            .arg("an_inherited_git_environment_does_not_reach_another_repository")
            .env(REPOSITORY, &repo)
            .env("GIT_DIR", other.join(".git"))
            .env("GIT_INDEX_FILE", other.join(".git").join("index"))
            .env("GIT_PREFIX", "")
            .output()
            .unwrap();

        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(state(), before);
        let branches = ["branch", "--list", "vanora/*", "--format=%(refname:short)"];
        let branch = run_git(&repo, &branches);
        assert_eq!(
            run_git(&repo, &["show", &format!("{}:top.txt", branch.trim())]),
            "subagent\n"
        );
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
        isolated
            .finish_delivery(CheckoutRetention::Remove)
            .await
            .unwrap();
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
        let container = isolated.container_path().to_path_buf();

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

        let delivery = isolated
            .finish_delivery(CheckoutRetention::Remove)
            .await
            .unwrap();

        // The branch and patch hold the work, so the clone does not stay.
        assert!(!worktree.exists());
        let metadata = delivery.metadata.unwrap();
        assert_eq!((metadata.branch, metadata.path), (branch.clone(), None));
        assert_eq!(
            run_git(&repo, &["rev-parse", &format!("{branch}^")]),
            child_head,
            "delivery preserves the child commit as the parent of the final commit"
        );
        assert_eq!(
            run_git(&repo, &["log", "-1", "--format=%s", &branch]).trim(),
            "Subagent changes"
        );
        assert_eq!(
            run_git(&repo, &["show", &format!("{branch}:sub/dir/inner.txt")]),
            "uncommitted\n"
        );
        assert_eq!(
            run_git(&repo, &["show", &format!("{branch}:untracked.txt")]),
            "new\n"
        );
        let changed = run_git(
            &repo,
            &["diff", "--name-only", &format!("{snapshot}..{branch}")],
        );
        for path in ["top.txt", "sub/dir/inner.txt", "untracked.txt"] {
            assert!(
                changed.lines().any(|line| line == path),
                "{path}: {changed}"
            );
        }
        // The patch applies to the source snapshot.
        let patch = container.join("delivery.patch");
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

    /// Resuming is the only path that needs a checkout delivery removed.
    #[tokio::test]
    async fn a_follow_up_continues_in_the_removed_checkout_after_the_branch_was_merged() {
        let Some(scratch) = ScratchDirectory::new() else {
            eprintln!("skipped: the build's target folder is in the temporary folder");
            return;
        };
        let repo = committed_repository(&scratch.0);
        // The developer's own Git settings do not decide the line endings.
        run_git(&repo, &["config", "core.autocrlf", "false"]);
        let managed = scratch.0.join("managed");
        let isolated = prepare_for(&repo, &managed).await;
        let worktree = isolated.worktree_root().to_path_buf();
        let branch = branch_of(&isolated);
        let container = isolated.container_path().to_path_buf();
        fs::write(worktree.join("top.txt"), "first\n").unwrap();
        fs::write(worktree.join("added.txt"), "first\n").unwrap();
        isolated
            .finish_delivery(CheckoutRetention::Remove)
            .await
            .unwrap();
        assert!(!worktree.exists());
        // The parent integrates the work, so the patch no longer applies to
        // it, and deletes the branch.
        run_git(&repo, &["merge", "--quiet", "--ff-only", &branch]);
        run_git(&repo, &["branch", "--quiet", "-D", &branch]);

        let (executor, _) = recording_executor(false);
        let workspace = ToolWorkspace::local(&repo).unwrap();
        let resumed = IsolatedSubagentWorkspace::reopen_or_prepare(
            Some(&container),
            &repo,
            &workspace,
            &executor,
            &managed,
        )
        .await
        .unwrap();

        assert_eq!(resumed.worktree_root(), worktree);
        assert_eq!(
            fs::read_to_string(worktree.join("added.txt")).unwrap(),
            "first\n"
        );
        assert_eq!(run_git(&worktree, &["status", "--porcelain"]), "");
        // Creating other worktrees meanwhile leaves the reopened one alone.
        prepare_managed_root(&managed, &repo).unwrap();
        fs::write(worktree.join("top.txt"), "second\n").unwrap();
        resumed
            .finish_delivery(CheckoutRetention::Remove)
            .await
            .unwrap();

        assert!(!worktree.exists());
        assert_eq!(
            run_git(&repo, &["show", &format!("{branch}:top.txt")]),
            "second\n"
        );
        // The delivery describes both rounds, not only the follow-up.
        let patch = fs::read_to_string(container.join("delivery.patch")).unwrap();
        assert!(
            patch.contains("+second") && patch.contains("added.txt"),
            "{patch}"
        );
    }

    /// Delivery reads only the files Git tracks and the commit the subagent
    /// checked out. Anything else is lost with the checkout.
    #[tokio::test]
    async fn a_checkout_stays_while_it_holds_work_the_branch_does_not() {
        fn edit_submodule(worktree: &Path) {
            fs::write(worktree.join("vendor/dep/file.txt"), "patched\n").unwrap();
        }
        fn stash_a_change(worktree: &Path) {
            fs::write(worktree.join("top.txt"), "stashed\n").unwrap();
            run_git(worktree, &["stash", "--quiet"]);
        }
        fn start_a_repository(worktree: &Path) {
            start_repository(&worktree.join("nested"));
        }
        for leave_work in [edit_submodule, stash_a_change, start_a_repository] {
            let Some(scratch) = ScratchDirectory::new() else {
                eprintln!("skipped: the build's target folder is in the temporary folder");
                return;
            };
            let repo = committed_repository(&scratch.0);
            let head = run_git(&repo, &["rev-parse", "HEAD"]);
            let gitlink = format!("160000,{},vendor/dep", head.trim());
            run_git(&repo, &["update-index", "--add", "--cacheinfo", &gitlink]);
            run_git(&repo, &["commit", "--quiet", "--message", "submodule"]);
            fs::create_dir_all(repo.join("vendor/dep")).unwrap();
            fs::write(repo.join("vendor/dep/file.txt"), "dependency\n").unwrap();
            let managed = scratch.0.join("managed");

            for tracked_change in [false, true] {
                let isolated = prepare_for(&repo, &managed).await;
                let worktree = isolated.worktree_root().to_path_buf();
                leave_work(&worktree);
                if tracked_change {
                    fs::write(worktree.join("added.txt"), "delivered\n").unwrap();
                }
                let delivery = isolated
                    .finish_delivery(CheckoutRetention::Remove)
                    .await
                    .unwrap();
                assert!(worktree.is_dir(), "{}", delivery.summary);
                assert_eq!(
                    delivery.metadata.unwrap().path,
                    Some(worktree.display().to_string())
                );
            }

            // The submodule copy alone is no reason to keep a checkout.
            let isolated = prepare_for(&repo, &managed).await;
            let worktree = isolated.worktree_root().to_path_buf();
            fs::write(worktree.join("added.txt"), "delivered\n").unwrap();
            isolated
                .finish_delivery(CheckoutRetention::Remove)
                .await
                .unwrap();
            assert!(!worktree.exists());
        }
    }

    /// A repository at `path` with a file but without a commit.
    fn start_repository(path: &Path) {
        fs::create_dir_all(path).unwrap();
        run_git(path, &["init", "--quiet"]);
        fs::write(path.join("file.txt"), "nested\n").unwrap();
    }

    /// Git refuses to stage anything when it meets one file that it cannot
    /// store.
    #[tokio::test]
    async fn files_that_git_cannot_store_are_named_and_hold_nothing_else_back() {
        let Some(scratch) = ScratchDirectory::new() else {
            eprintln!("skipped: the build's target folder is in the temporary folder");
            return;
        };
        let repo = committed_repository(&scratch.0);
        let managed = scratch.0.join("managed");
        // Only a path like this reaches a file with a reserved name.
        #[cfg(windows)]
        let write_reserved = |path: PathBuf| {
            fs::write(format!(r"\\?\{}", path.display()), "not a device\n").unwrap();
        };
        start_repository(&repo.join("prototype"));
        #[cfg(windows)]
        write_reserved(repo.join("sub").join("nul"));
        fs::write(repo.join("new.txt"), "new\n").unwrap();

        let isolated = prepare_for(&repo, &managed).await;
        let worktree = isolated.worktree_root().to_path_buf();
        let branch = branch_of(&isolated);
        assert!(worktree.join("new.txt").is_file());
        start_repository(&worktree.join("sub").join("experiment"));
        #[cfg(windows)]
        write_reserved(worktree.join("aux.c"));
        fs::write(worktree.join("top.txt"), "changed\n").unwrap();
        let delivery = isolated
            .finish_delivery(CheckoutRetention::Remove)
            .await
            .unwrap()
            .summary;

        let mut omitted = vec!["prototype/", "sub/experiment/"];
        if cfg!(windows) {
            omitted.extend(["sub/nul", "aux.c"]);
        }
        for path in omitted {
            assert!(delivery.contains(path), "{path}: {delivery}");
        }
        assert_eq!(
            run_git(&repo, &["show", &format!("{branch}:top.txt")]),
            "changed\n"
        );
        assert!(
            worktree.join("sub/experiment/file.txt").is_file(),
            "it exists only in the checkout: {delivery}"
        );

        // Nobody misses what a command sent to `nul`.
        #[cfg(windows)]
        {
            let isolated = prepare_for(&repo, &managed).await;
            let worktree = isolated.worktree_root().to_path_buf();
            write_reserved(worktree.join("nul"));
            fs::write(worktree.join("top.txt"), "changed\n").unwrap();
            isolated
                .finish_delivery(CheckoutRetention::Remove)
                .await
                .unwrap();
            assert!(!worktree.exists());
        }
    }

    /// Git refuses to copy the history of a partial clone, which has old file
    /// versions only on its server.
    #[tokio::test]
    async fn a_partial_clone_can_start_and_resume_subagents() {
        let Some(scratch) = ScratchDirectory::new() else {
            eprintln!("skipped: the build's target folder is in the temporary folder");
            return;
        };
        let server = committed_repository(&scratch.0);
        fs::write(server.join("top.txt"), "second version\n").unwrap();
        run_git(
            &server,
            &["commit", "--quiet", "--all", "--message", "second"],
        );
        run_git(&server, &["config", "uploadpack.allowFilter", "true"]);
        run_git(
            &server,
            &["config", "uploadpack.allowAnySHA1InWant", "true"],
        );
        let url = format!(
            "file:///{}",
            server
                .to_string_lossy()
                .replace('\\', "/")
                .trim_start_matches('/')
        );
        run_git(
            &scratch.0,
            &["clone", "--quiet", "--filter=blob:none", &url, "partial"],
        );
        // What the child needs is on this machine, so it works offline.
        fs::rename(&server, scratch.0.join("offline")).unwrap();
        let repo = scratch.0.join("partial");
        let managed = scratch.0.join("managed");

        let isolated = prepare_for(&repo, &managed).await;
        let worktree = isolated.worktree_root().to_path_buf();
        let branch = branch_of(&isolated);
        let container = isolated.container_path().to_path_buf();
        assert_eq!(
            run_git(&worktree, &["log", "--format=%s"]),
            "Vanora isolated subagent source snapshot\nsecond\n"
        );
        fs::write(worktree.join("top.txt"), "child\n").unwrap();
        run_git(
            &worktree,
            &["commit", "--quiet", "--all", "--message", "child commit"],
        );
        fs::write(worktree.join("added.txt"), "added\n").unwrap();
        isolated
            .finish_delivery(CheckoutRetention::Remove)
            .await
            .unwrap();
        assert!(!worktree.exists());

        let (executor, _) = recording_executor(false);
        let workspace = ToolWorkspace::local(&repo).unwrap();
        let resumed = IsolatedSubagentWorkspace::reopen_or_prepare(
            Some(&container),
            &repo,
            &workspace,
            &executor,
            &managed,
        )
        .await
        .unwrap();
        assert_eq!(resumed.worktree_root(), worktree);
        fs::write(worktree.join("top.txt"), "resumed\n").unwrap();
        run_git(
            &worktree,
            &["commit", "--quiet", "--all", "--message", "resumed commit"],
        );
        resumed
            .finish_delivery(CheckoutRetention::Remove)
            .await
            .unwrap();

        // The branch continues the parent's whole history.
        assert_eq!(
            run_git(&repo, &["log", "--format=%s", &branch]),
            "resumed commit\nSubagent changes\nchild commit\nVanora isolated subagent source snapshot\nsecond\nbase\n"
        );
        let plan = Manifest::read(&container).unwrap().plan(None).unwrap();
        assert_eq!(plan.files.len(), 2, "{plan:?}");
        assert_eq!(plan.conflicts().count(), 0, "{plan:?}");
    }

    #[tokio::test]
    async fn resuming_does_not_take_commits_of_others_off_the_branch() {
        let Some(scratch) = ScratchDirectory::new() else {
            eprintln!("skipped: the build's target folder is in the temporary folder");
            return;
        };
        let repo = committed_repository(&scratch.0);
        let managed = scratch.0.join("managed");
        let isolated = prepare_for(&repo, &managed).await;
        let worktree = isolated.worktree_root().to_path_buf();
        let branch = branch_of(&isolated);
        let container = isolated.container_path().to_path_buf();
        fs::write(worktree.join("top.txt"), "subagent\n").unwrap();
        isolated
            .finish_delivery(CheckoutRetention::ForResume)
            .await
            .unwrap();
        let delivered = run_git(&repo, &["rev-parse", &branch]);
        // The user goes on with the branch in a checkout of their own.
        let own = scratch.0.join("own");
        run_git(
            &repo,
            &[
                "worktree",
                "add",
                "--quiet",
                &own.to_string_lossy(),
                &branch,
            ],
        );
        fs::write(own.join("mine.txt"), "mine\n").unwrap();
        run_git(&own, &["add", "--all"]);
        run_git(
            &own,
            &["commit", "--quiet", "--message", "work of the user"],
        );
        let continued = run_git(&repo, &["rev-parse", &branch]);
        let resume = async || {
            let (executor, _) = recording_executor(false);
            let workspace = ToolWorkspace::local(&repo).unwrap();
            IsolatedSubagentWorkspace::reopen_or_prepare(
                Some(&container),
                &repo,
                &workspace,
                &executor,
                &managed,
            )
            .await
        };

        let error = resume().await.err().expect("the branch has other commits");

        assert!(
            format!("{error:#}").contains("work of the user"),
            "{error:#}"
        );
        assert_eq!(run_git(&repo, &["rev-parse", &branch]), continued);

        run_git(&own, &["checkout", "--quiet", "-b", "mine"]);
        run_git(
            &repo,
            &["branch", "--quiet", "--force", &branch, delivered.trim()],
        );
        let resumed = resume().await.unwrap();
        assert_eq!(resumed.worktree_root(), worktree);
        fs::write(worktree.join("top.txt"), "resumed\n").unwrap();
        resumed
            .finish_delivery(CheckoutRetention::Remove)
            .await
            .unwrap();
        assert_eq!(
            run_git(&repo, &["show", &format!("{branch}:top.txt")]),
            "resumed\n"
        );
    }

    /// A subagent does not get private files that the project tracks. Git must
    /// not take that for a deletion, neither in the checkout nor in a merge.
    #[tokio::test]
    async fn private_files_stay_out_of_the_checkout_and_survive_a_git_merge() {
        let Some(scratch) = ScratchDirectory::new() else {
            eprintln!("skipped: the build's target folder is in the temporary folder");
            return;
        };
        let repo = committed_repository(&scratch.0);
        let managed = scratch.0.join("managed");
        run_git(&repo, &["config", "core.autocrlf", "false"]);
        fs::create_dir_all(repo.join("certs")).unwrap();
        for path in [".env.example", "certs/test.pem", "server.key"] {
            fs::write(repo.join(path), "private\n").unwrap();
        }
        run_git(&repo, &["add", "--all"]);
        run_git(&repo, &["commit", "--quiet", "--message", "private"]);
        fs::write(repo.join(".env.example"), "not committed\n").unwrap();
        let isolated = prepare_for(&repo, &managed).await;
        let worktree = isolated.worktree_root().to_path_buf();
        let branch = branch_of(&isolated);
        let container = isolated.container_path().to_path_buf();
        assert!(!worktree.join(".env.example").exists());
        assert!(!worktree.join("certs").exists());
        assert!(!worktree.join("server.key").exists());
        assert_eq!(run_git(&worktree, &["status", "--porcelain"]), "");
        fs::write(worktree.join("top.txt"), "changed\n").unwrap();
        run_git(&worktree, &["add", "--all"]);
        run_git(&worktree, &["commit", "--quiet", "--message", "child"]);
        // What the subagent writes there itself is part of its work.
        fs::write(worktree.join("server.key"), "from the subagent\n").unwrap();
        isolated
            .finish_delivery(CheckoutRetention::Remove)
            .await
            .unwrap();

        let (executor, _) = recording_executor(false);
        let workspace = ToolWorkspace::local(&repo).unwrap();
        let resumed = IsolatedSubagentWorkspace::reopen_or_prepare(
            Some(&container),
            &repo,
            &workspace,
            &executor,
            &managed,
        )
        .await
        .unwrap();
        assert!(!worktree.join(".env.example").exists());
        assert!(!worktree.join("certs").exists());
        assert_eq!(
            fs::read_to_string(worktree.join("server.key")).unwrap(),
            "from the subagent\n"
        );
        resumed
            .finish_delivery(CheckoutRetention::Remove)
            .await
            .unwrap();

        run_git(&repo, &["merge", "--quiet", "--ff-only", &branch]);
        for (path, content) in [
            ("top.txt", "changed\n"),
            (".env.example", "not committed\n"),
            ("certs/test.pem", "private\n"),
            ("server.key", "from the subagent\n"),
        ] {
            assert_eq!(fs::read_to_string(repo.join(path)).unwrap(), content);
        }
    }

    #[tokio::test]
    async fn a_completed_workflow_puts_what_later_steps_changed_on_the_branches() {
        let Some(scratch) = ScratchDirectory::new() else {
            eprintln!("skipped: the build's target folder is in the temporary folder");
            return;
        };
        let repo = committed_repository(&scratch.0);
        let managed = scratch.0.join("managed");
        run_git(&repo, &["config", "core.autocrlf", "false"]);
        let mut worktrees = Vec::new();
        let mut containers = Vec::new();
        let mut branches = Vec::new();
        for _ in 0..2 {
            let isolated = prepare_for(&repo, &managed).await;
            let worktree = isolated.worktree_root().to_path_buf();
            branches.push(branch_of(&isolated));
            containers.push(isolated.container_path().to_path_buf());
            fs::write(worktree.join("top.txt"), "delivered\n").unwrap();
            isolated
                .finish_delivery(CheckoutRetention::UntilWorkflowCompletes)
                .await
                .unwrap();
            assert!(worktree.is_dir(), "later steps can work in the checkout");
            worktrees.push(worktree);
        }
        // A repair step edits the first checkout after its delivery.
        fs::write(worktrees[0].join("top.txt"), "repaired\n").unwrap();

        let released = delivery::release_held(&containers);

        assert_eq!(released.len(), 2);
        for (index, expected) in ["repaired\n", "delivered\n"].into_iter().enumerate() {
            assert_eq!(
                released[index].state(),
                Some(SubagentDeliveryState::Pending),
                "the parent settles the changes now"
            );
            let file = format!("{}:top.txt", branches[index]);
            assert_eq!(run_git(&repo, &["show", &file]), expected);
            assert!(!worktrees[index].exists());
        }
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
        let container = isolated.container_path().to_path_buf();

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

        isolated
            .finish_delivery(CheckoutRetention::Remove)
            .await
            .unwrap();

        assert_eq!(run_git(&repo, &["rev-parse", &branch]).trim(), snapshot);
        let patch = fs::read_to_string(container.join("delivery.patch")).unwrap();
        assert!(
            patch.contains("top.txt") && patch.contains("+amended"),
            "the files are still delivered: {patch}"
        );
        assert!(
            worktree.is_dir(),
            "the rewritten commits exist only in the checkout"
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

        let delivery = isolated
            .finish_delivery(CheckoutRetention::Remove)
            .await
            .unwrap()
            .summary;

        assert!(
            !marker.exists(),
            "delivery ran Git configuration from the subagent's worktree:\n{delivery}"
        );
        assert!(delivery.contains("top.txt"), "{delivery}");
        assert!(
            nested.join("file.txt").is_file(),
            "the nested repository's commit exists only in the checkout:\n{delivery}"
        );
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

        let delivery = isolated
            .finish_delivery(CheckoutRetention::Remove)
            .await
            .unwrap()
            .summary;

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
    }

    #[tokio::test]
    async fn prepare_managed_root_prunes_oldest_completed_worktrees_at_repo_hash_depth() {
        fn copy_directory(from: &Path, to: &Path) {
            fs::create_dir_all(to).unwrap();
            for entry in fs::read_dir(from).unwrap() {
                let entry = entry.unwrap();
                let target = to.join(entry.file_name());
                if entry.file_type().unwrap().is_dir() {
                    copy_directory(&entry.path(), &target);
                } else {
                    fs::copy(entry.path(), target).unwrap();
                }
            }
        }

        let Some(scratch) = ScratchDirectory::new() else {
            eprintln!("skipped: the build's target folder is in the temporary folder");
            return;
        };
        let repo = committed_repository(&scratch.0);
        let managed = scratch.0.join("managed");
        // A subagent that stopped early and whose branch has all of its work.
        let isolated = prepare_for(&repo, &managed).await;
        let delivered = isolated.container_path().to_path_buf();
        fs::write(isolated.worktree_root().join("top.txt"), "changed\n").unwrap();
        isolated
            .finish_delivery(CheckoutRetention::ForResume)
            .await
            .unwrap();
        let repo_bucket = delivered.parent().unwrap().to_path_buf();

        let total = MAX_RETAINED_WORKTREES + 2;
        let edited = 1;
        for index in 0..total {
            let container = repo_bucket.join(format!("run-{index:02}"));
            copy_directory(&delivered, &container);
            delivery::update(&container, |manifest| {
                manifest["updatedAtMs"] = ((index as u64 + 1) * 1000).into();
                Ok(())
            })
            .unwrap();
        }
        fs::remove_dir_all(&delivered).unwrap();
        // Somebody worked in this one after its delivery.
        let edited_worktree = repo_bucket.join(format!("run-{edited:02}/worktree"));
        fs::write(edited_worktree.join("top.txt"), "changed again\n").unwrap();
        // A process kept this checkout from being deleted when it was due.
        let leftover = repo_bucket.join("leftover");
        fs::create_dir_all(leftover.join("worktree/target")).unwrap();
        fs::write(leftover.join(PRUNED_MARKER), "").unwrap();

        prepare_managed_root(&managed, &repo).unwrap();

        assert!(!leftover.join("worktree").exists());

        // prepare_managed_root retains MAX_RETAINED_WORKTREES - 1 checkouts so
        // the newly created worktree stays within MAX_RETAINED_WORKTREES. The
        // edited one is skipped, so the next oldest goes in its place.
        let expected_pruned = total - MAX_RETAINED_WORKTREES.saturating_sub(1);
        for index in 0..total {
            let container = repo_bucket.join(format!("run-{index:02}"));
            let worktree = container.join("worktree");
            if index <= expected_pruned && index != edited {
                assert!(
                    !worktree.exists(),
                    "oldest worktree {index} should be pruned"
                );
            } else {
                assert!(worktree.exists(), "newer worktree {index} should remain");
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

    /// The call that starts a build returns long before the build ends.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_third_build_waits_until_one_of_two_has_ended() {
        let directory = tempfile::tempdir().unwrap();
        let guard = GuardedToolCommandExecutor {
            worktree_root: directory.path().to_path_buf(),
            ..guard()
        };
        let start = |command: &str| {
            guard.start_session(ToolCommandSessionStart {
                command: command.to_owned(),
                working_directory: ToolPath::new(directory.path().to_string_lossy().into_owned()),
                initial_wait: Duration::ZERO,
                timeout: None,
                tty: false,
                sandbox_permissions: Default::default(),
            })
        };
        // It runs until it reads a line.
        let build = "make() { IFS= read -r line; }; make all";
        let first = start(build).await.unwrap();
        let second = start(build).await.unwrap();

        let mut third = start(build);
        assert!(futures_util::poll!(&mut third).is_pending());
        // These end at once here. Elsewhere they can go on for good, or only
        // mention a build tool.
        for other in [
            "cargo() { :; }; cargo run --bin server",
            "make dev-server 2>/dev/null || true",
            "echo cargo build",
        ] {
            assert!(futures_util::poll!(start(other)).is_ready(), "{other}");
        }
        guard.terminate_session(&first.id).await.unwrap();
        third.await.unwrap();

        let mut fourth = start(build);
        assert!(futures_util::poll!(&mut fourth).is_pending());
        guard
            .write_session(&second.id, b"\n".to_vec())
            .await
            .unwrap();
        fourth.await.unwrap();
        guard.settle_sessions().await.unwrap();
    }

    /// One folder has several spellings on Windows, and a Git Bash command
    /// usually has the one that the checkout's own path does not.
    #[cfg(windows)]
    #[test]
    fn blocks_every_windows_spelling_of_the_parent_checkout() {
        let guard = GuardedToolCommandExecutor {
            forbidden_roots: vec![PathBuf::from(r"\\?\F:\Parent\Repo")],
            ..guard()
        };
        let cwd = ToolPath::new("/work/tree/src");
        for command in [
            "cat /f/Parent/Repo/Cargo.toml",
            r"type f:\parent\repo\Cargo.toml",
            "cat F:/Parent/Repo/Cargo.toml",
        ] {
            assert!(guard.check_request(command, &cwd).is_err(), "{command}");
        }
        assert!(guard.check_request("cat /f/other/Cargo.toml", &cwd).is_ok());
    }
}
