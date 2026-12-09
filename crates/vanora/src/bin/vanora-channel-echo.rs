//! A reference channel adapter used by the supervisor tests and manual smoke runs.
//!
//! Set `ECHO_LOG` to a file path to append every received bridge action
//! to it as one JSON line. Integration tests use this to observe delivery.
//! `ECHO_GREETING` replaces the initial message; `ECHO_INSTANCE` selects its instance ID.

use std::{
    fs::OpenOptions,
    io::Write,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::Result;
use tokio::io::{BufReader, stdin, stdout};
use vanora::im::channel::{
    ActionEvent, ActionReply, AdapterRecord, AdapterSession, BridgeRecord, ButtonsCapability,
    Capabilities, ChatKind, ChatRef, DeleteCapability, EditCapability, Hello, MessageEvent,
    PROTOCOL_VERSION, Sender, TypingAction,
};

#[tokio::main]
async fn main() -> Result<()> {
    let hello = Hello {
        protocol: PROTOCOL_VERSION,
        channel: "echo".into(),
        instance: std::env::var("ECHO_INSTANCE").unwrap_or_else(|_| "echo".into()),
        account: None,
        capabilities: echo_capabilities(),
    };
    let mut session = AdapterSession::start(BufReader::new(stdin()), stdout(), hello).await?;
    session
        .send(AdapterRecord::Message(Box::new(MessageEvent {
            event_id: "echo-ready".into(),
            chat: echo_chat(),
            sender: echo_sender(),
            message_id: None,
            text: std::env::var("ECHO_GREETING").unwrap_or_else(|_| "echo adapter ready".into()),
            attachments: Vec::new(),
            reply_to: None,
            mention: false,
            timestamp_ms: now_ms(),
            chat_capabilities: None,
        })))
        .await?;

    let mut counter = 0u64;
    let log_path = std::env::var_os("ECHO_LOG");
    while let Some(action) = session.next_action().await? {
        if let Some(path) = &log_path {
            log_action(std::path::Path::new(path), &action);
        }
        match action {
            BridgeRecord::Post(post) => {
                if post.document.markdown == "__exit__" {
                    std::process::exit(0);
                }
                counter += 1;
                let message_id = format!("echo-{counter}");
                session
                    .reply(ActionReply {
                        reply_to: post.id.clone(),
                        ok: true,
                        message_id: Some(message_id.clone()),
                        error: None,
                    })
                    .await?;
                if let Some(button) = post.document.buttons.iter().flatten().next() {
                    session
                        .send(AdapterRecord::Action(ActionEvent {
                            event_id: format!("echo-action-{counter}"),
                            action_id: button.value.clone(),
                            chat: post.chat.clone(),
                            sender: echo_sender(),
                            message_id: Some(message_id),
                            value: button.value.clone(),
                            timestamp_ms: now_ms(),
                        }))
                        .await?;
                }
            }
            BridgeRecord::Edit(edit) => {
                session
                    .reply(ActionReply {
                        reply_to: edit.id,
                        ok: true,
                        message_id: Some(edit.message_id),
                        error: None,
                    })
                    .await?;
            }
            BridgeRecord::Delete(delete) => {
                session
                    .reply(ActionReply {
                        reply_to: delete.id,
                        ok: true,
                        message_id: None,
                        error: None,
                    })
                    .await?;
            }
            BridgeRecord::Typing(TypingAction { id, .. }) => {
                session
                    .reply(ActionReply {
                        reply_to: id,
                        ok: true,
                        message_id: None,
                        error: None,
                    })
                    .await?;
            }
            BridgeRecord::AnswerAction(answer) => {
                session
                    .reply(ActionReply {
                        reply_to: answer.id,
                        ok: true,
                        message_id: None,
                        error: None,
                    })
                    .await?;
            }
            BridgeRecord::HelloOk(_) => {}
        }
    }
    Ok(())
}

fn log_action(path: &std::path::Path, action: &BridgeRecord) {
    let Ok(line) = serde_json::to_string(action) else {
        return;
    };
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "{line}");
        let _ = file.flush();
    }
}

fn echo_capabilities() -> Capabilities {
    let mut capabilities = Capabilities::minimal(4096);
    capabilities.edit = EditCapability {
        supported: true,
        min_interval_ms: 0,
        max_age_ms: None,
        notifies: false,
    };
    capabilities.buttons = ButtonsCapability {
        supported: true,
        max_rows: 3,
        max_per_row: 2,
        callback_data_max_bytes: 64,
    };
    capabilities.typing = true;
    capabilities.delete = DeleteCapability {
        supported: true,
        max_age_ms: None,
    };
    capabilities
}

fn echo_chat() -> ChatRef {
    ChatRef {
        id: "echo-chat".into(),
        thread_id: None,
        kind: ChatKind::Dm,
        title: Some("Echo".into()),
    }
}

fn echo_sender() -> Sender {
    Sender {
        id: "echo-user".into(),
        name: Some("Echo".into()),
        is_bot: false,
        dm_chat: None,
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or_default()
}
