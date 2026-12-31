//! CLI integration tests for `vanora update --check` and verified self-update refusals.

use axum::{Router, routing::get};
use serde_json::{Value, json};
use vanora_core::runtime::self_update::{UPDATE_API_URL_ENV, detect_target_for_exe};

use crate::common::isolated_vanora;

#[tokio::test]
async fn update_check_and_tampered_checksum_refusal_via_cli() {
    let target = detect_target_for_exe(std::path::Path::new(env!("CARGO_BIN_EXE_vanora")))
        .expect("current test platform should have an official update target");
    let asset_name = target.asset_name.clone();
    let current_version = env!("CARGO_PKG_VERSION");

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}");

    let releases_json = json!([
        {
            "tag_name": "v9.9.9",
            "html_url": format!("{base}/releases/tag/v9.9.9"),
            "draft": false,
            "prerelease": false,
            "assets": [
                { "name": asset_name, "browser_download_url": format!("{base}/dl/archive") },
                { "name": "SHA256SUMS", "browser_download_url": format!("{base}/dl/SHA256SUMS") }
            ]
        },
        {
            "tag_name": format!("v{current_version}"),
            "html_url": format!("{base}/releases/tag/v{current_version}"),
            "draft": false,
            "prerelease": current_version.contains('-'),
            "assets": []
        }
    ]);
    let tag_current = releases_json[1].clone();
    let tag_newer = releases_json[0].clone();
    let bad_sums = format!("{}  {}\n", "0".repeat(64), target.asset_name);

    let app = Router::new()
        .route(
            "/repos/VANORA-Team/vanora/releases",
            get(move || {
                let body = releases_json.clone();
                async move { axum::Json(body) }
            }),
        )
        .route(
            &format!("/repos/VANORA-Team/vanora/releases/tags/v{current_version}"),
            get(move || {
                let body = tag_current.clone();
                async move { axum::Json(body) }
            }),
        )
        .route(
            "/repos/VANORA-Team/vanora/releases/tags/v9.9.9",
            get(move || {
                let body = tag_newer.clone();
                async move { axum::Json(body) }
            }),
        )
        .route("/dl/archive", get(|| async { b"tampered-bytes".to_vec() }))
        .route(
            "/dl/SHA256SUMS",
            get(move || {
                let text = bad_sums.clone();
                async move { text }
            }),
        );

    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let home = tempfile::tempdir().unwrap();
    let check_out = tokio::task::spawn_blocking({
        let home = home.path().to_path_buf();
        let base = base.clone();
        move || {
            isolated_vanora(&home)
                .env(UPDATE_API_URL_ENV, &base)
                .args(["update", "--check", "--json"])
                .output()
                .unwrap()
        }
    })
    .await
    .unwrap();
    assert!(
        check_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&check_out.stderr)
    );
    let check_json: Value = serde_json::from_slice(&check_out.stdout).unwrap();
    assert_eq!(check_json["ok"], true);
    assert_eq!(check_json["updateAvailable"], true);
    assert_eq!(check_json["latestVersion"], "9.9.9");
    assert_eq!(check_json["assetAvailable"], true);

    // Requesting the current version succeeds cleanly as up-to-date without touching disk.
    let current_out = tokio::task::spawn_blocking({
        let home = home.path().to_path_buf();
        let base = base.clone();
        let ver = current_version.to_owned();
        move || {
            isolated_vanora(&home)
                .env(UPDATE_API_URL_ENV, &base)
                .args(["update", "--version", &ver, "--json"])
                .output()
                .unwrap()
        }
    })
    .await
    .unwrap();
    assert!(
        current_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&current_out.stderr)
    );
    let current_json: Value = serde_json::from_slice(&current_out.stdout).unwrap();
    assert_eq!(current_json["ok"], true);
    assert_eq!(current_json["status"], "up-to-date");

    // Requesting v9.9.9 with mismatched SHA256SUMS fails closed without replacing the binary.
    let tampered_out = tokio::task::spawn_blocking({
        let home = home.path().to_path_buf();
        let base = base.clone();
        move || {
            isolated_vanora(&home)
                .env(UPDATE_API_URL_ENV, &base)
                .args(["update", "--version", "v9.9.9", "--json"])
                .output()
                .unwrap()
        }
    })
    .await
    .unwrap();
    assert!(!tampered_out.status.success());
    let tampered_json: Value = serde_json::from_slice(&tampered_out.stdout).unwrap();
    assert_eq!(tampered_json["ok"], false);
    assert!(
        tampered_json["error"]
            .as_str()
            .unwrap_or_default()
            .contains("SHA-256 mismatch"),
        "{tampered_json}"
    );

    server.abort();
}
