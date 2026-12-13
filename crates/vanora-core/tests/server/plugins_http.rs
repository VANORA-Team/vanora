use crate::common::test_config;

use std::{fs, net::Ipv4Addr, path::Path, time::Duration};

use reqwest::{Client, StatusCode};
use serde_json::{Value, json};
use tokio::{net::TcpListener, sync::oneshot, task::JoinHandle, time::timeout};
use vanora_core::runtime::{
    RunConfig, SessionStore, ThinkingSelection, plugins::WebhookResponse,
    workspace_resources::WorkspaceResourceOptions,
};
use vanora_core::server::{DurableManager, SessionManager, serve};
use vanora_core::wasm_host::{ScriptedAction, ScriptedPluginSpec, build_json_scripted_component};

const OWNER_TOKEN: &str = "loopback-only-vanora-plugins-http-owner-token";
const WEBHOOK_SECRET: &str = "webhook-hmac-shared-secret-value-1234";
const PLUGIN_ID: &str = "webhook-demo-srv";
const MODEL: &str = "chat-latest";
const WAIT: Duration = Duration::from_secs(15);

fn write_webhook_wasm_plugin(plugins_root: &Path, id: &str, version: &str) {
    let dir = plugins_root.join(id);
    fs::create_dir_all(&dir).expect("create plugin dir");

    let manifest = json!({
        "apiVersion": 2,
        "id": id,
        "name": id,
        "version": version,
        "description": "Webhook test Wasm plugin",
        "runtime": {
            "kind": "wasm",
            "entry": "plugin.wasm"
        },
        "provides": ["webhook"],
        "permissions": {
            "fs": false,
            "exec": false,
            "session": "none",
            "tools": [],
            "seams": ["webhook"]
        }
    });
    fs::write(
        dir.join("plugin.json"),
        serde_json::to_string_pretty(&manifest).expect("serialize manifest"),
    )
    .expect("write plugin.json");

    let response = WebhookResponse {
        status: 200,
        headers: vec![
            ("content-type".to_owned(), "application/json".to_owned()),
            ("x-plugin-handled".to_owned(), id.to_owned()),
        ],
        body: br#"{"ok":true,"source":"wasm-webhook"}"#.to_vec(),
    };
    let response_json = serde_json::to_string(&response).expect("serialize webhook response");

    let spec = ScriptedPluginSpec {
        activate: ScriptedAction::ok(
            json!({
                "tools": [],
                "commands": [],
                "events": [],
                "seams": ["webhook"],
                "tuiPanels": []
            })
            .to_string(),
        ),
        default_service: Some(ScriptedAction::ok(response_json.clone())),
        default_seam: Some(ScriptedAction::ok(response_json)),
        ..Default::default()
    };

    let wasm_bytes = build_json_scripted_component(&spec).expect("compile scripted Wasm component");
    fs::write(dir.join("plugin.wasm"), wasm_bytes).expect("write plugin.wasm");
}

struct PluginTestServer {
    url: String,
    shutdown: oneshot::Sender<()>,
    task: JoinHandle<()>,
}

impl PluginTestServer {
    async fn start(directory: &Path, user_config_dir: &Path, mut config: RunConfig) -> Self {
        config.agent_user_dir = user_config_dir.join("agents");
        let directory = directory.to_path_buf();
        let user_config_dir = user_config_dir.to_path_buf();
        let (ready, address) = oneshot::channel();
        let (shutdown, stopping) = oneshot::channel();

        let task = tokio::task::spawn_blocking(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build server runtime")
                .block_on(async move {
                    let sessions = SessionManager::new(SessionStore::project(&directory), config)
                        .with_workspace_resource_options(WorkspaceResourceOptions::new(
                            user_config_dir,
                        ));
                    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
                        .await
                        .expect("bind server");
                    let url = format!("http://{}", listener.local_addr().expect("local address"));
                    let durable = DurableManager::open(directory.join("durable.sqlite"))
                        .expect("open Durable database");
                    ready.send(url).expect("report server address");
                    tokio::select! {
                        result = serve(
                            listener,
                            sessions.clone(),
                            durable,
                            OWNER_TOKEN.to_owned(),
                            directory.join("grants.sqlite"),
                        ) => panic!("test server stopped early: {result:?}"),
                        _ = stopping => {},
                    }
                    sessions.shutdown_workers().await.expect("stop workers");
                });
        });

        let url = timeout(WAIT, address)
            .await
            .expect("server startup timeout")
            .expect("server address");
        Self {
            url,
            shutdown,
            task,
        }
    }

    async fn stop(self) {
        let _ = self.shutdown.send(());
        timeout(WAIT, self.task)
            .await
            .expect("server shutdown timeout")
            .expect("join server runtime");
    }
}

#[tokio::test]
async fn live_plugin_routes_and_webhook_secret_auth_end_to_end() {
    // Dedicated env var scoped to `webhook-demo-srv` so sibling tests are unaffected.
    unsafe {
        std::env::set_var(
            "VANORA_PLUGIN_WEBHOOK_SECRET_WEBHOOK_DEMO_SRV",
            WEBHOOK_SECRET,
        );
    }

    let temp = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("tempdir");
    let workspace = temp.path().join("workspace");
    let user_dir = temp.path().join("user");
    fs::create_dir_all(&workspace).expect("create workspace");
    fs::create_dir_all(user_dir.join("plugins")).expect("create user plugins dir");

    write_webhook_wasm_plugin(&user_dir.join("plugins"), PLUGIN_ID, "0.1.0");

    let config = test_config(&workspace, MODEL, ThinkingSelection::Unspecified);
    let server = PluginTestServer::start(&workspace, &user_dir, config).await;
    let http = Client::new();

    // 1. Owner-protected endpoints reject missing or invalid bearer tokens.
    let unauth = http
        .get(format!("{}/v2/plugins", server.url))
        .send()
        .await
        .expect("unauth GET /v2/plugins");
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    let wrong_owner = http
        .post(format!("{}/v2/plugins/reload", server.url))
        .bearer_auth("wrong-token")
        .send()
        .await
        .expect("wrong token POST /v2/plugins/reload");
    assert_eq!(wrong_owner.status(), StatusCode::UNAUTHORIZED);

    // 2. Initial `GET /v2/plugins` starts empty, then `POST /v2/plugins/reload` loads the Wasm unit.
    let initial: Value = http
        .get(format!("{}/v2/plugins", server.url))
        .bearer_auth(OWNER_TOKEN)
        .send()
        .await
        .expect("GET /v2/plugins")
        .error_for_status()
        .expect("200 OK")
        .json()
        .await
        .expect("JSON");
    assert_eq!(initial["plugins"], json!([]));

    let reloaded: Value = http
        .post(format!("{}/v2/plugins/reload", server.url))
        .bearer_auth(OWNER_TOKEN)
        .send()
        .await
        .expect("POST /v2/plugins/reload")
        .error_for_status()
        .expect("200 OK")
        .json()
        .await
        .expect("reload JSON");
    assert_eq!(reloaded["errors"], json!([]));
    let plugins = reloaded["plugins"].as_array().expect("plugins array");
    assert_eq!(plugins.len(), 1);
    assert_eq!(plugins[0]["id"], PLUGIN_ID);
    assert_eq!(plugins[0]["version"], "0.1.0");
    assert_eq!(plugins[0]["runtimeKind"], "wasm");
    assert_eq!(plugins[0]["enabled"], true);

    // 3. Webhook rejects missing or wrong secret with 401 Unauthorized.
    let bad_secret_resp = http
        .post(format!(
            "{}/v2/plugins/{PLUGIN_ID}/webhook/events/push",
            server.url
        ))
        .header("X-Vanora-Plugin-Secret", "wrong-secret")
        .body(r#"{"ref":"refs/heads/main"}"#)
        .send()
        .await
        .expect("webhook with wrong secret");
    assert_eq!(bad_secret_resp.status(), StatusCode::UNAUTHORIZED);

    let missing_secret_resp = http
        .post(format!("{}/v2/plugins/{PLUGIN_ID}/webhook", server.url))
        .body(r#"{}"#)
        .send()
        .await
        .expect("webhook without secret");
    assert_eq!(missing_secret_resp.status(), StatusCode::UNAUTHORIZED);

    // 4. Valid `X-Vanora-Plugin-Secret` header dispatches to Wasm plugin and returns 200.
    let valid_hook = http
        .post(format!(
            "{}/v2/plugins/{PLUGIN_ID}/webhook/events/push?delivery=1",
            server.url
        ))
        .header("X-Vanora-Plugin-Secret", WEBHOOK_SECRET)
        .header("content-type", "application/json")
        .body(r#"{"ref":"refs/heads/main"}"#)
        .send()
        .await
        .expect("webhook with valid header secret");
    assert_eq!(valid_hook.status(), StatusCode::OK);
    assert_eq!(
        valid_hook
            .headers()
            .get("x-plugin-handled")
            .and_then(|v| v.to_str().ok()),
        Some(PLUGIN_ID)
    );
    let hook_json: Value = valid_hook.json().await.expect("webhook JSON body");
    assert_eq!(hook_json["ok"], true);

    // 5. Valid `Authorization: Bearer <webhook_secret>` and owner token also succeed on root webhook.
    let bearer_hook = http
        .post(format!("{}/v2/plugins/{PLUGIN_ID}/webhook", server.url))
        .bearer_auth(WEBHOOK_SECRET)
        .body(r#"{}"#)
        .send()
        .await
        .expect("webhook with bearer secret");
    assert_eq!(bearer_hook.status(), StatusCode::OK);

    // 6.Oversized webhook payload (> 1 MiB) is rejected with 413 Payload Too Large.
    let oversized = vec![b'x'; 1024 * 1024 + 64];
    let too_large = http
        .post(format!("{}/v2/plugins/{PLUGIN_ID}/webhook/big", server.url))
        .header("X-Vanora-Plugin-Secret", WEBHOOK_SECRET)
        .body(oversized)
        .send()
        .await
        .expect("oversized webhook");
    assert_eq!(too_large.status(), StatusCode::PAYLOAD_TOO_LARGE);

    // 7. Disable plugin via `/v2/plugins/{id}/disable`, verify summary + webhook disabled, then re-enable.
    let disabled: Value = http
        .post(format!("{}/v2/plugins/{PLUGIN_ID}/disable", server.url))
        .bearer_auth(OWNER_TOKEN)
        .send()
        .await
        .expect("disable plugin")
        .error_for_status()
        .expect("disable 200")
        .json()
        .await
        .expect("disable JSON");
    assert_eq!(disabled["enabled"], false);
    assert_eq!(disabled["plugin"]["enabled"], false);

    let disabled_hook = http
        .post(format!("{}/v2/plugins/{PLUGIN_ID}/webhook", server.url))
        .header("X-Vanora-Plugin-Secret", WEBHOOK_SECRET)
        .body(r#"{}"#)
        .send()
        .await
        .expect("webhook while disabled");
    assert!(!disabled_hook.status().is_success());

    let enabled: Value = http
        .post(format!("{}/v2/plugins/{PLUGIN_ID}/enable", server.url))
        .bearer_auth(OWNER_TOKEN)
        .send()
        .await
        .expect("enable plugin")
        .error_for_status()
        .expect("enable 200")
        .json()
        .await
        .expect("enable JSON");
    assert_eq!(enabled["enabled"], true);
    assert_eq!(enabled["plugin"]["enabled"], true);

    let reenabled_hook = http
        .post(format!("{}/v2/plugins/{PLUGIN_ID}/webhook", server.url))
        .header("X-Vanora-Plugin-Secret", WEBHOOK_SECRET)
        .body(r#"{}"#)
        .send()
        .await
        .expect("webhook after re-enable");
    assert_eq!(reenabled_hook.status(), StatusCode::OK);

    server.stop().await;
}
