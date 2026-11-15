# Vanora server mode

`vanora serve` runs headless `AgentSession` workers in a long-lived process.
The current `serve` command exposes them over local HTTP and WebSocket: clients
send the existing `vanora-protocol` RPC records and receive RPC responses,
interaction requests, and agent events over one WebSocket connection.

Server mode does not inherently require HTTP. HTTP/WebSocket is the transport
implemented by the current `vanora serve` command. The session manager and
handles do not expose HTTP types, so another transport can attach to them; the
`vanora-server` crate currently packages that manager with its Axum adapter.
The separate `vanora --mode rpc` command uses JSONL over stdin/stdout for a
single agent process. It is useful for process-based clients, but it is not a
second transport for the long-lived multi-session server.

## Start the server

Choose a provider and model, then run:

```sh
VANORA_PROVIDER=anthropic vanora serve --model <model-id> --tool-dir .
```

If `VANORA_SERVER_TOKEN` is set, it must contain at least 32 visible ASCII
characters. Otherwise the server generates a random token and prints it once to
stderr. Send it as `Authorization: Bearer <token>` on authenticated requests.

The default listener is `127.0.0.1:7717`. `--listen` accepts another numeric
loopback address; non-loopback listeners are rejected. To continue a saved
session, pass `--session <session-id>`. Without it, startup creates a new
persistent session and prints its ID.

## HTTP endpoints

| Method | Path | Authentication | Purpose |
| --- | --- | --- | --- |
| `GET` | `/v2/health` | none | Return health and protocol version. |
| `GET` | `/v2/sessions` | bearer token | List persisted sessions in the project store. |
| `POST` | `/v2/sessions` | bearer token | Create a persisted session using the server's startup configuration. |
| `POST` | `/v2/sessions/{session_id}/fork` | bearer token | Create an independent session copied through a selected entry. |
| `GET` | `/v2/sessions/{session_id}/ws` | bearer token | Upgrade to the session RPC/event stream. |

`GET /v2/sessions` returns `{ "protocolVersion": "...", "sessions": ["..."] }`.
`POST /v2/sessions` returns `{ "protocolVersion": "...", "sessionId": "..." }`.
Workers for saved sessions are resumed lazily when a client connects to their
WebSocket route. New sessions inherit the provider, model, and tool
configuration supplied when the server starts.

`POST /v2/sessions/{session_id}/fork` accepts `{"entryId":"...","position":"before"}`
or `{"entryId":"...","position":"at"}`. `before` is for a user message
and starts the new session at its parent; `at` copies through the selected
entry. Omitting `entryId` copies the current active branch through its leaf.
The response includes the new `sessionId`; connect to that session's WebSocket
route to continue it. The source session is unchanged, and copied entries get
new IDs so both session trees can evolve independently.

The WebSocket upgrade must request the `vanora.v2` subprotocol. Requests with an
`Origin` header are rejected. Each WebSocket text frame carries one JSON
`RpcInputRecord`; each text frame from the server carries one
`RpcOutputRecord`. Binary frames receive a parse failure response. RPC commands
use the schemas in `vanora-protocol`; clients should subscribe before sending a
prompt so they receive its lifecycle events and any ask/permission requests.
The prompt acknowledgement and its lifecycle events use independent response
and event paths, so clients must allow them to interleave.

Commands already accepted by the session worker continue if their WebSocket
disconnects. Pending ask and permission requests remain attached to the session
and are replayed when a client reconnects to that session. Other earlier events
are not replayed as live events. Clients can reconstruct persisted history after
connecting with the read-only `get_messages`, `get_fork_messages`, `get_entries`,
and `get_tree` RPC commands. `get_messages` returns the active conversation branch;
`get_fork_messages` lists non-empty persisted user messages with their entry IDs;
`get_entries` returns all persisted tree entries, optionally after a `since`
entry ID; `get_tree` returns the complete parent-linked entry tree and active
leaf.
The WebSocket RPC `fork` and `clone` commands create a separate session and
return its `sessionId`; connect to that session to continue the copied branch.
The source worker remains attached to the original session.

When a client falls behind the bounded event buffer, the server emits a
`server_resync_required` event with the number of skipped records. The current
protocol has no cursor for transient lifecycle events, so clients must mark
their live event view stale. Persisted transcript state can be rebuilt with
`get_tree` or incrementally fetched with `get_entries`; transient events that
were never persisted cannot be replayed. Read-only history and state queries
can run while the agent is active and reflect the latest saved entries.

## Current boundary

This is the owner-only local server slice. All routes except health require the
single owner bearer token, and listeners remain loopback-only. It does not yet
provide guest accounts, `view` or `full` sharing grants, per-user identities,
or remote network access. Multiple sessions in one process are not multiple
users: they share one server configuration and one owner credential.
