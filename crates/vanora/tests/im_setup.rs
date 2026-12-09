//! The setup wizard's backend against fake platform APIs and the echo adapter.
//!
//! The `vanora` app always builds the IM bridge, so these tests carry no
//! `vanora-im` feature gate.

use std::{collections::BTreeMap, net::Ipv4Addr, time::Duration};

use axum::{
    Json, Router,
    extract::Path,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::{get, post},
};
use serde_json::{Value, json};
use tokio::{net::TcpListener, time::timeout};
use vanora_im::setup::{self, Probe, ProbeEvent};

const WAIT: Duration = Duration::from_secs(20);
const TELEGRAM_TOKEN: &str = "123456789:AAHdqTcvCH1vGWJxfSeofSAs0K5PALDsaw";

async fn serve(routes: Router) -> String {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind a fake platform API");
    let address = listener.local_addr().expect("address");
    tokio::spawn(async move {
        let _ = axum::serve(listener, routes).await;
    });
    format!("http://{address}")
}

fn values(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

async fn telegram_api(Path(call): Path<String>) -> impl IntoResponse {
    let Some((token, method)) = call.split_once('/') else {
        return (StatusCode::NOT_FOUND, Json(json!({ "ok": false })));
    };
    if token != format!("bot{TELEGRAM_TOKEN}") {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "ok": false, "error_code": 401, "description": "Unauthorized" })),
        );
    }
    match method {
        "getMe" => (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "result": {
                    "id": 123456789,
                    "is_bot": true,
                    "first_name": "Vanora",
                    "username": "vanora_test_bot",
                    "can_read_all_group_messages": false
                }
            })),
        ),
        "getWebhookInfo" => (
            StatusCode::OK,
            Json(json!({ "ok": true, "result": { "url": "", "pending_update_count": 0 } })),
        ),
        _ => (StatusCode::NOT_FOUND, Json(json!({ "ok": false }))),
    }
}

#[tokio::test]
async fn telegram_credentials_are_checked_with_get_me() {
    let base = serve(Router::new().route("/{*call}", get(telegram_api))).await;
    let platform = setup::platform("telegram").expect("telegram");

    let verified = setup::verify(
        platform,
        &values(&[
            ("TELEGRAM_BOT_TOKEN", TELEGRAM_TOKEN),
            ("TELEGRAM_API_BASE", &base),
        ]),
    )
    .await
    .expect("a working token");
    assert_eq!(verified.identity, "@vanora_test_bot");
    assert_eq!(
        verified.telegram_username.as_deref(),
        Some("vanora_test_bot")
    );
    assert!(
        verified
            .notes
            .iter()
            .any(|note| note.contains("Privacy mode")),
        "{:?}",
        verified.notes
    );

    let wrong = "987654321:AAHdqTcvCH1vGWJxfSeofSAs0K5PALDsXX";
    let error = setup::verify(
        platform,
        &values(&[("TELEGRAM_BOT_TOKEN", wrong), ("TELEGRAM_API_BASE", &base)]),
    )
    .await
    .expect_err("a rejected token");
    assert!(error.contains("rejected the bot token"), "{error}");
    assert!(!error.contains(wrong), "{error}");
}

async fn discord_user(headers: HeaderMap) -> impl IntoResponse {
    if headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        != Some("Bot good.token.value")
    {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "message": "401: Unauthorized", "code": 0 })),
        );
    }
    (
        StatusCode::OK,
        Json(json!({ "id": "111222333", "username": "vanora", "bot": true })),
    )
}

async fn discord_application_without_intent() -> Json<Value> {
    Json(json!({ "id": "111222333", "flags": 0 }))
}

async fn discord_application_with_intent() -> Json<Value> {
    Json(json!({ "id": "111222333", "flags": 1 << 19 }))
}

#[tokio::test]
async fn discord_checks_the_message_content_intent() {
    let platform = setup::platform("discord").expect("discord");

    let without = serve(
        Router::new()
            .route("/users/@me", get(discord_user))
            .route("/applications/@me", get(discord_application_without_intent)),
    )
    .await;
    let error = setup::verify(
        platform,
        &values(&[
            ("DISCORD_BOT_TOKEN", "good.token.value"),
            ("DISCORD_API_BASE", &without),
        ]),
    )
    .await
    .expect_err("the intent is off");
    assert!(error.contains("Message Content Intent"), "{error}");

    let with = serve(
        Router::new()
            .route("/users/@me", get(discord_user))
            .route("/applications/@me", get(discord_application_with_intent)),
    )
    .await;
    let verified = setup::verify(
        platform,
        &values(&[
            ("DISCORD_BOT_TOKEN", "good.token.value"),
            ("DISCORD_API_BASE", &with),
        ]),
    )
    .await
    .expect("a working bot");
    assert_eq!(verified.identity, "vanora (Discord bot)");
    assert!(
        verified
            .discord_invite
            .as_deref()
            .is_some_and(|invite| invite.contains("client_id=111222333")),
        "{verified:?}"
    );

    let error = setup::verify(
        platform,
        &values(&[
            ("DISCORD_BOT_TOKEN", "bad.token.value"),
            ("DISCORD_API_BASE", &with),
        ]),
    )
    .await
    .expect_err("a rejected token");
    assert!(error.contains("Reset Token"), "{error}");
}

async fn feishu_token(Json(body): Json<Value>) -> Json<Value> {
    if body["app_secret"] == "right" {
        Json(json!({ "code": 0, "msg": "ok", "tenant_access_token": "t-123", "expire": 7200 }))
    } else {
        Json(json!({ "code": 10014, "msg": "app secret invalid" }))
    }
}

async fn feishu_bot_info() -> Json<Value> {
    Json(json!({
        "code": 0,
        "msg": "ok",
        "bot": { "app_name": "Vanora Helper", "open_id": "ou_bot" }
    }))
}

#[tokio::test]
async fn feishu_learns_the_bot_open_id() {
    let base = serve(
        Router::new()
            .route(
                "/open-apis/auth/v3/tenant_access_token/internal",
                post(feishu_token),
            )
            .route("/open-apis/bot/v3/info", get(feishu_bot_info)),
    )
    .await;
    let platform = setup::platform("feishu").expect("feishu");
    let mut entered = values(&[
        ("FEISHU_APP_ID", "cli_test"),
        ("FEISHU_APP_SECRET", "right"),
        ("FEISHU_VERIFICATION_TOKEN", "verify"),
        ("FEISHU_API_BASE", &base),
    ]);
    let verified = setup::verify(platform, &entered)
        .await
        .expect("working app");
    assert_eq!(verified.identity, "Vanora Helper");
    assert_eq!(
        verified
            .learned
            .get("FEISHU_BOT_OPEN_ID")
            .map(String::as_str),
        Some("ou_bot")
    );

    entered.insert("FEISHU_APP_SECRET".into(), "wrong".into());
    let error = setup::verify(platform, &entered)
        .await
        .expect_err("a rejected secret");
    assert!(error.contains("app secret invalid (code 10014)"), "{error}");
}

#[tokio::test]
async fn an_unreachable_platform_explains_itself() {
    // Nothing listens on the discard port of loopback.
    let error = setup::verify(
        setup::platform("telegram").expect("telegram"),
        &values(&[
            ("TELEGRAM_BOT_TOKEN", TELEGRAM_TOKEN),
            ("TELEGRAM_API_BASE", "http://127.0.0.1:9"),
        ]),
    )
    .await
    .expect_err("no server");
    assert!(error.contains("Could not reach Telegram"), "{error}");
    assert!(!error.contains(TELEGRAM_TOKEN), "{error}");
}

#[tokio::test]
async fn a_probe_pairs_through_the_echo_adapter_and_confirms_in_the_chat() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let log = directory.path().join("actions.jsonl");
    let code = setup::pairing_code();
    let mut probe = Probe::spawn(
        env!("CARGO_BIN_EXE_vanora-channel-echo").into(),
        Vec::new(),
        BTreeMap::from([
            ("ECHO_GREETING".to_owned(), format!("/start {code}")),
            ("ECHO_LOG".to_owned(), log.display().to_string()),
        ]),
    );

    let ready = timeout(WAIT, probe.next()).await.expect("ready in time");
    assert_eq!(
        ready,
        Some(ProbeEvent::Ready {
            instance: "echo".into(),
            account: None
        })
    );
    let message = loop {
        match timeout(WAIT, probe.next())
            .await
            .expect("a message in time")
        {
            Some(ProbeEvent::Message(message)) => break message,
            Some(ProbeEvent::Log(_)) => continue,
            other => panic!("unexpected probe event {other:?}"),
        }
    };
    assert!(setup::message_has_code(&message.text, &code));
    assert_eq!(
        setup::owner_entry("echo", &message.sender.id),
        "echo:echo-user"
    );

    probe.post(message.chat.clone(), "paired");
    let delivered = timeout(WAIT, async {
        loop {
            if let Ok(text) = std::fs::read_to_string(&log)
                && text.contains("\"paired\"")
            {
                return text;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the confirmation reaches the adapter");
    assert!(delivered.contains("\"type\":\"post\""), "{delivered}");
    // Polling stops immediately once the confirmation message is delivered.
    let stopped = timeout(WAIT, async {
        loop {
            match probe.next().await {
                Some(ProbeEvent::Stopped(error)) => return error,
                Some(_) => continue,
                None => return None,
            }
        }
    })
    .await
    .expect("probe stops immediately after pairing confirmation");
    assert_eq!(stopped, None);
}

#[cfg(unix)]
#[tokio::test]
async fn a_probe_rejects_group_messages_and_substring_stuffing_and_stops_on_match() {
    use vanora_im::channel::{
        AdapterRecord, Capabilities, ChatKind, ChatRef, Hello, MessageEvent, PROTOCOL_VERSION,
        Sender,
    };

    let code = setup::pairing_code();
    let hello = serde_json::to_string(&AdapterRecord::Hello(Hello {
        protocol: PROTOCOL_VERSION,
        channel: "fake".into(),
        instance: "fake".into(),
        account: None,
        capabilities: Capabilities::minimal(1024),
    }))
    .expect("hello");
    let make_msg = |event_id: &str, kind: ChatKind, sender: &str, text: String| {
        serde_json::to_string(&AdapterRecord::Message(Box::new(MessageEvent {
            event_id: event_id.into(),
            chat: ChatRef {
                id: "chat-1".into(),
                thread_id: None,
                kind,
                title: None,
            },
            sender: Sender {
                id: sender.into(),
                name: None,
                is_bot: false,
                dm_chat: None,
            },
            message_id: None,
            text,
            attachments: Vec::new(),
            reply_to: None,
            mention: false,
            timestamp_ms: 0,
            chat_capabilities: None,
        })))
        .expect("message")
    };
    let group_msg = make_msg("e1", ChatKind::Group, "attacker", code.clone());
    let stuffed_dm = make_msg(
        "e2",
        ChatKind::Dm,
        "attacker",
        format!("prefix {code} suffix"),
    );
    let valid_dm = make_msg("e3", ChatKind::Dm, "owner", code.clone());
    let script = format!(
        "printf '%s\\n' '{hello}'; read line; \
         printf '%s\\n' '{group_msg}'; \
         printf '%s\\n' '{stuffed_dm}'; \
         sleep 2.2; \
         printf '%s\\n' '{valid_dm}'; \
         sleep 10"
    );
    let mut probe = Probe::spawn_for_pairing(
        "sh".into(),
        vec!["-c".into(), script.into()],
        BTreeMap::new(),
        code.clone(),
    );
    let mut matched = None;
    let mut saw_group_log = false;
    let mut stopped = false;
    timeout(WAIT, async {
        while let Some(event) = probe.next().await {
            match event {
                ProbeEvent::Message(msg) => {
                    assert!(
                        matched.is_none(),
                        "probe must forward only the matched owner"
                    );
                    matched = Some(msg);
                }
                ProbeEvent::Log(line) if line.contains("non-direct") => {
                    saw_group_log = true;
                }
                ProbeEvent::Stopped(error) => {
                    assert_eq!(error, None);
                    stopped = true;
                    break;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("probe finishes after match");
    assert!(saw_group_log, "group chat message must be rejected");
    assert!(stopped, "probe must stop polling immediately after match");
    let msg = matched.expect("owner message matched");
    assert_eq!(msg.sender.id, "owner");
    assert_eq!(msg.event_id, "e3");
}

#[tokio::test]
async fn a_probe_reports_a_program_that_is_not_an_adapter() {
    // This test binary lists its tests instead of writing a hello record.
    let mut probe = Probe::spawn(
        std::env::current_exe().expect("test executable").into(),
        vec!["--list".into()],
        BTreeMap::new(),
    );
    let stopped = timeout(WAIT, async {
        loop {
            match probe.next().await {
                Some(ProbeEvent::Stopped(error)) => return error,
                Some(_) => continue,
                None => return None,
            }
        }
    })
    .await
    .expect("the probe stops in time");
    let error = stopped.expect("an error");
    assert!(
        error.contains("before") || error.contains("hello") || error.contains("decode"),
        "{error}"
    );
}
