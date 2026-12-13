//! Per-chat pacing of outbound actions under an adapter's declared limits.
//!
//! The adapter declares [`Limits`] in its handshake. One binding's outbound
//! worker owns one [`ChatPacer`] and waits before an action would exceed the
//! post rate, the per-message edit rate, or the per-chat edit budget. The
//! channel-wide `global_per_sec` limit is enforced by
//! [`crate::im::supervisor::Channel::reserve_slot`].

use std::{
    collections::{HashMap, VecDeque},
    time::Duration,
};

use crate::im::channel::{BridgeRecord, Limits};
use tokio::time::Instant;

const EDIT_WINDOW: Duration = Duration::from_secs(60);
/// Per-message edit times older than this are forgotten.
const EDIT_MEMORY: Duration = Duration::from_secs(600);

/// What pacing needs to know about one outbound record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaceKind {
    Post,
    Edit { message_id: String },
    Other,
}

impl PaceKind {
    pub fn of(record: &BridgeRecord) -> Self {
        match record {
            BridgeRecord::Post(_) => Self::Post,
            BridgeRecord::Edit(edit) => Self::Edit {
                message_id: edit.message_id.clone(),
            },
            _ => Self::Other,
        }
    }
}

/// Send history of one chat.
#[derive(Debug, Default)]
pub struct ChatPacer {
    last_post: Option<Instant>,
    last_edit: HashMap<String, Instant>,
    edits: VecDeque<Instant>,
}

impl ChatPacer {
    /// How long to wait before an action of `kind` may be sent at `now`.
    pub fn delay(&self, kind: &PaceKind, limits: &Limits, now: Instant) -> Duration {
        match kind {
            PaceKind::Post => wait_after(self.last_post, limits.post_per_sec, now),
            PaceKind::Edit { message_id } => {
                let per_message = wait_after(
                    self.last_edit.get(message_id).copied(),
                    limits.edit_per_sec_per_message,
                    now,
                );
                let budget = limits.edit_per_min_per_chat.floor().max(1.0) as usize;
                let recent = self
                    .edits
                    .iter()
                    .filter(|at| now.saturating_duration_since(**at) < EDIT_WINDOW)
                    .count();
                let per_chat = if recent < budget {
                    Duration::ZERO
                } else {
                    // Wait until the oldest edit that still counts leaves the window.
                    self.edits
                        .iter()
                        .rev()
                        .nth(budget - 1)
                        .map(|at| (*at + EDIT_WINDOW).saturating_duration_since(now))
                        .unwrap_or_default()
                };
                per_message.max(per_chat)
            }
            PaceKind::Other => Duration::ZERO,
        }
    }

    /// Record that an action of `kind` was sent at `now`.
    pub fn record(&mut self, kind: &PaceKind, now: Instant) {
        match kind {
            PaceKind::Post => self.last_post = Some(now),
            PaceKind::Edit { message_id } => {
                self.last_edit.insert(message_id.clone(), now);
                self.edits.push_back(now);
                while self
                    .edits
                    .front()
                    .is_some_and(|at| now.saturating_duration_since(*at) >= EDIT_WINDOW)
                {
                    self.edits.pop_front();
                }
                self.last_edit
                    .retain(|_, at| now.saturating_duration_since(*at) < EDIT_MEMORY);
            }
            PaceKind::Other => {}
        }
    }
}

fn wait_after(last: Option<Instant>, per_sec: f64, now: Instant) -> Duration {
    let Some(last) = last else {
        return Duration::ZERO;
    };
    let interval = Duration::from_secs_f64(1.0 / per_sec.max(0.001));
    (last + interval).saturating_duration_since(now)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits(post: f64, edit_per_message: f64, edits_per_minute: f64) -> Limits {
        Limits {
            post_per_sec: post,
            edit_per_sec_per_message: edit_per_message,
            edit_per_min_per_chat: edits_per_minute,
            global_per_sec: 30.0,
        }
    }

    fn edit(message_id: &str) -> PaceKind {
        PaceKind::Edit {
            message_id: message_id.to_owned(),
        }
    }

    #[test]
    fn posts_are_spaced_by_the_post_rate() {
        let now = Instant::now();
        let limits = limits(2.0, 1.0, 60.0);
        let mut pacer = ChatPacer::default();
        assert_eq!(pacer.delay(&PaceKind::Post, &limits, now), Duration::ZERO);
        pacer.record(&PaceKind::Post, now);
        assert_eq!(
            pacer.delay(&PaceKind::Post, &limits, now),
            Duration::from_millis(500)
        );
        assert_eq!(
            pacer.delay(&PaceKind::Post, &limits, now + Duration::from_millis(500)),
            Duration::ZERO
        );
        assert_eq!(pacer.delay(&PaceKind::Other, &limits, now), Duration::ZERO);
    }

    #[test]
    fn edits_respect_the_per_message_rate() {
        let now = Instant::now();
        let limits = limits(1.0, 1.0, 60.0);
        let mut pacer = ChatPacer::default();
        pacer.record(&edit("m1"), now);
        assert_eq!(
            pacer.delay(&edit("m1"), &limits, now),
            Duration::from_secs(1)
        );
        assert_eq!(pacer.delay(&edit("m2"), &limits, now), Duration::ZERO);
    }

    #[test]
    fn edits_respect_the_per_chat_budget() {
        let start = Instant::now();
        let limits = limits(1.0, 100.0, 3.0);
        let mut pacer = ChatPacer::default();
        for second in 0..3 {
            let at = start + Duration::from_secs(second);
            pacer.record(&edit(&format!("m{second}")), at);
        }
        let now = start + Duration::from_secs(10);
        // The first of the three edits leaves the window 60 s after it was sent.
        assert_eq!(
            pacer.delay(&edit("m9"), &limits, now),
            Duration::from_secs(50)
        );
        assert_eq!(
            pacer.delay(&edit("m9"), &limits, start + Duration::from_secs(60)),
            Duration::ZERO
        );
    }
}
