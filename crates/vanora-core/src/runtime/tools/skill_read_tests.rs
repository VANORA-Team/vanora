use std::fs;

use crate::runtime::{skills::SkillCatalog, tool_fs::LocalToolFileSystem};

use super::*;

#[tokio::test]
async fn selected_skill_resources_extend_only_native_read() -> Result<()> {
    let sandbox = tempfile::tempdir()?;
    let root = sandbox.path().join("workspace");
    let bundle = sandbox.path().join("documentation");
    let references = bundle.join("references");
    fs::create_dir(&root)?;
    fs::create_dir_all(&references)?;
    fs::write(
        bundle.join("SKILL.md"),
        "---\nname: documentation\ndescription: Documentation workflow\n---\nRead references/style.md.\n",
    )?;
    let reference = references.join("style.md");
    fs::write(&reference, "Use descriptive headings.\n")?;
    let reference = reference.canonicalize()?;
    let outside = sandbox.path().join("outside.md");
    fs::write(&outside, "Outside the selected skill.\n")?;
    let standalone = sandbox.path().join("standalone.md");
    fs::write(
        &standalone,
        "---\nname: standalone\ndescription: Standalone instructions\n---\nSelected.\n",
    )?;
    fs::write(sandbox.path().join("standalone2.md"), "Not selected.\n")?;
    let read_standalone = json!({ "path": standalone.canonicalize()? });

    let mut local = ToolWorkspace::local(root)?;
    let catalog = Arc::new(SkillCatalog::discover(
        None,
        &[],
        &[bundle.clone(), standalone.clone()],
    ));
    local.set_skill_catalog(Arc::clone(&catalog));
    let cancellation = CancellationToken::new();
    let read_reference = json!({ "path": reference });
    let output = read_file(&read_reference, &local, None, &cancellation).await?;
    assert_eq!(output.content, "Use descriptive headings.\n");

    // Selecting a standalone skill exposes that file and not its directory, so
    // the error for a deleted skill must not mention the file next to it.
    read_file(&read_standalone, &local, None, &cancellation).await?;
    fs::remove_file(&standalone)?;
    let error = read_file(&read_standalone, &local, None, &cancellation)
        .await
        .err()
        .context("a deleted skill must not be readable")?;
    assert!(!error.to_string().contains("standalone2.md"), "{error}");

    assert!(
        read_file(&json!({ "path": outside }), &local, None, &cancellation)
            .await
            .is_err()
    );
    assert!(
        read_file(
            &json!({ "path": "../documentation/references/style.md" }),
            &local,
            None,
            &cancellation,
        )
        .await
        .is_err()
    );
    assert!(
        write_file(
            &json!({ "path": reference, "content": "changed" }),
            &local,
            &cancellation,
        )
        .await
        .is_err()
    );
    assert!(
        edit_file(
            &json!({
                "path": reference,
                "edits": [{"oldText": "Use descriptive headings.", "newText": "changed"}],
            }),
            "edit-reference",
            &local,
            &cancellation,
            &mut |_| Ok(()),
        )
        .await
        .is_err()
    );
    assert!(
        find_files(
            &json!({ "path": bundle, "pattern": "*.md" }),
            &local,
            &cancellation,
        )
        .await
        .is_err()
    );
    assert_eq!(
        fs::read_to_string(reference)?,
        "Use descriptive headings.\n"
    );

    let mut custom =
        ToolWorkspace::new(local.root.clone(), Arc::new(LocalToolFileSystem::default()));
    custom.set_skill_catalog(catalog);
    assert!(
        read_file(&read_reference, &custom, None, &cancellation)
            .await
            .is_err()
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn skill_read_checks_canonical_destination() -> Result<()> {
    use std::os::unix::fs::symlink;

    let sandbox = tempfile::tempdir()?;
    let root = sandbox.path().join("workspace");
    let explicit = sandbox.path().join("standalone.md");
    let neighbor = sandbox.path().join("outside.txt");
    let bundle = sandbox.path().join("documentation");
    fs::create_dir(&root)?;
    fs::create_dir(&bundle)?;
    fs::write(
        bundle.join("SKILL.md"),
        "---\nname: documentation\ndescription: Documentation workflow\n---\nBundled instructions.\n",
    )?;
    fs::write(
        &explicit,
        "---\nname: standalone\ndescription: Standalone instructions\n---\nSelected.\n",
    )?;
    fs::write(&neighbor, "Outside the selected skill.\n")?;

    let mut workspace = ToolWorkspace::local(root)?;
    let catalog = SkillCatalog::discover(None, &[], &[bundle.clone(), explicit.clone()]);
    workspace.set_skill_catalog(Arc::new(catalog));
    let cancellation = CancellationToken::new();
    let read_explicit = json!({ "path": explicit.canonicalize()? });
    assert!(
        read_file(&read_explicit, &workspace, None, &cancellation)
            .await?
            .content
            .contains("Selected.")
    );

    fs::remove_file(&explicit)?;
    symlink(&neighbor, &explicit)?;
    assert!(
        read_file(&read_explicit, &workspace, None, &cancellation)
            .await
            .is_err()
    );

    let bundle_link = bundle.canonicalize()?.join("outside.txt");
    symlink(&neighbor, &bundle_link)?;
    assert!(
        read_file(
            &json!({ "path": bundle_link }),
            &workspace,
            None,
            &cancellation,
        )
        .await
        .is_err()
    );
    Ok(())
}
