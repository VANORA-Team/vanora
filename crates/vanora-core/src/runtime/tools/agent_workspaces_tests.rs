//! `agent_workspaces` writes into the parent's checkout, so these run it
//! against a real repository and look at what ends up there.

use std::fs;

use pretty_assertions::assert_eq;

use super::{
    agent_workspaces::{SettleContext, run},
    subagent_sync_tests::sync_test_config,
    *,
};
use crate::runtime::{
    classifier::test_support::MockTransport,
    permissions::PermissionPreset,
    subagent_workspace::{
        DeliveryOwner,
        delivery::{self, Manifest},
    },
    tool_command::LocalToolCommandExecutor,
};

const SESSION: &str = "parent-session";

struct Fixture {
    _directory: tempfile::TempDir,
    repo: PathBuf,
    workspace: ToolWorkspace,
    config: SubagentConfig,
    permissions: SessionPermissions,
}

fn git(repo: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .current_dir(repo)
        .args(["-c", "user.name=Test", "-c", "user.email=test@localhost"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

/// `count` numbered lines, some of them replaced.
fn lines(count: usize, changes: &[(usize, &str)]) -> String {
    (1..=count)
        .map(|number| {
            changes
                .iter()
                .find(|(changed, _)| *changed == number)
                .map_or(format!("line {number}\n"), |(_, text)| format!("{text}\n"))
        })
        .collect()
}

impl Fixture {
    /// `None` where the build is in the temporary folder, which worktree
    /// isolation refuses.
    fn new() -> Option<Self> {
        let build = std::env::current_exe().unwrap();
        let target = build.parent().unwrap().parent().unwrap();
        let temporary = dunce::canonicalize(std::env::temp_dir()).unwrap();
        if dunce::canonicalize(target).unwrap().starts_with(temporary) {
            eprintln!("skipped: the build's target folder is in the temporary folder");
            return None;
        }
        let directory = tempfile::tempdir_in(target).unwrap();
        let repo = directory.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        let repo = dunce::canonicalize(&repo).unwrap();
        git(&repo, &["init", "--quiet"]);
        // The developer's own Git settings do not decide the line endings.
        git(&repo, &["config", "core.autocrlf", "false"]);
        fs::write(repo.join("shared.txt"), lines(9, &[])).unwrap();
        fs::write(repo.join("other.txt"), "other\n").unwrap();
        git(&repo, &["add", "--all"]);
        git(&repo, &["commit", "--quiet", "--message", "base"]);
        let mut config = sync_test_config(&repo, MockTransport::with_responses(Vec::new()));
        config.agent_user_dir = directory.path().join("data/agents");
        config.request_options.session_id = Some(SESSION.to_owned());
        Some(Self {
            workspace: ToolWorkspace::local(&repo).unwrap(),
            _directory: directory,
            repo,
            config,
            permissions: SessionPermissions::from_axes(
                PermissionPreset::FullAccess.axes(),
                PermissionRules::empty(),
                false,
            ),
        })
    }

    /// Start the subagent `reference` of `session`, which works in the result.
    async fn start(&self, reference: &str, session: &str) -> IsolatedSubagentWorkspace {
        let executor: Arc<dyn ToolCommandExecutor> = Arc::new(LocalToolCommandExecutor::default());
        let isolated = IsolatedSubagentWorkspace::prepare(
            &self.repo,
            &self.workspace,
            &executor,
            &self.config.worktree_directory().unwrap(),
        )
        .await
        .unwrap();
        isolated
            .set_owner(&DeliveryOwner {
                reference: reference.to_owned(),
                session: Some(session.to_owned()),
                origin: None,
                agent: "worker".to_owned(),
                task: "change files".to_owned(),
            })
            .unwrap();
        isolated
    }

    async fn deliver(&self, reference: &str, files: &[(&str, &str)]) -> PathBuf {
        self.deliver_for(SESSION, reference, files).await
    }

    async fn deliver_for(&self, session: &str, reference: &str, files: &[(&str, &str)]) -> PathBuf {
        let isolated = self.start(reference, session).await;
        for (path, contents) in files {
            fs::write(isolated.worktree_root().join(path), contents).unwrap();
        }
        let container = isolated.container_path().to_path_buf();
        isolated
            .finish_delivery(CheckoutRetention::Remove)
            .await
            .unwrap();
        container
    }

    async fn settle(&mut self, input: Value) -> ToolResult {
        run(
            &input,
            SettleContext {
                call_id: "settle",
                root: &self.repo,
                workspace: &self.workspace,
                permissions: &mut self.permissions,
                interaction: None,
                session_allowed_tools: &mut HashSet::new(),
                reviewer: None,
                config: &self.config,
                background_subagents: None,
                active_workflows: Vec::new(),
                cancellation: &CancellationToken::new(),
            },
        )
        .await
        .unwrap_or_else(|error| ToolResult::text(format!("{error:#}"), true))
    }

    fn read(&self, path: &str) -> String {
        fs::read_to_string(self.repo.join(path)).unwrap()
    }
}

fn state_of(container: &Path) -> Option<SubagentDeliveryState> {
    Manifest::read(container).unwrap().state()
}

/// Two agents changed the same line. The first one's changes merge with the
/// parent's uncommitted work. The second one's conflict with the result, and
/// must not be written by halves.
#[tokio::test]
async fn integrating_two_agents_keeps_the_parents_work_and_reports_their_conflict() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    fs::write(fixture.repo.join("shared.txt"), lines(9, &[(1, "parent")])).unwrap();
    let first = fixture
        .deliver(
            "first",
            &[("shared.txt", &lines(9, &[(1, "parent"), (9, "first")]))],
        )
        .await;
    let second = fixture
        .deliver(
            "second",
            &[
                ("shared.txt", &lines(9, &[(1, "parent"), (9, "second")])),
                ("added.txt", "added\n"),
            ],
        )
        .await;
    fs::write(
        fixture.repo.join("shared.txt"),
        lines(9, &[(1, "parent"), (4, "parent")]),
    )
    .unwrap();

    let preview = fixture
        .settle(json!({"action": "preview", "task": "first"}))
        .await;
    assert!(
        !preview.is_error && preview.content.contains("shared.txt: merges"),
        "{}",
        preview.content
    );
    assert_eq!(
        fixture.read("shared.txt"),
        lines(9, &[(1, "parent"), (4, "parent")])
    );

    let result = fixture
        .settle(json!({"action": "integrate", "task": "first"}))
        .await;
    assert!(!result.is_error, "{}", result.content);
    let merged = lines(9, &[(1, "parent"), (4, "parent"), (9, "first")]);
    assert_eq!(fixture.read("shared.txt"), merged);
    assert_eq!(
        git(&fixture.repo, &["status", "--porcelain"]),
        " M shared.txt\n",
        "nothing is committed or staged"
    );
    assert_eq!(state_of(&first), Some(SubagentDeliveryState::Integrated));

    let result = fixture
        .settle(json!({"action": "integrate", "task": "second"}))
        .await;
    assert!(
        result.is_error
            && result
                .content
                .contains("shared.txt: both changed the same lines")
            && result.content.contains("second"),
        "{}",
        result.content
    );
    assert_eq!(fixture.read("shared.txt"), merged);
    assert!(!fixture.repo.join("added.txt").exists());

    // The parent takes the file that fits, and resolves the other by hand.
    let result = fixture
        .settle(json!({"action": "integrate", "task": "second", "paths": ["added.txt"]}))
        .await;
    assert!(!result.is_error, "{}", result.content);
    assert_eq!(fixture.read("added.txt"), "added\n");
    assert_eq!(state_of(&second), Some(SubagentDeliveryState::Pending));
    let result = fixture
        .settle(json!({"action": "integrate", "task": "second", "conflicts": "markers"}))
        .await;
    assert!(
        !result.is_error && result.content.contains("Conflict markers"),
        "{}",
        result.content
    );
    assert!(fixture.read("shared.txt").contains("<<<<<<< "));
    assert_eq!(state_of(&second), Some(SubagentDeliveryState::Pending));
    let root = fixture.config.worktree_directory().unwrap();
    let reminder = delivery::take_reminders(&root, SESSION, &[]).lines;
    assert!(
        reminder.len() == 1 && reminder[0].contains("Conflict markers are left in shared.txt"),
        "{reminder:?}"
    );
    delivery::settle_integrated(&root, SESSION);
    assert_eq!(state_of(&second), Some(SubagentDeliveryState::Pending));
    fs::write(
        fixture.repo.join("shared.txt"),
        lines(9, &[(9, "first and second")]),
    )
    .unwrap();
    delivery::settle_integrated(&root, SESSION);
    assert_eq!(state_of(&second), Some(SubagentDeliveryState::Integrated));
    assert_eq!(
        git(
            &fixture.repo,
            &[
                "branch",
                "--list",
                "vanora/subagent/*",
                "--format=%(refname)"
            ]
        ),
        ""
    );
}

/// The files come from the subagent, so its changes get no further than the
/// same edits by the parent would.
#[tokio::test]
async fn integrating_follows_the_permission_rules_for_every_file() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let container = fixture
        .deliver(
            "agent",
            &[("other.txt", "changed\n"), ("secret.txt", "changed\n")],
        )
        .await;
    fixture.permissions.rules =
        PermissionRules::from_value(&json!({"deny": ["Edit(secret.txt)"]})).unwrap();

    let result = fixture
        .settle(json!({"action": "integrate", "task": "agent"}))
        .await;

    assert!(
        result.is_error && result.content.contains("secret.txt"),
        "{}",
        result.content
    );
    assert_eq!(fixture.read("other.txt"), "other\n");
    assert!(!fixture.repo.join("secret.txt").exists());
    assert_eq!(state_of(&container), Some(SubagentDeliveryState::Pending));
}

#[tokio::test]
async fn unfinished_and_foreign_changes_are_settled_only_by_whom_they_belong_to() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let foreign = fixture
        .deliver_for("another-session", "foreign", &[("other.txt", "foreign\n")])
        .await;
    // This one was cancelled with work its worktree alone has.
    let stopped = fixture.start("stopped", SESSION).await;
    let container = stopped.container_path().to_path_buf();
    let discard = json!({"action": "discard", "task": "stopped", "reason": "not needed"});
    let running = fixture.settle(discard.clone()).await;
    assert!(
        running.is_error && running.content.contains("still works"),
        "{}",
        running.content
    );
    stopped
        .finish_delivery(CheckoutRetention::ForResume)
        .await
        .unwrap();
    assert!(
        !container.exists(),
        "an agent that changed nothing leaves nothing"
    );
    let stopped = fixture.start("stopped", SESSION).await;
    let container = stopped.container_path().to_path_buf();
    fs::write(stopped.worktree_root().join("other.txt"), "first\n").unwrap();
    stopped
        .finish_delivery(CheckoutRetention::ForResume)
        .await
        .unwrap();
    // Somebody looked into it, and changed it again.
    fs::write(container.join("worktree/other.txt"), "second\n").unwrap();

    let refused = fixture
        .settle(json!({"action": "discard", "task": "foreign"}))
        .await;
    assert!(
        refused.is_error && refused.content.contains("another session"),
        "{}",
        refused.content
    );
    assert_eq!(state_of(&foreign), Some(SubagentDeliveryState::Pending));

    let deferred = fixture
        .settle(json!({"action": "defer", "task": "stopped"}))
        .await;
    assert!(deferred.is_error, "deferring says until when or why");

    let discarded = fixture.settle(discard).await;
    assert!(!discarded.is_error, "{}", discarded.content);
    assert_eq!(state_of(&container), Some(SubagentDeliveryState::Discarded));
    assert!(!container.join("worktree").exists());
    assert_eq!(fixture.read("other.txt"), "other\n");
    let patch = fs::read_to_string(container.join("delivery.patch")).unwrap();
    assert!(
        patch.contains("+second"),
        "a mistake can be undone: {patch}"
    );
}
