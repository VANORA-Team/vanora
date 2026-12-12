use super::*;
use crate::tui::widgets::{equivalence::test_tab, init_test_theme};

fn device(id: &str, name: &str) -> Device {
    serde_json::from_value(json!({
        "host_id": id.repeat(32),
        "name": name,
        "certificate": format!("certificate-{id}"),
    }))
    .unwrap()
}

fn fixture(profiles: HostProfiles) -> (Hosts, Tab) {
    init_test_theme();
    let mut tab = test_tab(1, "Current session", RunState::Editing);
    tab.host = Some("origin".into());
    let mode = SessionMode::Remote(Box::new(RemoteSessionMode {
        host: tab.host.clone(),
        client: RemoteServerClient::new("http://127.0.0.1:7717", "fixture").unwrap(),
        access: crate::client::RemoteAccess::Owner,
        model_catalog: Default::default(),
        keymap: tab.app.keymap.clone(),
    }));
    (Hosts::new(profiles, &tab, mode), tab)
}

#[test]
fn generated_aliases_stay_selectable_and_only_collisions_need_a_suffix() {
    let mut profiles = HostProfiles::new();
    let office = insert_device(&mut profiles, device("ab", "office"));
    assert_eq!(label(&office, &profiles), "office · Offline");
    let items = autocomplete_items(&profiles, false);
    assert_eq!(items[0].label, "office");
    assert_eq!(items[0].value, office);
    let other = insert_device(&mut profiles, device("cd", "office"));
    assert_eq!(label(&office, &profiles), "office [ababab] · Offline");
    assert_eq!(label(&other, &profiles), "office [cdcdcd] · Offline");
    let profile = profiles.remove(&other).unwrap();
    profiles.insert("work".into(), profile);
    assert_eq!(label("work", &profiles), "office [work] · Offline");
}

#[test]
fn device_credentials_take_precedence_without_overwriting_a_named_host() {
    let configured = ConfiguredHost {
        url: "https://vanora.example".into(),
        token_env: "TOKEN".into(),
    };
    let legacy = serde_json::from_value(json!({
        "url": "https://192.168.0.10:7717",
        "certificate": "certificate-ab",
        "bearer_token": "fixture"
    }))
    .unwrap();
    let mut profiles = HostProfiles::from([
        ("build".into(), HostProfile::Configured(configured)),
        ("saved".into(), HostProfile::Paired(legacy)),
    ]);
    assert_eq!(insert_device(&mut profiles, device("ab", "build")), "saved");
    assert!(matches!(
        profiles.get("build"),
        Some(HostProfile::Configured(_))
    ));
    assert!(matches!(
        profiles.get("saved"),
        Some(HostProfile::Device(_))
    ));
    assert_eq!(profiles.len(), 2);
    let first = insert_device(&mut profiles, device("cd", "build"));
    let second = insert_device(&mut profiles, device("ef", "build"));
    assert_ne!(first, second);
    assert_eq!(insert_device(&mut profiles, device("cd", "renamed")), first);
    assert_eq!(profiles.len(), 4);
}

#[test]
fn refreshed_hosts_keep_the_selected_identity_and_ignore_stale_responses() {
    let mut profiles = HostProfiles::new();
    let selected = insert_device(&mut profiles, device("cd", "build"));
    let (mut hosts, mut tab) = fixture(profiles);
    let request = Uuid::new_v4();
    let mut picker = Picker::new([selected.clone()], true);
    picker.request = Some(request);
    picker.sync(&hosts);
    assert!(
        picker
            .render(80, 10)
            .lines
            .iter()
            .any(|line| line.to_string().contains("Offline"))
    );
    tab.app.host_picker = Some(HostPicker::List(Box::new(picker)));
    hosts.update_directory(
        tab.id,
        Update::Discovered(Uuid::new_v4(), Ok(Vec::new())),
        std::slice::from_mut(&mut tab),
    );
    assert!(hosts.profiles.contains_key(&selected));
    let mut current = device("cd", "new-name");
    current.online = true;
    let records = vec![device("ab", "build"), current];
    hosts.update_directory(
        tab.id,
        Update::Discovered(request, Ok(records)),
        std::slice::from_mut(&mut tab),
    );
    let Some(HostPicker::List(picker)) = &mut tab.app.host_picker else {
        panic!("refresh closed the host picker");
    };
    assert!(
        picker
            .render(80, 10)
            .lines
            .iter()
            .any(|line| line.to_string().contains("› new-name")
                && line.to_string().contains("Online"))
    );
    assert!(
        matches!(picker.handle_key(KeyCode::Enter), Action::OpenHost(alias) if alias == selected)
    );
    assert_eq!(tab.host.as_deref(), Some("origin"));
}

#[test]
fn pairing_does_not_open_a_workspace_or_replace_the_current_host() {
    let (mut hosts, mut tab) = fixture(HostProfiles::new());
    tab.app.host_picker = Some(HostPicker::Pairing);
    hosts.update_directory(
        tab.id,
        Update::Paired(Ok(device("ab", "origin"))),
        std::slice::from_mut(&mut tab),
    );
    assert_eq!(tab.host.as_deref(), Some("origin"));
    assert!(matches!(
        tab.app.host_picker,
        Some(HostPicker::RemoteMenu {
            selected: REMOTE_DEVICES,
            ..
        })
    ));
    assert_eq!(tab.app.host_autocomplete_items.len(), 1);
    assert_ne!(tab.app.host_autocomplete_items[0].value, "origin");
}
