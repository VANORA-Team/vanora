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
use vanora_channel::{
    ActionEvent, AttachmentKind, BridgeRecord, Button, ButtonStyle, ChatKind, ChatRef, Document,
    EditAction, OutboundAttachment, PostAction, Sender,
    protocol::{ActionOptions, AnswerAction},
};
use vanora_channel_feishu::{
    FeishuAdapter, FeishuApi, FeishuConfig,
    event::{ImageDownload, NormalizedMessage},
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

/// A Feishu API stand-in that records what the adapter sends.
struct MockFeishu {
    base: String,
    requests: Arc<Mutex<Vec<Recorded>>>,
    server: JoinHandle<()>,
}

impl MockFeishu {
    async fn start() -> Self {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let app = Router::new()
            .fallback(any(record))
            .with_state(Arc::clone(&requests));
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
        let address = listener.local_addr().expect("address");
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve");
        });
        Self {
            base: format!("http://{address}"),
            requests,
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
        }
    }

    fn requests(&self) -> Vec<Recorded> {
        self.requests.lock().expect("requests").clone()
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
    State(requests): State<Arc<Mutex<Vec<Recorded>>>>,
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
    requests.lock().expect("requests").push(Recorded {
        method: method.to_string(),
        query: uri.query().unwrap_or_default().to_owned(),
        path: path.clone(),
        authorization,
        body: serde_json::from_slice(&raw).unwrap_or(Value::Null),
        raw,
    });

    if method == Method::GET && path.contains("/resources/") {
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
    if path.ends_with("/im/v1/images") {
        return axum::Json(json!({ "code": 0, "data": { "image_key": "img_uploaded" } }))
            .into_response();
    }
    if method == Method::PATCH {
        return axum::Json(json!({ "code": 0, "data": {} })).into_response();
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

#[tokio::test]
async fn text_messages_use_the_message_endpoint() {
    let mock = MockFeishu::start().await;
    let adapter = adapter(&mock, &spool_dir("text"));
    let reply = adapter
        .handle(BridgeRecord::Post(Box::new(PostAction {
            id: "a1".into(),
            chat: chat(),
            document: document("hello **world**", Vec::new()),
            reply_to: None,
            options: ActionOptions::default(),
        })))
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
    assert_eq!(messages[0].body["msg_type"], json!("text"));
    assert_eq!(
        messages[0].body["content"],
        json!(json!({ "text": "hello **world**" }).to_string())
    );
}

#[tokio::test]
async fn the_tenant_token_is_reused_across_actions() {
    let mock = MockFeishu::start().await;
    let adapter = adapter(&mock, &spool_dir("token"));
    for id in ["a1", "a2"] {
        adapter
            .handle(BridgeRecord::Post(Box::new(PostAction {
                id: id.into(),
                chat: chat(),
                document: document("hi", Vec::new()),
                reply_to: None,
                options: ActionOptions::default(),
            })))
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
        .handle(BridgeRecord::Post(Box::new(PostAction {
            id: "a1".into(),
            chat: chat(),
            document: document(
                "deploy?",
                vec![vec![Button {
                    text: "Ship".into(),
                    value: "token-ship".into(),
                    style: ButtonStyle::Primary,
                }]],
            ),
            reply_to: None,
            options: ActionOptions::default(),
        })))
        .await
        .expect("reply");

    let message = &mock.requests_matching("POST", "/im/v1/messages")[0];
    assert_eq!(message.body["msg_type"], json!("interactive"));
    let card: Value = serde_json::from_str(message.body["content"].as_str().expect("content"))
        .expect("card JSON");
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
    assert_eq!(replies[0].body["msg_type"], json!("text"));
    assert_eq!(
        replies[0].body["content"],
        json!(json!({ "text": "in a thread" }).to_string())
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
                "deployed",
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
    let card: Value =
        serde_json::from_str(patches[0].body["content"].as_str().expect("content")).expect("card");
    assert_eq!(card["config"]["update_multi"], json!(true));
    assert_eq!(card["elements"][0]["content"], json!("deployed"));
}

#[tokio::test]
async fn answers_append_a_note_to_the_card_they_belong_to() {
    let mock = MockFeishu::start().await;
    let adapter = adapter(&mock, &spool_dir("answer"));
    let chat = chat();
    adapter
        .handle(BridgeRecord::Post(Box::new(PostAction {
            id: "a1".into(),
            chat: chat.clone(),
            document: document(
                "deploy?",
                vec![vec![Button {
                    text: "Ship".into(),
                    value: "token-ship".into(),
                    style: ButtonStyle::Primary,
                }]],
            ),
            reply_to: None,
            options: ActionOptions::default(),
        })))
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
    let card: Value =
        serde_json::from_str(patches[0].body["content"].as_str().expect("content")).expect("card");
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
        .handle(BridgeRecord::Post(Box::new(PostAction {
            id: "a1".into(),
            chat: chat(),
            document: Document {
                markdown: String::new(),
                buttons: Vec::new(),
                attachments: vec![OutboundAttachment {
                    kind: AttachmentKind::Image,
                    path: image.clone(),
                    name: "shot.png".into(),
                    mime: Some("image/png".into()),
                }],
            },
            reply_to: None,
            options: ActionOptions::default(),
        })))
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
}

#[tokio::test]
async fn inbound_images_are_downloaded_into_the_spool() {
    let mock = MockFeishu::start().await;
    let spool = spool_dir("download");
    let adapter = adapter(&mock, &spool);
    let record = adapter
        .emit_message(NormalizedMessage {
            event: vanora_channel::MessageEvent {
                event_id: "ev_1".into(),
                chat: chat(),
                sender: Sender {
                    id: "ou_sender".into(),
                    name: None,
                    is_bot: false,
                    dm_chat: None,
                },
                message_id: Some("om_image".into()),
                text: String::new(),
                attachments: vec![vanora_channel::Attachment {
                    kind: AttachmentKind::Image,
                    name: "om_image-img_key".into(),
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
                message_id: "om_image".into(),
                file_key: "img_key".into(),
            }],
        })
        .await;
    let vanora_channel::AdapterRecord::Message(message) = record else {
        panic!("expected a message record");
    };
    let attachment = &message.attachments[0];
    assert_eq!(attachment.size, 7);
    let path = attachment.path.as_ref().expect("path");
    assert_eq!(path, &spool.join("om_image-img_key"));
    assert_eq!(std::fs::read(path).expect("bytes"), b"PNGDATA");

    let downloads = mock.requests_matching("GET", "/im/v1/messages/om_image/resources/img_key");
    assert_eq!(downloads.len(), 1);
    assert_eq!(downloads[0].query, "type=image");
    assert_eq!(
        downloads[0].authorization.as_deref(),
        Some("Bearer t-cached")
    );
}

#[tokio::test]
async fn failed_downloads_drop_the_attachment() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new()
        .fallback(any(failing_resources))
        .with_state(Arc::clone(&requests));
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve");
    });
    let config = FeishuConfig {
        app_id: "cli_1".into(),
        app_secret: "secret".into(),
        verification_token: None,
        encrypt_key: None,
        listen: "127.0.0.1:0".parse().expect("address"),
        api_base: format!("http://{address}"),
    };
    let adapter = FeishuAdapter::new(FeishuApi::new(&config).expect("api"), spool_dir("failure"));
    let record = adapter
        .emit_message(NormalizedMessage {
            event: vanora_channel::MessageEvent {
                event_id: "ev_1".into(),
                chat: chat(),
                sender: Sender {
                    id: "ou_sender".into(),
                    name: None,
                    is_bot: false,
                    dm_chat: None,
                },
                message_id: Some("om_image".into()),
                text: String::new(),
                attachments: vec![vanora_channel::Attachment {
                    kind: AttachmentKind::Image,
                    name: "missing".into(),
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
                message_id: "om_image".into(),
                file_key: "missing".into(),
            }],
        })
        .await;
    let vanora_channel::AdapterRecord::Message(message) = record else {
        panic!("expected a message record");
    };
    assert!(message.attachments.is_empty());
    server.abort();
}

async fn failing_resources(
    State(requests): State<Arc<Mutex<Vec<Recorded>>>>,
    request: Request<axum::body::Body>,
) -> Response {
    let path = request.uri().path().to_owned();
    requests.lock().expect("requests").push(Recorded {
        method: request.method().to_string(),
        path: path.clone(),
        query: String::new(),
        authorization: None,
        body: Value::Null,
        raw: Vec::new(),
    });
    if path.ends_with("/auth/v3/tenant_access_token/internal") {
        return axum::Json(json!({ "code": 0, "tenant_access_token": "t-1", "expire": 7200 }))
            .into_response();
    }
    (StatusCode::NOT_FOUND, "no such resource").into_response()
}
