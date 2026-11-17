//! Git worktree isolation for native subagents.

use std::{
    collections::hash_map::DefaultHasher,
    fs::{self, OpenOptions},
    hash::{Hash, Hasher},
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};

use crate::{tool_command::ToolCommandExecutor, tool_fs::ToolWorkspace};

const MAX_DELIVERY_PATCH_BYTES: u64 = 32 * 1024 * 1024;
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
static NEXT_WORKSPACE_ID: AtomicU64 = AtomicU64::new(1);
const WORKSPACE_ACTIVE: u8 = 0;
const WORKSPACE_FINALIZING: u8 = 1;
const WORKSPACE_FINALIZED: u8 = 2;
const WORKSPACE_INTERRUPTED: u8 = 3;

#[derive(Clone)]
pub(crate) struct IsolatedSubagentWorkspace {
    state: std::sync::Arc<WorkspaceState>,
    command_executor: std::sync::Arc<dyn ToolCommandExecutor>,
}

struct WorkspaceState {
    repo_root: PathBuf,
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
        let parent_root = parent_root
            .canonicalize()
            .with_context(|| format!("resolve parent tool directory {}", parent_root.display()))?;
        let native_root = workspace.local_root().ok_or_else(|| {
            anyhow::anyhow!(
                "subagent isolation unavailable: filesystem backend does not expose a local Git workspace"
            )
        })?;
        let native_root = native_root
            .canonicalize()
            .context("resolve native filesystem workspace root")?;
        if native_root != parent_root {
            bail!(
                "subagent isolation unavailable: filesystem root {} does not match agent root {}",
                native_root.display(),
                parent_root.display()
            );
        }
        // Custom executors must opt into per-subagent process/session isolation.
        let isolated_executor = command_executor.isolated_for(&parent_root)?;
        let managed_root = managed_root.to_path_buf();
        let prepared = tokio::task::spawn_blocking(move || {
            create_worktree_snapshot(&parent_root, &managed_root)
        })
        .await
        .context("subagent workspace preparation task failed")??;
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

        Ok(Self {
            state: std::sync::Arc::new(WorkspaceState {
                repo_root: prepared.repo_root,
                parent_root: prepared.parent_root,
                worktree_root: prepared.worktree_root,
                container: prepared.container,
                branch: prepared.branch,
                snapshot_commit: prepared.snapshot_commit,
                lifecycle: std::sync::atomic::AtomicU8::new(WORKSPACE_ACTIVE),
            }),
            command_executor: isolated_executor,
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
        let workspace = ToolWorkspace::local(&child_root)?;
        Ok((child_root, workspace))
    }

    pub(crate) async fn finish(&self) -> Result<String> {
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
        let repo_root = self.state.repo_root.clone();
        let parent_root = self.state.parent_root.clone();
        let worktree_root = self.state.worktree_root.clone();
        let container = self.state.container.clone();
        let branch = self.state.branch.clone();
        let snapshot_commit = self.state.snapshot_commit.clone();
        let result = tokio::task::spawn_blocking(move || {
            let result = finish_worktree(
                &repo_root,
                &parent_root,
                &worktree_root,
                &container,
                &branch,
                &snapshot_commit,
            );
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
}

struct PreparedWorktree {
    repo_root: PathBuf,
    parent_root: PathBuf,
    worktree_root: PathBuf,
    container: PathBuf,
    branch: String,
    snapshot_commit: String,
}

fn create_worktree_snapshot(parent_root: &Path, managed_root: &Path) -> Result<PreparedWorktree> {
    let parent_root = parent_root
        .canonicalize()
        .with_context(|| format!("resolve parent tool directory {}", parent_root.display()))?;
    let repo_root = git_text(&parent_root, ["rev-parse", "--show-toplevel"])?;
    let repo_root = PathBuf::from(repo_root.trim())
        .canonicalize()
        .context("resolve Git repository root")?;
    if !parent_root.starts_with(&repo_root) {
        bail!("configured tool directory is outside its Git repository");
    }
    let head = git_text(&repo_root, ["rev-parse", "--verify", "HEAD^{commit}"])
        .context("subagent isolation requires a Git repository with an existing commit")?
        .trim()
        .to_owned();
    reject_submodules(&repo_root)?;
    let parent_relative = parent_root
        .strip_prefix(&repo_root)
        .context("configured tool directory is outside Git root")?;
    let scope_path = if parent_relative.as_os_str().is_empty() {
        ".".to_owned()
    } else {
        let relative = parent_relative
            .to_str()
            .context("non-UTF-8 tool directories cannot be snapshotted safely")?;
        // Preserve arbitrary folder names literally rather than interpreting
        // glob or pathspec-magic characters as Git selection syntax.
        format!(":(top,literal){relative}")
    };

    create_worktree_snapshot_with_scope(parent_root, repo_root, head, managed_root, scope_path)
}

fn create_worktree_snapshot_with_scope(
    parent_root: PathBuf,
    repo_root: PathBuf,
    head: String,
    managed_root: &Path,
    scope_path: String,
) -> Result<PreparedWorktree> {
    let managed_root = prepare_managed_root(managed_root, &repo_root)?;
    let mut hasher = DefaultHasher::new();
    repo_root.hash(&mut hasher);
    let repository_workspace_root = managed_root.join(format!("{:016x}", hasher.finish()));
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
    let worktree_result = git_output(
        &repo_root,
        [
            "worktree",
            "add",
            "-b",
            branch.as_str(),
            worktree_root.to_string_lossy().as_ref(),
            snapshot_commit.as_str(),
        ],
    );
    if let Err(error) = worktree_result {
        let cleanup_result = git_output(&repo_root, ["branch", "-D", branch.as_str()]);
        let branch_removed = cleanup_result.is_ok();
        let cleanup_details = cleanup_result
            .err()
            .map(|cleanup_error| format!("; branch cleanup failed: {cleanup_error:#}"));
        let _ = write_manifest(
            &container,
            &repo_root,
            &parent_root,
            &worktree_root,
            &branch,
            &snapshot_commit,
            "setup_failed",
            None,
            Some(&format!(
                "{error:#}{}",
                cleanup_details.as_deref().unwrap_or_default()
            )),
        );
        if branch_removed {
            let _ = fs::remove_dir_all(&container);
        }
        return Err(error).context("create isolated Git worktree for subagent");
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
    let tree = git_text_with_index(repo_root, alternate_index, ["write-tree"])?;
    Ok(git_text_with_index(
        repo_root,
        alternate_index,
        [
            "commit-tree",
            tree.as_str(),
            "-p",
            head,
            "-m",
            "Vanora isolated subagent source snapshot",
        ],
    )?
    .trim()
    .to_owned())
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

fn reject_submodules(repo_root: &Path) -> Result<()> {
    let entries = git_output(repo_root, ["ls-files", "--stage", "-z"])?;
    if entries
        .split(|byte| *byte == 0)
        .any(|entry| entry.starts_with(b"160000 "))
    {
        bail!("subagent isolation currently refuses repositories with Git submodules");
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
    let mut candidate = existing
        .canonicalize()
        .with_context(|| format!("resolve managed path ancestor {}", existing.display()))?;
    for component in suffix.into_iter().rev() {
        candidate.push(component);
    }
    let temp_root = std::env::temp_dir()
        .canonicalize()
        .unwrap_or_else(|_| std::env::temp_dir());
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
    let managed_root = candidate
        .canonicalize()
        .with_context(|| format!("resolve managed directory {}", candidate.display()))?;
    if managed_root.starts_with(&temp_root) {
        bail!("subagent isolation refuses temporary-directory paths");
    }
    secure_directory(&managed_root)?;
    Ok(managed_root)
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
    let relative = match candidate.canonicalize() {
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
            // the parent checkout.
            let candidate = normalize_absolute_path(&candidate)?;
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
        let source_child_root = candidate
            .canonicalize()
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
    let target = target
        .canonicalize()
        .with_context(|| format!("resolve isolated subagent cwd {}", target.display()))?;
    if !target.starts_with(worktree_root) {
        bail!(
            "isolated subagent cwd resolves through a symlink outside the Git worktree: {}",
            target.display()
        );
    }
    Ok(target)
}

fn finish_worktree(
    repo_root: &Path,
    parent_root: &Path,
    worktree_root: &Path,
    container: &Path,
    branch: &str,
    snapshot_commit: &str,
) -> Result<String> {
    // Intent-to-add exposes untracked child outputs in the diff without
    // staging contents or touching the parent worktree index.
    git_output(worktree_root, ["add", "-N", "--", "."])
        .context("include untracked subagent outputs in delivery diff")?;
    let status = git_text(worktree_root, ["status", "--short", "--branch"])?;
    let diff_stat = git_text(worktree_root, ["diff", "--stat", snapshot_commit, "--"])?;
    let diff_names = git_text(
        worktree_root,
        ["diff", "--name-status", snapshot_commit, "--"],
    )?;
    if diff_stat.trim().is_empty() {
        cleanup_worktree(repo_root, worktree_root, container, branch)?;
        return Ok(format!(
            "Workspace delivery:\nstatus: no file changes; isolated worktree and branch removed\nsource snapshot: {snapshot_commit}\nNo changes were merged into the parent workspace."
        ));
    }

    let patch_path = container.join("delivery.patch");
    let patch = write_bounded_patch(worktree_root, snapshot_commit, &patch_path)?;
    let commits = git_text(
        worktree_root,
        [
            "log",
            "--oneline",
            "--no-decorate",
            &format!("{snapshot_commit}..HEAD"),
        ],
    )
    .unwrap_or_else(|_| "(could not list branch commits)".to_owned());
    let delivery = format!(
        "Workspace delivery:\nbranch: {branch}\npath: {}\nsource snapshot: {snapshot_commit}\nstatus:\n{}\ndiff summary:\n{}\nchanged paths:\n{}\nbranch commits:\n{}\ndiff artifact: {patch}\nNo changes were merged into the parent workspace. Review the branch or patch before applying it. Known private paths are filtered from the current working-tree snapshot, but Git history remains reachable. This is Git worktree isolation, not an OS sandbox; bash/process can still access the parent checkout, absolute paths, and external resources.",
        worktree_root.display(),
        truncate_lines(&status, 80),
        truncate_lines(&diff_stat, 80),
        truncate_lines(&diff_names, 120),
        truncate_lines(&commits, 80),
    );
    write_manifest(
        container,
        repo_root,
        parent_root,
        worktree_root,
        branch,
        snapshot_commit,
        "completed",
        Some(&patch),
        None,
    )?;
    Ok(delivery)
}

fn write_bounded_patch(worktree_root: &Path, base: &str, patch_path: &Path) -> Result<String> {
    let mut child = Command::new("git")
        .arg("-C")
        .arg(worktree_root)
        .args(["diff", "--binary", base, "--"])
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

fn cleanup_worktree(
    repo_root: &Path,
    worktree_root: &Path,
    container: &Path,
    branch: &str,
) -> Result<()> {
    git_output(
        repo_root,
        [
            "worktree",
            "remove",
            "--force",
            worktree_root.to_string_lossy().as_ref(),
        ],
    )
    .with_context(|| format!("remove isolated worktree {}", worktree_root.display()))?;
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
    let value = serde_json::json!({
        "version": 1,
        "status": status,
        "repository": repo_root,
        "parentWorkspace": parent_root,
        "branch": branch,
        "worktree": worktree_root,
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

fn secure_directory(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("restrict permissions on {}", path.display()))?;
    }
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
