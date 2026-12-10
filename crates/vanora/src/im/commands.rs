//! Chat command parsing and the text of in-chat command replies.

use crate::protocol::SessionListItem;
use serde_json::Value;

use crate::im::interactions::InteractionCommand;

/// The command list shown by `/help`.
pub const HELP: &str = "\
**Vanora commands**

- `/help` — show this list
- `/new` — start a fresh session and bind this chat to it
- `/use <id|prefix>` — bind this chat to an existing session
- `/sessions` — list available sessions
- `/status` — show the bound session state
- `/abort` — cancel the active run
- `/model` — list models
- `/model <provider>/<model>` — switch model
- `/allow <request> [once|session|prefix]` — approve a permission or run a plan
- `/deny <request>` — refuse a permission or keep planning
- `/answer <request> <text>` — answer a question
- `/chat <message>` — human-only side chat in multi-user groups (silent)
- `/advise <message>` — request brief read-only advice in multi-user groups

Send any other text to prompt the bound session.";

/// One parsed chat command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChatCommand {
    Help,
    New,
    Use(String),
    Sessions,
    Status,
    Abort,
    Model(Option<String>),
    Interaction(InteractionCommand),
    /// A recognized command with unusable arguments, carrying a usage hint.
    Invalid(String),
    /// A leading `/` that names no command.
    Unknown(String),
}

impl ChatCommand {
    /// Whether this command changes host session lifecycle or model settings
    /// and must stay restricted to configured `owners`.
    pub fn requires_owner(&self) -> bool {
        matches!(
            self,
            Self::New | Self::Use(_) | Self::Sessions | Self::Abort | Self::Model(_)
        )
    }
}

/// Parse a chat message as a command. Returns `None` for ordinary prompts.
pub fn parse(text: &str) -> Option<ChatCommand> {
    let text = text.trim();
    let rest = text.strip_prefix('/')?;
    let (name, arguments) = match rest.split_once(char::is_whitespace) {
        Some((name, arguments)) => (name, arguments.trim()),
        None => (rest, ""),
    };
    // Group chats address a bot as `/command@BotName`.
    let name = name.split_once('@').map_or(name, |(name, _)| name);
    let name = name.to_ascii_lowercase();
    if matches!(name.as_str(), "chat" | "advise") {
        // Forward multi-user room shortcuts directly to the server prompt parser.
        return None;
    }
    Some(match name.as_str() {
        "help" | "start" => ChatCommand::Help,
        "new" => ChatCommand::New,
        "sessions" => ChatCommand::Sessions,
        "status" => ChatCommand::Status,
        "abort" | "stop" => ChatCommand::Abort,
        "use" => {
            if arguments.is_empty() {
                ChatCommand::Invalid("/use <session id or prefix>".to_owned())
            } else {
                ChatCommand::Use(arguments.to_owned())
            }
        }
        "model" => ChatCommand::Model((!arguments.is_empty()).then(|| arguments.to_owned())),
        "allow" => parse_allow(arguments),
        "deny" => match parse_index(arguments) {
            Some(index) => ChatCommand::Interaction(InteractionCommand::Deny { index }),
            None => ChatCommand::Invalid("/deny <request>".to_owned()),
        },
        "answer" => {
            let (index, text) = split_index(arguments);
            match index {
                Some(index) if !text.is_empty() => {
                    ChatCommand::Interaction(InteractionCommand::Answer {
                        index,
                        text: text.to_owned(),
                    })
                }
                _ => ChatCommand::Invalid("/answer <request> <text>".to_owned()),
            }
        }
        _ => ChatCommand::Unknown(name),
    })
}

/// Map an unknown shortcut to an existing command. Its original arguments
/// still pass through the native parser, and callers must check the new command's role.
pub(crate) fn resolve_alias(text: &str, canonical: &str) -> Option<ChatCommand> {
    if !matches!(
        canonical,
        "help" | "new" | "use" | "sessions" | "status" | "abort" | "model"
    ) {
        return None;
    }
    let (_, args) = text
        .trim()
        .split_once(char::is_whitespace)
        .unwrap_or((text, ""));
    parse(&format!("/{canonical} {args}"))
}

fn parse_allow(arguments: &str) -> ChatCommand {
    let (index, mode) = split_index(arguments);
    let Some(index) = index else {
        return ChatCommand::Invalid("/allow <request> [once|session|prefix]".to_owned());
    };
    match mode {
        "" | "once" | "allow_once" => ChatCommand::Interaction(InteractionCommand::Allow {
            index,
            session: false,
        }),
        "session" | "allow_session" => ChatCommand::Interaction(InteractionCommand::Allow {
            index,
            session: true,
        }),
        "prefix" => ChatCommand::Interaction(InteractionCommand::AllowPrefix { index }),
        other => ChatCommand::Invalid(format!(
            "unknown approval {other:?}; use `/allow {index}`, `/allow {index} session`, or `/allow {index} prefix` if offered"
        )),
    }
}

fn parse_index(arguments: &str) -> Option<usize> {
    split_index(arguments).0
}

fn split_index(arguments: &str) -> (Option<usize>, &str) {
    let arguments = arguments.trim();
    let (first, rest) = match arguments.split_once(char::is_whitespace) {
        Some((first, rest)) => (first, rest.trim()),
        None => (arguments, ""),
    };
    (first.parse::<usize>().ok().filter(|index| *index > 0), rest)
}

/// The text listed by `/sessions`.
pub fn sessions_text(current: Option<&str>, sessions: &[SessionListItem]) -> String {
    if sessions.is_empty() {
        return "No sessions available.".to_owned();
    }
    let mut text = String::from("**Sessions**\n");
    for session in sessions {
        let marker = if current == Some(session.session_id.as_str()) {
            "*"
        } else {
            "-"
        };
        text.push('\n');
        text.push_str(&format!("{marker} `{}`", short_id(&session.session_id)));
        if let Some(name) = session
            .session_name
            .as_deref()
            .filter(|name| !name.is_empty())
        {
            text.push_str(&format!(" — {name}"));
        }
        text.push_str(&format!(" ({} entries)", session.entry_count));
    }
    text
}

/// The text shown by `/status` for one `get_state` result.
pub fn status_text(session_id: &str, state: &Value) -> String {
    let mut lines = vec!["**Status**\n".to_owned()];
    lines.push(format!("- Session: `{}`", short_id(session_id)));
    if let Some(name) = state
        .get("sessionName")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
    {
        lines.push(format!("- Name: {name}"));
    }
    match model_label(state.get("model")) {
        Some(model) => lines.push(format!("- Model: `{model}`")),
        None => lines.push("- Model: default".to_owned()),
    }
    if let Some(count) = state.get("messageCount").and_then(Value::as_u64) {
        lines.push(format!("- Messages: {count}"));
    }
    let busy = state
        .get("isBusy")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    lines.push(format!("- Busy: {}", if busy { "yes" } else { "no" }));
    if let Some(pending) = state.get("pendingMessageCount").and_then(Value::as_u64)
        && pending > 0
    {
        lines.push(format!("- Queued messages: {pending}"));
    }
    if state
        .get("isCompacting")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        lines.push("- Compacting context".to_owned());
    }
    lines.join("\n")
}

/// The text listed by `/model` without arguments.
pub fn models_text(current: Option<&str>, models: &[Value]) -> String {
    if models.is_empty() {
        return "No models available.".to_owned();
    }
    let mut text = String::from("**Models**\n");
    for model in models {
        let Some(label) = model_label(Some(model)) else {
            continue;
        };
        let marker = if current == Some(label.as_str()) {
            "*"
        } else {
            "-"
        };
        text.push('\n');
        text.push_str(&format!("{marker} `{label}`"));
        if let Some(name) = model.get("name").and_then(Value::as_str) {
            text.push_str(&format!(" — {name}"));
        }
    }
    text
}

/// The `provider/model` label of a projected model value.
pub fn model_label(model: Option<&Value>) -> Option<String> {
    let model = model?;
    let provider = model.get("provider").and_then(Value::as_str)?;
    let id = model.get("id").and_then(Value::as_str)?;
    Some(format!("{provider}/{id}"))
}

/// Split a `/model` argument into provider and model ID.
pub fn parse_model_argument(argument: &str) -> Option<(&str, &str)> {
    let (provider, model) = argument.trim().split_once('/')?;
    let provider = provider.trim();
    let model = model.trim();
    (!provider.is_empty() && !model.is_empty()).then_some((provider, model))
}

/// First eight characters of a session ID, enough to address it in chat.
pub fn short_id(session_id: &str) -> &str {
    match session_id.char_indices().nth(8) {
        Some((index, _)) => &session_id[..index],
        None => session_id,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn plain_text_is_not_a_command() {
        assert_eq!(parse("hello"), None);
        assert_eq!(parse(""), None);
    }

    #[test]
    fn commands_are_case_insensitive() {
        assert_eq!(parse("/HELP"), Some(ChatCommand::Help));
        assert_eq!(parse("/new"), Some(ChatCommand::New));
        assert_eq!(parse("/Sessions"), Some(ChatCommand::Sessions));
        assert_eq!(parse("/status"), Some(ChatCommand::Status));
        assert_eq!(parse("/abort"), Some(ChatCommand::Abort));
    }

    #[test]
    fn group_commands_may_name_the_bot() {
        assert_eq!(parse("/new@VanoraBot"), Some(ChatCommand::New));
        assert_eq!(
            parse("/use@VanoraBot abc"),
            Some(ChatCommand::Use("abc".to_owned()))
        );
    }

    #[test]
    fn commands_take_their_documented_arguments() {
        assert_eq!(
            parse("/use abc123"),
            Some(ChatCommand::Use("abc123".to_owned()))
        );
        assert_eq!(
            parse("/use"),
            Some(ChatCommand::Invalid(
                "/use <session id or prefix>".to_owned()
            ))
        );
        assert_eq!(parse("/model"), Some(ChatCommand::Model(None)));
        assert_eq!(
            parse("/model openai/gpt-5"),
            Some(ChatCommand::Model(Some("openai/gpt-5".to_owned())))
        );
    }

    #[test]
    fn interaction_commands_carry_their_numbers() {
        assert_eq!(
            parse("/allow 2"),
            Some(ChatCommand::Interaction(InteractionCommand::Allow {
                index: 2,
                session: false
            }))
        );
        assert_eq!(
            parse("/allow 2 session"),
            Some(ChatCommand::Interaction(InteractionCommand::Allow {
                index: 2,
                session: true
            }))
        );
        assert_eq!(
            parse("/deny 1"),
            Some(ChatCommand::Interaction(InteractionCommand::Deny {
                index: 1
            }))
        );
        assert_eq!(
            parse("/answer 1 the answer"),
            Some(ChatCommand::Interaction(InteractionCommand::Answer {
                index: 1,
                text: "the answer".to_owned()
            }))
        );
        assert!(matches!(parse("/answer 1"), Some(ChatCommand::Invalid(_))));
        assert!(matches!(
            parse("/answer x y"),
            Some(ChatCommand::Invalid(_))
        ));
        assert_eq!(
            parse("/nope"),
            Some(ChatCommand::Unknown("nope".to_owned()))
        );
    }

    #[test]
    fn aliases_keep_native_validation_and_owner_checks() {
        let use_session = resolve_alias("/continue@Bot abc123", "use").unwrap();
        assert_eq!(use_session, ChatCommand::Use("abc123".to_owned()));
        assert!(use_session.requires_owner());
        assert!(matches!(
            resolve_alias("/continue", "use"),
            Some(ChatCommand::Invalid(_))
        ));
        assert!(resolve_alias("/continue", "allow").is_none());
        assert!(resolve_alias("/continue", "use secret").is_none());
    }

    #[test]
    fn status_text_reports_the_session_and_model() {
        let state = json!({
            "sessionId": "abcdef123456",
            "messageCount": 4,
            "isBusy": true,
            "model": {"provider": "deepseek", "id": "deepseek-chat"},
        });
        let text = status_text("abcdef123456", &state);
        assert!(text.contains("`abcdef12`"));
        assert!(text.contains("`deepseek/deepseek-chat`"));
        assert!(text.contains("Messages: 4"));
        assert!(text.contains("Busy: yes"));
    }

    #[test]
    fn sessions_text_marks_the_bound_session() {
        let sessions = vec![
            SessionListItem {
                session_id: "aaaaaaaa1111".to_owned(),
                created_at_ms: 1,
                session_name: Some("work".to_owned()),
                entry_count: 3,
                active_leaf: None,
                last_message_at_ms: None,
                first_message_preview: None,
                parent_session: None,
                archived_at_ms: None,
            },
            SessionListItem {
                session_id: "bbbbbbbb2222".to_owned(),
                created_at_ms: 2,
                session_name: None,
                entry_count: 1,
                active_leaf: None,
                last_message_at_ms: None,
                first_message_preview: None,
                parent_session: None,
                archived_at_ms: None,
            },
        ];
        let text = sessions_text(Some("aaaaaaaa1111"), &sessions);
        assert!(text.contains("* `aaaaaaaa` — work (3 entries)"), "{text}");
        assert!(text.contains("- `bbbbbbbb` (1 entries)"), "{text}");
    }

    #[test]
    fn models_text_marks_the_active_model() {
        let models = vec![
            json!({"provider": "deepseek", "id": "deepseek-chat", "name": "DeepSeek Chat"}),
            json!({"provider": "openai", "id": "gpt-5", "name": "GPT-5"}),
        ];
        let text = models_text(Some("openai/gpt-5"), &models);
        assert!(text.contains("- `deepseek/deepseek-chat` — DeepSeek Chat"));
        assert!(text.contains("* `openai/gpt-5` — GPT-5"));
    }

    #[test]
    fn model_arguments_require_a_provider_and_a_model() {
        assert_eq!(
            parse_model_argument("openai/gpt-5"),
            Some(("openai", "gpt-5"))
        );
        assert_eq!(parse_model_argument("gpt-5"), None);
        assert_eq!(parse_model_argument("/gpt-5"), None);
    }

    #[test]
    fn room_shortcuts_pass_through_and_control_commands_require_owner() {
        assert_eq!(parse("/chat Bob lunch?"), None);
        assert_eq!(parse("/advise Should we use Postgres?"), None);
        assert_eq!(parse("/chat@VanoraBot hi"), None);
        assert!(ChatCommand::New.requires_owner());
        assert!(ChatCommand::Abort.requires_owner());
        assert!(ChatCommand::Sessions.requires_owner());
        assert!(ChatCommand::Use("abc".into()).requires_owner());
        assert!(ChatCommand::Model(None).requires_owner());
        assert!(!ChatCommand::Help.requires_owner());
        assert!(!ChatCommand::Status.requires_owner());
    }
}
