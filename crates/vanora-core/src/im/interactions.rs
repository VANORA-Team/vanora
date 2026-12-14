//! Chat rendering and reply mapping for pending core interactions.

use std::collections::HashMap;

use crate::im::channel::{
    Button, ButtonStyle, ButtonsCapability, Capabilities, Document, measure_text,
};
use crate::protocol::{
    AskAnswer, AskQuestion, InteractionKind, InteractionResponse, PermissionDecision, PlanDecision,
    ask,
};

use crate::im::render::{backtick_fence, chunk_document};

/// Largest permission payload shown in a chat message. Long input is split
/// across messages, so this only bounds pathological payloads.
const INPUT_PREVIEW_CHARS: usize = 3000;

/// One reply a platform button or numbered command can produce.
#[derive(Clone, Debug, PartialEq)]
pub struct PendingReply {
    pub interaction_id: u64,
    pub response: InteractionResponse,
}

/// Random characters that prefix every token of one registry.
const TOKEN_NONCE_CHARS: usize = 8;

const TOKEN_ALPHABET: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";

/// Short opaque button values mapped back to their interaction reply.
///
/// The map lives in memory: a resolved or expired token simply stops resolving.
/// Each registry prefixes its tokens with a random nonce, so a button left in
/// chat by an earlier registry (a bridge restart, `/new`, `/use`, or an
/// interaction reset) never resolves to a newer interaction.
#[derive(Debug)]
pub struct TokenRegistry {
    nonce: String,
    next: u64,
    by_value: HashMap<String, PendingReply>,
    by_interaction: HashMap<u64, Vec<String>>,
}

impl Default for TokenRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl TokenRegistry {
    pub fn new() -> Self {
        let mut nonce = base62(uuid::Uuid::new_v4().as_u128());
        nonce.truncate(TOKEN_NONCE_CHARS);
        Self {
            nonce,
            next: 1,
            by_value: HashMap::new(),
            by_interaction: HashMap::new(),
        }
    }

    /// Assign one token per choice and return the button rows.
    ///
    /// Returns `None` when the platform cannot carry the rows or a token does
    /// not fit its callback payload limit, so the caller can fall back to a
    /// numbered list.
    pub fn register(
        &mut self,
        interaction_id: u64,
        rows: Vec<Vec<(String, InteractionResponse)>>,
        limits: &ButtonsCapability,
    ) -> Option<Vec<Vec<Button>>> {
        let total: usize = rows.iter().map(Vec::len).sum();
        if !limits.supported
            || rows.is_empty()
            || total == 0
            || rows.len() > limits.max_rows
            || rows.iter().any(|row| row.len() > limits.max_per_row)
            || total > limits.max_rows * limits.max_per_row
        {
            return None;
        }

        // Nothing is committed until every token fits the platform limit, so a
        // rejected registration leaves the counter and map untouched.
        let mut counter = self.next;
        let mut encoded: Vec<Vec<(Button, InteractionResponse)>> = Vec::new();
        for row in rows {
            let mut built = Vec::new();
            for (text, response) in row {
                let value = format!("{}{}", self.nonce, base62(u128::from(counter)));
                counter += 1;
                if value.len() > limits.callback_data_max_bytes || text.trim().is_empty() {
                    return None;
                }
                built.push((
                    Button {
                        text,
                        value,
                        style: match response {
                            InteractionResponse::Permission(PermissionDecision::Deny)
                            | InteractionResponse::Plan(PlanDecision::Deny) => ButtonStyle::Danger,
                            _ => ButtonStyle::Default,
                        },
                    },
                    response,
                ));
            }
            encoded.push(built);
        }
        self.next = counter;
        let mut buttons = Vec::new();
        for row in &encoded {
            let mut out = Vec::new();
            for (button, response) in row {
                self.by_value.insert(
                    button.value.clone(),
                    PendingReply {
                        interaction_id,
                        response: response.clone(),
                    },
                );
                self.by_interaction
                    .entry(interaction_id)
                    .or_default()
                    .push(button.value.clone());
                out.push(button.clone());
            }
            buttons.push(out);
        }
        Some(buttons)
    }

    /// The reply registered for one button value.
    pub fn resolve(&self, value: &str) -> Option<&PendingReply> {
        self.by_value.get(value)
    }

    /// Drop every token of one interaction.
    pub fn forget_interaction(&mut self, interaction_id: u64) {
        for value in self
            .by_interaction
            .remove(&interaction_id)
            .unwrap_or_default()
        {
            self.by_value.remove(&value);
        }
    }

    /// Number of values currently resolving.
    pub fn len(&self) -> usize {
        self.by_value.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_value.is_empty()
    }
}

fn base62(value: u128) -> String {
    let base = TOKEN_ALPHABET.len() as u128;
    let mut value = value;
    let mut digits = Vec::new();
    loop {
        digits.push(TOKEN_ALPHABET[(value % base) as usize]);
        value /= base;
        if value == 0 {
            break;
        }
    }
    digits.reverse();
    String::from_utf8(digits).unwrap_or_default()
}

/// What one pending interaction asks for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PendingKind {
    Question,
    Permission,
    Plan,
}

impl PendingKind {
    fn of(kind: &InteractionKind) -> Option<Self> {
        match kind {
            InteractionKind::Question { .. } => Some(Self::Question),
            InteractionKind::Permission { .. } => Some(Self::Permission),
            InteractionKind::PlanApproval { .. } => Some(Self::Plan),
            InteractionKind::HostCoordination { .. } => None,
        }
    }
}

/// A pending interaction addressable by its request number in one chat.
#[derive(Clone, Debug)]
pub struct PendingEntry {
    pub index: u64,
    pub interaction_id: u64,
    pub kind: PendingKind,
    /// The questions a question request asks, in order.
    pub questions: Vec<AskQuestion>,
    /// Whether the question came from a sender that reads only a typed answer.
    pub legacy_question: bool,
    pub prefix_offered: bool,
    pub scoped_permission: bool,
    pub resource_request: bool,
    pub session_offered: bool,
}

/// Interactions this chat still has to answer, in arrival order.
#[derive(Debug, Default)]
pub struct PendingInteractions {
    entries: Vec<PendingEntry>,
    next_index: u32,
}

impl PendingInteractions {
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
            next_index: 0,
        }
    }

    /// Remember a supported interaction and return its stable request number.
    pub fn push(&mut self, interaction_id: u64, kind: &InteractionKind) -> Option<u64> {
        let entry_kind = PendingKind::of(kind)?;
        let questions = kind
            .questions()
            .map(|questions| questions.into_owned())
            .unwrap_or_default();
        let legacy_question = kind.is_legacy_question();
        let scoped_permission = kind.is_scoped_permission();
        let resource_request = kind.is_resource_request();
        let prefix_offered = kind.allows_session()
            && matches!(
                kind,
                InteractionKind::Permission {
                    prefix_rule: Some(_),
                    ..
                }
            );
        let existing = self
            .entries
            .iter_mut()
            .find(|entry| entry.interaction_id == interaction_id);
        let index = if scoped_permission || resource_request {
            // Ordinary chat numbers restart at one when the queue drains.
            // Use the server's session-unique request ID in a disjoint range
            // so a delayed approval cannot authorize another resource or command.
            (1u64 << 32).checked_add(interaction_id)?
        } else if let Some(entry) = existing
            .as_ref()
            .filter(|entry| !entry.scoped_permission && !entry.resource_request)
        {
            entry.index
        } else {
            self.next_index = self.next_index.checked_add(1)?;
            u64::from(self.next_index)
        };
        let entry = PendingEntry {
            index,
            interaction_id,
            kind: entry_kind,
            questions,
            legacy_question,
            prefix_offered,
            scoped_permission,
            resource_request,
            session_offered: kind.allows_session() || resource_request,
        };
        if let Some(existing) = existing {
            *existing = entry;
        } else {
            self.entries.push(entry);
        }
        Some(index)
    }

    /// Forget one interaction. Returns whether it was pending.
    pub fn remove(&mut self, interaction_id: u64) -> bool {
        let before = self.entries.len();
        self.entries
            .retain(|entry| entry.interaction_id != interaction_id);
        if self.entries.is_empty() {
            self.next_index = 0;
        }
        self.entries.len() != before
    }

    /// Keep only interactions for which `predicate` returns true.
    pub fn retain_ids(&mut self, mut predicate: impl FnMut(u64) -> bool) {
        self.entries.retain(|entry| predicate(entry.interaction_id));
        if self.entries.is_empty() {
            self.next_index = 0;
        }
    }

    /// The interaction assigned to this request number.
    pub fn get(&self, index: u64) -> Option<&PendingEntry> {
        if index == 0 {
            return None;
        }
        self.entries.iter().find(|entry| entry.index == index)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.next_index = 0;
    }
}

/// A numbered reply command for one pending interaction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InteractionCommand {
    Allow { index: u64, session: bool },
    AllowTool { index: u64, session: bool },
    AllowPrefix { index: u64 },
    Deny { index: u64 },
    Answer { index: u64, text: String },
}

/// Map a numbered command to the interaction reply it produces.
pub fn resolve_command(
    pending: &PendingInteractions,
    command: &InteractionCommand,
) -> Result<(u64, InteractionResponse), String> {
    let index = match command {
        InteractionCommand::Allow { index, .. }
        | InteractionCommand::AllowTool { index, .. }
        | InteractionCommand::AllowPrefix { index }
        | InteractionCommand::Deny { index }
        | InteractionCommand::Answer { index, .. } => *index,
    };
    let Some(entry) = pending.get(index) else {
        return Err(format!(
            "request {index} is not pending; {} request(s) waiting",
            pending.len()
        ));
    };
    match (command, entry.kind) {
        (InteractionCommand::AllowTool { .. }, PendingKind::Permission)
            if entry.resource_request =>
        {
            Err(format!(
                "use `/allow {index}` for this turn or `/allow {index} session` for this session"
            ))
        }
        (
            InteractionCommand::Allow { session, .. }
            | InteractionCommand::AllowTool { session, .. },
            PendingKind::Permission,
        ) => {
            use PermissionDecision::*;
            let decision = match (*session, entry.resource_request) {
                (true, true) => AllowResourcesSession,
                (false, true) => AllowTurn,
                (true, false) if entry.session_offered => AllowSession,
                (true, false) => return Err(format!("request {index} can only be approved once")),
                (false, false) if entry.scoped_permission => AllowScopedOnce,
                (false, false) => AllowOnce,
            };
            Ok((
                entry.interaction_id,
                InteractionResponse::Permission(decision),
            ))
        }
        (
            InteractionCommand::Allow { .. } | InteractionCommand::AllowTool { .. },
            PendingKind::Plan,
        ) => Ok((
            entry.interaction_id,
            InteractionResponse::Plan(PlanDecision::Execute),
        )),
        (InteractionCommand::AllowPrefix { .. }, PendingKind::Permission)
            if entry.prefix_offered =>
        {
            Ok((
                entry.interaction_id,
                InteractionResponse::Permission(PermissionDecision::AllowPrefix),
            ))
        }
        (InteractionCommand::AllowPrefix { .. }, _) => {
            Err(format!("request {index} did not offer a command prefix"))
        }
        (InteractionCommand::Deny { .. }, PendingKind::Permission) => Ok((
            entry.interaction_id,
            InteractionResponse::Permission(PermissionDecision::Deny),
        )),
        (InteractionCommand::Deny { .. }, PendingKind::Plan) => Ok((
            entry.interaction_id,
            InteractionResponse::Plan(PlanDecision::Deny),
        )),
        (InteractionCommand::Answer { text, .. }, PendingKind::Question) => {
            let answers = ask::parse_text_reply(&entry.questions, text)?;
            let response = if entry.legacy_question {
                InteractionResponse::Answer(
                    answers
                        .first()
                        .map(AskAnswer::legacy_text)
                        .unwrap_or_default(),
                )
            } else {
                InteractionResponse::Answers(answers)
            };
            Ok((entry.interaction_id, response))
        }
        (
            InteractionCommand::Allow { .. } | InteractionCommand::AllowTool { .. },
            PendingKind::Question,
        ) => Err("use `/answer <request> <text>` for a question".to_owned()),
        (InteractionCommand::Deny { .. }, PendingKind::Question) => {
            Err("use `/answer <request> <text>` for a question".to_owned())
        }
        (InteractionCommand::Answer { .. }, PendingKind::Permission)
        | (InteractionCommand::Answer { .. }, PendingKind::Plan) => {
            Err("use `/allow <request>` or `/deny <request>` for this request".to_owned())
        }
    }
}

/// Render one pending interaction into chat documents.
///
/// The documents carry buttons when the platform can, and a numbered fallback
/// list otherwise. The returned documents are already chunked, so buttons are
/// only on the last one.
pub fn request_documents(
    interaction_id: u64,
    kind: &InteractionKind,
    capabilities: &Capabilities,
    tokens: &mut TokenRegistry,
    pending: &mut PendingInteractions,
) -> Vec<Document> {
    let rows = button_rows(kind);
    if let Some(buttons) = tokens.register(interaction_id, rows, &capabilities.buttons) {
        // A question's buttons only pick its options, so `/answer` stays open beside them for
        // an answer in the user's own words.
        let index = matches!(kind, InteractionKind::Question { .. })
            .then(|| pending.push(interaction_id, kind))
            .flatten();
        let body = if let Some(index) = index {
            format!(
                "{}\n\nOr reply `/answer {index} <text>` in your own words.",
                describe(kind)
            )
        } else {
            pending.remove(interaction_id);
            describe(kind)
        };
        return chunk_document(&body, capabilities, buttons);
    }
    fallback_documents(interaction_id, kind, capabilities, pending)
}

/// Render one pending interaction as a numbered prompt without buttons, and
/// make it answerable with `/allow`, `/deny`, or `/answer`.
pub fn fallback_documents(
    interaction_id: u64,
    kind: &InteractionKind,
    capabilities: &Capabilities,
    pending: &mut PendingInteractions,
) -> Vec<Document> {
    let mut body = describe(kind);
    if let Some(index) = pending.push(interaction_id, kind) {
        body.push_str("\n\n");
        body.push_str(&numbered_fallback(index, kind));
    }
    chunk_document(&body, capabilities, Vec::new())
}

/// The message body that describes one interaction, without reply hints.
pub fn describe(kind: &InteractionKind) -> String {
    match kind {
        InteractionKind::Question { target, .. } => {
            let questions = kind.questions().unwrap_or_default();
            let target_suffix = target
                .as_ref()
                .filter(|target| !target.is_any())
                .map(|target| format!(" (for {})", target.participant_name))
                .unwrap_or_default();
            let mut body = if questions.len() > 1 {
                format!("**Questions ({}){target_suffix}**", questions.len())
            } else {
                format!("**Question{target_suffix}**")
            };
            for (index, question) in questions.iter().enumerate() {
                body.push_str("\n\n");
                if questions.len() > 1 {
                    body.push_str(&format!("**{}.** ", index + 1));
                }
                if let Some(header) = &question.header {
                    body.push_str(&format!("**{header}:** "));
                }
                body.push_str(&question.question);
                if question.multi_select {
                    body.push_str(" _(pick any)_");
                }
                for (number, option) in question.options.iter().enumerate() {
                    body.push_str(&format!("\n{}. {}", number + 1, option.label));
                    if let Some(description) = &option.description {
                        body.push_str(&format!(" - {description}"));
                    }
                }
            }
            body
        }
        InteractionKind::Permission {
            tool_name,
            input,
            reason,
            prefix_rule,
            requested_by,
            ..
        } => {
            let mut heading = if let Some(reason) = reason {
                format!("**Permission required: {tool_name}**\n\n{reason}")
            } else {
                format!("**Permission required: {tool_name}**")
            };
            if let Some(author) = requested_by {
                heading.push_str(&format!(
                    "\n\nRequested by: {} ({})",
                    author.name, author.role
                ));
            }
            if kind.is_owner_only() {
                heading.push_str("\n\n_Host Owner approval required._");
            }
            if kind.is_resource_request() {
                heading.push_str("\n\nAdditional sandbox access for this turn or session.");
            } else if kind.is_scoped_permission() {
                heading.push_str("\n\nAdditional access applies to this sandboxed command only.");
            } else if let Some(prefix) = prefix_rule
                && kind.allows_session()
            {
                let joined = prefix.join(" ");
                heading.push_str(&format!(
                    "\n\nCommand prefix for this session: {}",
                    inline_code_span(&joined)
                ));
            }
            let full = serde_json::to_string_pretty(input).unwrap_or_default();
            let length = measure_text(&full, crate::im::channel::LengthUnit::Chars);
            if kind.is_scoped_permission()
                || kind.is_resource_request()
                || length <= INPUT_PREVIEW_CHARS
            {
                let fence = backtick_fence(&full);
                return format!("{heading}\n\n{fence}json\n{full}\n{fence}");
            }
            let preview: String = full.chars().take(INPUT_PREVIEW_CHARS).collect();
            let hidden = length - INPUT_PREVIEW_CHARS;
            let fence = backtick_fence(&preview);
            format!(
                "{heading}\n\n{fence}json\n{preview}…\n{fence}\n\n\
                 **The input is cut off: {hidden} more characters are not shown.** \
                 Approve only if you expect what the rest may contain."
            )
        }
        InteractionKind::PlanApproval { plan } => format!("**Plan approval**\n\n{plan}"),
        InteractionKind::HostCoordination { .. } => {
            "Open the originating TUI for this cross-Host request.".to_owned()
        }
    }
}

/// The numbered commands that answer one interaction.
pub fn numbered_fallback(index: u64, kind: &InteractionKind) -> String {
    match kind {
        InteractionKind::Question { .. } => {
            let questions = kind.questions().unwrap_or_default();
            match questions.as_ref() {
                [question] if question.multi_select => format!(
                    "Request {index}. Reply `/answer {index} <text>`, either option numbers separated by commas or your own answer."
                ),
                [question] if !question.options.is_empty() => format!(
                    "Request {index}. Reply `/answer {index} <text>`, either an option number or your own answer."
                ),
                [_] => format!("Request {index}. Reply `/answer {index} <text>`."),
                _ => format!(
                    "Request {index}. Reply `/answer {index}` followed by one line per question, in order: an option number (several separated by commas where you may pick any) or your own answer."
                ),
            }
        }
        InteractionKind::Permission { .. } if kind.is_resource_request() => format!(
            "Request {index}. Reply `/allow {index}` for this turn, `/allow {index} session` for this session, or `/deny {index}`."
        ),
        InteractionKind::Permission { .. } if !kind.allows_session() => {
            format!("Request {index}. Reply `/allow {index}` once or `/deny {index}`.")
        }
        InteractionKind::Permission { prefix_rule, .. } => {
            let prefix = if prefix_rule.is_some() {
                format!(" `/allow {index} prefix`,")
            } else {
                String::new()
            };
            format!(
                "Request {index}. Reply `/allow {index}`, `/allow {index} session`,{prefix} or `/deny {index}`."
            )
        }
        InteractionKind::PlanApproval { .. } => format!(
            "Request {index}. Reply `/allow {index}` to run the plan or `/deny {index}` to keep planning."
        ),
        InteractionKind::HostCoordination { .. } => String::new(),
    }
}

fn button_rows(kind: &InteractionKind) -> Vec<Vec<(String, InteractionResponse)>> {
    match kind {
        // A button answers the whole request, so only a single single-choice
        // question gets one per option; anything else is answered by command.
        InteractionKind::Question { .. } => match kind.questions().as_deref() {
            Some([question]) if !question.multi_select => question
                .options
                .iter()
                .map(|option| {
                    let response =
                        InteractionResponse::Answers(vec![AskAnswer::option(&option.label)]);
                    vec![(option.label.clone(), response.for_request(kind))]
                })
                .collect(),
            _ => Vec::new(),
        },
        InteractionKind::Permission { .. } if kind.is_resource_request() => vec![
            vec![
                (
                    "Allow for this turn".to_owned(),
                    InteractionResponse::Permission(PermissionDecision::AllowTurn),
                ),
                (
                    "Allow for this session".to_owned(),
                    InteractionResponse::Permission(PermissionDecision::AllowResourcesSession),
                ),
            ],
            vec![(
                "Deny".to_owned(),
                InteractionResponse::Permission(PermissionDecision::Deny),
            )],
        ],
        InteractionKind::Permission { .. } if !kind.allows_session() => vec![vec![
            (
                "Allow once".to_owned(),
                InteractionResponse::Permission(if kind.is_scoped_permission() {
                    PermissionDecision::AllowScopedOnce
                } else {
                    PermissionDecision::AllowOnce
                }),
            ),
            (
                "Deny".to_owned(),
                InteractionResponse::Permission(PermissionDecision::Deny),
            ),
        ]],
        InteractionKind::Permission { prefix_rule, .. } => {
            let mut answer = vec![vec![
                (
                    "Allow once".to_owned(),
                    InteractionResponse::Permission(PermissionDecision::AllowOnce),
                ),
                (
                    "Allow session".to_owned(),
                    InteractionResponse::Permission(PermissionDecision::AllowSession),
                ),
            ]];
            if prefix_rule.is_some() {
                answer.push(vec![(
                    "Allow prefix for session".to_owned(),
                    InteractionResponse::Permission(PermissionDecision::AllowPrefix),
                )]);
            }
            answer.push(vec![(
                "Deny".to_owned(),
                InteractionResponse::Permission(PermissionDecision::Deny),
            )]);
            answer
        }
        InteractionKind::PlanApproval { .. } => vec![
            vec![
                (
                    "Run plan".to_owned(),
                    InteractionResponse::Plan(PlanDecision::Execute),
                ),
                (
                    "Keep planning".to_owned(),
                    InteractionResponse::Plan(PlanDecision::KeepPlanning),
                ),
            ],
            vec![(
                "Deny".to_owned(),
                InteractionResponse::Plan(PlanDecision::Deny),
            )],
        ],
        InteractionKind::HostCoordination { .. } => Vec::new(),
    }
}

/// The body shown after an interaction is no longer pending.
pub fn resolved_body(body: &str, note: &str) -> String {
    format!("{body}\n\n_{note}_")
}

/// Format an inline code span using a backtick delimiter strictly longer than
/// any run of backticks inside `text`.
fn inline_code_span(text: &str) -> String {
    let mut max_run = 0usize;
    let mut run = 0usize;
    for ch in text.chars() {
        if ch == '`' {
            run += 1;
            max_run = max_run.max(run);
        } else {
            run = 0;
        }
    }
    let delim = "`".repeat(max_run + 1);
    if text.starts_with('`') || text.ends_with('`') {
        format!("{delim} {text} {delim}")
    } else {
        format!("{delim}{text}{delim}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_coordination_can_only_be_handled_by_the_originating_frontend() {
        use crate::protocol::host_task::HostCoordinationRequest;

        let mut pending = PendingInteractions::new();
        let mut tokens = TokenRegistry::new();
        let kind = InteractionKind::HostCoordination {
            request: HostCoordinationRequest::Discover,
        };
        let documents =
            request_documents(1, &kind, &caps(Some((4, 4, 64))), &mut tokens, &mut pending);
        assert_eq!(documents.len(), 1);
        assert!(documents[0].buttons.is_empty());
        assert!(pending.is_empty());
        assert!(tokens.is_empty());
    }

    fn caps(buttons: Option<(usize, usize, usize)>) -> Capabilities {
        let mut capabilities = Capabilities::minimal(4096);
        if let Some((max_rows, max_per_row, max_bytes)) = buttons {
            capabilities.buttons = ButtonsCapability {
                supported: true,
                max_rows,
                max_per_row,
                callback_data_max_bytes: max_bytes,
            };
        }
        capabilities
    }

    fn permission() -> InteractionKind {
        InteractionKind::Permission {
            reason: None,
            prefix_rule: None,
            tool_name: "write".to_owned(),
            input: serde_json::json!({"path": "a.txt"}),
            requested_by: None,
            owner_only: false,
            once_only: false,
        }
    }

    #[test]
    fn permission_inputs_with_backticks_use_a_longer_dynamic_fence() {
        let triple = InteractionKind::Permission {
            reason: None,
            prefix_rule: None,
            tool_name: "write".to_owned(),
            input: serde_json::json!({"content": "```rust\nfn main() {}\n```"}),
            requested_by: None,
            owner_only: false,
            once_only: false,
        };
        let body = describe(&triple);
        assert!(body.contains("\n````json\n"), "{body}");
        assert!(body.ends_with("\n````"), "{body}");
    }

    #[test]
    fn button_tokens_fit_the_callback_limit() {
        let mut tokens = TokenRegistry::new();
        let rows = button_rows(&permission());
        let buttons = tokens
            .register(7, rows, &caps(Some((4, 2, 12))).buttons)
            .expect("buttons");
        for button in buttons.iter().flatten() {
            assert!(button.value.len() <= 12, "{}", button.value);
        }
        let resolved = tokens
            .resolve(&buttons[0][0].value)
            .expect("first button resolves");
        assert_eq!(resolved.interaction_id, 7);
        assert_eq!(
            resolved.response,
            InteractionResponse::Permission(PermissionDecision::AllowOnce)
        );
    }

    #[test]
    fn a_button_from_an_earlier_registry_never_resolves() {
        let limits = caps(Some((4, 4, 64))).buttons;
        let mut before = TokenRegistry::new();
        let old = before
            .register(
                7,
                vec![vec![(
                    "Deny".to_owned(),
                    InteractionResponse::Permission(PermissionDecision::Deny),
                )]],
                &limits,
            )
            .expect("old buttons");
        // A restart, `/new`, `/use`, or interaction reset starts a new registry.
        let mut after = TokenRegistry::new();
        let new = after
            .register(
                8,
                vec![vec![(
                    "Allow session".to_owned(),
                    InteractionResponse::Permission(PermissionDecision::AllowSession),
                )]],
                &limits,
            )
            .expect("new buttons");
        assert!(after.resolve(&old[0][0].value).is_none());
        assert_eq!(
            after
                .resolve(&new[0][0].value)
                .map(|reply| reply.interaction_id),
            Some(8)
        );
    }

    #[test]
    fn a_limit_shorter_than_one_token_falls_back_to_numbered_text() {
        let capabilities = caps(Some((4, 2, 4)));
        let mut tokens = TokenRegistry::new();
        let mut pending = PendingInteractions::new();
        let documents =
            request_documents(1, &permission(), &capabilities, &mut tokens, &mut pending);
        assert!(tokens.is_empty());
        assert!(documents[0].buttons.is_empty());
        assert_eq!(pending.len(), 1);
    }

    #[test]
    fn a_question_with_too_many_choices_uses_the_numbered_fallback() {
        let kind = InteractionKind::Question {
            question: "Which model?".to_owned(),
            choices: (0..5).map(|index| format!("choice {index}")).collect(),
            questions: Vec::new(),
            target: None,
        };
        let capabilities = caps(Some((2, 2, 64)));
        let mut tokens = TokenRegistry::new();
        let mut pending = PendingInteractions::new();
        let documents = request_documents(2, &kind, &capabilities, &mut tokens, &mut pending);
        assert!(documents[0].buttons.is_empty());
        assert!(documents[0].markdown.contains("`/answer 1 <text>`"));
        assert!(documents[0].markdown.contains("2. choice 1"));
    }

    #[test]
    fn numbered_commands_map_to_interaction_replies() {
        let mut pending = PendingInteractions::new();
        assert_eq!(pending.push(11, &permission()), Some(1));
        let question = InteractionKind::Question {
            question: "Where?".to_owned(),
            choices: vec!["spring".to_owned(), "autumn".to_owned()],
            questions: Vec::new(),
            target: None,
        };
        assert_eq!(pending.push(12, &question), Some(2));

        assert_eq!(
            resolve_command(
                &pending,
                &InteractionCommand::Allow {
                    index: 1,
                    session: true
                }
            ),
            Ok((
                11,
                InteractionResponse::Permission(PermissionDecision::AllowSession)
            ))
        );
        assert_eq!(
            resolve_command(
                &pending,
                &InteractionCommand::Allow {
                    index: 1,
                    session: false
                }
            ),
            Ok((
                11,
                InteractionResponse::Permission(PermissionDecision::AllowOnce)
            ))
        );
        assert_eq!(
            resolve_command(&pending, &InteractionCommand::Deny { index: 1 }),
            Ok((
                11,
                InteractionResponse::Permission(PermissionDecision::Deny)
            ))
        );
        assert!(
            resolve_command(
                &pending,
                &InteractionCommand::Allow {
                    index: 3,
                    session: false
                }
            )
            .is_err()
        );
        assert!(resolve_command(&pending, &InteractionCommand::Deny { index: 2 }).is_err());
        let mut explicit = permission();
        if let InteractionKind::Permission { once_only, .. } = &mut explicit {
            *once_only = true;
        }
        let index = pending.push(10, &explicit).unwrap();
        let session = InteractionCommand::Allow {
            index,
            session: true,
        };
        assert!(resolve_command(&pending, &session).is_err());
        let scoped = InteractionKind::Permission {
            tool_name: "bash".into(),
            input: serde_json::json!({
                "sandboxPermissions":"with_additional_permissions",
                "command":"echo ok",
                "additionalPermissions":{"fileSystem":{"readRoots":["/sdk"]}}
            }),
            owner_only: true,
            once_only: false,
            requested_by: None,
            reason: None,
            prefix_rule: None,
        };
        // A reply to a resolved request can arrive after the next command
        // has asked for a different directory, even across a reconnect.
        pending.clear();
        let stale = InteractionCommand::Allow {
            index: 1,
            session: false,
        };
        let previous = pending.push(13, &scoped).unwrap();
        assert!(resolve_command(&pending, &stale).is_err());
        assert!(pending.remove(13));
        let index = pending.push(14, &scoped).unwrap();
        assert!(
            resolve_command(
                &pending,
                &InteractionCommand::Allow {
                    index: previous,
                    session: false
                }
            )
            .is_err()
        );
        assert!(
            resolve_command(
                &pending,
                &InteractionCommand::Allow {
                    index,
                    session: true
                }
            )
            .is_err()
        );
        let Some(crate::im::commands::ChatCommand::Interaction(approval)) =
            crate::im::commands::parse(&format!("/allow {index} once"))
        else {
            panic!("scoped request number was not accepted");
        };
        assert_eq!(
            resolve_command(&pending, &approval),
            Ok((
                14,
                InteractionResponse::Permission(PermissionDecision::AllowScopedOnce)
            ))
        );
    }

    #[test]
    fn resource_approvals_are_bound_to_the_number_and_duration_offered() {
        let resource = InteractionKind::Permission {
            tool_name: "request_permissions".into(),
            input: serde_json::json!({
                "additionalPermissions":{"fileSystem":{"readRoots":["/sdk"]}},
                "approvalScope":{"workspace":"/project"},
                "justification":"Read SDK metadata"
            }),
            owner_only: true,
            once_only: false,
            requested_by: None,
            reason: None,
            prefix_rule: None,
        };
        let mut pending = PendingInteractions::new();
        let old = pending.push(15, &resource).unwrap();
        pending.remove(15);
        let index = pending.push(16, &resource).unwrap();
        let reply = |text: &str| {
            let Some(crate::im::commands::ChatCommand::Interaction(command)) =
                crate::im::commands::parse(text)
            else {
                panic!("unrecognized command {text}");
            };
            resolve_command(&pending, &command)
        };
        assert!(reply(&format!("/allow {old}")).is_err());
        assert!(reply(&format!("/allow {index} once")).is_err());
        for (command, decision) in [
            (format!("/allow {index}"), PermissionDecision::AllowTurn),
            (
                format!("/allow {index} session"),
                PermissionDecision::AllowResourcesSession,
            ),
            (format!("/deny {index}"), PermissionDecision::Deny),
        ] {
            assert_eq!(
                reply(&command),
                Ok((16, InteractionResponse::Permission(decision)))
            );
        }
    }

    #[test]
    fn button_interactions_are_not_numbered() {
        let capabilities = caps(Some((3, 2, 64)));
        let mut tokens = TokenRegistry::new();
        let mut pending = PendingInteractions::new();
        let documents =
            request_documents(4, &permission(), &capabilities, &mut tokens, &mut pending);
        assert!(!documents.last().expect("documents").buttons.is_empty());
        assert!(
            resolve_command(
                &pending,
                &InteractionCommand::Allow {
                    index: 1,
                    session: false
                }
            )
            .is_err(),
            "a prompt answered by buttons must not also register a numbered reply"
        );
    }

    #[test]
    fn a_question_with_buttons_still_takes_an_answer_in_the_users_own_words() {
        let kind = InteractionKind::Question {
            question: "Which?".to_owned(),
            choices: vec!["a".to_owned(), "b".to_owned()],
            questions: Vec::new(),
            target: None,
        };
        let capabilities = caps(Some((3, 2, 64)));
        let mut tokens = TokenRegistry::new();
        let mut pending = PendingInteractions::new();
        let documents = request_documents(3, &kind, &capabilities, &mut tokens, &mut pending);
        assert_eq!(documents.last().expect("documents").buttons.len(), 2);
        assert_eq!(
            resolve_command(
                &pending,
                &InteractionCommand::Answer {
                    index: 1,
                    text: "neither".to_owned()
                }
            ),
            Ok((3, InteractionResponse::Answer("neither".to_owned())))
        );
    }

    fn options(labels: &[&str]) -> Vec<crate::protocol::AskOption> {
        labels
            .iter()
            .map(|label| crate::protocol::AskOption {
                label: (*label).to_owned(),
                description: None,
            })
            .collect()
    }

    fn form() -> InteractionKind {
        InteractionKind::ask(vec![
            AskQuestion {
                question: "Which database?".to_owned(),
                header: Some("Database".to_owned()),
                options: vec![
                    crate::protocol::AskOption {
                        label: "Postgres".to_owned(),
                        description: Some("Recommended".to_owned()),
                    },
                    crate::protocol::AskOption {
                        label: "SQLite".to_owned(),
                        description: None,
                    },
                ],
                multi_select: false,
            },
            AskQuestion {
                question: "Which features?".to_owned(),
                header: None,
                options: options(&["Auth", "Audit log", "Webhooks"]),
                multi_select: true,
            },
        ])
    }

    #[test]
    fn a_form_lists_its_questions_and_takes_a_line_each() {
        let kind = form();
        let capabilities = caps(Some((4, 2, 64)));
        let mut tokens = TokenRegistry::new();
        let mut pending = PendingInteractions::new();
        let documents = request_documents(5, &kind, &capabilities, &mut tokens, &mut pending);
        assert!(documents.last().expect("documents").buttons.is_empty());
        let markdown = &documents[0].markdown;
        assert!(markdown.contains("**Questions (2)**"), "{markdown}");
        assert!(
            markdown.contains("**2.** Which features? _(pick any)_"),
            "{markdown}"
        );

        assert_eq!(
            resolve_command(
                &pending,
                &InteractionCommand::Answer {
                    index: 1,
                    text: "postgres\n1, 3".to_owned()
                }
            ),
            Ok((
                5,
                InteractionResponse::Answers(vec![
                    AskAnswer::option("Postgres"),
                    AskAnswer {
                        selected: vec!["Auth".to_owned(), "Webhooks".to_owned()],
                        text: None,
                    },
                ])
            ))
        );
        let error = resolve_command(
            &pending,
            &InteractionCommand::Answer {
                index: 1,
                text: "postgres".to_owned(),
            },
        )
        .expect_err("one line cannot answer two questions");
        assert!(error.contains("2 questions"), "{error}");
    }

    #[test]
    fn a_single_form_question_gets_buttons_with_structured_answers() {
        let kind = InteractionKind::ask(vec![AskQuestion {
            question: "Which?".to_owned(),
            header: None,
            options: options(&["a", "b"]),
            multi_select: false,
        }]);
        let capabilities = caps(Some((4, 2, 64)));
        let mut tokens = TokenRegistry::new();
        let mut pending = PendingInteractions::new();
        let documents = request_documents(6, &kind, &capabilities, &mut tokens, &mut pending);
        let button = documents
            .last()
            .and_then(|document| document.buttons.first())
            .and_then(|row| row.first())
            .expect("one button per option");
        assert_eq!(
            tokens
                .resolve(&button.value)
                .map(|reply| reply.response.clone()),
            Some(InteractionResponse::Answers(vec![AskAnswer::option("a")])),
            "a single-select form question is answerable with one button press"
        );

        let multi = InteractionKind::ask(vec![AskQuestion {
            question: "Which?".to_owned(),
            header: None,
            options: options(&["a", "b"]),
            multi_select: true,
        }]);
        let mut tokens = TokenRegistry::new();
        let mut pending = PendingInteractions::new();
        let documents = request_documents(7, &multi, &capabilities, &mut tokens, &mut pending);
        assert!(documents.iter().all(|document| document.buttons.is_empty()));
        assert!(numbered_fallback(1, &multi).contains("separated by commas"));
    }

    #[test]
    fn forgetting_an_interaction_invalidates_its_tokens() {
        let mut tokens = TokenRegistry::new();
        let rows = button_rows(&permission());
        let buttons = tokens
            .register(9, rows, &caps(Some((4, 2, 64))).buttons)
            .expect("buttons");
        let value = buttons[1][0].value.clone();
        assert!(tokens.resolve(&value).is_some());
        tokens.forget_interaction(9);
        assert!(tokens.resolve(&value).is_none());
        assert!(tokens.is_empty());
    }

    #[test]
    fn removing_earlier_pending_interaction_preserves_later_request_numbers() {
        let mut pending = PendingInteractions::new();
        assert_eq!(pending.push(10, &permission()), Some(1));
        assert_eq!(pending.push(20, &permission()), Some(2));
        assert_eq!(pending.push(30, &permission()), Some(3));

        assert!(pending.remove(10));
        assert!(
            resolve_command(
                &pending,
                &InteractionCommand::Allow {
                    index: 1,
                    session: false
                }
            )
            .is_err(),
            "resolved request 1 must not misroute to request 2"
        );
        assert_eq!(
            resolve_command(
                &pending,
                &InteractionCommand::Allow {
                    index: 2,
                    session: false
                }
            )
            .expect("request 2 stays at index 2")
            .0,
            20
        );
        assert_eq!(
            resolve_command(
                &pending,
                &InteractionCommand::Allow {
                    index: 3,
                    session: false
                }
            )
            .expect("request 3 stays at index 3")
            .0,
            30
        );
        // Re-pushing for fallback preserves its assigned number.
        assert_eq!(pending.push(20, &permission()), Some(2));
        assert!(pending.remove(20));
        assert!(pending.remove(30));
        // Once all requests drain, numbering resets cleanly to 1.
        assert_eq!(pending.push(40, &permission()), Some(1));
    }
}
