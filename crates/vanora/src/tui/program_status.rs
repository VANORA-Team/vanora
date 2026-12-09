//! Out-of-band terminal state: the OSC 7501 program status, the OSC 9;4
//! progress indicator, and the window title.
//!
//! A terminal that implements the program status protocol shows whether the
//! agent is working, blocked on the user, done, or failed, which is what tmux
//! status lines and terminal tab titles otherwise cannot tell. The reports use
//! the wire format of pi's `program-status-reporter`: `state` and `app` pairs,
//! `kind` for a blocked dialog, and one base64 encoded `msg` line.
//!
//! Nothing here draws: the sequences are terminal state, not frame content, so
//! they can be written next to a ratatui frame without touching its buffer.

use std::time::{SystemTime, UNIX_EPOCH};

use base64::{Engine as _, engine::general_purpose::STANDARD};

/// Program name reported as the `app` pair.
const PROGRAM_NAME: &str = "vanora";

/// Removes a status reported earlier, for example while the terminal is not ours.
const CLEAR_SEQUENCE: &str = "\x1b]7501;state=clear\x1b\\";

/// An empty OSC 0, which lets the shell title the window again with its next prompt.
const DEFAULT_TITLE_SEQUENCE: &str = "\x1b]0;\x07";

/// Shows the terminal's indeterminate progress indicator while a run is active.
const PROGRESS_ACTIVE_SEQUENCE: &str = "\x1b]9;4;3\x07";

/// Clears an indicator shown by [`PROGRESS_ACTIVE_SEQUENCE`].
const PROGRESS_CLEAR_SEQUENCE: &str = "\x1b]9;4;0\x07";

/// The OSC 9;4 sequence for an active or a settled run. Terminals that do not
/// implement the progress protocol ignore it.
pub(crate) fn progress_sequence(active: bool) -> &'static str {
    if active {
        PROGRESS_ACTIVE_SEQUENCE
    } else {
        PROGRESS_CLEAR_SEQUENCE
    }
}

/// Terminals discard reports whose text contains control characters, so a
/// message is flattened to one line. The protocol caps the decoded text at
/// 2 KiB, which keeps its base64 form inside the encoded limit.
const MAX_MESSAGE_BYTES: usize = 2048;

/// The state a terminal shows for the program.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ProgramState {
    Idle,
    Working,
    Blocked,
    Done,
    Error,
}

impl ProgramState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Working => "working",
            Self::Blocked => "blocked",
            Self::Done => "done",
            Self::Error => "error",
        }
    }
}

/// What a blocked program waits for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum BlockedKind {
    Permission,
    Question,
    Login,
}

impl BlockedKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Permission => "permission",
            Self::Question => "question",
            Self::Login => "login",
        }
    }
}

/// One report: what the agent is doing, plus the one line shown with it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ProgramStatus {
    state: ProgramState,
    kind: Option<BlockedKind>,
    message: Option<String>,
}

impl ProgramStatus {
    fn new(state: ProgramState, kind: Option<BlockedKind>, message: Option<&str>) -> Self {
        Self {
            state,
            kind,
            message: message.map(one_line).filter(|text| !text.is_empty()),
        }
    }

    /// Nothing runs and the last run left nothing to report.
    pub(crate) fn idle() -> Self {
        Self::new(ProgramState::Idle, None, None)
    }

    /// A run or a compaction is active. `message` labels it with the session name.
    pub(crate) fn working(message: Option<&str>) -> Self {
        Self::new(ProgramState::Working, None, message)
    }

    /// A dialog waits for the user. `message` is the dialog title.
    pub(crate) fn blocked(kind: BlockedKind, message: Option<&str>) -> Self {
        Self::new(ProgramState::Blocked, Some(kind), message)
    }

    /// The last run settled successfully.
    pub(crate) fn done(message: Option<&str>) -> Self {
        Self::new(ProgramState::Done, None, message)
    }

    /// The last run settled with `message` as the first line of its error.
    pub(crate) fn error(message: Option<&str>) -> Self {
        Self::new(ProgramState::Error, None, message)
    }

    /// The OSC 7501 report: `state`, `app`, then `kind` for a blocked dialog and
    /// the base64 encoded `msg` line.
    fn sequence(&self) -> String {
        let mut body = format!("state={}:app={PROGRAM_NAME}", self.state.as_str());
        if self.state == ProgramState::Blocked
            && let Some(kind) = self.kind
        {
            body.push_str(":kind=");
            body.push_str(kind.as_str());
        }
        if let Some(message) = &self.message {
            body.push_str(":msg=");
            body.push_str(&STANDARD.encode(message));
        }
        format!("\x1b]7501;{body}\x1b\\")
    }
}

/// The result of the last run or manual compaction, reported until the next run.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) enum ProgramOutcome {
    /// No run has settled since the tab was opened, or the last one was aborted.
    #[default]
    Idle,
    Done,
    Error(String),
}

impl ProgramOutcome {
    pub(crate) fn error(message: &str) -> Self {
        Self::Error(message.to_owned())
    }

    /// What the terminal shows while no run is active.
    pub(crate) fn status(&self, session_name: Option<&str>) -> ProgramStatus {
        match self {
            Self::Idle => ProgramStatus::idle(),
            Self::Done => ProgramStatus::done(session_name),
            Self::Error(message) => ProgramStatus::error(Some(message)),
        }
    }

    /// The first line of the run's error, when the run failed.
    pub(crate) fn error_message(&self) -> Option<&str> {
        match self {
            Self::Error(message) => Some(message),
            Self::Idle | Self::Done => None,
        }
    }
}

/// Writes the program status, title, progress indicator, and signed OSC 7577
/// resume command to a terminal, each only when it changes.
#[derive(Debug, Default)]
pub(crate) struct ProgramStatusReporter {
    /// The status the terminal was told about last.
    status: Option<ProgramStatus>,
    /// The session title the terminal was told about last.
    title: Option<String>,
    /// Whether the terminal was last told that a run is active.
    progress: Option<bool>,
    /// Per-terminal secret from `OSC7577_TOKEN`, captured at startup.
    resume_token: Option<String>,
    /// The resume `argv` last reported via OSC 7577.
    resume_argv: Option<Vec<String>>,
}

impl ProgramStatusReporter {
    /// Construct a reporter that reads `OSC7577_TOKEN` from the process
    /// environment when present and non-empty.
    pub(crate) fn from_env() -> Self {
        let token = std::env::var(crate::runtime::OSC7577_TOKEN_ENV)
            .ok()
            .filter(|token| !token.is_empty());
        Self::with_resume_token(token)
    }

    pub(crate) fn with_resume_token(resume_token: Option<String>) -> Self {
        Self {
            resume_token: resume_token.filter(|token| !token.is_empty()),
            ..Self::default()
        }
    }

    /// Sequences that move the terminal to `status` and the window title.
    ///
    /// `session_name` labels the title; a tab without one keeps the title it has.
    pub(crate) fn update(
        &mut self,
        status: ProgramStatus,
        session_name: Option<&str>,
    ) -> Vec<String> {
        let mut sequences = Vec::new();
        if self.status.as_ref() != Some(&status) {
            sequences.push(status.sequence());
            self.status = Some(status);
        }
        if let Some(title) = session_name.map(window_title)
            && self.title.as_deref() != Some(title.as_str())
        {
            sequences.push(title_sequence(&title));
            self.title = Some(title);
        }
        sequences
    }

    /// Sequences that show or clear the terminal progress indicator. `enabled`
    /// is the `terminal.showTerminalProgress` setting: while it is off nothing
    /// is shown, though turning it off clears a bar written earlier. Only a
    /// change is written, so a frame loop may call this on every frame.
    pub(crate) fn update_progress(&mut self, active: bool, enabled: bool) -> Vec<String> {
        if !enabled {
            return if self.progress.take() == Some(true) {
                vec![progress_sequence(false).to_owned()]
            } else {
                Vec::new()
            };
        }
        if self.progress == Some(active) {
            return Vec::new();
        }
        self.progress = Some(active);
        vec![progress_sequence(active).to_owned()]
    }

    /// Sequences that report or clear the OSC 7577 resume `argv`. Only changes
    /// are emitted, and nothing is written when `OSC7577_TOKEN` is unset.
    pub(crate) fn update_resume(&mut self, argv: Option<Vec<String>>) -> Vec<String> {
        let Some(token) = self.resume_token.as_deref() else {
            return Vec::new();
        };
        let normalized = argv.filter(|args| !args.is_empty());
        if self.resume_argv == normalized {
            return Vec::new();
        }
        let pid = std::process::id();
        let unix_secs = unix_timestamp_secs();
        match normalized {
            Some(args) => {
                let sequence = osc7577_report_sequence(pid, unix_secs, &args, token);
                self.resume_argv = Some(args);
                vec![sequence]
            }
            None => {
                self.resume_argv = None;
                vec![osc7577_clear_sequence(pid, unix_secs, token)]
            }
        }
    }

    #[cfg(test)]
    fn replay(&self) -> Vec<String> {
        let mut sequences = Vec::new();
        if let Some(status) = &self.status {
            sequences.push(status.sequence());
        }
        if let Some(title) = &self.title {
            sequences.push(title_sequence(title));
        }
        if let Some(active) = self.progress {
            sequences.push(progress_sequence(active).to_owned());
        }
        if let (Some(token), Some(args)) =
            (self.resume_token.as_deref(), self.resume_argv.as_deref())
        {
            sequences.push(osc7577_report_sequence(
                std::process::id(),
                unix_timestamp_secs(),
                args,
                token,
            ));
        }
        sequences
    }
}

impl vanora_tui_sdk::TerminalEffects for ProgramStatusReporter {
    /// Sequences that remove what this reporter wrote, for a restored terminal.
    fn clear(&mut self) -> Vec<String> {
        let mut sequences = Vec::new();
        if self.status.take().is_some() {
            sequences.push(CLEAR_SEQUENCE.to_owned());
        }
        if self.title.take().is_some() {
            sequences.push(DEFAULT_TITLE_SEQUENCE.to_owned());
        }
        if self.progress.take().is_some() {
            sequences.push(PROGRESS_CLEAR_SEQUENCE.to_owned());
        }
        if self.resume_argv.take().is_some()
            && let Some(token) = self.resume_token.as_deref()
        {
            sequences.push(osc7577_clear_sequence(
                std::process::id(),
                unix_timestamp_secs(),
                token,
            ));
        }
        sequences
    }
}

fn unix_timestamp_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

fn osc7577_sign(body: &str, token: &str) -> String {
    let payload = format!("{body}:{token}");
    let mac = crate::runtime::sha256_hex(payload.as_bytes());
    format!("\x1b]7577;{body}:mac={mac}\x1b\\")
}

fn osc7577_report_sequence(pid: u32, unix_secs: u64, argv: &[String], token: &str) -> String {
    let encoded_args = argv
        .iter()
        .map(|arg| STANDARD.encode(arg.as_bytes()))
        .collect::<Vec<_>>()
        .join(",");
    let body = format!("pid={pid}:time={unix_secs}:argv={encoded_args}");
    osc7577_sign(&body, token)
}

fn osc7577_clear_sequence(pid: u32, unix_secs: u64, token: &str) -> String {
    let body = format!("pid={pid}:time={unix_secs}:clear=1");
    osc7577_sign(&body, token)
}

/// The window title for a session: the program name and the session name.
fn window_title(session_name: &str) -> String {
    let name = flatten(session_name);
    if name.is_empty() {
        PROGRAM_NAME.to_owned()
    } else {
        format!("{PROGRAM_NAME} - {name}")
    }
}

fn title_sequence(title: &str) -> String {
    // BEL terminates the sequence: an ESC inside the title would end it early
    // and send the rest to the terminal as escape sequences.
    format!("\x1b]0;{title}\x07")
}

/// Replace each run of C0 and C1 control characters with one space, as pi does
/// before any text reaches the terminal.
fn flatten(text: &str) -> String {
    let mut flattened = String::with_capacity(text.len());
    let mut in_control_run = false;
    for character in text.chars() {
        if character.is_control() {
            if !in_control_run {
                flattened.push(' ');
            }
            in_control_run = true;
        } else {
            flattened.push(character);
            in_control_run = false;
        }
    }
    flattened.trim().to_owned()
}

/// Only the first line of a message is reported, flattened and capped.
fn one_line(text: &str) -> String {
    let first_line = text.split(['\n', '\r']).next().unwrap_or_default();
    truncate_utf8(&flatten(first_line), MAX_MESSAGE_BYTES)
}

/// Cut `text` to `max_bytes` of UTF-8 without splitting a character.
fn truncate_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut end = 0;
    for (index, character) in text.char_indices() {
        if index + character.len_utf8() > max_bytes {
            break;
        }
        end = index + character.len_utf8();
    }
    // `end` is always a character boundary, so the split keeps valid UTF-8.
    let (head, _) = text.split_at(end);
    head.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use vanora_tui_sdk::TerminalEffects;

    #[test]
    fn idle_reports_only_the_state_and_program() {
        assert_eq!(
            ProgramStatus::idle().sequence(),
            "\x1b]7501;state=idle:app=vanora\x1b\\"
        );
    }

    #[test]
    fn working_reports_the_session_name_as_a_base64_message() {
        assert_eq!(
            ProgramStatus::working(Some("Fix login")).sequence(),
            "\x1b]7501;state=working:app=vanora:msg=Rml4IGxvZ2lu\x1b\\"
        );
        // A tab without a session name reports the bare state.
        assert_eq!(
            ProgramStatus::working(None).sequence(),
            "\x1b]7501;state=working:app=vanora\x1b\\"
        );
    }

    #[test]
    fn done_reports_the_session_name_and_error_reports_its_first_line() {
        assert_eq!(
            ProgramStatus::done(Some("Fix login")).sequence(),
            "\x1b]7501;state=done:app=vanora:msg=Rml4IGxvZ2lu\x1b\\"
        );
        assert_eq!(
            ProgramStatus::error(Some("Invalid API key\n{details}\nmore")).sequence(),
            "\x1b]7501;state=error:app=vanora:msg=SW52YWxpZCBBUEkga2V5\x1b\\"
        );
    }

    #[test]
    fn blocked_reports_its_kind_and_dialog_title() {
        assert_eq!(
            ProgramStatus::blocked(BlockedKind::Permission, Some("Permission required: bash"))
                .sequence(),
            "\x1b]7501;state=blocked:app=vanora:kind=permission:msg=UGVybWlzc2lvbiByZXF1aXJlZDogYmFzaA==\x1b\\"
        );
        assert_eq!(
            ProgramStatus::blocked(BlockedKind::Question, Some("Continue?")).sequence(),
            "\x1b]7501;state=blocked:app=vanora:kind=question:msg=Q29udGludWU/\x1b\\"
        );
    }

    #[test]
    fn messages_are_flattened_to_one_line_without_control_characters() {
        let status = ProgramStatus::error(Some("bad \u{1b}[31mcolor\r\nsecond line"));

        assert_eq!(
            STANDARD
                .decode(
                    status
                        .sequence()
                        .split("msg=")
                        .nth(1)
                        .expect("message pair")
                        .trim_end_matches("\x1b\\")
                )
                .expect("base64 message"),
            b"bad  [31mcolor"
        );
    }

    #[test]
    fn long_messages_are_cut_to_the_protocol_limit_without_splitting_a_character() {
        let status = ProgramStatus::error(Some(&"é".repeat(2000)));

        let encoded = status.sequence();
        let message = STANDARD
            .decode(
                encoded
                    .split("msg=")
                    .nth(1)
                    .expect("message pair")
                    .trim_end_matches("\x1b\\"),
            )
            .expect("base64 message");
        assert_eq!(message.len(), MAX_MESSAGE_BYTES);
        assert_eq!(
            String::from_utf8(message).expect("utf8 message").len(),
            2048
        );
    }

    #[test]
    fn an_empty_message_is_omitted_instead_of_reported_as_a_blank_line() {
        assert_eq!(
            ProgramStatus::error(Some("\u{1b}\n")).sequence(),
            "\x1b]7501;state=error:app=vanora\x1b\\"
        );
    }

    #[test]
    fn each_report_and_title_is_written_once() {
        let mut reporter = ProgramStatusReporter::default();

        assert_eq!(
            reporter.update(ProgramStatus::working(Some("Fix login")), Some("Fix login")),
            vec![
                "\x1b]7501;state=working:app=vanora:msg=Rml4IGxvZ2lu\x1b\\".to_owned(),
                "\x1b]0;vanora - Fix login\x07".to_owned(),
            ]
        );
        // The same state keeps the terminal untouched, including on every frame
        // of a run.
        assert!(
            reporter
                .update(ProgramStatus::working(Some("Fix login")), Some("Fix login"))
                .is_empty()
        );

        // A new session name restates both pairs.
        assert_eq!(
            reporter.update(ProgramStatus::working(Some("New name")), Some("New name")),
            vec![
                "\x1b]7501;state=working:app=vanora:msg=TmV3IG5hbWU=\x1b\\".to_owned(),
                "\x1b]0;vanora - New name\x07".to_owned(),
            ]
        );
    }

    #[test]
    fn a_cleared_dialog_returns_to_the_underlying_state() {
        let mut reporter = ProgramStatusReporter::default();
        let working = ProgramStatus::working(Some("Fix login"));
        reporter.update(working.clone(), Some("Fix login"));

        assert_eq!(
            reporter.update(
                ProgramStatus::blocked(BlockedKind::Permission, Some("Permission required: bash")),
                Some("Fix login")
            ),
            vec![
                "\x1b]7501;state=blocked:app=vanora:kind=permission:msg=UGVybWlzc2lvbiByZXF1aXJlZDogYmFzaA==\x1b\\"
                    .to_owned()
            ]
        );
        assert_eq!(
            reporter.update(working, Some("Fix login")),
            vec!["\x1b]7501;state=working:app=vanora:msg=Rml4IGxvZ2lu\x1b\\".to_owned()]
        );
    }

    #[test]
    fn clearing_removes_the_status_and_the_title() {
        let mut reporter = ProgramStatusReporter::default();
        reporter.update(ProgramStatus::working(None), Some("Fix login"));

        assert_eq!(
            reporter.clear(),
            vec![
                "\x1b]7501;state=clear\x1b\\".to_owned(),
                "\x1b]0;\x07".to_owned(),
            ]
        );
        // Nothing is left to clear, and the next status is written again.
        assert!(reporter.clear().is_empty());
        assert_eq!(
            reporter.update(ProgramStatus::idle(), None),
            vec!["\x1b]7501;state=idle:app=vanora\x1b\\".to_owned()]
        );
    }

    #[test]
    fn replaying_restates_the_reported_values() {
        let mut reporter = ProgramStatusReporter::default();
        assert!(reporter.replay().is_empty());

        reporter.update(ProgramStatus::done(Some("Fix login")), Some("Fix login"));

        assert_eq!(
            reporter.replay(),
            vec![
                "\x1b]7501;state=done:app=vanora:msg=Rml4IGxvZ2lu\x1b\\".to_owned(),
                "\x1b]0;vanora - Fix login\x07".to_owned(),
            ]
        );
    }

    #[test]
    fn progress_sequences_show_and_clear_the_indicator() {
        assert_eq!(progress_sequence(true), "\x1b]9;4;3\x07");
        assert_eq!(progress_sequence(false), "\x1b]9;4;0\x07");
    }

    #[test]
    fn progress_is_written_only_when_it_changes() {
        let mut reporter = ProgramStatusReporter::default();

        assert_eq!(
            reporter.update_progress(true, true),
            vec!["\x1b]9;4;3\x07".to_owned()]
        );
        // Every frame of the run repeats the same value, which stays silent.
        assert!(reporter.update_progress(true, true).is_empty());
        assert_eq!(
            reporter.update_progress(false, true),
            vec!["\x1b]9;4;0\x07".to_owned()]
        );
        assert!(reporter.update_progress(false, true).is_empty());
    }

    #[test]
    fn a_disabled_setting_shows_no_progress_and_clears_an_active_bar() {
        let mut reporter = ProgramStatusReporter::default();

        // A tab whose setting starts off never writes a progress sequence.
        assert!(reporter.update_progress(false, false).is_empty());
        assert!(reporter.update_progress(true, false).is_empty());
        assert!(reporter.replay().is_empty());

        // Turning the setting off mid-run clears the bar exactly once.
        assert_eq!(
            reporter.update_progress(true, true),
            vec!["\x1b]9;4;3\x07".to_owned()]
        );
        assert_eq!(
            reporter.update_progress(true, false),
            vec!["\x1b]9;4;0\x07".to_owned()]
        );
        assert!(reporter.update_progress(true, false).is_empty());
        assert!(reporter.replay().is_empty());
    }

    #[test]
    fn progress_survives_a_terminal_round_trip() {
        let mut reporter = ProgramStatusReporter::default();
        reporter.update_progress(true, true);

        assert_eq!(reporter.replay(), vec!["\x1b]9;4;3\x07".to_owned()]);
        assert_eq!(reporter.clear(), vec!["\x1b]9;4;0\x07".to_owned()]);
        assert!(reporter.replay().is_empty());
    }

    #[test]
    fn a_title_with_control_characters_cannot_end_the_sequence_early() {
        let mut reporter = ProgramStatusReporter::default();

        assert_eq!(
            reporter.update(ProgramStatus::idle(), Some("a\u{7}b\u{1b}]0;x")),
            vec![
                "\x1b]7501;state=idle:app=vanora\x1b\\".to_owned(),
                "\x1b]0;vanora - a b ]0;x\x07".to_owned(),
            ]
        );
    }

    #[test]
    fn outcomes_map_to_the_settled_status() {
        assert_eq!(
            ProgramOutcome::Idle.status(Some("Fix login")),
            ProgramStatus::idle()
        );
        assert_eq!(
            ProgramOutcome::Done.status(Some("Fix login")),
            ProgramStatus::done(Some("Fix login"))
        );
        assert_eq!(
            ProgramOutcome::error("No model").status(Some("Fix login")),
            ProgramStatus::error(Some("No model"))
        );
        assert_eq!(ProgramOutcome::Idle.error_message(), None);
        assert_eq!(ProgramOutcome::Done.error_message(), None);
        assert_eq!(
            ProgramOutcome::error("No model").error_message(),
            Some("No model")
        );
    }

    #[test]
    fn blocked_login_serializes_kind_login() {
        let mut reporter = ProgramStatusReporter::default();
        assert_eq!(
            reporter.update(
                ProgramStatus::blocked(BlockedKind::Login, Some("Sign in")),
                None
            ),
            vec![format!(
                "\x1b]7501;state=blocked:app=vanora:kind=login:msg={}\x1b\\",
                STANDARD.encode("Sign in")
            )]
        );
    }

    #[test]
    fn osc7577_signs_deduplicates_and_clears_resume_argv() {
        let mut disabled = ProgramStatusReporter::with_resume_token(None);
        assert!(
            disabled
                .update_resume(Some(vec![
                    "vanora".to_owned(),
                    "--resume".to_owned(),
                    "abc".to_owned()
                ]))
                .is_empty()
        );
        assert!(disabled.clear().is_empty());

        let exact = osc7577_report_sequence(
            1234,
            1_700_000_000,
            &[
                "vanora".to_owned(),
                "--resume".to_owned(),
                "sess-1".to_owned(),
            ],
            "secret-token",
        );
        let expected_body = format!(
            "pid=1234:time=1700000000:argv={},{},{}",
            STANDARD.encode("vanora"),
            STANDARD.encode("--resume"),
            STANDARD.encode("sess-1"),
        );
        let expected_mac =
            crate::runtime::sha256_hex(format!("{expected_body}:secret-token").as_bytes());
        assert_eq!(
            exact,
            format!("\x1b]7577;{expected_body}:mac={expected_mac}\x1b\\")
        );

        let mut reporter =
            ProgramStatusReporter::with_resume_token(Some("secret-token".to_owned()));
        let argv1 = vec![
            "vanora".to_owned(),
            "--resume".to_owned(),
            "sess-1".to_owned(),
        ];
        let first = reporter.update_resume(Some(argv1.clone()));
        assert_eq!(first.len(), 1);
        assert!(first[0].starts_with("\x1b]7577;pid="));
        assert!(first[0].ends_with("\x1b\\"));
        // Same argv on the next frame emits nothing.
        assert!(reporter.update_resume(Some(argv1)).is_empty());
        // Session change re-emits.
        let argv2 = vec![
            "vanora".to_owned(),
            "--resume".to_owned(),
            "sess-2".to_owned(),
        ];
        let second = reporter.update_resume(Some(argv2));
        assert_eq!(second.len(), 1);
        assert_ne!(first[0], second[0]);
        // Clearing emits a signed clear=1 sequence once.
        let cleared = reporter.clear();
        assert_eq!(cleared.len(), 1);
        assert!(cleared[0].contains(":clear=1:mac="));
        assert!(reporter.clear().is_empty());
    }
}
