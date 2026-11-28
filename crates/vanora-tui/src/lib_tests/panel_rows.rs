//! Durable, access, goal, todos and image-preview panels against their ANSI rows, and plan
//! approval.

use super::*;

fn durable_task(id: i64) -> RemoteDurableTask {
    RemoteDurableTask {
        id,
        conversation_id: 3,
        request_id: Some("request-1".to_owned()),
        kind: "vanora.agent".to_owned(),
        version: 1,
        input: json!({"prompt": "hello"}),
        state: json!({"status": "running"}),
        owner: Some(1),
        background: false,
        abort_requested: false,
        abort_reason: None,
        abandon_on_restart: None,
        started_at_ms: Some(10),
        ended_at_ms: None,
        restarts: 2,
        blocked_reason: Some("waiting for signal".to_owned()),
        memos: BTreeMap::new(),
    }
}

fn durable_entry(id: i64) -> RemoteDurableEntry {
    RemoteDurableEntry {
        id,
        conversation_id: 3,
        kind: "message".to_owned(),
        model: None,
        data: Some(json!({"text": format!("entry {id}")})),
        head: None,
        edits: Vec::new(),
        by_task_id: Some(7),
    }
}

#[test]
fn durable_task_and_entry_rows_show_status_and_optional_fields() {
    let task = durable_task(7);
    assert_eq!(durable_task_status(&task), "running");
    assert_eq!(
        durable_task_row(&task),
        "#7 · vanora.agent v1 · running · restarts 2 · blocked: waiting for signal"
    );

    let mut task = task;
    task.state = json!({});
    task.blocked_reason = None;
    assert_eq!(durable_task_status(&task), "unknown");
    assert_eq!(
        durable_task_row(&task),
        "#7 · vanora.agent v1 · unknown · restarts 2"
    );

    assert_eq!(
        durable_entry_row(&durable_entry(4)),
        "#4 · message · task #7 · {\"text\":\"entry 4\"}"
    );
}

#[test]
fn durable_page_navigation_tracks_next_after_and_deduplicates_entries() {
    let mut detail = DurableTaskDetail {
        task: durable_task(7),
        entries: Vec::new(),
        next_after: Some(2),
        loading: false,
    };
    assert_eq!(durable_detail_begin_next_page(&mut detail), Some(2));
    assert!(detail.loading);
    assert_eq!(durable_detail_begin_next_page(&mut detail), None);

    durable_detail_append_page(
        &mut detail,
        RemoteDurableEntriesPage {
            entries: vec![durable_entry(3), durable_entry(4)],
            next_after: Some(4),
        },
    );
    assert_eq!(
        detail
            .entries
            .iter()
            .map(|entry| entry.id)
            .collect::<Vec<_>>(),
        [3, 4]
    );
    assert_eq!(detail.next_after, Some(4));
    assert!(!detail.loading);
    assert_eq!(durable_detail_begin_next_page(&mut detail), Some(4));

    durable_detail_append_page(
        &mut detail,
        RemoteDurableEntriesPage {
            entries: vec![durable_entry(4), durable_entry(5)],
            next_after: None,
        },
    );
    assert_eq!(
        detail
            .entries
            .iter()
            .map(|entry| entry.id)
            .collect::<Vec<_>>(),
        [3, 4, 5]
    );
    assert_eq!(detail.next_after, None);
    assert!(!detail.loading);
    assert_eq!(durable_detail_begin_next_page(&mut detail), None);
}

fn plan_approval_interaction() -> UiInteractionRequest {
    UiInteractionRequest::Remote {
        deferred: false,
        id: 2,
        kind: InteractionKind::PlanApproval {
            plan: "1. Wire the plan prompt\n2. Ship it".to_owned(),
        },
    }
}

fn awaiting_plan_app() -> App {
    let mut app = test_app();
    app.state = RunState::AwaitingInteraction;
    app.pending_interactions
        .push_back(plan_approval_interaction());
    app
}

#[test]
fn plan_approval_selection_reaches_all_three_choices() {
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);

    // Down walks every plan choice and stops at the last one; Up walks back.
    let mut app = awaiting_plan_app();
    for expected in [1, 2, 2] {
        assert!(matches!(
            handle_key(&mut app, key(KeyCode::Down), 80),
            Action::None
        ));
        assert_eq!(app.interaction_choice, expected);
    }
    assert!(matches!(
        handle_key(&mut app, key(KeyCode::Up), 80),
        Action::None
    ));
    assert_eq!(app.interaction_choice, 1);

    // Number keys answer immediately.
    for (code, decision) in [
        (KeyCode::Char('1'), PlanDecision::Execute),
        (KeyCode::Char('2'), PlanDecision::KeepPlanning),
        (KeyCode::Char('3'), PlanDecision::Deny),
    ] {
        let mut app = awaiting_plan_app();
        match handle_key(&mut app, key(code), 80) {
            Action::Respond(InteractionResponse::Plan(got)) => assert_eq!(got, decision),
            _ => panic!("number key {code:?} must answer with {decision:?}"),
        }
    }

    // Enter answers with the highlighted choice.
    let mut app = awaiting_plan_app();
    app.interaction_choice = 2;
    match handle_key(&mut app, key(KeyCode::Enter), 80) {
        Action::Respond(InteractionResponse::Plan(PlanDecision::Deny)) => {}
        _ => panic!("Enter must answer with the highlighted plan choice"),
    }

    let mut app = awaiting_plan_app();
    app.interaction_choice = 1;
    match handle_key(&mut app, key(KeyCode::Enter), 80) {
        Action::Respond(InteractionResponse::Plan(PlanDecision::KeepPlanning)) => {}
        _ => panic!("Enter must answer with the highlighted plan choice"),
    }
}

// Frozen ANSI copies of the panel and preview producers, kept beside the line oracles that
// compare against them. The cleanup slice deletes them together with the string path.
fn legacy_render_image_preview(image: &Value) -> String {
    use std::fmt::Write as _;

    let Some(mime_type) = image
        .get("mimeType")
        .or_else(|| image.get("mime_type"))
        .and_then(Value::as_str)
    else {
        return "[Image preview unavailable: missing MIME type.]".to_owned();
    };
    let safe_mime_type = sanitize_single_line(mime_type);
    let Some(format) = tool_image_format(mime_type) else {
        return format!("[Image preview unavailable: unsupported {safe_mime_type} format.]\n");
    };
    let Some(encoded) = image.get("data").and_then(Value::as_str) else {
        return format!("[Image preview unavailable: invalid {safe_mime_type} data.]\n");
    };
    if encoded.len() > MAX_IMAGE_BASE64_BYTES {
        return format!("[Image preview skipped: {safe_mime_type} payload is too large.]\n");
    }
    let Ok(bytes) = STANDARD.decode(encoded) else {
        return format!("[Image preview unavailable: invalid {safe_mime_type} data.]\n");
    };
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_DIMENSION);
    limits.max_image_height = Some(MAX_IMAGE_DIMENSION);
    limits.max_alloc = Some(MAX_IMAGE_DECODED_BYTES);
    reader.limits(limits);
    let Ok(decoded) = reader.decode() else {
        return format!("[Image preview unavailable: could not decode {safe_mime_type}.]\n");
    };
    let (source_width, source_height) = decoded.dimensions();
    let thumbnail = decoded.thumbnail(TOOL_IMAGE_THUMBNAIL_WIDTH, TOOL_IMAGE_THUMBNAIL_HEIGHT);
    let mut preview =
        format!("Image preview · {safe_mime_type} · {source_width}×{source_height}\n");
    for y in (0..thumbnail.height()).step_by(2) {
        for x in 0..thumbnail.width() {
            let top = blend_preview_pixel(thumbnail.get_pixel(x, y).0);
            let bottom = (y + 1 < thumbnail.height())
                .then(|| blend_preview_pixel(thumbnail.get_pixel(x, y + 1).0));
            let _ = match bottom {
                Some(bottom) => write!(
                    preview,
                    "\x1b[38;2;{};{};{};48;2;{};{};{}m▀",
                    top[0], top[1], top[2], bottom[0], bottom[1], bottom[2]
                ),
                None => write!(preview, "\x1b[38;2;{};{};{};49m▀", top[0], top[1], top[2]),
            };
        }
        preview.push_str("\x1b[0m\n");
    }
    preview
}

fn legacy_render_durable_panel(panel: &DurablePanel) -> String {
    let mut text = String::new();
    if let Some(detail) = &panel.detail {
        text.push_str(&theme::foreground(
            "accent",
            "\n── Durable task detail ──\n",
        ));
        for (label, value) in durable_detail_fields(detail) {
            text.push_str(&format!("  {label}: {}\n", sanitize_terminal_text(&value)));
        }
        text.push_str(&theme::foreground("accent", "\n── Durable transcript ──\n"));
        if detail.entries.is_empty() {
            text.push_str(&theme::foreground(
                "muted",
                if detail.loading {
                    "  Loading transcript…\n"
                } else {
                    "  No transcript entries on this page.\n"
                },
            ));
        } else {
            for entry in &detail.entries {
                text.push_str(&format!("  {}\n", durable_entry_row(entry)));
            }
        }
        if detail.loading && !detail.entries.is_empty() {
            text.push_str(&theme::foreground("muted", "  Loading next page…\n"));
        } else if detail.next_after.is_some() {
            text.push_str(&theme::foreground(
                "muted",
                "  n load next transcript page\n",
            ));
        } else {
            text.push_str(&theme::foreground("muted", "  End of transcript\n"));
        }
        text.push_str(&theme::foreground(
            "muted",
            "  Read-only · no submit, abort, or signal actions\n",
        ));
        return text;
    }

    text.push_str(&theme::foreground("accent", "\n── Durable tasks ──\n"));
    if panel.tasks.is_empty() {
        text.push_str(&theme::foreground(
            "muted",
            if panel.loading {
                "  Loading Durable tasks…\n"
            } else {
                "  No Durable tasks.\n"
            },
        ));
    } else {
        const VISIBLE_TASKS: usize = 10;
        let start = panel
            .selected
            .saturating_sub(VISIBLE_TASKS / 2)
            .min(panel.tasks.len().saturating_sub(VISIBLE_TASKS));
        for (index, task) in panel
            .tasks
            .iter()
            .enumerate()
            .skip(start)
            .take(VISIBLE_TASKS)
        {
            let marker = if index == panel.selected { "›" } else { " " };
            let line = format!("{marker} {}", durable_task_row(task));
            if index == panel.selected {
                text.push_str(&theme::foreground("text", &line));
            } else {
                text.push_str(&theme::foreground("muted", &line));
            }
            text.push('\n');
        }
        if panel.tasks.len() > VISIBLE_TASKS {
            text.push_str(&theme::foreground(
                "muted",
                &format!("  ({}/{})\n", panel.selected + 1, panel.tasks.len()),
            ));
        }
    }
    if panel.loading && !panel.tasks.is_empty() {
        text.push_str(&theme::foreground("muted", "  Refreshing…\n"));
    }
    text.push_str(&theme::foreground(
        "muted",
        "  Read-only · no submit, abort, or signal actions\n",
    ));
    text
}

fn legacy_render_goal_panel(app: &App) -> String {
    goal_panel_lines(app).join("\n")
}

fn legacy_render_todos_panel(app: &App) -> String {
    let items = app.todo_state.items();
    let completed = items
        .iter()
        .filter(|item| item.status == TodoStatus::Completed)
        .count();
    let mut lines = vec![format!(
        "{} {}  {completed}/{} completed",
        theme::foreground("dim", "•"),
        theme::foreground("text", "Plan"),
        items.len()
    )];
    if items.is_empty() {
        lines.push(format!(
            "  {} (no steps provided)",
            theme::foreground("dim", "└")
        ));
    } else {
        for (index, item) in items.iter().enumerate() {
            lines.push(plan_step_line(index == 0, item));
        }
    }
    lines.join("\n")
}

fn legacy_render_access_panel(panel: &AccessPanel) -> String {
    let row = |token: &str, text: &str| theme::styled(Some(token), Some("toolPendingBg"), text);
    let mut text = format!(
        "{}\n{}\n\n",
        row("accent", "── Server access and sharing ──"),
        row(
            "text",
            &format!("Session: {}", sanitize_terminal_text(&panel.session_id))
        )
    );
    match &panel.identity {
        RemoteAccess::Paired { device_id } => {
            text.push_str(&format!(
                "{}\n{}\n",
                row("text", "Identity: paired LAN device"),
                row(
                    "text",
                    &format!("Device ID: {}", sanitize_terminal_text(device_id))
                )
            ));
        }
        RemoteAccess::Owner => {
            text.push_str(&format!(
                "{}\n\n{}\n",
                row("text", "Identity: server owner"),
                row("accent", "Active sharing grants:")
            ));
            if panel.grants.is_empty() {
                text.push_str(&format!("{}\n", row("muted", "  (none)")));
            } else {
                for (index, grant) in panel.grants.iter().enumerate() {
                    let marker = if index == panel.selected { "›" } else { " " };
                    let token = if index == panel.selected {
                        "text"
                    } else {
                        "muted"
                    };
                    let expires_at = grant
                        .expires_at_ms
                        .map_or_else(|| "never".to_owned(), crate::panels::format_unix_ms);
                    text.push_str(&format!(
                        "{}\n",
                        row(
                            token,
                            &format!(
                                "{marker} {} · grant {} · created {} · expires {expires_at}",
                                grant.permission,
                                sanitize_terminal_text(&grant.grant_id),
                                crate::panels::format_unix_ms(grant.created_at_ms)
                            )
                        )
                    ));
                }
            }
            text.push_str(&format!(
                "\n{}\n",
                row(
                    "muted",
                    "View grants can read this session. Full grants can send prompts and control it."
                )
            ));
        }
        RemoteAccess::Grant {
            grant_id,
            session_id,
            permission,
            expires_at_ms,
        } => {
            text.push_str(&format!(
                "{}\n",
                row("text", "Identity: guest bearer grant")
            ));
            text.push_str(&format!(
                "{}\n",
                row("text", &format!("Permission: {permission}"))
            ));
            text.push_str(&format!(
                "{}\n{}\n",
                row(
                    "text",
                    &format!("Grant ID: {}", sanitize_terminal_text(grant_id))
                ),
                row(
                    "text",
                    &format!("Session: {}", sanitize_terminal_text(session_id))
                )
            ));
            if let Some(expires_at_ms) = expires_at_ms {
                text.push_str(&format!(
                    "{}\n",
                    row(
                        "text",
                        &format!(
                            "Expires at: {}",
                            crate::panels::format_unix_ms(*expires_at_ms)
                        )
                    )
                ));
            } else {
                text.push_str(&format!("{}\n", row("text", "Expires: never")));
            }
            text.push_str(&format!(
                "{}\n",
                row("muted", "This token applies to this session only.")
            ));
        }
    }
    if let Some(created) = &panel.created_token {
        text.push_str(&format!(
            "\n{}\n{}\n\n{}\n",
            row(
                "accent",
                &format!(
                    "── New {} bearer token · shown once ──",
                    created.grant.permission
                )
            ),
            row("text", &sanitize_terminal_text(&created.bearer_token)),
            row(
                "muted",
                "Copy or record it now; the server cannot retrieve it later."
            )
        ));
    }
    if let Some(AccessConfirmation::Revoke(grant_id)) = &panel.confirmation {
        text.push_str(&format!(
            "\n{}\n",
            row(
                "warning",
                &format!(
                    "Confirm revocation of grant {}? Press y to revoke or n to cancel.",
                    sanitize_terminal_text(grant_id)
                )
            )
        ));
    }
    text
}

/// The widths every panel oracle compares at.
const PANEL_WIDTHS: [usize; 3] = [40, 80, 120];

/// The rows a panel, preview or login body hands to the transcript: the body wrapped the way
/// `draw` wraps it before the overlay is appended.
fn panel_rows(lines: &[Line<'static>], width: usize) -> Vec<Line<'static>> {
    text::wrap_ansi(&text::to_ansi(lines), width)
}

fn durable_detail(
    entries: Vec<RemoteDurableEntry>,
    next_after: Option<i64>,
    loading: bool,
) -> DurableTaskDetail {
    DurableTaskDetail {
        task: durable_task(7),
        entries,
        next_after,
        loading,
    }
}

fn durable_panel_fixtures() -> Vec<(&'static str, DurablePanel)> {
    let list = |tasks: Vec<RemoteDurableTask>, selected: usize, loading: bool| DurablePanel {
        tasks,
        selected,
        loading,
        detail: None,
    };
    let detail =
        |entries: Vec<RemoteDurableEntry>, next_after: Option<i64>, loading: bool| DurablePanel {
            tasks: Vec::new(),
            selected: 0,
            loading: false,
            detail: Some(durable_detail(entries, next_after, loading)),
        };
    vec![
        ("loading list", list(Vec::new(), 0, true)),
        ("empty list", list(Vec::new(), 0, false)),
        (
            "task list",
            list((1..=3).map(durable_task).collect(), 1, false),
        ),
        (
            "paged list while refreshing",
            list((1..=14).map(durable_task).collect(), 12, true),
        ),
        (
            "detail loading its first page",
            detail(Vec::new(), None, true),
        ),
        (
            "detail with a next page",
            detail(vec![durable_entry(11), durable_entry(12)], Some(12), false),
        ),
        (
            "detail at the end of the transcript",
            detail(vec![durable_entry(11)], None, false),
        ),
        (
            "detail loading the next page",
            detail(vec![durable_entry(11), durable_entry(12)], Some(12), true),
        ),
    ]
}

fn access_panel_for(identity: RemoteAccess) -> AccessPanel {
    AccessPanel {
        identity,
        session_id: "session-1".to_owned(),
        grants: Vec::new(),
        selected: 0,
        created_token: None,
        confirmation: None,
        status: "access".to_owned(),
    }
}

fn session_grant(
    grant_id: &str,
    permission: RemoteGrantPermission,
    expires_at_ms: Option<u64>,
) -> RemoteSessionGrant {
    RemoteSessionGrant {
        grant_id: grant_id.to_owned(),
        session_id: "session-1".to_owned(),
        permission,
        created_at_ms: 1_700_000_000_000,
        revoked_at_ms: None,
        expires_at_ms,
    }
}

fn guest_access(expires_at_ms: Option<u64>) -> RemoteAccess {
    RemoteAccess::Grant {
        grant_id: "grant-1".to_owned(),
        session_id: "session-1".to_owned(),
        permission: RemoteGrantPermission::View,
        expires_at_ms,
    }
}

fn access_panel_fixtures() -> Vec<(&'static str, AccessPanel)> {
    let mut with_grants = access_panel_for(RemoteAccess::Owner);
    with_grants.grants = vec![
        session_grant("grant-1", RemoteGrantPermission::View, None),
        session_grant(
            "grant-2",
            RemoteGrantPermission::Full,
            Some(1_700_003_600_000),
        ),
    ];
    with_grants.selected = 1;

    let mut created = access_panel_for(RemoteAccess::Owner);
    created.grants = with_grants.grants.clone();
    created.created_token = Some(RemoteCreatedGrant {
        grant: session_grant(
            "grant-3",
            RemoteGrantPermission::View,
            Some(1_700_007_200_000),
        ),
        bearer_token: "vanora-grant-token-3".to_owned(),
    });

    let mut revoking = access_panel_for(guest_access(None));
    revoking.confirmation = Some(AccessConfirmation::Revoke("grant-1".to_owned()));

    vec![
        (
            "owner without grants",
            access_panel_for(RemoteAccess::Owner),
        ),
        ("owner with grants", with_grants),
        ("owner with a new token", created),
        ("guest without expiry", access_panel_for(guest_access(None))),
        (
            "guest with expiry",
            access_panel_for(guest_access(Some(1_700_003_600_000))),
        ),
        ("guest revoking a grant", revoking),
    ]
}

fn goal_panel_fixtures() -> Vec<(&'static str, App)> {
    let mut paused = test_app_with_active_goal();
    paused
        .goal_state
        .execute(&json!({"action": "pause"}))
        .expect("pause the goal");
    let mut completed = test_app_with_active_goal();
    completed
        .goal_state
        .execute(&json!({
            "action": "complete",
            "summary": "Panels converted",
            "evidence": "cargo test -p vanora-tui passes",
        }))
        .expect("complete the goal");
    vec![
        ("without a goal", test_app()),
        ("active goal", test_app_with_active_goal()),
        ("paused goal", paused),
        ("completed goal", completed),
    ]
}

fn app_with_todos(count: usize) -> App {
    let mut app = test_app();
    if count == 0 {
        return app;
    }
    // Only one step may be in progress; the rest cycle through the other states.
    let todos = (0..count)
        .map(|index| {
            let status = if index == 1 {
                "in_progress"
            } else if index > 0 && index % 4 == 0 {
                "completed"
            } else if index > 0 && index % 5 == 0 {
                "blocked"
            } else {
                "pending"
            };
            let details = (index == 1).then_some("needs a review");
            json!({"title": format!("plan step {index}"), "status": status, "details": details})
        })
        .collect::<Vec<_>>();
    app.todo_state
        .execute(&json!({ "todos": todos }))
        .expect("replace the plan steps");
    app
}

fn todos_panel_fixtures() -> Vec<(&'static str, App)> {
    let mut scrolled = app_with_todos(12);
    scrolled.todos_scroll_from_bottom = 4;
    vec![
        ("no steps", test_app()),
        ("one step", app_with_todos(1)),
        ("many steps", app_with_todos(12)),
        ("many steps scrolled", scrolled),
    ]
}

fn preview_png_base64(width: u32, height: u32) -> String {
    use image::ImageEncoder;
    let mut buffer = image::RgbaImage::new(width, height);
    for (x, y, pixel) in buffer.enumerate_pixels_mut() {
        *pixel = image::Rgba([(x * 7) as u8, (y * 11) as u8, 128, 255]);
    }
    let mut bytes = Vec::new();
    image::codecs::png::PngEncoder::new(&mut bytes)
        .write_image(
            buffer.as_raw(),
            width,
            height,
            image::ExtendedColorType::Rgba8,
        )
        .expect("encode test png");
    STANDARD.encode(bytes)
}

fn image_preview_fixtures() -> Vec<(&'static str, Value)> {
    vec![
        (
            "single pixel",
            json!({"type": "image", "mimeType": "image/png", "data": preview_png_base64(1, 1)}),
        ),
        (
            "small thumbnail",
            json!({"type": "image", "mimeType": "image/png", "data": preview_png_base64(6, 4)}),
        ),
        (
            "odd thumbnail height",
            json!({"type": "image", "mimeType": "image/png", "data": preview_png_base64(12, 5)}),
        ),
        (
            "wide source",
            json!({"type": "image", "mimeType": "image/png", "data": preview_png_base64(120, 9)}),
        ),
        (
            "tall source",
            json!({"type": "image", "mimeType": "image/png", "data": preview_png_base64(12, 40)}),
        ),
        (
            "thumbnail sized source",
            json!({"type": "image", "mimeType": "image/png", "data": preview_png_base64(36, 18)}),
        ),
        (
            "snake case mime type",
            json!({"type": "image", "mime_type": "image/png", "data": preview_png_base64(9, 7)}),
        ),
    ]
}

fn image_preview_notice_fixtures() -> Vec<(&'static str, Value)> {
    vec![
        (
            "missing mime type",
            json!({"type": "image", "data": "AAAA"}),
        ),
        (
            "unsupported format",
            json!({"type": "image", "mimeType": "image/tiff", "data": "AAAA"}),
        ),
        (
            "missing data",
            json!({"type": "image", "mimeType": "image/png"}),
        ),
        (
            "invalid base64",
            json!({"type": "image", "mimeType": "image/png", "data": "not base64!"}),
        ),
        (
            "undecodable png",
            json!({
                "type": "image",
                "mimeType": "image/png",
                "data": STANDARD.encode("not a png"),
            }),
        ),
    ]
}

#[test]
fn durable_panel_paints_the_same_cells_as_the_ansi_rows() {
    init_test_theme();
    let mut cases = 0;
    for (label, panel) in durable_panel_fixtures() {
        let legacy = legacy_render_durable_panel(&panel);
        for width in PANEL_WIDTHS {
            widgets::equivalence::assert_same_rows(
                &format!("durable {label} width {width}"),
                &panel_rows(&render_durable_panel(&panel), width),
                &wrap_text(&legacy, width),
                width as u16,
            );
            cases += 1;
        }
    }
    assert_eq!(cases, 8 * PANEL_WIDTHS.len());
}

#[test]
fn access_panel_paints_the_same_cells_as_the_ansi_rows() {
    init_test_theme();
    let mut cases = 0;
    for (label, panel) in access_panel_fixtures() {
        let legacy = legacy_render_access_panel(&panel);
        for width in PANEL_WIDTHS {
            widgets::equivalence::assert_same_rows(
                &format!("access {label} width {width}"),
                &panel_rows(&render_access_panel(&panel), width),
                &wrap_text(&legacy, width),
                width as u16,
            );
            cases += 1;
        }
    }
    assert_eq!(cases, 6 * PANEL_WIDTHS.len());
}

#[test]
fn goal_panel_paints_the_same_cells_as_the_ansi_rows() {
    init_test_theme();
    let mut cases = 0;
    for (label, app) in goal_panel_fixtures() {
        let legacy = legacy_render_goal_panel(&app);
        for width in PANEL_WIDTHS {
            widgets::equivalence::assert_same_rows(
                &format!("goal {label} width {width}"),
                &panel_rows(&render_goal_panel(&app), width),
                &wrap_text(&legacy, width),
                width as u16,
            );
            cases += 1;
        }
    }
    assert_eq!(cases, 4 * PANEL_WIDTHS.len());
}

#[test]
fn todos_panel_paints_the_same_cells_as_the_ansi_rows() {
    init_test_theme();
    let mut cases = 0;
    for (label, app) in todos_panel_fixtures() {
        let legacy = legacy_render_todos_panel(&app);
        for width in PANEL_WIDTHS {
            widgets::equivalence::assert_same_rows(
                &format!("todos {label} width {width}"),
                &panel_rows(&render_todos_panel(&app), width),
                &wrap_text(&legacy, width),
                width as u16,
            );
            cases += 1;
        }
    }
    assert_eq!(cases, 4 * PANEL_WIDTHS.len());
}

#[test]
fn image_preview_paints_the_same_cells_as_the_ansi_rows() {
    init_test_theme();
    let mut cases = 0;
    for (label, image) in image_preview_fixtures() {
        let legacy = legacy_render_image_preview(&image);
        for width in PANEL_WIDTHS {
            widgets::equivalence::assert_same_rows(
                &format!("preview {label} width {width}"),
                &panel_rows(&render_image_preview(&image), width),
                &wrap_text(&legacy, width),
                width as u16,
            );
            cases += 1;
        }
    }
    assert_eq!(cases, 7 * PANEL_WIDTHS.len());
}

#[test]
fn image_preview_notices_paint_the_same_cells_as_the_ansi_rows() {
    init_test_theme();
    let mut cases = 0;
    for (label, image) in image_preview_notice_fixtures() {
        let legacy = legacy_render_image_preview(&image);
        for width in PANEL_WIDTHS {
            widgets::equivalence::assert_same_rows(
                &format!("preview notice {label} width {width}"),
                &panel_rows(&render_image_preview(&image), width),
                &wrap_text(&legacy, width),
                width as u16,
            );
            cases += 1;
        }
    }
    assert_eq!(cases, 5 * PANEL_WIDTHS.len());
}

#[test]
fn panel_bodies_join_the_overlay_like_the_ansi_concatenation() {
    init_test_theme();
    // The overlay opens on the separator blank row and continues with an accent header, the
    // shape every picker block has.
    let legacy_overlay = format!(
        "\n{}  low\n",
        theme::foreground("accent", "── Thinking level ──")
    );
    let overlay = text::from_ansi(&legacy_overlay);
    let detail = DurablePanel {
        tasks: Vec::new(),
        selected: 0,
        loading: false,
        detail: Some(durable_detail(
            vec![durable_entry(11), durable_entry(12)],
            Some(12),
            false,
        )),
    };
    let mut access = access_panel_for(RemoteAccess::Owner);
    access.grants = vec![session_grant("grant-1", RemoteGrantPermission::View, None)];
    access.created_token = Some(RemoteCreatedGrant {
        grant: session_grant("grant-2", RemoteGrantPermission::Full, None),
        bearer_token: "token-2".to_owned(),
    });
    let cases = [
        (
            "durable detail",
            legacy_render_durable_panel(&detail),
            render_durable_panel(&detail),
        ),
        (
            "access owner with a new token",
            legacy_render_access_panel(&access),
            render_access_panel(&access),
        ),
    ];
    let mut cases_run = 0;
    for (label, legacy_body, body) in cases {
        for width in PANEL_WIDTHS {
            let expected = wrap_text(&format!("{legacy_body}{legacy_overlay}"), width);
            let joined = format!("{}{}", text::to_ansi(&body), text::to_ansi(&overlay));
            widgets::equivalence::assert_same_rows(
                &format!("{label} with overlay width {width}"),
                &text::wrap_ansi(&joined, width),
                &expected,
                width as u16,
            );
            cases_run += 1;
        }
    }
    assert_eq!(cases_run, 2 * PANEL_WIDTHS.len());
}
