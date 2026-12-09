use super::*;
use crate::tui::widgets::{
    equivalence::{test_app, test_tab},
    init_test_theme,
};

const FIRST_ID: &str = "11111111-1234-4000-8000-000000000001";
const SECOND_ID: &str = "22222222-1234-4000-8000-000000000002";

fn picker(update: DeviceUpdate) -> HostPicker {
    init_test_theme();
    let hosts = serde_json::from_value(serde_json::json!({
        "laptop": {
            "url": "https://192.168.0.10:7717",
            "certificate": "fixture",
            "bearer_token": "fixture"
        }
    }))
    .unwrap();
    let mut list = DeviceList::new(Ok(hosts));
    list.update(update);
    HostPicker::PairedDevices(Box::new(list))
}

fn loaded_devices(url: &str) -> HostPicker {
    let admin = RemoteServerClient::new(url, "fixture").unwrap();
    let devices = [FIRST_ID, SECOND_ID]
        .map(|id| PairedDevice {
            id: id.into(),
            name: "laptop".into(),
        })
        .into();
    picker(DeviceUpdate::Loaded(Ok((admin, devices))))
}

fn press(app: &mut App, code: KeyCode) -> Action {
    handle_picker_key(app, KeyEvent::new(code, KeyModifiers::NONE)).unwrap()
}

fn panel(app: &App) -> String {
    render_picker(app, 100, 12)
        .lines
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn n_and_escape_cancel_revoke_without_leaving_the_selected_device() {
    let mut app = test_app();
    app.host_picker = Some(loaded_devices("http://127.0.0.1:7717"));
    assert!(panel(&app).contains("› Outgoing · laptop"));
    press(&mut app, KeyCode::Char('D'));
    assert!(matches!(press(&mut app, KeyCode::Char('Y')), Action::None));
    press(&mut app, KeyCode::Down);

    for cancel in [KeyCode::Char('N'), KeyCode::Esc] {
        press(&mut app, KeyCode::Char('D'));
        assert!(panel(&app).contains("Y confirm"));
        assert!(matches!(press(&mut app, cancel), Action::None));
        assert!(panel(&app).contains("› Incoming · laptop [11111111]"));
        assert!(matches!(press(&mut app, KeyCode::Char('Y')), Action::None));
    }

    press(&mut app, KeyCode::Esc);
    assert!(matches!(
        app.host_picker,
        Some(HostPicker::RemoteMenu {
            selected: REMOTE_DEVICES
        })
    ));
}

async fn revoke_selected(tab: &mut Tab) {
    press(&mut tab.app, KeyCode::Char('D'));
    assert!(matches!(
        press(&mut tab.app, KeyCode::Char('Y')),
        Action::RevokePairedDevice
    ));
    let (events, mut updates) = mpsc::unbounded_channel();
    revoke(tab, &events);
    assert!(panel(&tab.app).contains("Revoking device access"));
    drop(events);
    let (tab_id, event) = tokio::time::timeout(Duration::from_secs(5), updates.recv())
        .await
        .expect("revoke timed out")
        .expect("revoke did not emit an event");
    assert_eq!(tab_id, tab.id);
    tab.app.handle_worker_event(event);
}

#[tokio::test]
async fn revoke_uses_the_selected_device_id_and_only_removes_it_on_success() {
    use axum::{Router, http::StatusCode, routing::delete};

    let router = Router::new()
        .route(
            &format!("/v2/lan/devices/{FIRST_ID}"),
            delete(|| async { StatusCode::FORBIDDEN }),
        )
        .route(
            &format!("/v2/lan/devices/{SECOND_ID}"),
            delete(|| async { StatusCode::NO_CONTENT }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let mut tab = test_tab(7, "devices", RunState::Editing);
    tab.app.host_picker = Some(loaded_devices(&url));

    press(&mut tab.app, KeyCode::Down);
    revoke_selected(&mut tab).await;
    let rows = panel(&tab.app);
    assert!(rows.contains("HTTP 403"));
    assert!(rows.contains("› Incoming · laptop [11111111]"));
    assert!(rows.contains("Incoming · laptop [22222222]"));

    press(&mut tab.app, KeyCode::Down);
    revoke_selected(&mut tab).await;
    let rows = panel(&tab.app);
    assert!(rows.contains("Outgoing · laptop"));
    assert!(rows.contains("› Incoming · laptop [11111111]"));
    assert!(!rows.contains("22222222"));
    assert!(!rows.contains("HTTP 403"));
    server.abort();
}

#[test]
fn offline_core_keeps_saved_outgoing_hosts_browsable() {
    let mut app = test_app();
    app.host_picker = Some(picker(DeviceUpdate::Loaded(Err("Core offline".into()))));

    press(&mut app, KeyCode::Down);
    let rows = panel(&app);
    assert!(rows.contains("Outgoing · laptop"));
    assert!(rows.contains("› Incoming · Unavailable · Core offline"));
    press(&mut app, KeyCode::Char('D'));
    assert!(matches!(press(&mut app, KeyCode::Char('Y')), Action::None));
    press(&mut app, KeyCode::Up);
    assert!(panel(&app).contains("› Outgoing · laptop"));
}

#[tokio::test]
async fn revoking_an_already_removed_device_drops_the_stale_row() {
    use axum::{Router, http::StatusCode, routing::delete};

    let router = Router::new().route(
        &format!("/v2/lan/devices/{FIRST_ID}"),
        delete(|| async { StatusCode::NOT_FOUND }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let mut tab = test_tab(7, "devices", RunState::Editing);
    tab.app.host_picker = Some(loaded_devices(&url));
    press(&mut tab.app, KeyCode::Down);
    revoke_selected(&mut tab).await;
    let rows = panel(&tab.app);
    assert!(!rows.contains("11111111"));
    assert!(!rows.contains("Could not revoke"));
    assert!(rows.contains("› Incoming · laptop [22222222]"));
    server.abort();
}
