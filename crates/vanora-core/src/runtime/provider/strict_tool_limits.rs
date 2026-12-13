//! Shared session memory for Claude strict-tool-limit fallbacks.

use std::{
    collections::{HashSet, VecDeque},
    sync::{Mutex, OnceLock},
};

const MAX_SESSIONS_OVER_STRICT_TOOL_LIMITS: usize = 10_000;

#[derive(Default)]
struct StrictToolLimitSessions {
    known: HashSet<String>,
    oldest_first: VecDeque<String>,
}

static SESSIONS: OnceLock<Mutex<StrictToolLimitSessions>> = OnceLock::new();

fn sessions() -> &'static Mutex<StrictToolLimitSessions> {
    SESSIONS.get_or_init(|| Mutex::new(StrictToolLimitSessions::default()))
}

pub(super) fn has_exceeded(session_id: Option<&str>) -> bool {
    session_id.is_some_and(|session_id| {
        sessions()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .known
            .contains(session_id)
    })
}

pub(super) fn mark_exceeded(session_id: Option<&str>) {
    let Some(session_id) = session_id else {
        return;
    };
    let mut sessions = sessions()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !sessions.known.insert(session_id.to_owned()) {
        return;
    }
    sessions.oldest_first.push_back(session_id.to_owned());
    while sessions.known.len() > MAX_SESSIONS_OVER_STRICT_TOOL_LIMITS {
        if let Some(oldest) = sessions.oldest_first.pop_front() {
            sessions.known.remove(&oldest);
        }
    }
}
