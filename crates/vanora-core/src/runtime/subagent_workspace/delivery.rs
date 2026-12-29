//! Delivery records: whose changes a worktree container holds and what became
//! of them.
//!
//! A record is part of the container's manifest, next to the patch. It
//! outlives the run's own record, which the run store drops after a while, so
//! changes stay accounted for until the parent settles them. Whoever changes a
//! record holds the container's lease, as a running subagent does.

use super::*;
use crate::runtime::{
    lease::Lease,
    subagent_runtime::{SubagentDeliveryState as State, now_ms},
};

/// The file in a container whose lock says that somebody uses the container.
pub(super) const OWNER_LEASE: &str = "owner.lock";

/// Most files that a description of a delivery names.
const MAX_LISTED_FILES: usize = 20;

/// Name up to [`MAX_LISTED_FILES`] of `files`, and say how many more there are.
pub(super) fn listed(files: &[String]) -> String {
    let (named, rest) = files.split_at(files.len().min(MAX_LISTED_FILES));
    let mut names = named.join(", ");
    if !rest.is_empty() {
        names.push_str(&format!(" and {} more", rest.len()));
    }
    names
}

/// Follows the description of changes that are held for later steps although
/// their workflow has ended.
const UNFINISHED_WORKFLOW: &str =
    " It is a finished step of a workflow that did not complete and can resume.";

/// Whose changes a container holds.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DeliveryOwner {
    /// The reference of the agent or dispatch, as `task_get` takes it.
    pub(crate) reference: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) session: Option<String>,
    /// The workflow or code-mode cell that started the agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) origin: Option<String>,
    #[serde(default)]
    pub(crate) agent: String,
    #[serde(default)]
    pub(crate) task: String,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DeliveryRecord {
    pub(crate) state: State,
    /// When the changes entered this state.
    pub(crate) at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) reason: Option<String>,
    /// The parent was reminded of the changes. That happens once.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) prompted: bool,
    /// Why the checkout holds more than the branch does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) kept: Option<String>,
    /// Files whose changes the parent took. It may have changed them since, so
    /// comparing them again would not show that.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) integrated: Vec<String>,
    /// Integrated files with conflict markers that the parent has to resolve.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) unresolved: Vec<String>,
    /// The changes are settled, but their branch still has to be deleted.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) branch_left: bool,
}

/// What became of the branch of settled changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BranchRemoval {
    Deleted,
    /// Somebody else works with it by now, so it is theirs.
    Kept,
    /// Another worktree has it checked out, and it can go after that.
    InUse,
}

impl DeliveryRecord {
    pub(crate) fn new(state: State) -> Self {
        Self {
            state,
            at_ms: now_ms(),
            reason: None,
            prompted: false,
            kept: None,
            integrated: Vec::new(),
            unresolved: Vec::new(),
            branch_left: false,
        }
    }
}

/// The parts of a container's manifest that outlive its subagent.
#[derive(Clone, Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Manifest {
    #[serde(skip)]
    pub(crate) container: PathBuf,
    pub(crate) status: String,
    pub(crate) repository: PathBuf,
    #[serde(default)]
    pub(crate) parent_workspace: PathBuf,
    pub(crate) branch: String,
    pub(crate) source_snapshot: String,
    #[serde(default)]
    pub(crate) last_child_tip: Option<String>,
    #[serde(default)]
    pub(crate) delivered_tip: Option<String>,
    #[serde(default)]
    pub(crate) patch: Option<String>,
    #[serde(default)]
    pub(crate) details: Option<String>,
    #[serde(default)]
    pub(crate) updated_at_ms: u64,
    #[serde(default)]
    pub(crate) owner: Option<DeliveryOwner>,
    /// New files of the parent that Git could not store in the snapshot.
    #[serde(default)]
    pub(crate) snapshot_omitted: Vec<String>,
    #[serde(default)]
    pub(crate) delivery: Option<DeliveryRecord>,
    #[serde(default)]
    pub(crate) repository_missing_since_ms: Option<u64>,
    /// The subagent's process holds the lease for as long as it works. Older
    /// versions did not, so a free lease says nothing about them.
    #[serde(default)]
    pub(crate) leased: bool,
}

impl Manifest {
    pub(crate) fn read(container: &Path) -> Result<Self> {
        let mut manifest = serde_json::from_value::<Self>(read_value(container)?)
            .with_context(|| format!("decode the manifest in {}", container.display()))?;
        manifest.container = container.to_path_buf();
        Ok(manifest)
    }

    pub(crate) fn id(&self) -> String {
        self.container
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    /// What `agent_workspaces` calls these changes. Older versions did not
    /// record whose they are.
    pub(crate) fn reference(&self) -> String {
        self.owner
            .as_ref()
            .map_or_else(|| self.id(), |owner| owner.reference.clone())
    }

    /// Whether `reference` names these changes, or the dispatch they belong to.
    pub(crate) fn is_named(&self, reference: &str) -> bool {
        self.id() == reference
            || self.owner.as_ref().is_some_and(|owner| {
                owner.reference == reference
                    || owner
                        .reference
                        .strip_prefix(reference)
                        .is_some_and(|rest| rest.starts_with('/'))
            })
    }

    pub(crate) fn belongs_to(&self, session: &str) -> bool {
        self.owner
            .as_ref()
            .and_then(|owner| owner.session.as_deref())
            == Some(session)
    }

    pub(crate) fn checkout(&self) -> PathBuf {
        self.container.join("worktree")
    }

    /// What became of the changes, or `None` while there are none to settle.
    pub(crate) fn state(&self) -> Option<State> {
        match &self.delivery {
            Some(delivery) => Some(delivery.state),
            // An older version delivered these changes.
            None => (self.status == "completed" && self.delivered_tip.is_some())
                .then_some(State::Pending),
        }
    }

    pub(crate) fn record(&self) -> Option<DeliveryRecord> {
        self.delivery
            .clone()
            .or_else(|| self.state().map(DeliveryRecord::new))
    }

    /// The record as it is when the changes enter `state` now.
    pub(crate) fn record_in(&self, state: State) -> DeliveryRecord {
        let mut record = self.record().unwrap_or_else(|| DeliveryRecord::new(state));
        record.state = state;
        record.at_ms = now_ms();
        record
    }

    /// Take the container for as long as the result lives. `None` means that
    /// the subagent works in it, or another session settles it.
    pub(crate) fn lease(&self) -> Result<Option<Lease>> {
        Lease::acquire(&self.container.join(OWNER_LEASE))
    }

    pub(crate) fn save_record(&mut self, record: DeliveryRecord) -> Result<()> {
        update(&self.container, |value| {
            value["delivery"] = serde_json::to_value(&record)?;
            value["updatedAtMs"] = now_ms().into();
            Ok(())
        })?;
        self.delivery = Some(record);
        Ok(())
    }

    /// Whether the checkout contains nothing that `delivered_tip` lacks. A
    /// later workflow step or the user may have worked there.
    pub(crate) fn checkout_is_delivered(&self) -> Result<bool> {
        let Some(tip) = self.delivered_tip.as_deref() else {
            return Ok(false);
        };
        let checkout = self.checkout();
        let git_dir = git_directory(&self.repository)?;
        let index = self.container.join(DELIVERY_INDEX);
        let omitted = index_worktree(&git_dir, &checkout, &index, &self.source_snapshot, tip)?;
        Ok(!index_differs(&git_dir, &checkout, &index, tip)?
            && undelivered_work(
                &self.repository,
                &git_dir,
                &checkout,
                &self.container,
                &self.source_snapshot,
                tip,
                &omitted,
            )?
            .is_none())
    }

    /// Deliver what the checkout contains now, as the subagent's own delivery
    /// did or would have done.
    pub(crate) fn redeliver(
        &self,
        lease: Lease,
        retention: CheckoutRetention,
    ) -> Result<WorktreeDelivery> {
        if let Some(delivered) = &self.delivered_tip {
            // The clone does not have the commit that delivery added to the
            // branch, so its own commits fast-forward only the one before. An
            // earlier attempt that broke off can have moved the branch there.
            let child_tip = self.last_child_tip.as_ref().unwrap_or(delivered);
            let tip = branch_tip(&self.repository, &self.branch)?
                .filter(|tip| tip == delivered || tip == child_tip)
                .with_context(|| format!("branch {} changed after the delivery", self.branch))?;
            let branch_ref = format!("refs/heads/{}", self.branch);
            anyhow::ensure!(
                !is_checked_out(&self.repository, &branch_ref)?,
                "branch {} is checked out, so nothing can be added to it",
                self.branch
            );
            git_output(
                &self.repository,
                ["update-ref", &branch_ref, child_tip, &tip],
            )
            .context("return the subagent's branch to its own last commit")?;
        }
        if let Err(error) = fs::remove_file(self.container.join("delivery.patch"))
            && error.kind() != std::io::ErrorKind::NotFound
        {
            return Err(error).context("replace the previous delivery patch");
        }
        let delivery = git_directory(&self.repository).and_then(|git_dir| {
            finish_worktree(
                &WorkspaceState {
                    repo_root: self.repository.clone(),
                    git_dir,
                    parent_root: self.parent_workspace.clone(),
                    worktree_root: self.checkout(),
                    container: self.container.clone(),
                    branch: self.branch.clone(),
                    snapshot_commit: self.source_snapshot.clone(),
                    lifecycle: std::sync::atomic::AtomicU8::new(WORKSPACE_FINALIZED),
                    _lease: lease,
                },
                retention,
            )
        });
        if delivery.is_err()
            && let Some(delivered) = &self.delivered_tip
        {
            // The manifest still describes the previous delivery.
            let branch_ref = format!("refs/heads/{}", self.branch);
            let _ = git_output(&self.repository, ["update-ref", &branch_ref, delivered]);
        }
        delivery
    }

    /// Delete the branch unless somebody works on it, or added commits that
    /// would be on no branch any more.
    pub(super) fn delete_branch(&self) -> Result<BranchRemoval> {
        let Some(tip) = branch_tip(&self.repository, &self.branch)? else {
            return Ok(BranchRemoval::Deleted);
        };
        // The manifest must not name a branch that is not the subagent's.
        if self.branch != format!("{SUBAGENT_BRANCHES}{}", self.id()) {
            return Ok(BranchRemoval::Kept);
        }
        let own = [
            self.delivered_tip.as_ref(),
            self.last_child_tip.as_ref(),
            Some(&self.source_snapshot),
        ];
        // Whoever rebases the branch before merging it moves it to new commits,
        // which are on the branch it was merged into as well.
        if !own.contains(&Some(&tip)) && !is_on_other_branch(&self.repository, &tip)? {
            return Ok(BranchRemoval::Kept);
        }
        let branch_ref = format!("refs/heads/{}", self.branch);
        if is_checked_out(&self.repository, &branch_ref)? {
            // The parent would lose the changes when it leaves the branch.
            return Ok(if self.is_shown_to_parent(&tip)? {
                BranchRemoval::Kept
            } else {
                BranchRemoval::InUse
            });
        }
        // Git compares the branch with `tip` once more while it holds the lock.
        git_output(&self.repository, ["update-ref", "-d", &branch_ref, &tip])
            .context("delete the subagent's branch")?;
        Ok(BranchRemoval::Deleted)
    }

    /// Whether the parent has the branch itself checked out, or its commit
    /// `tip` without a branch, as for a review. Its files have the changes
    /// then, but only until it goes back.
    fn is_shown_to_parent(&self, tip: &str) -> Result<bool> {
        let head = git_text(
            &self.repository,
            ["rev-parse", "--symbolic-full-name", "HEAD"],
        )?;
        Ok(match head.trim() {
            // No branch is checked out.
            "HEAD" => git_text(&self.repository, ["rev-parse", "HEAD"])?.trim() == tip,
            name => name.strip_prefix("refs/heads/") == Some(self.branch.as_str()),
        })
    }

    /// Settle the changes for good. Their patch stays until the reaper removes
    /// it. Returns what could not be cleaned up.
    pub(crate) fn settle(&mut self, state: State, reason: Option<String>) -> Result<Vec<String>> {
        debug_assert!(state.is_settled());
        let mut record = self.record_in(state);
        record.reason = reason;
        record.unresolved.clear();
        // The reaper deletes the branch if this process ends before it can, or
        // something is in the way.
        record.branch_left = true;
        self.save_record(record.clone())?;
        let mut remains = Vec::new();
        let removal = self.delete_branch();
        match &removal {
            Ok(BranchRemoval::Deleted) => {}
            Ok(BranchRemoval::Kept) => remains.push(format!(
                "branch {} stays because it is checked out here or has other commits",
                self.branch
            )),
            Ok(BranchRemoval::InUse) => remains.push(format!(
                "branch {} is checked out in another worktree and is removed later",
                self.branch
            )),
            Err(error) => remains.push(format!(
                "branch {} could not be removed yet: {error:#}",
                self.branch
            )),
        }
        if matches!(removal, Ok(BranchRemoval::Deleted | BranchRemoval::Kept)) {
            record.branch_left = false;
            // The changes are settled even so. The reaper finds out as well
            // that nothing is left to do.
            if let Err(error) = self.save_record(record) {
                log::warn!(
                    "vanora: could not record what became of branch {}: {error:#}",
                    self.branch
                );
            }
        }
        if self.checkout().exists()
            && let Err(error) =
                remove_checkout(&self.container, Instant::now() + CHECKOUT_REMOVAL_WAIT)
        {
            remains.push(format!(
                "{} is still in use and is removed later: {error:#}",
                self.checkout().display()
            ));
        }
        Ok(remains)
    }

    /// Settle changes that the parent's files already contain, however they
    /// got there. Returns whether they do.
    pub(crate) fn settle_if_integrated(&mut self) -> Result<bool> {
        let integrated = self.is_in_parent()?;
        if integrated {
            self.settle(
                State::Integrated,
                Some("the parent's files contain the changes".to_owned()),
            )?;
        }
        Ok(integrated)
    }

    /// Whether the parent's files contain these changes although they are not
    /// settled, and the checkout has nothing else.
    pub(super) fn is_in_parent(&self) -> Result<bool> {
        let Some(record) = self.record() else {
            return Ok(false);
        };
        let Some(tip) = self.delivered_tip.clone() else {
            return Ok(false);
        };
        if !matches!(
            record.state,
            State::Pending | State::Deferred | State::Resumable
        ) || record.kept.is_some()
            || has_unresolved_files(&self.repository, &record)
        {
            return Ok(false);
        }
        // Settling removes the checkout, which can have more by now.
        Ok(
            (is_ancestor(&self.repository, &tip) || self.plan(None)?.is_applied())
                && !self.is_shown_to_parent(&tip)?
                && (!self.checkout().is_dir() || self.checkout_is_delivered()?),
        )
    }

    /// Compare the changes with the parent's files, without the files whose
    /// changes the parent took before. `only` selects some of the files.
    pub(crate) fn plan(&self, only: Option<&[String]>) -> Result<integrate::Plan> {
        let tip = self
            .delivered_tip
            .as_deref()
            .context("the subagent's branch does not hold all of its changes")?;
        let mut plan = integrate::plan(&self.repository, &self.source_snapshot, tip, only)?;
        if let Some(record) = &self.delivery {
            plan.files
                .retain(|file| !record.integrated.contains(&file.path));
        }
        Ok(plan)
    }

    /// One line that says whose changes these are, what they change, and
    /// whether they still fit.
    pub(crate) fn describe(&self) -> String {
        let mut line = format!("- {}", self.reference());
        if let Some(owner) = &self.owner {
            line.push_str(&format!(" ({}: {})", owner.agent, owner.task));
        }
        if self.delivered_tip.is_some() {
            match self.plan(None) {
                Ok(plan) => line.push_str(&format!(": {}", plan.summary(MAX_LISTED_FILES))),
                Err(error) => {
                    line.push_str(&format!(": its changes could not be compared: {error:#}"));
                }
            }
        } else {
            line.push_str(&format!(": see {}", self.checkout().display()));
        }
        let Some(record) = self.record() else {
            return line;
        };
        if has_unresolved_files(&self.repository, &record) {
            line.push_str(&format!(
                " Conflict markers are left in {}.",
                record.unresolved.join(", ")
            ));
        }
        if let Some(kept) = record.kept {
            line.push_str(&format!(
                " Its worktree {} stays because {kept}.",
                self.checkout().display()
            ));
        }
        line
    }
}

/// Whether a file that was integrated with conflict markers still has one.
fn has_unresolved_files(repository: &Path, record: &DeliveryRecord) -> bool {
    record
        .unresolved
        .iter()
        .any(|path| integrate::has_conflict_marker(&repository.join(path)))
}

fn is_ancestor(repo_root: &Path, commit: &str) -> bool {
    git_output(repo_root, ["merge-base", "--is-ancestor", commit, "HEAD"]).is_ok()
}

/// Whether a branch that is not a subagent's has `commit`. Those of subagents
/// do not count, because they are deleted as well.
fn is_on_other_branch(repo_root: &Path, commit: &str) -> Result<bool> {
    let branches = git_text(
        repo_root,
        [
            "for-each-ref",
            &format!("--contains={commit}"),
            "--format=%(refname)",
            "refs/heads",
        ],
    )?;
    Ok(branches
        .lines()
        .filter_map(|name| name.strip_prefix("refs/heads/"))
        .any(|name| !name.starts_with(SUBAGENT_BRANCHES)))
}

fn read_value(container: &Path) -> Result<serde_json::Value> {
    let path = container.join("manifest.json");
    let bytes = fs::read(&path).with_context(|| format!("read {}", path.display()))?;
    serde_json::from_slice(&bytes).with_context(|| format!("decode {}", path.display()))
}

/// Change the manifest in `container`. The caller holds its lease.
pub(super) fn update(
    container: &Path,
    change: impl FnOnce(&mut serde_json::Value) -> Result<()>,
) -> Result<()> {
    let mut value = read_value(container)?;
    change(&mut value)?;
    write_value(container, &value)
}

/// Replace the manifest in one step, so a crash leaves the old or the new one.
pub(super) fn write_value(container: &Path, value: &serde_json::Value) -> Result<()> {
    crate::runtime::subagent_runtime::write_private_file(
        &container.join("manifest.json"),
        &serde_json::to_vec_pretty(value)?,
        "subagent workspace manifest",
    )
}

/// The containers below `managed_root`, of every repository.
pub(super) fn containers(managed_root: &Path) -> Vec<PathBuf> {
    let directories = |path: &Path| {
        fs::read_dir(path)
            .into_iter()
            .flatten()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
            .map(|entry| entry.path())
            .collect::<Vec<_>>()
    };
    directories(managed_root)
        .iter()
        .flat_map(|repository| directories(repository))
        .collect()
}

/// The manifests below `managed_root` that can be read, oldest first. An agent
/// that resumed after its changes were integrated has a newer one as well.
pub(crate) fn manifests(managed_root: &Path) -> Vec<Manifest> {
    let mut manifests = containers(managed_root)
        .iter()
        .filter_map(|container| Manifest::read(container).ok())
        .collect::<Vec<_>>();
    manifests.sort_by_key(|manifest| manifest.updated_at_ms);
    manifests
}

/// The changes of `session` whose record is `wanted`, without those that turn
/// out to be in the parent's files already.
fn unsettled(
    managed_root: &Path,
    session: &str,
    wanted: impl Fn(&Manifest, &DeliveryRecord) -> bool,
) -> Vec<(Manifest, Lease)> {
    manifests(managed_root)
        .into_iter()
        .filter(|manifest| {
            manifest.belongs_to(session)
                && manifest
                    .record()
                    .is_some_and(|record| wanted(manifest, &record))
        })
        .filter_map(|mut manifest| {
            let lease = manifest.lease().ok().flatten()?;
            match manifest.settle_if_integrated() {
                Ok(true) => None,
                Ok(false) => Some((manifest, lease)),
                Err(error) => {
                    log::warn!(
                        "vanora: could not check the changes of subagent {}: {error:#}",
                        manifest.reference()
                    );
                    Some((manifest, lease))
                }
            }
        })
        .collect()
}

/// What the parent has to settle, with the state each delivery is in now.
#[derive(Default)]
pub(crate) struct OpenDeliveries {
    /// One line for each delivery.
    pub(crate) lines: Vec<String>,
    /// Every delivery of the session, for the frontends.
    pub(crate) states: Vec<(String, State)>,
}

fn collect(managed_root: &Path, session: &str, lines: Vec<String>) -> OpenDeliveries {
    OpenDeliveries {
        lines,
        states: manifests(managed_root)
            .iter()
            .filter(|manifest| manifest.belongs_to(session))
            .filter_map(|manifest| Some((manifest.reference(), manifest.state()?)))
            .collect(),
    }
}

/// The changes that `session` has not settled and was not reminded of. The
/// caller reminds it now, and later calls leave them out. Steps of the
/// `active_workflows` still wait for those to complete.
pub(crate) fn take_reminders(
    managed_root: &Path,
    session: &str,
    active_workflows: &[String],
) -> OpenDeliveries {
    let due = |manifest: &Manifest, record: &DeliveryRecord| {
        let origin = manifest
            .owner
            .as_ref()
            .and_then(|owner| owner.origin.as_ref());
        !record.prompted
            && match record.state {
                State::Pending => true,
                State::Held => origin.is_none_or(|origin| !active_workflows.contains(origin)),
                _ => false,
            }
    };
    let mut lines = Vec::new();
    for (mut manifest, _lease) in unsettled(managed_root, session, due) {
        let Some(mut record) = manifest.record() else {
            continue;
        };
        let mut line = manifest.describe();
        if record.state == State::Held {
            line.push_str(UNFINISHED_WORKFLOW);
        }
        record.prompted = true;
        // A reminder that cannot be recorded could repeat forever.
        match manifest.save_record(record) {
            Ok(()) => lines.push(line),
            Err(error) => log::warn!(
                "vanora: could not record the reminder for subagent {}: {error:#}",
                manifest.reference()
            ),
        }
    }
    collect(managed_root, session, lines)
}

/// Settle the changes that `session` has integrated by hand since it was
/// reminded of them.
pub(crate) fn settle_integrated(managed_root: &Path, session: &str) -> OpenDeliveries {
    unsettled(managed_root, session, |_, record| {
        matches!(record.state, State::Pending | State::Deferred)
    });
    collect(managed_root, session, Vec::new())
}

/// The changes that `session` has to know about when it reopens, or after its
/// conversation was compacted. When it reopens, deferred ones are due again.
pub(crate) fn list_open(managed_root: &Path, session: &str, reopened: bool) -> OpenDeliveries {
    let open = |_: &Manifest, record: &DeliveryRecord| match record.state {
        State::Pending | State::Deferred | State::Resumable => true,
        // The workflow that held these ended with its session.
        State::Held => reopened,
        State::Integrated | State::Discarded => false,
    };
    let mut lines = Vec::new();
    for (mut manifest, _lease) in unsettled(managed_root, session, open) {
        let mut line = manifest.describe();
        if let Some(mut record) = manifest.record() {
            if let Some(reason) = &record.reason {
                line.push_str(&format!(" Deferred: {reason}"));
            }
            match record.state {
                State::Resumable => {
                    line.push_str(" The subagent stopped early and can resume.");
                }
                State::Held => line.push_str(UNFINISHED_WORKFLOW),
                _ => {}
            }
            if reopened && record.state == State::Deferred {
                record.state = State::Pending;
                record.at_ms = now_ms();
                record.prompted = false;
                if let Err(error) = manifest.save_record(record) {
                    log::warn!(
                        "vanora: could not reopen the changes of subagent {}: {error:#}",
                        manifest.reference()
                    );
                }
            }
        }
        lines.push(line);
    }
    collect(managed_root, session, lines)
}

/// Release the checkouts that the steps of a completed workflow held for later
/// steps, and return the changes the parent now has to settle.
///
/// Changes that a later step made in such a checkout are added to its branch.
pub(crate) fn release_held(containers: &[PathBuf]) -> Vec<Manifest> {
    let mut released = Vec::new();
    for container in containers {
        // A step that changed nothing has no container any more.
        if !container.join("manifest.json").is_file() {
            continue;
        }
        match release(container) {
            Ok(Some(manifest)) => released.push(manifest),
            Ok(None) => {}
            Err(error) => log::warn!(
                "vanora: could not release the subagent worktree in {}: {error:#}",
                container.display()
            ),
        }
    }
    released
}

fn release(container: &Path) -> Result<Option<Manifest>> {
    let mut manifest = Manifest::read(container)?;
    let Some(lease) = manifest.lease()? else {
        bail!("another process uses it");
    };
    if manifest.state() != Some(State::Held) {
        return Ok(None);
    }
    if manifest.checkout().is_dir() && !manifest.checkout_is_delivered()? {
        manifest.redeliver(lease, CheckoutRetention::Remove)?;
        // The later steps may have undone every change.
        return container
            .join("manifest.json")
            .is_file()
            .then(|| Manifest::read(container))
            .transpose();
    }
    let record = manifest.record_in(State::Pending);
    let kept = record.kept.is_some();
    manifest.save_record(record)?;
    if !kept && let Err(error) = remove_checkout(container, Instant::now() + CHECKOUT_REMOVAL_WAIT)
    {
        log::warn!("vanora: could not remove a workflow step's worktree yet: {error:#}");
    }
    Ok(Some(manifest))
}

/// How the parent settles changes, after a list of them.
pub(crate) const SETTLE_GUIDANCE: &str = "agent_workspaces settles them: \"integrate\" merges the changes into the current files without committing, \"discard\" drops them, and \"defer\" keeps them for later with a reason. Integrated changes still need verification.";
