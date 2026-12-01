# Side questions (`/btw`)

`/btw <question>` asks the session's model a quick question about the
conversation without adding anything to it. Use it to check what the agent is
doing, what a file it read said, or why it chose an approach, without
interrupting the turn in progress or putting the exchange in the history.

```
/btw why did you skip the integration tests?
```

`/btw` on its own lists the side questions asked so far, so an earlier answer
can be reopened.

## Behavior

- **Works while the agent runs.** The question is answered beside the running
  turn. The turn keeps going, and its queued steering and follow-ups are
  unaffected.
- **Reads the conversation as it stands.** That includes the current turn's
  finished tool calls. A tool call still running reads to the model as
  "still running".
- **Answers from context only.** The model may not call tools for the answer.
  When the conversation does not show what the question needs, the answer says
  what would have to be checked.
- **Stays out of the conversation.** Neither the question nor the answer is
  sent with later requests. The session keeps them beside the conversation, in
  a `model_usage` entry with reason `side_question`, together with the
  request's token usage. That entry feeds the token and spend totals on the
  `/session` page and in the status band, and lets the `/btw` list show the
  question after a restart or `/resume`. The entry is written once the running turn finishes.
- **Reuses the prompt cache.** The request carries the same system prompt and
  tools as the conversation's own requests, with tool choice set to none, so
  providers with prompt caching serve most of it from the cache. It uses no
  provider-side continuation state: Codex requests go over SSE, and Anthropic
  requests set `disable_continuation`.

## The card

The answer appears in a card docked above the editor, under the pinned plan.
The transcript keeps scrolling above it.

```
── btw 3/3 · which files did you change so far? ──────────── esc close ─
   So far I changed three files:
   - src/loader.rs: reads config.toml before the defaults
   ↳ ↓ 4 more · pageup/pagedown or wheel to scroll
```

- A spinner in the rule shows the answer is still arriving. `✗` marks a failed
  question, and the card says why.
- With more than one question in the tab, the rule shows the question's place
  in the history, such as `3/3`.
- An answer taller than two fifths of the screen scrolls:
  - **PageUp/PageDown** move it a page at a time. They do this only while the
    card has more to show; otherwise they keep paging the transcript.
  - The **mouse wheel** over the card moves it three rows at a time.
  - While the answer streams, the card follows its newest rows. Scrolling to
    the bottom follows them again.
  - The footer counts the rows above and below.
- Once the answer is in, the footer says it was not added to the
  conversation, what it cost, and how to list the earlier questions.
- **Esc**, or a click on the rule, closes the card. While the card is open,
  the first Esc closes it and the next one interrupts the agent; the working
  row's hint changes to match.
- A full-screen panel (`/session`, `/todos`, a picker) hides the card until the
  panel closes.

## Earlier questions

`/btw` without a question opens the **Side questions** list. It shows newest
first, with each question, when it was asked, and the first line of its answer.

```
╭──────────────────────────────────────────────────────────────────────╮
│ Side questions · 3                                                   │
│ → which files did you change so far?                         just now │
│     So far I changed three files.                                    │
│   is the footer change backwards compatible?                  14m ago │
│     Yes: the old keys still parse, and the new one is optional.      │
│ ↑↓ select · enter reopen · esc close                                 │
╰──────────────────────────────────────────────────────────────────────╯
```

- ↑/↓ (or PageUp/PageDown, Home/End) walk the list.
- Enter, or a click on the selected row, reopens that question's answer in the
  card, from the top.
- Esc closes the list.
- The list opens on the question the card shows, or on the newest one.
- With no questions yet, `/btw` alone says what it takes.

The tab keeps every question asked in it, including failed ones; failed ones
are not saved with the session. A question whose answer is still being written
leaves the history when you close its card, because closing stops it, or when
you ask another question. A tab that opens or resumes a session starts from the
questions that session kept.

## Limits

- Local sessions only. A remote session reports that `/btw` is available in
  local sessions.
- One question is answered at a time per tab.
- The answer cannot be copied with the transcript selection.

## Automatic session titles

A request of the same kind names a session. When you send the first message of
a session you have not named, the TUI asks the session's model for a short
title of that message, beside the turn the message starts, so the turn does not
wait for it. The request carries only the message (its first 2,000 characters)
and a few instructions: no tools, no conversation, and no reasoning effort. The
tab reads the start of your message as its title until the answer arrives, then
takes the model's title, and the session keeps it as its name, as if you had
set it with `/rename`. The title belongs to the conversation that requested it.
If the tab starts another conversation first, the new conversation keeps its
own name and usage totals. A name you set before the answer arrives stays, and a
request that fails or takes longer than a minute leaves the session unnamed.
Vanora counts the title request's tokens and spend when the original session is
idle. If you switch conversations or close the tab, a saved session still
receives its pending usage after its current writer finishes. Closing an unsaved
draft leaves it unsaved. Like `/btw`, automatic titles run in local sessions only.
