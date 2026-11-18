use std::fs::{self, File, FileTimes};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, UNIX_EPOCH};

use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use vanora_core::{EntryId, SessionId, SessionMetadata, SessionSnapshot, SessionStore};

const PROVIDER: &str = "headless-session-fixture";
const MODEL: &str = "fixture-model";

#[test]
fn lists_saved_sessions_without_home_or_provider_configuration() {
    let project = TestProject::new();
    let store = SessionStore::project(&project.0);

    assert!(successful_stdout(project.offline_output(&["--list-sessions"])).is_empty());
    assert!(!store.sessions_dir().exists());

    let named = create_session(&store, Some("Review <draft>"));
    let leaf = append_message(&store, named.id, "saved message");
    let unnamed = create_session(&store, None);
    let output = successful_stdout(project.offline_output(&["--list-sessions"]));
    let mut sessions: Vec<Value> = output
        .lines()
        .map(|line| serde_json::from_str(line).expect("one JSON session summary per line"))
        .collect();
    sessions.sort_by(|left, right| left["id"].as_str().cmp(&right["id"].as_str()));
    let mut expected = [
        json!({
            "id": named.id,
            "name": "Review <draft>",
            "createdAtMs": named.created_at_ms,
            "entryCount": 1,
            "activeLeaf": leaf,
        }),
        json!({
            "id": unnamed.id,
            "name": null,
            "createdAtMs": unnamed.created_at_ms,
            "entryCount": 0,
            "activeLeaf": null,
        }),
    ];
    expected.sort_by(|left, right| left["id"].as_str().cmp(&right["id"].as_str()));
    assert_eq!(sessions, expected);
}

#[test]
fn exports_the_saved_session_tree_without_home_or_provider_configuration() {
    let project = TestProject::new();
    let store = SessionStore::project(&project.0);
    let session = create_session(&store, Some("Export fixture"));
    let root = append_message(&store, session.id, "<script>fixture</script> & text");
    append_message(&store, session.id, "inactive sibling");
    store.fork(session.id, root).expect("branch from root");
    let leaf = append_message(&store, session.id, "active sibling");

    let id = session.id.to_string();
    successful_stdout(project.offline_output(&["--export", &id]));
    let rendered = fs::read_to_string(project.0.join(format!("vanora-session-{id}.html")))
        .expect("read default HTML export in project directory");
    assert!(rendered.contains("<title>Export fixture</title>"));
    assert!(rendered.contains("Content-Security-Policy"));
    assert!(rendered.contains("&lt;script&gt;fixture&lt;/script&gt; &amp; text"));
    assert!(!rendered.contains("<script>"));
    assert!(rendered.contains("inactive sibling"));
    assert!(rendered.contains(&format!("Active leaf: <code>{leaf}</code>")));

    let destination = project.0.join("review history.html");
    fs::write(&destination, "old export").expect("write an earlier export");
    successful_stdout(project.offline_output(&["--export", &id, "review history.html"]));
    assert_eq!(
        fs::read_to_string(destination).expect("read named HTML export"),
        rendered
    );
}

#[test]
fn export_rejects_an_output_path_in_use_by_session_storage() {
    let project = TestProject::new();
    let store = SessionStore::project(&project.0);
    let id = create_session(&store, None).id.to_string();
    let output = format!(".vanora/sessions/{id}.jsonl");
    let path = project.0.join(&output);
    let original = fs::read(&path).expect("read original session");

    let result = project.offline_output(&["--export", &id, &output]);
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("would overwrite session storage"));
    assert_eq!(fs::read(&path).expect("session still readable"), original);
}

#[test]
fn export_rejects_invalid_and_unknown_session_ids() {
    let project = TestProject::new();
    let missing_id = SessionId::new().to_string();

    for id in ["invalid-id", &missing_id] {
        let output = project.offline_output(&["--export", id, "out.html"]);
        assert!(
            !output.status.success(),
            "export unexpectedly succeeded for {id}"
        );
        assert!(output.stdout.is_empty());
        assert!(String::from_utf8_lossy(&output.stderr).contains(id));
        assert!(!project.0.join("out.html").exists());
    }
}

#[tokio::test]
async fn continue_resumes_the_most_recently_modified_session() {
    let project = TestProject::new();
    let store = SessionStore::project(&project.0);
    create_session(&store, Some("First fixture"));
    create_session(&store, Some("Second fixture"));
    let sessions = store
        .list_sessions()
        .expect("list sessions by creation order");
    let newer_created = &sessions[0];
    let resumed = &sessions[1];
    append_message(&store, resumed.id, "message from the reactivated session");

    let older = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    for (id, modified) in [
        (newer_created.id, older),
        (resumed.id, older + Duration::from_secs(60)),
    ] {
        File::options()
            .write(true)
            .open(store.sessions_dir().join(format!("{id}.jsonl")))
            .expect("open saved session to set its modification time")
            .set_times(FileTimes::new().set_modified(modified))
            .expect("set a deterministic modification time");
    }

    let state = project.rpc_state(&["-c"]).await;
    assert_eq!(state["sessionId"], json!(resumed.id));
    assert_eq!(state["sessionName"], json!(resumed.display_name));
    assert_eq!(state["messageCount"], 1);
    assert_eq!(
        store
            .list_sessions()
            .expect("list sessions after resume")
            .len(),
        2
    );
}

#[tokio::test]
async fn continue_creates_a_persisted_session_when_the_project_has_none() {
    let project = TestProject::new();
    let state = project
        .rpc_state(&["--continue", "--provider", PROVIDER, "--model", MODEL])
        .await;

    let id = serde_json::from_value(state["sessionId"].clone()).expect("new persisted session ID");
    let store = SessionStore::project(&project.0);
    let session = store.load(id).expect("new session saved in project");
    assert_eq!(session.metadata.0["provider"], PROVIDER);
    assert_eq!(state["messageCount"], 0);
}

#[test]
fn continue_conflicts_with_an_explicit_session_choice() {
    let project = TestProject::new();
    let id = SessionId::new().to_string();
    for selection in [vec!["--session", &id], vec!["--no-session"]] {
        let output = project
            .command()
            .arg("--continue")
            .args(selection)
            .output()
            .expect("run CLI with conflicting session options");
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("cannot be used with"));
    }
}

struct TestProject(PathBuf);

impl TestProject {
    fn new() -> Self {
        let path = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("vanora-local-sessions-{}", SessionId::new()));
        fs::create_dir(&path).expect("create isolated test project directory");
        Self(path)
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_vanora"));
        command
            .env_clear()
            .current_dir(env!("CARGO_TARGET_TMPDIR"))
            .arg("--tool-dir")
            .arg(&self.0);
        command
    }

    fn offline_output(&self, args: &[&str]) -> Output {
        let unavailable_config = self.0.join("invalid-models.json");
        fs::write(&unavailable_config, "{")
            .expect("write deliberately invalid model configuration");
        self.command()
            .env("VANORA_MODELS_PATH", unavailable_config)
            .args(args)
            .output()
            .expect("run local session command")
    }

    async fn rpc_state(&self, args: &[&str]) -> Value {
        let models = json!({
            "providers": {
                (PROVIDER): {
                    "api": "openai-completions",
                    "apiKey": "session-fixture-key",
                    "baseUrl": "http://127.0.0.1:9/v1",
                    "models": [{"id": MODEL}],
                },
            },
        });
        let models_path = self.0.join("models.json");
        fs::write(&models_path, models.to_string()).expect("write loopback-only model config");
        let mut child = tokio::process::Command::from(self.command())
            .env("USERPROFILE", &self.0)
            .env("VANORA_MODELS_PATH", models_path)
            .env("AWS_EC2_METADATA_DISABLED", "true")
            .args(args)
            .args([
                "--mode",
                "rpc",
                "--no-context-files",
                "--no-skills",
                "--no-prompt-templates",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("start local JSONL RPC");
        let input = b"{\"type\":\"get_state\",\"id\":\"session-test\"}\n";
        child
            .stdin
            .take()
            .expect("RPC stdin")
            .write_all(input)
            .await
            .expect("send get_state and close RPC stdin");
        let output = tokio::time::timeout(Duration::from_secs(15), child.wait_with_output())
            .await
            .expect("local get_state completes before timeout")
            .expect("collect RPC output");
        let output = successful_stdout(output);
        let response: Value =
            serde_json::from_str(&output).expect("decode single get_state response");
        assert_eq!(response["id"], "session-test");
        assert_eq!(response["success"], true, "RPC response: {response}");
        response["data"].clone()
    }
}

impl Drop for TestProject {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn create_session(store: &SessionStore, name: Option<&str>) -> SessionSnapshot {
    store
        .create(SessionMetadata::new(
            json!({"provider": PROVIDER, "model": MODEL, "name": name}),
        ))
        .expect("create fixture session")
}

fn append_message(store: &SessionStore, id: SessionId, text: &str) -> EntryId {
    store
        .append(id, "message", json!({"type": "user", "payload": text}))
        .expect("append test message")
        .id
}

fn successful_stdout(output: Output) -> String {
    assert!(
        output.status.success(),
        "Vanora exited with {}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("CLI prints UTF-8")
}
