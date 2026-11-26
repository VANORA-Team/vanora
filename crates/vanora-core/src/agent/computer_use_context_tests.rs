use std::{
    collections::BTreeMap,
    future::Future,
    io::Cursor,
    os::unix::fs::PermissionsExt,
    path::Path,
    pin::Pin,
    sync::{Arc, Mutex},
};

use anyhow::{Context, Result, bail};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use image::{DynamicImage, ImageFormat, Rgba, RgbaImage};
use serde_json::{Value, json};
use vanora_protocol::computer_use::{
    Access, Capabilities, Frame, HelperReply, HelperResponse, PROTOCOL_VERSION, Reply, Scope,
    SessionInfo, SessionState, Target, TargetKind,
};

use crate::{
    AgentSession, ProviderHttpRequest, ProviderHttpResponse, ProviderResponse,
    ProviderResponseBody, ProviderTransport, SessionStore,
    session_tree::branch_navigation_tests::run_config,
};

const FRAME_ID: &str = "desktop-context-test-frame";
const TOOL_CALL_ID: &str = "call_desktop_context";
const PRIVATE_PURPOSE: &str = "private desktop purpose for this test";
const COMPLETION_TEXT: &str = "Desktop frame inspected.";

#[tokio::test]
async fn desktop_frame_reaches_next_provider_request_without_entering_transcript() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = dunce::canonicalize(directory.path())?;
    let png = screenshot_png()?;
    let desktop_config = desktop_helper(&root, &png)?;
    let transport = Arc::new(DesktopProvider::default());
    let store = SessionStore::from_data_dir(root.join("sessions"));
    let mut config = run_config(&root);
    config.request_options.http_transport = Some(transport.clone());
    let mut session = AgentSession::create(config, store.clone())?;
    session
        .computer_use_control()
        .install_test_config(desktop_config);
    let mut events = Vec::new();
    session
        .prompt("Inspect the fixture desktop.".to_owned(), &mut |event| {
            events.push(event);
            Ok(())
        })
        .await?;

    let requests = transport.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(
        requests[0]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| { tool["type"] == "function" && tool["name"] == "computer_use" })
    );
    let output = requests[1]["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "function_call_output" && item["call_id"] == TOOL_CALL_ID)
        .context("the next Responses request did not carry the desktop tool result")?;
    let blocks = output["output"]
        .as_array()
        .context("missing tool content")?;
    let images = blocks
        .iter()
        .filter(|block| block["type"] == "input_image")
        .collect::<Vec<_>>();
    assert_eq!(images.len(), 1);
    assert_eq!(
        images[0]["image_url"],
        format!("data:image/png;base64,{png}")
    );
    assert!(blocks.iter().any(|block| {
        block["type"] == "input_text"
            && block["text"]
                .as_str()
                .is_some_and(|text| text.contains(FRAME_ID))
    }));
    drop(requests);

    session.persist_pending_for_test()?;
    let persisted = store.load(session.session_id().context("session was not persisted")?)?;
    let persisted = serde_json::to_string(&persisted.entries)?;
    let events = format!("{events:?}");
    for transcript in [&persisted, &events] {
        assert!(transcript.contains(FRAME_ID), "frame metadata is missing");
        assert!(
            transcript.contains(COMPLETION_TEXT),
            "desktop run did not finish"
        );
        assert!(
            !transcript.contains(&png),
            "raw pixels leaked into the transcript"
        );
        assert!(
            !transcript.contains(PRIVATE_PURPOSE),
            "private arguments leaked into the transcript"
        );
    }
    Ok(())
}

#[tokio::test]
async fn owner_host_task_uses_only_the_registered_workspace_test_desktop() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = dunce::canonicalize(directory.path())?;
    let registered = root.join("registered");
    let checkout = registered.join(".vanora/host-tasks/task/checkout");
    let working_directory = checkout.join("nested");
    let unrelated = root.join("unrelated");
    let alias = root.join("aliased-workspace");
    std::fs::create_dir_all(&working_directory)?;
    std::fs::create_dir(&unrelated)?;
    std::os::unix::fs::symlink(&registered, &alias)?;
    let png = screenshot_png()?;
    let desktop_config = desktop_helper(&registered, &png)?;
    let mut desktop_configuration: Value =
        serde_json::from_slice(&std::fs::read(&desktop_config)?)?;
    let desktop = desktop_configuration["testDesktops"]["fixture"].clone();
    let mut other_desktop = desktop.clone();
    other_desktop["workspace"] = json!(unrelated);
    let mut checkout_desktop = desktop.clone();
    checkout_desktop["workspace"] = json!(checkout);
    desktop_configuration["testDesktops"]["unrelated"] = other_desktop;
    desktop_configuration["testDesktops"]["private-checkout"] = checkout_desktop;
    desktop_configuration["personalDesktop"] = desktop;
    std::fs::write(&desktop_config, serde_json::to_vec(&desktop_configuration)?)?;

    let test_desktop = |id| json!({"kind":"test_desktop", "environmentId": id});
    for (workspace, shared, source, offers_desktop, shows_frame) in [
        (None, false, test_desktop("fixture"), false, false),
        (Some(&root), false, test_desktop("fixture"), false, false),
        (Some(&alias), false, test_desktop("fixture"), false, false),
        (
            Some(&checkout),
            false,
            test_desktop("private-checkout"),
            false,
            false,
        ),
        (
            Some(&registered),
            true,
            test_desktop("fixture"),
            false,
            false,
        ),
        (
            Some(&registered),
            false,
            test_desktop("unrelated"),
            true,
            false,
        ),
        (
            Some(&registered),
            false,
            json!({"kind":"user_selected"}),
            true,
            false,
        ),
        (
            Some(&registered),
            false,
            test_desktop("fixture"),
            true,
            true,
        ),
    ] {
        let provider = Arc::new(DesktopProvider {
            source: Some(source),
            ..DesktopProvider::default()
        });
        let mut config = run_config(&working_directory);
        config.request_options.http_transport = Some(provider.clone());
        let config = config
            .with_session_defaults(crate::SessionDefaults::default())
            .with_host_task_checkout(&checkout);
        let mut session = AgentSession::new(config)?;
        let control = session.computer_use_control();
        control.install_test_config(desktop_config.clone());
        control.enable_local_target_selection();
        session.configure_host_task_tools();
        if let Some(workspace) = workspace {
            session.configure_host_task_computer_use(workspace);
        }
        if shared {
            control.disable_for_shared_session();
        }
        assert_eq!(session.tool_dir, working_directory);
        assert_eq!(
            session.permission.host_task_checkout.as_ref(),
            Some(&checkout)
        );
        session
            .prompt("Inspect the fixture desktop.".to_owned(), &mut |_| Ok(()))
            .await?;

        let requests = provider.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        let spec = requests[0]["tools"]
            .as_array()
            .context("model tools")?
            .iter()
            .find(|tool| tool["name"] == "computer_use");
        assert_eq!(spec.is_some(), offers_desktop);
        if let Some(spec) = spec {
            let schema = spec["parameters"].to_string();
            assert!(schema.contains("\"enum\":[\"fixture\"]"));
            for hidden in ["private-checkout", "unrelated", "user_selected"] {
                assert!(!schema.contains(hidden), "offered {hidden}");
            }
        }
        let next_input = requests[1]["input"].to_string();
        assert_eq!(next_input.contains(&png), shows_frame);
        if offers_desktop && !shows_frame {
            assert!(next_input.contains("permission_denied"), "{next_input}");
        } else if !offers_desktop {
            assert!(next_input.contains("not found"), "{next_input}");
        }
    }
    Ok(())
}

fn screenshot_png() -> Result<String> {
    let image = DynamicImage::ImageRgba8(RgbaImage::from_pixel(11, 7, Rgba([12, 51, 203, 255])));
    let mut png = Cursor::new(Vec::new());
    image.write_to(&mut png, ImageFormat::Png)?;
    Ok(STANDARD.encode(png.into_inner()))
}

fn desktop_helper(root: &Path, png: &str) -> Result<std::path::PathBuf> {
    let helper = root.join("desktop-fixture");
    let hello = serde_json::to_string(&HelperResponse {
        id: 1,
        reply: HelperReply::Hello {
            version: PROTOCOL_VERSION,
        },
    })?;
    let open = serde_json::to_string(&HelperResponse {
        id: 2,
        reply: HelperReply::Result {
            result: Reply::Session {
                session: SessionInfo {
                    desktop_session_id: "fixture-session-placeholder".to_owned(),
                    state: SessionState::Active,
                    access: Access::Observe,
                    scope: Scope::TestDesktop,
                    target: Some(Target {
                        id: "fixture-display".to_owned(),
                        title: "Fixture display".to_owned(),
                        kind: TargetKind::Display,
                    }),
                    capabilities: Capabilities::default(),
                },
                frame: Some(Frame {
                    frame_id: FRAME_ID.to_owned(),
                    width: 11,
                    height: 7,
                    mime_type: "image/png".to_owned(),
                    data: png.to_owned(),
                }),
            },
        },
    })?;
    let (before, after) = open.split_once("fixture-session-placeholder").unwrap();
    let body = format!(
        r#"#!/bin/sh
set -eu
IFS= read -r record
case "$record" in *'"type":"hello"'*) ;; *) exit 2 ;; esac
printf '%s\n' '{hello}'
IFS= read -r record
case "$record" in *'"type":"open"'*'"desktopSessionId":"'*) ;; *) exit 2 ;; esac
lease=${{record#*'"desktopSessionId":"'}}
lease=${{lease%%'"'*}}
printf '%s%s%s\n' '{before}' "$lease" '{after}'
while IFS= read -r record; do :; done
"#
    );
    std::fs::write(&helper, body)?;
    std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700))?;

    let path = root.join("computer-use.json");
    std::fs::write(
        &path,
        serde_json::to_vec(&json!({
            "testDesktops": {"fixture": {"helper": helper, "workspace": root}}
        }))?,
    )?;
    Ok(path)
}

#[derive(Default)]
struct DesktopProvider {
    requests: Mutex<Vec<Value>>,
    source: Option<Value>,
}

impl ProviderTransport for DesktopProvider {
    fn send<'a>(
        &'a self,
        request: ProviderHttpRequest,
    ) -> Pin<Box<dyn Future<Output = Result<ProviderHttpResponse>> + Send + 'a>> {
        Box::pin(async move {
            let request =
                serde_json::from_slice(&request.body.context("missing Responses request body")?)?;
            let turn = {
                let mut requests = self.requests.lock().unwrap();
                requests.push(request);
                requests.len()
            };
            let reply = match turn {
                1 => desktop_call(self.source.as_ref()),
                2 => desktop_reviewed(),
                _ => bail!("unexpected provider request {turn}"),
            };
            let (sender, body) = ProviderResponseBody::channel(1);
            sender
                .send(Ok(reply))
                .await
                .map_err(|_| anyhow::anyhow!("provider response receiver dropped"))?;
            Ok(ProviderHttpResponse {
                metadata: ProviderResponse {
                    status: 200,
                    status_text: None,
                    headers: BTreeMap::new(),
                },
                body,
            })
        })
    }
}

fn desktop_call(source: Option<&Value>) -> Vec<u8> {
    let default_source = json!({"kind": "test_desktop", "environmentId": "fixture"});
    let arguments = json!({
        "action": "open",
        "source": source.unwrap_or(&default_source),
        "access": "observe",
        "purpose": PRIVATE_PURPOSE,
    })
    .to_string();
    let item = json!({
        "type": "function_call",
        "id": "fc_desktop_context",
        "call_id": TOOL_CALL_ID,
        "name": "computer_use",
        "arguments": arguments,
    });
    let mut started = item.clone();
    started["arguments"] = json!("");
    sse([
        json!({"type": "response.created", "response": {"id": "resp_desktop_context", "model": "gpt-4o-mini"}}),
        json!({"type": "response.output_item.added", "output_index": 0, "item": started}),
        json!({"type": "response.function_call_arguments.delta", "output_index": 0, "delta": arguments}),
        json!({"type": "response.output_item.done", "output_index": 0, "item": item}),
        completed("resp_desktop_context"),
    ])
}

fn desktop_reviewed() -> Vec<u8> {
    sse([
        json!({"type": "response.created", "response": {"id": "resp_desktop_reviewed", "model": "gpt-4o-mini"}}),
        json!({"type": "response.output_item.added", "output_index": 0, "item": {"type": "message", "id": "msg_desktop_reviewed"}}),
        json!({"type": "response.output_text.delta", "output_index": 0, "content_index": 0, "delta": COMPLETION_TEXT}),
        completed("resp_desktop_reviewed"),
    ])
}

fn completed(id: &str) -> Value {
    json!({
        "type": "response.completed",
        "response": {
            "id": id, "status": "completed", "model": "gpt-4o-mini",
            "usage": {"input_tokens": 10, "output_tokens": 3, "total_tokens": 13},
        },
    })
}

fn sse<const N: usize>(events: [Value; N]) -> Vec<u8> {
    let mut response = events.map(|event| format!("data: {event}\n\n")).concat();
    response.push_str("data: [DONE]\n\n");
    response.into_bytes()
}
