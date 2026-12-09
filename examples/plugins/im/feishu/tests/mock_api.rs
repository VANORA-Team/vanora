//! Adapter behavior against a local stand-in for the Feishu REST API.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use axum::{
    Router,
    body::{Bytes, to_bytes},
    extract::State,
    http::{Method, Request, StatusCode, header},
    response::{IntoResponse, Response},
    routing::any,
};
use serde_json::{Value, json};
use tokio::{net::TcpListener, task::JoinHandle};
use vanora_channel_feishu::{
    FeishuAdapter, FeishuApi, FeishuConfig,
    event::{ImageDownload, NormalizedMessage},
};
use vanora_plugin_sdk::channel::{
    ActionEvent, AdapterRecord, AttachmentKind, BridgeRecord, Button, ButtonStyle, ChatKind,
    ChatRef, Document, EditAction, NoticeLevel, OutboundAttachment, PostAction, Sender, error_code,
    protocol::{ActionOptions, AnswerAction},
};

/// One request the mock Feishu API received.
#[derive(Clone, Debug)]
struct Recorded {
    method: String,
    path: String,
    query: String,
    authorization: Option<String>,
    body: Value,
    raw: Vec<u8>,
}

/// How the mock Feishu API misbehaves.
#[derive(Clone, Copy, Debug, Default)]
struct Behavior {
    /// Image uploads fail with a permanent Feishu error.
    reject_uploads: bool,
    /// Message sends hit the rate limit.
    rate_limit_sends: bool,
    /// Resource downloads answer 404.
    missing_resources: bool,
}

struct MockState {
    requests: Mutex<Vec<Recorded>>,
    behavior: Behavior,
}

/// A Feishu API stand-in that records what the adapter sends.
struct MockFeishu {
    base: String,
    state: Arc<MockState>,
    server: JoinHandle<()>,
}

impl MockFeishu {
    async fn start() -> Self {
        Self::start_with(Behavior::default()).await
    }

    async fn start_with(behavior: Behavior) -> Self {
        let state = Arc::new(MockState {
            requests: Mutex::new(Vec::new()),
            behavior,
        });
        let app = Router::new()
            .fallback(any(record))
            .with_state(Arc::clone(&state));
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
        let address = listener.local_addr().expect("address");
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve");
        });
        Self {
            base: format!("http://{address}"),
            state,
            server,
        }
    }

    fn config(&self) -> FeishuConfig {
        FeishuConfig {
            app_id: "cli_1".into(),
            app_secret: "secret".into(),
            verification_token: None,
            encrypt_key: None,
            listen: "127.0.0.1:0".parse().expect("address"),
            api_base: self.base.clone(),
            instance: "feishu".into(),
            bot_open_id: None,
        }
    }

    fn requests(&self) -> Vec<Recorded> {
        self.state.requests.lock().expect("requests").clone()
    }

    fn requests_matching(&self, method: &str, suffix: &str) -> Vec<Recorded> {
        self.requests()
            .into_iter()
            .filter(|request| request.method == method && request.path.ends_with(suffix))
            .collect()
    }
}

impl Drop for MockFeishu {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn record(
    State(state): State<Arc<MockState>>,
    request: Request<axum::body::Body>,
) -> Response {
    let method = request.method().clone();
    let uri = request.uri().clone();
    let authorization = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let raw = to_bytes(request.into_body(), 1 << 20)
        .await
        .expect("body")
        .to_vec();
    let path = uri.path().to_owned();
    state.requests.lock().expect("requests").push(Recorded {
        method: method.to_string(),
        query: uri.query().unwrap_or_default().to_owned(),
        path: path.clone(),
        authorization,
        body: serde_json::from_slice(&raw).unwrap_or(Value::Null),
        raw,
    });
    let behavior = state.behavior;

    if method == Method::GET && path.contains("/resources/") {
        if behavior.missing_resources {
            return (StatusCode::NOT_FOUND, "no such resource").into_response();
        }
        return (StatusCode::OK, Bytes::from_static(b"PNGDATA")).into_response();
    }
    if path.ends_with("/auth/v3/tenant_access_token/internal") {
        return axum::Json(json!({
            "code": 0,
            "msg": "ok",
            "tenant_access_token": "t-cached",
            "expire": 7200
        }))
        .into_response();
    }
    if path.ends_with("/bot/v3/info") {
        return axum::Json(json!({
            "code": 0,
            "msg": "ok",
            "bot": { "activate_status": 2, "app_name": "Vanora", "open_id": "ou_bot_self" }
        }))
        .into_response();
    }
    if path.ends_with("/im/v1/images") {
        if behavior.reject_uploads {
            return (
                StatusCode::BAD_REQUEST,
                axum::Json(json!({ "code": 234011, "msg": "image format not supported" })),
            )
                .into_response();
        }
        return axum::Json(json!({ "code": 0, "data": { "image_key": "img_uploaded" } }))
            .into_response();
    }
    if method == Method::PATCH {
        return axum::Json(json!({ "code": 0, "data": {} })).into_response();
    }
    if behavior.rate_limit_sends {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [("x-ogw-ratelimit-reset", "3")],
            axum::Json(json!({ "code": 99991400, "msg": "request trigger frequency limit" })),
        )
            .into_response();
    }
    axum::Json(json!({ "code": 0, "data": { "message_id": "om_sent" } })).into_response()
}

fn chat() -> ChatRef {
    ChatRef {
        id: "oc_chat".into(),
        thread_id: None,
        kind: ChatKind::Group,
        title: None,
    }
}

fn document(markdown: &str, buttons: Vec<Vec<Button>>) -> Document {
    Document {
        markdown: markdown.into(),
        buttons,
        attachments: Vec::new(),
    }
}

fn post(id: &str, document: Document) -> BridgeRecord {
    BridgeRecord::Post(Box::new(PostAction {
        id: id.into(),
        chat: chat(),
        document,
        reply_to: None,
        options: ActionOptions::default(),
    }))
}

fn image_attachment(path: &Path) -> OutboundAttachment {
    OutboundAttachment {
        kind: AttachmentKind::Image,
        path: path.to_path_buf(),
        name: "shot.png".into(),
        mime: Some("image/png".into()),
    }
}

fn adapter(mock: &MockFeishu, spool: &Path) -> FeishuAdapter {
    FeishuAdapter::new(
        FeishuApi::new(&mock.config()).expect("api"),
        spool.to_path_buf(),
    )
}

fn spool_dir(name: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("vanora-feishu-test-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("spool");
    dir
}

fn card_of(request: &Recorded) -> Value {
    serde_json::from_str(request.body["content"].as_str().expect("content")).expect("card JSON")
}

fn inbound_image(message_id: &str, file_key: &str) -> NormalizedMessage {
    NormalizedMessage {
        event: vanora_plugin_sdk::channel::MessageEvent {
            event_id: "ev_1".into(),
            chat: chat(),
            sender: Sender {
                id: "ou_sender".into(),
                name: None,
                is_bot: false,
                dm_chat: None,
            },
            message_id: Some(message_id.into()),
            text: String::new(),
            attachments: vec![vanora_plugin_sdk::channel::Attachment {
                kind: AttachmentKind::Image,
                name: format!("{message_id}-{file_key}"),
                mime: None,
                size: 0,
                path: None,
                data: None,
            }],
            reply_to: None,
            mention: false,
            timestamp_ms: 1,
            chat_capabilities: None,
        },
        downloads: vec![ImageDownload {
            attachment: 0,
            message_id: message_id.into(),
            file_key: file_key.into(),
        }],
    }
}

#[tokio::test]
async fn text_documents_are_sent_as_editable_cards() {
    let mock = MockFeishu::start().await;
    let adapter = adapter(&mock, &spool_dir("text"));
    let reply = adapter
        .handle(post("a1", document("hello **world**", Vec::new())))
        .await
        .expect("reply");
    assert!(reply.ok);
    assert_eq!(reply.message_id.as_deref(), Some("om_sent"));

    let tokens = mock.requests_matching("POST", "/auth/v3/tenant_access_token/internal");
    assert_eq!(tokens.len(), 1);
    assert_eq!(tokens[0].body["app_id"], json!("cli_1"));
    assert_eq!(tokens[0].body["app_secret"], json!("secret"));

    let messages = mock.requests_matching("POST", "/im/v1/messages");
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].query, "receive_id_type=chat_id");
    assert_eq!(
        messages[0].authorization.as_deref(),
        Some("Bearer t-cached")
    );
    assert_eq!(messages[0].body["receive_id"], json!("oc_chat"));
    assert_eq!(messages[0].body["msg_type"], json!("interactive"));
    let card = card_of(&messages[0]);
    assert_eq!(card["config"]["update_multi"], json!(true));
    assert_eq!(
        card["elements"],
        json!([{ "tag": "markdown", "content": "hello **world**" }])
    );
    let uuid = messages[0].body["uuid"].as_str().expect("uuid");
    assert!(!uuid.is_empty() && uuid.len() <= 50);
}

#[tokio::test]
async fn a_retried_post_reuses_its_dedup_key() {
    let mock = MockFeishu::start().await;
    let adapter = adapter(&mock, &spool_dir("dedup"));
    for id in ["a1", "a1", "a2"] {
        adapter
            .handle(post(id, document("hi", Vec::new())))
            .await
            .expect("reply");
    }
    let uuids = mock
        .requests_matching("POST", "/im/v1/messages")
        .iter()
        .map(|request| request.body["uuid"].as_str().expect("uuid").to_owned())
        .collect::<Vec<_>>();
    assert_eq!(uuids.len(), 3);
    assert_eq!(uuids[0], uuids[1]);
    assert_ne!(uuids[0], uuids[2]);
}

#[tokio::test]
async fn the_tenant_token_is_reused_across_actions() {
    let mock = MockFeishu::start().await;
    let adapter = adapter(&mock, &spool_dir("token"));
    for id in ["a1", "a2"] {
        adapter
            .handle(post(id, document("hi", Vec::new())))
            .await
            .expect("reply");
    }
    assert_eq!(
        mock.requests_matching("POST", "/auth/v3/tenant_access_token/internal")
            .len(),
        1
    );
    assert_eq!(mock.requests_matching("POST", "/im/v1/messages").len(), 2);
}

#[tokio::test]
async fn documents_with_buttons_are_sent_as_interactive_cards() {
    let mock = MockFeishu::start().await;
    let adapter = adapter(&mock, &spool_dir("card"));
    adapter
        .handle(post(
            "a1",
            document(
                "deploy?",
                vec![vec![Button {
                    text: "Ship".into(),
                    value: "token-ship".into(),
                    style: ButtonStyle::Primary,
                }]],
            ),
        ))
        .await
        .expect("reply");

    let message = &mock.requests_matching("POST", "/im/v1/messages")[0];
    assert_eq!(message.body["msg_type"], json!("interactive"));
    let card = card_of(message);
    assert_eq!(card["config"]["update_multi"], json!(true));
    assert_eq!(
        card["elements"][0],
        json!({ "tag": "markdown", "content": "deploy?" })
    );
    assert_eq!(
        card["elements"][1]["actions"][0]["value"],
        json!({ "value": "token-ship" })
    );
}

#[tokio::test]
async fn thread_messages_reply_to_their_root() {
    let mock = MockFeishu::start().await;
    let adapter = adapter(&mock, &spool_dir("thread"));
    let mut chat = chat();
    chat.thread_id = Some("om_root".into());
    adapter
        .handle(BridgeRecord::Post(Box::new(PostAction {
            id: "a1".into(),
            chat,
            document: document("in a thread", Vec::new()),
            reply_to: None,
            options: ActionOptions::default(),
        })))
        .await
        .expect("reply");

    let replies = mock.requests_matching("POST", "/im/v1/messages/om_root/reply");
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0].body["reply_in_thread"], json!(true));
    assert_eq!(replies[0].body["msg_type"], json!("interactive"));
    assert!(replies[0].body["uuid"].is_string());
    assert_eq!(
        card_of(&replies[0])["elements"][0]["content"],
        json!("in a thread")
    );
}

#[tokio::test]
async fn a_streamed_answer_is_posted_then_edited_in_place() {
    let mock = MockFeishu::start().await;
    let adapter = adapter(&mock, &spool_dir("stream"));
    let posted = adapter
        .handle(post("a1", document("Thinking", Vec::new())))
        .await
        .expect("reply");
    let message_id = posted.message_id.expect("message id");
    for (index, text) in ["Thinking about it", "Done."].iter().enumerate() {
        let reply = adapter
            .handle(BridgeRecord::Edit(Box::new(EditAction {
                id: format!("e{index}"),
                chat: chat(),
                message_id: message_id.clone(),
                document: document(text, Vec::new()),
                options: ActionOptions::default(),
            })))
            .await
            .expect("reply");
        assert!(reply.ok, "{reply:?}");
    }
    let patches = mock.requests_matching("PATCH", &format!("/im/v1/messages/{message_id}"));
    assert_eq!(patches.len(), 2);
    assert_eq!(
        card_of(&patches[1])["elements"][0]["content"],
        json!("Done.")
    );
}

#[tokio::test]
async fn edits_patch_the_card_content() {
    let mock = MockFeishu::start().await;
    let adapter = adapter(&mock, &spool_dir("edit"));
    let reply = adapter
        .handle(BridgeRecord::Edit(Box::new(EditAction {
            id: "a1".into(),
            chat: chat(),
            message_id: "om_card".into(),
            document: document(
                "deployed <at id=all></at>",
                vec![vec![Button {
                    text: "Rollback".into(),
                    value: "token-rollback".into(),
                    style: ButtonStyle::Danger,
                }]],
            ),
            options: ActionOptions::default(),
        })))
        .await
        .expect("reply");
    assert!(reply.ok);
    assert_eq!(reply.message_id.as_deref(), Some("om_card"));

    let patches = mock.requests_matching("PATCH", "/im/v1/messages/om_card");
    assert_eq!(patches.len(), 1);
    assert_eq!(patches[0].authorization.as_deref(), Some("Bearer t-cached"));
    let card = card_of(&patches[0]);
    assert_eq!(card["config"]["update_multi"], json!(true));
    assert_eq!(
        card["elements"][0]["content"],
        json!("deployed &#60;at id=all></at>")
    );
}

#[tokio::test]
async fn message_ids_are_percent_encoded_in_paths() {
    let mock = MockFeishu::start().await;
    let adapter = adapter(&mock, &spool_dir("encode"));
    adapter
        .handle(BridgeRecord::Edit(Box::new(EditAction {
            id: "a1".into(),
            chat: chat(),
            message_id: "om_1/../../auth".into(),
            document: document("x", Vec::new()),
            options: ActionOptions::default(),
        })))
        .await
        .expect("reply");
    let patches = mock.requests_matching("PATCH", "");
    assert_eq!(patches.len(), 1);
    assert_eq!(
        patches[0].path,
        "/open-apis/im/v1/messages/om_1%2F..%2F..%2Fauth"
    );

    let api = FeishuApi::new(&mock.config()).expect("api");
    api.download_image("om 2", "img/k?x", 1024)
        .await
        .expect("download");
    let downloads = mock.requests_matching("GET", "");
    assert_eq!(
        downloads[0].path,
        "/open-apis/im/v1/messages/om%202/resources/img%2Fk%3Fx"
    );
    assert_eq!(downloads[0].query, "type=image");

    let reply = adapter
        .handle(BridgeRecord::Edit(Box::new(EditAction {
            id: "a2".into(),
            chat: chat(),
            message_id: "..".into(),
            document: document("x", Vec::new()),
            options: ActionOptions::default(),
        })))
        .await
        .expect("reply");
    let error = reply.error.expect("error");
    assert_eq!(error.code, error_code::INVALID_REQUEST);
    assert!(error.permanent);
}

#[tokio::test]
async fn answers_append_a_note_to_the_card_they_belong_to() {
    let mock = MockFeishu::start().await;
    let adapter = adapter(&mock, &spool_dir("answer"));
    let chat = chat();
    adapter
        .handle(post(
            "a1",
            document(
                "deploy?",
                vec![vec![Button {
                    text: "Ship".into(),
                    value: "token-ship".into(),
                    style: ButtonStyle::Primary,
                }]],
            ),
        ))
        .await
        .expect("reply");
    adapter.emit_action(ActionEvent {
        event_id: "ev_card".into(),
        action_id: "token-ship".into(),
        chat,
        sender: Sender {
            id: "ou_clicker".into(),
            name: None,
            is_bot: false,
            dm_chat: None,
        },
        message_id: Some("om_sent".into()),
        value: "token-ship".into(),
        timestamp_ms: 1,
    });

    let reply = adapter
        .handle(BridgeRecord::AnswerAction(AnswerAction {
            id: "a2".into(),
            action_id: "token-ship".into(),
            text: Some("shipping now".into()),
            alert: false,
        }))
        .await
        .expect("reply");
    assert!(reply.ok);
    assert_eq!(reply.message_id.as_deref(), Some("om_sent"));

    let patches = mock.requests_matching("PATCH", "/im/v1/messages/om_sent");
    assert_eq!(patches.len(), 1);
    let card = card_of(&patches[0]);
    let elements = card["elements"].as_array().expect("elements");
    assert_eq!(
        elements.last().expect("note"),
        &json!({
            "tag": "note",
            "elements": [{ "tag": "plain_text", "content": "shipping now" }],
        })
    );
    assert_eq!(
        elements[1]["actions"][0]["value"]["value"],
        json!("token-ship")
    );
}

#[tokio::test]
async fn outbound_images_are_uploaded_then_sent() {
    let mock = MockFeishu::start().await;
    let spool = spool_dir("upload");
    let adapter = adapter(&mock, &spool);
    let image = spool.join("shot.png");
    std::fs::write(&image, b"PNGBYTES").expect("image");
    let reply = adapter
        .handle(post(
            "a1",
            Document {
                markdown: String::new(),
                buttons: Vec::new(),
                attachments: vec![image_attachment(&image)],
            },
        ))
        .await
        .expect("reply");
    assert!(reply.ok);
    assert_eq!(reply.message_id.as_deref(), Some("om_sent"));

    let uploads = mock.requests_matching("POST", "/im/v1/images");
    assert_eq!(uploads.len(), 1);
    let body = String::from_utf8_lossy(&uploads[0].raw);
    assert!(body.contains("name=\"image_type\""));
    assert!(body.contains("shot.png"));
    assert!(body.contains("PNGBYTES"));

    let messages = mock.requests_matching("POST", "/im/v1/messages");
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].body["msg_type"], json!("image"));
    assert_eq!(
        messages[0].body["content"],
        json!(json!({ "image_key": "img_uploaded" }).to_string())
    );
    assert!(messages[0].body["uuid"].is_string());
}

#[tokio::test]
async fn a_failed_image_after_the_text_is_a_warning_not_a_failure() {
    let mock = MockFeishu::start_with(Behavior {
        reject_uploads: true,
        ..Behavior::default()
    })
    .await;
    let spool = spool_dir("partial");
    let adapter = adapter(&mock, &spool);
    let image = spool.join("shot.png");
    std::fs::write(&image, b"PNGBYTES").expect("image");
    let outcome = adapter
        .execute(post(
            "a1",
            Document {
                markdown: "see the chart".into(),
                buttons: Vec::new(),
                attachments: vec![image_attachment(&image)],
            },
        ))
        .await
        .expect("outcome");
    assert!(outcome.reply.ok, "{:?}", outcome.reply);
    assert_eq!(outcome.reply.message_id.as_deref(), Some("om_sent"));
    assert_eq!(outcome.notices.len(), 1);
    let notice = &outcome.notices[0];
    assert_eq!(notice.level, NoticeLevel::Warn);
    assert!(notice.message.contains("shot.png"), "{}", notice.message);
    assert!(notice.message.contains("234011"), "{}", notice.message);
    assert!(!notice.message.contains("t-cached"));
    assert!(!notice.message.contains("secret"));
    assert_eq!(
        notice.chat.as_ref().map(|chat| chat.id.as_str()),
        Some("oc_chat")
    );

    let records = outcome.into_records();
    assert!(matches!(records[0], AdapterRecord::Reply(_)));
    assert!(matches!(records[1], AdapterRecord::Notice(_)));
}

#[tokio::test]
async fn a_failed_image_with_nothing_published_fails_the_post() {
    let mock = MockFeishu::start_with(Behavior {
        reject_uploads: true,
        ..Behavior::default()
    })
    .await;
    let spool = spool_dir("image-only");
    let adapter = adapter(&mock, &spool);
    let image = spool.join("shot.png");
    std::fs::write(&image, b"PNGBYTES").expect("image");
    let outcome = adapter
        .execute(post(
            "a1",
            Document {
                markdown: String::new(),
                buttons: Vec::new(),
                attachments: vec![image_attachment(&image)],
            },
        ))
        .await
        .expect("outcome");
    assert!(!outcome.reply.ok);
    let error = outcome.reply.error.expect("error");
    assert_eq!(error.code, error_code::INVALID_REQUEST);
    assert!(error.permanent);
    assert!(outcome.notices.is_empty());
}

#[tokio::test]
async fn missing_outbound_images_fail_permanently() {
    let mock = MockFeishu::start().await;
    let spool = spool_dir("missing-image");
    let adapter = adapter(&mock, &spool);
    let reply = adapter
        .handle(post(
            "a1",
            Document {
                markdown: String::new(),
                buttons: Vec::new(),
                attachments: vec![image_attachment(&spool.join("absent.png"))],
            },
        ))
        .await
        .expect("reply");
    let error = reply.error.expect("error");
    assert_eq!(error.code, error_code::INVALID_REQUEST);
    assert!(error.permanent);
    assert!(mock.requests_matching("POST", "/im/v1/images").is_empty());
}

#[tokio::test]
async fn rate_limits_carry_the_reset_delay() {
    let mock = MockFeishu::start_with(Behavior {
        rate_limit_sends: true,
        ..Behavior::default()
    })
    .await;
    let adapter = adapter(&mock, &spool_dir("rate"));
    let reply = adapter
        .handle(post("a1", document("hi", Vec::new())))
        .await
        .expect("reply");
    let error = reply.error.expect("error");
    assert_eq!(error.code, error_code::RATE_LIMITED);
    assert_eq!(error.retry_after_ms, Some(3000));
    assert!(!error.permanent);
}

#[tokio::test]
async fn the_bot_identity_comes_from_the_bot_info_api() {
    let mock = MockFeishu::start().await;
    let adapter = adapter(&mock, &spool_dir("bot"));
    assert_eq!(
        adapter.resolve_bot_open_id().await.expect("bot"),
        "ou_bot_self"
    );
    assert_eq!(adapter.bot_open_id().as_deref(), Some("ou_bot_self"));
    let info = mock.requests_matching("GET", "/open-apis/bot/v3/info");
    assert_eq!(info.len(), 1);
    assert_eq!(info[0].authorization.as_deref(), Some("Bearer t-cached"));
}

#[tokio::test]
async fn inbound_images_are_downloaded_into_the_spool() {
    let mock = MockFeishu::start().await;
    let spool = spool_dir("download");
    let adapter = adapter(&mock, &spool);
    let record = adapter
        .emit_message(inbound_image("om_image", "img_key"))
        .await;
    let AdapterRecord::Message(message) = record else {
        panic!("expected a message record");
    };
    let attachment = &message.attachments[0];
    assert_eq!(attachment.size, 7);
    let path = attachment.path.as_ref().expect("path");
    assert_eq!(path, &spool.join("om_image-img_key"));
    assert_eq!(std::fs::read(path).expect("bytes"), b"PNGDATA");
    assert_eq!(message.text, "");

    let downloads = mock.requests_matching("GET", "/im/v1/messages/om_image/resources/img_key");
    assert_eq!(downloads.len(), 1);
    assert_eq!(downloads[0].query, "type=image");
    assert_eq!(
        downloads[0].authorization.as_deref(),
        Some("Bearer t-cached")
    );
}

#[tokio::test]
async fn spool_paths_stay_inside_the_spool() {
    let mock = MockFeishu::start().await;
    let spool = spool_dir("traversal");
    let adapter = adapter(&mock, &spool);
    let mut message = inbound_image("om_image", "img_key");
    message.event.attachments[0].name = "../../escaped.png".into();
    let AdapterRecord::Message(message) = adapter.emit_message(message).await else {
        panic!("expected a message record");
    };
    let path = message.attachments[0].path.as_ref().expect("path");
    assert_eq!(path.parent(), Some(spool.as_path()));
}

#[tokio::test]
async fn downloads_enforce_the_size_limit() {
    let mock = MockFeishu::start().await;
    let api = FeishuApi::new(&mock.config()).expect("api");
    let error = api
        .download_image("om_image", "img_key", 4)
        .await
        .expect_err("too large");
    assert!(error.to_string().contains("limit"), "{error:#}");
    assert_eq!(
        api.download_image("om_image", "img_key", 7)
            .await
            .expect("fits"),
        b"PNGDATA"
    );
}

#[tokio::test]
async fn failed_downloads_drop_the_attachment_and_say_so() {
    let mock = MockFeishu::start_with(Behavior {
        missing_resources: true,
        ..Behavior::default()
    })
    .await;
    let adapter = adapter(&mock, &spool_dir("failure"));
    let mut message = inbound_image("om_image", "missing");
    message.event.text = "look".into();
    let AdapterRecord::Message(message) = adapter.emit_message(message).await else {
        panic!("expected a message record");
    };
    assert!(message.attachments.is_empty());
    assert_eq!(message.text, "look\n[image could not be downloaded]");

    let AdapterRecord::Message(message) = adapter
        .emit_message(inbound_image("om_image", "missing"))
        .await
    else {
        panic!("expected a message record");
    };
    assert_eq!(message.text, "[image could not be downloaded]");
}
