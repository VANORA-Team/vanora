//! What an update to the Remote settings changes, and what it leaves alone.

use pretty_assertions::assert_eq;
use serde_json::{Value, json};

use super::*;

const RELAY: &str = "ws://127.0.0.1:41234/";
const TOKEN: &str = "custom-relay-token-0123456789abcdefgh";
const NEW_TOKEN: &str = "another-relay-token-0123456789abcdefgh";
const STUN: &str = "stun.example.test:3479";

/// The settings a user can see, with the Relay token Core keeps to itself.
fn effective(core: &Core) -> Value {
    let status = core.discovery().settings_status();
    let current = mutex_lock(&core.discovery().remote.current);
    json!({
        "switches": status.switches,
        "name": status.name,
        "relay": current.relay,
        "stun": status.stun.map(|stun| (stun.source, stun.servers)),
    })
}

async fn put(core: &Core, body: &Value) -> Result<StatusCode> {
    Ok(settings(
        State(core.state.clone()),
        HeaderMap::from_iter([(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {}", core.state.owner_token))?,
        )]),
        Json(body.clone()),
    )
    .await
    .unwrap_or_else(|status| status))
}

#[tokio::test]
async fn an_update_changes_only_what_it_names() -> Result<()> {
    let core = Core::start().await?;
    let start = json!({
        "switches": {"enabled": true, "relay": true, "p2p": true},
        "name": "office",
        "settings": {"url": RELAY, "token": TOKEN},
        "stun": {"servers": [STUN]},
    });
    let unchanged = json!({
        "switches": {"enabled": true, "relay": true, "p2p": true},
        "name": "office",
        "relay": {"url": RELAY, "token": TOKEN},
        "stun": ["user", [STUN]],
    });
    let off = json!({"enabled": false, "relay": false, "p2p": false});
    let lan = json!({"enabled": true, "relay": false, "p2p": false});
    let default_stun = json!(["core-default", [DEFAULT_STUN_SERVER]]);

    // Each case sends its updates in turn to the settings above. The last one
    // must succeed and lead to the given differences, or be refused and change
    // nothing.
    let accepted = [
        ("an empty update", vec![json!({})], json!({})),
        (
            "the full body of a client without P2P or STUN",
            vec![json!({
                "switches": {"enabled": true, "relay": true},
                "name": "office",
                "settings": {"url": RELAY, "token": TOKEN},
            })],
            json!({}),
        ),
        (
            "a name",
            vec![json!({"name": "desk"})],
            json!({"name": "desk"}),
        ),
        (
            "the P2P switch",
            vec![json!({"switches": {"p2p": false}})],
            json!({"switches": {"enabled": true, "relay": true, "p2p": false}}),
        ),
        (
            "a redacted token for the same Relay",
            vec![json!({"settings": {"url": RELAY, "token": REDACTED_TOKEN}})],
            json!({}),
        ),
        (
            "no token for the same Relay",
            vec![json!({"settings": {"url": "ws://127.0.0.1:41234"}})],
            json!({}),
        ),
        (
            "a new token",
            vec![json!({"settings": {"url": RELAY, "token": NEW_TOKEN}})],
            json!({"relay": {"url": RELAY, "token": NEW_TOKEN}}),
        ),
        (
            "Relay off",
            vec![json!({"settings": null})],
            json!({"switches": lan, "relay": null}),
        ),
        (
            "Relay off and on again",
            vec![
                json!({"switches": {"relay": false}}),
                json!({"switches": {"relay": true}}),
            ],
            json!({"switches": {"enabled": true, "relay": true, "p2p": false}}),
        ),
        (
            "Remote off",
            vec![json!({"switches": {"enabled": false}})],
            json!({"switches": off, "relay": null}),
        ),
        (
            "Remote off and on again",
            vec![
                json!({"switches": {"enabled": false}}),
                json!({"switches": {"enabled": true, "relay": true, "p2p": true}}),
            ],
            json!({}),
        ),
        (
            "other STUN servers",
            vec![json!({"stun": {"servers": [" 10.0.0.5:3478 ", "[2001:db8::7]:443"]}})],
            json!({"stun": ["user", ["10.0.0.5:3478", "[2001:db8::7]:443"]]}),
        ),
        (
            "the default STUN servers",
            vec![json!({"stun": null})],
            json!({"stun": default_stun}),
        ),
        (
            "no STUN servers",
            vec![json!({"stun": {"servers": []}})],
            json!({"stun": default_stun}),
        ),
    ];
    for (case, updates, difference) in accepted {
        assert_eq!(put(&core, &start).await?, StatusCode::NO_CONTENT, "{case}");
        for update in &updates {
            assert_eq!(put(&core, update).await?, StatusCode::NO_CONTENT, "{case}");
        }
        let mut expected = unchanged.clone();
        for (field, value) in difference.as_object().context("differences")? {
            expected[field] = value.clone();
        }
        assert_eq!(effective(&core), expected, "{case}");
    }

    assert_eq!(put(&core, &start).await?, StatusCode::NO_CONTENT);
    for refused in [
        json!({"switches": {"enabled": false, "relay": true}}),
        json!({"switches": {"relay": false, "p2p": true}}),
        json!({"switches": {"relay": true}, "settings": null}),
        json!({"switches": {"relay": false}, "settings": {"url": RELAY, "token": TOKEN}}),
        json!({"settings": {"url": "ws://127.0.0.1:5/", "token": REDACTED_TOKEN}}),
        json!({"settings": {"url": "wss://relay.example.test/"}}),
        json!({"settings": {"url": RELAY, "token": "short"}}),
        json!({"name": ""}),
        json!({"stun": {"servers": ["stun.example.test"]}}),
        json!({"stun": {"servers": ["stun.example.test:0"]}}),
        json!({"stun": {"servers": ["2001:db8::7:3478"]}}),
        json!({"stun": {"servers": ["a:1", "b:1", "c:1", "d:1", "e:1"]}}),
    ] {
        assert_eq!(
            put(&core, &refused).await?,
            StatusCode::BAD_REQUEST,
            "{refused}"
        );
        assert_eq!(effective(&core), unchanged, "{refused}");
    }
    Ok(())
}

// The file outlives the Core that wrote it, and older and newer versions of
// Vanora share it.
#[tokio::test]
async fn the_saved_settings_keep_unknown_fields_and_never_hold_a_token() -> Result<()> {
    let core = Core::start().await?;
    let path = core.dir.path().join("remote-switches.json");
    let saved = || -> Result<Value> { Ok(serde_json::from_slice(&std::fs::read(&path)?)?) };
    std::fs::write(
        &path,
        r#"{"enabled":true,"relay":false,"later":{"kept":1}}"#,
    )?;

    let update = json!({
        "switches": {"enabled": true, "relay": true, "p2p": true},
        "settings": {"url": RELAY, "token": TOKEN},
        "stun": {"servers": [STUN]},
    });
    assert_eq!(put(&core, &update).await?, StatusCode::NO_CONTENT);
    assert!(!saved()?.to_string().contains(TOKEN));
    assert_eq!(saved()?["later"], json!({"kept": 1}));

    // A restarted Core knows what the user asked for, but not the token.
    let certificate = mutex_lock(&core.discovery().remote.current)
        .info
        .certificate
        .clone();
    let restarted = Remote::new(&core.dir.path().join("grants.sqlite"), certificate, false)?;
    let current = mutex_lock(&restarted.current);
    assert!(current.enabled && current.relay_on && current.p2p);
    assert!(current.relay.is_none());
    assert_eq!(current.stun_servers(), [STUN]);
    // Renaming the computer meanwhile must not switch the waiting Relay off.
    let renamed = current.merge(
        core.dir.path(),
        serde_json::from_value(json!({"name": "desk"}))?,
    )?;
    assert!(renamed.switches.relay && renamed.switches.p2p);
    drop(current);

    // Without a running Core the switches are saved directly.
    RemoteSwitches::default().save_at(core.dir.path())?;
    let left = saved()?;
    assert_eq!(left["enabled"], false);
    assert_eq!(left["relay_url"], RELAY);
    assert_eq!(left["stun_servers"], json!([STUN]));
    assert_eq!(left["later"], json!({"kept": 1}));
    Ok(())
}
