# Asking the user (`ask`)

The `ask` tool lets the agent put questions to the user when a decision is
theirs to make: which approach to take, which of several matching files was
meant, whether an assumption holds. One call asks up to eight related
questions together, so the user sees the whole decision at once and answers
it in one go instead of being interrupted several times.

When an answer is needed for part of the task, the agent calls `ask` before
ending the turn to wait for a reply.

The questions are asked in one of two modes:

- **Non-blocking (the default).** The questions are posted and the call
  returns at once with `{"status":"pending","questionId":N}`. The agent keeps
  working on whatever does not depend on the answers. The answers reach the
  session later as a user message, and start a follow-up run if the session
  is idle by then. The questions stay answerable after the turn that asked
  them ends.
- **Blocking (`"blocking": true`).** The call waits until the user answers and
  returns the answers as its result. The agent uses it when no meaningful work
  can go on without them. Subagents always ask this way, and so does a
  delegated Host task (see [server.md](server.md)), whose worker retires when
  its run settles.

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
|---|---|
| `questions` | One to eight questions, asked together. |
| `question` | The full question. |
| `header` | Optional short label (a word or two) that names the question in a tab or a list. |
| `options` | Optional answers to pick from, up to six. Each has a `label` (a few words, unique within the question, ignoring case and surrounding whitespace) and an optional `description` of what it means or implies. Without options the question is answered in the user's own words. |
| `multi_select` | Optional. `true` lets the user pick several options. It needs options. |
| `blocking` | Optional, default `false`. `true` waits for the answers inside the call. |

The user can always answer in their own words instead of, or (for a
multi-select question) as well as, picking options, so the agent never adds an
"Other" option.

The TUI wraps questions and option descriptions. When the question panel
exceeds the space above the editor, scroll the conversation with Page Up and
Page Down to read the full text while the answer controls stay at the bottom.

### The answers

The model reads one line per question. A blocking call returns:

```
The user answered:
- Which database should the service use? → Postgres
- Which features should ship in the first release? → Auth, Webhooks; in their own words: and a CSV export
```

A non-blocking call's answers arrive as a user message that names the
`questionId` the call returned:

```
The user answered your earlier question (questionId 7):
- Which database should the service use? → Postgres
- Which features should ship in the first release? → Auth, Webhooks; in their own words: and a CSV export
```

A question the user left unanswered reads `(no answer)`. A blocking call's
details carry the structured answers, `{"answers": [{"selected": [...],
"text": "..."}]}` in question order, which the transcript card renders. A
CodeMode script that awaits a blocking `tools.ask(...)` receives
`{"answers": [{"question", "selected", "text"}]}`.

If the user cancels a blocking call instead of answering, the turn is
cancelled, the same as cancelling a permission prompt. Dismissing a
non-blocking call's questions leaves the agent without an answer. Without a frontend that can ask, the call
fails and the model is told so; a non-blocking call also fails when the run has
no route for a later answer, such as a one-shot run.

`ask` is read-only: it never needs a permission prompt, and it works in plan
mode and under `read-only`.

## Answering in the TUI

The questions open in a panel docked above the editor, framed like a tool card
in the accent color. The answer is typed on the editor row under it. With
several questions the title has a tab per question; the current one is solid
and a confirmed one shows `✓`. A non-blocking form says `agent keeps working`
in its title.

```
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

Every question ends with an own-answer row, `✎ Type your own answer` (or a
checkbox on a multi-select question), so any question can be answered in the
user's own words, alone or together with options; a question without options
has only that row.

- **↑/↓** move the highlight through the options and the own-answer row, also
  while words are typed. On the own-answer row they move through the lines of
  a multi-line answer, and ↑ from its first line returns to the options with
  the words kept.
- **Typing or pasting text** moves the highlight to the own-answer row. It shows
  the first line of the answer. The editor below holds the full text. If you
  switch questions while the system clipboard is being read, Vanora discards
  the pending paste.
- **Space** checks or unchecks the highlighted option of a multi-select
  question, also while words are typed. On the own-answer row it types a
  space.
- **What is sent:** the checked options, or with none checked the highlighted
  option, plus the typed words. So a multi-select question takes its checked
  options and the words together, and on a single-choice question words kept
  while an option is highlighted are added to that option, which the
  own-answer row marks with `+`. With the highlight on the own-answer row and
  nothing checked, the words answer alone; without words, that row asks for
  them first.
- **Enter** confirms the current question and moves to the next one still
  waiting for an answer. Confirming the last one sends every answer.
- **Tab / Shift+Tab** move between questions without confirming. Each keeps
  its highlight, checks and typed text.
- **Shift+Enter** (or Ctrl+J) starts a new line in a typed answer.
- **Esc** cancels the turn a blocking form holds. On a non-blocking form it
  dismisses the questions instead: the turn, if one runs, goes on, and the
  agent gets no answer. A second Esc then interrupts a turn that is still
  running.

A non-blocking form stays on screen while the agent works and after its turn
ends. When a blocking prompt, such as a permission request, arrives in front
of it, the form is put aside with everything entered so far and comes back
where it was once that prompt is answered.

A terminal too short for the panel shows a two-row banner with the current
question, its place in the form and the highlighted option instead, and the
same keys apply.

The call stays in the transcript as an `ask` card that lists each question
with the answer it got, and says it is waiting while a blocking call waits.
A non-blocking call's card lists its questions; the answers show where the
agent reads them, as the user's own message headed *Answered the agent's
questions* with one `question → answer` line each, both live and when the
session is reopened. Answering sets the status to `Answers sent` until then,
since a busy agent reads them only after its current step. Answers given in
another client, such as a chat bridge, show the same way.

## Answering elsewhere

- **Line prompt** (`vanora -p` with an interactive terminal): each question is
  printed with numbered options, one at a time. Answer with an option number,
  several comma-separated numbers for a multi-select question, an option's
  label, or your own words. A number within the list selects that position.
  Other numeric replies can match a label such as a year.
- **Chat bridges** (`vanora im`): a form with one single-choice question gets
  one button per option where the platform has buttons, and the message still
  offers `/answer <request> <text>` for an answer in the user's own words.
  Otherwise the message lists the questions and asks for `/answer <request>`
  followed by one line per question, in order, using the same forms as the
  line prompt.

## Protocol

An `ask` call reaches server and JSON-mode clients as an `interaction_request`
whose kind is `question`, with `deferred: true` for a non-blocking call:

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

`questions` holds the whole form. `question` and `choices` repeat the first
question's text and option labels for clients written before forms existed.

Reply with one `answers` entry per question, in order. `selected` holds the
labels of the picked options, exactly as offered; `text` holds an answer in
the user's own words. Either may be left out.

```json
{"type":"reply_interaction","id":"r1","interactionId":7,
 "response":{"type":"answers","value":[{"selected":["Postgres"]},{"selected":["Auth","Webhooks"],"text":"and a CSV export"}]}}
```

A reply with the wrong number of answers, an unknown label, or more than one
label for a single-choice question is rejected with `wrong_kind`, and the
request stays pending.

The older `{"type":"answer","value":"..."}` reply is still accepted. Its text
is read the way the line prompt reads it: for one question it is that
question's answer; for several it must hold one line per question. A request
without `questions` comes from a Core that predates forms; the TUI and the
chat bridge answer it with the older reply.
