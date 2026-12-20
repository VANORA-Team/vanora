# Side questions (`/btw`)

`/btw <question>` asks the session's model a question about the current
conversation without interrupting an active turn or adding the exchange to the
conversation history.

```text
/btw why did you skip the integration tests?
```

Run `/btw` with no arguments to list and reopen earlier side questions.

## Behavior

- **Non-interrupting:** runs alongside an active turn without affecting queued
  steering or follow-ups.
- **Current context snapshot:** sees the conversation and completed tool calls
  so far; in-flight tool calls appear as `"still running"`.
- **No tools:** answered strictly from context (tool choice set to `none`).
- **Excluded from future prompts:** saved outside the conversation as a
  `model_usage` entry (`reason: "side_question"`) once the active turn finishes,
  counting toward `/session` and status-band token/spend totals and remaining
  readable after restart or `/resume`.
- **Prompt cache reuse** lets side questions share the conversation's system
  prompt and tool declarations without changing provider continuation state.
  OpenAI Responses and Codex use SSE. Anthropic sets `disable_continuation`.

## The card

Answers stream into a separate card while the transcript keeps scrolling:

```text
── btw 3/3 · which files did you change so far? ──────────── esc close ─
   So far I changed three files:
   - src/loader.rs: reads config.toml before the defaults
   ↳ ↓ 4 more · pageup/pagedown or wheel to scroll
```

- Failed questions display their error in the card.
- Answers taller than 40% of the viewport scroll with `PageUp`/`PageDown`
  (falling through to the transcript at the card edges) or mouse wheel (three
  rows per step). Streaming auto-follows when scrolled to the bottom.
- `Esc` or clicking the header rule closes the card (the next `Esc` interrupts
  an active agent turn).
- Full-screen panels (`/session`, `/todos`, pickers) hide the card until closed.

## Earlier questions

`/btw` opens the **Side questions** list (newest first, focused on the active
card or newest entry):

```text
╭──────────────────────────────────────────────────────────────────────╮
│ Side questions · 3                                                   │
│ → which files did you change so far?                         just now │
│     So far I changed three files.                                    │
│   is the footer change backwards compatible?                  14m ago │
│     Yes: the old keys still parse, and the new one is optional.      │
│ ↑↓ select · enter reopen · esc close                                 │
╰──────────────────────────────────────────────────────────────────────╯
```

Navigate with `↑`/`↓`, `PageUp`/`PageDown`, or `Home`/`End`; press `Enter` (or
click a row) to reopen an answer; press `Esc` to close.

Tabs retain all questions from the current session in memory, including failed
ones, though failed entries are not persisted. Closing a card or asking a new
question while an answer is streaming cancels it and drops it from history.

## Limits

- Asking needs owner, paired-device or full access to the conversation.
- One active side question per tab at a time.
- Card text is not included in transcript selection copy.

## Automatic session titles

When an unnamed conversation open in a terminal on this machine receives its
first message, from any client, the Core sends a parallel request with the
first 2,000 characters (no tools, history, or reasoning effort) to generate a
short title. Until it arrives, the tab shows the start of your message; once
returned, the title is saved as if set with `/rename` and every client shows
it. A manual rename takes precedence, and requests that fail or exceed one
minute leave the conversation unnamed. The title's usage is recorded with the
conversation it names.
