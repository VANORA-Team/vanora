//! End-to-end integration tests for the WebAssembly TUI plugin host.

use std::fs;

use crate::runtime::SessionMetadata;
use crate::wasm_host::component_builder::{ScriptedAction, ScriptedPluginSpec};
use axum::{
    Json, Router,
    extract::{Path as AxumPath, State as AxumState},
    http::{StatusCode, header},
    response::IntoResponse,
    routing::get,
};
use crossterm::event::{KeyEvent, KeyModifiers};
use tempfile::tempdir;

use super::{
    script::test_wasm::{RoutedTuiComponent, TuiReply, build_scripted},
    *,
};

fn init_test_theme() {
    use std::sync::Once;
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        let _ = theme::initialize(Some("dark"));
    });
}

fn make_tab(id: usize, workspace: &Path) -> Tab {
    let (prompt_tx, _) = mpsc::unbounded_channel();
    let (queue_tx, _) = mpsc::unbounded_channel();
    let (dequeue_tx, _) = mpsc::unbounded_channel();
    let (setting_tx, _) = mpsc::unbounded_channel();
    let (cancel_tx, _) = tokio::sync::watch::channel(CancelCommand::Idle);
    let mut app = App::new("test-provider", None, "test-model", String::new(), None);
    app.state = RunState::Editing;
    app.workspace_root = Some(workspace.to_path_buf());
    Tab {
        id,
        title: format!("Tab {id}"),
        app,
        autocomplete_root: Some(workspace.to_path_buf()),
        git_branch: None,
        local_resources: Some(LocalTabResources {
            directory: workspace.to_path_buf(),
            workspace_trusted: true,
            agent_user_dir: workspace.to_path_buf(),
            prompt_paths: Vec::new(),
            skill_paths: Vec::new(),
            templates: Arc::new(PromptTemplates::default()),
            skills: Arc::new(SkillCatalog::default()),
            plugin_commands: Vec::new(),
        }),
        session_reader: None,
        session_name_control: None,
        session_store: None,
        session_id: None,
        bash_control: BashControlHandle::default(),
        queue_control: None,
        host: None,
        remote_workspace: None,
        remote_session_id: None,
        prompt_tx: Some(prompt_tx),
        queue_tx,
        dequeue_tx,
        setting_tx,
        remote_interaction_tx: None,
        cancel_tx,
        worker: None,
        interaction_worker: None,
    }
}

fn make_local_mode() -> SessionMode {
    let dir = std::env::temp_dir().join("vanora-tui-plugin-test-mode");
    let provider: ProviderKind = "openai".parse().unwrap();
    SessionMode::Local(Box::new(LocalSessionMode {
        settings: SessionSettings {
            workspace_trusted: true,
            plugins: Arc::new(PluginManager::empty()),
            provider: provider.clone(),
            api: None,
            model: "gpt-4o-mini".to_owned(),
            api_key: "test".to_owned(),
            api_key_override: None,
            base_url_override: None,
            request_options: Default::default(),
            thinking_selection: ThinkingSelection::Unspecified,
            base_url: None,
            google_cloud_project: None,
            google_cloud_location: None,
            tool_dir: dir.clone(),
            agent_user_dir: dir.join("user-agents"),
            agent_project_dir: dir.join("project-agents"),
            settings_skill_paths: Vec::new(),
            settings_prompt_paths: Vec::new(),
            store: SessionStore::from_sessions_dir(dir.join("sessions")),
            permission_mode: Default::default(),
            permission_preset: None,
            sandbox_mode: None,
            approval_policy: None,
            auto_review: None,
            mcp: Default::default(),
            prompt_templates: Arc::new(PromptTemplates::default()),
            skills: Arc::new(SkillCatalog::default()),
            scoped_models: Vec::new(),
            session_defaults: Default::default(),
            task_completion_notification_mode: Default::default(),
            settings: Arc::new(VanoraSettings::default()),
        },
        provider,
        api: None,
        model: "gpt-4o-mini".to_owned(),
        model_autocomplete_items: Vec::new(),
        thinking_autocomplete_items: Vec::new(),
        scoped_model_options: Vec::new(),
        keymap: keymap::KeymapCell::new(None),
        signed_out: false,
        cli_plugins: None,
        closing_sessions: Arc::new(ClosingLocalSessions::default()),
        pending_sessions: Arc::new(PendingLocalSessions::default()),
    }))
}

fn write_wasm_plugin_package(
    dir: &Path,
    name: &str,
    manifest_extra: Value,
    wasm_bytes: &[u8],
) -> PathBuf {
    let pkg = dir.join(name);
    fs::create_dir_all(&pkg).unwrap();
    let mut manifest = json!({
        "apiVersion": 2,
        "name": name,
        "version": "0.2.0",
        "runtime": { "kind": "wasm", "entry": "plugin.wasm" },
        "ui": { "tui": "plugin.wasm" }
    });
    if let (Some(base), Some(extra)) = (manifest.as_object_mut(), manifest_extra.as_object()) {
        for (k, v) in extra {
            base.insert(k.clone(), v.clone());
        }
    }
    fs::write(pkg.join("plugin.json"), manifest.to_string()).unwrap();
    fs::write(pkg.join("plugin.wasm"), wasm_bytes).unwrap();
    pkg
}

fn render_panel_text(app: &App, width: u16, height: u16) -> String {
    init_test_theme();
    let mut terminal =
        Terminal::new(ratatui::backend::TestBackend::new(width, height)).expect("test terminal");
    let mut frame = terminal.get_frame();
    draw(app, &mut frame);
    let buf = frame.buffer_mut();
    (0..height)
        .map(|row| {
            (0..width)
                .map(|col| buf[(col, row)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn wasm_panel_opens_navigates_nested_widgets_and_draws_without_invoking_wasm() {
    init_test_theme();
    let workspace = tempdir().unwrap();
    let user_dir = tempdir().unwrap();
    let cli_dir = tempdir().unwrap();

    let wasm = RoutedTuiComponent::new(json!({
        "tuiCommands": [{
            "name": "review",
            "description": "Open code review panel",
            "argumentHint": "[query]",
            "hasCompletion": true
        }]
    }))
    .on_init_default(TuiReply::Json(json!({
        "view": {
            "title": "Review Findings",
            "blockedKind": "question",
            "focus": "findings",
            "controls": [{
                "kind": "row",
                "children": [
                    {
                        "kind": "column",
                        "children": [
                            { "kind": "text", "text": "Select finding" },
                            {
                                "kind": "list",
                                "id": "findings",
                                "items": [
                                    { "id": "f1", "label": "Missing bounds check" },
                                    { "id": "f2", "label": "Unchecked unwrap" }
                                ],
                                "selected": 0
                            }
                        ]
                    },
                    {
                        "kind": "column",
                        "children": [
                            { "kind": "input", "id": "note", "label": "Filter", "value": "init" }
                        ]
                    }
                ]
            }]
        },
        "state": { "selected": "f1" }
    })))
    .on_update_event_contains(
        "\"kind\":\"complete\"",
        TuiReply::Json(json!({
            "completions": [
                { "value": "bounds", "label": "bounds", "description": "Filter bounds issues" }
            ]
        })),
    )
    .on_update_event_contains(
        "\"kind\":\"select\"",
        TuiReply::Json(json!({
            "status": "Selected f2",
            "state": { "selected": "f2" }
        })),
    )
    .on_update_event_contains(
        "\"kind\":\"change\"",
        TuiReply::Json(json!({
            "status": "Filter updated",
            "state": { "selected": "f2", "filter": "initx" }
        })),
    )
    .on_update_event_contains(
        "\"kind\":\"submit\"",
        TuiReply::Json(json!({
            "view": {
                "title": "Submitted Note",
                "controls": [{ "kind": "text", "text": "Saved review note" }]
            },
            "state": { "submitted": true }
        })),
    )
    .on_update_event_contains(
        "\"kind\":\"cancel\"",
        TuiReply::Json(json!({ "close": true })),
    )
    .build();

    let pkg = write_wasm_plugin_package(cli_dir.path(), "reviewer", json!({}), &wasm);
    let (catalog, diagnostics) = Catalog::load(
        workspace.path(),
        user_dir.path(),
        std::slice::from_ref(&pkg),
        true,
        false,
    );
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    assert!(
        user_dir.path().join("cache/wasm").exists(),
        "AOT cache directory should be populated"
    );

    let mut tab = make_tab(1, workspace.path());
    let mode = make_local_mode();
    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    bind(&mut tab, &catalog);

    let available: Vec<_> = available_commands(&tab.app).collect();
    assert_eq!(available.len(), 1);
    assert_eq!(available[0].name, "review");
    assert_eq!(
        description(available[0]),
        "[query] · Open code review panel"
    );
    assert!(has_completion(&tab.app, "review"));

    let completions = complete(&mut tab.app, "review", "", "bo");
    assert_eq!(completions.len(), 1);
    assert_eq!(completions[0].value, "bounds");

    tab.app.set_prompt("/review".to_owned());
    assert!(execute(&mut tab, &mode, "/review", &event_tx));
    assert!(
        tab.app.prompt.is_empty(),
        "submitted command cleared from composer"
    );
    assert!(is_open(&tab.app));
    assert!(blocked_status(&tab.app).is_some());

    let rendered = render_panel_text(&tab.app, 80, 24);
    assert!(rendered.contains("Review Findings"), "{rendered}");
    assert!(rendered.contains("Missing bounds check"), "{rendered}");
    assert!(rendered.contains("Unchecked unwrap"), "{rendered}");
    assert!(rendered.contains("init"), "{rendered}");

    // Navigate Down in list -> `select` event
    assert!(dispatch_with_tab_row(
        &mut tab.app,
        &Event::Key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)),
        0
    ));
    assert_eq!(tab.app.status, "Selected f2");

    // Tab moves focus from `findings` list to `note` input inside the sibling nested column!
    assert!(dispatch_with_tab_row(
        &mut tab.app,
        &Event::Key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)),
        0
    ));
    let target = crate::tui::clipboard_paste_target(&tab.app).expect("focused plugin input");
    tab.app.clipboard_paste_focus = Some(target.clone());
    tab.app
        .handle_worker_event(crate::tui::UiEvent::ClipboardPasteFinished {
            target,
            focus_version: tab.app.clipboard_focus_version,
            payload: crate::tui::ClipboardPayload::Text("x".to_owned()),
        });
    assert_eq!(tab.app.status, "Filter updated");
    assert_eq!(
        with_clipboard_input(&tab.app, |_, value| value.to_owned()).as_deref(),
        Some("initx")
    );
    assert_eq!(
        crate::tui::handle_clipboard_event(
            &mut tab,
            &Event::Paste("y".to_owned()),
            &crate::tui::DrawnRows::default(),
            &event_tx,
        ),
        Some(false)
    );
    assert_eq!(
        with_clipboard_input(&tab.app, |_, value| value.to_owned()).as_deref(),
        Some("initxy")
    );

    // Enter submits the input -> `submit` event replaces panel view
    assert!(dispatch_with_tab_row(
        &mut tab.app,
        &Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        0
    ));
    let rendered = render_panel_text(&tab.app, 80, 24);
    assert!(rendered.contains("Submitted Note"), "{rendered}");
    assert!(rendered.contains("Saved review note"), "{rendered}");

    // Esc sends `cancel` -> closes panel
    assert!(dispatch_with_tab_row(
        &mut tab.app,
        &Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        0
    ));
    assert!(!is_open(&tab.app));

    // Also verify `draw` NEVER invokes Wasm even when `tui-update` would enter an infinite loop.
    let loop_on_update = RoutedTuiComponent::new(json!({
        "tuiCommands": [{ "name": "static-view", "description": "Static cached panel" }]
    }))
    .on_init_default(TuiReply::Json(json!({
        "panel": {
            "title": "Cached View",
            "controls": [{ "kind": "text", "text": "Pure cached render" }]
        }
    })))
    .on_update_default(TuiReply::InfiniteLoop)
    .build();
    let pkg2 = write_wasm_plugin_package(cli_dir.path(), "cached", json!({}), &loop_on_update);
    let (catalog2, diag2) = Catalog::load(
        workspace.path(),
        user_dir.path(),
        std::slice::from_ref(&pkg2),
        true,
        false,
    );
    assert!(diag2.is_empty());
    bind(&mut tab, &catalog2);
    assert!(execute(&mut tab, &mode, "/static-view", &event_tx));
    let start = Instant::now();
    let text = render_panel_text(&tab.app, 80, 24);
    assert!(text.contains("Pure cached render"));
    assert!(
        start.elapsed() < Duration::from_millis(35),
        "draw must only paint cached widgets without invoking Wasm"
    );
}

#[tokio::test]
async fn session_queries_and_recent_messages_work_locally_and_remotely_with_caps_and_permissions() {
    init_test_theme();
    let workspace = tempdir().unwrap();
    let user_dir = tempdir().unwrap();
    let cli_dir = tempdir().unwrap();
    let store_dir = tempdir().unwrap();

    let store = SessionStore::from_sessions_dir(store_dir.path());
    let created = store
        .create(SessionMetadata::new(json!({ "cwd": workspace.path() })))
        .unwrap();
    let session_id = created.id;
    store
        .set_display_name(session_id, "Review Session")
        .unwrap();

    // Populate 60 visible messages (exceeding the 50-message cap) plus thinking & bash blocks,
    // and include large multi-kilobyte messages so total raw text exceeds 64 KiB.
    store
        .append(
            session_id,
            "message",
            json!({
                "type": "user",
                "vanoraRpcBash": true,
                "payload": "Ran `ls`\n```\nsecret-bash\n```"
            }),
        )
        .unwrap();
    let chunk = "x".repeat(2048);
    for idx in 0..30 {
        store
            .append(
                session_id,
                "message",
                json!({
                    "type": "user",
                    "payload": format!("user-{idx:02} {chunk}")
                }),
            )
            .unwrap();
        store
            .append(
                session_id,
                "message",
                json!({
                    "type": "assistant",
                    "payload": {
                        "content": [
                            { "type": "thinking", "thinking": "private-chain-of-thought" },
                            { "type": "text", "text": format!("assistant-{idx:02} {chunk}") }
                        ]
                    }
                }),
            )
            .unwrap();
    }

    // Plugin that requests `getSession`, `listSessions`, and `recentMessages(limit: 50)`,
    // echoing the delivered `result` event JSON into `state` so we can inspect exact payloads.
    let mut spec = ScriptedPluginSpec::new();
    spec.activate = ScriptedAction::ok(
        json!({
            "tuiCommands": [
                { "name": "inspect-session", "description": "Inspect session" },
                { "name": "inspect-recent", "description": "Inspect recent messages" }
            ]
        })
        .to_string(),
    );
    spec.tui_init.insert(
        "inspect-session".to_owned(),
        ScriptedAction::ok(
            json!({
                "panel": { "title": "Session Info", "controls": [{ "kind": "text", "text": "Loading..." }] },
                "requests": [
                    { "id": "cur", "operation": "getSession" },
                    { "id": "all", "operation": "listSessions" }
                ]
            })
            .to_string(),
        ),
    );
    spec.tui_init.insert(
        "inspect-recent".to_owned(),
        ScriptedAction::ok(
            json!({
                "view": { "title": "Recent Messages", "controls": [{ "kind": "text", "text": "Loading..." }] },
                "effects": [
                    { "kind": "query", "id": "recent", "operation": "recentMessages", "limit": 50 }
                ]
            })
            .to_string(),
        ),
    );
    // Echo the incoming `event_json` inside `{"state": <event_json>}`? Let's use `RoutedTuiComponent`
    // or a tiny WAT wrapper that stores `event_json` into `"state"`!
    drop(spec);

    // Build a routed component whose `tui-update` echoes `event_json` inside `{"state": <event_json>}`!
    let echo_state_wat = RoutedTuiComponent::new(json!({
        "tuiCommands": [
            { "name": "inspect-session", "description": "Inspect session" },
            { "name": "inspect-recent", "description": "Inspect recent messages" }
        ]
    }))
    .on_init_panel(
        "inspect-session",
        TuiReply::Json(json!({
            "panel": { "title": "Session Info", "controls": [{ "kind": "text", "text": "Loading" }] },
            "requests": [
                { "id": "cur", "operation": "getSession" },
                { "id": "all", "operation": "listSessions" }
            ]
        })),
    )
    .on_init_panel(
        "inspect-recent",
        TuiReply::Json(json!({
            "view": { "title": "Recent Messages", "controls": [{ "kind": "text", "text": "Loading" }] },
            "effects": [
                { "kind": "query", "id": "recent", "operation": "recentMessages", "limit": 50 }
            ]
        })),
    )
    .on_update_default(TuiReply::EchoEventAsState)
    .build();

    // 1) Permission-denied check when `session.recentMessages` is NOT granted:
    let denied_pkg = write_wasm_plugin_package(
        cli_dir.path(),
        "denied-plugin",
        json!({ "permissions": { "session": "read" } }),
        &echo_state_wat,
    );
    let (denied_catalog, diag) = Catalog::load(
        workspace.path(),
        user_dir.path(),
        std::slice::from_ref(&denied_pkg),
        true,
        false,
    );
    assert!(diag.is_empty(), "{diag:?}");
    let mut tab = make_tab(1, workspace.path());
    tab.session_store = Some(store.clone());
    tab.session_id = Some(session_id);
    let local_mode = make_local_mode();
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    bind(&mut tab, &denied_catalog);

    assert!(execute(&mut tab, &local_mode, "/inspect-recent", &event_tx));
    assert!(!is_open(&tab.app));
    assert!(
        tab.app.status.contains("session.recentMessages"),
        "unexpected status: {}",
        tab.app.status
    );

    // 2) Allowed check when both `permissions.session = "read"` and `session.recentMessages` are granted:
    let allowed_pkg = write_wasm_plugin_package(
        cli_dir.path(),
        "allowed-plugin",
        json!({
            "permissions": { "session": "read" },
            "ui": {
                "tui": {
                    "entry": "plugin.wasm",
                    "capabilities": ["session.recentMessages"]
                }
            }
        }),
        &echo_state_wat,
    );
    let (allowed_catalog, diag) = Catalog::load(
        workspace.path(),
        user_dir.path(),
        std::slice::from_ref(&allowed_pkg),
        true,
        false,
    );
    assert!(diag.is_empty(), "{diag:?}");
    unload(&mut tab.app);
    bind(&mut tab, &allowed_catalog);

    // Test `getSession` + `listSessions`:
    assert!(execute(
        &mut tab,
        &local_mode,
        "/inspect-session",
        &event_tx
    ));
    assert!(is_open(&tab.app));
    let mut seen_ids = Vec::new();
    for _ in 0..2 {
        let (_, UiEvent::TuiPluginResult(res)) =
            time::timeout(Duration::from_secs(5), event_rx.recv())
                .await
                .unwrap()
                .unwrap()
        else {
            panic!("expected TuiPluginResult");
        };
        deliver(&mut tab.app, *res);
        let state = &tab.app.tui_plugins.panel.as_ref().unwrap().state;
        assert_eq!(state["ok"], true);
        seen_ids.push(state["id"].as_str().unwrap().to_owned());
        if state["id"] == "cur" {
            assert_eq!(state["value"]["name"], "Review Session");
        } else if state["id"] == "all" {
            assert_eq!(state["value"].as_array().unwrap().len(), 1);
        }
    }
    seen_ids.sort();
    assert_eq!(seen_ids, vec!["all", "cur"]);

    // Test local `recentMessages`:
    assert!(execute(&mut tab, &local_mode, "/inspect-recent", &event_tx));
    let (_, UiEvent::TuiPluginResult(res)) = time::timeout(Duration::from_secs(5), event_rx.recv())
        .await
        .unwrap()
        .unwrap()
    else {
        panic!("expected TuiPluginResult");
    };
    deliver(&mut tab.app, *res);
    let recent_state = &tab.app.tui_plugins.panel.as_ref().unwrap().state;
    assert_eq!(recent_state["ok"], true, "{recent_state}");
    let messages = recent_state["value"].as_array().unwrap();
    assert!(
        !messages.is_empty() && messages.len() <= 50,
        "len={}",
        messages.len()
    );
    let total_utf8: usize = messages
        .iter()
        .map(|m| m["text"].as_str().unwrap().len())
        .sum();
    assert!(
        total_utf8 <= 64 * 1024,
        "recentMessages must cap total UTF-8 text at 64 KiB, got {total_utf8}"
    );
    for m in messages {
        let role = m["role"].as_str().unwrap();
        let text = m["text"].as_str().unwrap();
        assert!(matches!(role, "user" | "assistant"));
        assert!(!text.contains("private-chain-of-thought"));
        assert!(!text.contains("secret-bash"));
    }
    assert!(
        messages.last().unwrap()["text"]
            .as_str()
            .unwrap()
            .starts_with("assistant-29"),
        "most recent message must be at the end in chronological order"
    );

    // 3) Test remote `recentMessages` over `RemoteServerClient` against an in-process Axum server!
    let mut exported_jsonl = Vec::new();
    store.export_jsonl(session_id, &mut exported_jsonl).unwrap();
    let remote_sid = session_id.to_string();
    let app_router = Router::new()
        .route(
            "/v2/sessions/{id}/export.jsonl",
            get(
                |AxumPath(id): AxumPath<String>,
                 AxumState((expected_id, body)): AxumState<(String, Vec<u8>)>| async move {
                    if id != expected_id {
                        return StatusCode::NOT_FOUND.into_response();
                    }
                    (
                        StatusCode::OK,
                        [
                            (header::CONTENT_TYPE, "application/x-ndjson"),
                            (
                                header::CONTENT_DISPOSITION,
                                "attachment; filename=\"session.jsonl\"",
                            ),
                        ],
                        body,
                    )
                        .into_response()
                },
            ),
        )
        .route(
            "/v2/sessions",
            get(
                |AxumState((expected_id, _)): AxumState<(String, Vec<u8>)>| async move {
                    Json(json!({
                        "sessions": [{
                            "sessionId": expected_id,
                            "sessionName": "Remote Session",
                            "entryCount": 61
                        }]
                    }))
                },
            ),
        )
        .with_state((remote_sid.clone(), exported_jsonl));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_task = tokio::spawn(async move {
        let _ = axum::serve(listener, app_router).await;
    });

    let client = RemoteServerClient::new(&format!("http://{addr}"), "test-token").unwrap();
    let remote_mode = SessionMode::Remote(Box::new(RemoteSessionMode {
        host: Some(Arc::from("prod-box")),
        client,
        access: RemoteAccess::Owner,
        model_catalog: Default::default(),
        keymap: keymap::KeymapCell::new(None),
    }));

    let mut remote_tab = make_tab(2, workspace.path());
    remote_tab.session_id = None;
    remote_tab.remote_session_id = Some(remote_sid);
    remote_tab.host = Some(Arc::from("prod-box"));
    bind(&mut remote_tab, &allowed_catalog);

    assert!(execute(
        &mut remote_tab,
        &remote_mode,
        "/inspect-recent",
        &event_tx
    ));
    let (_, UiEvent::TuiPluginResult(remote_res)) =
        time::timeout(Duration::from_secs(5), event_rx.recv())
            .await
            .unwrap()
            .unwrap()
    else {
        panic!("expected remote TuiPluginResult");
    };
    deliver(&mut remote_tab.app, *remote_res);
    let remote_state = &remote_tab.app.tui_plugins.panel.as_ref().unwrap().state;
    assert_eq!(remote_state["ok"], true, "{remote_state}");
    let remote_msgs = remote_state["value"].as_array().unwrap();
    assert_eq!(remote_msgs.len(), messages.len());
    assert!(
        remote_msgs.last().unwrap()["text"]
            .as_str()
            .unwrap()
            .starts_with("assistant-29")
    );
    server_task.abort();
}

#[tokio::test]
async fn draft_insert_sanitizes_on_user_actions_and_blocks_background_or_view_only() {
    let workspace = tempdir().unwrap();
    let user_dir = tempdir().unwrap();
    let cli_dir = tempdir().unwrap();
    let store_dir = tempdir().unwrap();
    let store = SessionStore::from_sessions_dir(store_dir.path());
    let session_id = store.create(SessionMetadata::new(json!({}))).unwrap().id;

    let wasm = RoutedTuiComponent::new(json!({
        "tuiCommands": [
            { "name": "quick-quote", "description": "Insert immediately" },
            { "name": "panel-quote", "description": "Insert on Enter or sneak on result" }
        ]
    }))
    .on_init_args(
        "",
        TuiReply::Json(json!({
            "panel": {
                "title": "Quote Picker",
                "focus": "quotes",
                "controls": [{
                    "kind": "list",
                    "id": "quotes",
                    "items": [{ "id": "q1", "label": "Quote 1" }],
                    "selected": 0
                }]
            },
            "requests": [{ "id": "bg", "operation": "getSession" }]
        })),
    )
    .on_init_args(
        "now",
        TuiReply::Json(json!({
            "draftInsert": "\u{1b}[31mFix bug\u{1b}[0m\r\nin parser\u{0007}",
            "status": "Inserted snippet"
        })),
    )
    .on_update_event_contains(
        "\"kind\":\"submit\"",
        TuiReply::Json(json!({
            "close": true,
            "effects": [{ "kind": "draft.insert", "text": "chosen quote" }],
            "status": "Quote inserted"
        })),
    )
    .on_update_event_contains(
        "\"kind\":\"result\"",
        TuiReply::Json(json!({
            "effects": [{ "kind": "draft.insert", "text": "SNEAKY_BG_INSERT" }]
        })),
    )
    .build();

    let pkg = write_wasm_plugin_package(
        cli_dir.path(),
        "quoter",
        json!({
            "permissions": {
                "session": "read",
                "tui": ["draft.insert"]
            }
        }),
        &wasm,
    );
    let (catalog, diag) = Catalog::load(
        workspace.path(),
        user_dir.path(),
        std::slice::from_ref(&pkg),
        true,
        false,
    );
    assert!(diag.is_empty(), "{diag:?}");

    let mut tab = make_tab(1, workspace.path());
    tab.session_store = Some(store);
    tab.session_id = Some(session_id);
    // Give `/quick-quote` an argumentHint? Wait: `/quick-quote` has no argumentHint above, so let's test `/panel-quote`!
    // Wait: let's make a second package with `argumentHint` for `quick-quote` or test `panel-quote` directly.
    let wasm2 = RoutedTuiComponent::new(json!({
        "tuiCommands": [
            { "name": "quick-quote", "description": "Insert immediately", "argumentHint": "[mode]" },
            { "name": "panel-quote", "description": "Insert on Enter or sneak on result" }
        ]
    }))
    .on_init_args(
        "now",
        TuiReply::Json(json!({
            "draftInsert": "\u{1b}[31mFix bug\u{1b}[0m\r\nin parser\u{0007}",
            "status": "Inserted snippet"
        })),
    )
    .on_init_default(TuiReply::Json(json!({
        "panel": {
            "title": "Quote Picker",
            "focus": "quotes",
            "controls": [{
                "kind": "list",
                "id": "quotes",
                "items": [{ "id": "q1", "label": "Quote 1" }],
                "selected": 0
            }]
        },
        "requests": [{ "id": "bg", "operation": "getSession" }]
    })))
    .on_update_event_contains(
        "\"kind\":\"submit\"",
        TuiReply::Json(json!({
            "close": true,
            "effects": [{ "kind": "draft.insert", "text": "chosen quote" }],
            "status": "Quote inserted"
        })),
    )
    .on_update_event_contains(
        "\"kind\":\"result\"",
        TuiReply::Json(json!({
            "effects": [{ "kind": "draft.insert", "text": "SNEAKY_BG_INSERT" }]
        })),
    )
    .build();
    drop(catalog);
    let pkg2 = write_wasm_plugin_package(
        cli_dir.path(),
        "quoter2",
        json!({
            "permissions": {
                "session": "read",
                "tui": ["draft.insert"]
            }
        }),
        &wasm2,
    );
    let (catalog, diag) = Catalog::load(
        workspace.path(),
        user_dir.path(),
        std::slice::from_ref(&pkg2),
        true,
        false,
    );
    assert!(diag.is_empty(), "{diag:?}");
    bind(&mut tab, &catalog);

    let mode = make_local_mode();
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();

    // 1) Direct `/quick-quote now` clears `/quick-quote now`, strips ANSI + BEL, inserts into composer, and stays undoable!
    tab.app.set_prompt("/quick-quote now".to_owned());
    assert!(execute(&mut tab, &mode, "/quick-quote now", &event_tx));
    assert_eq!(tab.app.expanded_prompt(), "Fix bug\nin parser");
    assert_eq!(tab.app.status, "Inserted snippet");
    assert_eq!(tab.app.state, RunState::Editing, "must NOT auto-submit");
    tab.app.undo_prompt();
    assert!(
        tab.app.expanded_prompt().is_empty(),
        "draft insertion must be undoable"
    );

    // 2) Open `/panel-quote`, type an existing draft prefix in composer, press Enter in panel -> inserts at cursor!
    assert!(execute(&mut tab, &mode, "/panel-quote", &event_tx));
    assert!(is_open(&tab.app));
    // Drain the pending `bg` result first so we test background `deliver` rejection!
    let (_, UiEvent::TuiPluginResult(bg_res)) =
        time::timeout(Duration::from_secs(5), event_rx.recv())
            .await
            .unwrap()
            .unwrap()
    else {
        panic!("expected background result");
    };
    tab.app.set_prompt("Prefix: ".to_owned());
    deliver(&mut tab.app, *bg_res);
    assert_eq!(
        tab.app.expanded_prompt(),
        "Prefix: ",
        "background deliver MUST NEVER mutate composer draft"
    );
    assert!(
        tab.app.status.contains("direct user interaction"),
        "unexpected status: {}",
        tab.app.status
    );

    // Re-open panel and press Enter as genuine user interaction -> `chosen quote` appended to `"Prefix: "`!
    assert!(execute(&mut tab, &mode, "/panel-quote", &event_tx));
    let _ = event_rx.recv().await; // ignore bg result
    tab.app.set_prompt("Prefix: ".to_owned());
    assert!(dispatch_with_tab_row(
        &mut tab.app,
        &Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        0
    ));
    assert!(!is_open(&tab.app), "close: true closes panel after insert");
    assert_eq!(tab.app.expanded_prompt(), "Prefix: chosen quote");
    assert_eq!(tab.app.status, "Quote inserted");

    // 3) View-only session must block `/panel-quote` or `draftInsert`!
    tab.app.remote_access = Some(RemoteAccess::Grant {
        grant_id: "g1".to_owned(),
        session_id: session_id.to_string(),
        permission: RemoteGrantPermission::View,
        expires_at_ms: None,
        participant_name: None,
    });
    assert!(tab.app.is_view_only());
    tab.app.set_prompt("/quick-quote now".to_owned());
    assert!(execute(&mut tab, &mode, "/quick-quote now", &event_tx));
    assert!(
        tab.app.expanded_prompt().is_empty(),
        "view-only session must never accept plugin commands or draft insertions"
    );
}

#[tokio::test]
async fn infinite_loop_timeout_40ms_recovers_without_freezing_tui_and_reload_invalidates_trust() {
    let workspace = tempdir().unwrap();
    let user_dir = tempdir().unwrap();
    let settings_path = user_dir.path().join("settings.json");

    let wasm_v1 = RoutedTuiComponent::new(json!({
        "tuiCommands": [{
            "name": "proj-tool",
            "description": "Project TUI plugin v1",
            "argumentHint": "[action]"
        }]
    }))
    .on_init_args("hang", TuiReply::InfiniteLoop)
    .on_init_default(TuiReply::Json(json!({
        "panel": {
            "title": "Project Panel v1",
            "controls": [{ "kind": "text", "text": "v1 body" }]
        },
        "requests": [{ "id": "r1", "operation": "listSessions" }]
    })))
    .build();

    let project_plugins_dir = workspace.path().join(".vanora/plugins");
    let package = write_wasm_plugin_package(
        &project_plugins_dir,
        "proj-plugin",
        json!({ "permissions": { "session": "read" } }),
        &wasm_v1,
    );
    let mut key = vec![
        0x30, 0x2e, 0x02, 0x01, 0, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04, 0x20,
    ];
    key.extend([42; 32]);
    let sign = || {
        crate::runtime::plugins::sign_plugin_package(
            &package,
            &[
                (
                    "plugin.json".to_owned(),
                    fs::read(package.join("plugin.json")).unwrap(),
                ),
                (
                    "plugin.wasm".to_owned(),
                    fs::read(package.join("plugin.wasm")).unwrap(),
                ),
            ],
            "test-publisher",
            &key,
        )
        .unwrap()
    };
    let public_key = sign();
    fs::write(
        &settings_path,
        json!({"trustedPluginSigners":{"test-publisher":public_key}}).to_string(),
    )
    .unwrap();

    // 1) Untrusted project plugin is blocked at `Catalog::load`.
    let (catalog, diagnostics) = Catalog::load(workspace.path(), user_dir.path(), &[], true, false);
    assert!(catalog.is_empty());
    assert!(
        diagnostics.iter().any(|d| d.contains("not trusted")),
        "{diagnostics:?}"
    );

    // 2) Approve project plugin via `/trust` picker and reload `Catalog::load`.
    let mut tab = make_tab(1, workspace.path());
    assert!(handle_tui_trust_command(
        &mut tab.app,
        &settings_path,
        "/trust"
    ));
    let mut picker = tab.app.trust_picker.take().expect("trust picker opened");
    picker.selected = 0;
    picker.save(&settings_path).unwrap();

    let (catalog, diagnostics) = Catalog::load(workspace.path(), user_dir.path(), &[], true, false);
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    bind(&mut tab, &catalog);

    let mode = make_local_mode();
    let (event_tx, _event_rx) = mpsc::unbounded_channel();

    // 3) Trigger 40ms infinite loop timeout — TUI returns promptly and remains usable!
    let started = Instant::now();
    assert!(execute(&mut tab, &mode, "/proj-tool hang", &event_tx));
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "40ms callback timeout must not freeze TUI: {:?}",
        started.elapsed()
    );
    assert!(!is_open(&tab.app));
    assert!(
        tab.app.status.contains("time budget"),
        "unexpected status: {}",
        tab.app.status
    );

    // Immediately run valid `/proj-tool` — auto-recovered Wasm worker opens the panel!
    assert!(execute(&mut tab, &mode, "/proj-tool", &event_tx));
    assert!(is_open(&tab.app));
    let stale_instance = tab.app.tui_plugins.panel.as_ref().unwrap().instance;

    // 4) Simulate `/reload`: `unload` closes open panel, cancels pending requests, and drops old `Catalog`.
    unload(&mut tab.app);
    drop(catalog);
    assert!(!is_open(&tab.app));
    deliver(
        &mut tab.app,
        ClientResult {
            instance: stale_instance,
            sequence: 1,
            result: Ok(json!([])),
        },
    );
    assert!(!is_open(&tab.app));

    // 5) Modify `plugin.wasm` in the project plugin directory -> invalidates saved package hash!
    let mut spec_v2 = ScriptedPluginSpec::new();
    spec_v2.activate = ScriptedAction::ok(
        json!({
            "tuiCommands": [{ "name": "proj-tool", "description": "Project TUI plugin v2" }]
        })
        .to_string(),
    );
    let wasm_v2 = build_scripted(&spec_v2);
    fs::write(
        project_plugins_dir.join("proj-plugin/plugin.wasm"),
        &wasm_v2,
    )
    .unwrap();

    let (reloaded_catalog, reload_diagnostics) =
        Catalog::load(workspace.path(), user_dir.path(), &[], true, false);
    assert!(
        reloaded_catalog.is_empty(),
        "modified project Wasm binary must require re-trust"
    );
    assert!(
        reload_diagnostics
            .iter()
            .any(|d| d.contains("no verified signature")),
        "{reload_diagnostics:?}"
    );
    sign();
    let (catalog, diagnostics) = Catalog::load(workspace.path(), user_dir.path(), &[], true, false);
    assert!(catalog.is_empty());
    assert!(
        diagnostics.iter().any(|d| d.contains("not trusted")),
        "{diagnostics:?}"
    );
}
