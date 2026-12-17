//! The public callback URLs must reject unauthenticated input before it can reach pairing.

use super::*;
use reqwest::StatusCode;
use serde_json::json;
use sha1::{Digest, Sha1};

#[tokio::test]
async fn feishu_only_forwards_authenticated_private_text() {
    let client = Client::new();
    let bot = feishu::Feishu::new(client.clone(), |name| {
        Some(
            match name {
                "FEISHU_APP_ID" => "cli_test",
                "FEISHU_APP_SECRET" => "secret",
                "FEISHU_VERIFICATION_TOKEN" => "verify",
                "FEISHU_LISTEN" => "127.0.0.1:0",
                _ => return None,
            }
            .into(),
        )
    })
    .unwrap();
    let (tx, mut messages) = mpsc::channel(1);
    let (listener, router) = bot.listen(tx).unwrap();
    let url = format!("http://{}/feishu/event", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    for (token, kind, expected) in [
        ("wrong", "p2p", StatusCode::UNAUTHORIZED),
        ("verify", "group", StatusCode::OK),
        ("verify", "p2p", StatusCode::OK),
    ] {
        let event = json!({
            "header": {"app_id":"cli_test", "token":token,"event_type":"im.message.receive_v1", "event_id":"ev"},
            "event": {
                "sender":{"sender_type":"user", "sender_id":{"open_id":"ou_owner"}},
                "message":{"chat_type":kind,"chat_id":"oc_dm","message_type":"text", "content":r#"{"text":"hello"}"#}
            }
        });
        assert_eq!(
            client
                .post(&url)
                .json(&event)
                .send()
                .await
                .unwrap()
                .status(),
            expected
        );
    }
    let dm = messages.try_recv().unwrap();
    assert_eq!(dm.sender.id, "ou_owner");
    assert_eq!(dm.chat.id, "oc_dm");
    assert_eq!(dm.text, "hello");
    server.abort();
    let _ = server.await;
}

#[tokio::test]
async fn wecom_checks_the_signature_before_delivering_encrypted_text() {
    // Independently encrypted WeCom XML for corp wx, agent 42, with a zeroed AES key.
    let encrypted = concat!(
        "iOqWeEbyOIXA1PHXCmw7PEAri7nRom84iUDzOMxDUgeQ5tgTWvfGSUd5KF5TV9fG",
        "bCQcI02Z+F9uJJGVk4lFw9105x6AcVvNCZYOx8vLFjrmS9UHVMgONuCdeGRg6dcv",
        "9oDkr70IkIiBN+yl2/3lFkFiOleUrfNPwgJKCHJS55K9syCGQjj5IMy+HrPFBYZy",
        "ltWE9LzRPupUx984AmdWb4SzQtrNgA7U/WImBj/zyaPbJyDJsiS5M5PA31EBSmdI"
    );
    let client = Client::new();
    let bot = wecom::Wecom::new(client.clone(), |name| {
        Some(
            match name {
                "WECOM_CORP_ID" => "wx",
                "WECOM_CORP_SECRET" => "secret",
                "WECOM_AGENT_ID" => "42",
                "WECOM_TOKEN" => "verify",
                "WECOM_ENCODING_AES_KEY" => return Some("A".repeat(43)),
                "WECOM_LISTEN" => "127.0.0.1:0",
                _ => return None,
            }
            .into(),
        )
    })
    .unwrap();
    let (tx, mut messages) = mpsc::channel(1);
    let (listener, router) = bot.listen(tx).unwrap();
    let url = format!("http://{}/wecom/callback", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let timestamp = std::time::UNIX_EPOCH.elapsed().unwrap().as_secs();
    let signature = format!(
        "{:x}",
        Sha1::digest(format!("{timestamp}{encrypted}nonceverify"))
    );
    for (sig, expected) in [
        ("invalid", StatusCode::UNAUTHORIZED),
        (signature.as_str(), StatusCode::OK),
    ] {
        let response = client
            .post(format!(
                "{url}?timestamp={timestamp}&nonce=nonce&msg_signature={sig}"
            ))
            .body(format!(
                "<xml><Encrypt><![CDATA[{encrypted}]]></Encrypt></xml>"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), expected);
    }
    let dm = messages.try_recv().unwrap();
    assert_eq!(dm.chat.id, "alice");
    assert_eq!(dm.text, "hello");
    server.abort();
    let _ = server.await;
}
