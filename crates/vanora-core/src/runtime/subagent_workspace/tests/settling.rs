//! What becomes of delivered changes: when they count as integrated, when the
//! parent hears about them, and what is cleaned up when nobody settles them.

use pretty_assertions::assert_eq;

use super::super::{
    delivery::{Manifest, list_open, take_reminders},
    integrate::{self, Outcome},
    reaper,
};
use super::*;
use crate::runtime::subagent_runtime::SubagentDeliveryState as State;

const SESSION: &str = "parent-session";
const DAY: Duration = Duration::from_secs(24 * 60 * 60);

struct Fixture {
    scratch: ScratchDirectory,
    repo: PathBuf,
    managed: PathBuf,
}

impl Fixture {
    fn new() -> Option<Self> {
        let Some(scratch) = ScratchDirectory::new() else {
            eprintln!("skipped: the build's target folder is in the temporary folder");
            return None;
        };
        let repo = committed_repository(&scratch.0);
        // The developer's own Git settings do not decide the line endings.
        run_git(&repo, &["config", "core.autocrlf", "false"]);
        let managed = scratch.0.join("managed");
        Some(Self {
            scratch,
            repo,
            managed,
        })
    }

    /// Start the subagent `reference`, which works in the result.
    async fn start(&self, reference: &str) -> IsolatedSubagentWorkspace {
        let isolated = prepare_for(&self.repo, &self.managed).await;
        isolated
            .set_owner(&DeliveryOwner {
                reference: reference.to_owned(),
                session: Some(SESSION.to_owned()),
                origin: None,
                agent: "worker".to_owned(),
                task: "change files".to_owned(),
            })
            .unwrap();
        isolated
    }

    /// Have the subagent `reference` deliver `files`.
    async fn deliver(&self, reference: &str, files: &[(&str, &str)]) -> Manifest {
        let isolated = self.start(reference).await;
        for (path, contents) in files {
            fs::write(isolated.worktree_root().join(path), contents).unwrap();
        }
        let container = isolated.container_path().to_path_buf();
        isolated
            .finish_delivery(CheckoutRetention::Remove)
            .await
            .unwrap();
        Manifest::read(&container).unwrap()
    }

    fn write(&self, path: &str, contents: &str) {
        fs::write(self.repo.join(path), contents).unwrap();
    }

    fn reminders(&self) -> Vec<String> {
        take_reminders(&self.managed, SESSION, &[]).lines
    }

    fn has_branch(&self, manifest: &Manifest) -> bool {
        branch_tip(&self.repo, &manifest.branch).unwrap().is_some()
    }

    fn current_branch(&self) -> String {
        run_git(&self.repo, &["branch", "--show-current"])
            .trim()
            .to_owned()
    }
}

fn state_of(manifest: &Manifest) -> Option<State> {
    Manifest::read(&manifest.container).unwrap().state()
}

#[tokio::test]
async fn a_plan_merges_the_changes_into_the_files_as_they_are_now() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let lines = |changes: &[(usize, &str)]| {
        (1..=9)
            .map(|number| {
                changes
                    .iter()
                    .find(|(changed, _)| *changed == number)
                    .map_or(format!("line {number}\n"), |(_, text)| format!("{text}\n"))
            })
            .collect::<String>()
    };
    for path in [
        "apart.txt",
        "same.txt",
        "crlf.txt",
        "deleted.txt",
        "done.txt",
    ] {
        fixture.write(path, &lines(&[]));
    }
    run_git(&fixture.repo, &["add", "--all"]);
    run_git(&fixture.repo, &["commit", "--quiet", "--message", "lines"]);
    // The parent has uncommitted work when the subagent starts, and goes on
    // while it runs.
    fixture.write("apart.txt", &lines(&[(1, "parent before")]));
    let manifest = {
        let isolated = fixture.start("agent").await;
        let worktree = isolated.worktree_root().to_path_buf();
        let write =
            |path: &str, contents: String| fs::write(worktree.join(path), contents).unwrap();
        write("apart.txt", lines(&[(1, "parent before"), (9, "subagent")]));
        write("same.txt", lines(&[(5, "subagent")]));
        write("crlf.txt", lines(&[(5, "subagent")]));
        write("done.txt", lines(&[(5, "subagent")]));
        write("added.txt", "new\n".to_owned());
        fs::remove_file(worktree.join("deleted.txt")).unwrap();
        let container = isolated.container_path().to_path_buf();
        isolated
            .finish_delivery(CheckoutRetention::Remove)
            .await
            .unwrap();
        Manifest::read(&container).unwrap()
    };
    fixture.write(
        "apart.txt",
        &lines(&[(1, "parent before"), (4, "parent after")]),
    );
    fixture.write("same.txt", &lines(&[(5, "parent after")]));
    // An editor saved this one with Windows line endings.
    fixture.write("crlf.txt", &lines(&[]).replace('\n', "\r\n"));
    // The parent took this change already, and then worked elsewhere in it.
    fixture.write("done.txt", &lines(&[(1, "parent after"), (5, "subagent")]));

    let plan = manifest.plan(None).unwrap();

    let outcomes = plan
        .files
        .iter()
        .map(|file| {
            let outcome = match &file.outcome {
                Outcome::Applied => "applied".to_owned(),
                Outcome::Write(contents) => String::from_utf8(contents.clone()).unwrap(),
                Outcome::Delete => "delete".to_owned(),
                Outcome::Conflict { reason, .. } => (*reason).to_owned(),
            };
            (file.path.as_str(), outcome)
        })
        .collect::<Vec<_>>();
    assert_eq!(
        outcomes,
        [
            ("added.txt", "new\n".to_owned()),
            (
                "apart.txt",
                lines(&[(1, "parent before"), (4, "parent after"), (9, "subagent")])
            ),
            ("crlf.txt", lines(&[(5, "subagent")]).replace('\n', "\r\n")),
            ("deleted.txt", "delete".to_owned()),
            ("done.txt", "applied".to_owned()),
            ("same.txt", "both changed the same lines".to_owned()),
        ]
    );
    let conflict = plan.conflicts().next().unwrap();
    let Outcome::Conflict {
        merged: Some(merged),
        ..
    } = &conflict.outcome
    else {
        panic!("a text conflict has a version with markers");
    };
    fs::write(fixture.repo.join("same.txt"), merged).unwrap();
    assert!(integrate::has_conflict_marker(
        &fixture.repo.join("same.txt")
    ));
}

/// The parent may merge by hand or with Git. Changes it has are not brought up
/// again, and nothing of them stays behind but the patch.
#[tokio::test]
async fn changes_the_parent_already_has_are_settled_without_a_reminder() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let copied = fixture
        .deliver("copied", &[("top.txt", "from the copy\n")])
        .await;
    fixture.write("top.txt", "from the copy\n");
    let merged = fixture
        .deliver("merged", &[("merged.txt", "merged\n")])
        .await;
    run_git(&fixture.repo, &["checkout", "--quiet", "--", "top.txt"]);
    run_git(
        &fixture.repo,
        &["merge", "--quiet", "--no-edit", &merged.branch],
    );
    // Rebasing gives the branch commits that the subagent did not make. After
    // the fast-forward, the parent's branch has them as well.
    let rebased = fixture
        .deliver("rebased", &[("rebased.txt", "rebased\n")])
        .await;
    fixture.write("parent.txt", "parent\n");
    run_git(&fixture.repo, &["add", "--all"]);
    run_git(&fixture.repo, &["commit", "--quiet", "--message", "parent"]);
    let parent = fixture.current_branch();
    run_git(
        &fixture.repo,
        &["rebase", "--quiet", &parent, &rebased.branch],
    );
    run_git(&fixture.repo, &["checkout", "--quiet", &parent]);
    run_git(
        &fixture.repo,
        &["merge", "--quiet", "--ff-only", &rebased.branch],
    );
    // Somebody continued on this branch, so deleting it would lose work.
    let continued = fixture
        .deliver("continued", &[("continued.txt", "continued\n")])
        .await;
    let tree = format!("{}^{{tree}}", continued.branch);
    let commit = run_git(
        &fixture.repo,
        &["commit-tree", "-p", &continued.branch, "-m", "more", &tree],
    );
    run_git(
        &fixture.repo,
        &[
            "branch",
            "--quiet",
            "--force",
            &continued.branch,
            commit.trim(),
        ],
    );
    fixture.write("continued.txt", "continued\n");

    assert_eq!(fixture.reminders(), Vec::<String>::new());

    for manifest in [&copied, &merged, &rebased, &continued] {
        assert_eq!(state_of(manifest), Some(State::Integrated));
        assert!(!manifest.checkout().exists());
        assert!(manifest.container.join("delivery.patch").is_file());
    }
    assert!(!fixture.has_branch(&copied));
    assert!(!fixture.has_branch(&merged));
    assert!(!fixture.has_branch(&rebased));
    assert!(fixture.has_branch(&continued));
}

#[tokio::test]
async fn a_parent_is_reminded_once_until_a_reopened_session_lists_the_changes_again() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let mut first = fixture.deliver("first", &[("a.txt", "a\n")]).await;
    fixture.deliver("second", &[("b.txt", "b\n")]).await;

    let reminders = fixture.reminders();
    assert_eq!(reminders.len(), 2, "{reminders:?}");
    assert!(
        reminders[0].starts_with("- first (worker: change files)")
            && reminders[0].contains("a.txt"),
        "{reminders:?}"
    );
    assert_eq!(fixture.reminders(), Vec::<String>::new());
    assert_eq!(
        take_reminders(&fixture.managed, "another session", &[]).lines,
        Vec::<String>::new()
    );

    let mut record = first.record_in(State::Deferred);
    record.reason = Some("waiting for the user".to_owned());
    first.save_record(record).unwrap();
    // After a compaction the parent still has to know why it was deferred.
    let listed = list_open(&fixture.managed, SESSION, false);
    assert!(
        listed
            .lines
            .iter()
            .any(|line| line.contains("waiting for the user")),
        "{:?}",
        listed.lines
    );
    assert_eq!(state_of(&first), Some(State::Deferred));
    // A reopened session has them on its list again.
    assert_eq!(list_open(&fixture.managed, SESSION, true).lines.len(), 2);
    assert_eq!(state_of(&first), Some(State::Pending));
    assert_eq!(fixture.reminders().len(), 1);
}

/// Once the parent has the changes, the old checkout is out of date: it would
/// deliver them again, against the files of back then.
#[tokio::test]
async fn an_integrated_subagent_resumes_from_the_parents_files() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let mut manifest = fixture.deliver("agent", &[("top.txt", "subagent\n")]).await;
    fixture.write("top.txt", "subagent and parent\n");
    let lease = manifest.lease().unwrap().unwrap();
    manifest.settle(State::Integrated, None).unwrap();
    drop(lease);

    let (executor, _) = recording_executor(false);
    let resumed = IsolatedSubagentWorkspace::reopen_or_prepare(
        Some(&manifest.container),
        &fixture.repo,
        &ToolWorkspace::local(&fixture.repo).unwrap(),
        &executor,
        &fixture.managed,
    )
    .await
    .unwrap();

    assert_ne!(resumed.container_path(), manifest.container);
    assert_eq!(
        fs::read_to_string(resumed.worktree_root().join("top.txt")).unwrap(),
        "subagent and parent\n"
    );
    let _ = resumed.finish_delivery(CheckoutRetention::Remove).await;
}

/// A process can die at any step. Each status it leaves behind leads to a
/// state from which the work can be continued or settled.
#[tokio::test]
async fn cleanup_continues_where_a_dead_process_stopped() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let now = crate::runtime::subagent_runtime::now_ms();
    let retention = 14 * DAY;
    let later = now + (15 * DAY).as_millis() as u64;
    let crash = async |status: &str| {
        let isolated = fixture.start(status).await;
        fs::write(isolated.worktree_root().join("work.txt"), "unfinished\n").unwrap();
        let container = isolated.container_path().to_path_buf();
        drop(isolated);
        delivery::update(&container, |manifest| {
            manifest["status"] = status.into();
            manifest["delivery"] = serde_json::Value::Null;
            Ok(())
        })
        .unwrap();
        Manifest::read(&container).unwrap()
    };

    let preparing = crash("preparing").await;
    let running = crash("running").await;
    let finalizing = crash("finalizing").await;
    // This one is alive, so its files and its record stay as they are.
    let alive = fixture.start("alive").await;
    let alive_manifest = Manifest::read(alive.container_path()).unwrap();

    reaper::sweep(&fixture.managed, retention, now);

    assert!(!preparing.container.exists(), "it had not started");
    assert!(!fixture.has_branch(&preparing));
    for manifest in [&running, &finalizing] {
        assert_eq!(state_of(manifest), Some(State::Resumable));
        assert!(manifest.checkout().join("work.txt").is_file());
    }

    reaper::sweep(&fixture.managed, retention, later);

    for manifest in [&running, &finalizing] {
        assert_eq!(state_of(manifest), Some(State::Pending));
        assert!(!manifest.checkout().exists(), "nobody resumed it");
        assert_eq!(
            run_git(
                &fixture.repo,
                &["show", &format!("{}:work.txt", manifest.branch)]
            ),
            "unfinished\n"
        );
    }
    assert_eq!(
        Manifest::read(alive.container_path()).unwrap().status,
        alive_manifest.status
    );
    assert!(alive.worktree_root().is_dir());
}

/// A user can merge a branch after its session closed. No session settles the
/// changes then, so the branch would stay forever.
#[tokio::test]
async fn cleanup_deletes_a_branch_that_was_merged_without_its_session() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let now = crate::runtime::subagent_runtime::now_ms();
    let retention = 14 * DAY;
    let parent = fixture.current_branch();
    let agent = fixture.deliver("agent", &[("agent.txt", "agent\n")]).await;

    // While the parent looks at the branch its files have the changes, too, but
    // that ends when it goes back.
    for look in [vec!["checkout", "--quiet"], vec!["checkout", "--detach"]] {
        let look = [look, vec![agent.branch.as_str()]].concat();
        run_git(&fixture.repo, &look);
        reaper::sweep(&fixture.managed, retention, now);
        run_git(&fixture.repo, &["checkout", "--quiet", &parent]);
        reaper::sweep(&fixture.managed, retention, now);
        assert_eq!(state_of(&agent), Some(State::Pending), "{look:?}");
        assert!(fixture.has_branch(&agent), "{look:?}");
    }

    run_git(
        &fixture.repo,
        &["merge", "--quiet", "--no-edit", &agent.branch],
    );
    reaper::sweep(&fixture.managed, retention, now);

    assert_eq!(state_of(&agent), Some(State::Integrated));
    assert!(!fixture.has_branch(&agent));
}

/// A branch that another worktree has checked out cannot be deleted with the
/// rest. Only the record of the changes still says that it has to go.
#[tokio::test]
async fn cleanup_deletes_a_settled_branch_once_no_worktree_uses_it() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let now = crate::runtime::subagent_runtime::now_ms();
    let retention = 14 * DAY;
    let later = now + (15 * DAY).as_millis() as u64;
    let agent = fixture.deliver("agent", &[("agent.txt", "agent\n")]).await;
    let review = fixture.scratch.0.join("review");
    let review = review.to_str().unwrap();
    run_git(
        &fixture.repo,
        &["worktree", "add", "--quiet", review, &agent.branch],
    );
    fixture.write("agent.txt", "agent\n");
    assert_eq!(fixture.reminders(), Vec::<String>::new());
    assert_eq!(state_of(&agent), Some(State::Integrated));
    reaper::sweep(&fixture.managed, retention, later);
    assert!(fixture.has_branch(&agent));

    run_git(&fixture.repo, &["worktree", "remove", review]);
    reaper::sweep(&fixture.managed, retention, later);

    assert!(!fixture.has_branch(&agent));
    assert!(!agent.container.exists());
}

/// Git can fail for a while, for example until somebody accepts its license
/// after an update. That says nothing about the branches.
#[tokio::test]
async fn cleanup_settles_nothing_while_git_cannot_tell() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let now = crate::runtime::subagent_runtime::now_ms();
    let pending = fixture.deliver("pending", &[("a.txt", "a\n")]).await;
    let git_dir = fixture.repo.join(".git");
    // Git does not recognize a repository without the first of these, and an
    // empty reference is what a power failure can leave behind.
    for damaged in ["HEAD", &format!("refs/heads/{}", pending.branch)] {
        let damaged = git_dir.join(damaged);
        let contents = fs::read(&damaged).unwrap();
        fs::write(&damaged, "").unwrap();
        reaper::sweep(&fixture.managed, 14 * DAY, now);
        fs::write(&damaged, contents).unwrap();

        assert_eq!(
            state_of(&pending),
            Some(State::Pending),
            "{}",
            damaged.display()
        );
        assert!(fixture.has_branch(&pending));
    }
}

#[tokio::test]
async fn records_expire_once_nothing_needs_them() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let now = crate::runtime::subagent_runtime::now_ms();
    let retention = 14 * DAY;
    let later = now + (15 * DAY).as_millis() as u64;
    let pending = fixture.deliver("pending", &[("a.txt", "a\n")]).await;
    let mut discarded = fixture.deliver("discarded", &[("b.txt", "b\n")]).await;
    let lease = discarded.lease().unwrap().unwrap();
    discarded.settle(State::Discarded, None).unwrap();
    drop(lease);
    // Deleting the branch is how a user drops changes without the parent. Git
    // deletes the commit as well after a while.
    let dropped = fixture.deliver("dropped", &[("c.txt", "c\n")]).await;
    run_git(&fixture.repo, &["branch", "--quiet", "-D", &dropped.branch]);
    run_git(&fixture.repo, &["prune", "--expire=now"]);

    reaper::sweep(&fixture.managed, retention, now);
    assert_eq!(state_of(&dropped), Some(State::Discarded));
    assert!(discarded.container.join("delivery.patch").is_file());

    reaper::sweep(&fixture.managed, retention, later);
    assert!(!discarded.container.exists());
    assert_eq!(state_of(&pending), Some(State::Pending));
    assert!(fixture.has_branch(&pending));

    // A repository can be missing for a while, such as one that is moved.
    let moved = fixture.scratch.0.join("moved");
    fs::rename(&fixture.repo, &moved).unwrap();
    reaper::sweep(&fixture.managed, retention, later);
    fs::rename(&moved, &fixture.repo).unwrap();
    let much_later = later + (30 * DAY).as_millis() as u64;
    reaper::sweep(&fixture.managed, retention, much_later);
    assert_eq!(state_of(&pending), Some(State::Pending));

    fs::rename(&fixture.repo, &moved).unwrap();
    reaper::sweep(&fixture.managed, retention, much_later);
    assert!(pending.container.exists());
    reaper::sweep(
        &fixture.managed,
        retention,
        much_later + (15 * DAY).as_millis() as u64,
    );
    assert!(!pending.container.exists());
}
