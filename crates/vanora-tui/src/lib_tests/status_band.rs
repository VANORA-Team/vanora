//! Clicks on the status band: the model, the compaction icon, the cache rate, the token speed
//! and the working directory.

use super::*;
use crate::slash_commands::CommandContext;
use crate::status_band::{open_compact_confirm, open_speed_picker, press_band_target};
use crate::widgets::status_line::BandTarget;

fn model_item(value: &str) -> PromptAutocompleteItem {
    PromptAutocompleteItem {
        value: value.to_owned(),
        label: value.to_owned(),
        description: String::new(),
        ..Default::default()
    }
}

/// Presses `target` on tab `tabs[0]`, the way a click on the band does.
fn press(tabs: &mut [Tab], target: BandTarget) {
    let mut mode = RemoteSessionMode {
        host: None,
        peer: RemotePeer::new("http://127.0.0.1:1", "test").unwrap(),
        access: RemoteAccess::Owner,
        model_catalog: Default::default(),
        keymap: keymap::KeymapCell::new(None),
        local: None,
    };
    let (event_tx, _) = mpsc::unbounded_channel();
    let mut sync_id = 1;
    press_band_target(
        target,
        CommandContext {
            tabs,
            active_tab: 0,
            mode: &mut mode,
            event_tx: &event_tx,
            next_tab_id: &mut 2,
            next_agent_setting_sync_id: &mut sync_id,
        },
        Instant::now(),
    );
}

#[tokio::test]
async fn the_model_and_the_cache_rate_open_what_their_commands_open() {
    let mut tabs = [test_tab(1)];
    let (setting_tx, mut setting_rx) = mpsc::unbounded_channel();
    tabs[0].setting_tx = setting_tx;
    tabs[0].app.model_autocomplete_items = vec![model_item("openai/gpt-5")];
    tabs[0].app.set_prompt("half-typed draft".to_owned());

    press(&mut tabs, BandTarget::Model);
    assert!(
        tabs[0].app.model_picker.is_some(),
        "the model opens /model's picker"
    );
    assert_eq!(tabs[0].app.prompt, "half-typed draft", "the draft stays");
    tabs[0].app.model_picker = None;

    press(&mut tabs, BandTarget::Cache);
    assert!(
        matches!(
            setting_rx.try_recv(),
            Ok(SessionSettingRequest::SessionInfo(_))
        ),
        "the cache rate asks for the session details, as /session does"
    );
    assert_eq!(tabs[0].app.prompt, "half-typed draft");
}

#[test]
fn the_compaction_icon_asks_before_it_compacts() {
    let mut app = test_app();
    open_compact_confirm(&mut app);
    assert_eq!(
        app.compact_confirm,
        Some(0),
        "compacting is the first choice"
    );
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);

    assert!(matches!(
        handle_key(&mut app, key(KeyCode::Enter), 80),
        Action::RunCommand("/compact")
    ));
    assert_eq!(app.compact_confirm, None);

    open_compact_confirm(&mut app);
    handle_key(&mut app, key(KeyCode::Down), 80);
    assert_eq!(app.compact_confirm, Some(1));
    assert!(matches!(
        handle_key(&mut app, key(KeyCode::Enter), 80),
        Action::None
    ));
    assert_eq!(app.compact_confirm, None, "Not now keeps the context");

    open_compact_confirm(&mut app);
    assert!(matches!(
        handle_key(&mut app, key(KeyCode::Char('y')), 80),
        Action::RunCommand("/compact")
    ));
    open_compact_confirm(&mut app);
    handle_key(&mut app, key(KeyCode::Esc), 80);
    assert_eq!(app.compact_confirm, None);

    // A running turn cannot be compacted from here; the icon opens no confirmation.
    app.state = RunState::Running;
    open_compact_confirm(&mut app);
    assert_eq!(app.compact_confirm, None);
}

#[test]
fn the_token_speed_opens_the_speed_picker_when_the_model_has_speeds() {
    let mut app = test_app();
    let model = vanora_core::runtime::model_catalog::find_model("openai", "gpt-5.5").unwrap();
    app.model_autocomplete_items = vec![PromptAutocompleteItem::from(&model)];
    app.current_model_value = Some("openai/gpt-5".to_owned());
    assert!(
        !open_speed_picker(&mut app),
        "a model without speeds opens nothing"
    );
    assert!(app.model_picker.is_none());

    app.current_model_value = Some("openai/gpt-5.5".to_owned());
    app.model_speed = Some(ModelSpeed::Fast);
    assert!(open_speed_picker(&mut app));
    let speed = app
        .model_picker
        .as_ref()
        .and_then(|picker| picker.speed.as_ref())
        .expect("the picker opens on the speeds");
    assert_eq!(speed.value, "openai/gpt-5.5");
    assert_eq!(speed.selected, 1, "the current speed is selected");

    let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
    handle_key(&mut app, esc, 80);
    assert!(
        app.model_picker.is_none(),
        "Esc closes a picker opened on its speeds"
    );

    assert!(open_speed_picker(&mut app));
    let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
    assert!(matches!(
        handle_key(&mut app, enter, 80),
        Action::SelectModel {
            speed: ModelSpeed::Fast,
            ..
        }
    ));
}

#[tokio::test]
async fn the_path_is_selected_whole_and_copied_the_way_a_selection_is() {
    let directory = tempfile::tempdir().unwrap();
    let mut tabs = [test_tab(1)];
    tabs[0].autocomplete_root = Some(directory.path().to_owned());
    let full = crate::widgets::status_line::strip_verbatim_prefix(directory.path())
        .display()
        .to_string();

    tabs[0].app.copy_on_select = true;
    press(&mut tabs, BandTarget::Path);
    assert_eq!(
        tabs[0].app.band_path_selection.as_deref(),
        Some(full.as_str())
    );
    assert_eq!(
        tabs[0]
            .app
            .pending_selection_copy
            .as_ref()
            .map(|copy| copy.text.as_str()),
        Some(full.as_str()),
        "copy on select copies the full path on release"
    );

    tabs[0].app.copy_on_select = false;
    tabs[0].app.pending_selection_copy = None;
    press(&mut tabs, BandTarget::Path);
    assert!(tabs[0].app.pending_selection_copy.is_none());
    assert!(matches!(
        selection_copy_action(&tabs[0].app),
        Some(Action::CopyPathSelection)
    ));

    // A remote tab has no local directory to select.
    let mut remote = [test_tab(2)];
    press(&mut remote, BandTarget::Path);
    assert!(remote[0].app.band_path_selection.is_none());
}

#[test]
fn a_selected_path_is_highlighted_on_the_band() {
    init_test_theme();
    let mut app = test_app();
    let context = crate::widgets::status_line::BandContext {
        root: Some(Path::new("/work/vanora")),
        git_branch: None,
        sidebar_visible: false,
        working_row: false,
    };
    let style_of_path = |app: &App| {
        crate::widgets::status_line::status_band_layout(app, &context, 120)
            .line
            .spans
            .iter()
            .find(|span| span.content.contains("/work/vanora"))
            .map(|span| span.style)
            .expect("the band shows the path")
    };
    let plain = style_of_path(&app);
    app.band_path_selection = Some("/work/vanora".to_owned());
    let selected = style_of_path(&app);
    assert_ne!(plain, selected);
    assert_ne!(
        selected.bg,
        Some(Color::Reset),
        "the selection paints a background"
    );
}

#[test]
fn ultracode_badge_renders_on_the_status_band_when_enabled() {
    init_test_theme();
    let mut app = test_app();
    let context = crate::widgets::status_line::BandContext {
        root: Some(Path::new("/work/vanora")),
        git_branch: None,
        sidebar_visible: false,
        working_row: false,
    };
    let text = |app: &App| {
        crate::widgets::status_line::status_band_layout(app, &context, 120)
            .line
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect::<String>()
    };
    assert!(!text(&app).contains(" Ultra"));
    app.ultracode_enabled = true;
    assert!(text(&app).contains(" Ultra"));
}
