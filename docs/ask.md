# Asking the user (`ask`)

The `ask` tool sends up to eight related questions to the user in one call,
with two modes:

- **Non-blocking (default):** posts the questions and returns
  `{"status":"pending","questionId":N}` immediately so the agent can continue
  independent work. Answers arrive later as a user message and start a
  follow-up run if the session is idle. Questions stay answerable after the
  turn ends.
- **Blocking (`"blocking": true`):** waits for the user's reply and returns the
  answers directly as the tool result. Subagents and delegated Host tasks
  ([server.md](server.md)) always use blocking mode.

## The tool

```json
{
  "questions": [
    {
      "question": "Which database should the service use?",
      "header": "Database",
      "options": [
        {"label": "Postgres", "description": "Recommended: the ops team already runs it"},
        {"label": "SQLite", "description": "Zero setup, a single file next to the binary"}
      ]
    },
    {
      "question": "Which features should ship in the first release?",
      "header": "Features",
      "options": [
        {"label": "Auth"},
        {"label": "Audit log"},
        {"label": "Webhooks"}
      ],
      "multi_select": true
    }
  ],
  "blocking": true
}
```

| Field | Meaning |
| --- | --- |
| `questions` | One to eight questions. |
| `question` | Full question text. |
| `header` | Optional short tab/list label. |
| `options` | Up to six choices, each with a unique `label` (case- and whitespace-insensitive) and optional `description`. Omit for free-text questions. |
| `multi_select` | Optional boolean allowing multiple selections (requires `options`). |
| `blocking` | Optional boolean, default `false`. Wait inside the tool call when `true`. |

Users can always supply free-text answers instead of (or alongside) options, so
an explicit `"Other"` option is unnecessary.

### The answers

Blocking calls return one line per question:

```text
The user answered:
- Which database should the service use? → Postgres
- Which features should ship in the first release? → Auth, Webhooks; in their own words: and a CSV export
```

Non-blocking answers arrive as a user message referencing `questionId`:

```text
The user answered your earlier question (questionId 7):
- Which database should the service use? → Postgres
- Which features should ship in the first release? → Auth, Webhooks; in their own words: and a CSV export
```

Unanswered questions appear as `(no answer)`. Blocking tool details store
`{"answers": [{"selected": [...], "text": "..."}]}` in question order.
CodeMode scripts awaiting `tools.ask(...)` receive
`{"answers": [{"question", "selected", "text"}]}`.

Cancelling a blocking call in the TUI cancels the active turn. Elsewhere,
dismissing its questions fails the call and the turn goes on. Dismissing a
non-blocking form leaves the questions unanswered. Calls fail when no
interactive frontend is attached; non-blocking calls also fail in one-shot runs
that cannot accept later messages.

`ask` is read-only and requires no permission prompt, including in plan mode
and `read-only` sessions.

## Answering in the TUI

Multi-question forms show one tab per question; `agent keeps working` indicates
a non-blocking form. If a form exceeds the area above the editor, scroll with
`PageUp`/`PageDown`.

```text
 ╭─ ? ✓ Database  Features  Q3 · agent keeps working ──────────────────────╮
 │ Which features should ship in the first release?                         │
 │                                                                          │
 │   [x] Auth                                                               │
 │ ❯ [ ] Audit log                                                          │
 │   [x] Webhooks                                                           │
 │   [x] and a CSV export                                                   │
 ╰─ ↑↓ move · space check · type to add your own · tab switch · enter next · esc dismiss ─╯
 ? and a CSV export
```

Every question includes a free-text row (`✎ Type your own answer`) at the end.

- **`↑`/`↓`**: move between options and the free-text row (and through lines of
  a multi-line answer).
- **Typing / pasting**: moves focus to the free-text row, backed by the editor
  line below.
- **`Space`**: toggle a multi-select option, or insert a space on the free-text
  row.
- **Submission value**: checked options (or the highlighted option if none are
  checked) combined with any typed text. Keeping text while an option is
  highlighted appends it to that option (marked with `+`). Submitting the
  free-text row with nothing checked sends the text alone.
- **`Enter`**: confirm the current question and advance; confirming the last
  sends all answers.
- **`Tab` / `Shift+Tab`**: switch tabs without confirming, preserving edits.
- **`Shift+Enter` / `Ctrl+J`**: insert a newline.
- **`Esc`**: cancels the turn on a blocking form, or dismisses a non-blocking
  form (a second `Esc` interrupts a running turn).

A blocking prompt (such as a permission request) temporarily suspends an open
non-blocking form and restores its draft afterward.

In the transcript, blocking calls display their questions and answers inline.
Non-blocking answers appear as a user message headed *Answered the agent's
questions* (`Answers sent` shows until a busy agent processes them).

## Answering elsewhere

- **Line prompt** (`vanora -p` with a TTY): questions print one at a time with
  numbered options. Reply with a number (comma-separated for multi-select), an
  option label, or free text. Numbers within the option count select by
  position; other numbers can match a label. Once the input has ended, open and
  later questions are dismissed and approvals are denied.
- **Editors** ([acp.md](acp.md)): questions open as a form. Declining the form
  dismisses them. An editor that cannot show forms prints the first question as
  a message and dismisses them at once; answer in your next prompt.
- **Chat bridges** (`vanora im`): single-choice single-question forms render as
  buttons where supported, plus `/answer <request> <text>` for free text. Other
  forms use `/answer <request>` followed by one line per question.

## Protocol

Server and JSON-mode clients receive `interaction_request` with
`kind.type: "question"` (`deferred: true` when non-blocking):

```json
{"type":"interaction_request","id":7,"deferred":true,"kind":{
  "type":"question",
  "question":"Which database should the service use?",
  "choices":["Postgres","SQLite"],
  "questions":[
    {"question":"Which database should the service use?","header":"Database",
     "options":[{"label":"Postgres","description":"Recommended: the ops team already runs it"},
                {"label":"SQLite","description":"Zero setup, a single file next to the binary"}]},
    {"question":"Which features should ship in the first release?","header":"Features",
     "options":[{"label":"Auth"},{"label":"Audit log"},{"label":"Webhooks"}],
     "multi_select":true}
  ]}}
```

`question` and `choices` mirror the first question for single-question clients.

Reply with one `answers` object per question in order (`selected` uses exact
option labels; `text` holds free text; either may be omitted):

```json
{"type":"reply_interaction","id":"r1","interactionId":7,
 "response":{"type":"answers","value":[{"selected":["Postgres"]},{"selected":["Auth","Webhooks"],"text":"and a CSV export"}]}}
```

An empty list (`"value":[]`) dismisses the questions: a blocking call fails, and
a non-blocking one stays unanswered.

Any other answer count, an unknown label, or multiple labels on a single-choice
question returns `wrong_kind` and leaves the request pending.

Single-string replies (`{"type":"answer","value":"..."}`) are also accepted and
parsed with the same rules as the line prompt (one line per question for
multi-question forms).
