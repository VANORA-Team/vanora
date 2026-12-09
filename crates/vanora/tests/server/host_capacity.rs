use std::{net::Ipv4Addr, time::Duration};

use tokio::net::TcpListener;
use vanora::client::{RemoteGrantPermission, RemoteServerClient, RemoteServerHttpError};
use vanora::runtime::{SessionStore, ThinkingSelection};
use vanora::server::{SessionManager, serve_without_durable};

use crate::common::{saved_session, test_config};

#[tokio::test]
async fn host_capacity_reports_platform_and_limits_access_to_the_host() {
    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let store = SessionStore::project(directory.path());
    let saved = saved_session(&store, directory.path(), "gpt-fixture");
    let config = test_config(
        directory.path(),
        "gpt-fixture",
        ThinkingSelection::Unspecified,
    );
    let manager = SessionManager::new(store, config);
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let token = "loopback-vanora-host-capacity-fixture";
    let server = tokio::spawn(serve_without_durable(
        listener,
        manager.clone(),
        token.to_owned(),
        directory.path().join("grants.sqlite"),
    ));
    let client = RemoteServerClient::new(&url, token).unwrap();
    let sample = tokio::time::timeout(Duration::from_secs(5), client.host_capacity(None))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(sample.operating_system, std::env::consts::OS);
    assert_eq!(sample.architecture, std::env::consts::ARCH);
    assert!(sample.sampled_at_ms > 0);
    assert!(sample.logical_cores.is_some());
    assert!(sample.available_disk_bytes.is_some());
    if let (Some(total), Some(available)) =
        (sample.total_memory_bytes, sample.available_memory_bytes)
    {
        assert!(available <= total);
    }
    if let Some(usage) = sample.cpu_busy_percent {
        assert!(usage <= 100);
    }
    let grant = client
        .create_session_grant(&saved.to_string(), RemoteGrantPermission::Full)
        .await
        .unwrap();
    let guest = RemoteServerClient::new(&url, grant.bearer_token).unwrap();
    let denied = guest.host_capacity(None).await.unwrap_err();
    assert_eq!(
        denied
            .downcast_ref::<RemoteServerHttpError>()
            .unwrap()
            .status(),
        401
    );
    server.abort();
    let _ = server.await;
    manager.shutdown_workers().await.unwrap();
}
