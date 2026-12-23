use super::*;
use crate::remote::LanPairingCode;

fn device(id: &str) -> Device {
    Device {
        host_id: id.repeat(32),
        name: "workstation".into(),
        online: true,
        relay_url: None,
        certificate: "fixture".into(),
        addresses: vec!["192.168.1.2:7717".parse().unwrap()],
        account_tag: None,
    }
}

#[test]
fn account_changes_and_relay_withdrawal_preserve_independent_pairings() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let first = account_tag(&[1; 32]);
    let second = account_tag(&[2; 32]);
    let mut shared = device("ab");
    let mut account_only = device("cd");
    let manual_only = device("ef");
    Directory::update_at(directory.path(), |saved| {
        saved.pair(shared.clone(), "shared-manual".into());
        saved.pair(manual_only.clone(), "other-manual".into());
    })?;
    shared.account_tag = Some(first.clone());
    shared.relay_url = Some(RelaySettings::official()?.url().to_owned());
    account_only.account_tag = Some(first.clone());
    Directory::update_at(directory.path(), |saved| {
        saved.remember(&shared);
        saved.remember(&account_only);
    })?;
    Directory::update_at(directory.path(), |saved| {
        let visible = saved.visible(Some(&first));
        assert_eq!(visible.len(), 3);
        assert!(visible.values().all(|device| !device.online));
        assert_eq!(visible[&shared.host_id].relay_url, shared.relay_url);
        assert_eq!(saved.visible(None).len(), 2);
        assert_eq!(saved.visible(Some(&second)).len(), 2);
        assert!(!saved.visible(None).contains_key(&account_only.host_id));
        assert_eq!(saved.token(&shared.host_id), Some("shared-manual"));
        saved.withdraw(Some(&first), &shared.host_id);
        saved.withdraw(Some(&first), &account_only.host_id);
        let visible = saved.visible(Some(&first));
        assert_eq!(visible.len(), 2);
        assert!(visible[&shared.host_id].account_tag.is_none());
        assert_eq!(saved.token(&shared.host_id), Some("shared-manual"));
        saved.forget(&shared);
    })?;
    Directory::update_at(directory.path(), |saved| {
        assert_eq!(saved.visible(None).len(), 1);
        assert_eq!(saved.token(&manual_only.host_id), Some("other-manual"));
    })
}

#[test]
fn forgetting_a_device_leaves_other_accounts_untouched() {
    let mut saved = Directory::default();
    let mut shared = device("ab");
    shared.account_tag = Some("first".into());
    saved.remember(&shared);
    shared.account_tag = Some("second".into());
    saved.remember(&shared);
    saved.forget(&shared);
    assert!(saved.visible(None).is_empty());
    assert!(saved.visible(Some("second")).is_empty());
    assert_eq!(saved.visible(Some("first")).len(), 1);
}

#[test]
fn relay_refresh_keeps_verified_addresses_and_static_access_needs_a_grant() -> Result<()> {
    let mut saved = Directory::default();
    let official = RelaySettings::official()?;
    let custom = RelaySettings::new("wss://self.test", "t".repeat(32))?;
    let mut peer = device("ab");
    peer.account_tag = Some("account".into());
    peer.relay_url = Some(official.url().to_owned());
    assert!(peer.can_route(&official, false));
    assert!(!peer.can_route(&custom, true));
    saved.remember(&peer);
    peer.addresses = vec!["[fd00::2]:7717".parse()?];
    saved.remember(&peer);
    peer.addresses.clear();
    saved.remember(&peer);
    let rows = saved.visible(Some("account"));
    assert_eq!(rows[&peer.host_id].addresses.len(), 2);
    peer.relay_url = Some(custom.url().to_owned());
    assert!(!peer.can_route(&custom, false));
    assert!(peer.can_route(&custom, true));
    assert!(!peer.can_route(&official, true));
    Ok(())
}

#[test]
fn only_a_valid_short_code_or_direct_qr_can_fall_back_to_relay() -> Result<()> {
    let code = LanPairingCode::generate()?;
    let grouped = code.to_string();
    let plain = grouped.replace('-', "");
    for input in [
        grouped.clone(),
        plain.clone(),
        format!("VANORA-LAN:192.168.1.2:7717:{plain}"),
        format!("VANORA-LAN:FD00::1:7717:{plain}"),
    ] {
        assert_eq!(pairing_code(&input)?.unwrap().to_string(), grouped);
    }
    assert!(pairing_code("vanora-lan:old-invitation")?.is_none());
    assert!(pairing_code(&format!("VANORA-LAN:127.0.0.1:7717:{plain}")).is_err());
    assert!(pairing_code(&format!("VANORA-LAN:8.8.8.8:7717:{plain}")).is_err());
    assert!(pairing_code(&format!("other:{plain}")).is_err());
    Ok(())
}

#[tokio::test]
async fn an_unverified_host_needs_its_own_working_manual_grant() -> Result<()> {
    use axum::{
        Json, Router,
        http::{HeaderMap, StatusCode, header},
        routing::get,
    };

    let router = Router::new().route(
        "/v2/access",
        get(|headers: HeaderMap| async move {
            if headers
                .get(header::AUTHORIZATION)
                .and_then(|value| value.to_str().ok())
                != Some("Bearer paired")
            {
                return Err(StatusCode::UNAUTHORIZED);
            }
            Ok(Json(serde_json::json!({
                "protocolVersion": crate::protocol::PROTOCOL_VERSION,
                "principal": {"kind": "paired", "deviceId": "controller"}
            })))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let client = RemotePeer::new(
        &format!("http://{}", listener.local_addr()?),
        UNAUTHENTICATED,
    )?;
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let mut controller = Controller {
        host_id: "ef".repeat(32),
        seed: [1; 32],
        key: Some([2; 32]),
        tag: Some(account_tag(&[2; 32])),
        saved: Directory::default(),
    };
    let target = device("ab");
    controller.saved.pair(device("cd"), "paired".into());
    assert!(
        controller
            .authorize(target.clone(), client.clone(), true)
            .await
            .is_err()
    );
    controller.saved.pair(target.clone(), "revoked".into());
    assert!(
        controller
            .authorize(target.clone(), client.clone(), false)
            .await
            .is_err()
    );
    controller.saved.pair(target.clone(), "paired".into());
    let (verified, client) = controller.authorize(target, client, true).await?;
    assert!(verified.account_tag.is_none());
    assert!(!serde_json::to_string(&verified)?.contains("paired"));

    // A known route serves another request only while the device accepts it.
    let mut route = DeviceRoute {
        client,
        grounds: Grounds {
            account: None,
            pairing: None,
            relay: None,
            network: None,
        },
    };
    assert!(route.answers().await);
    route.client = route.client.with_bearer_token("revoked")?;
    assert!(!route.answers().await);
    server.abort();
    Ok(())
}
