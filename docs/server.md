# Vanora server mode

`vanora serve` is one long-lived, headless server process. It hosts
`AgentSession` workers as in-process async tasks, one per session; it does not
spawn a separate server process for every session. Each worker serializes work
for its own session, while different sessions can make progress independently.
The CLI exposes them through HTTP (HTTPS when TLS is configured) and WebSocket
routes. A WebSocket carries `vanora-protocol` RPC records, interaction requests
and replies, and runtime events.

The local TUI can run `AgentSession` directly and does not need `vanora serve`.
A remote desktop TUI or App can connect as a protocol client: the server process
owns the session runtime, provider calls, and tool execution; the client sends
commands and renders events. Clients in other languages can implement the
versioned JSON protocol described below. For mobile pairing through an external
Vanora Relay, use `vanora relay`.

This describes the server transport currently implemented by `vanora serve`.
The separate `vanora --mode rpc` command uses JSONL over stdin/stdout for one
agent process; it is not a second transport for the multi-session server.

To drive sessions from Telegram, Discord, Feishu, or WeCom, run the chat bridge
inside the server with `vanora serve --im`; see [Chat IM bridge](im.md).

## Preview an HTML prototype

Ask Vanora to make an interactive HTML preview before implementing a change.
The bundled visualize skill guides design and validation for preview creation.
For example, ask it to show two settings layouts with mock data and switches for
the loading and error states. When the agent creates a preview, click its
card in the transcript to open it in your browser.

The preview belongs to the session branch. Ask Vanora to revise it using the
same ID, then open the card again to see the updated page. Local and server-backed
TUI sessions open the browser on the TUI's machine. The browser link is local to
that machine and lasts 15 minutes or until the TUI exits.

A preview is one self-contained HTML page, up to 128 KiB. Inline CSS and
JavaScript work inside an isolated browser frame. Use embedded assets and mock
data for prototyping. Session grants can download a preview on their granted
session through the protected HTTP API.

## Connect a self-hosted Vanora Relay

Deploy the [Vanora Relay network service](https://github.com/VANORA-Team/Vanora-relay/blob/main/docs/deployment.md)
separately with `RELAY_ACCESS_TOKEN` configured. Install
the upstream [desktop adapter](https://github.com/VANORA-Team/Vanora-relay/blob/main/docs/desktop.md)
on the machine running Vanora. The adapter needs access to the OS credential
store. On Linux this requires an unlocked Secret Service in the desktop session.
Use the unified `lan` / `relay` Sidecar API introduced in
[adapter revision `0be0ca2`](https://github.com/VANORA-Team/Vanora-relay/commit/0be0ca2097596e7b167c0ede1655e293dbc3d796).

Set `VANORA_RELAY_ACCESS_TOKEN` on the Vanora host to the relay's configured token,
then share one workspace explicitly:

```sh
vanora relay --workspace /path/to/project \
  --signal-url wss://relay.example/v1/signal \
  --adapter /path/to/vanora-desktop
```

The adapter can also be installed on `PATH`. Set `VANORA_RELAY_SIGNAL_URL`
to reuse a URL across invocations. `VANORA_RELAY_SELF_SIGNAL_URL` and
`VANORA_RELAY_SELF_TOKEN` are accepted as fallback names. Public endpoints use
`wss`. Loopback testing can use `ws`. The adapter connects outbound to the relay
for signaling, and the mobile device exchanges session data with the adapter
over WebRTC with an encrypted WSS fallback. The adapter launches a local Vanora
JSONL RPC worker for each mobile run. That worker executes the shared
`AgentSession` runtime with the host's configured providers and credentials.

Open the one-time pairing link printed by the command in the mobile app and
supply the relay token separately. `--include-token` embeds it in the link.
Use `--access read` to give a new device read-only access or `--revoke-all` to
invalidate previous pairings. Keep the command running while using the app.

The default is text-only. `--tools` enables a comma-separated selection from
`read`, `grep`, `find`, `ls`, `edit`, `write`, and `bash`. Tool execution uses
the host's sandbox and permission rules without interactive approval. The
Relay network service handles signaling. The worker on the Vanora host owns
the native session history and writes a transcript for the adapter. Each
shared workspace keeps these local files and its pairing state under
`~/.vanora/relay`, or under the root set by `--state-dir`.
The unified adapter stores shared-token pairings in `token.enc`. Devices
paired by an older adapter using `self.enc` need a new invitation.

## Use multiple hosts from one TUI

### Pair on the local network

On the host, open `/remote` in the TUI and choose **Host this computer on LAN**.
This starts the background host for the current workspace and opens its pairing
screen. It shows a 20-character pairing code and a QR code containing the
host address and pairing code. Press **C** to copy the displayed code or
**R** to replace it. If the running host needs an update, stop it with
`vanora remote-control stop`, then restart it with the current version and
your existing startup options.

You can also do this from the command line:

```sh
vanora remote-control start --lan
vanora remote-control pair
```

Vanora selects the interface and generates its TLS identity automatically.
Use `--listen 192.168.1.20:7717` with `--lan` to select a specific interface.
The host keeps running when the TUI and the starting terminal close.
The invitation uses the short system hostname. Use `pair --name build` to
choose a different label. In a terminal, the CLI shows the pairing code and QR
code alongside the full invitation text. Redirecting stdout gives the full
invitation text for use in scripts.

On the client, open `/remote` and choose **Pair with a LAN host**. Type the code
or paste the text obtained by scanning the QR code, then press Enter. A manual
code uses mDNS to find the host. A QR link connects to the address in the link.
Both retrieve an invitation encrypted with the code. When the network blocks
mDNS, use the QR link to connect to the host directly. The invitation carries
the private address and public host certificate. It works once and
expires after five minutes. The client saves its device credential and trusts
that certificate for this host. Reconnect with `/host` or `vanora --host <host-name>`.

Run `vanora remote-control devices` on the host to see device IDs and
`vanora remote-control revoke <id>` to remove a device's access. Paired devices
can work with host sessions. The host owner manages pairing and sharing grants.

### Use an existing server profile

Existing entries in `~/.vanora/hosts.json` can still specify a Vanora server URL
and bearer-token environment variable. `VANORA_HOSTS_PATH` selects a different file.

```json
{
  "build": {"url": "https://build.example.com:7717", "token_env": "VANORA_BUILD_TOKEN"},
  "lab": {"url": "https://lab.example.com:7717", "token_env": "VANORA_LAB_TOKEN"}
}
```

Enter `/host` to select a host, or `/host build` to browse directories on
that host. Use the arrow keys and Enter to navigate. Choose **Open this
workspace** to open the directory shown at the top of the picker. Press
**P** to type or paste an absolute path on the host. Enter browses the
path and **Ctrl+N** creates a directory there. You can also enter
`/host build /srv/projects/engine` to start browsing at a specific path.
Paths use the host's conventions, including Windows drive letters.
If browsing fails, use `Alt+C` then `Ctrl+X` to copy the full diagnostic.

The first time you open a workspace, choose whether to trust its project
settings and instructions or open it in restricted mode with user-level
resources. The trust page names the host and directory and selects restricted
mode by default. The Core that owns the directory saves the decision. To
review or change it, open the Host menu from the workspace tab and select
**Workspace trust**. Revoking remote trust closes the affected workers so
saved sessions can reopen in restricted mode.

Tabs are scoped to a host and workspace. Opening a workspace focuses an
existing tab for it or opens its most recent saved session. New sessions
start in the active tab's directory. `/resume` shows sessions for that
directory and an explicit full session ID opens the saved directory for
that session. Use `vanora --host build --workspace /srv/projects/engine`
to select a workspace at startup. With an upgraded Core,
`vanora --host build` starts from the host's startup directory.

A trusted workspace can show older sessions from its project `sessionDir`.
Relative history paths resolve from that workspace, and each eligible session
records that same working directory. When a host client opens a matching
session, the Core saves a copy under its original ID in the active store.
Future changes go to that copy, so the session can reopen in restricted mode
after trust is revoked. Existing Core sessions take precedence for the same ID.

`/host ` offers host name completion. When started locally, `/host local`
returns to a local tab. Each host keeps its own provider credentials, tools,
and session history. Existing host credentials authorize workspace selection
and trust management. Host URLs use HTTPS, with HTTP available for loopback
endpoints.

Host-authorized API clients can browse or create directories with
`GET /v2/workspaces?path=...` and `POST /v2/workspaces` with a JSON
`path`. Omit the browse path for the host's startup directory. Use
`GET /v2/workspaces/sessions?path=...` to list the active saved sessions
for a directory and `POST /v2/workspaces/sessions` with a JSON `path` to
create one there. `GET /v2/sessions/{session_id}/workspace` returns the
session's actual directory and saved trust. `GET /v2/workspaces/trust?path=...`
reads a decision and `PUT /v2/workspaces/trust` accepts the reviewed canonical
`path` and a boolean `trusted`. A path that resolves differently since review
returns HTTP 409.

### Compare Host capacity

The owner and paired devices can query `GET /v2/host-capacity?workspace=<path>`.
Omit the path to sample the Host's startup workspace. A sample includes the
operating system, architecture, CPU and memory information, recent CPU usage,
and the free space on the selected workspace's filesystem. GPU information is
included where available. Missing measurements are reported as unknown, and
dynamic measurements carry the Host's sampling time.

### Delegate work to another Host

Use an updated TUI and Core on each participating Host. Describe the work
in the source session, or open the picker directly with `/host-task new <task>`.
In the Host picker, select a Host and then either **Select directory** or
**Use temporary directory**. The directory picker lets you browse the Host's
filesystems and choose a directory without typing a path or opening a workspace
tab. The selected directory is the working directory for the task. If you
choose a temporary directory, the destination Core creates a new empty one for
that task and reports the actual path once prepared.

Before proposing the task, the model checks whether the selected location
has code and whether it can establish that it is the same as the source.
The two machines inspect their own files locally and exchange only bounded
observations. The comparison does not rely on Git or assume that two worktrees
at the same commit have the same uncommitted changes. It covers only the probe's
scope; a limit, unsupported entry or read error can leave the answer unknown.
The model reports what it found and recommends how to proceed in the source
conversation. A code finding is not a prerequisite for execution. You can
continue, change the task, or choose a different location.

Review and approve the task at the selected location. Dispatch sends the task
and its execution choice. It does not change how project files reach the Host.
The task runs in place, under the destination Core's command, sandbox and
approval policy. On Windows and macOS the in-place and temporary task modes
use a read-only boundary so task approval does not grant writes to a broader
sandbox or fall back to an unconfined shell. Project resources are restricted
by default; trust for this
task is a separate explicit decision. A directory that is no longer available
causes the task to fail rather than run somewhere else. Tool-permitted writes
in an existing directory affect that directory; cancellation does not undo them.

Open `/host-task` in the source session to see the task list and details.
Tasks report their state, working directory and result back to the source
session. If a task needs your reply, `/host-task` opens it directly. Press
Enter to respond in the task session. Pending requests can include `ask`
questions and sandbox or tool approvals. **B** returns to the task list and
**C** requests cancellation. **R** retries an unconfirmed submission with the
same task ID. **M** sends a finished result to the source session's model.
The task reports paths to relevant logs or output on the destination.

`/host-task hosts` shows Host capacity. `/host-task purpose build Windows
compatibility and packaging` records the purpose of `build` on this client.

### Host task records and API

The destination Core keeps the task record and associated session. On that
machine, `vanora remote-control tasks` lists records and
`vanora remote-control tasks <id>` shows one even when Core is offline.
Records include the source, selected execution mode, actual directory, state
and result. Temporary task directories are retained on the destination for
inspection. Selected existing directories are not managed as temporary storage.

Built-in file tools are scoped to the execution directory. Task sessions
cannot start plugins, MCP servers or LSP processes. The matching test desktop
can be available to an owner-submitted task when the destination's
administrator configured it for that execution directory. Open the running
task session to preview, pause, resume or stop the grant.
[Computer Use setup](computer-use.md#verify-a-delegated-host-task)

Host-authorized clients start browsing with `GET /v2/host-task-directories/roots`
and use `GET /v2/host-task-directories?path=...` to navigate. Follow the `next`
cursor using `after` to browse more entries. Advisory code evidence is
available at `GET /v2/host-task-code?path=...` and
`GET /v2/sessions/{id}/host-task-code`. Neither endpoint returns file contents.
Submit a task with `PUT /v2/host-tasks/{id}` and `execution` set to
`{"kind":"directory","path":"<canonical path>"}` or `{"kind":"temporary"}`.
A repeated submission by the same principal with the same ID and request
returns the existing task; a changed request for that ID returns HTTP 409.
`GET` reads the record and pending interactions, and `DELETE` requests
cancellation. Authorized connections answer those interactions using the
session protocol. After a Core restart, unfinished tasks are reported as
interrupted; their records and prepared directories remain on the Host.

### Manage a host's provider credentials

From a host tab, use `/login` or `/login <provider>` to sign in on that Core.
Use `/logout` to choose an existing stored credential or `/logout <provider>`
to remove one directly. Use the arrow keys or scroll over the provider list
to move the selection. The list scrolls with the selection in short terminals.
These commands are available to the owner and paired devices on HTTPS and
loopback connections. Session grants cannot manage
credentials. The mobile Relay's workspace adapter remains scoped to
sessions. Use the host TUI or a paired TUI to sign in for that workspace.

Enter an API key in the masked input, or open the OAuth URL in your browser.
Sign-in, verification, and credential help URLs wrap inside the login panel.
Each row links to the full URL. The sign-in and verification copy shortcut
copies the full address. In short terminals, use the mouse wheel, arrow keys,
or Page Up and Page Down to scroll the login details. The panel reserves
space for the credential input, callback input, or device code.
If login fails, the panel closes and the error appears in the conversation.
If login succeeds but the model catalog cannot be loaded, the conversation
shows a warning with the failure details.
The OAuth callback page follows the browser's light or dark appearance.
For browser OAuth, paste the final redirect URL or authorization code into
the prompt if the browser cannot reach the host's loopback callback. The
masked field scrolls horizontally as you edit long values. For
device-code OAuth, use the verification URL and code when the provider
offers that method. For Vanora API, run `/login vanora` and choose **Sign in with
Vanora**, then choose browser sign-in or **Sign in with a device code**. With a
device code, open the displayed verification URL in any browser and enter the
code. Vanora completes sign-in automatically after you approve the request.
The same choices are available when signing in locally. If a local TUI started
without a usable model, new session tabs check the current credentials and
automatically select a model once sign-in makes one available.

Providers that use credentials from a file or a local tool, such as Google
Application Default Credentials, resolve them on the Core machine. Prepare
those credentials on the host first.

Credential changes apply to newly started workers. Active sessions retain
the credentials they already loaded. Environment variables and explicit
server startup credentials still apply to new sessions.

On a host with no authenticated providers, `vanora remote-control start --lan`
can start with an unconfigured session. Pair from your TUI and complete the login
panel to choose a model. Explicit startup provider and model choices retain their
normal validation.

### Keep a host online in the background

Run `vanora remote-control start` or `vanora remote-control enable` on the host.
Both start the same user-level Core daemon that `vanora --daemon` attaches to.
The process survives closing the TUI and the terminal that started it. Use
`vanora remote-control status` to read its published URL and PID, and
`vanora remote-control stop` to shut it down.

For a remote listener, set `VANORA_SERVER_TOKEN` and configure TLS.

```sh
vanora remote-control start --tool-dir /srv/vanora \
  --listen 0.0.0.0:7717 --url https://build.example.com:7717 \
  --tls-cert /path/to/fullchain.pem --tls-key /path/to/privkey.pem
```

Use the URL published by the daemon in the client's host profile and set the
profile's token environment variable to the same bearer token. A local default
launch listens on `127.0.0.1:7717`. The command reuses a running daemon with the
same endpoint. Stop it before changing its startup options. The daemon runs for
the lifetime of its process. An OS service manager can start it after a reboot.

## Start the server

For a Linux CI download, unpack the `vanora-<target>.tar.gz` file inside
the Actions artifact. The archive contains the `vanora` executable. Run
`./vanora serve` from the unpacked directory, or put `vanora` on your `PATH`.

Choose a provider and model, then run:

```sh
VANORA_PROVIDER=anthropic vanora serve --model <model-id> --tool-dir .
```

`--listen` defaults to `127.0.0.1:7717` and accepts a numeric socket address.
Loopback listeners use HTTP unless TLS is explicitly configured. A non-loopback
listener requires both a PEM certificate chain and its matching private key;
Vanora loads and validates them before binding the socket. Set
`VANORA_SERVER_TOKEN` to at least 32 visible ASCII characters. For example:

```sh
VANORA_PROVIDER=anthropic \
VANORA_SERVER_TOKEN='change-me' \
vanora serve --model <model-id> --tool-dir /srv/vanora \
  --listen 0.0.0.0:7717 \
  --tls-cert /etc/letsencrypt/live/vanora.example/fullchain.pem \
  --tls-key /etc/letsencrypt/live/vanora.example/privkey.pem
```

Use a certificate whose subject name matches the hostname clients use and whose
issuer chain is trusted by those clients. For a private deployment, install the
private CA certificate in each client trust store. Do not send owner or grant
bearer tokens to a remote HTTP listener or disable certificate verification.
Supplying `--tls-cert` and `--tls-key` also enables HTTPS on loopback; that
listener then serves HTTPS only.

`vanora serve` reads user and project settings at startup. Each new session,
including one created through the request-ID route, stores its startup queue,
compaction, and retry defaults. Reopening a session restores its own saved
settings. See [Default settings](json-mode.md#default-settings) for the file
format.

Rust clients can supply an app-specific private CA bundle directly to
`vanora-client`:

```rust,no_run
use vanora_client::RemoteServerClient;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let ca_bundle = std::fs::read("/path/to/private-ca.pem")?;
    let _client = RemoteServerClient::with_additional_ca_pem(
        "https://vanora.example:7717",
        "owner-or-session-grant-token",
        &ca_bundle,
    )?;
    Ok(())
}
```

The bundle must contain one or more PEM `CERTIFICATE` blocks. These CA roots
are added to the normal WebPKI and operating-system roots and apply to both
HTTPS requests and WSS session connections. The server hostname and certificate
chain are still verified. `RemoteServerClient::new` continues to use the
default trust stores without additional roots.

### Rust App client

`RemoteSessionCoordinator` owns one remote session connection. It reconnects
with backoff and preserves the received event cursor. For a fresh attach or
after a server resync, it reads a snapshot, then resumes events at that
snapshot's cursor. The snapshot includes session state, active-branch messages,
branch history, current prompt activity, and the last prompt outcome. When
an HTTP snapshot has more than 128 entries along a branch, the coordinator
exposes the full append-ordered history in `snapshot.flat_entries`. In that
case, `snapshot.tree.tree` is empty and both history representations retain
the active leaf ID. Pass `None` for a fresh view, or a saved cursor alongside
the matching local session state and activity. When using `spawn` with an
older v4 server that returns an unmarked 404 from the snapshot endpoint, the
coordinator reads state, messages, and the tree separately over WebSocket.
The cursor and run details are optional.

Use `RemoteSessionCoordinator::spawn_recent(client, session_id, after_cursor,
50)` to load the recent active branch on first attach or resync. The snapshot
provides that page in `flat_entries`, its messages in `messages`, and the
pagination cursor in `recent_history.older_before`. The session state still
reports the total message count on the active branch. Load older pages on
demand with `RemoteServerClient::session_history_before`.

```rust,no_run
use vanora_client::{
    RemoteServerClient, RemoteSessionConnectionStatus, RemoteSessionCoordinator,
    RemoteSessionUpdate,
};

async fn read_remote_session(
    client: RemoteServerClient,
    session_id: String,
) -> anyhow::Result<()> {
    let mut session = RemoteSessionCoordinator::spawn_recent(client, session_id, None, 50)?;
    while let Some(update) = session.next_update().await {
        match update {
            RemoteSessionUpdate::Snapshot(snapshot) => {
                let _state = snapshot.state;
                let _messages = snapshot.messages.messages;
                let _tree = snapshot.tree;
                let _flat_entries = snapshot.flat_entries;
                let _recent_history = snapshot.recent_history;
                let _active_run = snapshot.active_run;
                let _last_run = snapshot.last_run;
                let _active_bash = snapshot.active_bash;
                let _last_bash = snapshot.last_bash;
                let _active_compaction = snapshot.active_compaction;
                let _last_compaction = snapshot.last_compaction;
            }
            RemoteSessionUpdate::RequestOutcomeUnknown { command, command_id, .. } => {
                eprintln!("{command} ({command_id}) has an unknown outcome; inspect history first");
            }
            RemoteSessionUpdate::Connection(RemoteSessionConnectionStatus::Rejected { error }) => {
                eprintln!("session access rejected: {error}");
            }
            RemoteSessionUpdate::SnapshotFailed { error } => eprintln!("snapshot failed: {error}"),
            other => eprintln!("{other:?}"),
        }
    }
    Ok(())
}
```

Consume updates continuously; the bounded channel applies backpressure instead
of silently dropping records. `PendingInteractionsReset` clears the App's old
ask/permission prompts, then the server's current interaction records arrive
in stream order. HTTP `401` and `403`, `404 session_not_found`, and
`409 session_archived` emit `Connection(Rejected)` and end the update stream.
A network failure, a `404` without that code, or a `503` keeps reconnecting
with backoff. A `Retry-After` delay in seconds is used up to the five second
reconnect limit. Commands are never replayed automatically. A write or
disconnect without a matching RPC response produces `RequestOutcomeUnknown`;
inspect the snapshot and session history before asking the user whether to
submit work again. An explicit `send_request` retry uses the same stable
`requestId` and payload. The server persists request claims so duplicates are
not dispatched again across worker or process restart. It keeps response bodies
only in the worker's bounded memory cache; after restart, a duplicate reports
unknown/completed status without restoring the body. Inspect session history
before submitting replacement work under a new request ID.

To switch sessions in an App, create or fork the session through HTTP and open
a coordinator for the returned ID. Use a stable request ID when the App needs
to retry the operation after losing its response. Each coordinator tracks a
single session.

On Unix, send `SIGINT` or `SIGTERM` to stop the server. On Windows, `Ctrl+C`,
`Ctrl+Break`, closing its console or `vanora daemon stop` stops it; on other
platforms, `Ctrl+C`. The server stops accepting new connections and gives active
HTTP/WebSocket connections up to 30 seconds to close before forcing shutdown.
It then cancels active session runs and direct Bash commands, rejects buffered
RPC commands, clears queued steering/follow-up input, and waits up to 30 seconds
for session workers to persist cancellation results. Workers that exceed that
deadline are aborted. After restart, clients resynchronize from entries that
reached the session file and reload the last prompt outcome. A recovered run
with an unfinished marker reports `interrupted`. Its external tool side
effects are unknown. Inspect the history and outcome before submitting
replacement work. The server restores the session at its persisted boundary.
Event cursors, queued input, and RPC response bodies are memory-only. RPC
request fingerprints and lifecycle states survive for the documented
retention window.

The server rejects WebSocket upgrades carrying an `Origin` header and requires
the `vanora.v4` WebSocket subprotocol. The numeric protocol version is
4; older v2 and v3 clients and servers are rejected because they do not understand
cursor-wrapped events, the reconnect-ready control record, or edit preview events.
The TUI checks the HTTP protocol version before each WebSocket connection,
including reconnects.

Set `VANORA_SERVER_TOKEN` to choose the owner bearer token. It must contain at
least 32 visible ASCII characters. If it is unset, the server generates a
random token and prints it once to stderr. Send the token as
`Authorization: Bearer <token>` on owner-authenticated requests.

Pass `--session <session-id>` to resume that persisted session when the server
starts. Without it, startup opens a new session. In either case, the startup
session ID is printed to stderr. Other saved sessions are resumed
lazily when first opened through their WebSocket route. New sessions use the
provider, model, tool directory, and other runtime configuration supplied at
server startup.

Local and server-backed sessions save their first conversation message and
any draft settings together. A new session or a fork without copied messages
is available by ID while its worker is live. Saved history lists, archive,
and history downloads become available after its first message or an explicit
goal is saved. An unused
draft expires when its idle worker retires or the server stops.

Sessions are stored under `~/.vanora/sessions/` unless the `sessionDir`
setting names a different directory. Share grants are stored in
`~/.vanora/grants.sqlite`; the database stores token hashes rather than bearer
tokens. The SQLite database `~/.vanora/rpc-requests.sqlite` stores RPC
idempotency metadata, HTTP session request reservations, prompt run state, and
archive timestamps for sessions. Server-owned Durable tasks use the separate
SQLite database `~/.vanora/durable.sqlite`. Durable is optional: if that database
cannot be opened, `vanora serve` logs a warning and starts the HTTP/WebSocket
server without `/v2/durable/*` routes and without the Durable scheduler.
Session APIs continue to work. When the store opens, Vanora takes its exclusive
process lock, applies Durable recovery, and runs the scheduler alongside the
HTTP/WebSocket listener.

## User-level daemon

`vanora serve` normally lives and dies with the terminal that started it. The
TUI can instead attach to a user-level daemon: a detached `vanora serve` that
keeps running after the TUI exits, so an active goal's automatic continuation
keeps producing turns while no frontend is attached.

```sh
vanora daemon start    # start a detached server on an ephemeral loopback port
vanora daemon status   # print its URL and PID; exit 1 when it is not running
vanora daemon stop     # ask it to shut down and wait for it to exit
vanora --daemon        # attach the TUI, starting the daemon when needed
```

The server publishes its endpoint to a discovery file:
`$VANORA_DAEMON_FILE` when set, otherwise `~/.vanora/daemon.json`. It contains
`url`, `token`, and `pid`; `token` is the owner bearer token, so the file is
created with `0600` on Unix and replaced atomically. The server writes it after
binding the listener, so `url` carries the real scheme, host, and ephemeral
port, and removes it when it exits gracefully. A second `vanora serve` started
with `--daemon-file <path>` publishes the same file, so a daemon can also be
supervised by another process manager.

`vanora daemon start` runs `vanora serve --listen 127.0.0.1:0` in a new session
(on Windows, on a console of its own without a window, outside the terminal's
Job object when that job allows it), writes its output to `daemon.log` next to
the discovery file, and waits up to 15 seconds for a live endpoint. It exits
non-zero and names that log when the server does not publish. A published `pid`
that no longer exists is stale: `start` replaces the file and `status` reports
that nothing is running. Windows reuses process IDs quickly, so there a `pid`
whose process runs another program is stale too. `daemon stop` sends `SIGTERM`
on Unix and sets an event the server waits on on Windows; the server handles
both as a graceful shutdown. It waits up to 10 seconds before clearing the
file. Only the URL and PID are printed; the token stays in the discovery file
so the TUI can reuse it.

`vanora --daemon` reads the discovery file, starts the daemon when it is missing
or stale, and then connects exactly as `--server <url> --server-token <token>`
would. It opens a new session unless `--session <session-id>` names one, and it
cannot be combined with `--server`, `--server-token`, or the local provider and
`--resume` options. Work already accepted by a session worker continues when
the WebSocket disconnects, so closing the TUI leaves the daemon's agent runs and
goal continuation untouched; reopen it with `vanora --daemon` to attach again.
Startup configuration, including the permission mode, comes from the daemon's
environment and settings files. A macOS daemon defaults to `full-access`
while the OS sandbox is temporarily disabled. On other hosts, the daemon
defaults to `--permission-mode ask`. Use `vanora serve --daemon-file <path>
--permission-mode allow` when the goal needs full access without a frontend.

## HTTP API

All protected requests use the `Authorization: Bearer <token>` header. The
server supports the owner token, paired-device tokens (on LAN-paired hosts),
and session grant tokens; permissions differ by route.

| Method | Path | Access | Purpose |
| --- | --- | --- | --- |
| `GET` | `/v2/health` | Public | Return status and numeric protocol version. |
| `GET` | `/v2/access` | Owner, paired device, or grant | Identify the authenticated principal (owner, paired device ID, or grant session and permission). |
| `GET` | `/v2/models` | Owner, paired device, or full grant | List provider models currently available to the server process. |
| `GET` | `/v2/sessions` | Owner, paired device, or grant | List active sessions. A grant sees only its granted session. |
| `GET` | `/v2/sessions?archived=true` | Owner or paired device | List archived sessions. |
| `POST` | `/v2/sessions` | Owner or paired device | Start a session using server startup configuration. History is saved on the first message or explicit goal. |
| `POST` | `/v2/session-requests` | Owner or paired device | Create or fork a session using a durable request ID. |
| `PUT` | `/v2/sessions/{session_id}/archive` | Owner or paired device | Archive a session and stop its worker. |
| `DELETE` | `/v2/sessions/{session_id}/archive` | Owner or paired device | Return an archived session to the active list. |
| `GET` | `/v2/sessions/{session_id}/snapshot` | Owner, paired device, or matching grant | Read session state, history, and the cursor for resuming events in one response. |
| `GET` | `/v2/sessions/{session_id}/snapshot/recent` | Owner, paired device, or matching grant | Read the current state, recent active-branch entries, and the event cursor. |
| `GET` | `/v2/sessions/{session_id}/history` | Owner, paired device, or matching grant | Read the saved ancestors preceding an entry. |
| `PATCH` | `/v2/sessions/{session_id}` | Owner or paired device | Rename a session using `{"name":"…"}`. |
| `DELETE` | `/v2/sessions/{session_id}` | Owner or paired device | Delete a saved session after clients detach and active work settles. |
| `GET` | `/v2/sessions/{session_id}/path-completions?prefix=…` | Owner, paired device, or matching full grant | Complete relative paths in the session workspace. |
| `GET` | `/v2/sessions/{session_id}/export.html` | Owner, paired device, or matching grant | Download the saved session tree as a standalone HTML attachment. |
| `GET` | `/v2/sessions/{session_id}/export.jsonl` | Owner or paired device | Download the saved session in Vanora's native JSONL format. |
| `GET` | `/v2/sessions/{session_id}/previews/{preview_id}` | Owner, paired device, or matching grant | Download the latest HTML preview for that ID on the active branch. |
| `POST` | `/v2/sessions/{session_id}/fork` | Owner or paired device | Create an independent session copied through a selected entry. |
| `GET` | `/v2/sessions/{session_id}/grants` | Owner | List unrevoked, unexpired grants for a session. |
| `POST` | `/v2/sessions/{session_id}/grants` | Owner | Create a `view`, `message`, or `full` bearer grant, optionally with an expiry and bound `participantName`. |
| `DELETE` | `/v2/grants/{grant_id}` | Owner | Revoke a grant. |
| `GET` | `/v2/sessions/{session_id}/ws` | Owner, paired device, or matching grant | Upgrade to the session RPC and event stream. |
| `GET` | `/v2/durable/task-kinds` | Owner | List compiled Durable task definitions available to this server. |
| `POST` | `/v2/durable/tasks` | Owner | Persist and schedule one task from a registered definition; optional `requestId` makes retries idempotent. |
| `GET` | `/v2/durable/tasks` | Owner | List one page of Durable task records in increasing ID order. Optional `after` (a task ID) and `limit` (1–200, default 50) select the page. Continue with `nextAfter` when present. Invalid values return `400` with `durable_tasks_invalid_limit` or `durable_tasks_invalid_after`. |
| `GET` | `/v2/durable/tasks/{task_id}` | Owner | Read one task's persisted state and outcome. |
| `GET` | `/v2/durable/submissions/{submission_id}` | Owner | Read one submission with its placed entry, answer, or unanswered reason. |
| `DELETE` | `/v2/durable/tasks/{task_id}` | Owner | Request cooperative task abort. |
| `POST` | `/v2/durable/tasks/{task_id}/signals` | Owner | Persist a versioned signal and wake a waiting task. |
| `GET` | `/v2/durable/conversations/{conversation_id}/entries` | Owner | Read the Durable transcript, which is separate from session history. Supports optional forward paging with `after` and `limit`. |

`RemoteServerClient::health()` checks this public endpoint, validates the
protocol version, and returns the server's health status for App startup and
connection monitoring.

`RemoteServerClient::list_models()` reads the server's authenticated model
catalog for model pickers in remote clients. It returns models the server can
currently authenticate, rather than every model in the bundled catalog. Each
entry's Pi-shaped metadata subset contains `provider`, `id`, `name`, `api`,
`reasoning`, `input`, `contextWindow`, and `maxTokens`; for example:

```json
{
  "protocolVersion": 4,
  "models": [
    {
      "provider": "anthropic",
      "id": "claude-sonnet-example",
      "name": "Claude Sonnet Example",
      "api": "anthropic-messages",
      "reasoning": true,
      "input": ["text", "image"],
      "contextWindow": 200000,
      "maxTokens": 8192
    }
  ]
}
```

It never returns API keys, request headers, base URLs, or provider request
options. Owner tokens, paired devices, and full session grants may list models;
view-only grants cannot.

`vanora-client::RemoteServerClient` wraps the Durable owner-only routes with
methods for listing registered kinds/tasks, submitting or reading a task,
requesting abort, delivering a signal, and reading transcript entries. Its
`RemoteDurableTask` and `RemoteDurableEntry` types use JSON values for task
input/state and entry payloads; the client crate does not depend on the Durable
runtime or claim support for workflows that the connected server has not
registered. Non-success HTTP responses expose `RemoteServerHttpError` as an
error source, so an App can match the status without parsing display text:

```rust,no_run
use anyhow::Error;
use vanora_client::RemoteServerHttpError;

fn server_status(error: &Error) -> Option<u16> {
    error
        .downcast_ref::<RemoteServerHttpError>()
        .map(RemoteServerHttpError::status)
}
```

Most HTTP failures use only the status code. Failed session snapshot requests
and WebSocket upgrades can carry the `x-vanora-error-code` header and a JSON `error`
object containing `code`, `message`, and `retryable`. HTTP `404` with
`session_not_found` identifies a missing session, and `session_entry_not_found`
identifies an older-page cursor missing from that session. HTTP `409` with
`session_archived` identifies a session the owner can restore. HTTP `503`
with `session_restore_failed` includes a `Retry-After` header. Read the error code
from the header when the WebSocket library only exposes part of the HTTP body.
Failures after a successful upgrade use the versioned RPC response.

Two workflows are registered: `server.wait_for_signal` (version 1) and
`vanora.agent` (version 1), which runs an ordinary coding-agent prompt through
Durable generation and tool tasks. `GET /v2/durable/task-kinds` lists the kinds
this binary can admit and resume. Each item contains only `kind` and `version`;
the server does not register a machine-readable input schema. Each workflow
validates its input when it is submitted, such as the required `signal` and
`key` strings or the `prompt` string.

### `server.wait_for_signal`

Submit one with
`{"kind":"server.wait_for_signal","input":{"signal":"approval","key":"change-42"},"requestId":"approval-change-42"}`.
The response returns its numeric `task.id`. Repeating the request with the
same `requestId` and identical task parameters returns that task instead of
creating another one. Reusing the key with a different kind, input, or task
option returns HTTP `409`, even when the changed task kind is not registered.
A `requestId` is one namespace across direct tasks and `vanora.agent`
submissions: reusing an agent key for a direct task, or the reverse, also
returns HTTP `409`. Without `requestId`, each POST creates a new task.
When the task is sleeping, deliver a
signal with `{"signal":"approval","key":"change-42","version":1,"value":{"approved":true}}`
to `/v2/durable/tasks/{task_id}/signals`. Read the settled task and its Durable
entry at `/v2/durable/tasks/{task_id}` and
`/v2/durable/conversations/1/entries`. Repeating a delivery while the task is
live is reported as `duplicate`; a delivery after the task closes is reported
as `closed`, and an unknown task returns HTTP `404`. The server validates the
signal name and key against the task's typed input, even before the task has
started sleeping, so an early delivery is retained only for the key that task
declared. A mismatched signal or key returns HTTP `400` (`invalid`).

### `vanora.agent`

Submit `{"kind":"vanora.agent","input":{"prompt":"Fix the failing test"},"requestId":"agent-run-1"}`.
The server admits a submission, writes the prompt to the root Durable
conversation, and schedules a generation task. The response carries `task`,
`submission`, and `entry`; `submission.taskId` is the scheduled task and
`submission.entry` is the placed user entry. Repeating the same `requestId`
with the same input and options returns those original records; a different
input, `background`, `abandonOnRestart`, or kind returns HTTP `409` (including
reuse of a direct task's key). A new request with a missing or blank `prompt`,
an unknown or disabled kind, or `background: true` returns HTTP `400`.
`abandonOnRestart: true` aborts the task with reason `restart` after a server
restart instead of resuming it.

Read the task at `/v2/durable/tasks/{task_id}` and the transcript at
`/v2/durable/conversations/1/entries`. Assistant turns, user input, and tool
results are `message` and `tool_result` entries. A completed task's outcome
contains `submissionId`, `answerEntryId`, and the assistant `result`; an
aborted or failed task leaves its submission `unanswered` with a `reason`.
Abort with `DELETE /v2/durable/tasks/{task_id}`. Read the admission record at
`/v2/durable/submissions/{submission_id}`; it reports `placed`, `done` with the
answer entry, or `unanswered` with a reason.

The workflow reuses the server's configured provider, model, tool workspace,
permission mode, MCP servers, subagent configuration, and CodeMode store, and
stores its transcript in the Durable SQLite journal rather than session JSONL.
Ordinary `AgentSession` history is neither read nor written.

When the server stops with a task running, the next start resumes that task from
its last committed checkpoint and increments `restarts`. Committed generation
steps and tool results are reused, so they do not run again. A model request or
external side effect interrupted before its memo committed can repeat, and no
tool claims exactly-once: inspection tools declare `replay_safe`, while `bash`,
`write`, `edit`, `write_stdin`, `subagent`, `codemode`, and MCP calls are
at-least-once. A task can resume at most four times; the fifth recovery faults
instead of resuming.

A Durable task has no interactive frontend, so the permission policy is
applied exactly and anything it would ask about fails closed: a call the axes
leave unconfined returns an error result instead of being approved, and `ask`
fails rather than assuming an answer. Calls the policy allows outright, such as
a write confined to the workspace, still run. The server's `permission` axes
apply here too, so an explicit sandbox mode, approval policy, or automatic
review setting reaches the tool gate and the file access it derives.
On macOS, `vanora serve` defaults to `full-access` while the OS sandbox is
temporarily disabled. On other hosts its default is `ask`. Use
`--permission-mode read-only` to restrict the server. Foreground
`subagent` runs execute inside one at-least-once tool task; background
subagents are rejected. Goal, TODO, and CodeMode store state stay in process
memory and are not restored after a restart; only their tool results are
durable.

### Paging Durable transcript entries

`GET /v2/durable/conversations/{conversation_id}/entries` reads the
append-ordered transcript. Without query parameters it returns every entry in
the original response shape:

```json
{
  "protocolVersion": 4,
  "conversationId": 1,
  "entries": []
}
```

Supply `limit`, `after`, or both to read one forward page. `after` is an
exclusive entry ID cursor and must name an entry in the same conversation.
`limit` is an integer from 1 through 200; when a page is requested without a
limit the server uses 50. `after` alone starts after that cursor; `limit`
alone starts at the first entry. With `order=commit`, pages follow commit
order and exclude the anchor. A concurrent task can reserve an entry ID
early and commit it later, so treat these IDs as opaque cursors. The
Vanora client requests this order. Clients that omit `order` receive entries
in increasing ID order for compatibility. Use the same order on every page.

A paged response has the same fields, plus `nextAfter` only when more entries
remain:

```json
{
  "protocolVersion": 4,
  "conversationId": 1,
  "entries": [{ "id": 7, "kind": "message" }],
  "nextAfter": 7
}
```

Pass `nextAfter` back as `after` for the next page. When `nextAfter` is absent,
the page is the end of the transcript; an empty `entries` array with no
`nextAfter` is an empty last page. If the page ends exactly at the final
entry, `nextAfter` is also absent.

Invalid pagination returns HTTP `400` with the same structured `error`
envelope and `x-vanora-error-code` header used by session routes:
`durable_entries_invalid_limit` for a non-integer, non-positive, or
greater-than-200 limit; `durable_entries_invalid_after` for a non-integer or
non-positive cursor; and `durable_entries_unknown_after` when the cursor does
not identify an entry in that conversation. The `message` names the invalid
argument. An unknown conversation still returns HTTP `404` without a body.

`RemoteServerClient::get_durable_conversation_entries_page` sends the two
arguments and returns `RemoteDurableEntriesPage { entries, next_after }`; its
`has_more()` reports whether `next_after` is set. Calling
`get_durable_conversation_entries` continues to perform the full read. The
client validates the protocol version, conversation, entry identities,
duplicate IDs, the requested page size, exclusivity of `after`, and the next
cursor.

Responses include `protocolVersion: 4`. The `/v2` path is the HTTP route prefix;
the protocol version is reported separately. `GET /v2/access` returns
`principal: {"kind":"owner"}` for the owner, `{"kind":"paired","deviceId":"…"}`
for a paired LAN device, or a grant principal containing `grantId`, `sessionId`,
`permission`, `expiresAtMs`, and optional `participantName`.
`GET /v2/sessions` returns the `sessions` array of IDs and a parallel
`sessionSummaries` array. Each summary includes `sessionId`, `createdAtMs`,
`entryCount`, optional `sessionName`, and optional `activeLeaf`. A grant token
is bound to one session. Both arrays contain that session while it is active
and the grant allows access.

Create a grant with a JSON body such as `{"permission":"view"}`,
`{"permission":"message"}`, or `{"permission":"full"}`. Add a positive
`expiresInMs` integer to set its lifetime relative to creation, for example
`{"permission":"message","expiresInMs":3600000,"participantName":"Alice"}` for
a one-hour collaborator grant bound to the display name `Alice`. Omitting
`expiresInMs` preserves the non-expiring behavior; zero or a duration that
overflows the stored timestamp returns `400`. When `participantName` is set on
a grant (1–48 single-line non-control characters), the server uses that bound
name authoritatively and ignores any `?participantName=` WebSocket query value.
The response includes `grantId`, `sessionId`, `permission`, `createdAtMs`,
`revokedAtMs`, `expiresAtMs`, optional `participantName`, and `bearerToken`.
`expiresAtMs` is `null` when no expiry was requested. The bearer
token is returned only at creation; it cannot be recovered from the grants
database. `GET` on the grants route returns active grant metadata without
bearer tokens and excludes expired grants. Expired grants may still be revoked
by ID; revoking an unknown or already-revoked grant returns `404`.

If the session records access to a personal desktop, View, Message, and Full
grant creation return `409 personal_desktop_history_confirmation_required`
unless the request includes `"confirmPersonalDesktopHistory": true`. The owner
must confirm separately because session history can include model descriptions
of the desktop. The TUI access panel prompts for this confirmation. Sessions
that only use dedicated test desktops can be shared through the usual flow.

Grant revocation and expiry are enforced on each incoming WebSocket RPC. An
established grant connection is also closed when revocation is observed or its
expiry time is reached; idle connections recheck the stored grant once per
second and close no later than one second after expiry. Work already accepted
by a session worker may finish, but the expired or revoked token cannot submit
another RPC or reconnect.

## Retrying session creation and forks

Send one owner-authenticated `POST /v2/session-requests` for each create or fork
operation that needs a repeatable result. The App assigns a `requestId` of up to
256 UTF-8 bytes with at least one non-whitespace character. The key is shared
across create and fork operations in the server's data directory.

A create request uses the server's startup configuration.

```json
{"type":"create","requestId":"app-operation-1"}
```

A fork uses the ordinary session fork rules. With `entryId`, the default
`position` is `before`. Without `entryId`, the fork copies through the active
leaf.

```json
{"type":"fork","requestId":"app-operation-2","sourceSessionId":"<session-id>","entryId":"<entry-id>","position":"before"}
```

Keep the same ID and operation parameters across retries. The server reserves a
target session ID in SQLite before opening the session. A concurrent retry
reuses the live session, and a retry after restart reuses any saved history.
If an unused draft expired, retrying opens a fresh draft at the reserved ID.
For forks, the response includes the source and target IDs and any selected
prompt text and images. A replay can read that prefill after the source is
archived. Reusing the key with different parameters returns HTTP
`409 request_id_conflict`.

Rust clients can use `create_session_with_request_id` and
`fork_session_with_request_id` on `RemoteServerClient`. These methods always use
the keyed route. Older servers that lack the route return HTTP `404`. The
ordinary create and fork methods continue to support requests without a key.

## Archiving sessions

Use `PUT /v2/sessions/{session_id}/archive` as the owner to move a session out
of the active list. The server persists the archive timestamp, closes the
session's WebSockets, and waits for its worker to stop. Stopping cancels the
active run and discards queued input. Transcript entries and the session ID
stay in storage. The response contains `protocolVersion`, `sessionId`, and
`archivedAtMs`. Repeating the request returns the original timestamp.

Owners can inspect the archived list with `GET /v2/sessions?archived=true`.
Archived summaries include `archivedAtMs`. Snapshot, WebSocket, and fork
requests for an archived session return `409 session_archived` after access
checks. A grant's active list is empty while the session is archived.
Missing or unreadable saved sessions are also omitted from the list.

Use `DELETE /v2/sessions/{session_id}/archive` to restore the same session.
A successful response contains `protocolVersion` and `sessionId`. Restore
can be repeated and waits for an in-progress archive to finish. The next
attachment opens a worker with the saved history. Share grants can be used
again if their original expiry and revocation state permit it.

Rust clients can use `archive_session`, `list_archived_sessions`, and
`restore_session` on `RemoteServerClient`. Start a new session coordinator
after the owner restores a session.

## `view`, `message`, and `full` access

The owner token can access all persisted sessions and all owner-only HTTP and
RPC operations. A paired LAN device has host-level access to manage and drive
sessions, workspaces, provider credentials, and permissions, while grant
management, Durable task routes, live Computer Use controls, and host-file
export (`export_html`) remain strictly owner-only. A session grant is a bearer
capability for one session, not a user account.

| Capability | Owner | Paired device | `view` grant | `message` grant | `full` grant |
| --- | --- | --- | --- | --- | --- |
| Read session state and history | Yes | Yes | Yes | Yes | Yes |
| Download a saved session as HTML (`GET …/export.html`) | Yes | Yes | Yes | Yes | Yes |
| Send messages (`prompt`, `steer`, `follow_up`) | Yes | Yes | No | Yes | Yes |
| Answer `ask` questions addressed to self or `"everyone"` | Yes | Yes | No | Yes | Yes |
| Approve tool `Permission` or `PlanApproval` requests | Yes | Yes | No | No | Yes (single-user); Owner-only in multi-user mode |
| Abort runs, clear queue, run `!bash`, switch model/thinking, compact | Yes | Yes | No | No | Yes |
| Change the session sandbox or approval policy | Yes | Yes | No | No | No |
| Create, archive, rename, delete, or fork sessions over HTTP | Yes | Yes | No | No | No |
| Switch to a new session; fork or clone over WebSocket | Yes | Yes | No | No | No |
| Create, list, or revoke grants; manage Durable tasks | Yes | No | No | No | No |
| Export a session to a host file (`export_html` RPC) | Yes (writable, non-task session) | No | No | No | No |

The read-only RPC commands are `get_state`, `get_messages`,
`get_fork_messages`, `get_entries`, `get_tree`, `get_last_assistant_text`,
`get_session_stats`, and `get_commands`. All three grant types may use these
commands. `get_available_models` and `get_available_thinking_levels` are not in
the `view` or `message` allowance: they expose the server-wide model catalog
and require the owner, a paired device, or a `full` grant, matching the access
rule for `GET /v2/models`. A `message` grant additionally permits `prompt`,
`steer`, `follow_up`, and `reply_interaction` strictly for `ask` question
answers (`answer` / `answers`), while rejecting `bash`, `abort`, `clear_queue`,
`compact`, model/thinking switches, session settings, path completions, and
permission/plan approvals. `full` also allows the normal session control
commands and interaction replies, but it does not allow a grant holder to
create grants or change which session the connection is attached to. Changing
the permission preset or axes requires an owner or paired-device connection.
`export_html` writes directly to the Core host filesystem and is strictly
owner-only: it is rejected for paired devices, session grants, Host task
sessions, and sessions whose effective permissions are `read-only`.

`get_state` includes `sessionId`, optional `sessionName`, `messageCount`,
`model`, `thinkingLevel`, `autoCompactionEnabled`, `autoRetryEnabled`, `goal`,
`todos`, `plan`, `permission`, `permissionPreset`, `isBusy`, `isBashRunning`,
`isCompacting`, `pendingMessageCount`, and (when multi-user collaboration is
active) `participants`. `permission` reports the axes in
force (`sandboxMode`, `approvalPolicy`, `autoReview`) and `permissionPreset`
names the matching bundle, or `custom` after an axis was set individually.
`pendingSteeringCount` and `pendingFollowUpCount` show the breakdown of the
pending total. Model, thinking, and automatic-setting
fields report the state persisted by an applied change; a switch queued during
a run is not reflected until its applied event is published at a turn boundary.
For a live worker, `isBusy` is true from prompt preparation through settlement,
during direct Bash or manual compaction, and while queued work remains.
`isCompacting` identifies active manual or automatic compaction.
`isBashRunning` identifies the direct Bash operation.
Snapshot-only readers may omit live worker fields.

### Multi-user shared sessions

Creating a `message` grant (via `POST /v2/sessions/{session_id}/grants` or `m`
in the TUI `/access` panel) activates multi-user room mode for that session
while leaving ordinary single-user, `view`-only, and `full`-only sessions
unchanged.

- **Server-authoritative identity and presence**: Each WebSocket connection
  resolves a `MessageAuthor` (`id`, `name`, `role`). A grant's server-bound
  `participantName` always overrides `?participantName=` on the WebSocket URL;
  otherwise a validated `?participantName=` (or `--participant-name` in the
  TUI) is used, falling back to `Owner`, `Paired-<short>`, or `Guest-<short>`.
  Connected participants are announced via ephemeral
  `session_participants_changed` events (without advancing replay cursors) and
  reported in `get_state.participants`. Persisted user messages record `author`
  and `room_class`, and model context renders non-chitchat turns as
  `[Name (role)]: ...`.
- **3-way room routing and Super Agent / worker context separation**:
  Incoming turns are classified into:
  - `chitchat`: human-to-human side-talk; persisted and broadcast immediately
    with `roomClass: "chitchat"`, settles with `session_settled.silent = true`
    (zero main-turn tokens, no assistant reply), and is excluded from both the
    Super Agent and forked worker contexts.
  - `advise`: human technical debate/disagreement; the Super Agent replies
    briefly in read-only mode (delegating only to read-only explorers if
    needed).
  - `command`: actionable request; the Super Agent keeps the shared room
    context concise (limited to coordination tools such as `agent`, `workflow`,
    `task_*`, `send_message`, `list_agents`, `agent_workspaces`, `ask`, `todo`,
    `goal`, and `search_sessions`) and delegates workspace reads, edits, and
    shell commands to isolated worker subagents.
  Explicit shortcuts bypass classification: `/chat <msg>` forces silent
  chitchat, `/advise <msg>` forces brief advice, and `@vanora` / `@ai` /
  `@agent` skips `chitchat`. A secondary `[[NO_REPLY]]` stream-prefix sentinel
  also settles silently if the model decides no reply is needed.
- **Targeted `ask`**: The `ask` tool accepts an optional `target` (participant
  name, participant ID, or `"everyone"`), defaulting to the speaker who
  triggered the turn. `InteractionKind::Question` carries `target`; only the
  addressed participant (or the Host Owner as fallback) may answer, and answers
  are returned with responder attribution (`"<Name> (<role>) answered:\n..."`).
- **Host Owner approval and 4-layer privacy guardrails**:
  - Tool `Permission` requests set `ownerOnly: true` and `requestedBy`; both
    `Permission` and `PlanApproval` require Host Owner approval. Collaborator
    turns tighten `DangerFullAccess` down to `WorkspaceWrite` + `OnRequest`,
    and personal desktop `computer_use` is disabled for the shared session.
  - Sensitive credential paths (such as `.env*`, `~/.ssh`, `~/.aws`, `~/.kube`,
    `~/.vanora/auth.json`, `grants.sqlite`, private keys, and token files) are
    hard-denied to file tools, sensitive host environment variables are
    stripped from shell/sandbox processes, a session `SecretRedactor` scrubs
    host secrets, provider API keys, server owner tokens, and minted grant
    tokens to `[redacted]` across tool output, permission payloads, assistant
    streams, and subagent summaries, and explicit privacy redlines are injected
    into the Super Agent prompt.

## Managing saved sessions

The remote `/resume` picker can rename and delete sessions using owner or
paired-device credentials. Rename updates the live worker when the session
is open. Delete returns `409 session_in_use` while the session has attached
clients or active work. Both operations apply to the session on the connected
Core host.

## Downloading a session

The download contains one saved snapshot of the entire entry tree, with the
active branch and leaf marked. It reads persisted entries directly and works
after server restart without starting the session worker. Changes appear in
downloads once they are persisted.

The response streams a UTF-8 HTML attachment named
`vanora-session-<session-id>.html` and uses `Cache-Control: no-store`. Save
it on the client using the owner token or a matching `view` or `full` grant.

```sh
curl --fail --show-error \
  -H "Authorization: Bearer $VANORA_TOKEN" \
  "$VANORA_URL/v2/sessions/$SESSION_ID/export.html" \
  --output "vanora-session-$SESSION_ID.html"
```

`RemoteServerClient::download_session_html(session_id, destination)` writes
the response into a caller-supplied async writer. If the transfer is interrupted,
the destination can contain a partial document.

Use `GET /v2/sessions/{session_id}/export.jsonl` with owner or paired-device
credentials to download the exact saved records. In a remote TUI tab,
`/export [path]` saves the download on the client. Relative paths use the
TUI process's working directory. A `.jsonl` suffix selects JSONL. The TUI
replaces an existing destination only after the download completes. Click the
HTML export path in the transcript to open the file on the client.

An archived session returns `409 session_archived` until restored. Using a
grant for another session returns `403`. A revoked or expired grant returns
`401` on the next request. The server rechecks the grant after reading the
snapshot and before streaming. An authorized transfer can finish once started.

## Importing session history

From a remote TUI tab, `/import <path>` reads an exported JSONL file from the
TUI computer and uploads it to the connected Core. Relative filenames use the
TUI process's working directory. Owner and paired-device credentials may
import up to 32 MiB per file. The TUI opens the saved conversation after a
successful upload.

`POST /v2/sessions/import` accepts the raw JSONL body and returns HTTP 201
with `sessionId` and `protocolVersion`. The import keeps the original ID,
branch history, and working directory metadata. A recorded working directory
must be available on the Core host to resume. Older exports without a
working directory use the Core's configured directory.

An existing, reserved, archived, or deleted session ID returns HTTP 409.
A malformed export returns 400 and an upload over the size limit returns 413.

## Path completion

Remote TUI tabs request candidates from the attached Core for `@path` and
Tab completion. The `prefix` parameter is a workspace-relative path without
the editor's `@` marker or quotes. The response contains up to 20 objects with
a relative `path` and an `isDirectory` flag. Local and remote completions use
the same Core ranking, ignore rules, and workspace walk. View-only
grants cannot request candidates.

## Host sandbox status

`GET /v2/sessions/{session_id}/sandbox/status` returns the connected Core's
sandbox readiness as a `headline` and `markdown` report for the attached
session's workspace. Owner and paired-device credentials can use it.
Host management operations use the `vanora sandbox` command on that machine.

## Model cycling scope

`get_scoped_models` returns the attached session's ordered `models` and its
authenticated, credential-free model catalog in `available`.
`set_scoped_models` accepts an ordered `models` array of `provider`, `modelId`,
and optional `thinkingLevel`. An empty array restores cycling across every
authenticated model. Changes take effect when the current turn releases the
session and publish `scoped_models_changed`.

Owner and paired-device connections can set `saveDefault` to update the Core
host's `enabledModels` for future sessions. Saving an empty array removes
that user setting. A writable session grant can change the current session's
scope and a view-only grant cannot edit it.

The same model scope commands are available over JSONL with `vanora --mode
rpc`. In either transport, reads during a model turn return the applied
scope and writes wait for the turn to release the session. JSONL saves use
the current user's `enabledModels` setting.

## Model request image resizing

`get_state` and session snapshots report `autoResizeImages`, the active Core
session's setting for resizing images to the model's limits. A switch via
`set_image_auto_resize` with `enabled` publishes `image_auto_resize_changed`
to other subscribers. Writable session grants can change the attached
session. Owner and paired-device credentials can also pass `saveDefault: true`
to persist `images.autoResize` in the Core host's user settings for future
sessions. A read-only grant can see the active setting.

## Team and workflow views

The `get_team`, `join_team`, `leave_team`, `get_team_session` and
`send_team_message` commands require owner or paired-device credentials. Team
operations use the teams on the connected Core host. `get_workflows` and
`stop_workflow` list and cancel workflow runs owned by the attached session;
`get_processes` and `stop_process` list and stop background shell processes
owned by the attached session. These session-scoped commands require write
access. `get_team`, `join_team`, `leave_team`, `get_team_session`,
`get_workflows`, `stop_workflow`, `get_processes` and `stop_process` are
answered at once, also while a turn is running; the Core services
`send_team_message` when the current action releases the session.

A session is in no team until it joins one (see Team sessions in
[subagents.md](subagents.md)). `join_team` joins the workspace's team, or the
team named by its optional `team` field, which sessions in other workspaces can
join too; `leave_team` leaves it. Both reply with the team as `get_team` does.
`get_team`'s `data` holds `team` (the team's name, absent while the session is
in none), `member` (the session's ID in it), `sessions` (the other members, each
with `id`, `name`, `title`, `workspace`, `status` of `working` or `idle`, and
`updated_at`) and `tasks` (the shared board). A session in no team reads an
empty team. `send_team_message` joins the workspace's team first when the
session is in none, so the reply has somewhere to arrive.

`get_team_session` reads what a registered team session did, from the
conversation it saved in the host's session store. It takes `session` (the
session ID) and an optional `known` revision. `data` holds `sessionId`, `name`,
`revision`, `messageCount`, `earlier` (whether older parts were left out) and
`entries`, the latest part of the conversation (about 160 session entries) as
history entries in the shape `get_subagent_history` uses: each assistant
message is a `turn` with its `thinking`, `reply` and `tool` entries, and each
tool result fills in its call. When `known` matches the current revision the
reply sets `unchanged: true` and leaves `entries` empty. The reading session
must be in a team, and a session ID that is not a member of it is refused.

`send_subagent_message` sends input to one of the session's running subagent
runs by `taskId`. `mode` is `steer` (the default), which the run's agents read
at their next turn boundary, or `follow_up`, which they read when they would
otherwise stop. `stop_subagent` stops a run by `taskId`: every agent in it is
cancelled and branches already committed are kept. Both require write access
and are answered at once, also while a turn is running, since a run is usually
managed while the turn that started it goes on. Both reply with
`data.message`, such as `Subagent message queued.` or `Stopping subagent run.`;
a run that has ended reports its state instead.

`get_subagent_history` reads what one agent of a run did. It takes `taskId`,
`step` (the agent's index in the run, `0` when left out) and an optional
`after` revision, and is answered at once like the two above, with write
access. `data` is a page:

```json
{
  "taskId": "subagent-…",
  "step": 0,
  "revision": 42,
  "firstSeq": 1,
  "dropped": 0,
  "entries": [
    { "seq": 1, "revision": 1, "atMs": 1764000000000, "kind": "prompt", "text": "Review …" },
    { "seq": 2, "revision": 9, "atMs": 1764000000100, "turn": 1, "kind": "turn",
      "endedAtMs": 1764000004100, "tokens": 3100, "stopReason": "toolUse" },
    { "seq": 5, "revision": 8, "atMs": 1764000002000, "turn": 1, "kind": "tool",
      "id": "call_1", "name": "bash", "input": { "command": "cargo test" },
      "status": "completed", "output": "…", "endedAtMs": 1764000003900, "durationMs": 1900 }
  ]
}
```

Entry kinds are `prompt` (a message the agent received), `turn`, `thinking`
(with `redacted` when the provider hid it), `reply`, `tool` (`status` is
`running`, `completed` or `failed`; `output` is what a running command printed
so far, then its result, and `details` the tool's structured result), `retry`
and `notice` (`level` is `info`, `warning` or `error`). Without `after` the page
holds every entry; with it, only those that are new or changed since that
revision, ordered by revision, so a reader keeps its entries by `seq` and asks
again from the page's `revision`. Entries before `firstSeq` were dropped to
bound the history. A page carries at most 256 KiB; `more: true` says further
changes wait. A background run restored after a restart returns the history
its journal kept (see [subagents](subagents.md)); a run without one returns an
empty page.

Open the session WebSocket with `subagents=true` to receive a `subagent_runs`
event with the current runs for the attached session, background runs and
runs a turn waits on alike. It includes `sessionId` and a bounded `runs` array.
A new snapshot follows changes, at most every 100 ms: a run republishes as each
of its agents starts, takes a turn, calls a tool, writes, and ends. Each step
reports `status`, `activity` (what the agent does now), `log` (its recent tool
calls and the first line of what it wrote), `turns`, `toolCalls`, `tokens`,
`startedAtMs` and `endedAtMs`, its own `output` or `error` once it ends, and
`historyRevision`, which moves whenever its history does. A command's running
output moves the history at once and the snapshot at most every 250 ms, so a
reader following a running command also reads the history now and then. A run
a background workflow started names its cell in `origin`. Prompts are cut to
1 KiB, outputs and errors to 4 KiB, and activity, log entries and the origin to
256 bytes. These snapshots use no history cursor and require write access.
Restored task records appear only when they identify the attached session as
their parent.

## Searching saved history on a host

From a remote TUI tab, type `/search [QUERY]`, open **Search history**, or
press the configured history search shortcut. The browser queries the
attached Core using the active session's workspace. It shows matches from
saved, unarchived sessions. Enter opens the matched session on the same host
with its conversation search positioned at the entry when it is still on the
active branch. The results remain in their own tab.

Search and preview require owner or paired-device access. Session grants cover
one attached conversation. The `session_search` model tool is scoped to local
CLI and TUI runs because its results become part of the calling transcript.

Clients can POST a JSON object with `query` and optional `limit` to
`/v2/sessions/{session_id}/history/search`. For a returned hit, GET
`/v2/sessions/{session_id}/history/search/{match_session_id}/{entry_id}`
to read its selected entry and conversation branch.

## Loading recent session history

Use `GET /v2/sessions/{session_id}/snapshot/recent?limit=50` to open a
conversation with a page of its active branch. It captures `state`, transient
activity, the active `leafId`, and the event `cursor` with the page. The newest
linked entries are returned in ancestor-to-leaf order. Open the WebSocket with
`after` set to that event cursor.

If `recentHistory.olderBefore` is present, use its value as `before` in
`GET /v2/sessions/{session_id}/history?before={entry_id}&limit=50`. The response
includes `sessionId`, the requested `before`, preceding entries, and a possible
next `olderBefore` cursor. The anchor is exclusive. Each older page follows
the anchor's stored parent chain, so it remains on the same branch as new
entries arrive or the active branch changes. An absent `olderBefore` means
the page reached the branch root. The entry cursors and the live event cursor
are separate.

Both routes default to 50 entries and accept limits of 1 through 200. Each
page targets 1 MiB of serialized entry data. One large entry is returned whole
when it exceeds that target. Both routes use `Cache-Control: no-store`.
The older-page route reads directly from the persisted session. Use the
full snapshot to load the entire entry tree.

## Forking sessions

The owner HTTP fork endpoint accepts an optional `entryId` and `position`:

```json
{"entryId":"<entry-id>","position":"before"}
```

`before` is the default when `entryId` is present and only accepts a user
message; the new branch ends at that message's parent. `at` copies through the
selected entry. Omitting `entryId` copies the active branch through its leaf.
The response includes `sourceSessionId` and the new `sessionId`; a `before`
fork may also return the selected user text and images. The source session is
unchanged, and copied entries receive new IDs. Connect to the returned
session's WebSocket route to continue on the new branch.

The WebSocket `fork` command forks before the selected user `entryId`, while
`clone` copies the current active branch through its leaf. Both rebind the
WebSocket to the new session and return its `sessionId` in the RPC response.
Use the HTTP fork endpoint to create a fork while keeping the original
WebSocket attached to its session.

## WebSocket protocol

Each WebSocket text frame carries one JSON RPC input record and each server
text frame carries one RPC output record. Messages are limited to 32 MiB.
Binary frames receive a parse failure response. The server enqueues commands
in the order they arrive on a connection. Responses can arrive out of order
and interleave with events. Clients should read continuously and give each
outstanding command a distinct `id` to correlate its response.
A well-formed record with an unknown `type` receives a failure response whose
`id` and `command` are taken from that record, with `unknown command: <type>`
as the error. Malformed JSON or a known command with invalid fields receives an
uncorrelated `command: "parse"` failure.
A successful `prompt` response reports that the prompt was accepted; it does
not indicate that the run has completed.
An `abort` command can cancel the active prompt from attachment preparation
through generation. The worker records the terminal run outcome before
completing the abort command.

The command records are:

- `prompt`, `steer`, `follow_up`, `abort`, and `clear_queue` for running and
  controlling work;
- `bash` to run one direct shell command while the session is idle, and
  `abort_bash` to stop that command;
- `compact` to summarize the model context of an idle session;
- `set_steering_mode` and `set_follow_up_mode` to select queue delivery modes;
- `set_auto_compaction` and `set_auto_retry` to change automatic runtime behavior;
- `set_permission_preset` to apply one permission bundle, and `set_permissions`
  to apply a preset and/or explicit sandbox mode, approval policy, and automatic
  review axes. Changes are accepted during a turn and apply to subsequent tool calls;
- `set_session_name` to set the display name for the session;
- `set_goal` to apply a user-requested goal mutation (set, replace, edit, pause, resume, or clear);
- `export_html` to write a standalone HTML copy of a persisted session;
- `new_session` for replacing the session attached to this connection;
- `fork` and `clone` for creating a separate branch session;
- `get_state`, `get_messages`, `get_fork_messages`, `get_entries`, `get_tree`,
  `get_last_assistant_text`, and `get_session_stats` for reading session state;
- `reply_interaction` to answer a pending question or permission request and
  receive confirmation;
- `get_commands` for listing commands available for invocation via prompts;
- `reload_workspace_resources` to refresh the idle session's prompt templates,
  skills, and context instructions.

`new_session` first aborts current work and clears queued input, then creates a
new empty persistent session. Its optional `parentSession` value is recorded in
the new session metadata. On success, the same WebSocket is rebound to the new
session and the response data contains its `sessionId`; subsequent commands
and events on that connection refer to the new session. This command is
available to owner and paired-device connections, not session grants.

Alongside command responses, clients may receive runtime lifecycle and output
events in Pi's JSON record shapes, plus a `session_settled` event when the
worker's prompt invocation finishes. The Pi-shaped runtime records are
`agent_start`, `turn_start`, `message_start`, `message_update`, `message_end`,
`tool_execution_start`, `tool_execution_update`, `tool_execution_end`,
`turn_end`, `agent_error`, `agent_end`, `auto_retry_start`, `auto_retry_end`,
`compaction_start`, `compaction_end`, and `agent_settled`. The server also
publishes session-state records named `session_model_changed`,
`session_thinking_level_changed`, and `session_settings_changed`. Vanora
warnings, edit previews, and a separate `agent_cancelled` record are not sent
over the WebSocket; cancellation is reported by `agent_settled.aborted` and by
the terminal turn and message records.

The lifecycle records use these fields:

- `agent_start` and `turn_start` carry only `type`.
- `message_start` and `message_end` carry a Pi `message` object.
- `message_update` carries the latest provider `usage` and an
  `assistantMessageEvent`. The assistant event type is `text_start`,
  `text_delta`, `text_end`, `thinking_start`, `thinking_delta`,
  `thinking_end`, `toolcall_start`, `toolcall_delta`, or `toolcall_end`.
  Text and thinking updates use `contentIndex` and `delta` or `content`.
  Tool-call updates additionally use `id`, `toolName`, and `toolCall` fields
  as appropriate.
- `tool_execution_start` carries `toolCallId`, `toolName`, and `args`.
  `tool_execution_update` adds a bounded `partialResult` with `content` and
  `details`; `details.truncated` is true when older output was omitted.
  `tool_execution_end` carries `toolCallId`, `toolName`, a `result` with
  `content` and `details`, and `isError`; `durationMs` is present when known.
- `turn_end` carries `toolResults` and an optional `message`.
- `agent_end` carries the Pi `messages` array and `willRetry`. An
  `agent_end` with `willRetry: true` precedes `auto_retry_start`.
- `auto_retry_start` carries `attempt`, `maxAttempts`, `delayMs`, and
  `errorMessage`; `auto_retry_end` carries `success`, `attempt`, and an
  optional `finalError`.
- `compaction_start` carries `reason`. `compaction_end` carries `reason`,
  optional `result`, `aborted`, `willRetry`, and optional `errorMessage`.
  The result uses `tokensBefore`, `estimatedTokensAfter`, and optional
  `summary`, `firstKeptEntryId`, and `usage`. The server adds `compactionId`
  and `outcome`, and a manual operation may add `commandId`.
- `agent_settled` carries `aborted`.

Normal completion drains accepted steering and follow-up input. An abort or
failure can leave queued input. The snapshot reports it in
`pendingMessageCount`.
Each runtime event carries the `promptId` of the top-level prompt RPC whose
agent run emitted it and a server-generated `runId` for that execution. The
worker serializes top-level runs; `steer`, `follow_up`, and prompt commands
accepted into an already-running queue are part of that run. A `prompt` with
explicit `streamingBehavior` can join while attachments are being prepared.
Queued RPC responses keep their supplied request IDs and include the active
`runId`. Runtime events and final settlement carry the top-level prompt ID
and that same `runId`. A prompt accepted after the current run has settled
gets a new `runId` when it starts. RPC request IDs correlate requests and
responses on their connection. Use `runId` for attribution across clients.
The `agent_end` event marks the end of one agent pass.

An accepted queued request keeps its image bytes in the session queue. The
worker prepares those images for the model when it selects the message for
delivery. A failed decode or normalized size limit omits the affected image
and adds a hint to the user message. Read commands and cancellation remain
available while images are being prepared. `abort` preserves pending input,
and `clear_queue` removes it even while preparation is underway.

Read `session_settled.outcome` for the result of the run. It is `completed`
after normal completion, `aborted` after cancellation, or `failed` on a final
turn or runtime error. A successful retry can recover an earlier failed turn.
The legacy `success` field describes whether the core prompt call returned
normally, which also happens after cancellation and some model failures.

When the session is idle, a successful `set_model` applies the change before
responding and, if the provider, model ID, or API changes, publishes a
cursor-bearing `session_model_changed` event to every client on that session.
Reselecting the active model reloads provider credentials for later requests.
Reselection and failed selection do not emit a model change event. While a run
owns the session, `set_model` and `cycle_model` only validate and queue the switch for
the next turn boundary. Their successful response data contains `pending: true`
(and, for `set_model`, the requested model projection fields); no
`session_model_changed` event is emitted at acceptance, and `get_state.model`
keeps reporting the model that is still active. At the turn boundary the core
applies and persists the switch, then the server publishes the cursor-bearing
`session_model_changed` event with the same Pi model projection and the active
`promptId` and `runId`. `get_state.model` and the session snapshot change only
at that point: before the event they report the old model, and after it they
report the applied model. A deferred `cycle_model` response contains only
`{"pending": true}` because its target is resolved when it applies. Clients
should check `pending` before using model fields from a response. If the current
run does not reach another turn boundary, the queued switch stays pending and
is applied before the next prompt; no applied event is emitted earlier.
The event is replayed with the session cursor after reconnect when retained:

```json
{
  "type": "session_model_changed",
  "model": {
    "provider": "anthropic",
    "id": "claude-sonnet-example",
    "name": "Claude Sonnet Example",
    "api": "anthropic-messages",
    "reasoning": true,
    "thinkingLevelMap": {"high": "high"},
    "input": ["text", "image"],
    "contextWindow": 200000,
    "maxTokens": 8192
  }
}
```

An idle `set_model` response and `get_state.model` use the same credential-free
model projection. A deferred response carries the same projection plus
`pending: true`. It may include `provider`, `id`, `name`, `api`, `reasoning`,
`thinkingLevelMap`, `input`, `contextWindow`, `maxTokens`, `cost`,
`promptCache`, and `inputLimits`; absent fields are omitted. The server never
sends `baseUrl`, `headers`, `compat`, unknown model fields, or provider request
options through these session records.

An idle `set_thinking_level` applies immediately and publishes
`session_thinking_level_changed` when the effective selection changes. While a
run owns the session, `set_thinking_level` and `cycle_thinking_level` queue the
selection for the next turn boundary. A running `set_thinking_level` also
publishes an acceptance `session_thinking_level_changed` for the requested
level without `promptId` or `runId`; a running cycle publishes no acceptance
event. At the boundary the core applies and persists the effective level,
clamping it to the active model when needed, and the server publishes
`session_thinking_level_changed` with that `level` plus the active `promptId`
and `runId`. `get_state.thinkingLevel` keeps the old value until this applied
event. If no further boundary occurs, the queued selection stays pending and
is applied before the next prompt.

Clients that may retry a command after reconnecting can send an optional
idempotent envelope instead of the raw command:

```json
{"type":"rpc_request","requestId":"client-generated-stable-key","command":{"type":"prompt","id":"connection-local-id","message":"Continue the task"}}
```

`requestId` is separate from the command's connection-local `id`. Reuse the
same `requestId` and command payload for one operation; the server returns the
first response without enqueueing the command again. A retry may use a new
command `id`, which is used in the replayed response. Reusing a key with a
different command payload returns a failure response. Keys must be unique per
session; UUIDs are recommended. The fingerprint ignores only command `id`; all
other command fields must match. Existing raw Pi RPC records remain accepted
but do not get deduplicated.

The ledger is scoped to one session and retains up to 1,024 keys. Its SQLite
rows contain a SHA-256 request-ID key, the command fingerprint, lifecycle state,
and timestamp; prompt text and replay responses are not written to disk. A new
claim is committed before the command is dispatched. Same-process retries
reuse the bounded in-memory response cache. On restart, an unfinished claim is
marked `unknown`; repeating it returns an outcome-unknown failure and never
dispatches it again. A completed claim also remains reserved across restart,
but its response is not persisted, so a duplicate receives a failure directing
the client to inspect session history. The client must not automatically replay
commands.

Completed and restart-unknown keys expire after 15 minutes; in-flight claims
do not expire while the server is running. Thus the no-reexecution guarantee
for an old key lasts through that retention window. A session that retains
1,024 keys rejects new idempotent requests instead of evicting unexpired keys.
Responses over 64 KiB, or responses beyond the per-session 1 MiB replay budget,
are not cached; the original call still receives its response, while a
same-process duplicate gets a failure stating that the operation completed
and was not re-executed. Recover the result from session events/history, or use
a new key for a safe read-only query. `new_session`, `fork`, and `clone` are
rejected inside this envelope because they create or switch sessions. The raw
forms of those commands remain available without deduplication.

The `bash` command accepts `command` and optional `excludeFromContext` fields.
The worker emits `bash_execution_start` when it accepts the command,
`bash_execution_update` with `delta` as output arrives, and
`bash_execution_end` when it settles. All three events use the same
server-generated `executionId`. Updates and the original RPC response also
carry the caller's `id` when it was supplied.

The original RPC response returns `output`, `cancelled`, and `truncated`,
plus `exitCode` when available, `fullOutputPath` when a complete-output
file was saved, and `fullOutputError` when truncated output could not be saved
to a temporary file.
The result is added to the session conversation. Set
`excludeFromContext` to `true` to keep that result in history while excluding
it from the next model request. Vanora keeps a bounded output tail in the
result and context, streams observed chunks to the client, and writes the full
output to a securely created file in the OS temporary directory when needed.
A read-only history or state command can run while Bash is active. Other
session mutations must wait until Bash settles. Direct RPC Bash has no default
timeout. Clients can use `abort_bash` on the same WebSocket while the original
`bash` response is pending. Its acknowledgment can arrive before the cancelled
Bash result. `abort_bash` is a no-op when no direct Bash command is running.
Session switches (`new_session`, `fork`, and `clone`) wait for earlier replies
on that connection, so send cancellation commands before requesting a switch.

An owner or `full` grant can send `compact` with optional `customInstructions`.
The server emits `compaction_start` and `compaction_end`. When compaction
writes a checkpoint, its result includes the estimated token counts and
`retainedMessages`. A successful `compact` response additionally carries an
optional `usage` object in Pi's usage shape: `input`, `output`, `cacheRead`,
`cacheWrite`, `totalTokens`, and `cost`. It matches the usage attached to Pi
JSON events and does not use `inputTokens`-style names. `firstKeptEntryId`
identifies the first original message retained in model context when there is
one. The checkpoint applies to future
model requests and is restored from the session file after a restart. Session
history retains the original messages, including attempts omitted from model
context after an overflow.

`set_session_name` accepts a `name` string, trims surrounding whitespace, and
rejects an empty result. It updates the persisted session metadata and is
available while a prompt, Bash command, or compaction is running. `get_state`
includes `sessionName` when a name has been set; starting a fresh session clears
the name, while a fork inherits the copied session metadata.

`set_goal` takes an `input` object and applies the change through the session
owner. For example, `{"action":"set","objective":"Ship the release"}` creates a
goal when none exists or the previous one is complete. For an unfinished goal,
clients present a confirmation and send
`{"action":"replace","expected_goal_id":1,"objective":"Prepare the patch"}`.
The owner validates the replacement and its expected ID in one operation.
`{"action":"edit","objective":"Verify the patch"}` updates the existing goal
and keeps its ID and usage. The other user actions are `pause`, `resume`, and
`clear`. See [goal commands](agent-state.md#goal-command) for status transitions.

The owner can apply goal actions while a model response or tool execution is in
progress. A mutation response contains `message` and the resulting `goal`
snapshot. Subscribers use `goal_todo_state_changed` for ordered live updates
and `get_state` for an initial snapshot. The optional `input.images` accepts
the same image data as a prompt. The host saves the images and appends their
paths to the objective. It stores objectives over 4,000 characters in
`.vanora/goal-attachments/<uuid>/goal-objective.md` under the workspace. Files
remain available to session history and forks. To read the full objective
into an editor, send `{"action":"read_objective","expected_goal_id":1}` in
the same RPC and read `data.objectiveText` from the response.

`export_html` requires a persisted session, accepts an optional `outputPath`
(ending in `.html` or `.htm`), and returns the written path in `data.path`.
Without a path it writes `vanora-session-<session-id>.html` in the session
working directory. The file is written on the CLI/server host; a remote client
receives the server-side path. Parent directories must already exist. Because
it writes directly to the Core host filesystem, `export_html` is strictly
owner-only: paired devices, session grants, delegated Host task sessions, and
sessions with `read-only` permissions are all rejected. Remote clients can
instead download the same standalone document using the HTTP attachment route
`GET /v2/sessions/{session_id}/export.html`.

Use [/share](session-sharing.md) in the TUI to share the active conversation.
For remote sessions, the TUI downloads the selected session with Core owner
access and uploads through the local Vanora account.

The remote TUI's `/reload` calls `reload_workspace_resources` on the session's
Core. It refreshes prompt templates, skills, and contextual instructions from
the session's workspace using its existing discovery options. The response
contains `contextChanged` and a `commandCatalog` with the same metadata as
`get_commands`. The server emits `workspace_resources_reloaded` so other
clients can fetch the updated catalog. A viewing grant can read the catalog.
Owner, paired-device, and full-session access can request the reload after
the session settles. The TUI also refreshes its local themes and keybindings.
Settings and Core plugin registrations are captured when the session opens.

From a remote TUI tab, `/trust` shows plugins in the attached Core workspace.
The Core verifies publisher signatures using `trustedPluginSigners` in its user
settings. `/trust` records approvals for verified packages only. The `/plugins`
panel provides Core owners with live catalog controls.
Owner and paired-device access can save the decision to the Core user's
`trustedPlugins` settings. The Core rehashes the project packages before
saving. If the reviewed workspace or package hashes changed, open `/trust`
again. The Core uses the new decision when it next loads plugins. Restart
the Core to refresh plugins loaded at startup.

The session-bound `GET /v2/sessions/{session_id}/project-plugin-trust` route
returns the workspace, ordered plugin name and hash pairs, signature results,
and matching saved trust. `PUT` on that route accepts `workspace`, the same
pairs as `reviewed`, and the boolean `trusted`. A changed review returns HTTP
409. Approval without a verified package returns HTTP 422.

`get_commands` lists the server's Markdown prompt templates and skills.
The server loads user prompt templates, `<tool-dir>/.vanora/prompts/`, and any
paths specified on `vanora serve` with `--prompt-template` or the settings
`prompts` array. User templates take precedence over project templates, which
take precedence over explicit paths. Start with `--no-prompt-templates` to skip
the default directories. New sessions use the server's startup catalog. When
a saved session or its branch uses a different workspace, the server loads
that workspace's templates, skills, settings, plugins, and MCP configuration.
Both grant types may list command metadata.
The `sourceInfo.path` field carries the file name. The command can be
invoked in the `message` field of `prompt`, `steer`, or `follow_up` with the
usual write permissions. Expanded text is stored in the session transcript.
See [Prompt templates](json-mode.md#prompt-templates) for file syntax.

```json
{
  "commands": [
    {
      "name": "review",
      "description": "Review staged changes",
      "source": "prompt",
      "sourceInfo": {
        "path": "review.md",
        "source": "auto",
        "scope": "project",
        "origin": "top-level"
      }
    }
  ]
}
```

Skill entries use names such as `skill:review` and have `source: "skill"`.
The server discovers user skills, `<tool-dir>/.vanora/skills/`, and
`<tool-dir>/.agents/skills/`, alongside paths supplied with `--skill` or the
settings `skills` array. User skills take precedence over project skills, which
take precedence over explicit paths. `--no-skills` skips the default
directories. Each worker uses the skill catalog for its session workspace.
Send `/skill:review` in the message field to invoke
that skill. Both grant types can list commands, and a matching full grant
or the owner can use a command to send a prompt. See [Skills](json-mode.md#skills)
for file syntax.

The TUI displays events from every client on the shared session. It uses
`runId` to update a local prompt's lifecycle state; if a runtime event arrives
before the prompt response, it can associate the run by matching the event's
top-level `promptId` to its outstanding request. A settlement that arrives
before a queued prompt's response is held temporarily until that response
identifies its `runId`; the TUI bounds this temporary buffer to 64 settlements
and evicts an unmatched entry if it fills. Foreign `agent_error` events remain
visible as shared session output and are not attached to a local prompt.

Core `ask` and tool permission requests arrive as `interaction_request` records
with a numeric ID and either `question` or `permission` kind. Send a
`reply_interaction` command with the number in `interactionId` and a matching
`answers` (or the older typed `answer`) or `permission` response. The
command's `id` correlates its RPC reply. A `question` request carries the
whole `ask` form in `questions`, up to eight questions with their options;
[Asking the user](ask.md#protocol) describes the form and its replies.
An ordinary `ask` has `deferred: true`. The model can continue while the
question is pending, and the request remains answerable after the run
settles. Core delivers the answers as a user message to the same session and
starts a follow-up run if the session is idle. `ask` with `blocking: true`
waits within the tool call and returns the answers directly.
For example, a client can approve one tool invocation with this command.

```json
{"type":"reply_interaction","id":"approval-42","interactionId":123456789,"response":{"type":"permission","value":"allow_once"}}
```

The RPC response carries `data.interactionId` and `data.status`.
`accepted` means Core accepted the decision for the active tool or queued the
answer for the original session.
`not_pending` means the interaction has already been answered, expired, or
closed. `wrong_kind` leaves the interaction pending so the client can correct
the reply. Only `accepted` sets `success` to `true`. Use the `rpc_request`
envelope with a stable request ID to retrieve the first outcome again while
it remains in the server replay cache. A corrected reply uses its own request ID.

The legacy `interaction_response` record still delivers replies without an
RPC acknowledgment. Everyone on the session receives `interaction_resolved`
when the request is answered or closed. View grants can observe interactions,
and the owner and matching full grants can answer. A new worker starts from a
random interaction ID while keeping IDs in the JavaScript safe integer range.

Disconnecting every WebSocket client leaves the accepted run and pending
interactions on Core. An owner or a matching `full` grant can reconnect and
resolve the request. A graceful server shutdown cancels the worker and closes its pending
interactions. A process crash loses them, and they are not recreated when the
session is reopened.

## Reconnect and resynchronization

Disconnecting a WebSocket does not stop work already accepted by its session
worker. Reconnect to the same session route with a still-valid owner or grant
token. The TUI includes its last received event cursor as the `after` query
parameter. The server replays later events before switching to live delivery.
Each replayed or live event is wrapped as
`{"type":"session_event","sessionId":"…","cursor":N,"event":{…}}`.
The cursor is monotonic within one in-memory session worker and is never shared
between sessions. A new connection without `after` starts at the current live
tail. Each worker starts from a randomized cursor base rather than zero, so a
reconnected client can detect a replacement worker even when the old stream had
not emitted any cursor-bearing events. Treat cursor values as opaque. A
`server_event_stream_ready` envelope announces the starting cursor.

### Live Computer Use controls

An owner can attach the session WebSocket with `computerUse=true` to read the
current desktop grant or stop desktop input. Send a raw `computer_use_status`
or `computer_use_stop` record with a unique `id`. Status replies contain
`data.session` with the current grant or `null`, and `data.restrictedBySharing`
when shared session access restricts Computer Use. Stop replies contain
`data.stopped` indicating whether the server found and revoked an active grant.
Stop takes effect while a model tool call is in progress. The `computer_use`
tool reports clipboard availability in its session response.

With desktop helper protocol v6, an opted-in owner can send raw
`computer_use_pause` and `computer_use_resume` records with unique `id` values.
Pause clears the preview, interrupts input, and returns `data.session` after
the helper releases held input. Resume returns `data.session` after validating
the retained grant and taking a fresh frame. A stop or disconnect of the owner
connection that submitted the prompt still revokes the grant. Pause and resume
apply within that foreground run.

To receive live frames, also set `computerUsePreview=true`. The server sends
`computer_use_preview` records with `sessionId` and the latest `preview`, or
`null` when the preview is cleared. These records carry no history cursor and
stay out of session history, replay, and export. The connection stays bound to
the attached session. Normal connections, paired-device credentials, and
session grants have no desktop preview or control access.

A prompt submitted over an owner WebSocket keeps its desktop access for the
lifetime of that connection. When that connection closes, the server releases
the desktop and clears its preview. The prompt can continue using its other
tools. Closing a separate preview connection leaves the submitting owner's
desktop grant active.

For an owner-submitted Host task, `computerUse=true` attaches controls to the
running task's desktop grant. The task run holds the grant until completion,
cancellation, or revocation. The owner can reconnect to the running task to
continue observing it. Eligible test desktops come from the administrator's
configuration for the task's execution directory.

Creating a Full session grant or accepting a paired-device request that can
change model input revokes active desktop control and disables Computer Use
for that session. The server restores this restriction when it opens the session
again. View grants and paired-device reads keep the existing desktop access.

### WebSocket liveness

The server and Rust `RemoteSessionCoordinator` send a WebSocket Ping after
15 seconds without an inbound frame. Any incoming frame, including a Pong,
resets the idle interval. After 30 seconds of silence they drop that socket.
Ping and Pong are WebSocket control frames and consume no event cursors.
Accepted work continues on the session worker when a client loses its socket.

The coordinator reconnects using its last event cursor and reports any sent
command that did not receive a response as `RequestOutcomeUnknown`. The Rust
client allows up to 20 seconds for the WebSocket upgrade and up to 30 seconds
of idle time on an HTTP read. These limits apply through a Relay as well. A
Relay that terminates WebSockets must close the client leg when it loses the
terminal leg so the client can reconnect.

### Shared settings and pending queues

Successful changes to queue modes, automatic compaction, and automatic retry
produce `session_settings_changed` events. The `setting` is `steeringMode`,
`followUpMode`, `autoCompactionEnabled`, or `autoRetryEnabled`, and `value`
carries a mode or boolean. Queue mode changes apply immediately.
During an active run, `set_auto_compaction` and `set_auto_retry` are
pending-until-next-turn. The response data contains `pending: true` and the
current `get_state` keeps the previous active value. The server emits a
`session_settings_changed` event at acceptance for the accepted target, without
`promptId` or `runId`; that event reports the target, not necessarily the value
already active. At the next turn boundary the runtime applies and persists the
target and emits a second `session_settings_changed` event for the applied
value with the active `promptId` and `runId`. The second event is omitted when
the target equals the already-active value. Treat the event carrying
`promptId`/`runId` as the applied state, and re-read `get_state` after it. If
the current run does not reach another boundary, the target stays pending and
is applied before the next prompt. Automatic compaction and retry changes are
saved on the active branch. Queue mode overrides apply during the worker's
lifetime, and a new worker loads the session's captured defaults.

Changes to pending counts produce `session_queue_changed` with
`steeringCount`, `followUpCount`, and the `isBusy` state at that point.
An interrupted run can leave pending items for the next run or for an explicit
`clear_queue`. Queue events report counts, and the transcript exposes
messages once they are delivered. Use the regular prompt, Bash, and compaction
lifecycle events for busy transitions between queue changes.

```jsonl
{"type":"session_settings_changed","setting":"autoRetryEnabled","value":false}
{"type":"session_queue_changed","steeringCount":1,"followUpCount":0,"isBusy":true}
```

These are the payloads inside cursor-bearing `session_event` envelopes.
Authorized owner, `view`, and `full` clients receive them. In Rust,
`SessionEventEnvelope::state_change()` decodes the payload, and
`SessionStateChange::apply_to` updates the affected fields of the last
snapshot in event order.

### Session snapshots

For a fresh view, `GET /v2/sessions/{session_id}/snapshot` returns
`protocolVersion`, `cursor`, `state` (the `get_state` shape), `entries`, and
`leafId` when the active branch has a leaf. `entries` is a flat list in append
order. Each entry has `id`, `parent_id`, `created_at_ms`, `kind`, and `data`.
Follow `parent_id` from `leafId` to rebuild the active branch. The worker
captures these fields together and the response carries `Cache-Control: no-store`.
Open the WebSocket with `after` set to the returned cursor to receive changes
made after that capture.

During a prompt, `activeRun` includes `runId`, optional `promptId` and `turn`,
and `events` containing current assistant drafts and tool activity. Each event
uses the same Pi-shaped WebSocket record and carries the run's `promptId` and
`runId`. The `turn` field is absent during attachment preparation. Build the
transcript from `entries`, replace the live activity display with
`activeRun.events`, and then apply WebSocket events after `cursor`. Assistant
and tool events leave the draft as their corresponding messages reach the
transcript. A parallel tool that has finished can still have a draft result
while the batch is in progress. The server omits `activeRun` once the prompt
has settled.

`lastRun` contains the latest terminal run's `runId` and `outcome`. It may
appear alongside a newer `activeRun`. Use it to reconcile a missed
`session_settled` event for the same run ID. The summary survives a server
restart. If the worker restarts with an active marker and no terminal result,
`lastRun.outcome` is `interrupted`. The summary holds a single run per session.

The live draft retains up to 2,048 events and 1 MiB of event payload, with a
256 KiB limit per event. `truncated: true` means some earlier activity from the
current turn was omitted. Settled messages and tool results remain available
in the transcript. After a server restart, the snapshot starts from persisted
history.

During direct Bash, the snapshot's `activeBash` contains the start metadata
and the latest 64 KiB of observed output at `cursor`. The command preview is
limited to 8 KiB. `commandTruncated` and `truncated` mark omissions from the
command and output respectively. Replace the displayed activity with this
snapshot and append later `bash_execution_update` deltas for that
`executionId`.

`lastBash` holds the latest `bash_execution_end` summary, including
`executionId`, `success`, `cancelled`, and the available `exitCode` or
`error`. `success` means Vanora recorded a result, which can have a nonzero
exit code. Start and summary metadata carry the optional caller `id` when
it fits a 1,024-byte bound. The worker keeps this activity and summary in
memory. A replacement worker restores completed Bash output from the
persisted transcript.

During manual or automatic context compaction, `state.isCompacting` is true
and `activeCompaction` describes the operation at the snapshot cursor. Match
it to subsequent `compaction_start` and `compaction_end` events by
`compactionId`. The reason is `manual`, `threshold`, or `overflow`. A manual
operation may carry its RPC `commandId`; automatic operations carry their
prompt `runId`.

`lastCompaction` holds the same identifier and reason with a terminal
`outcome` of `completed`, `skipped`, `aborted`, or `failed`. It also carries
`willRetry` and an optional error preview. The live `compaction_end` event
includes the same outcome alongside its existing result and retry fields.
The worker keeps the live operation and last outcome in memory. Successful
checkpoints are stored in the session transcript and restored after a restart.

The per-session event journal is bounded to 256 records and 8 MiB, with a
256 KiB maximum per record. If the requested cursor predates retained history,
an event was too large to retain, the server restarted, or an open subscriber
fell behind, it sends a `server_resync_required` envelope at the current
cursor. A broadcast lag triggers this resync even when cursor-journal records
remain replayable, because cursorless interaction resolutions may have been
dropped. The TUI then reloads transcript and run state with `get_messages` and
`get_state`. It never resends a prompt. This event journal is memory-only;
after a server restart clients resynchronize from persisted session state.

Pending `ask` and permission requests are not part of the event cursor journal.
On an ordinary attach, the server replays them before cursor-journal events. If
the server sends `server_resync_required`, that control record comes first,
followed immediately by one `interaction_request` record for each currently
pending item. This is an authoritative replacement snapshot; zero snapshot
records means no requests are pending at that point. Later live interaction
changes follow the snapshot. The server tracks the snapshot's request IDs and
suppresses a matching live `interaction_request` that raced with snapshot
creation; `interaction_resolved` removes that ID, and the next resync replaces
the tracked set. New request IDs continue through normally. Clients should
clear their old pending set on the control record, then process the following
interaction records normally. WebSocket grants are still checked at connection
time and every inbound RPC; revocation closes the connection.

Clients can rebuild persisted state with `get_tree`, or fetch persisted
entries after a known entry ID with `get_entries` (`since` is exclusive).
`get_messages` reads the active conversation branch. It accepts an optional
`limit` from 1 through 200; when present it returns only that recent history
page (also bounded to about 1 MiB of encoded entries) and sets `olderBefore` to
the page's first entry ID when older messages remain. Fetch those older entries
with `GET /v2/sessions/{session_id}/history?before={olderBefore}`. Without
`limit` the full branch is returned, so an older v4 client keeps its existing
behavior. `get_fork_messages` returns non-empty user entries with entry IDs.
Set `activeBranchOnly` to list the active branch and set `includeImages` to
`false` to omit attachment data from the response.
Clients with write access can send `set_entry_label` with an `entryId` and
an optional `label`, or `navigate_tree` with an `entryId` and optional
`options` containing `summarize` and `customInstructions`. The Core applies
the change to the existing session. A label change emits
`session_entry_label_changed`. Navigation that changes the active branch
emits `session_history_changed` so observing clients can reload history.

Clients with session write access can also send `undo` and `redo`. The Core
that owns the worktree applies any file changes and emits the same history
event. Use the request envelope with a stable `requestId` for safe retries.
A preview confirmation is a new command and needs its own request ID.
See [Undo and redo](json-mode.md#undo-and-redo) for command options and
response statuses.

`get_entries` returns entries in append order, and `get_tree` returns the
parent-linked entry tree and active leaf, with sibling entries ordered by their
timestamps. If the tree exceeds the JSON nesting
limit, `get_tree` returns a failed RPC response and the connection stays open.
Use `get_entries` with `since` for incremental reads, or the HTTP snapshot for
full flat history at an event cursor. These queries expose persisted state. The
in-memory journal covers transient stream and lifecycle events only while
retained.

Context compaction is persisted as a Pi-shaped `compaction` entry with
`summary`, `firstKeptEntryId`, `tokensBefore`, optional `details` and `usage`,
and `fromHook`. A provider-native Codex checkpoint keeps its opaque payload in
`details`; `get_messages` reconstructs the corresponding checkpoint record on
the active branch so resume and projection behave exactly as they did before
the restart. Sessions written with the older synthetic assistant checkpoint
message continue to load unchanged.

## Current boundary

Remote listeners terminate TLS directly in Vanora using the configured
certificate and key. The owner remains a bearer token, and session grants are
also bearer tokens. External desktop clients can use the server protocol.
Mobile clients use the [self-hosted Relay entry point](#connect-a-self-hosted-vanora-relay),
which has its own session store and local JSONL RPC workers. The App and Relay
network service are maintained upstream. The server does not provide user
accounts or trusted-proxy identity headers. Multiple sessions
can run in one server process, but they share the server's startup
configuration and owner credential; session grants provide per-session `view`,
`message`, or `full` bearer access without creating user accounts.
