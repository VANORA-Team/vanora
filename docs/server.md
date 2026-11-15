# Vanora server mode

`vanora serve` runs the same headless `AgentSession` behind a local HTTP and
WebSocket API. The server owns the session worker; clients send the existing
`vanora-protocol` RPC records and receive RPC responses, interaction requests,
and agent events over one WebSocket connection.

HTTP/WebSocket is the transport provided by `vanora serve`, not a requirement
of the headless core. `vanora --mode rpc` exposes the same RPC record protocol
over stdin/stdout for process-based clients. The session supervisor is
transport-independent, so another transport can attach to its session handles.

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
| `GET` | `/v2/sessions` | bearer token | List sessions managed by this server process. |
| `GET` | `/v2/sessions/{session_id}/ws` | bearer token | Upgrade to the session RPC/event stream. |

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

This is the owner-only local server slice. One process registers the session it
creates or resumes at startup. It does not yet provide guest accounts, `view` or
`full` sharing grants, session creation over HTTP, or remote network access.
