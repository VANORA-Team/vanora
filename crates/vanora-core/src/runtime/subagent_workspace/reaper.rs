//! Cleanup of what subagents leave behind when nobody else does it: worktrees
//! whose process died, unfinished work nobody resumed, and records that have
//! served their purpose. It covers the worktrees of every repository, because
//! one that is never opened again has no session to do it.

use super::delivery::{BranchRemoval, Manifest, OWNER_LEASE};
use super::*;
use crate::runtime::{
    lease::Lease,
    subagent_runtime::{SubagentDeliveryState as State, now_ms},
};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};

/// How often a running process cleans up without being asked.
const SWEEP_INTERVAL: Duration = Duration::from_secs(60 * 60);
/// A request this soon after the last sweep changes little, so it is skipped.
const MIN_SWEEP_INTERVAL: Duration = Duration::from_secs(5 * 60);
/// Age from which a container without a usable record is a leftover. Creating
/// one, or running one with a version that takes no lease, may still go on.
const UNRECORDED_AGE_MS: u64 = 24 * 60 * 60 * 1000;

struct Request {
    managed_root: PathBuf,
    retention: Duration,
}

/// Clean up below `managed_root` soon, on the process's cleanup thread.
pub(crate) fn request(managed_root: PathBuf, retention: Duration) {
    static REAPER: OnceLock<Option<Sender<Request>>> = OnceLock::new();

    if !managed_root.is_dir() {
        return;
    }
    let reaper = REAPER.get_or_init(|| {
        let (sender, requests) = channel();
        std::thread::Builder::new()
            .name("vanora-subagent-reaper".to_owned())
            .spawn(move || run(&requests))
            .inspect_err(|error| log::warn!("vanora: could not start subagent cleanup: {error}"))
            .is_ok()
            .then_some(sender)
    });
    if let Some(reaper) = reaper {
        let _ = reaper.send(Request {
            managed_root,
            retention,
        });
    }
}

fn run(requests: &Receiver<Request>) {
    let mut roots = std::collections::BTreeMap::<PathBuf, (Duration, Instant)>::new();
    loop {
        match requests.recv_timeout(SWEEP_INTERVAL) {
            Ok(request) => {
                let recent = roots
                    .get(&request.managed_root)
                    .is_some_and(|(_, swept)| swept.elapsed() < MIN_SWEEP_INTERVAL);
                if !recent {
                    sweep(&request.managed_root, request.retention, now_ms());
                    roots.insert(request.managed_root, (request.retention, Instant::now()));
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                for (root, (retention, swept)) in &mut roots {
                    sweep(root, *retention, now_ms());
                    *swept = Instant::now();
                }
            }
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

/// Clean up every container below `managed_root` as of `now`.
pub(super) fn sweep(managed_root: &Path, retention: Duration, now: u64) {
    for container in delivery::containers(managed_root) {
        if let Err(error) = reap(&container, retention, now) {
            log::warn!(
                "vanora: could not clean up the subagent worktree in {}: {error:#}",
                container.display()
            );
        }
    }
}

fn reap(container: &Path, retention: Duration, now: u64) -> Result<()> {
    let expired = |since: u64| Duration::from_millis(now.saturating_sub(since)) >= retention;
    let recorded = Manifest::read(container);
    // A manifest that is there still says what to keep, even if it cannot be
    // read right now.
    if recorded.is_err() && !matches!(container.join("manifest.json").try_exists(), Ok(false)) {
        return recorded.map(drop);
    }
    let Ok(manifest) = recorded else {
        let created = fs::metadata(container)
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
            .map_or(now, |age| age.as_millis() as u64);
        // Without a manifest there is nothing to say what to keep. A checkout
        // may still be work somebody can rescue, so it stays.
        if now.saturating_sub(created) >= UNRECORDED_AGE_MS && !container.join("worktree").exists()
        {
            let lease = Lease::acquire(&container.join(OWNER_LEASE))?;
            if lease.is_some() {
                remove_container(container)?;
            }
        }
        return Ok(());
    };
    let Some(lease) = manifest.lease()? else {
        // The subagent runs, or a session settles its changes.
        return Ok(());
    };
    // Somebody may have changed the manifest before this took the lease.
    let mut manifest = Manifest::read(container)?;

    if !manifest.repository.join(".git").exists() {
        return reap_without_repository(&manifest, expired, now);
    }
    if manifest.repository_missing_since_ms.is_some() {
        delivery::update(container, |value| {
            value["repositoryMissingSinceMs"] = serde_json::Value::Null;
            Ok(())
        })?;
    }
    if container.join(PRUNED_MARKER).exists() {
        // A process kept this checkout from being deleted when it was due.
        remove_checkout_directory(&manifest.checkout(), Instant::now())?;
    }

    match manifest.status.as_str() {
        // The lease is free, so the process that wrote these is gone. An older
        // version took no lease, and may still be running.
        "preparing" | "ready" | "running" | "finalizing" | RESTORING_STATUS
            if !manifest.leased
                && now.saturating_sub(manifest.updated_at_ms) < UNRECORDED_AGE_MS =>
        {
            return Ok(());
        }
        // The subagent had not started, so its branch has no work.
        "preparing" | "ready" => {
            return cleanup_worktree(
                &manifest.repository,
                &manifest.checkout(),
                container,
                &manifest.branch,
            );
        }
        "running" | "finalizing" => {
            return interrupt(&mut manifest);
        }
        RESTORING_STATUS => {
            // The branch has all of the work. Only the copy was unfinished.
            remove_checkout(container, Instant::now())?;
            return set_status(&mut manifest, "completed", State::Pending);
        }
        _ => {}
    }

    match manifest.record() {
        Some(mut record) if record.state.is_settled() => {
            if record.branch_left {
                // Without the record nobody would know that the branch has to
                // go, so it outlasts whatever still uses the branch.
                if manifest.delete_branch()? == BranchRemoval::InUse {
                    return Ok(());
                }
                record.branch_left = false;
                manifest.save_record(record.clone())?;
            }
            if expired(record.at_ms) {
                drop(lease);
                remove_container(container)?;
            }
        }
        Some(record)
            if matches!(record.state, State::Pending | State::Deferred)
                && (record.kept.is_some() || !manifest.checkout().exists()) =>
        {
            // The parent still has to settle these, however long it takes. The
            // user can also merge them without its session, or delete the
            // branch by hand, after a merge or instead of one. While Git cannot
            // tell which it was, the record stays as it is.
            if record.kept.is_some() {
                return Ok(());
            }
            // Some time after the branch, Git deletes the commit as well.
            let comparable = match &manifest.delivered_tip {
                Some(tip) => has_commit(&manifest.repository, tip)?,
                None => false,
            };
            if branch_tip(&manifest.repository, &manifest.branch)?.is_none() {
                if !comparable || !manifest.settle_if_integrated()? {
                    manifest.settle(State::Discarded, Some("the branch was deleted".to_owned()))?;
                }
                return Ok(());
            }
            // Most changes are not merged yet, and comparing them takes a
            // while. Their session passes over them while this has the lease,
            // so it is taken again only for those that are.
            drop(lease);
            if comparable
                && manifest.is_in_parent()?
                && let Some(_lease) = manifest.lease()?
            {
                Manifest::read(container)?.settle_if_integrated()?;
            }
        }
        // Nobody resumed the subagent, or an older version left the checkout.
        _ if expired(manifest.updated_at_ms) => salvage(&mut manifest, lease)?,
        _ => {}
    }
    Ok(())
}

/// Record that the subagent's process died. Its checkout stays for a resume.
fn interrupt(manifest: &mut Manifest) -> Result<()> {
    set_status(manifest, "interrupted", State::Resumable)?;
    log::info!(
        "vanora: subagent {} was interrupted when its process stopped",
        manifest.reference()
    );
    Ok(())
}

fn set_status(manifest: &mut Manifest, status: &str, state: State) -> Result<()> {
    delivery::update(&manifest.container, |value| {
        value["status"] = status.into();
        Ok(())
    })?;
    status.clone_into(&mut manifest.status);
    let record = manifest.record_in(state);
    manifest.save_record(record)
}

/// Put unfinished work on its branch, so its checkout can go without losing it.
fn salvage(manifest: &mut Manifest, lease: Lease) -> Result<()> {
    if !manifest.checkout().is_dir() {
        // Only the branch and the patch are left, and they are small.
        return if manifest.delivered_tip.is_some() {
            set_status(manifest, "completed", State::Pending)
        } else {
            manifest.settle(
                State::Discarded,
                Some("no worktree or complete branch was left".to_owned()),
            )?;
            Ok(())
        };
    }
    if manifest.delivered_tip.is_some() && manifest.checkout_is_delivered()? {
        if branch_tip(&manifest.repository, &manifest.branch)?.is_none() {
            manifest.settle(State::Discarded, Some("the branch was deleted".to_owned()))?;
            return Ok(());
        }
        remove_checkout(&manifest.container, Instant::now())?;
        return set_status(manifest, "completed", State::Pending);
    }
    manifest.redeliver(lease, CheckoutRetention::Remove)?;
    log::info!(
        "vanora: put the unfinished work of subagent {} on branch {}",
        manifest.reference(),
        manifest.branch
    );
    Ok(())
}

/// Remove what belongs to a repository that no longer exists. A repository on
/// a drive that is not connected still exists, so the wait starts when it is
/// first missed and its folder has to be reachable.
fn reap_without_repository(
    manifest: &Manifest,
    expired: impl Fn(u64) -> bool,
    now: u64,
) -> Result<()> {
    let reachable = manifest.repository.exists()
        || manifest
            .repository
            .parent()
            .is_some_and(|parent| parent.exists());
    if !reachable {
        return Ok(());
    }
    match manifest.repository_missing_since_ms {
        Some(since) if expired(since) => remove_container(&manifest.container),
        Some(_) => Ok(()),
        None => delivery::update(&manifest.container, |value| {
            value["repositoryMissingSinceMs"] = now.into();
            Ok(())
        }),
    }
}

fn remove_container(container: &Path) -> Result<()> {
    // The checkout goes first: while a process still uses it, the manifest
    // has to stay to say what it is.
    remove_checkout_directory(&container.join("worktree"), Instant::now())?;
    fs::remove_dir_all(container).with_context(|| format!("remove {}", container.display()))
}
