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
| `GET` | `/v2/sessions/{session_id}/ws` | bearer token | Upgrade to the session RPC/event stream. |

`GET /v2/sessions` returns `{ "protocolVersion": "...", "sessions": ["..."] }`.
`POST /v2/sessions` returns `{ "protocolVersion": "...", "sessionId": "..." }`.
Workers for saved sessions are resumed lazily when a client connects to their
WebSocket route. New sessions inherit the provider, model, and tool
configuration supplied when the server starts.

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
are not replayed.

When a client falls behind the bounded event buffer, the server emits a
`server_resync_required` event with the number of skipped records. The current
protocol has no event cursor or replay endpoint. A client must mark its live
transcript stale and reconnect if it needs pending interactions replayed; it
cannot reconstruct skipped transcript events through this server API yet.
`get_state` is available after the session becomes idle, but transcript replay
is still pending.

## Current boundary

This is the owner-only local server slice. All routes except health require the
single owner bearer token, and listeners remain loopback-only. It does not yet
provide guest accounts, `view` or `full` sharing grants, per-user identities,
or remote network access. Multiple sessions in one process are not multiple
users: they share one server configuration and one owner credential.
