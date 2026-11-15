# Agent goals and TODOs

Vanora keeps the session's overall objective separate from its actionable
checklist. The model can update both through built-in tools, and the runtime
persists changes with the session so they survive a restart and resume.

## Goal

Use the `goal` tool for one substantial objective attached to the conversation:

```json
{"action":"set","title":"Implement the provider retry policy","description":"Preserve streaming behavior and retry-after handling."}
{"action":"update","progress":"Request classification is implemented; retry handling remains."}
{"action":"get"}
{"action":"complete","summary":"Retry policy is implemented and reviewed."}
```

The current lifecycle is `active` or `completed`. Setting a new goal replaces
the retained goal record. The goal is session-scoped and is returned by RPC
`get_state`.

## TODO checklist

Use the `todo` tool to track concrete steps under the broader goal:

```json
{"action":"add","title":"Map provider retry headers"}
{"action":"add","title":"Handle retry delay","details":"Respect Retry-After and cancellation."}
{"action":"list"}
{"action":"update","id":2,"status":"in_progress"}
{"action":"update","id":2,"status":"completed"}
{"action":"remove","id":1}
{"action":"clear"}
```

Each item has a stable session-local ID, optional details, and one of `pending`,
`in_progress`, `completed`, or `blocked` statuses. `get_state` returns the
current list under `todos`; the tool's result is also visible in the assistant
transcript. The TUI does not yet have a dedicated checklist panel.

TODO items are metadata only: they do not schedule or execute work by
themselves. Vanora Durable, which will add restartable task execution, remains a
separate unfinished capability.
