use std::{
    collections::BTreeMap,
    future::Future,
    io::Cursor,
    os::unix::fs::PermissionsExt,
    path::Path,
    pin::Pin,
    sync::{Arc, Mutex},
};

use crate::protocol::computer_use::{
    Access, AccessibilityNode, AccessibilityTree, Capabilities, ErrorCode, Failure, Frame,
    HelperReply, HelperResponse, PROTOCOL_VERSION, Reply, Scope, SessionInfo, SessionState, Target,
    TargetKind,
};
use anyhow::{Context, Result, bail};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use image::{DynamicImage, ImageFormat, Rgba, RgbaImage};
use serde_json::{Value, json};

use crate::runtime::{
    AgentEvent, AgentSession, ComputerUseControl, ProviderHttpRequest, ProviderHttpResponse,
    ProviderResponse, ProviderResponseBody, ProviderTransport, SessionStore, VanoraSettings,
    session_tree::branch_navigation_tests::run_config,
};

const FRAME_ID: &str = "desktop-context-test-frame";
const RECOVERED_FRAME_ID: &str = "desktop-context-recovered-frame";
const OLD_LABEL: &str = "Original visible desktop label";
const FRESH_LABEL: &str = "Fresh accessibility label without a frame";
const TOOL_CALL_ID: &str = "call_desktop_context";
const PRIVATE_PURPOSE: &str = "private desktop purpose for this test";
const COMPLETION_TEXT: &str = "Desktop frame inspected.";

fn expose_desktop_for_fixture(session: &mut AgentSession) {
    session.set_settings(Arc::new(VanoraSettings {
        full_tool_catalog: true,
        ..VanoraSettings::default()
    }));
}

#[tokio::test]
async fn desktop_frame_reaches_next_provider_request_without_entering_transcript() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = dunce::canonicalize(directory.path())?;
    let png = screenshot_png()?;
    let desktop_config = desktop_helper(&root, &png)?;
    let transport = Arc::new(DesktopProvider {
        deferred: true,
        ..Default::default()
    });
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
    assert_eq!(requests.len(), 3);
    for next in &requests[1..] {
        assert_eq!(next["tools"], requests[0]["tools"]);
        assert_eq!(next["instructions"], requests[0]["instructions"]);
        assert!(!next.to_string().contains(PRIVATE_PURPOSE));
    }
    let output = requests[2]["input"]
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
async fn failed_capture_removes_old_model_pixels_and_accessibility() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = dunce::canonicalize(directory.path())?;
    let png = screenshot_png()?;
    let desktop_config = desktop_helper_with_script(&root, &png, &capture_recovery_script(&png)?)?;
    let provider = Arc::new(DesktopProvider {
        capture_recovery: true,
        ..DesktopProvider::default()
    });
    let mut config = run_config(&root);
    config.request_options.http_transport = Some(provider.clone());
    let mut session = AgentSession::new(config)?;
    expose_desktop_for_fixture(&mut session);
    session
        .computer_use_control()
        .install_test_config(desktop_config);
    session
        .prompt(
            "Inspect and recover the fixture capture.".to_owned(),
            &mut |_| Ok(()),
        )
        .await?;

    let requests = provider.requests.lock().unwrap();
    assert_eq!(requests.len(), 7);
    let inputs = requests
        .iter()
        .map(|request| request["input"].to_string())
        .collect::<Vec<_>>();
    assert!(inputs[1].contains(&png));
    assert!(inputs[2].contains(OLD_LABEL));
    assert!(inputs[3].contains("invalid_request"));
    assert!(
        inputs[3].contains(&png) && inputs[3].contains(OLD_LABEL),
        "an invalid crop preserves the current full capture and accessibility"
    );
    assert!(inputs[4].contains("capture_unavailable"));
    assert!(
        !inputs[4].contains(&png) && !inputs[4].contains(OLD_LABEL),
        "a failed full capture invalidates the previous PNG and UI tree"
    );
    assert!(!inputs[5].contains(&png));
    assert!(inputs[5].contains(FRESH_LABEL));
    assert!(inputs[6].contains(&png));
    assert!(inputs[6].contains(RECOVERED_FRAME_ID));
    assert!(inputs[6].contains(FRESH_LABEL));
    assert!(inputs[4..].iter().all(|input| !input.contains(OLD_LABEL)));
    Ok(())
}

#[tokio::test]
async fn provider_retry_rebuilds_only_revoked_desktop_observations() -> Result<()> {
    for revoke in [false, true] {
        let directory = tempfile::tempdir()?;
        let root = dunce::canonicalize(directory.path())?;
        let png = screenshot_png()?;
        let provider = Arc::new(DesktopRetryProvider {
            requests: Mutex::new(Vec::new()),
            control: Mutex::new(None),
            revoke,
        });
        let mut config = run_config(&root);
        config.request_options.http_transport = Some(provider.clone());
        config.request_options.max_retries = Some(1);
        let mut session = AgentSession::new(config)?;
        expose_desktop_for_fixture(&mut session);
        let control = session.computer_use_control();
        control.install_test_config(desktop_helper(&root, &png)?);
        *provider.control.lock().unwrap() = Some(control);
        let mut events = Vec::new();
        session
            .prompt("Inspect the fixture desktop.".to_owned(), &mut |event| {
                events.push(event);
                Ok(())
            })
            .await?;

        let requests = provider.requests.lock().unwrap();
        assert_eq!(requests.len(), if revoke { 4 } else { 3 });
        assert!(requests[1]["input"].to_string().contains(&png));
        if revoke {
            assert!(!requests[2]["input"].to_string().contains(&png));
            assert!(requests[2]["input"].to_string().contains(FRAME_ID));
            assert_eq!(
                requests[2], requests[3],
                "the stripped request can still retry"
            );
        } else {
            assert_eq!(requests[1], requests[2], "an active grant can still retry");
        }
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, AgentEvent::TurnStart { .. }))
                .count(),
            2,
            "the discarded provider attempt does not start a new turn"
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, AgentEvent::MessageStart { message } if message["role"] == "assistant"))
                .count(),
            2,
            "the discarded provider attempt does not produce an assistant message"
        );
    }
    Ok(())
}

#[tokio::test]
async fn revocation_does_not_interrupt_an_authorized_provider_response() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = dunce::canonicalize(directory.path())?;
    let png = screenshot_png()?;
    let provider = Arc::new(DesktopProvider::default());
    let control = Arc::new(Mutex::new(None::<ComputerUseControl>));
    let mut config = run_config(&root);
    config.request_options.http_transport = Some(provider.clone());
    config.request_options.on_provider_stream_event = Some(Arc::new({
        let control = control.clone();
        move |event, _| {
            let control = control.clone();
            Box::pin(async move {
                if event["type"] == "response.output_text.delta" {
                    assert!(control.lock().unwrap().as_ref().unwrap().stop());
                    tokio::task::yield_now().await;
                }
                Ok(())
            })
        }
    }));
    let mut session = AgentSession::new(config)?;
    expose_desktop_for_fixture(&mut session);
    let desktop = session.computer_use_control();
    desktop.install_test_config(desktop_helper(&root, &png)?);
    *control.lock().unwrap() = Some(desktop);
    let mut text = String::new();
    session
        .prompt("Inspect the fixture desktop.".to_owned(), &mut |event| {
            if let AgentEvent::TextDelta { text: delta } = event {
                text.push_str(&delta);
            }
            Ok(())
        })
        .await?;

    assert_eq!(text, COMPLETION_TEXT);
    assert_eq!(provider.requests.lock().unwrap().len(), 2);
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
            .with_session_defaults(crate::runtime::SessionDefaults::default())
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

#[tokio::test]
async fn in_place_host_task_only_offers_the_selected_directory_test_desktop() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = dunce::canonicalize(directory.path())?;
    let selected = root.join("selected");
    let alias = root.join("alias");
    std::fs::create_dir(&selected)?;
    std::os::unix::fs::symlink(&selected, &alias)?;
    let png = screenshot_png()?;
    let desktop_config = desktop_helper(&selected, &png)?;
    let tool = crate::runtime::computer_use::TOOL_NAME;

    for (coordinate, offers_desktop) in [(&root, false), (&alias, false), (&selected, true)] {
        let provider = Arc::new(DesktopProvider::default());
        let mut config = run_config(&selected);
        config.request_options.http_transport = Some(provider.clone());
        let config = config
            .with_session_defaults(crate::runtime::SessionDefaults::default())
            .with_host_task_checkout(&selected);
        let mut session = AgentSession::new(config)?;
        let control = session.computer_use_control();
        control.install_test_config(desktop_config.clone());
        control.enable_local_target_selection();
        session.configure_host_task_tools();
        session.configure_in_place_host_task_computer_use(coordinate);
        session
            .prompt("Inspect the fixture desktop.".to_owned(), &mut |_| Ok(()))
            .await?;

        let requests = provider.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        let spec = requests[0]["tools"]
            .as_array()
            .context("model tools")?
            .iter()
            .find(|spec| spec["name"] == tool);
        assert_eq!(spec.is_some(), offers_desktop);
        if let Some(spec) = spec {
            let schema = spec["parameters"].to_string();
            assert!(schema.contains("\"enum\":[\"fixture\"]"));
            assert!(!schema.contains(&alias.to_string_lossy().to_string()));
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
    desktop_helper_with_script(root, png, "")
}

fn desktop_helper_with_script(root: &Path, png: &str, script: &str) -> Result<std::path::PathBuf> {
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
{script}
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

fn capture_recovery_script(png: &str) -> Result<String> {
    let error = |code, message| {
        serde_json::to_string(&HelperReply::Error {
            error: Failure::new(code, message),
        })
    };
    let crop = error(ErrorCode::InvalidRequest, "Crop outside the frame.")?;
    let capture = error(ErrorCode::CaptureUnavailable, "Window not visible.")?;
    let accessibility = |snapshot_id: &str, label: &str| {
        serde_json::to_string(&HelperReply::Result {
            result: Reply::Accessibility {
                snapshot_id: snapshot_id.to_owned(),
                tree: AccessibilityTree {
                    nodes: vec![AccessibilityNode {
                        depth: 0,
                        role: "button".to_owned(),
                        label: Some(label.to_owned()),
                        text: None,
                    }],
                    truncated: false,
                },
            },
        })
    };
    let old_tree = accessibility("old-snapshot", OLD_LABEL)?;
    let fresh_tree = accessibility("fresh-snapshot", FRESH_LABEL)?;
    let recovered = serde_json::to_string(&HelperReply::Result {
        result: Reply::Observation {
            frame: Frame {
                frame_id: RECOVERED_FRAME_ID.to_owned(),
                width: 11,
                height: 7,
                mime_type: "image/png".to_owned(),
                data: png.to_owned(),
            },
        },
    })?;
    let status = serde_json::to_string(&HelperReply::Result {
        result: Reply::Session {
            session: SessionInfo {
                desktop_session_id: "fixture-session-placeholder".to_owned(),
                state: SessionState::Active,
                access: Access::Observe,
                scope: Scope::TestDesktop,
                target: None,
                capabilities: Capabilities::default(),
            },
            frame: None,
        },
    })?;
    let (status_start, status_tail) = status.split_once("fixture-session-placeholder").unwrap();
    let (status_middle, status_end) = status_tail.split_once("active").unwrap();
    Ok(format!(
        r#"
state=active
capture_count=0
while IFS= read -r record
do
    id=${{record#*'"id":'}}
    id=${{id%%,*}}
    case "$record" in
        *'"action":"accessibility"'*)
            if [ "$state" = active ]; then
                printf '{{"id":%s,"reply":%s}}\n' "$id" '{old_tree}'
            else
                printf '{{"id":%s,"reply":%s}}\n' "$id" '{fresh_tree}'
            fi ;;
        *'"action":"observe"'*'"crop":{{'*)
            printf '{{"id":%s,"reply":%s}}\n' "$id" '{crop}' ;;
        *'"action":"observe"'*)
            if [ "$capture_count" = 0 ]; then
                state=paused
                capture_count=1
                printf '{{"id":%s,"reply":%s}}\n' "$id" '{capture}'
            else
                state=active
                printf '{{"id":%s,"reply":%s}}\n' "$id" '{recovered}'
            fi ;;
        *'"action":"status"'*)
            printf '{{"id":%s,"reply":%s%s%s%s%s}}\n' \
                "$id" '{status_start}' "$lease" '{status_middle}' "$state" '{status_end}' ;;
        *) exit 2 ;;
    esac
done
"#
    ))
}

#[derive(Default)]
struct DesktopProvider {
    requests: Mutex<Vec<Value>>,
    source: Option<Value>,
    capture_recovery: bool,
    deferred: bool,
}

impl ProviderTransport for DesktopProvider {
    fn send<'a>(
        &'a self,
        request: ProviderHttpRequest,
    ) -> Pin<Box<dyn Future<Output = Result<ProviderHttpResponse>> + Send + 'a>> {
        Box::pin(async move {
            let request: Value =
                serde_json::from_slice(&request.body.context("missing Responses request body")?)?;
            let turn = {
                let mut requests = self.requests.lock().unwrap();
                requests.push(request.clone());
                requests.len()
            };
            let reply = match turn {
                1 if self.deferred => function_call(
                    "call_search",
                    "tool_search",
                    json!({"query":"computer_use"}),
                ),
                2 if self.deferred => function_call(
                    TOOL_CALL_ID,
                    "tool_call",
                    json!({"name":"computer_use","arguments":desktop_input(None).to_string()}),
                ),
                3 if self.deferred => desktop_reviewed(),
                1 => desktop_call(self.source.as_ref()),
                2..=6 if self.capture_recovery => capture_recovery_call(turn, &request)?,
                7 if self.capture_recovery => desktop_reviewed(),
                2 => desktop_reviewed(),
                _ => bail!("unexpected provider request {turn}"),
            };
            desktop_response(200, reply).await
        })
    }
}

struct DesktopRetryProvider {
    requests: Mutex<Vec<Value>>,
    control: Mutex<Option<ComputerUseControl>>,
    revoke: bool,
}

impl ProviderTransport for DesktopRetryProvider {
    fn send<'a>(
        &'a self,
        request: ProviderHttpRequest,
    ) -> Pin<Box<dyn Future<Output = Result<ProviderHttpResponse>> + Send + 'a>> {
        Box::pin(async move {
            let request =
                serde_json::from_slice(&request.body.context("missing Responses request body")?)?;
            let attempt = {
                let mut requests = self.requests.lock().unwrap();
                requests.push(request);
                requests.len()
            };
            if attempt == 2 && self.revoke {
                assert!(self.control.lock().unwrap().as_ref().unwrap().stop());
            }
            let (status, reply) = match (attempt, self.revoke) {
                (1, _) => (200, desktop_call(None)),
                (2, _) | (3, true) => (
                    500,
                    br#"{"error":{"message":"retry this request"}}"#.to_vec(),
                ),
                (3, false) | (4, true) => (200, desktop_reviewed()),
                _ => bail!("unexpected provider request {attempt}"),
            };
            desktop_response(status, reply).await
        })
    }
}

async fn desktop_response(status: u16, reply: Vec<u8>) -> Result<ProviderHttpResponse> {
    let (sender, body) = ProviderResponseBody::channel(1);
    sender
        .send(Ok(reply))
        .await
        .map_err(|_| anyhow::anyhow!("provider response receiver dropped"))?;
    Ok(ProviderHttpResponse {
        metadata: ProviderResponse {
            status,
            status_text: None,
            headers: BTreeMap::new(),
        },
        body,
    })
}

fn desktop_call(source: Option<&Value>) -> Vec<u8> {
    desktop_tool_call(TOOL_CALL_ID, desktop_input(source))
}

fn desktop_input(source: Option<&Value>) -> Value {
    let default_source = json!({"kind": "test_desktop", "environmentId": "fixture"});
    json!({
        "action": "open",
        "source": source.unwrap_or(&default_source),
        "access": "observe",
        "purpose": PRIVATE_PURPOSE,
    })
}

fn capture_recovery_call(turn: usize, request: &Value) -> Result<Vec<u8>> {
    let open = request["input"]
        .as_array()
        .context("missing provider input")?
        .iter()
        .find(|item| item["type"] == "function_call_output" && item["call_id"] == TOOL_CALL_ID)
        .context("missing desktop open result")?;
    let output = &open["output"];
    let metadata = output
        .as_str()
        .or_else(|| {
            output
                .as_array()?
                .iter()
                .find(|item| item["type"] == "input_text")?["text"]
                .as_str()
        })
        .context("missing desktop open metadata")?;
    let metadata: Value = serde_json::from_str(metadata)?;
    let action = if matches!(turn, 2 | 5) {
        "accessibility"
    } else {
        "observe"
    };
    let mut arguments = json!({
        "action":action,"desktopSessionId":metadata["session"]["desktopSessionId"],
    });
    if turn == 3 {
        arguments["crop"] = json!({"frameId":FRAME_ID,"x":99,"y":0,"width":1,"height":1});
    }
    Ok(desktop_tool_call(
        &format!("call_desktop_{action}_{turn}"),
        arguments,
    ))
}

fn desktop_tool_call(call_id: &str, arguments: Value) -> Vec<u8> {
    function_call(call_id, "computer_use", arguments)
}

fn function_call(call_id: &str, name: &str, arguments: Value) -> Vec<u8> {
    let arguments = arguments.to_string();
    let response_id = format!("resp_{call_id}");
    let item = json!({
        "type": "function_call",
        "id": format!("fc_{call_id}"),
        "call_id": call_id,
        "name": name,
        "arguments": arguments,
    });
    let mut started = item.clone();
    started["arguments"] = json!("");
    sse([
        json!({"type": "response.created", "response": {"id": response_id, "model": "gpt-4o-mini"}}),
        json!({"type": "response.output_item.added", "output_index": 0, "item": started}),
        json!({"type": "response.function_call_arguments.delta", "output_index": 0, "delta": arguments}),
        json!({"type": "response.output_item.done", "output_index": 0, "item": item}),
        completed(&response_id),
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
