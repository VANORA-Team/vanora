//! Contextual usage tips rendered beneath the working row while a turn runs.

use std::time::Instant;

use ratatui::{style::Modifier, text::Line};

use crate::{App, RunState, display_width, keymap, subagent_run_terminal, theme, widgets::text};

/// Seconds each tip stays on screen during a long-running turn before rotating.
pub(crate) const TIP_ROTATE_SECS: u64 = 20;

/// Prefix drawn in front of every working tip; `↳` aligns under `Working…`.
const TIP_INDENT: &str = "   ↳ ";
const TIP_LABEL: &str = "Tip: ";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pool {
    Subagents,
    Running,
    General,
}

#[derive(Clone, Copy, Debug, Default)]
struct TipFilter {
    local_only: bool,
    requires_write: bool,
    requires_host_access: bool,
}

impl TipFilter {
    const ANY: Self = Self {
        local_only: false,
        requires_write: false,
        requires_host_access: false,
    };
    const WRITE: Self = Self {
        local_only: false,
        requires_write: true,
        requires_host_access: false,
    };
    const LOCAL: Self = Self {
        local_only: true,
        requires_write: false,
        requires_host_access: false,
    };
    const LOCAL_WRITE: Self = Self {
        local_only: true,
        requires_write: true,
        requires_host_access: false,
    };
    const HOST: Self = Self {
        local_only: false,
        requires_write: false,
        requires_host_access: true,
    };
    const HOST_WRITE: Self = Self {
        local_only: false,
        requires_write: true,
        requires_host_access: true,
    };

    fn matches(self, local: bool, view_only: bool, session_grant: bool) -> bool {
        (!self.local_only || local)
            && (!self.requires_write || !view_only)
            && (!self.requires_host_access || !session_grant)
    }
}

#[derive(Clone, Copy)]
enum Seg {
    Text(&'static str),
    Code(&'static str),
    Key(&'static str),
}

struct TipSpec {
    pool: Pool,
    filter: TipFilter,
    segments: &'static [Seg],
}

use Pool::{General, Running, Subagents};
use Seg::{Code, Key, Text};

/// Complete 60-tip catalog across input, live steering, subagents, planning,
/// session branching, model controls, and sandbox/remote workflows.
static TIPS: &[TipSpec] = &[
    // --- Subagents, sidebar, and team sessions (10) ---
    TipSpec {
        pool: Subagents,
        filter: TipFilter::ANY,
        segments: &[
            Text("Press "),
            Code("ctrl+b"),
            Text(" (or "),
            Code("/sidebar"),
            Text(") to inspect and manage live subagents."),
        ],
    },
    TipSpec {
        pool: Subagents,
        filter: TipFilter::ANY,
        segments: &[
            Text("In "),
            Code("/sidebar"),
            Text(", press "),
            Code("space"),
            Text(" to preview an agent or "),
            Code("enter"),
            Text(" to open it."),
        ],
    },
    TipSpec {
        pool: Subagents,
        filter: TipFilter::WRITE,
        segments: &[
            Text("Select a running agent in "),
            Code("/sidebar"),
            Text(" and press "),
            Code("s"),
            Text(" to steer it live."),
        ],
    },
    TipSpec {
        pool: Subagents,
        filter: TipFilter::WRITE,
        segments: &[
            Text("Select a running agent in "),
            Code("/sidebar"),
            Text(" and press "),
            Code("f"),
            Text(" to queue follow-up."),
        ],
    },
    TipSpec {
        pool: Subagents,
        filter: TipFilter::WRITE,
        segments: &[
            Text("Press "),
            Code("x"),
            Text(" twice on a run in "),
            Code("/sidebar"),
            Text(" to stop it and keep branches."),
        ],
    },
    TipSpec {
        pool: Subagents,
        filter: TipFilter::ANY,
        segments: &[
            Text("On an agent page, step with "),
            Code("n"),
            Text("/"),
            Code("p"),
            Text(", fold all with "),
            Code("e"),
            Text(", switch with "),
            Code("["),
            Text("/"),
            Code("]"),
            Text("."),
        ],
    },
    TipSpec {
        pool: Subagents,
        filter: TipFilter::ANY,
        segments: &[
            Text("Click "),
            Code("⧉"),
            Text(" on the status band while closed to focus the Agents list."),
        ],
    },
    TipSpec {
        pool: Subagents,
        filter: TipFilter::LOCAL_WRITE,
        segments: &[
            Text("Use "),
            Code("/role-models"),
            Text(" to set dedicated models per subagent role."),
        ],
    },
    TipSpec {
        pool: Subagents,
        filter: TipFilter::ANY,
        segments: &[
            Text("Define custom subagent roles and tools in "),
            Code(".vanora/agents/*.toml"),
            Text("."),
        ],
    },
    TipSpec {
        pool: Subagents,
        filter: TipFilter::HOST_WRITE,
        segments: &[
            Text("Use "),
            Code("/team join"),
            Text(" to share a task board and mail across sessions."),
        ],
    },
    // --- Active turn steering, queue, and live inspection (12) ---
    TipSpec {
        pool: Running,
        filter: TipFilter::LOCAL_WRITE,
        segments: &[
            Text("Use "),
            Code("/btw <question>"),
            Text(" to ask a side question mid-run out of context."),
        ],
    },
    TipSpec {
        pool: Running,
        filter: TipFilter::WRITE,
        segments: &[
            Text("Send a message while running (or "),
            Code("/steer"),
            Text(") to redirect the next turn."),
        ],
    },
    TipSpec {
        pool: Running,
        filter: TipFilter::WRITE,
        segments: &[
            Text("Press "),
            Key(keymap::MESSAGE_FOLLOW_UP),
            Text(" (or "),
            Code("/follow-up"),
            Text(") to queue work after this turn."),
        ],
    },
    TipSpec {
        pool: Running,
        filter: TipFilter::WRITE,
        segments: &[
            Text("Press "),
            Key(keymap::MESSAGE_DEQUEUE),
            Text(" to pull queued messages back into the editor."),
        ],
    },
    TipSpec {
        pool: Running,
        filter: TipFilter::ANY,
        segments: &[
            Text("Press "),
            Key(keymap::APP_INTERRUPT),
            Text(" to stop the turn (or close an open "),
            Code("/btw"),
            Text(" card)."),
        ],
    },
    TipSpec {
        pool: Running,
        filter: TipFilter::WRITE,
        segments: &[
            Text("Set Steering and Follow-up delivery modes anytime in "),
            Code("/settings"),
            Text("."),
        ],
    },
    TipSpec {
        pool: Running,
        filter: TipFilter::ANY,
        segments: &[
            Text("Press "),
            Key(keymap::ALT_SCREEN_SEARCH),
            Text(" (or "),
            Code("/find"),
            Text(") to search this conversation live."),
        ],
    },
    TipSpec {
        pool: Running,
        filter: TipFilter::HOST,
        segments: &[
            Text("Press "),
            Key(keymap::HISTORY_SEARCH),
            Text(" (or "),
            Code("/search"),
            Text(") to search saved project chats."),
        ],
    },
    TipSpec {
        pool: Running,
        filter: TipFilter::ANY,
        segments: &[
            Text("Press "),
            Key(keymap::TOOLS_EXPAND),
            Text(" to expand or fold tool outputs and summaries."),
        ],
    },
    TipSpec {
        pool: Running,
        filter: TipFilter::ANY,
        segments: &[
            Text("Press "),
            Key(keymap::THINKING_TOGGLE),
            Text(" to show or hide model reasoning blocks."),
        ],
    },
    TipSpec {
        pool: Running,
        filter: TipFilter::ANY,
        segments: &[
            Text("Jump prompts "),
            Key(keymap::ALT_SCREEN_PREVIOUS_PROMPT),
            Text("/"),
            Key(keymap::ALT_SCREEN_NEXT_PROMPT),
            Text("; ends "),
            Key(keymap::ALT_SCREEN_TOP),
            Text("/"),
            Key(keymap::ALT_SCREEN_BOTTOM),
            Text("."),
        ],
    },
    TipSpec {
        pool: Running,
        filter: TipFilter::ANY,
        segments: &[
            Text("Press "),
            Key(keymap::PROGRESS_TOGGLE),
            Text(" to fold plan steps, or run "),
            Code("/todos"),
            Text(" to view them."),
        ],
    },
    // --- Input, @ mentions, shell bang, planning, history, models, remote (38) ---
    TipSpec {
        pool: General,
        filter: TipFilter::WRITE,
        segments: &[
            Text("Type "),
            Code("@"),
            Text(" to fuzzy-attach files, or "),
            Code("@\"spaced path\""),
            Text(" for spaces."),
        ],
    },
    TipSpec {
        pool: General,
        filter: TipFilter::LOCAL_WRITE,
        segments: &[
            Text("Prefix with "),
            Code("!cmd"),
            Text(" to run a shell command and add output to context."),
        ],
    },
    TipSpec {
        pool: General,
        filter: TipFilter::LOCAL_WRITE,
        segments: &[
            Text("Prefix with "),
            Code("!!cmd"),
            Text(" to run a shell command out of model context."),
        ],
    },
    TipSpec {
        pool: General,
        filter: TipFilter::WRITE,
        segments: &[
            Text("Press "),
            Key(keymap::INPUT_NEW_LINE),
            Text(" for a newline in the prompt, or "),
            Key(keymap::INPUT_SUBMIT),
            Text(" to send."),
        ],
    },
    TipSpec {
        pool: General,
        filter: TipFilter::LOCAL_WRITE,
        segments: &[
            Text("Press "),
            Key(keymap::EDITOR_EXTERNAL),
            Text(" to write or edit a long prompt in "),
            Code("$EDITOR"),
            Text("."),
        ],
    },
    TipSpec {
        pool: General,
        filter: TipFilter::WRITE,
        segments: &[
            Text("Press "),
            Key(keymap::CLIPBOARD_PASTE_IMAGE),
            Text(" to paste an image, or run "),
            Code("/image <path>"),
            Text("."),
        ],
    },
    TipSpec {
        pool: General,
        filter: TipFilter::WRITE,
        segments: &[
            Text("Press "),
            Key(keymap::INPUT_COPY),
            Text(" to copy your entire current prompt draft."),
        ],
    },
    TipSpec {
        pool: General,
        filter: TipFilter::WRITE,
        segments: &[
            Text("After "),
            Code("ctrl+w"),
            Text("/"),
            Code("ctrl+u"),
            Text("/"),
            Code("ctrl+k"),
            Text(", yank with "),
            Key(keymap::EDITOR_YANK),
            Text(" and cycle "),
            Key(keymap::EDITOR_YANK_POP),
            Text("."),
        ],
    },
    TipSpec {
        pool: General,
        filter: TipFilter::ANY,
        segments: &[
            Text("Type "),
            Code("/"),
            Text(" to browse commands and skills, or run "),
            Code("/help [command]"),
            Text("."),
        ],
    },
    TipSpec {
        pool: General,
        filter: TipFilter::LOCAL,
        segments: &[
            Text("Press "),
            Key(keymap::SUSPEND),
            Text(" to suspend to your shell and run "),
            Code("fg"),
            Text(" to return."),
        ],
    },
    TipSpec {
        pool: General,
        filter: TipFilter::WRITE,
        segments: &[
            Text("Run "),
            Code("/plan on"),
            Text(" to explore read-only and approve a plan before edits."),
        ],
    },
    TipSpec {
        pool: General,
        filter: TipFilter::WRITE,
        segments: &[
            Text("Use "),
            Code("/goal <objective>"),
            Text(" to drive an outcome until checks pass."),
        ],
    },
    TipSpec {
        pool: General,
        filter: TipFilter::WRITE,
        segments: &[
            Text("Run "),
            Code("/undo"),
            Text(" to revert the last turn and its file edits, or "),
            Code("/redo"),
            Text("."),
        ],
    },
    TipSpec {
        pool: General,
        filter: TipFilter::WRITE,
        segments: &[
            Text("Run "),
            Code("/init"),
            Text(" in a repo to draft a tailored "),
            Code("AGENTS.md"),
            Text(" guide."),
        ],
    },
    TipSpec {
        pool: General,
        filter: TipFilter::WRITE,
        segments: &[
            Text("Run "),
            Code("/reload"),
            Text(" to hot-reload "),
            Code("AGENTS.md"),
            Text(", skills, prompts, and keys."),
        ],
    },
    TipSpec {
        pool: General,
        filter: TipFilter::WRITE,
        segments: &[
            Text("Map unfamiliar code with "),
            Code("explorer"),
            Text(" first, then fan out "),
            Code("worker"),
            Text("s."),
        ],
    },
    TipSpec {
        pool: General,
        filter: TipFilter::ANY,
        segments: &[
            Text("Double-tap "),
            Code("esc"),
            Text(" in an empty editor to open "),
            Code("/tree"),
            Text(" (configurable)."),
        ],
    },
    TipSpec {
        pool: General,
        filter: TipFilter::ANY,
        segments: &[
            Text("In "),
            Code("/tree"),
            Text(", filter tools with "),
            Code("ctrl+t"),
            Text(", user-only "),
            Code("ctrl+u"),
            Text(", label "),
            Code("shift+l"),
            Text("."),
        ],
    },
    TipSpec {
        pool: General,
        filter: TipFilter::WRITE,
        segments: &[
            Text("Use "),
            Code("/fork"),
            Text(" to branch a new tab from any earlier user message."),
        ],
    },
    TipSpec {
        pool: General,
        filter: TipFilter::WRITE,
        segments: &[
            Text("Use "),
            Code("/clone"),
            Text(" to duplicate the current conversation into a new tab."),
        ],
    },
    TipSpec {
        pool: General,
        filter: TipFilter::ANY,
        segments: &[
            Text("Tabs: "),
            Key(keymap::TAB_NEW),
            Text(" ("),
            Code("/new"),
            Text("), "),
            Key(keymap::TAB_NEXT),
            Text("/"),
            Key(keymap::TAB_PREVIOUS),
            Text(", "),
            Key(keymap::TAB_CLOSE),
            Text("."),
        ],
    },
    TipSpec {
        pool: General,
        filter: TipFilter::ANY,
        segments: &[
            Text("Use "),
            Code("/resume"),
            Text(" to reopen sessions; filter named "),
            Code("ctrl+n"),
            Text(", sort "),
            Code("ctrl+s"),
            Text("."),
        ],
    },
    TipSpec {
        pool: General,
        filter: TipFilter::WRITE,
        segments: &[
            Text("Name threads with "),
            Code("/rename [name]"),
            Text(" to show them above the band."),
        ],
    },
    TipSpec {
        pool: General,
        filter: TipFilter::ANY,
        segments: &[
            Text("Export chats as HTML or JSONL with "),
            Code("/export"),
            Text(", "),
            Code("/import"),
            Text(", or "),
            Code("/share"),
            Text("."),
        ],
    },
    TipSpec {
        pool: General,
        filter: TipFilter::ANY,
        segments: &[
            Text("Press "),
            Key(keymap::THINKING_CYCLE),
            Text(" (or "),
            Code("/thinking"),
            Text(") to cycle reasoning effort."),
        ],
    },
    TipSpec {
        pool: General,
        filter: TipFilter::ANY,
        segments: &[
            Text("Press "),
            Key(keymap::MODEL_SELECT),
            Text(" ("),
            Code("/model"),
            Text(") or click the band's model to switch."),
        ],
    },
    TipSpec {
        pool: General,
        filter: TipFilter::ANY,
        segments: &[
            Text("Pick favorite models in "),
            Code("/scoped-models"),
            Text(", then cycle with "),
            Key(keymap::MODEL_CYCLE_FORWARD),
            Text("."),
        ],
    },
    TipSpec {
        pool: General,
        filter: TipFilter::ANY,
        segments: &[
            Text("Run "),
            Code("/compact [focus]"),
            Text(" or click "),
            Code("⟲"),
            Text(" on the gauge to summarize."),
        ],
    },
    TipSpec {
        pool: General,
        filter: TipFilter::ANY,
        segments: &[
            Text("Click the band's cache rate (or "),
            Code("/session"),
            Text(") for token and cost stats."),
        ],
    },
    TipSpec {
        pool: General,
        filter: TipFilter::ANY,
        segments: &[Text(
            "Click the path segment on the status band to copy the directory.",
        )],
    },
    TipSpec {
        pool: General,
        filter: TipFilter::ANY,
        segments: &[
            Text("Press "),
            Key(keymap::MESSAGE_COPY),
            Text(" ("),
            Code("/copy"),
            Text(") to copy the last reply; drag-select copies too."),
        ],
    },
    TipSpec {
        pool: General,
        filter: TipFilter::HOST,
        segments: &[
            Text("Press "),
            Key(keymap::ACCESS_TOGGLE),
            Text(" (or "),
            Code("/permissions"),
            Text(") to switch permission presets."),
        ],
    },
    TipSpec {
        pool: General,
        filter: TipFilter::HOST,
        segments: &[
            Text("Use "),
            Code("/sandbox status"),
            Text(" to inspect confinement or "),
            Code("/sandbox suggest"),
            Text("."),
        ],
    },
    TipSpec {
        pool: General,
        filter: TipFilter::ANY,
        segments: &[
            Text("Use "),
            Code("/remote"),
            Text(" to host or pair, "),
            Code("/host"),
            Text(" to open repos, and "),
            Code("/host-task"),
            Text("."),
        ],
    },
    TipSpec {
        pool: General,
        filter: TipFilter::WRITE,
        segments: &[
            Text("Run "),
            Code("/im"),
            Text(" to connect Telegram, Discord, Feishu/Lark, or WeCom."),
        ],
    },
    TipSpec {
        pool: General,
        filter: TipFilter::LOCAL_WRITE,
        segments: &[
            Text("Run "),
            Code("/role-models [role]"),
            Text(" to assign models per subagent role."),
        ],
    },
    TipSpec {
        pool: General,
        filter: TipFilter::ANY,
        segments: &[
            Text("Run "),
            Code("/hotkeys"),
            Text(" anytime to view every active keyboard shortcut."),
        ],
    },
    TipSpec {
        pool: General,
        filter: TipFilter::ANY,
        segments: &[
            Text("Switch themes with "),
            Code("/theme"),
            Text(", or remap shortcuts in "),
            Code("keybindings.json"),
            Text("."),
        ],
    },
];

fn render_tip_line(
    spec: &TipSpec,
    keymap: &keymap::Keymap,
    max_width: usize,
) -> Option<Line<'static>> {
    let prose = theme::fg("dim").add_modifier(Modifier::ITALIC);
    let highlight = theme::fg("muted");
    let mut spans = vec![
        text::span(theme::fg("dim"), TIP_INDENT),
        text::span(highlight, TIP_LABEL),
    ];
    let mut total_width = display_width(TIP_INDENT) + display_width(TIP_LABEL);
    for segment in spec.segments {
        match segment {
            Seg::Text(value) => {
                total_width += display_width(value);
                spans.push(text::span(prose, *value));
            }
            Seg::Code(value) => {
                total_width += display_width(value);
                spans.push(text::span(highlight, *value));
            }
            Seg::Key(action) => {
                let key = keymap.action_keys(action).first()?.to_lowercase();
                total_width += display_width(&key);
                spans.push(text::span(highlight, key));
            }
        }
        if total_width > max_width {
            return None;
        }
    }
    Some(text::line(spans))
}

/// Render the contextual `↳ Tip: …` row beneath `Working…` while a turn runs.
///
/// Returns `None` when tips are disabled, the tab is not actively running a
/// model turn, or the terminal is too narrow to fit a complete tip cleanly.
pub(crate) fn working_tip_row(app: &App, width: usize, now: Instant) -> Option<Line<'static>> {
    if !app.show_tips || app.state != RunState::Running || app.manual_compaction_pending {
        return None;
    }
    if width < 40 {
        return None;
    }
    let local = app.remote_access.is_none();
    let view_only = app.is_view_only();
    let session_grant = app
        .remote_access
        .as_ref()
        .is_some_and(|access| access.session_id().is_some());
    let active_subagents = app
        .subagent_runs
        .iter()
        .any(|run| !subagent_run_terminal(run.status));
    let elapsed = app
        .working_since
        .map_or(0, |since| now.saturating_duration_since(since).as_secs());
    let step = usize::try_from(elapsed / TIP_ROTATE_SECS).unwrap_or(usize::MAX);
    let selector = app.tip_seed.wrapping_add(step);
    let keymap = app.keymap.current();

    let preferred_pool = if active_subagents && step % 3 != 2 {
        Some(Pool::Subagents)
    } else if !active_subagents && selector.is_multiple_of(2) {
        Some(Pool::Running)
    } else {
        None
    };

    if let Some(pool) = preferred_pool {
        let prioritized = TIPS
            .iter()
            .filter(|spec| {
                spec.pool == pool && spec.filter.matches(local, view_only, session_grant)
            })
            .filter_map(|spec| render_tip_line(spec, &keymap, width))
            .collect::<Vec<_>>();
        if !prioritized.is_empty() {
            return Some(prioritized[selector % prioritized.len()].clone());
        }
    }

    let all = TIPS
        .iter()
        .filter(|spec| spec.filter.matches(local, view_only, session_grant))
        .filter_map(|spec| render_tip_line(spec, &keymap, width))
        .collect::<Vec<_>>();
    if all.is_empty() {
        return None;
    }
    Some(all[selector % all.len()].clone())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::widgets::{equivalence::test_app, init_test_theme};

    #[test]
    fn catalog_contains_sixty_tips_and_every_tip_fits_eighty_columns() {
        init_test_theme();
        assert_eq!(TIPS.len(), 60);
        let app = test_app();
        let keymap = app.keymap.current();
        for (index, spec) in TIPS.iter().enumerate() {
            if cfg!(windows)
                && spec
                    .segments
                    .iter()
                    .any(|seg| matches!(seg, Seg::Key(keymap::SUSPEND)))
            {
                assert!(render_tip_line(spec, &keymap, 78).is_none());
                continue;
            }
            let line = render_tip_line(spec, &keymap, 78)
                .unwrap_or_else(|| panic!("tip #{index} exceeded 78 columns or had unbound key"));
            let rendered = crate::line_text(&line);
            assert!(
                rendered.starts_with("   ↳ Tip: "),
                "tip #{index}: {rendered:?}"
            );
            assert!(
                !super::super::status_line::SPINNER
                    .iter()
                    .any(|spinner| rendered.contains(spinner)),
                "tip #{index} must not include spinner glyphs: {rendered:?}"
            );
        }
    }

    #[test]
    fn working_tip_is_shown_only_while_running_and_enabled() {
        init_test_theme();
        let now = Instant::now();
        let mut app = test_app();
        assert!(
            working_tip_row(&app, 100, now).is_none(),
            "idle shows no tip"
        );

        app.state = RunState::Running;
        let line = working_tip_row(&app, 100, now).expect("running shows a tip");
        assert!(crate::line_text(&line).starts_with("   ↳ Tip: "));

        app.show_tips = false;
        assert!(working_tip_row(&app, 100, now).is_none());

        app.show_tips = true;
        assert!(
            working_tip_row(&app, 30, now).is_none(),
            "narrow widths omit the tip instead of truncating mid-sentence"
        );
    }

    #[test]
    fn working_tip_prioritizes_subagents_and_rotates_on_interval() {
        init_test_theme();
        let start = Instant::now();
        let mut app = test_app();
        app.state = RunState::Running;
        app.working_since = Some(start);
        app.subagent_runs
            .push(vanora_core::BackgroundSubagentSnapshot {
                task_id: "subagent-1".to_owned(),
                parent_session_id: None,
                kind: vanora_core::BackgroundSubagentKind::Single,
                status: vanora_core::BackgroundSubagentStatus::Running,
                started_at_ms: 0,
                ended_at_ms: None,
                output: None,
                error: None,
                origin: None,
                steps: Vec::new(),
            });

        let first = crate::line_text(&working_tip_row(&app, 100, start).unwrap());
        let after_5s =
            crate::line_text(&working_tip_row(&app, 100, start + Duration::from_secs(5)).unwrap());
        let after_20s = crate::line_text(
            &working_tip_row(&app, 100, start + Duration::from_secs(TIP_ROTATE_SECS)).unwrap(),
        );
        assert_eq!(first, after_5s, "steady within the 20s window");
        assert_ne!(first, after_20s, "rotates after 20s");
        assert!(
            first.contains("/sidebar") || first.contains("subagent") || first.contains("Agents"),
            "active subagent run prioritizes subagent tips: {first:?}"
        );
    }
}
