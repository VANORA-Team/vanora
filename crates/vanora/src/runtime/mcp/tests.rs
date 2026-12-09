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
    protocol::{
        McpAuthRequiredError, dispatch_jsonrpc_message, initialize_params, tool_page_cursor,
    },
    tools::{
        limit_mcp_output, mcp_result_content_for_tool, normalize_mcp_input_schema, sha256_prefix,
        tool_exposure_for, tool_pattern_matches, truncate_middle, unique_tool_name,
    },
    transport::{
        HttpTransportState, McpClient, McpHttpClient, ProgressState, SseCursor, SseStreamParser,
    },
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
}

#[test]
fn tool_pattern_matches_treats_regex_metacharacters_literally() {
    assert!(tool_pattern_matches("a.b", "a.b"));
    assert!(!tool_pattern_matches("a.b", "axb"));
    assert!(tool_pattern_matches("a+b", "a+b"));
    assert!(!tool_pattern_matches("a+b", "aab"));
    assert!(tool_pattern_matches("a(b)[c]{d}", "a(b)[c]{d}"));
    assert!(tool_pattern_matches("a|b^c$d\\e", "a|b^c$d\\e"));
    assert!(!tool_pattern_matches("a|b", "a"));
    assert!(!tool_pattern_matches("a.b", "ab"));
}

#[test]
fn tool_pattern_matches_places_stars_at_the_middle_and_both_ends() {
    assert!(tool_pattern_matches("del*e", "delete"));
    assert!(tool_pattern_matches("del*e", "dele"));
    assert!(!tool_pattern_matches("del*e", "delete!"));
    assert!(tool_pattern_matches("*mid*", "xmidy"));
    assert!(tool_pattern_matches("*mid*", "mid"));
    assert!(tool_pattern_matches("*mid*", "midmid"));
    assert!(!tool_pattern_matches("*mid*", "xmi"));
    assert!(tool_pattern_matches("*", ""));
    assert!(tool_pattern_matches("*", "anything"));
    assert!(tool_pattern_matches("*é", "café"));
}

#[test]
fn tool_pattern_matches_treats_adjacent_stars_like_one() {
    assert!(tool_pattern_matches("a**b", "ab"));
    assert!(tool_pattern_matches("a**b", "axxb"));
    assert!(!tool_pattern_matches("a**b", "axx"));
    assert!(!tool_pattern_matches("a**b", "a\nb"));
    assert!(tool_pattern_matches("**", ""));
    assert!(tool_pattern_matches("**", "anything"));
    assert!(!tool_pattern_matches("**", "\n"));
}

#[test]
fn tool_pattern_matches_requires_an_empty_name_for_an_empty_pattern() {
    assert!(tool_pattern_matches("", ""));
    assert!(!tool_pattern_matches("", "a"));
    assert!(!tool_pattern_matches("", " "));
}

#[test]
fn tool_pattern_matches_stars_do_not_span_newlines() {
    assert!(!tool_pattern_matches("*", "\n"));
    assert!(!tool_pattern_matches("a*b", "a\nb"));
    assert!(tool_pattern_matches("a*\nb", "a\nb"));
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
            .any(|message| message.contains("autoEnableCodemode must be a boolean")),
        "diagnostics were {:?}",
        config.diagnostics
    );
    assert_eq!(config.invalid_servers.len(), 1);
    assert!(
        config.invalid_servers[0].1.contains("provider"),
        "invalid auth error was {:?}",
        config.invalid_servers
    );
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
    for (permissions, expected) in [
        (never, "`never`"),
        (
            project_mcp_permissions(
                SandboxMode::WorkspaceWrite,
                ApprovalPolicy::Granular(GranularApprovalPolicy {
                    sandbox_approval: true,
                    ..Default::default()
                }),
            ),
            "project MCP approval is disabled",
        ),
        (read_only, "read-only"),
        (plan, "read-only"),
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
        let diagnostics = manager.take_diagnostics();
        assert!(
            diagnostics.iter().any(|message| message.contains(expected)),
            "{diagnostics:?}"
        );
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
                InteractionKind::Permission { tool_name, prefix_rule: None, .. }
                    if tool_name == "project MCP configuration"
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
async fn auto_enable_codemode_is_consumed_when_connecting() {
    let config = McpConfig::from_value(json!({"autoEnableCodemode": false})).unwrap();
    let mut manager = McpClientManager::new(config, PathBuf::from("."));
    let permissions = project_mcp_permissions(SandboxMode::DangerFullAccess, ApprovalPolicy::Never);
    manager.connect(&permissions, None).await;
    let diagnostics = manager.take_diagnostics();
    assert!(
        diagnostics
            .iter()
            .any(|message| message.contains("autoEnableCodemode=false")),
        "diagnostics were {diagnostics:?}"
    );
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
    assert!(first.contains('_'));
    assert_ne!(first, "mcp__server__".to_owned() + &long_tool);

    let mut colliding = HashSet::new();
    let dashed = unique_tool_name("server", "a-b", &mut colliding);
    let underscored = unique_tool_name("server", "a_b", &mut colliding);
    assert_eq!(dashed, "mcp__server__a_b");
    assert_ne!(dashed, underscored);
    assert!(
        underscored.ends_with(&sha256_prefix("server", "a_b")),
        "a sanitized collision must use the identity hash: {underscored}"
    );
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
    assert_eq!(MAX_TOOL_LIST_PAGES, 1_000);
    assert_eq!(MAX_MESSAGE_BYTES, 16 * 1024 * 1024);
    assert_eq!(REQUEST_TIMEOUT, Duration::from_secs(60));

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

#[test]
fn middle_truncation_keeps_the_start_and_end() {
    let text = format!("start{}\u{00e9}end", "x".repeat(1_000));
    let truncation = truncate_middle(&text, 64).unwrap();
    assert!(truncation.content.starts_with("start"));
    assert!(truncation.content.ends_with("end"));
    assert!(truncation.content.contains("chars truncated"));
    assert!(truncation.content.is_char_boundary(0));
    assert_eq!(truncation.total_bytes, text.len());
    assert!(truncate_middle("short", 64).is_none());
}

#[tokio::test]
async fn long_results_are_middle_truncated_and_saved_in_full() {
    let original = "a".repeat(MAX_MCP_OUTPUT_BYTES + 5_000);
    let (content, details, path) = limit_mcp_output(original.clone(), Some("server"));
    let path = path.expect("full output file");
    assert!(content.starts_with("Warning: truncated output"));
    assert!(content.contains("chars truncated"));
    assert!(content.contains("[Full output:"));
    assert_eq!(fs::read_to_string(&path).unwrap(), original);
    let details = details.unwrap();
    assert_eq!(details["truncated"], true);
    assert_eq!(details["originalBytes"], original.len());
}

#[tokio::test]
async fn empty_error_and_resource_links_match_pi_text() {
    let error =
        mcp_result_content_for_tool(&json!({"content": [], "isError": true}), "server", "tool")
            .await;
    assert!(error.is_error);
    assert_eq!(error.content, "MCP tool server/tool returned an error");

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
    assert!(linked.content.contains("(text/plain, 2.0 KiB)"));
    assert!(linked.content.contains("read_mcp_resource"));
    assert!(linked.content.contains("server \"server\""));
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
    assert!(converted.content.contains("Binary resource"));
    assert!(converted.content.contains("saved to"));
    let details = converted.details.unwrap();
    let path = details["savedResources"][0].as_str().unwrap();
    assert_eq!(fs::read(path).unwrap(), bytes);
}

#[tokio::test]
async fn notifications_refresh_tools_log_and_reset_progress() {
    let state = HttpTransportState::default();
    dispatch_jsonrpc_message(
        &json!({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"}),
        None,
        Some(&state),
        None,
        Some("server"),
    )
    .unwrap();
    assert!(state.tools_changed.swap(false, Ordering::AcqRel));

    dispatch_jsonrpc_message(
        &json!({
            "jsonrpc": "2.0",
            "method": "notifications/message",
            "params": {"level": "warning", "logger": "db", "data": "slow query"}
        }),
        None,
        Some(&state),
        None,
        Some("server"),
    )
    .unwrap();
    let logs = state.logs.lock().unwrap().clone();
    assert!(logs.iter().any(|line| line.contains("slow query")
        && line.contains("[warning]")
        && line.contains("server")));

    let progress = ProgressState::for_token(7);
    let notified = progress.notify.notified();
    dispatch_jsonrpc_message(
        &json!({
            "jsonrpc": "2.0",
            "method": "notifications/progress",
            "params": {"progressToken": 7, "progress": 1}
        }),
        None,
        Some(&state),
        Some(&progress),
        Some("server"),
    )
    .unwrap();
    tokio::time::timeout(Duration::from_millis(50), notified)
        .await
        .expect("progress must reset the request timeout");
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

    async fn wait_for_request<F>(&self, mut predicate: F) -> MockHttpRequest
    where
        F: FnMut(&MockHttpRequest) -> bool,
    {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let found = self
                    .state
                    .requests
                    .lock()
                    .expect("requests lock")
                    .iter()
                    .find(|request| predicate(request))
                    .cloned();
                if let Some(request) = found {
                    return request;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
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
}

async fn handle_mock_http(mut stream: TcpStream, state: Arc<MockHttpState>) {
    let Some(request) = read_mock_request(&mut stream).await else {
        return;
    };
    if request.method == "GET" {
        let receiver = state.stream_tx.subscribe();
        state.requests.lock().expect("requests lock").push(request);
        handle_mock_stream(&mut stream, &state, receiver).await;
        return;
    }
    let method = request.method.clone();
    state
        .requests
        .lock()
        .expect("requests lock")
        .push(request.clone());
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
    if !matches!(
        method_name,
        Some("initialize" | "notifications/initialized")
    ) && request.header("mcp-session-id").is_some_and(|sid| {
        state
            .expired_sessions
            .lock()
            .expect("expired sessions lock")
            .contains(sid)
    }) {
        write_mock_response(&mut stream, 404, Vec::new(), b"session expired").await;
        return;
    }
    match method_name {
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

async fn wait_for_cached_tools(client: &McpClient, expected: &[Value]) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if client.cached_http_tools().as_deref() == Some(expected) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("timed out waiting for cached tools");
}

async fn wait_for_log(client: &McpClient, needle: &str) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if client.take_logs().iter().any(|line| line.contains(needle)) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("timed out waiting for mock server log");
}

async fn wait_for_list_changes(client: &McpClient) -> McpListChanges {
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut seen = McpListChanges::default();
        loop {
            let changes = client.take_list_changes();
            seen.tools |= changes.tools;
            seen.resources |= changes.resources;
            seen.prompts |= changes.prompts;
            if seen.resources && seen.prompts {
                return seen;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("timed out waiting for list-change notifications")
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
    let message = format!("{error:#}");
    assert!(message.contains("WWW-Authenticate"), "{message}");
    assert!(message.contains("headers.Authorization"), "{message}");
    assert!(message.contains("auth.provider"), "{message}");
    assert!(message.contains("environment variable"), "{message}");
    assert!(message.contains("${MCP_TOKEN}"), "{message}");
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
    assert_eq!(refreshes.load(Ordering::Acquire), 1);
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
            MockStreamEvent::new(
                Some("event-7"),
                json!({"jsonrpc":"2.0","method":"notifications/tools/list_changed"}),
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

    wait_for_log(&client, "hello").await;
    let changes = wait_for_list_changes(&client).await;
    assert!(changes.resources);
    assert!(changes.prompts);
    wait_for_cached_tools(&client, &[mock_tool("alpha")]).await;

    server.set_tools(vec![mock_tool("beta")]);
    server.send_stream_event(MockStreamEvent::new(
        Some("event-8"),
        json!({"jsonrpc":"2.0","method":"notifications/tools/list_changed"}),
    ));
    wait_for_cached_tools(&client, &[mock_tool("beta")]).await;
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
fn dispatch_jsonrpc_message_matches_canonical_string_request_ids() {
    let ok_numeric = json!({"jsonrpc": "2.0", "id": 7, "result": {"ok": true}});
    assert_eq!(
        dispatch_jsonrpc_message(&ok_numeric, Some(7), None, None, None)
            .unwrap()
            .response,
        Some(json!({"ok": true}))
    );

    let ok_string = json!({"jsonrpc": "2.0", "id": "7", "result": {"ok": "from-string"}});
    assert_eq!(
        dispatch_jsonrpc_message(&ok_string, Some(7), None, None, None)
            .unwrap()
            .response,
        Some(json!({"ok": "from-string"}))
    );

    let err_string = json!({
        "jsonrpc": "2.0",
        "id": "7",
        "error": {"code": -32000, "message": "boom"}
    });
    let error = dispatch_jsonrpc_message(&err_string, Some(7), None, None, None)
        .err()
        .expect("matching string id error must surface");
    assert!(error.to_string().contains("boom"), "{error:#}");

    for ignored_id in [
        json!("8"),
        json!("07"),
        json!("+7"),
        json!(" 7 "),
        json!(null),
        json!(8),
    ] {
        let message = json!({"jsonrpc": "2.0", "id": ignored_id, "result": {"ok": true}});
        assert_eq!(
            dispatch_jsonrpc_message(&message, Some(7), None, None, None)
                .unwrap()
                .response,
            None,
            "id {ignored_id} must not match expected id 7"
        );
    }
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

    assert!(is_sensitive_env_var("OPENAI_API_KEY"));
    assert!(is_sensitive_env_var("AWS_SECRET_ACCESS_KEY"));
    assert!(is_sensitive_env_var("GITHUB_TOKEN"));
    assert!(is_sensitive_env_var("DB_PASSWORD"));
    assert!(!is_sensitive_env_var("PATH"));
    assert!(!is_sensitive_env_var("RUST_LOG"));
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
    let client = McpHttpClient::connect("remote", &http_server_config(&server.url))
        .await
        .unwrap();
    let _ = client
        .request("initialize", initialize_params())
        .await
        .unwrap();

    // Simulate a concurrent tools/list_changed notification arriving on the
    // background SSE stream while a tool call executes.
    client.state.tools_changed.store(true, Ordering::Release);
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
    let err = strict_parser
        .feed(oversized.as_bytes(), &mut cursor, &mut ignore_message)
        .expect_err("single oversized event must fail");
    assert!(format!("{err:#}").contains("exceeds 32 bytes"), "{err:#}");
}

#[tokio::test]
async fn http_tools_list_changed_removes_all_tools_when_server_returns_empty_list() {
    let server = MockHttpServer::start().await;
    server.set_tools(vec![mock_tool("alpha")]);
    let mut config = McpConfig::default();
    let mut server_config = http_server_config(&server.url);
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

    server.set_tools(Vec::new());
    server.send_stream_event(MockStreamEvent::new(
        Some("empty-tools"),
        json!({"jsonrpc":"2.0","method":"notifications/tools/list_changed"}),
    ));
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            manager.connect(&permissions, None).await;
            if manager.definitions().is_empty() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("withdrawing all MCP HTTP tools must clear definitions");
}

#[cfg(unix)]
#[tokio::test]
async fn stdio_tools_list_changed_refreshes_definitions_on_connect() {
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
      else
        printf '%s\n' "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"tools\":[{\"name\":\"second\",\"description\":\"second\",\"inputSchema\":{\"type\":\"object\"}}]}}"
      fi
      ;;
    *'"method":"tools/call"'*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '2' > "$STATE_FILE"
      printf '%s\n' '{"jsonrpc":"2.0","method":"notifications/tools/list_changed"}'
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
        client.call_tool("alpha", json!({}), &cancel),
        client.call_tool("alpha", json!({}), &cancel)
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

#[tokio::test]
async fn dropping_pending_connect_aborts_background_task() {
    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
    let handle = tokio::spawn(async move {
        let _guard = done_tx;
        std::future::pending::<Result<PreparedMcpServer>>().await
    });
    let pending = PendingConnect {
        name: "slow".to_owned(),
        direct: false,
        handle: Some(handle),
    };
    drop(pending);
    let result = tokio::time::timeout(std::time::Duration::from_secs(1), done_rx)
        .await
        .expect("dropping PendingConnect must abort its task promptly");
    assert!(
        result.is_err(),
        "aborted task must drop its guard without sending"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn close_kills_stdio_child_even_while_client_arc_is_held() {
    let directory = tempfile::tempdir().unwrap();
    let config: McpServerConfig = serde_json::from_value(json!({
        "command": "/bin/sh",
        "args": ["-c", "sleep 60"],
        "timeout": 5.0
    }))
    .unwrap();
    let stdio = McpStdioClient::connect("sleeper", &config, directory.path())
        .await
        .unwrap();
    let shared = Arc::new(tokio::sync::Mutex::new(McpClient::Stdio(stdio)));
    let held_clone = Arc::clone(&shared);
    {
        let mut guard = shared.lock().await;
        guard.close().await;
        assert!(guard.is_poisoned());
    }
    // Even though `held_clone` keeps the client alive, the child must exit promptly.
    let status = {
        let mut guard = held_clone.lock().await;
        let McpClient::Stdio(ref mut client) = *guard else {
            unreachable!()
        };
        tokio::time::timeout(std::time::Duration::from_secs(2), client._child.wait())
            .await
            .expect("close must kill stdio child")
            .unwrap()
    };
    assert!(!status.success());
}
