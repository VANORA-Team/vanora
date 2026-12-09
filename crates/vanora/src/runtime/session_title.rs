//! Automatic session titles: a session the reader has not named is named after its first message.
//!
//! When the reader sends the first message of an unnamed session, a frontend asks the session's
//! model for a short title of it in a separate request, beside the turn the message starts, so the
//! turn waits for nothing. The request carries only the message and a few instructions: no tools,
//! no conversation, no reasoning effort. When the title arrives it names the session, unless the
//! reader named it in the meantime; its token usage is recorded beside the conversation, like a
//! side question's, so the session's spend stays true.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, bail};

use crate::runtime::model::Message;
use crate::runtime::provider::ProviderClient;
use crate::runtime::{CancellationToken, ProviderRequestOptions, ProviderUsage, SessionNameHandle};

/// The `reason` an automatic title's token usage is recorded under.
pub(crate) const SESSION_TITLE_USAGE_REASON: &str = "session_title";

/// What the model is told: a title, and nothing else.
const TITLE_INSTRUCTIONS: &str = "You name conversations between a user and a coding agent. \
Given the user's first message, reply with a short title for the conversation: three to seven \
words that name the task or the topic, in the language of the message. Reply with the title \
alone, without quotes, a trailing period, or any explanation.";

/// The most characters of the first message the request sends: its start says what the
/// conversation is about, and a pasted log or file would only slow the request down.
const MESSAGE_CHARS: usize = 2_000;

/// The most characters a title keeps.
const TITLE_CHARS: usize = 60;

/// Everything an automatic title needs from the session, captured so it can be asked for while
/// the session runs the turn the first message started.
#[derive(Clone)]
pub struct SessionTitleSource {
    pub(crate) provider: ProviderClient,
    pub(crate) request_options: ProviderRequestOptions,
    pub(crate) name: SessionNameHandle,
    pub(crate) persistence: Option<crate::runtime::persistence::Persistence>,
    pub(crate) session_id: crate::runtime::storage::transcript::SessionId,
}

/// A title the model gave a session.
#[derive(Clone, Debug)]
pub struct SessionTitle {
    pub title: String,
    /// The request's token usage, when the provider reported it.
    pub usage: Option<ProviderUsage>,
    /// The provider and model that wrote it.
    pub provider: String,
    pub model: String,
}

impl SessionTitle {
    pub(crate) fn usage_entry(&self) -> serde_json::Value {
        serde_json::json!({
            "provider": self.provider,
            "modelId": self.model,
            "reason": SESSION_TITLE_USAGE_REASON,
            "usage": self.usage,
        })
    }
}

/// One title charge queued for its originating runtime. If the queue goes away,
/// its last owner records the charge against the original saved session.
pub struct PendingSessionTitleUsage {
    session_id: crate::runtime::storage::transcript::SessionId,
    persistence: Option<crate::runtime::persistence::Persistence>,
    title: Mutex<Option<SessionTitle>>,
}

impl PendingSessionTitleUsage {
    pub fn session_id(&self) -> crate::runtime::storage::transcript::SessionId {
        self.session_id
    }

    /// Called by the session's idle worker. Each completion is consumed once.
    pub fn record(&self, session: &mut crate::runtime::AgentSession) -> Result<bool> {
        if session.session_name_control_handle().session_id() != self.session_id {
            return Ok(false);
        }
        let mut pending = self
            .title
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(title) = pending.take() else {
            return Ok(false);
        };
        if let Err(error) = session.record_session_title(&title) {
            // Failure to obtain the writer precedes the append, so the detached
            // path can safely retry it. Other I/O errors may follow a write.
            if matches!(
                error.downcast_ref(),
                Some(crate::runtime::storage::transcript::SessionError::WriterBusy(_))
            ) {
                *pending = Some(title);
            } else {
                log::warn!(
                    "vanora: could not record title usage for session {}: {error}",
                    self.session_id
                );
            }
            return Err(error);
        }
        Ok(true)
    }
}

impl Drop for PendingSessionTitleUsage {
    fn drop(&mut self) {
        let Some(persistence) = self.persistence.take().filter(|p| p.is_persisted()) else {
            return;
        };
        let Some(title) = self
            .title
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        else {
            return;
        };
        let store = persistence.store;
        let id = persistence.id;
        let append = move || {
            // Hold the conversation writer across the append. The former tab may
            // still be closing, or another runtime may have resumed the session.
            let result = store.try_session_writer(id).and_then(|_writer| {
                store.append(
                    id,
                    crate::runtime::session_read::MODEL_USAGE_ENTRY_KIND,
                    title.usage_entry(),
                )
            });
            match result {
                Ok(_)
                | Err(crate::runtime::storage::transcript::SessionError::SessionNotFound(_)) => {
                    true
                }
                Err(crate::runtime::storage::transcript::SessionError::WriterBusy(_)) => false,
                Err(error) => {
                    log::warn!("vanora: could not record title usage for session {id}: {error}");
                    true
                }
            }
        };
        let retry_delay = Duration::from_millis(250);
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            // Submit the first write immediately, including during tab shutdown.
            // Only the short append occupies a blocking thread. A writer in a
            // different runtime can stay busy for the lifetime of that runtime.
            let append = Arc::new(append);
            let attempt = move || {
                let append = Arc::clone(&append);
                tokio::task::spawn_blocking(move || append())
            };
            let mut write = attempt();
            runtime.spawn(async move {
                while matches!(write.await, Ok(false)) {
                    tokio::time::sleep(retry_delay).await;
                    write = attempt();
                }
            });
        } else if !append() {
            std::thread::spawn(move || {
                loop {
                    std::thread::sleep(retry_delay);
                    if append() {
                        break;
                    }
                }
            });
        }
    }
}

impl SessionTitleSource {
    /// Identify the conversation whose first message is being titled.
    pub fn session_id(&self) -> crate::runtime::storage::transcript::SessionId {
        self.session_id
    }

    /// Hand a completed title to the frontend for accounting once the turn is idle.
    pub fn pending_usage(&self, title: SessionTitle) -> PendingSessionTitleUsage {
        PendingSessionTitleUsage {
            session_id: self.session_id,
            persistence: self.persistence.clone(),
            title: Mutex::new(Some(title)),
        }
    }

    /// Asks the model for a title of `first_message`. `None` means `cancellation` stopped the
    /// request first, or the reply held no usable title.
    pub async fn generate(
        &self,
        first_message: &str,
        cancellation: &CancellationToken,
    ) -> Result<Option<SessionTitle>> {
        let message = first_message.trim();
        if message.is_empty() {
            return Ok(None);
        }
        let excerpt = message.chars().take(MESSAGE_CHARS).collect::<String>();
        let request = vec![Message::User(format!(
            "The first message of the conversation:\n\n{excerpt}"
        ))];
        let mut options = self.provider.side_request_options(&self.request_options);
        // A title is quick work: the conversation's reasoning effort would only slow it down.
        options.reasoning = None;
        options.signal = Some(cancellation.clone());
        let mut ignore = |_: &str| Ok(());
        let completion = tokio::select! {
            biased;
            _ = cancellation.cancelled() => return Ok(None),
            completion = self.provider.complete(
                &request,
                TITLE_INSTRUCTIONS,
                &[],
                &options,
                &mut ignore,
            ) => completion?,
        };
        if completion.stop_reason.as_deref() == Some("error") {
            bail!(
                "{}",
                completion
                    .error_message
                    .as_deref()
                    .unwrap_or("the provider request failed")
            );
        }
        let Some(title) = clean_title(&completion.text) else {
            return Ok(None);
        };
        let (provider, _, model) = self.provider.history_identity();
        Ok(Some(SessionTitle {
            title,
            usage: completion.usage,
            provider: provider.to_owned(),
            model: model.to_owned(),
        }))
    }

    /// Names the session `title`, unless the reader named it while the title was written.
    /// Returns whether it did.
    pub fn apply(&self, title: &SessionTitle) -> Result<bool> {
        self.name.set_if_unnamed(self.session_id, &title.title)
    }
}

/// The title in a model's reply: its first line, without a `Title:` label, quotes, emphasis or a
/// trailing full stop, on one line and cut at a word to [`TITLE_CHARS`].
pub(crate) fn clean_title(reply: &str) -> Option<String> {
    let line = reply.lines().map(str::trim).find(|line| !line.is_empty())?;
    let line = line
        .strip_prefix("Title:")
        .or_else(|| line.strip_prefix("title:"))
        .unwrap_or(line);
    let marks: &[char] = &[
        '"', '\'', '`', '*', '_', '#', '“', '”', '‘', '’', '「', '」',
    ];
    let line = line.trim().trim_matches(marks).trim();
    let line = line.trim_end_matches(['.', '。', '!', '！', ':', '：', ';', '；']);
    let words = line.split_whitespace().collect::<Vec<_>>();
    if words.is_empty() {
        return None;
    }
    let mut title = String::new();
    for word in words {
        let next = if title.is_empty() {
            word.to_owned()
        } else {
            format!("{title} {word}")
        };
        if next.chars().count() > TITLE_CHARS {
            if title.is_empty() {
                // One long word: cut it.
                title = next.chars().take(TITLE_CHARS).collect();
            }
            break;
        }
        title = next;
    }
    Some(title)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reply_is_cleaned_down_to_the_title() {
        for (reply, title) in [
            ("Fix the flaky retry test", "Fix the flaky retry test"),
            ("\"Fix the flaky retry test.\"", "Fix the flaky retry test"),
            (
                "Title: **Parser error recovery**\n\nBecause…",
                "Parser error recovery",
            ),
            ("  \n# Sidebar redesign\n", "Sidebar redesign"),
            ("修复侧边栏的团队模式。", "修复侧边栏的团队模式"),
        ] {
            assert_eq!(clean_title(reply).as_deref(), Some(title), "{reply:?}");
        }
        assert_eq!(clean_title("  \n \"\" "), None);
        let long = clean_title(&"word ".repeat(40)).expect("a title");
        assert!(long.chars().count() <= TITLE_CHARS, "{long}");
        assert!(!long.ends_with(' '));
    }
}
