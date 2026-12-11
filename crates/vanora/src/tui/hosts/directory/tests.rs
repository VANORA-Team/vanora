use axum::{
    Json, Router,
    extract::Path,
    http::{HeaderMap, StatusCode},
    routing::{get, post},
};
use serde_json::{Value, json};
use uuid::Uuid;

use super::*;

const FIRST: &str = "10000000-0000-4000-8000-000000000001";
const SECOND: &str = "20000000-0000-4000-8000-000000000002";
const UNAVAILABLE: &str = "30000000-0000-4000-8000-000000000003";
const OWNER: &str = "40000000-0000-4000-8000-000000000004";
const DEVICE: &str = "test-host";

#[tokio::test]
async fn host_picker_lists_and_selects_the_same_device_in_each_circle() {
    crate::tui::widgets::init_test_theme();
    let relay = Router::new()
        .route(
            "/circles",
            get(|| async {
                Json(json!({
                    "accountId": OWNER,
                    "circles": [
                        {"id": SECOND, "name": "Team", "ownerAccountId": OWNER},
                        {"id": FIRST, "name": "Team", "ownerAccountId": OWNER},
                        {"id": UNAVAILABLE, "name": "Unavailable", "ownerAccountId": OWNER},
                    ]
                }))
            }),
        )
        .route(
            "/circles/{circle}/devices",
            get(|Path(circle): Path<String>| async move {
                if circle == UNAVAILABLE {
                    return Err(StatusCode::SERVICE_UNAVAILABLE);
                }
                Ok(Json(json!([{
                    "hostId": DEVICE,
                    "name": "Build machine",
                    "ownerAccountId": OWNER,
                }])))
            }),
        )
        .route(
            "/circles/{circle}/tickets",
            post(
                |Path(circle): Path<String>, Json(body): Json<Value>| async move {
                    assert_eq!(body, json!({"kind": "discover"}));
                    Json(json!({"bearerToken": circle}))
                },
            ),
        )
        .route(
            "/peers",
            get(|headers: HeaderMap| async move {
                let peers = if headers["authorization"] == format!("Bearer {FIRST}").as_str() {
                    json!([{"hostId": DEVICE}])
                } else {
                    json!([])
                };
                Json(json!({"peers": peers}))
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, relay).await.unwrap() });
    let token = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(token.path(), "test-circle-token").unwrap();
    let authority = CircleAuthority::new(Some(&url), Some(token.path().into())).unwrap();

    let mut picker = Picker::new(["saved".to_owned()], false);
    picker.request = Some(2);
    picker.deliver(1, Err("stale response".into()));
    assert_eq!(picker.request, Some(2));
    assert!(matches!(picker.handle_key(KeyCode::Enter), Action::OpenHost(name) if name == "saved"));
    picker.deliver(2, Ok(load_devices(&authority).await.unwrap()));
    let labels = picker
        .render(80, 9)
        .lines
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>();
    assert!(
        labels
            .iter()
            .any(|row| row.contains("[Circle] 10000000 Team / Build machine · Online"))
    );
    assert!(
        labels
            .iter()
            .any(|row| row.contains("[Circle] 20000000 Team / Build machine · Offline"))
    );
    assert!(
        labels
            .iter()
            .any(|row| row.contains("Could not load devices from 1 circle"))
    );

    for id in [FIRST, SECOND] {
        picker.handle_key(KeyCode::Down);
        let Action::OpenCircleDevice(device) = picker.handle_key(KeyCode::Enter) else {
            panic!("the circle row must open the circle device");
        };
        assert_eq!(device.circle.id, Uuid::parse_str(id).unwrap());
        assert_eq!(device.info.host_id, DEVICE);
    }
    server.abort();
}
