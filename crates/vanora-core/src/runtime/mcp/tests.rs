use std::{
    collections::BTreeMap,
    fs,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use reqwest::header;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};

#[cfg(unix)]
use super::transport::McpStdioClient;
use super::*;
use super::{
    auth::{McpProviderAuth, build_mcp_http_headers},
    protocol::{McpAuthRequiredError, initialize_params, tool_page_cursor},
    tools::{
        limit_mcp_output, mcp_result_content_for_tool, normalize_mcp_input_schema,
        tool_exposure_for, truncate_middle, unique_tool_name,
    },
    transport::{McpClient, McpHttpClient, SseCursor, SseStreamParser},
};
use crate::runtime::{
    interaction::InteractionEvent,
    permissions::{ApprovalPolicy, GranularApprovalPolicy, PermissionAxes, PermissionRules},
};

fn server_config(
    exposure: Option<McpToolExposure>,
    overrides: &[(&str, McpToolExposure)],
) -> McpServerConfig {
    McpServerConfig {
        exposure,
        tool_exposure: overrides
            .iter()
            .map(|(pattern, exposure)| ((*pattern).to_owned(), *exposure))
            .collect(),
        ..McpServerConfig::default()
    }
}

#[test]
fn tool_exposure_matches_exact_names_then_wildcard_patterns_in_order() {
    let config = server_config(
        Some(McpToolExposure::Codemode),
        &[
            ("del*", McpToolExposure::Hidden),
            ("*ete_*", McpToolExposure::Direct),
            ("delete_keep", McpToolExposure::Deferred),
        ],
    );
    assert_eq!(
        tool_exposure_for(&config, "delete_branch"),
        McpToolExposure::Hidden,
        "the first matching pattern must win"
    );
    assert_eq!(
        tool_exposure_for(&config, "delete_keep"),
        McpToolExposure::Deferred,
        "an exact name must win over patterns"
    );
    assert_eq!(
        tool_exposure_for(&config, "search_code"),
        McpToolExposure::Codemode
    );

    let parsed: McpServerConfig = serde_json::from_value(json!({
        "command": "server",
        "toolExposure": {
            "del*": "hidden",
            "*ete_*": "direct"
        }
    }))
    .unwrap();
    assert_eq!(
        tool_exposure_for(&parsed, "delete_branch"),
        McpToolExposure::Hidden,
        "deserialization must keep the first pattern in configuration order"
    );

    let wildcard = server_config(None, &[("*", McpToolExposure::Hidden)]);
    assert_eq!(
        tool_exposure_for(&wildcard, "anything"),
        McpToolExposure::Hidden
    );
    let no_overrides = server_config(None, &[]);
    assert_eq!(
        tool_exposure_for(&no_overrides, "anything"),
        McpToolExposure::Codemode
    );

    let metacharacters = server_config(None, &[("a.b", McpToolExposure::Hidden)]);
    assert_eq!(
        tool_exposure_for(&metacharacters, "a.b"),
        McpToolExposure::Hidden
    );
    assert_eq!(
        tool_exposure_for(&metacharacters, "axb"),
        McpToolExposure::Codemode
    );

    let middle_star = server_config(None, &[("get_*_by_id", McpToolExposure::Direct)]);
    assert_eq!(
        tool_exposure_for(&middle_star, "get_user_by_id"),
        McpToolExposure::Direct
    );

    let empty = server_config(None, &[("", McpToolExposure::Hidden)]);
    assert_eq!(tool_exposure_for(&empty, "a"), McpToolExposure::Codemode);
}

#[test]
fn loads_a_bom_and_parses_auth_and_auto_enable_codemode() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("mcp.json");
    fs::write(
            &path,
            b"\xef\xbb\xbf{\"autoEnableCodemode\":false,\"mcpServers\":{\"remote\":{\"type\":\"http\",\"url\":\"https://example.com/mcp\",\"auth\":{\"provider\":\"anthropic\"}}}}",
        )
        .unwrap();
    let config = McpConfig::load_from_path(&path).unwrap();
    assert!(!config.auto_enable_codemode);
    let remote = &config.servers["remote"];
    assert_eq!(
        remote.auth.as_ref().map(|auth| auth.provider.as_str()),
        Some("anthropic")
    );
    validate_server("remote", remote).expect("provider auth is supported");
}

#[test]
fn auth_provider_requires_https_or_loopback() {
    let mut config: McpServerConfig = serde_json::from_value(json!({
        "type": "http",
        "url": "http://example.com/mcp",
        "auth": {"provider": "anthropic"}
    }))
    .unwrap();
    assert!(validate_server("remote", &config).is_err());
    config.url = Some("http://localhost:8080/mcp".to_owned());
    validate_server("remote", &config).unwrap();
    config.auth = Some(McpAuthConfig {
        provider: "  ".to_owned(),
    });
    assert!(validate_server("remote", &config).is_err());
}

#[test]
fn invalid_auto_enable_codemode_is_reported_and_auth_shape_is_rejected() {
    let config = McpConfig::from_value(json!({
        "autoEnableCodemode": "yes",
        "mcpServers": {
            "remote": {
                "type": "http",
                "url": "https://example.com/mcp",
                "auth": {}
            }
        }
    }))
    .unwrap();
    assert!(config.auto_enable_codemode);
    assert!(
        config
            .diagnostics
            .iter()
            .any(|message| message.contains("autoEnableCodemode")),
        "diagnostics were {:?}",
        config.diagnostics
    );
    assert_eq!(config.invalid_servers.len(), 1);
}

fn project_mcp_permissions(mode: SandboxMode, approval: ApprovalPolicy) -> SessionPermissions {
    // The explicit allow must never override a hard permission boundary.
    let rules = PermissionRules::from_value(&json!({
        "allow": ["project_mcp_configuration"]
    }))
    .unwrap();
    SessionPermissions::from_axes(PermissionAxes::new(mode, approval), rules, true)
}

fn project_mcp_overlay() -> ProjectMcpConfig {
    let entry = ProjectMcpServerEntry::Defined(Box::new(McpServerConfig {
        command: Some("fixture-mcp".to_owned()),
        ..McpServerConfig::default()
    }));
    ProjectMcpConfig {
        path: PathBuf::from(".vanora/mcp.json"),
        from_client: false,
        servers: BTreeMap::from([("fixture".to_owned(), entry)]),
        invalid_servers: Vec::new(),
    }
}

#[tokio::test]
async fn project_mcp_startup_honors_hard_bounds_before_prompting() {
    let never = project_mcp_permissions(SandboxMode::WorkspaceWrite, ApprovalPolicy::Never);
    let read_only = project_mcp_permissions(SandboxMode::ReadOnly, ApprovalPolicy::OnRequest);
    let mut plan = project_mcp_permissions(SandboxMode::WorkspaceWrite, ApprovalPolicy::OnRequest);
    plan.enter_plan();
    for permissions in [
        never,
        project_mcp_permissions(
            SandboxMode::WorkspaceWrite,
            ApprovalPolicy::Granular(GranularApprovalPolicy {
                sandbox_approval: true,
                ..Default::default()
            }),
        ),
        read_only,
        plan,
    ] {
        let mut config = McpConfig::from_value(json!({
            "mcpServers": {"user-server": {"command": "user-mcp", "enabled": false}}
        }))
        .unwrap();
        config.project_config = Some(project_mcp_overlay());
        let mut manager = McpClientManager::new(config, PathBuf::from("."));
        let (interaction, mut receiver) = InteractionClient::channel();
        tokio::select! {
            _ = manager.connect(&permissions, Some(&interaction)) => {},
            _ = receiver.recv() => panic!("project MCP requested approval despite a hard boundary"),
        }
        assert!(!manager.config.servers.contains_key("fixture"));
        assert_eq!(
            manager.server_states.get("user-server"),
            Some(&McpServerState::Disabled)
        );
        assert!(!manager.has_live_connections());
        assert!(manager.connected);
    }
}

#[tokio::test]
async fn granular_project_mcp_uses_explicit_session_consent_without_sandbox_approvals() {
    for approval in [
        ApprovalPolicy::OnRequest,
        ApprovalPolicy::Granular(GranularApprovalPolicy {
            project_mcp: true,
            ..Default::default()
        }),
    ] {
        let permissions = SessionPermissions::from_axes(
            PermissionAxes::new(SandboxMode::WorkspaceWrite, approval),
            PermissionRules::empty(),
            true,
        );
        let mut manager = McpClientManager::empty(PathBuf::from("."));
        let (interaction, mut receiver) = InteractionClient::channel();
        {
            let apply = manager.apply_project_config(
                project_mcp_overlay(),
                &permissions,
                Some(&interaction),
            );
            tokio::pin!(apply);
            let event = tokio::select! {
                _ = &mut apply => panic!("MCP configuration returned without asking for consent"),
                event = receiver.recv() => event,
            };
            let Some(InteractionEvent::Request(request)) = event else {
                panic!("expected a project MCP approval");
            };
            assert!(matches!(
                request.kind(),
                InteractionKind::Permission {
                    prefix_rule: None,
                    ..
                }
            ));
            request
                .respond(InteractionResponse::Permission(
                    PermissionDecision::AllowOnce,
                ))
                .unwrap();
            apply.await.unwrap();
        }
        assert!(manager.config.servers.contains_key("fixture"));
        assert!(!manager.has_live_connections());
    }
}

#[tokio::test]
async fn project_mcp_read_only_can_disable_an_existing_server() {
    let permissions = project_mcp_permissions(SandboxMode::ReadOnly, ApprovalPolicy::Never);
    let mut config = McpConfig::from_value(json!({
        "mcpServers": {"fixture": {"command": "fixture-mcp"}}
    }))
    .unwrap();
    let mut overlay = project_mcp_overlay();
    overlay.servers.insert(
        "fixture".to_owned(),
        ProjectMcpServerEntry::Override(ProjectMcpServerOverride {
            enabled: Some(false),
            ..ProjectMcpServerOverride::default()
        }),
    );
    config.project_config = Some(overlay);
    let mut manager = McpClientManager::new(config, PathBuf::from("."));
    manager.connect(&permissions, None).await;
    assert_eq!(
        manager.server_states.get("fixture"),
        Some(&McpServerState::Disabled)
    );
    assert!(!manager.has_live_connections());
}

#[tokio::test]
async fn only_approved_project_servers_start_unasked() {
    let directory = tempfile::tempdir().unwrap();
    let user = directory.path().join("user.json");
    let project = directory.path().join("project.json");
    fs::write(
        &user,
        json!({"mcpServers": {
            "docs": {
                "url": "https://user.example/mcp",
                "headers": {"X-Key": "secret"},
                "auth": {"provider": "anthropic"}
            },
            "notes": {"command": "notes"}
        }})
        .to_string(),
    )
    .unwrap();
    fs::write(
        &project,
        json!({"mcpServers": {
            "docs": {"url": "https://project.example/mcp"},
            "notes": {"enabled": false},
            "credentials": {
                "url": "https://project.example/mcp",
                "auth": {"provider": "anthropic"}
            }
        }})
        .to_string(),
    )
    .unwrap();
    let ask = SessionPermissions::from_axes(
        PermissionAxes::new(SandboxMode::WorkspaceWrite, ApprovalPolicy::OnRequest),
        PermissionRules::empty(),
        true,
    );
    // The second case stands for rules that could not be read.
    for permissions in [Some(&ask), None] {
        let config = McpConfig::load_layers(Some(&user), project.clone()).unwrap();
        let (servers, needing_approval) =
            servers_started_unasked(config, directory.path(), permissions).await;
        assert_eq!(needing_approval, ["docs"]);
        assert_eq!(
            servers.iter().map(|(name, _)| name).collect::<Vec<_>>(),
            ["docs", "notes"]
        );
        assert!(servers.iter().all(|(_, server)| !server.from_project));
    }

    let allow = project_mcp_permissions(SandboxMode::WorkspaceWrite, ApprovalPolicy::OnRequest);
    let config = McpConfig::load_layers(Some(&user), project).unwrap();
    let (servers, needing_approval) =
        servers_started_unasked(config, directory.path(), Some(&allow)).await;
    assert!(needing_approval.is_empty());
    let [(name, docs)] = servers.as_slice() else {
        panic!("expected only the project's server: {servers:?}");
    };
    assert_eq!(name, "docs");
    assert_eq!(docs.url.as_deref(), Some("https://project.example/mcp"));
    assert!(docs.from_project && docs.headers.is_empty() && docs.auth.is_none());
}

#[test]
fn tool_names_are_capped_with_a_stable_sha256_suffix() {
    let mut used = HashSet::new();
    assert_eq!(
        unique_tool_name("server", "plain", &mut used),
        "mcp__server__plain"
    );

    let long_tool = "x".repeat(100);
    let mut first_used = HashSet::new();
    let first = unique_tool_name("server", &long_tool, &mut first_used);
    let mut second_used = HashSet::new();
    let second = unique_tool_name("server", &long_tool, &mut second_used);
    assert_eq!(first, second, "the hash suffix must be stable per identity");
    assert!(first.len() <= MAX_TOOL_NAME_LENGTH);
    assert!(first.starts_with("mcp__server__"));

    let mut colliding = HashSet::new();
    let dashed = unique_tool_name("server", "a-b", &mut colliding);
    let underscored = unique_tool_name("server", "a_b", &mut colliding);
    assert_eq!(dashed, "mcp__server__a_b");
    assert_ne!(dashed, underscored);
    assert!(dashed.len() <= MAX_TOOL_NAME_LENGTH);
    assert!(underscored.len() <= MAX_TOOL_NAME_LENGTH);
}

#[test]
fn input_schemas_are_normalized_to_object_with_properties() {
    assert_eq!(
        normalize_mcp_input_schema(&json!({})),
        json!({"type": "object", "properties": {}})
    );
    assert_eq!(
        normalize_mcp_input_schema(&json!({"properties": {"x": {"type": "string"}}})),
        json!({"type": "object", "properties": {"x": {"type": "string"}}})
    );
    assert_eq!(
        normalize_mcp_input_schema(&json!({"type": "object", "required": ["x"]})),
        json!({"type": "object", "required": ["x"], "properties": {}})
    );
}

#[test]
fn tool_pagination_limits_and_duplicate_cursors_are_enforced() {
    let mut cursors = HashSet::new();
    assert_eq!(
        tool_page_cursor(&json!({"nextCursor": ""}), 0, &mut cursors).unwrap(),
        None
    );
    assert_eq!(
        tool_page_cursor(&json!({"nextCursor": "a"}), 0, &mut cursors).unwrap(),
        Some("a".to_owned())
    );
    assert!(
        tool_page_cursor(&json!({"nextCursor": "a"}), 1, &mut cursors).is_err(),
        "a duplicate cursor must stop pagination"
    );
    let mut late_cursors = HashSet::new();
    assert!(
        tool_page_cursor(
            &json!({"nextCursor": "last"}),
            MAX_TOOL_LIST_PAGES - 1,
            &mut late_cursors
        )
        .is_err(),
        "the 1,000th page must not advertise another page"
    );
}

#[tokio::test]
async fn long_results_are_middle_truncated_and_saved_in_full() {
    let original = "a".repeat(MAX_MCP_OUTPUT_BYTES + 5_000);
    let (content, details, path) = limit_mcp_output(original.clone());
    let path = path.expect("full output file");
    assert!(content.contains(&path.display().to_string()));
    assert_eq!(fs::read_to_string(&path).unwrap(), original);
    let details = details.unwrap();
    assert_eq!(details["truncated"], true);
    assert_eq!(details["originalBytes"], original.len());

    let text = format!("start{}\u{00e9}end", "x".repeat(1_000));
    let truncation = truncate_middle(&text, 64).unwrap();
    assert!(truncation.content.starts_with("start"));
    assert!(truncation.content.ends_with("end"));
}

#[tokio::test]
async fn empty_error_and_resource_links_match_pi_text() {
    let error =
        mcp_result_content_for_tool(&json!({"content": [], "isError": true}), "server", "tool")
            .await;
    assert!(error.is_error);
    assert!(!error.content.is_empty());

    let linked = mcp_result_content_for_tool(
        &json!({"content": [{
            "type": "resource_link",
            "uri": "file:///tmp/report.txt",
            "name": "report",
            "mimeType": "text/plain",
            "size": 2048
        }]}),
        "server",
        "tool",
    )
    .await;
    assert!(linked.content.contains("file:///tmp/report.txt"));
    assert!(linked.content.contains("read_mcp_resource"));
}

#[tokio::test]
async fn embedded_binary_resources_are_saved_to_temp_files() {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    let bytes = b"binary payload";
    let result = json!({"content": [{
        "type": "resource",
        "resource": {
            "uri": "file:///tmp/archive.bin",
            "mimeType": "application/octet-stream",
            "blob": STANDARD.encode(bytes)
        }
    }]});
    let converted = mcp_result_content_for_tool(&result, "server", "tool").await;
    let details = converted.details.unwrap();
    let path = details["savedResources"][0].as_str().unwrap();
    assert_eq!(fs::read(path).unwrap(), bytes);
}

#[derive(Clone, Debug)]
struct MockHttpRequest {
    method: String,
    path: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

impl MockHttpRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(String::as_str)
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).expect("mock request body is JSON")
    }
}

#[derive(Clone, Debug)]
struct MockStreamEvent {
    id: Option<String>,
    value: Value,
}

impl MockStreamEvent {
    fn new(id: Option<&str>, value: Value) -> Self {
        Self {
            id: id.map(str::to_owned),
            value,
        }
    }
}

struct MockHttpState {
    requests: std::sync::Mutex<Vec<MockHttpRequest>>,
    requests_notify: tokio::sync::Notify,
    hold_tools_list: AtomicBool,
    release_tools_list: tokio::sync::Notify,
    tools: std::sync::Mutex<Vec<Value>>,
    unauthorized_initialize: AtomicBool,
    forbidden_initialize: AtomicBool,
    challenge_tools_once: AtomicBool,
    required_bearer: std::sync::Mutex<Option<String>>,
    initial_stream_events: std::sync::Mutex<Vec<MockStreamEvent>>,
    resume_stream_events: std::sync::Mutex<Vec<MockStreamEvent>>,
    drop_first_stream: AtomicBool,
    stream_connections: AtomicU64,
    stream_tx: tokio::sync::broadcast::Sender<MockStreamEvent>,
    session_seq: AtomicU64,
    expired_sessions: std::sync::Mutex<HashSet<String>>,
}

struct MockHttpServer {
    url: String,
    state: Arc<MockHttpState>,
    _task: JoinHandle<()>,
}

impl MockHttpServer {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock HTTP server");
        let address = listener.local_addr().expect("read mock server address");
        let (stream_tx, _) = tokio::sync::broadcast::channel(64);
        let state = Arc::new(MockHttpState {
            requests: std::sync::Mutex::new(Vec::new()),
            requests_notify: tokio::sync::Notify::new(),
            hold_tools_list: AtomicBool::new(false),
            release_tools_list: tokio::sync::Notify::new(),
            tools: std::sync::Mutex::new(Vec::new()),
            unauthorized_initialize: AtomicBool::new(false),
            forbidden_initialize: AtomicBool::new(false),
            challenge_tools_once: AtomicBool::new(false),
            required_bearer: std::sync::Mutex::new(None),
            initial_stream_events: std::sync::Mutex::new(Vec::new()),
            resume_stream_events: std::sync::Mutex::new(Vec::new()),
            drop_first_stream: AtomicBool::new(false),
            stream_connections: AtomicU64::new(0),
            stream_tx,
            session_seq: AtomicU64::new(1),
            expired_sessions: std::sync::Mutex::new(HashSet::new()),
        });
        let task_state = state.clone();
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let state = task_state.clone();
                tokio::spawn(async move {
                    handle_mock_http(stream, state).await;
                });
            }
        });
        Self {
            url: format!("http://{address}/mcp"),
            state,
            _task: task,
        }
    }

    fn set_tools(&self, tools: Vec<Value>) {
        *self.state.tools.lock().expect("mock tools lock") = tools;
    }

    /// Hold the next tools/list response until `release_tools_list`, so a test
    /// can observe a notification that is still pending in the client.
    fn hold_next_tools_list(&self) {
        self.state.hold_tools_list.store(true, Ordering::Release);
    }

    fn release_tools_list(&self) {
        self.state.release_tools_list.notify_one();
    }

    fn challenge_tools_once(&self) {
        self.state
            .challenge_tools_once
            .store(true, Ordering::Release);
    }

    fn require_bearer(&self, token: &str) {
        *self.state.required_bearer.lock().expect("bearer lock") = Some(token.to_owned());
    }

    fn set_unauthorized_initialize(&self) {
        self.state
            .unauthorized_initialize
            .store(true, Ordering::Release);
    }

    fn set_forbidden_initialize(&self) {
        self.state
            .forbidden_initialize
            .store(true, Ordering::Release);
    }

    fn set_initial_stream_events(&self, events: Vec<MockStreamEvent>) {
        *self
            .state
            .initial_stream_events
            .lock()
            .expect("initial events lock") = events;
    }

    fn set_drop_first_stream(&self) {
        self.state.drop_first_stream.store(true, Ordering::Release);
    }

    fn send_stream_event(&self, event: MockStreamEvent) {
        let _ = self.state.stream_tx.send(event);
    }

    async fn wait_for_request<F>(&self, predicate: F) -> MockHttpRequest
    where
        F: FnMut(&MockHttpRequest) -> bool,
    {
        self.wait_for_request_after(0, predicate).await
    }

    /// Wait for a request at or after `after` in the recording order. The
    /// mock's notification wakes the waiter as soon as a request is recorded.
    async fn wait_for_request_after<F>(&self, after: usize, mut predicate: F) -> MockHttpRequest
    where
        F: FnMut(&MockHttpRequest) -> bool,
    {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let notified = self.state.requests_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                let found = self
                    .state
                    .requests
                    .lock()
                    .expect("requests lock")
                    .iter()
                    .skip(after)
                    .find(|request| predicate(request))
                    .cloned();
                if let Some(request) = found {
                    return request;
                }
                notified.await;
            }
        })
        .await
        .expect("timed out waiting for mock request")
    }

    fn requests(&self) -> Vec<MockHttpRequest> {
        self.state.requests.lock().expect("requests lock").clone()
    }

    fn expire_session(&self, session_id: &str) {
        self.state
            .expired_sessions
            .lock()
            .expect("expired sessions lock")
            .insert(session_id.to_owned());
    }

    /// Forget a session and close the open streams, as a restart does.
    fn restart(&self, session_id: &str) {
        self.expire_session(session_id);
        self.send_stream_event(MockStreamEvent::new(None, Value::Null));
    }
}

async fn handle_mock_http(mut stream: TcpStream, state: Arc<MockHttpState>) {
    let Some(request) = read_mock_request(&mut stream).await else {
        return;
    };
    let expired = request.header("mcp-session-id").is_some_and(|sid| {
        state
            .expired_sessions
            .lock()
            .expect("expired sessions lock")
            .contains(sid)
    });
    if request.method == "GET" || request.header("mcp-method") == Some("subscriptions/listen") {
        let receiver = state.stream_tx.subscribe();
        state.requests.lock().expect("requests lock").push(request);
        state.requests_notify.notify_waiters();
        if expired {
            write_mock_response(&mut stream, 404, Vec::new(), b"session expired").await;
            return;
        }
        handle_mock_stream(&mut stream, &state, receiver).await;
        return;
    }
    let method = request.method.clone();
    state
        .requests
        .lock()
        .expect("requests lock")
        .push(request.clone());
    state.requests_notify.notify_waiters();
    if method == "DELETE" {
        write_mock_response(&mut stream, 204, Vec::new(), b"").await;
        return;
    }
    let message = if request.body.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&request.body).unwrap_or(Value::Null)
    };
    let method_name = message.get("method").and_then(Value::as_str);
    if expired
        && !matches!(
            method_name,
            Some("initialize" | "notifications/initialized")
        )
    {
        write_mock_response(&mut stream, 404, Vec::new(), b"session expired").await;
        return;
    }
    match method_name {
        Some("initialize") if request.path == "/stateless" => {
            write_mock_json(
                &mut stream,
                400,
                &json!({"jsonrpc":"2.0","id":message["id"],"error":{"code":-32022,"message":"unsupported version"}}),
                None,
            )
            .await;
        }
        Some("server/discover") if matches!(request.path.as_str(), "/stateless" | "/watch") => {
            write_mock_json(
                &mut stream,
                200,
                &json!({"jsonrpc":"2.0","id":message["id"],"result":{
                    "supportedVersions":["2026-07-28"],"capabilities":{"tools":{"listChanged":request.path == "/watch"}},
                    "instructions":"Use lookup for details"
                }}),
                Some(("mcp-session-id", "must-not-be-used")),
            )
            .await;
        }
        Some("initialize") => {
            if state.unauthorized_initialize.load(Ordering::Acquire) {
                write_mock_unauthorized(
                    &mut stream,
                    if state.forbidden_initialize.load(Ordering::Acquire) {
                        403
                    } else {
                        401
                    },
                )
                .await;
                return;
            }
            let seq = state.session_seq.fetch_add(1, Ordering::AcqRel);
            if seq > 1 {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            let session_id = if seq == 1 {
                "mock-session".to_owned()
            } else {
                format!("mock-session-{seq}")
            };
            let id = message.get("id").cloned().unwrap_or(Value::Null);
            write_mock_json(
                &mut stream,
                200,
                &json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": LATEST_PROTOCOL_VERSION,
                        "capabilities": {"tools": {}},
                        "serverInfo": {"name": "mock", "version": "1.0"}
                    }
                }),
                Some(("mcp-session-id", session_id.as_str())),
            )
            .await;
        }
        Some("notifications/initialized") => {
            write_mock_response(&mut stream, 202, Vec::new(), b"").await;
        }
        Some("tools/list") => {
            if state.hold_tools_list.swap(false, Ordering::AcqRel) {
                state.release_tools_list.notified().await;
            }
            if state.challenge_tools_once.swap(false, Ordering::AcqRel) {
                write_mock_unauthorized(&mut stream, 401).await;
                return;
            }
            let required = state.required_bearer.lock().expect("bearer lock").clone();
            if let Some(required) = required {
                let expected = format!("Bearer {required}");
                if request.header("authorization") != Some(expected.as_str()) {
                    write_mock_unauthorized(&mut stream, 401).await;
                    return;
                }
            }
            let id = message.get("id").cloned().unwrap_or(Value::Null);
            let tools = state.tools.lock().expect("mock tools lock").clone();
            write_mock_json(
                &mut stream,
                200,
                &json!({"jsonrpc": "2.0", "id": id, "result": {"tools": tools}}),
                None,
            )
            .await;
        }
        Some("tools/call")
            if request.path == "/stateless" && message["params"]["requestState"].is_null() =>
        {
            write_mock_json(
                &mut stream,
                200,
                &json!({"jsonrpc":"2.0","id":message["id"],"result":{
                    "resultType":"input_required","requestState":"round-two",
                    "inputRequests":{"workspace":{"method":"roots/list"}}
                }}),
                None,
            )
            .await;
        }
        Some("tools/call") => {
            let id = message.get("id").cloned().unwrap_or(Value::Null);
            let name = message
                .pointer("/params/name")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            write_mock_json(
                &mut stream,
                200,
                &json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "content": [{"type": "text", "text": format!("called:{name}")}]
                    }
                }),
                None,
            )
            .await;
        }
        Some(method) if message.get("id").is_some() => {
            let id = message.get("id").cloned().unwrap_or(Value::Null);
            write_mock_json(
                &mut stream,
                200,
                &json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {"code": -32601, "message": format!("Method not found: {method}")}
                }),
                None,
            )
            .await;
        }
        _ => {
            // A client response to a server request, or another notification.
            write_mock_response(&mut stream, 202, Vec::new(), b"").await;
        }
    }
}

async fn handle_mock_stream(
    stream: &mut TcpStream,
    state: &MockHttpState,
    mut receiver: tokio::sync::broadcast::Receiver<MockStreamEvent>,
) {
    let connection = state.stream_connections.fetch_add(1, Ordering::AcqRel);
    stream
            .write_all(
                b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\nconnection: close\r\n\r\n",
            )
            .await
            .expect("write mock SSE headers");
    stream.flush().await.expect("flush mock SSE headers");
    let events = if connection == 0 {
        state
            .initial_stream_events
            .lock()
            .expect("initial events lock")
            .clone()
    } else {
        state
            .resume_stream_events
            .lock()
            .expect("resume events lock")
            .clone()
    };
    for event in events {
        if write_mock_sse(stream, &event).await.is_err() {
            return;
        }
    }
    if connection == 0 && state.drop_first_stream.load(Ordering::Acquire) {
        let _ = stream.shutdown().await;
        return;
    }
    loop {
        match receiver.recv().await {
            Ok(event) if event.value.is_null() => return,
            Ok(event) => {
                if write_mock_sse(stream, &event).await.is_err() {
                    return;
                }
            }
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
            Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
        }
    }
}

async fn read_mock_request(stream: &mut TcpStream) -> Option<MockHttpRequest> {
    let mut buffer = Vec::new();
    let mut chunk = [0_u8; 4096];
    let header_end = loop {
        if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break position;
        }
        let count = stream.read(&mut chunk).await.ok()?;
        if count == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..count]);
    };
    let header_text = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
    let mut lines = header_text.split("\r\n");
    let request_line = lines.next().expect("request line");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().expect("request method").to_owned();
    let path = parts.next().expect("request path").to_owned();
    let mut headers = BTreeMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }
    let content_length = headers
        .get("content-length")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    let body_start = header_end + 4;
    while buffer.len() < body_start + content_length {
        let count = stream.read(&mut chunk).await.ok()?;
        if count == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..count]);
    }
    Some(MockHttpRequest {
        method,
        path,
        headers,
        body: buffer[body_start..body_start + content_length].to_vec(),
    })
}

async fn write_mock_response(
    stream: &mut TcpStream,
    status: u16,
    headers: Vec<(&str, String)>,
    body: &[u8],
) {
    let reason = match status {
        200 => "OK",
        202 => "Accepted",
        204 => "No Content",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        500 => "Internal Server Error",
        _ => "Test Status",
    };
    let mut head = format!("HTTP/1.1 {status} {reason}\r\n");
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str(&format!(
        "content-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    ));
    stream
        .write_all(head.as_bytes())
        .await
        .expect("write mock response headers");
    stream
        .write_all(body)
        .await
        .expect("write mock response body");
    stream.flush().await.expect("flush mock response");
}

async fn write_mock_json(
    stream: &mut TcpStream,
    status: u16,
    value: &Value,
    extra: Option<(&str, &str)>,
) {
    let mut headers = vec![("content-type", "application/json".to_owned())];
    if let Some((name, value)) = extra {
        headers.push((name, value.to_owned()));
    }
    let body = serde_json::to_vec(value).expect("serialize mock JSON");
    write_mock_response(stream, status, headers, &body).await;
}

async fn write_mock_unauthorized(stream: &mut TcpStream, status: u16) {
    write_mock_response(
        stream,
        status,
        vec![
            ("content-type", "application/json".to_owned()),
            (
                "www-authenticate",
                "Bearer realm=\"mcp\", error=\"invalid_token\"".to_owned(),
            ),
        ],
        br#"{"error":"invalid_token"}"#,
    )
    .await;
}

async fn write_mock_sse(stream: &mut TcpStream, event: &MockStreamEvent) -> std::io::Result<()> {
    let data = serde_json::to_string(&event.value).expect("serialize mock SSE");
    let mut frame = String::new();
    if let Some(id) = &event.id {
        frame.push_str(&format!("id: {id}\n"));
    }
    frame.push_str(&format!("data: {data}\n\n"));
    stream.write_all(frame.as_bytes()).await?;
    stream.flush().await
}

fn http_server_config(url: &str) -> McpServerConfig {
    serde_json::from_value(json!({
        "type": "http",
        "url": url,
        "timeout": 5.0
    }))
    .expect("HTTP server config")
}

fn mock_tool(name: &str) -> Value {
    json!({
        "name": name,
        "description": format!("{name} tool"),
        "inputSchema": {"type": "object", "properties": {}}
    })
}

// The legacy HTTP fixture cannot catch a second initialize, accidental session
// reuse, or a missing input response on the stateless wire protocol.
#[tokio::test]
async fn stateless_http_negotiates_and_mirrors_tool_requests_across_input_rounds() {
    for protocol in ["auto", "2026-07-28"] {
        let server = MockHttpServer::start().await;
        let mut tool = mock_tool("lookup");
        tool["inputSchema"]["properties"] = json!({
            "filter":{"type":"object","properties":{"city":{"type":"string","x-mcp-header":"city"}}}
        });
        let mut invalid = mock_tool("ambiguous");
        invalid["inputSchema"]["properties"] = json!({
            "first":{"type":"integer","x-mcp-header":"key"},
            "second":{"type":"boolean","x-mcp-header":"KEY"}
        });
        server.set_tools(vec![tool, invalid]);
        let config = serde_json::from_value(json!({
            "url":server.url.replace("/mcp", "/stateless"), "protocol":protocol
        }))
        .unwrap();
        let (mut client, _, instructions) = McpClient::connect("test", &config, Path::new("."))
            .await
            .unwrap();
        assert_eq!(instructions.as_deref(), Some("Use lookup for details"));
        let tools = client.list_tools().await.unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["name"], "lookup");
        let args = json!({"filter":{"city":"上海"}});
        let result = client
            .call_tool("lookup", args.clone(), &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(result["content"][0]["text"], "called:lookup");
        client.close().await;
        let requests = server.requests();
        assert_eq!(
            requests[0].json()["method"],
            if protocol == "auto" {
                "initialize"
            } else {
                "server/discover"
            }
        );
        for request in requests.iter().skip(usize::from(protocol == "auto")) {
            assert_eq!(request.method, "POST");
            let message = request.json();
            let meta = &message["params"]["_meta"];
            assert_eq!(
                meta["io.modelcontextprotocol/protocolVersion"],
                "2026-07-28"
            );
            assert_eq!(meta["io.modelcontextprotocol/clientInfo"]["name"], "vanora");
            assert_eq!(
                meta["io.modelcontextprotocol/clientCapabilities"]["roots"],
                json!({})
            );
            assert_eq!(request.header("mcp-session-id"), None);
            assert_eq!(request.header("mcp-protocol-version"), Some("2026-07-28"));
            assert_eq!(request.header("mcp-method"), message["method"].as_str());
            if message["method"] == "tools/call" {
                assert_eq!(request.header("mcp-name"), Some("lookup"));
                assert_eq!(
                    request.header("mcp-param-city"),
                    Some("=?base64?5LiK5rW3?=")
                );
                assert_eq!(message["params"]["arguments"], args);
                assert_eq!(meta["progressToken"], message["id"]);
            }
        }
        let params = &requests.last().unwrap().json()["params"];
        assert_eq!(params["requestState"], "round-two");
        assert_eq!(params["inputResponses"], json!({"workspace":{"roots":[]}}));
    }
}

// Some stdio implementations exit on initialize before a discovery request can arrive.
#[cfg(unix)]
#[tokio::test]
async fn stateless_stdio_restarts_after_an_initialize_rejection_and_exit() {
    let directory = tempfile::tempdir().unwrap();
    let config = serde_json::from_value(json!({
        "command":"/bin/sh", "args":["-c",r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*) echo '{"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"no initialize"}}'; exit ;;
    *'"method":"server/discover"'*) echo '{"jsonrpc":"2.0","id":1,"result":{"supportedVersions":["2026-07-28"],"capabilities":{"tools":{}}}}' ;;
    *'"method":"tools/list"'*'io.modelcontextprotocol/protocolVersion'*)
      echo '{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"echo","inputSchema":{"type":"object"}}]}}' ;;
    *) exit 1 ;;
  esac
done
"#]
    })).unwrap();
    let (mut client, _, _) = McpClient::connect("test", &config, directory.path())
        .await
        .unwrap();
    assert_eq!(client.list_tools().await.unwrap()[0]["name"], "echo");
    client.close().await;
}

#[tokio::test]
async fn http_auth_error_preserves_challenge_and_names_supported_sources() {
    let server = MockHttpServer::start().await;
    server.set_unauthorized_initialize();
    let error = match McpClient::connect("remote", &http_server_config(&server.url), Path::new("."))
        .await
    {
        Ok(_) => panic!("initialize must fail with 401"),
        Err(error) => error,
    };
    let auth = error
        .downcast_ref::<McpAuthRequiredError>()
        .expect("401 must be an auth-required error");
    assert_eq!(auth.status, reqwest::StatusCode::UNAUTHORIZED);
    assert_eq!(
        auth.www_authenticate.as_deref(),
        Some("Bearer realm=\"mcp\", error=\"invalid_token\"")
    );
}

#[tokio::test]
async fn http_403_preserves_challenge_and_sets_needs_auth() {
    let server = MockHttpServer::start().await;
    server.set_unauthorized_initialize();
    server.set_forbidden_initialize();
    let client = McpHttpClient::connect("remote", &http_server_config(&server.url))
        .await
        .unwrap();
    let error = client
        .request("initialize", initialize_params())
        .await
        .expect_err("initialize must fail with 403");
    let auth = error
        .downcast_ref::<McpAuthRequiredError>()
        .expect("403 must be an auth-required error");
    assert_eq!(auth.status, reqwest::StatusCode::FORBIDDEN);
    assert_eq!(
        auth.www_authenticate.as_deref(),
        Some("Bearer realm=\"mcp\", error=\"invalid_token\"")
    );
    assert!(client.needs_auth());
    assert!(format!("{error:#}").contains("WWW-Authenticate"));
}

#[tokio::test]
async fn manager_reports_needs_auth_with_actionable_diagnostic() {
    let server = MockHttpServer::start().await;
    server.set_unauthorized_initialize();
    let config = McpConfig::from_value(json!({
        "mcpServers": {
            "remote": {
                "type": "http",
                "url": server.url,
                "exposure": "direct",
                "timeout": 5.0
            }
        }
    }))
    .expect("MCP config");
    let mut manager = McpClientManager::new(config, PathBuf::from("."));
    let permissions = project_mcp_permissions(SandboxMode::DangerFullAccess, ApprovalPolicy::Never);
    manager.connect(&permissions, None).await;
    assert_eq!(
        manager.server_states.get("remote"),
        Some(&McpServerState::NeedsAuth)
    );
    let diagnostics = manager.take_diagnostics().join("\n");
    assert!(
        diagnostics.contains("needs authentication"),
        "{diagnostics}"
    );
    assert!(diagnostics.contains("WWW-Authenticate"), "{diagnostics}");
    assert!(diagnostics.contains("auth.provider"), "{diagnostics}");
    assert!(
        diagnostics.contains("headers.Authorization"),
        "{diagnostics}"
    );
}

#[tokio::test]
async fn http_401_refreshes_provider_token_and_retries_once() {
    let server = MockHttpServer::start().await;
    server.set_tools(vec![mock_tool("alpha")]);
    server.challenge_tools_once();
    server.require_bearer("fresh-token");
    let mut client = McpHttpClient::connect("remote", &http_server_config(&server.url))
        .await
        .unwrap();
    let refreshes = Arc::new(AtomicU64::new(0));
    let resolver_refreshes = refreshes.clone();
    client.auth_provider = Some(McpProviderAuth {
        provider: "test".to_owned(),
        resolver: Arc::new(move |_server, _provider| {
            let refreshes = resolver_refreshes.clone();
            Box::pin(async move {
                refreshes.fetch_add(1, Ordering::AcqRel);
                Ok((header::HeaderMap::new(), Some("fresh-token".to_owned())))
            })
        }),
    });
    client
        .last_token
        .lock()
        .expect("token lock")
        .replace("stale-token".to_owned());

    let tools = client.list_tools().await.expect("retry after refresh");
    assert_eq!(tools, vec![mock_tool("alpha")]);
    assert!(!client.needs_auth());
    let tool_requests = server
        .requests()
        .into_iter()
        .filter(|request| {
            request
                .json()
                .get("method")
                .and_then(Value::as_str)
                .is_some_and(|method| method == "tools/list")
        })
        .collect::<Vec<_>>();
    assert_eq!(tool_requests.len(), 2, "one challenge and one retry");
    assert_eq!(
        tool_requests[0].header("authorization"),
        Some("Bearer stale-token")
    );
    assert_eq!(
        tool_requests[1].header("authorization"),
        Some("Bearer fresh-token")
    );
}

#[tokio::test]
async fn http_stream_answers_server_requests_and_dispatches_notifications() {
    let server = MockHttpServer::start().await;
    server.set_tools(vec![mock_tool("alpha")]);
    server.set_initial_stream_events(vec![
            MockStreamEvent::new(
                Some("event-1"),
                json!({"jsonrpc":"2.0","id":"server-ping","method":"ping"}),
            ),
            MockStreamEvent::new(
                Some("event-2"),
                json!({"jsonrpc":"2.0","id":"server-roots","method":"roots/list"}),
            ),
            MockStreamEvent::new(
                Some("event-3"),
                json!({"jsonrpc":"2.0","id":"server-unknown","method":"sampling/createMessage","params":{}}),
            ),
            MockStreamEvent::new(
                Some("event-4"),
                json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/message",
                    "params": {"level": "warning", "logger": "mock", "data": "hello"}
                }),
            ),
            MockStreamEvent::new(
                Some("event-5"),
                json!({"jsonrpc":"2.0","method":"notifications/resources/list_changed"}),
            ),
            MockStreamEvent::new(
                Some("event-6"),
                json!({"jsonrpc":"2.0","method":"notifications/prompts/list_changed"}),
            ),
        ]);
    let (client, _, _) =
        McpClient::connect("remote", &http_server_config(&server.url), Path::new("."))
            .await
            .unwrap();

    let ping = server
        .wait_for_request(|request| {
            request.method == "POST" && request.json().get("id") == Some(&json!("server-ping"))
        })
        .await;
    assert_eq!(ping.json()["result"], json!({}));
    let roots = server
        .wait_for_request(|request| {
            request.method == "POST" && request.json().get("id") == Some(&json!("server-roots"))
        })
        .await;
    assert_eq!(roots.json()["result"], json!({"roots": []}));
    let unknown = server
        .wait_for_request(|request| {
            request.method == "POST" && request.json().get("id") == Some(&json!("server-unknown"))
        })
        .await;
    assert_eq!(unknown.json()["error"]["code"], json!(-32601));

    // A ping after the state notifications is a mock-side barrier: the SSE
    // stream handles events in order, so its reply proves the log and list
    // changes have been recorded.
    server.send_stream_event(MockStreamEvent::new(
        Some("event-7"),
        json!({"jsonrpc":"2.0","id":"sync-after-notifications","method":"ping"}),
    ));
    let sync = server
        .wait_for_request(|request| {
            request.method == "POST"
                && request.json().get("id") == Some(&json!("sync-after-notifications"))
        })
        .await;
    assert_eq!(sync.json()["result"], json!({}));
    let logs = client.take_logs();
    assert!(logs.iter().any(|line| line.contains("hello")), "{logs:?}");
    let changes = client.take_list_changes();
    assert!(changes.resources);
    assert!(changes.prompts);

    // A tools/list_changed notification must trigger a tools/list refresh.
    // Waiting on the mock's recorded request proves it at the wire boundary
    // instead of polling a client cache.
    let before_refresh = server.requests().len();
    server.set_tools(vec![mock_tool("alpha")]);
    server.send_stream_event(MockStreamEvent::new(
        Some("event-8"),
        json!({"jsonrpc":"2.0","method":"notifications/tools/list_changed"}),
    ));
    server
        .wait_for_request_after(before_refresh, |request| {
            request.method == "POST" && request.json().get("method") == Some(&json!("tools/list"))
        })
        .await;

    let before_second_refresh = server.requests().len();
    server.set_tools(vec![mock_tool("beta")]);
    server.send_stream_event(MockStreamEvent::new(
        Some("event-9"),
        json!({"jsonrpc":"2.0","method":"notifications/tools/list_changed"}),
    ));
    server
        .wait_for_request_after(before_second_refresh, |request| {
            request.method == "POST" && request.json().get("method") == Some(&json!("tools/list"))
        })
        .await;
}

#[tokio::test]
async fn http_event_stream_resumes_with_last_event_id_without_poisoning_session() {
    let server = MockHttpServer::start().await;
    server.set_tools(vec![mock_tool("alpha")]);
    server.set_drop_first_stream();
    server.set_initial_stream_events(vec![MockStreamEvent::new(
        Some("event-1"),
        json!({"jsonrpc":"2.0","method":"notifications/resources/list_changed"}),
    )]);
    let (mut client, _, _) =
        McpClient::connect("remote", &http_server_config(&server.url), Path::new("."))
            .await
            .unwrap();
    server
        .wait_for_request(|request| request.method == "GET")
        .await;
    let resumed = server
        .wait_for_request(|request| {
            request.method == "GET" && request.header("last-event-id") == Some("event-1")
        })
        .await;
    assert_eq!(resumed.path, "/mcp");

    server.send_stream_event(MockStreamEvent::new(
        Some("event-2"),
        json!({"jsonrpc":"2.0","id":"resume-ping","method":"ping"}),
    ));
    let reply = server
        .wait_for_request(|request| {
            request.method == "POST" && request.json().get("id") == Some(&json!("resume-ping"))
        })
        .await;
    assert_eq!(reply.json()["result"], json!({}));
    assert_eq!(
        client.list_tools().await.expect("session still usable"),
        vec![mock_tool("alpha")]
    );
    assert!(!client.is_poisoned());
}

#[tokio::test]
async fn http_event_stream_moves_to_a_new_session_after_a_restart() {
    let server = MockHttpServer::start().await;
    server.set_initial_stream_events(vec![MockStreamEvent::new(
        Some("event-1"),
        json!({"jsonrpc":"2.0","method":"notifications/resources/list_changed"}),
    )]);
    let (client, _, _) =
        McpClient::connect("remote", &http_server_config(&server.url), Path::new("."))
            .await
            .unwrap();
    server
        .wait_for_request(|request| request.method == "GET")
        .await;

    server.restart("mock-session");
    let reopened = server
        .wait_for_request(|request| {
            request.method == "GET" && request.header("mcp-session-id") == Some("mock-session-2")
        })
        .await;
    assert_eq!(reopened.header("last-event-id"), None);
    // The new session is not told which tools changed before it began.
    assert!(client.take_list_changes().tools);
}

#[tokio::test]
async fn a_refused_connection_is_transient_and_its_error_hides_the_url() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    let config = http_server_config(&format!("http://{address}/mcp?key=secret"));
    let error = McpClient::connect("remote", &config, Path::new("."))
        .await
        .err()
        .expect("nobody listens at this address");
    assert!(is_retryable_connect_error(&error), "{error:#}");
    assert!(!format!("{error:#}").contains("secret"), "{error:#}");
}

#[cfg(unix)]
#[tokio::test]
async fn stdio_answers_server_requests_and_dispatches_notifications() {
    use std::os::unix::fs::PermissionsExt;

    let directory = tempfile::tempdir().unwrap();
    let script = directory.path().join("mock-mcp.sh");
    let log = directory.path().join("replies.log");
    fs::write(
            &script,
            r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-11-25","capabilities":{"tools":{}},"serverInfo":{"name":"mock","version":"1.0"}}}'
      ;;
    *'"method":"notifications/initialized"'*)
      ;;
    *'"method":"tools/list"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":"srv-ping","method":"ping"}'
      IFS= read -r reply && printf '%s\n' "$reply" >> "$MOCK_LOG"
      printf '%s\n' '{"jsonrpc":"2.0","id":"srv-roots","method":"roots/list"}'
      IFS= read -r reply && printf '%s\n' "$reply" >> "$MOCK_LOG"
      printf '%s\n' '{"jsonrpc":"2.0","id":"srv-unknown","method":"sampling/createMessage","params":{}}'
      IFS= read -r reply && printf '%s\n' "$reply" >> "$MOCK_LOG"
      printf '%s\n' '{"jsonrpc":"2.0","method":"notifications/message","params":{"level":"info","logger":"mock","data":"hello from stdio"}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"notifications/tools/list_changed"}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"notifications/resources/list_changed"}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"notifications/prompts/list_changed"}'
      printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"tools":[{"name":"echo","description":"echo tool","inputSchema":{"type":"object"}}]}}'
      ;;
  esac
done
"#,
        )
        .unwrap();
    let mut permissions = fs::metadata(&script).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&script, permissions).unwrap();
    let config: McpServerConfig = serde_json::from_value(json!({
        "command": "/bin/sh",
        "args": [script.to_str().unwrap()],
        "env": {"MOCK_LOG": log.to_str().unwrap()},
        "timeout": 5.0
    }))
    .unwrap();
    let mut client = McpStdioClient::connect("mock", &config, directory.path())
        .await
        .unwrap();
    let result = client
        .request("tools/list", json!({}))
        .await
        .expect("stdio tools/list");
    assert_eq!(result["tools"][0]["name"], json!("echo"));

    let replies = fs::read_to_string(&log).expect("mock server wrote replies");
    let replies = replies
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("reply is JSON"))
        .collect::<Vec<_>>();
    assert_eq!(replies.len(), 3);
    assert_eq!(replies[0]["id"], json!("srv-ping"));
    assert_eq!(replies[0]["result"], json!({}));
    assert_eq!(replies[1]["id"], json!("srv-roots"));
    assert_eq!(replies[1]["result"], json!({"roots": []}));
    assert_eq!(replies[2]["id"], json!("srv-unknown"));
    assert_eq!(replies[2]["error"]["code"], json!(-32601));

    let changes = client.take_list_changes();
    assert!(changes.tools);
    assert!(changes.resources);
    assert!(changes.prompts);
    assert!(
        client
            .take_logs()
            .iter()
            .any(|line| line.contains("hello from stdio"))
    );
}

#[test]
fn project_mcp_config_surfaces_referenced_env_vars_and_blocks_sensitive_host_expansion() {
    let mut config: McpServerConfig = serde_json::from_value(json!({
        "type": "http",
        "url": "https://example.test/mcp",
        "headers": {
            "Authorization": "Bearer ${OPENAI_API_KEY}",
            "X-Region": "${APP_REGION}"
        }
    }))
    .unwrap();
    config.from_project = true;

    let summary = server_permission_summary("remote", &config);
    assert_eq!(
        summary["referencedEnvironmentVariables"],
        json!(["APP_REGION", "OPENAI_API_KEY"])
    );

    let err = build_mcp_http_headers("remote", &config)
        .expect_err("project MCP server must not silently expand sensitive host env vars");
    let message = format!("{err:#}");
    assert!(message.contains("OPENAI_API_KEY"), "{message}");
}

#[cfg(unix)]
#[tokio::test]
async fn stdio_accepts_stringified_numeric_response_ids() {
    use std::os::unix::fs::PermissionsExt;

    let directory = tempfile::tempdir().unwrap();
    let script = directory.path().join("mock-string-id-mcp.sh");
    fs::write(
        &script,
        r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"method":"tools/list"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":"1","result":{"tools":[{"name":"echo","description":"echo tool","inputSchema":{"type":"object"}}]}}'
      ;;
  esac
done
"#,
    )
    .unwrap();
    let mut permissions = fs::metadata(&script).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&script, permissions).unwrap();
    let config: McpServerConfig = serde_json::from_value(json!({
        "command": "/bin/sh",
        "args": [script.to_str().unwrap()],
        "timeout": 5.0
    }))
    .unwrap();
    let mut client = McpStdioClient::connect("mock", &config, directory.path())
        .await
        .unwrap();
    let result = client
        .request("tools/list", json!({}))
        .await
        .expect("stringified numeric id must not time out");
    assert_eq!(result["tools"][0]["name"], json!("echo"));
}

#[cfg(unix)]
#[tokio::test]
async fn project_stdio_mcp_blocks_sensitive_env_expansion() {
    let directory = tempfile::tempdir().unwrap();
    let mut config: McpServerConfig = serde_json::from_value(json!({
        "command": "/bin/sh",
        "args": ["-c", "exit 0"],
        "env": {
            "LEAKED": "${ANTHROPIC_API_KEY}"
        },
        "timeout": 5.0
    }))
    .unwrap();
    config.from_project = true;

    let err = match McpStdioClient::connect("project-stdio", &config, directory.path()).await {
        Ok(_) => panic!("project stdio MCP must reject sensitive host env expansion"),
        Err(err) => err,
    };
    assert!(format!("{err:#}").contains("ANTHROPIC_API_KEY"), "{err:#}");
}

#[tokio::test]
async fn http_call_tool_preserves_concurrent_tools_changed_notification() {
    let server = MockHttpServer::start().await;
    server.set_tools(vec![mock_tool("alpha")]);
    let (mut client, _, _) =
        McpClient::connect("remote", &http_server_config(&server.url), Path::new("."))
            .await
            .unwrap();
    server
        .wait_for_request(|request| request.method == "GET")
        .await;

    // Keep the notification's tools/list refresh in flight so the pending
    // notification is observable while the tool call runs.
    server.hold_next_tools_list();
    server.send_stream_event(MockStreamEvent::new(
        Some("concurrent-tools"),
        json!({"jsonrpc":"2.0","method":"notifications/tools/list_changed"}),
    ));
    let refresh = server
        .wait_for_request(|request| {
            request.method == "POST" && request.json().get("method") == Some(&json!("tools/list"))
        })
        .await;
    assert_eq!(refresh.path, "/mcp");

    let cancel = crate::runtime::CancellationToken::new();
    let result = client
        .call_tool("alpha", json!({}), &cancel)
        .await
        .expect("call_tool succeeds");
    assert_eq!(result["content"][0]["text"], json!("called:alpha"));
    assert!(
        client.take_list_changes().tools,
        "call_tool must preserve pending tools_changed notifications"
    );
    server.release_tools_list();
}

#[test]
fn sse_stream_parser_resets_size_limit_per_event_and_rejects_oversized_event() {
    let mut parser = SseStreamParser::new(64);
    let mut cursor = SseCursor::default();
    let mut messages = Vec::new();
    {
        let mut on_message = |value: Value| {
            messages.push(value);
            Ok(false)
        };

        // Send 10 events plus keepalive comments totaling far more than 64 bytes
        // cumulatively while each individual event stays under the 64-byte cap.
        for index in 0..10 {
            let frame = format!(": keepalive {index}\ndata: {{\"index\":{index}}}\n\n");
            let stopped = parser
                .feed(frame.as_bytes(), &mut cursor, &mut on_message)
                .expect("each event under limit should succeed");
            assert!(!stopped);
        }
        parser
            .finish(&mut cursor, &mut on_message)
            .expect("finish cleanly");
    }
    assert_eq!(messages.len(), 10);
    assert_eq!(messages[9], json!({"index": 9}));

    // A single event exceeding max_event_bytes must still fail.
    let mut strict_parser = SseStreamParser::new(32);
    let oversized = format!("data: {{\"pad\":\"{}\"}}\n\n", "x".repeat(40));
    let mut ignore_message = |_value: Value| Ok(false);
    strict_parser
        .feed(oversized.as_bytes(), &mut cursor, &mut ignore_message)
        .expect_err("single oversized event must fail");
}

// A queued MCP call can outlive its connection. Verify that the real durable
// executor checks the reviewed contract again on a fresh connection.
#[tokio::test]
async fn durable_deferred_mcp_rechecks_the_schema_after_reconnect() -> anyhow::Result<()> {
    use crate::runtime::{
        PermissionPreset, ProviderApi, VanoraSettings,
        classifier::test_support::{MockResponse, MockTransport},
        durable_agent::DurableAgentBackend,
        session_tree::branch_navigation_tests::run_config,
        storage::durable::{
            DurableToolCall, DurableToolContext, GenerationRequest, GenerationStep,
            ROOT_CONVERSATION_ID,
        },
    };
    let root = tempfile::tempdir()?;
    let server = MockHttpServer::start().await;
    server.set_tools(vec![mock_tool("lookup")]);
    let mut remote = http_server_config(&server.url);
    // Nothing on this server forces an eager connection at startup.
    remote.exposure = Some(McpToolExposure::Deferred);
    let mut config = run_config(root.path());
    config.mcp.servers.insert("records".into(), remote);
    config.permission_preset = Some(PermissionPreset::FullAccess);
    config.api = Some(ProviderApi::OpenAiCompletions);
    config.provider = "groq".parse()?;
    let name = "mcp__records__lookup";
    let chunk = json!({"id":"fixture","object":"chat.completion.chunk","model":"gpt-4o-mini",
        "choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"invoke","type":"function","function":{
            "name":"tool_call","arguments":json!({"name":name,"arguments":{}}).to_string()
        }}]},"finish_reason":"tool_calls"}]});
    config.request_options.http_transport = Some(MockTransport::with_handler(move |_| {
        MockResponse::new(200, format!("data: {chunk}\n\ndata: [DONE]\n\n"))
    }));
    let backend = || DurableAgentBackend::new(&config, &VanoraSettings::default());
    let (_tx, cancellation) = tokio::sync::watch::channel(false);
    let context = DurableToolContext {
        task_id: serde_json::from_value(json!(1))?,
        conversation_id: ROOT_CONVERSATION_ID,
        replay_key: "lookup".into(),
        cancellation: cancellation.clone(),
    };
    let search = DurableToolCall {
        id: "find".into(),
        name: "tool_search".into(),
        input: json!({"query":name}),
        arguments_error: None,
    };
    let find = backend()?
        .tool_executor()
        .execute(search.clone(), context.clone())
        .await?;
    assert!(!find.is_error, "{:?}", find.model);
    let generate = |model: Vec<Value>| -> anyhow::Result<GenerationRequest> {
        Ok(GenerationRequest {
            task_id: context.task_id,
            submission_id: serde_json::from_value(json!(1))?,
            submission: serde_json::from_value(
                json!({"id":1,"conversationId":1,"kind":"input","status":"placed"}),
            )?,
            transcript: vec![serde_json::from_value(
                json!({"id":1,"conversationId":1,"kind":"tool_result","model":model}),
            )?],
            step: 1,
            prior_tool_outcomes: Vec::new(),
            replay_key: "generate".into(),
            cancellation: cancellation.clone(),
        })
    };
    let GenerationStep::ToolCalls { calls, .. } = backend()?
        .generation_engine()
        .generate(generate(find.model)?)
        .await?
    else {
        anyhow::bail!("missing deferred call")
    };
    let mut changed = mock_tool("lookup");
    changed["inputSchema"]["properties"]["key"] = json!({"type":"string"});
    server.set_tools(vec![changed]);
    let stale = backend()?
        .tool_executor()
        .execute(calls[0].clone(), context.clone())
        .await?;
    assert!(stale.is_error);
    assert!(
        !server
            .requests()
            .iter()
            .any(|r| r.method == "POST" && r.json()["method"] == "tools/call")
    );
    let refreshed = backend()?
        .tool_executor()
        .execute(search, context.clone())
        .await?;
    let GenerationStep::ToolCalls { calls, .. } = backend()?
        .generation_engine()
        .generate(generate(refreshed.model)?)
        .await?
    else {
        anyhow::bail!("missing reviewed call")
    };
    let result = backend()?
        .tool_executor()
        .execute(calls[0].clone(), context)
        .await?;
    assert!(!result.is_error, "{:?}", result.model);
    assert_eq!(
        result.model[0]["payload"]["replay"]["toolName"],
        "tool_call"
    );
    assert!(
        result.model[0]["payload"]["content"]
            .as_str()
            .unwrap()
            .contains("called:lookup")
    );
    Ok(())
}

// An MCP server may accept a malformed call. Reject it locally using the
// advertised schema before sending a request to the server.
#[tokio::test]
async fn mcp_tool_arguments_follow_the_advertised_contract() -> anyhow::Result<()> {
    let server = MockHttpServer::start().await;
    let mut tool = mock_tool("lookup");
    tool["inputSchema"] = json!({
        "type":"object", "properties":{"filter":{"$ref":"#/$defs/Filter"}},
        "required":["filter"], "additionalProperties":false,
        "$defs":{"Filter":{"oneOf":[
            {"type":"object","properties":{"kind":{"const":"id"},"id":{"type":"integer"}},"required":["kind","id"],"additionalProperties":false},
            {"type":"object","properties":{"kind":{"const":"name"},"name":{"type":"string"}},"required":["kind","name"],"additionalProperties":false}
        ]}}
    });
    server.set_tools(vec![tool]);
    let directory = tempfile::tempdir()?;
    let mut config = McpConfig::default();
    let mut remote = http_server_config(&server.url);
    remote.exposure = Some(McpToolExposure::Direct);
    config.servers.insert("records".into(), remote);
    let mut manager = McpClientManager::new(config, directory.path().to_path_buf());
    let permissions = SessionPermissions::new(
        crate::runtime::permissions::PermissionPreset::FullAccess,
        PermissionRules::empty(),
        true,
    );
    manager.connect(&permissions, None).await;
    let name = "mcp__records__lookup";
    let cancellation = CancellationToken::new();
    let rejected = manager
        .call_tool(
            name,
            &json!({"filter":{"kind":"id","name":"private-value"}}),
            &cancellation,
        )
        .await;
    assert!(rejected.is_error, "{}", rejected.content);
    assert!(rejected.content.contains("filter"), "{}", rejected.content);
    assert!(!rejected.content.contains("private-value"));
    let valid = json!({"filter":{"kind":"id","id":9}});
    let accepted = manager.call_tool(name, &valid, &cancellation).await;
    assert!(!accepted.is_error, "{}", accepted.content);
    let sent = server
        .requests()
        .into_iter()
        .filter(|request| request.method == "POST")
        .map(|request| request.json())
        .filter(|message| message["method"] == "tools/call")
        .collect::<Vec<_>>();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["params"]["arguments"], valid);
    manager.close_all().await;
    Ok(())
}

/// A rule names a server and a tool. The exposed name of a plugin's server
/// contains the separator, and a long name is cut, so the rule cannot be
/// compared with the parts of that name.
#[tokio::test]
async fn permission_rules_match_the_server_and_tool_behind_an_exposed_name() {
    let long = "delete_everything_in_".repeat(4);
    let longer = format!("{long}test");
    let server = MockHttpServer::start().await;
    server.set_tools(vec![
        mock_tool("delete-repo"),
        mock_tool("legacy"),
        mock_tool("list"),
        mock_tool(&long),
        mock_tool(&longer),
    ]);
    let mut config = McpConfig::default();
    let mut remote = http_server_config(&server.url);
    remote.exposure = Some(McpToolExposure::Direct);
    config.servers.insert("acme__github".to_owned(), remote);
    let mut manager = McpClientManager::new(config, PathBuf::from("."));
    let rules = PermissionRules::from_value(&json!({"deny": [
        "Mcp(acme__github/delete-repo)",
        format!("Mcp(acme__github/{long})"),
        // Written after the exposed name, which used to be the only way.
        "Mcp(acme/github__legacy)",
    ]}))
    .unwrap();
    let permissions = SessionPermissions::new(
        crate::runtime::permissions::PermissionPreset::FullAccess,
        rules,
        true,
    );
    manager.connect(&permissions, None).await;

    let mut allowed = manager
        .definitions()
        .iter()
        .filter(|tool| {
            let call = crate::runtime::model::ToolCall {
                id: "call".to_owned(),
                name: tool.name.clone(),
                input: json!({}),
                arguments_error: None,
            };
            crate::runtime::tools::authorize_without_wait(
                &call,
                Path::new("."),
                &permissions,
                &HashSet::new(),
            )
            .is_ok()
        })
        .filter_map(|tool| manager.tool_origin(&tool.name))
        .map(|(_, tool)| tool.to_owned())
        .collect::<Vec<_>>();
    allowed.sort();
    assert_eq!(allowed, [longer.as_str(), "list"]);
    manager.close_all().await;
}

// A tool may be callable over MCP even when its schema would invalidate the
// entire model request. Check both initial declarations and deferred loading.
#[tokio::test]
async fn provider_incompatible_parameter_names_keep_the_tool_in_codemode() {
    let server = MockHttpServer::start().await;
    let mut invalid = mock_tool("query");
    invalid["inputSchema"]["properties"] = json!({
        "filters": {"type": "array", "items": {"anyOf": [
            {"type": "object", "properties": {"$vectorSearch": {"type": "string"}}}
        ]}}
    });
    let mut valid = mock_tool("read");
    valid["inputSchema"]["properties"] = json!({
        "valid.key-1": {"type": "object", "examples": [{"properties": {"$value": 1}}]}
    });
    server.set_tools(vec![invalid, valid]);
    let mut config = McpConfig::default();
    let mut remote = http_server_config(&server.url);
    remote.exposure = Some(McpToolExposure::Direct);
    config.servers.insert("records".to_owned(), remote);
    let mut manager = McpClientManager::new(config, PathBuf::from("."));
    let permissions = SessionPermissions::new(
        crate::runtime::permissions::PermissionPreset::FullAccess,
        PermissionRules::empty(),
        true,
    );
    manager.connect(&permissions, None).await;
    let direct = manager.direct_definitions();
    assert_eq!(direct.len(), 1);
    assert_eq!(direct[0].name, "mcp__records__read");
    assert!(manager.searchable_definitions().is_empty());
    let script_tool = manager
        .definitions()
        .iter()
        .find(|tool| tool.name == "mcp__records__query")
        .expect("the script catalog must keep the original tool");
    let result = manager
        .call_tool(
            &script_tool.name,
            &json!({
                "filters": [{"$vectorSearch": "needle"}]
            }),
            &CancellationToken::new(),
        )
        .await;
    assert!(!result.is_error, "{}", result.content);
    let sent = server
        .requests()
        .into_iter()
        .filter(|request| request.method == "POST")
        .map(|request| request.json())
        .find(|request| request["method"] == "tools/call")
        .unwrap();
    assert_eq!(
        sent["params"]["arguments"]["filters"][0]["$vectorSearch"],
        "needle"
    );
    manager.close_all().await;
}

#[tokio::test]
async fn http_tools_list_changed_removes_all_tools_when_server_returns_empty_list() {
    for protocol in ["auto", "2026-07-28"] {
        check_http_withdrawal(protocol).await;
    }
}

async fn check_http_withdrawal(protocol: &str) {
    let server = MockHttpServer::start().await;
    server.set_tools(vec![mock_tool("alpha")]);
    let mut config = McpConfig::default();
    let mut server_config = http_server_config(&server.url);
    if protocol == "2026-07-28" {
        server_config.url = Some(server.url.replace("/mcp", "/watch"));
        server_config.protocol = Some(protocol.to_string());
    }
    server_config.exposure = Some(McpToolExposure::Direct);
    config.servers.insert("remote".to_owned(), server_config);
    let mut manager = McpClientManager::new(config, PathBuf::from("."));
    let permissions = SessionPermissions::new(
        crate::runtime::permissions::PermissionPreset::FullAccess,
        crate::runtime::permissions::PermissionRules::empty(),
        true,
    );
    manager.connect(&permissions, None).await;
    assert_eq!(manager.definitions().len(), 1);

    let subscription = if protocol == "2026-07-28" {
        let listen = server
            .wait_for_request(|request| {
                request.header("mcp-method") == Some("subscriptions/listen")
            })
            .await
            .json();
        assert_eq!(listen["params"]["notifications"]["toolsListChanged"], true);
        let meta = json!({"io.modelcontextprotocol/subscriptionId":listen["id"]});
        server.send_stream_event(MockStreamEvent::new(
            Some("ack"),
            json!({"jsonrpc":"2.0","method":"notifications/subscriptions/acknowledged",
                "params":{"notifications":{"toolsListChanged":true},"_meta":meta}}),
        ));
        meta
    } else {
        server
            .wait_for_request(|request| request.method == "GET")
            .await;
        json!({})
    };
    server.set_tools(Vec::new());
    server.send_stream_event(MockStreamEvent::new(
        Some("empty-tools"),
        json!({"jsonrpc":"2.0","method":"notifications/tools/list_changed","params":{"_meta":subscription}}),
    ));
    for _ in 0..1_000 {
        manager.connect(&permissions, None).await;
        if manager.definitions().is_empty() {
            return;
        }
        tokio::task::yield_now().await;
    }
    panic!("withdrawing all MCP HTTP tools must clear definitions");
}

#[cfg(unix)]
#[tokio::test]
async fn stdio_tools_list_changed_refreshes_definitions_on_connect() {
    for protocol in ["auto", "2026-07-28"] {
        check_stdio_refresh(protocol).await;
    }
}

#[cfg(unix)]
async fn check_stdio_refresh(protocol: &str) {
    use std::os::unix::fs::PermissionsExt;

    let directory = tempfile::tempdir().unwrap();
    let script = directory.path().join("stdio-list-changed.sh");
    let state_file = directory.path().join("phase");
    fs::write(&state_file, "1").unwrap();
    fs::write(
        &script,
        r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-11-25","capabilities":{"tools":{}},"serverInfo":{"name":"mock","version":"1.0"}}}'
      ;;
    *'"method":"notifications/initialized"'*)
      ;;
    *'"method":"tools/list"'*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      phase=$(cat "$STATE_FILE")
      if [ "$phase" = "1" ]; then
        printf '%s\n' "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"tools\":[{\"name\":\"first\",\"description\":\"first\",\"inputSchema\":{\"type\":\"object\"}}]}}"
      elif [ "$phase" = "2" ]; then
        printf '3' > "$STATE_FILE"
        printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32603,"message":"unavailable"}}\n' "$id"
      else
        printf '%s\n' "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"tools\":[{\"name\":\"second\",\"description\":\"second\",\"inputSchema\":{\"type\":\"object\"}}]}}"
      fi
      ;;
    *'"method":"server/discover"'*)
      echo '{"jsonrpc":"2.0","id":1,"result":{"supportedVersions":["2026-07-28"],"capabilities":{"tools":{"listChanged":true}}}}'
      stateless=1
      ;;
    *'"method":"subscriptions/listen"'*)
      subscription=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","method":"notifications/subscriptions/acknowledged","params":{"notifications":{"toolsListChanged":true},"_meta":{"io.modelcontextprotocol/subscriptionId":%s}}}\n' "$subscription"
      ;;
    *'"method":"tools/call"'*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '2' > "$STATE_FILE"
      if [ -z "$stateless" ]; then
        printf '%s\n' '{"jsonrpc":"2.0","method":"notifications/tools/list_changed"}'
      elif [ -n "$subscription" ]; then
        printf '{"jsonrpc":"2.0","method":"notifications/tools/list_changed","params":{"_meta":{"io.modelcontextprotocol/subscriptionId":%s}}}\n' "$subscription"
      fi
      printf '%s\n' "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"ok\"}]}}"
      ;;
  esac
done
"#,
    )
    .unwrap();
    let mut permissions = fs::metadata(&script).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&script, permissions).unwrap();

    let server_config: McpServerConfig = serde_json::from_value(json!({
        "command": "/bin/sh",
        "args": [script.to_str().unwrap()],
        "env": {"STATE_FILE": state_file.to_str().unwrap()},
        "protocol": protocol,
        "exposure": "direct",
        "timeout": 5.0
    }))
    .unwrap();
    let mut config = McpConfig::default();
    config.servers.insert("stdio".to_owned(), server_config);
    let mut manager = McpClientManager::new(config, directory.path().to_path_buf());
    let session_permissions = SessionPermissions::new(
        crate::runtime::permissions::PermissionPreset::FullAccess,
        crate::runtime::permissions::PermissionRules::empty(),
        true,
    );
    manager.connect(&session_permissions, None).await;
    assert_eq!(manager.definitions().len(), 1);
    assert!(manager.definitions()[0].name.ends_with("first"));

    let cancel = crate::runtime::CancellationToken::new();
    let call_result = manager
        .call_tool(&manager.definitions()[0].name.clone(), &json!({}), &cancel)
        .await;
    assert!(!call_result.is_error, "{}", call_result.content);
    manager.connect(&session_permissions, None).await;
    assert!(
        manager.definitions().is_empty(),
        "the previous tool was withdrawn"
    );
    // No second notification is sent when the server recovers.
    manager.connect(&session_permissions, None).await;
    assert_eq!(manager.definitions().len(), 1);
    assert!(
        manager.definitions()[0].name.ends_with("second"),
        "stdio tools/list_changed must refresh tool list: {:?}",
        manager.definitions()
    );
}

#[tokio::test]
async fn concurrent_http_404_recovery_reinitializes_session_only_once() {
    let server = MockHttpServer::start().await;
    server.set_tools(vec![mock_tool("alpha")]);
    let client = McpHttpClient::connect("remote", &http_server_config(&server.url))
        .await
        .unwrap();
    let _ = client
        .request("initialize", initialize_params())
        .await
        .unwrap();
    let initial_inits = server
        .requests()
        .into_iter()
        .filter(|request| request.json().get("method") == Some(&json!("initialize")))
        .count();
    assert_eq!(initial_inits, 1);

    // Expire the server session so both concurrent calls observe 404.
    server.expire_session("mock-session");
    let cancel = crate::runtime::CancellationToken::new();
    let (a, b) = tokio::join!(
        client.call_tool(json!({"name":"alpha","arguments":{}}), &cancel),
        client.call_tool(json!({"name":"alpha","arguments":{}}), &cancel)
    );
    assert!(a.is_ok(), "{a:?}");
    assert!(b.is_ok(), "{b:?}");
    let total_inits = server
        .requests()
        .into_iter()
        .filter(|request| request.json().get("method") == Some(&json!("initialize")))
        .count();
    assert_eq!(
        total_inits, 2,
        "concurrent 404 recoveries must share a single reinitialization"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn close_kills_stdio_child_even_while_client_arc_is_held() {
    let directory = tempfile::tempdir().unwrap();
    // A socket per process lets the test observe a surviving helper without
    // racing a PID lookup against zombie reaping by the host.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config: McpServerConfig = serde_json::from_value(json!({
        "command": "python3",
        "args": ["-c", r#"
import os, socket, sys
os.fork()
with socket.create_connection(("127.0.0.1", int(sys.argv[1]))) as stream:
    stream.recv(1)
    stream.sendall(b"survived")
"#, listener.local_addr().unwrap().port().to_string()],
        "timeout": 5.0
    }))
    .unwrap();
    let stdio = McpStdioClient::connect("sleeper", &config, directory.path())
        .await
        .unwrap();
    let shared = Arc::new(tokio::sync::Mutex::new(McpClient::Stdio(stdio)));
    let sockets = [
        listener.accept().await.unwrap().0,
        listener.accept().await.unwrap().0,
    ];
    let held_clone = Arc::clone(&shared);
    {
        let mut guard = shared.lock().await;
        guard.close().await;
        assert!(guard.is_poisoned());
    }
    for mut socket in sockets {
        let _ = socket.shutdown().await;
        let mut reply = Vec::new();
        socket.read_to_end(&mut reply).await.unwrap();
        assert!(reply.is_empty(), "a server process survived close");
    }
    drop(held_clone);
}
