use crate::common;

use std::{
    fs,
    io::{Read, Write},
    net::TcpListener,
    path::Path,
    process::Output,
    thread,
};

use serde_json::{Value, json};
use tempfile::TempDir;

fn run_plugin(home: &Path, cwd: &Path, args: &[&str]) -> Output {
    let mut cmd = common::isolated_vanora(home);
    cmd.current_dir(cwd).arg("plugin").args(args);
    cmd.output().expect("execute `vanora plugin`")
}

fn assert_success(output: &Output, context: &str) -> String {
    if !output.status.success() {
        panic!(
            "{context} failed ({}):\nstdout: {}\nstderr: {}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    String::from_utf8(output.stdout.clone()).expect("stdout UTF-8")
}

#[test]
fn plugin_lifecycle_new_pack_add_list_info_enable_disable_escalation_and_remove() {
    let temp = TempDir::new().expect("tempdir");
    let home = temp.path().join("home");
    let work = temp.path().join("work");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&work).unwrap();

    // 1. `vanora plugin new demo-plug`
    let out = run_plugin(&home, &work, &["new", "demo-plug", "--json"]);
    let new_json: Value = serde_json::from_str(&assert_success(&out, "plugin new")).unwrap();
    assert_eq!(new_json["id"], "demo-plug");
    let scaffold_dir = work.join("demo-plug");
    assert!(scaffold_dir.join("plugin.json").is_file());
    assert!(scaffold_dir.join("Cargo.toml").is_file());
    assert!(scaffold_dir.join("src/lib.rs").is_file());
    assert!(scaffold_dir.join("README.md").is_file());
    assert!(scaffold_dir.join("plugin.wasm").is_file());

    // 2. `vanora plugin pack` produces deterministic `.vpkg` bytes across runs.
    let vpkg_a = work.join("demo-a.vpkg");
    let vpkg_b = work.join("demo-b.vpkg");
    let pack_a: Value = serde_json::from_str(&assert_success(
        &run_plugin(
            &home,
            &scaffold_dir,
            &["pack", "-o", vpkg_a.to_str().unwrap(), "--json"],
        ),
        "plugin pack A",
    ))
    .unwrap();
    let pack_b: Value = serde_json::from_str(&assert_success(
        &run_plugin(
            &home,
            &scaffold_dir,
            &["pack", "-o", vpkg_b.to_str().unwrap(), "--json"],
        ),
        "plugin pack B",
    ))
    .unwrap();
    assert_eq!(pack_a["sha256"], pack_b["sha256"]);
    assert_eq!(pack_a["treeSha256"], pack_b["treeSha256"]);
    assert_eq!(fs::read(&vpkg_a).unwrap(), fs::read(&vpkg_b).unwrap());
    assert_eq!(&fs::read(&vpkg_a).unwrap()[..5], b"VPKG\x01");

    // 3. `vanora plugin add <demo.vpkg> --yes` installs globally and writes `plugins.lock`.
    let add_json: Value = serde_json::from_str(&assert_success(
        &run_plugin(
            &home,
            &work,
            &["add", vpkg_a.to_str().unwrap(), "--yes", "--json"],
        ),
        "plugin add",
    ))
    .unwrap();
    assert_eq!(add_json["id"], "demo-plug");
    assert_eq!(add_json["version"], "0.1.0");
    assert_eq!(add_json["enabled"], true);

    let global_vanora = home.join(".vanora");
    assert!(
        global_vanora
            .join("plugins/demo-plug/plugin.json")
            .is_file()
    );
    let lock_json: Value =
        serde_json::from_slice(&fs::read(global_vanora.join("plugins.lock")).unwrap()).unwrap();
    assert_eq!(lock_json["lockVersion"], 1);
    assert_eq!(lock_json["plugins"]["demo-plug"]["version"], "0.1.0");
    assert_eq!(lock_json["plugins"]["demo-plug"]["enabled"], true);

    // 4. `vanora plugin list --json` & `vanora plugin info demo-plug --json`.
    let list_json: Value = serde_json::from_str(&assert_success(
        &run_plugin(&home, &work, &["list", "--json"]),
        "plugin list",
    ))
    .unwrap();
    let listed = list_json["plugins"].as_array().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["id"], "demo-plug");
    assert_eq!(listed[0]["runtimeKind"], "wasm");
    assert_eq!(listed[0]["source"], "global");
    assert_eq!(listed[0]["enabled"], true);

    let info_json: Value = serde_json::from_str(&assert_success(
        &run_plugin(&home, &work, &["info", "demo-plug", "--json"]),
        "plugin info",
    ))
    .unwrap();
    assert_eq!(info_json["id"], "demo-plug");
    assert_eq!(info_json["version"], "0.1.0");
    assert_eq!(info_json["trusted"], true);

    // 5. `vanora plugin disable demo-plug` / `enable demo-plug`.
    assert_success(
        &run_plugin(&home, &work, &["disable", "demo-plug"]),
        "plugin disable",
    );
    let disabled_info: Value = serde_json::from_str(&assert_success(
        &run_plugin(&home, &work, &["info", "demo-plug", "--json"]),
        "plugin info after disable",
    ))
    .unwrap();
    assert_eq!(disabled_info["enabled"], false);

    assert_success(
        &run_plugin(&home, &work, &["enable", "demo-plug"]),
        "plugin enable",
    );
    let enabled_info: Value = serde_json::from_str(&assert_success(
        &run_plugin(&home, &work, &["info", "demo-plug", "--json"]),
        "plugin info after enable",
    ))
    .unwrap();
    assert_eq!(enabled_info["enabled"], true);

    // 6. Permission escalation guard on `add` and `update` when permissions change without `--yes`.
    let escalated_manifest = json!({
        "apiVersion": 2,
        "id": "demo-plug",
        "name": "demo-plug",
        "version": "0.2.0",
        "description": "Escalated permissions version.",
        "runtime": {
            "kind": "wasm",
            "entry": "plugin.wasm"
        },
        "permissions": {
            "tools": ["bash"],
            "session": "read",
            "fs": true,
            "exec": true
        }
    });
    fs::write(
        scaffold_dir.join("plugin.json"),
        serde_json::to_string_pretty(&escalated_manifest).unwrap(),
    )
    .unwrap();
    assert_success(
        &run_plugin(
            &home,
            &scaffold_dir,
            &["pack", "-o", vpkg_a.to_str().unwrap()],
        ),
        "re-pack escalated v0.2.0",
    );

    // Without `--yes` in non-TTY mode, both `add` and `update` must reject silent escalation!
    let rejected_add = run_plugin(&home, &work, &["add", vpkg_a.to_str().unwrap()]);
    assert!(
        !rejected_add.status.success(),
        "expected `plugin add` without --yes to fail on permission escalation"
    );
    let rejected_stderr = String::from_utf8_lossy(&rejected_add.stderr);
    assert!(
        rejected_stderr.contains("--yes") || rejected_stderr.contains("permissions"),
        "unexpected stderr: {rejected_stderr}"
    );

    let rejected_update = run_plugin(&home, &work, &["update", "demo-plug"]);
    assert!(
        !rejected_update.status.success(),
        "expected `plugin update` without --yes to fail on permission escalation"
    );

    // Installed version must still be 0.1.0 after rejected escalation!
    let unchanged_info: Value = serde_json::from_str(&assert_success(
        &run_plugin(&home, &work, &["info", "demo-plug", "--json"]),
        "info unchanged",
    ))
    .unwrap();
    assert_eq!(unchanged_info["version"], "0.1.0");

    // Passing `--yes` approves the permission change and updates `plugins.lock` to 0.2.0.
    let updated_json: Value = serde_json::from_str(&assert_success(
        &run_plugin(&home, &work, &["update", "demo-plug", "--yes", "--json"]),
        "plugin update --yes",
    ))
    .unwrap();
    assert_eq!(updated_json["updated"][0]["version"], "0.2.0");

    // 7. `vanora plugin remove demo-plug` deletes the directory and clears `plugins.lock`.
    assert_success(
        &run_plugin(&home, &work, &["remove", "demo-plug"]),
        "plugin remove",
    );
    assert!(!global_vanora.join("plugins/demo-plug").exists());
    let lock_after_remove: Value =
        serde_json::from_slice(&fs::read(global_vanora.join("plugins.lock")).unwrap()).unwrap();
    assert!(
        lock_after_remove["plugins"]
            .as_object()
            .unwrap()
            .get("demo-plug")
            .is_none()
    );
}

#[test]
fn plugin_config_validates_and_persists_the_plugin_and_its_im_bindings_together() {
    let temp = TempDir::new().unwrap();
    let home = temp.path();
    let agent = home.join("custom-agent");
    let run = |args: &[&str]| {
        let mut command = vec!["--agent-dir", agent.to_str().unwrap()];
        command.extend_from_slice(args);
        run_plugin(home, home, &command)
    };
    let config = |args: &[&str]| {
        let mut command = vec!["config", "demo"];
        command.extend_from_slice(args);
        run(&command)
    };
    let read = || -> Value {
        serde_json::from_str(&assert_success(&config(&[]), "plugin config")).unwrap()
    };
    assert_success(&run(&["new", "demo"]), "scaffold plugin");
    let manifest = home.join("demo/plugin.json");
    let mut doc: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    doc["provides"] = json!(["demo.agent"]);
    doc["configSchema"] = json!({
        "type": "object",
        "properties": {"limit": {"type": "integer", "minimum": 1, "default": 5}}
    });
    fs::write(manifest, doc.to_string()).unwrap();
    assert_success(&run(&["add", "demo", "--yes"]), "install plugin");
    let lock = agent.join("plugins.lock");
    let installed = fs::read(&lock).unwrap();
    assert!(!run(&["config", "missing", "--set", "{}"]).status.success());
    assert!(!config(&["--set", "{"]).status.success());
    assert_eq!(read(), json!({"limit": 5}));
    assert_eq!(fs::read(&lock).unwrap(), installed);

    let im = agent.join("im.json");
    let backup = agent.join("im.json.bak");
    let mut settings = json!({
        "owners": ["telegram:42"],
        "channels": [
            {"name":"one", "adapter":"telegram", "managed":true, "env":{"TELEGRAM_BOT_TOKEN":"test"}},
            {"name":"two", "adapter":"discord", "managed":true, "enabled":true},
            {"name":"other", "adapter":"feishu", "managed":true, "agentService":"other.agent"},
            {"name":"off", "adapter":"telegram", "managed":true, "enabled":false, "agentService":"demo.agent"},
            {"name":"external", "command":["standalone"], "agentService":"demo.agent"}
        ]
    });
    let original = settings.to_string();
    fs::write(&im, &original).unwrap();
    let update = [
        "--set",
        r#"{"limit":7}"#,
        "--service",
        "demo.agent",
        "--channel",
        "one",
        "--channel",
        "two",
    ];
    assert!(
        !config(&["--set", "{}", "--channel", "one"])
            .status
            .success()
    );
    for (value, service, channel) in [
        (r#"{"limit":0}"#, "demo.agent", "one"),
        ("{}", "other.agent", "one"),
        ("{}", "demo.agent", "missing"),
        ("{}", "demo.agent", "external"),
        ("{}", "demo.agent", "off"),
        ("{}", "demo.agent", "other"),
    ] {
        let args = ["--set", value, "--service", service, "--channel", channel];
        assert!(!config(&args).status.success(), "accepted {args:?}");
        assert_eq!(fs::read(&lock).unwrap(), installed);
        assert_eq!(fs::read_to_string(&im).unwrap(), original);
    }

    // A real backup failure exercises the two-file write after validation succeeds.
    fs::create_dir(&backup).unwrap();
    assert!(!config(&update).status.success());
    assert_eq!(fs::read(&lock).unwrap(), installed);
    assert_eq!(fs::read_to_string(&im).unwrap(), original);
    fs::remove_dir(&backup).unwrap();
    assert_success(&config(&update), "configure and bind");
    assert_eq!(fs::read_to_string(&backup).unwrap(), original);
    settings["channels"][0]["agentService"] = json!("demo.agent");
    settings["channels"][1]["agentService"] = json!("demo.agent");
    let read_im = || -> Value { serde_json::from_slice(&fs::read(&im).unwrap()).unwrap() };
    assert_eq!(read_im(), settings);
    let mut expected_lock: Value = serde_json::from_slice(&installed).unwrap();
    expected_lock["plugins"]["demo"]["config"] = json!({"limit":7});
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(&lock).unwrap()).unwrap(),
        expected_lock
    );
    assert_eq!(read(), json!({"limit":7}));

    assert_success(&config(&["--set", r#"{"limit":9}"#]), "config only");
    assert_eq!(read_im(), settings);
    assert_success(&config(&["--service", "demo.agent"]), "unbind all");
    for index in [0, 1] {
        settings["channels"][index]
            .as_object_mut()
            .unwrap()
            .remove("agentService");
    }
    assert_eq!(read_im(), settings);
    assert_eq!(read(), json!({"limit":9}));
    assert_success(&run(&["disable", "demo"]), "disable plugin");
    assert!(!config(&[]).status.success());
    assert!(!config(&update).status.success());
    assert_eq!(read_im(), settings);
}

#[test]
fn project_scope_trust_url_install_and_dev_once() {
    let temp = TempDir::new().expect("tempdir");
    let home = temp.path().join("home");
    let workspace = temp.path().join("workspace");
    let src_root = temp.path().join("src-root");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&src_root).unwrap();

    assert_success(
        &run_plugin(&home, &src_root, &["new", "proj-plug"]),
        "scaffold proj-plug",
    );
    let plug_dir = src_root.join("proj-plug");

    // Exercise `vanora plugin dev --once` using a custom build command, which
    // runs in `cmd /C` on Windows and `sh -c` elsewhere.
    let build_cmd = if cfg!(windows) {
        "if exist plugin.wasm (exit 0) else (exit 1)"
    } else {
        "test -f plugin.wasm"
    };
    let mut dev_cmd = common::isolated_vanora(&home);
    let dev_out = dev_cmd
        .current_dir(&plug_dir)
        .env("VANORA_PLUGIN_BUILD_CMD", build_cmd)
        .args(["plugin", "dev", "--once"])
        .output()
        .expect("run plugin dev --once");
    assert_success(&dev_out, "plugin dev --once");

    // Pack and serve over a local loopback HTTP listener to test URL installation.
    let vpkg_path = src_root.join("proj-plug.vpkg");
    assert_success(
        &run_plugin(
            &home,
            &plug_dir,
            &["pack", "-o", vpkg_path.to_str().unwrap()],
        ),
        "pack proj-plug",
    );
    let vpkg_bytes = fs::read(&vpkg_path).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server_thread = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut req_buf = [0u8; 1024];
        let _ = stream.read(&mut req_buf);
        let header = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            vpkg_bytes.len()
        );
        stream.write_all(header.as_bytes()).unwrap();
        stream.write_all(&vpkg_bytes).unwrap();
    });

    let url = format!("http://{addr}/proj-plug.vpkg");
    assert_success(
        &run_plugin(
            &home,
            &workspace,
            &[
                "add",
                &url,
                "--project",
                "--workspace",
                workspace.to_str().unwrap(),
                "--yes",
            ],
        ),
        "plugin add from URL into project",
    );
    server_thread.join().unwrap();

    assert!(
        workspace
            .join(".vanora/plugins/proj-plug/plugin.json")
            .is_file()
    );
    assert!(workspace.join(".vanora/plugins.lock").is_file());

    let info_json: Value = serde_json::from_str(&assert_success(
        &run_plugin(
            &home,
            &workspace,
            &[
                "info",
                "proj-plug",
                "--project",
                "--workspace",
                workspace.to_str().unwrap(),
                "--json",
            ],
        ),
        "project plugin info",
    ))
    .unwrap();
    assert_eq!(info_json["source"], "project");
    assert_eq!(info_json["trusted"], true);

    // Mutate README in project plugin -> becomes untrusted until `vanora plugin trust proj-plug`.
    fs::write(
        workspace.join(".vanora/plugins/proj-plug/README.md"),
        "# Edited locally\n",
    )
    .unwrap();
    let untrusted_info: Value = serde_json::from_str(&assert_success(
        &run_plugin(
            &home,
            &workspace,
            &[
                "info",
                "proj-plug",
                "--project",
                "--workspace",
                workspace.to_str().unwrap(),
                "--json",
            ],
        ),
        "project plugin untrusted after edit",
    ))
    .unwrap();
    assert_eq!(untrusted_info["trusted"], false);

    assert_success(
        &run_plugin(
            &home,
            &workspace,
            &[
                "trust",
                "proj-plug",
                "--workspace",
                workspace.to_str().unwrap(),
            ],
        ),
        "plugin trust proj-plug",
    );
    let retrusted_info: Value = serde_json::from_str(&assert_success(
        &run_plugin(
            &home,
            &workspace,
            &[
                "info",
                "proj-plug",
                "--project",
                "--workspace",
                workspace.to_str().unwrap(),
                "--json",
            ],
        ),
        "project plugin trusted after trust command",
    ))
    .unwrap();
    assert_eq!(retrusted_info["trusted"], true);

    assert_success(
        &run_plugin(
            &home,
            &workspace,
            &[
                "remove",
                "proj-plug",
                "--project",
                "--workspace",
                workspace.to_str().unwrap(),
            ],
        ),
        "remove project plugin",
    );
    assert!(!workspace.join(".vanora/plugins/proj-plug").exists());
}

#[test]
fn pack_and_add_reject_non_wasm_executable_backends() {
    let temp = TempDir::new().expect("tempdir");
    let home = temp.path().join("home");
    let work = temp.path().join("work");
    let plugin_dir = work.join("legacy-plugin");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&plugin_dir).unwrap();

    let legacy_manifest = json!({
        "apiVersion": 2,
        "id": "legacy-plugin",
        "name": "legacy-plugin",
        "version": "0.1.0",
        "runtime": { "kind": "process", "command": ["python3", "plugin.py"] },
        "permissions": { "seams": ["im_channel"] },
    });
    fs::write(
        plugin_dir.join("plugin.json"),
        serde_json::to_string_pretty(&legacy_manifest).unwrap(),
    )
    .unwrap();
    fs::write(plugin_dir.join("plugin.py"), b"print('hello')\n").unwrap();

    // `pack` refuses to build an archive the runtime would have to reject later.
    let packed = run_plugin(&home, &work, &["pack", plugin_dir.to_str().unwrap()]);
    assert!(
        !packed.status.success(),
        "expected `plugin pack` to reject a process runtime: {}",
        String::from_utf8_lossy(&packed.stdout)
    );
    assert!(
        String::from_utf8_lossy(&packed.stderr).contains("process"),
        "diagnostic must name the rejected backend: {}",
        String::from_utf8_lossy(&packed.stderr)
    );
    assert!(!work.join("legacy-plugin-0.1.0.vpkg").exists());

    // Installing the source directory must fail at parsing, before anything is
    // written, and must not fall back to a process or embedded-JS backend.
    let added = run_plugin(
        &home,
        &work,
        &["add", plugin_dir.to_str().unwrap(), "--yes"],
    );
    assert!(
        !added.status.success(),
        "expected `plugin add` to reject a process runtime"
    );
    assert!(
        String::from_utf8_lossy(&added.stderr).contains("process"),
        "diagnostic must name the rejected backend: {}",
        String::from_utf8_lossy(&added.stderr)
    );
    assert!(!home.join(".vanora/plugins/legacy-plugin").exists());
    assert!(!home.join(".vanora/plugins.lock").exists());
}
