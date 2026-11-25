use super::*;
use vanora_protocol::host_task::HostTaskFile;

#[test]
fn checkout_preview_uses_the_target_hosts_path_syntax() {
    assert_eq!(
        checkout_path(r"C:\Work\test", "task"),
        r"C:\Work\test\.vanora\host-tasks\task\checkout"
    );
    assert_eq!(
        checkout_path(r"\\host\share\", "task"),
        r"\\host\share\.vanora\host-tasks\task\checkout"
    );
    assert_eq!(
        checkout_path("/", "task"),
        "/.vanora/host-tasks/task/checkout"
    );
    assert_eq!(
        checkout_path(r"/projects/a\", "task"),
        r"/projects/a\/.vanora/host-tasks/task/checkout"
    );
}

#[test]
fn task_changes_are_downloaded_as_review_files_without_overwriting() -> Result<()> {
    let temporary = tempfile::tempdir()?;
    let output = temporary.path().join("review");
    let modified = b"new contents\0\n";
    let file = HostTaskFile {
        bytes: modified.len() as u64,
        sha256: host_task_files::digest(modified),
    };
    let changes = [
        HostTaskFileChange {
            path: "../outside".to_owned(),
            before: None,
            after: Some(file.clone()),
            content_base64: Some(STANDARD.encode(modified)),
        },
        HostTaskFileChange {
            path: "modules/proj/removed".to_owned(),
            before: Some(file),
            after: None,
            content_base64: None,
        },
    ];
    assert_eq!(write_changes(&output, &changes)?, output);
    assert_eq!(std::fs::read(output.join("00000.content"))?, modified);
    assert!(!temporary.path().join("outside").exists());
    let manifest: serde_json::Value =
        serde_json::from_reader(File::open(output.join("manifest.json"))?)?;
    assert_eq!(manifest[0]["path"], "../outside");
    assert_eq!(manifest[0]["contentFile"], "00000.content");
    assert!(manifest[1]["contentFile"].is_null());
    assert!(manifest[1]["after"].is_null());
    assert!(write_changes(&output, &changes[..1]).is_err());
    assert_eq!(std::fs::read(output.join("00000.content"))?, modified);

    let mut invalid = changes[0].clone();
    invalid.content_base64 = Some(STANDARD.encode(b"bad"));
    let invalid_output = temporary.path().join("invalid");
    assert!(write_changes(&invalid_output, &[invalid]).is_err());
    assert!(!invalid_output.exists());
    Ok(())
}

#[test]
fn approved_version_is_durable_and_proposal_replay_is_exact() -> Result<()> {
    let temporary = tempfile::tempdir()?;
    let location = temporary.path().join("origin").join("request");
    let origin = uuid::Uuid::new_v4().to_string();
    let replay_id = replay_task_id(&origin, 154);
    let version = HostTaskVersion {
        sha256: host_task_files::digest(b"prepared code"),
        files: 1,
        bytes: 13,
    };
    let draft = Draft {
        id: replay_id.clone(),
        origin: Origin {
            host: "local".to_owned(),
            session: origin.clone(),
            source: Source::Local(temporary.path().to_owned()),
        },
        target: None,
        reason: Some("Windows packaging".to_owned()),
        task: "build".to_owned(),
        working_directory: "packages/app".to_owned(),
        requester: None,
    };
    let version_source = HostTaskVersionSource::Expected {
        version: version.clone(),
    };
    let receipt = Receipt {
        id: replay_id.clone(),
        target_host: "build".to_owned(),
        version_source: Some(version_source.clone()),
        reason: draft.reason.clone(),
        request: HostTaskRequest {
            source_session_id: origin.clone(),
            source_host: "local".to_owned(),
            workspace: "/projects/demo".to_owned(),
            task: draft.task.clone(),
            working_directory: draft.working_directory.clone(),
            version: Some(version.clone()),
            trust_workspace: false,
            legacy_snapshot: None,
        },
        model_requested: true,
        delivered: false,
    };
    assert!(read_receipt(&location, &origin, &replay_id)?.is_none());
    save_receipt(&location, &receipt)?;
    save_receipt(&location, &receipt)?;
    let mut changed = receipt.clone();
    changed.request.version = None;
    assert!(save_receipt(&location, &changed).is_err());
    let recovered = read_receipt(&location, &origin, &replay_id)?
        .context("recover the previously approved remote proposal")?;
    assert_eq!(recovered.request.version, Some(version));
    assert!(recovered.matches_proposal(&draft, "build", "/projects/demo", &version_source));
    assert!(!recovered.matches_proposal(
        &draft,
        "build",
        "/projects/demo",
        &HostTaskVersionSource::DestinationWorkspace,
    ));
    let mut changed_draft = draft;
    changed_draft.working_directory = "packages/other".to_owned();
    assert!(!recovered.matches_proposal(
        &changed_draft,
        "build",
        "/projects/demo",
        &version_source,
    ));
    assert_ne!(replay_task_id(&origin, 155), replay_id);
    let other_origin = uuid::Uuid::new_v4().to_string();
    assert_ne!(replay_task_id(&other_origin, 154), replay_id);
    assert!(read_receipt(&location, &other_origin, &replay_id).is_err());
    Ok(())
}

#[test]
fn historical_receipts_remain_visible_without_resubmitting_input() -> Result<()> {
    let temporary = tempfile::tempdir()?;
    let session = uuid::Uuid::new_v4().to_string();
    let id = uuid::Uuid::new_v4().to_string();
    let old = serde_json::json!({
        "id": id,
        "target_host": "old-host",
        "request": {
            "sourceSessionId": session,
            "sourceHost": "local",
            "workspace": "/workspace",
            "task": "build",
            "snapshot": {"repositories": []},
            "inputBytes": 100,
            "inputSha256": "historical-hash",
            "trustSnapshot": false,
        },
        "source_ticket": "old-ticket",
        "model_requested": false,
    });
    write_new(temporary.path(), "receipt.json", &serde_json::to_vec(&old)?)?;
    let receipt = read_receipt(temporary.path(), &session, &id)?.context("historical receipt")?;
    let row = TaskRow {
        host: receipt.target_host.clone(),
        record: None,
        receipt: Some(receipt),
        error: None,
    };
    assert_eq!(row.request().task, "build");
    assert!(row.request().legacy_snapshot.is_some());
    assert!(!row.can_retry());
    Ok(())
}

#[test]
fn recovery_requires_explicit_retry_after_an_uncertain_result_delivery() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let first = claim_delivery(directory.path(), true)?.context("first delivery claim")?;
    assert!(claim_delivery(directory.path(), false)?.is_none());
    drop(first);
    assert!(claim_delivery(directory.path(), true)?.is_none());
    let explicit = claim_delivery(directory.path(), false)?.context("explicit recovery claim")?;
    write_new(directory.path(), "model-result.delivered", b"")?;
    drop(explicit);
    assert!(claim_delivery(directory.path(), false)?.is_none());
    Ok(())
}
