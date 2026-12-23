//! Task events reported to the account's other devices through Relay.
//!
//! Session workers queue a report when a run settles or starts waiting for
//! the user's answer or approval. The account Relay host
//! sends each report on its Control socket and keeps it until Relay accepts
//! it, so a report survives a reconnect and Relay's rate limit. The task and
//! result summaries are sealed with the account device key, so Relay forwards
//! them unread.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use anyhow::Result;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use data_encoding::HEXLOWER;
use ring::{
    aead,
    digest::{SHA256, digest},
    hkdf,
};
use serde_json::{Value, json};
use tokio::{
    sync::Notify,
    time::{Instant, sleep_until},
};

use crate::remote::lan_discovery::fill_random;
pub use crate::service::task_reports::{
    InputRequestKind, InputRequestReport, TaskCompletionReport, TaskReport, TaskReportSink,
};

/// Reports wait at most this long and this many deep for Relay to take them.
const MAX_PENDING: usize = 32;
const MAX_AGE: Duration = Duration::from_secs(600);
/// How long reports wait after Relay's rate limit refused one. Relay takes a
/// report per second once a host has used up its burst.
const RATE_LIMIT_PAUSE: Duration = Duration::from_secs(2);
const COMPLETION_CONTEXT: &str = "vanora-task-completion-v1";
const INPUT_CONTEXT: &str = "vanora-input-request-v1";
const SEAL_INFO: &[u8] = b"vanora task notification v1";
const SEAL_CONTEXT: &str = "vanora-task-notification-v1";

/// Reads the signed-in account's device key, if any.
pub type AccountKeySource = fn() -> Option<[u8; 32]>;

impl TaskReport {
    fn session_id(&self) -> &str {
        match self {
            Self::Completed(report) => &report.session_id,
            Self::InputRequired(report) => &report.session_id,
        }
    }

    /// The ID a phone derives from the same run or interaction.
    fn id(&self, host_id: &str) -> String {
        match self {
            Self::Completed(report) => report_id(host_id, &report.session_id, &report.run_id),
            Self::InputRequired(report) => {
                input_request_id(host_id, &report.session_id, report.interaction_id)
            }
        }
    }

    /// The summary fields sealed for the account's devices.
    fn sealed_fields(&self) -> Vec<(&'static str, &Option<String>)> {
        match self {
            Self::Completed(report) => vec![
                ("task", &report.summary.task),
                ("result", &report.summary.result),
                ("session", &report.session_name),
            ],
            Self::InputRequired(report) => vec![
                ("request", &report.request),
                ("session", &report.session_name),
            ],
        }
    }
}

/// The queue between session workers and the account Relay host.
pub struct TaskReports {
    state: Mutex<State>,
    wake: Notify,
    account_key: AccountKeySource,
}

#[derive(Default)]
struct State {
    /// The host ID of the running account Relay host and its activation.
    route: Option<(String, u64)>,
    generation: u64,
    pending: VecDeque<Pending>,
    /// When to send the postponed reports again.
    retry: Option<Instant>,
}

struct Pending {
    id: String,
    report: TaskReport,
    queued: Instant,
    sent: bool,
}

impl Default for TaskReports {
    fn default() -> Self {
        Self::new(|| crate::runtime::account_device_key().ok().flatten())
    }
}

impl TaskReports {
    pub fn new(account_key: AccountKeySource) -> Self {
        Self {
            state: Mutex::default(),
            wake: Notify::new(),
            account_key,
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// Queue a report. Without a running account Relay host there is nobody
    /// to tell, so the report is dropped.
    pub fn submit(&self, report: impl Into<TaskReport>) {
        let report = report.into();
        let mut state = self.state();
        let Some((host_id, _)) = &state.route else {
            return;
        };
        let id = report.id(host_id);
        let now = Instant::now();
        state
            .pending
            .retain(|pending| now.duration_since(pending.queued) < MAX_AGE);
        if state.pending.len() >= MAX_PENDING {
            state.pending.pop_front();
        }
        state.pending.push_back(Pending {
            id,
            report,
            queued: now,
            sent: false,
        });
        drop(state);
        self.wake.notify_one();
    }

    /// Take reports for `host_id` until the guard drops.
    pub(super) fn activate(self: &Arc<Self>, host_id: &str) -> ActiveReports {
        let mut state = self.state();
        state.generation += 1;
        state.route = Some((host_id.to_owned(), state.generation));
        state.pending.clear();
        ActiveReports {
            reports: Arc::clone(self),
            generation: state.generation,
        }
    }

    /// A new Control connection sends again whatever Relay has not accepted.
    pub(super) fn reconnected(&self) {
        for pending in &mut self.state().pending {
            pending.sent = false;
        }
    }

    /// Mark the queued reports as sent and return them with their IDs.
    pub(super) fn unsent(&self) -> Vec<(String, TaskReport)> {
        let mut state = self.state();
        let now = Instant::now();
        state.retry = None;
        state
            .pending
            .retain(|pending| now.duration_since(pending.queued) < MAX_AGE);
        state
            .pending
            .iter_mut()
            .filter(|pending| !pending.sent)
            .map(|pending| {
                pending.sent = true;
                (pending.id.clone(), pending.report.clone())
            })
            .collect()
    }

    /// Relay accepted or refused the report. Either way it is done.
    pub(super) fn settled(&self, id: &str) {
        self.state().pending.retain(|pending| pending.id != id);
    }

    /// Relay takes no more reports for the moment, so this one is sent again
    /// after a pause.
    pub(super) fn postponed(&self, id: &str) {
        let mut state = self.state();
        if let Some(pending) = state.pending.iter_mut().find(|pending| pending.id == id) {
            pending.sent = false;
        }
        state.retry = Some(Instant::now() + RATE_LIMIT_PAUSE);
    }

    /// Resolves once there are reports to send, new or postponed ones.
    pub(super) async fn queued(&self) {
        let retry = self.state().retry;
        let postponed = async {
            match retry {
                Some(at) => sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            () = self.wake.notified() => {}
            () = postponed => {}
        }
    }

    /// The `task_completed` or `input_required` Control command. The summaries
    /// are sealed when the account key is available and left out otherwise.
    pub(super) async fn command(&self, host_id: &str, id: &str, report: &TaskReport) -> Value {
        let source = self.account_key;
        let key = tokio::task::spawn_blocking(source).await.ok().flatten();
        let sealed = key.and_then(|key| seal(&key, host_id, id, report).ok());
        let mut command = json!({ "id": id, "sessionId": report.session_id() });
        match report {
            TaskReport::Completed(report) => {
                command["type"] = json!("task_completed");
                command["outcome"] = json!(report.outcome.as_str());
            }
            TaskReport::InputRequired(report) => {
                command["type"] = json!("input_required");
                command["kind"] = json!(report.kind.as_str());
            }
        }
        if let Some(sealed) = sealed {
            command["sealed"] = Value::String(sealed);
        }
        command
    }
}

impl TaskReportSink for TaskReports {
    fn submit(&self, report: TaskReport) {
        TaskReports::submit(self, report);
    }
}

pub(super) struct ActiveReports {
    reports: Arc<TaskReports>,
    generation: u64,
}

impl ActiveReports {
    pub(super) fn reports(&self) -> &TaskReports {
        &self.reports
    }
}

impl Drop for ActiveReports {
    fn drop(&mut self) {
        // A replaced host can stop after its successor started. Only the
        // current activation clears the route and its queue.
        let mut state = self.reports.state();
        if state
            .route
            .as_ref()
            .is_some_and(|(_, generation)| *generation == self.generation)
        {
            state.route = None;
            state.pending.clear();
        }
    }
}

/// The report ID a phone can derive from the same run.
pub fn report_id(host_id: &str, session_id: &str, run_id: &str) -> String {
    event_id(COMPLETION_CONTEXT, host_id, session_id, run_id)
}

/// The report ID a phone can derive from the same `interaction_request`.
pub fn input_request_id(host_id: &str, session_id: &str, interaction_id: u64) -> String {
    event_id(
        INPUT_CONTEXT,
        host_id,
        session_id,
        &interaction_id.to_string(),
    )
}

fn event_id(context: &str, host_id: &str, session_id: &str, event: &str) -> String {
    let transcript = [context, host_id, session_id, event].join("\n");
    let mut id = HEXLOWER.encode(digest(&SHA256, transcript.as_bytes()).as_ref());
    id.truncate(32);
    id
}

fn seal(key: &[u8; 32], host_id: &str, id: &str, report: &TaskReport) -> Result<String> {
    let mut content = serde_json::Map::new();
    for (field, value) in report.sealed_fields() {
        if let Some(value) = value {
            content.insert(field.to_owned(), Value::String(value.clone()));
        }
    }
    let mut payload = serde_json::to_vec(&content)?;
    let secret = hkdf::Salt::new(hkdf::HKDF_SHA256, &[]).extract(key);
    let derived = secret
        .expand(&[SEAL_INFO], &aead::AES_256_GCM)
        .map_err(|_| anyhow::anyhow!("derive the task notification key"))?;
    let key = aead::LessSafeKey::new(aead::UnboundKey::from(derived));
    let mut nonce = [0; aead::NONCE_LEN];
    fill_random(&mut nonce)?;
    let aad = [SEAL_CONTEXT, host_id, id].join("\n");
    key.seal_in_place_append_tag(
        aead::Nonce::assume_unique_for_key(nonce),
        aead::Aad::from(aad.as_bytes()),
        &mut payload,
    )
    .map_err(|_| anyhow::anyhow!("seal the task notification"))?;
    let mut sealed = nonce.to_vec();
    sealed.extend(payload);
    Ok(URL_SAFE_NO_PAD.encode(sealed))
}
