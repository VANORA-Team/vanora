# Vanora server mode

`vanora serve` runs a single long-lived headless server hosting in-process async
`AgentSession` workers (one per session). Work is serialized within each
session while distinct sessions progress concurrently. Peers communicate over
HTTP(S) and WebSocket (`vanora_core::protocol`, protocol version `4`, subprotocol
`vanora.v4`).

For a single local agent subprocess, use `vanora --mode rpc`
([JSONL over stdio](json-mode.md)). For Telegram, Discord, Feishu, or WeCom,
pass `--im` ([Chat IM bridge](im.md)).

## HTML prototypes

Ask Vanora to build an interactive HTML preview before implementing a UI change
(guided by the bundled `visualize` skill). Each preview is a self-contained HTML
page up to 128 KiB running inline CSS/JS inside an isolated frame on the active
session branch (revisions reuse the same ID). Click its transcript card to open
it in a local browser (links expire after 15 minutes or when the TUI exits).
Authorized HTTP clients can fetch previews via
`GET /v2/sessions/{session_id}/previews/{preview_id}`.

## Remote hosts and pairing

On the computer you want to control, open `/remote` and turn on **Remote**.
The running Core then listens on this computer's private addresses with HTTPS
and LAN discovery, without restarting; turning Remote off closes them again.
**Relay** is optional. Both
switches start off and are saved on this computer across sign-ins. With
Relay off, discovery stays on the local network. A phone acts as a controller.

When restoring Remote, enabling it or creating a pairing code, Vanora
automatically restarts a managed local Core if the executable has been
updated. If Host tasks are unfinished, retry after they finish. Restarting
disconnects clients and can cancel active runs. Older Cores without the Remote
settings API may still require confirmation when you change a switch.

1. Sign in with `/login vanora` on both devices for automatic owner access.
   Once both have obtained their account keys, this works on an offline LAN.
   Signing out removes automatic trust and leaves manual pairings intact.
2. For manual pairing, choose **Pair a device…**. Leave the input empty and
   press Enter to display this computer's code and QR. Enter the code on the
   controller or scan the QR. The code expires after five minutes. Press **D**
   to revoke it or **R** to generate a new one. Once Core accepts a pairing
   request, the code disappears and cannot be used again on either route.
   Approve a pending Relay request with Enter or decline it with Backspace.
   If you decline, generate a new code to try again. The controller saves
   the pairing locally. Other devices must pair separately.
3. Open `/host` and select the computer and workspace. Pairing or discovering
   another computer leaves the selected target unchanged. Vanora tries LAN
   first, then an enabled Relay for that same computer. Session reconnects
   retain the session ID and avoid resending writes.

Open `/remote` → **My devices…**. Under **Computers you can access**, select
a computer to turn off its Remote access or forget it locally.
A signed-in controller can also request shutdown of an offline computer
through the official Relay. An offline LAN-only computer can only be
forgotten locally. Turning off Remote disconnects controllers and keeps
running tasks and pairings.

**Devices allowed to access this computer** lists devices paired with this
computer. Select a device and press `D` to revoke its access, or use
`vanora remote-control devices` and `vanora remote-control revoke <id>`.

### Relay and network settings

The official Relay at `wss://relay.vanora.dev` uses your Vanora OAuth login.
For a [self-hosted Relay](https://github.com/VANORA-Team/vanora-relay),
set the same HTTPS/WSS root URL in **Advanced…** or `VANORA_RELAY_URL` and
set `VANORA_RELAY_ACCESS_TOKEN` on both computers. A static token grants
transport access only. Pair each device manually. **Advanced…** also sets
the hostname and listen interface.

### Direct connections (P2P)

When P2P is on next to Remote and the official Relay, a controller signed in to
the same account can negotiate a direct path. P2P is off by default; turn
it on in the Remote settings of Vanora Desktop or with
[`PUT /v2/remote/settings`](remote-devices.md#remote-settings). Keep Relay on
for signaling and fallback. No new Relay deployment or fixed inbound port is
needed. The controller and this computer ask a STUN server for their public
addresses, `stun.cloudflare.com` on UDP port 3478 unless you set others. STUN
sees network addresses but receives no account tokens or session data. The two
devices also exchange their local addresses, encrypted, so a VPN or a shared
network can connect them without STUN. If UDP is blocked or NAT traversal
fails, sessions stay on the Relay tunnel.

Signing out, turning off P2P, Relay or Remote, or changing the Relay closes the
path. See [Direct paths](remote-devices.md#direct-paths-p2p) for the protocol.

### Listen interface

**Listen interface** defaults to **All LAN interfaces**. While Remote is on,
Core listens on port `7717` on each active private IPv4, IPv4 link-local and
unique-local IPv6 address, including those on virtual adapters. It skips
public addresses. When these addresses change, for example because the
computer joins another network, Core follows within a few seconds and keeps
the connections on addresses that stay. The same one-time pairing code works
on all networks the computer was on when you created it. The daemon URL and
the CLI's direct QR link prefer the default route's LAN address. If a tunnel
owns that route and its address is ineligible, Core prefers the first active
private IPv4 address in system interface order. Run
`vanora remote-control status` to see the primary URL and any additional LAN
addresses Core successfully bound.

To limit access to one network, select its interface and choose **Save**.
This also lets you select a mesh VPN in `100.64.0.0/10` explicitly.
A saved address applies the next time Remote turns on; turn Remote off and on
to move a Core that is already listening.

### Headless pairing

```sh
vanora remote-control start
vanora remote-control pair
```

Add `--relay` to `start` to enable Relay, or use `pair --relay` to explicitly
enable Relay and request a code. `--listen 192.168.1.20:7717` selects a LAN
address. The terminal displays a code and QR. Redirected stdout emits the
full direct invitation or Relay code. On the controller run
`vanora remote-control pair-with` and enter the invitation. Use the returned
name with `vanora --host <name>`. Check `vanora remote-control pending` on
the host and respond with `vanora remote-control approve <id>` or
`vanora remote-control decline <id>`.

See [Remote devices v1](remote-devices.md) for discovery, signed identities,
account verification, pairing and shutdown endpoints.

### Server profiles (`hosts.json`)

You can also define hosts in `~/.vanora/hosts.json` (override path with
`VANORA_HOSTS_PATH`):

```json
{
  "build": {"url": "https://build.example.com:7717", "token_env": "VANORA_BUILD_TOKEN"},
  "lab": {"url": "https://lab.example.com:7717", "token_env": "VANORA_LAB_TOKEN"}
}
```

Host URLs must use HTTPS (HTTP is allowed on loopback only).

### Workspaces, tabs, and trust

- `/host` selects a host; `/host build [path]` browses directories (`P` enters
  an absolute path, `Ctrl+N` creates a directory, `Alt+C` then `Ctrl+X` copies
  a full error). `/host local` returns to a local tab.
- `vanora --host build [--workspace /srv/projects/engine]` connects at startup.
- Each tab is scoped to one host and workspace; `/resume` filters to that
  directory (an explicit full session ID opens its recorded directory).
- A remote directory that nobody has reviewed opens in
  [restricted mode](json-mode.md#workspace-trust), and the tab says so. Only
  the computer that runs the Core decides about trust: run
  `vanora workspace-trust trust` in the directory there and reopen the
  session. In a remote tab, `/workspace-trust` and **Host menu → Workspace
  trust** show the saved decision.
- Trusted workspaces also surface sessions from their project `sessionDir`.
  Opening one copies it under its original ID into the Core's active store
  (existing Core sessions take precedence for the same ID).

Workspace & capacity HTTP routes (owner or paired device):

- `GET /v2/workspaces?path=...` / `POST /v2/workspaces` (`{"path":...}`): browse
  (defaults to startup dir) or create directories.
- `GET /v2/workspaces/sessions?path=...` / `POST /v2/workspaces/sessions`: list
  (with `listRevision`, see [session list changes](#session-list-changes)) or
  create sessions in a directory. If a session cannot be opened, the error
  `session_open_failed` gives the owner the reason in `message`. A provider
  sign-in that has ended does not prevent it; the first prompt reports that.
- `GET /v2/sessions/{session_id}/workspace`: return canonical directory and trust.
- `GET /v2/workspaces/trust?path=...`: read trust.
- `PUT /v2/workspaces/trust` (`path`, `trusted`): update trust (`409` if
  canonical resolution changed). Revoking it closes affected workers so
  sessions reopen in restricted mode. On a Core that other devices can pair
  with, only the owner on the same computer can send it; other devices get
  `404`.
- `GET /v2/host-capacity?workspace=<path>`: sample OS, architecture, CPU/memory,
  recent CPU usage, filesystem free space, and GPU info (with sampling time).

### Delegate work to another Host

Describe the remote task in the source session or run `/host-task new <task>`.
Pick a Host and either **Select directory** or **Use temporary directory** (the
destination Core creates a new empty directory and retains it after completion).

Before dispatching, the two hosts exchange bounded local observations to check
whether the destination already matches the source code (without requiring Git
or assuming matching commits have identical uncommitted files). You then review
and approve execution at that location.

- Tasks run in place under the destination Core's command, sandbox, and approval
  policy. On macOS, Windows, and hosts without a command sandbox, in-place
  and temporary host tasks enforce a `read-only` boundary. Host tasks cannot
  request [additional sandbox permissions](sandbox.md#additional-sandbox-permissions).
- Project resources default to restricted mode (explicit task trust is separate).
- Built-in file tools are confined to the task directory; plugins, MCP servers,
  and LSP processes are disabled. Owner-submitted tasks can access a matching
  configured test desktop ([Computer Use setup](computer-use.md#verify-a-delegated-host-task)).
- Missing directories fail the task; cancellation does not revert writes made
  in an existing directory.

In the source TUI:

- `/host-task`: open the task list (or jump straight to a task awaiting input).
  Keys: `Enter` attach/respond, `B` back, `C` cancel, `R` retry unconfirmed
  submission with the same ID, `M` send finished result to the source model.
- `/host-task hosts`: display Host capacity.
- `/host-task purpose <host> <description>`: record a local purpose label.

On the destination machine, `vanora remote-control tasks [id]` reads stored task
records even while Core is offline. Unfinished tasks load as `interrupted` after
a Core restart.

Host-task HTTP API (owner or paired device):

- `GET /v2/host-task-directories/roots` and
  `GET /v2/host-task-directories?path=...[&after=<cursor>]`
- `GET /v2/host-task-code?path=...` and
  `GET /v2/sessions/{id}/host-task-code` (metadata-only code probes)
- `PUT /v2/host-tasks/{id}` with `execution`:
  `{"kind":"directory","path":"<canonical>"}` or `{"kind":"temporary"}`
  (idempotent for identical payload by the same principal; `409` on mismatch)
- `GET /v2/host-tasks/{id}` (record + pending interactions) and
  `DELETE /v2/host-tasks/{id}` (request cancellation)

### Remote provider credentials

On a host tab, `/login [provider]` and `/logout [provider]` manage stored
credentials on that Core (owner and paired devices over HTTPS or loopback only).
Supports API keys, browser OAuth (paste the redirect URL or authorization code
if the browser cannot reach loopback), device-code OAuth, and Vanora API sign-in
(`/login vanora`). File- or tool-based credentials (such as Google ADC) resolve
on the Core host. Changes take effect on newly started workers; active sessions
keep their loaded credentials. `vanora remote-control start --lan` can start
without authenticated providers so you can pair and sign in afterward.

### Background host daemon (`remote-control`)

`vanora remote-control start` (or `enable`) launches the user-level Core
daemon if it is not running and turns on Remote in it, which opens its LAN
listeners; the Core is the same one `vanora daemon start` and every terminal
start. Only a Core started by an older Vanora is replaced, after it asks;
running turns end and terminals reconnect by themselves. `status` prints the
switches, URL, PID and the LAN addresses Remote listens on. `stop` (or
`disable`) turns Remote off and leaves the Core running. `vanora daemon stop`
ends Core itself. `--listen`, `--url` or `--tls-cert` start a Core fixed to
that listener instead; for a custom listener, provide `VANORA_SERVER_TOKEN` and
TLS.

```sh
vanora remote-control start --tool-dir /srv/vanora \
  --listen 0.0.0.0:7717 --url https://build.example.com:7717 \
  --tls-cert /path/to/fullchain.pem --tls-key /path/to/privkey.pem
```

## Start the server

```sh
VANORA_PROVIDER=anthropic vanora serve --model <model-id> --tool-dir .
```

- `--listen` defaults to `127.0.0.1:7717` (HTTP unless TLS is configured).
  Non-loopback listeners require `--tls-cert` (PEM chain matching the
  advertised hostname), `--tls-key`, and `VANORA_SERVER_TOKEN` (at least 32 visible ASCII
  characters). Enabling TLS on loopback serves HTTPS only.
- If `VANORA_SERVER_TOKEN` is unset on loopback, Vanora generates a random token
  (written to the daemon discovery file, or printed once to a TTY stderr).
- `--session <id>` resumes a specific session at startup; otherwise startup
  opens a fresh session and prints its ID to stderr. Other saved sessions resume
  lazily on attach.
- New sessions capture startup queue, compaction, and retry defaults
  ([Default settings](json-mode.md#default-settings)). Drafts persist on the
  first saved message or explicit goal; unused drafts expire when their idle
  worker retires or the server stops.
- WebSocket upgrades reject requests carrying an `Origin` header and require
  the `vanora.v4` subprotocol (`protocolVersion: 4`).

```sh
VANORA_PROVIDER=anthropic \
VANORA_SERVER_TOKEN="$(openssl rand -hex 32)" \
vanora serve --model <model-id> --tool-dir /srv/vanora \
  --listen 0.0.0.0:7717 \
  --tls-cert /etc/letsencrypt/live/vanora.example/fullchain.pem \
  --tls-key /etc/letsencrypt/live/vanora.example/privkey.pem
```

### Shutdown and storage

Graceful shutdown (`SIGINT`/`SIGTERM` on Unix; `Ctrl+C`, `Ctrl+Break`, console
close, or `vanora daemon stop` on Windows) stops accepting new connections,
gives active HTTP/WebSocket connections up to 30 s to close, cancels active runs
and direct Bash commands, clears queued input, and waits up to 30 s for workers
to persist cancellation results before aborting. Recovered runs with an
unfinished marker report `interrupted`.

| Path | Contents |
| --- | --- |
| `~/.vanora/auth.json` | Provider API keys, OAuth tokens, and `accountDeviceKey` (secret fields encrypted at rest with AES-256-GCM when a credential key source is available; see [At-rest credential encryption](#multi-user-shared-sessions)). |
| `~/.vanora/im.json` | IM bridge accounts, owners, and group policies (`server.token` and secret channel `env` entries encrypted at rest when a credential key source is available). |
| `~/.vanora/sessions/` (or `sessionDir`) | Session JSONL conversation trees. |
| `~/.vanora/state.sqlite` | Private Core state, including grants, paired hosts (with `bearer_token` and Relay `device_seed` encrypted at rest when a credential key source is available), Relay identity, Host task records, RPC request and run state, user trust decisions, Workflow history, and Team state. |
| `~/.vanora/durable.sqlite` | Optional Durable task store. If it cannot be opened, `vanora serve` logs a warning and starts without `/v2/durable/*`. |
| `~/.vanora/cache/cache.sqlite` | Rebuildable provider model catalogs and the last observed terminal palette. |

Vanora imports legacy state when it opens a data directory with legacy state
files. It also migrates legacy
Workflow history when it opens a configured session directory. Disconnect all peers
and stop the old daemon before starting the new version. Migration retires
legacy files after import and validation. It resumes on the next launch if
interrupted.

Opening `state.sqlite` upgrades it to version 2 automatically and preserves
existing device pairings. Older builds that only support version 1 cannot
open the upgraded database. If you need to roll back, back up the data
directory after stopping the old daemon and before launching the new build.

The private state database archives pairing records from earlier Relay schemas.
Devices with legacy scoped credentials need to pair again. To migrate an
offline data directory explicitly, use `vanora migrate --agent-dir DIR` and
add `--sessions-dir DIR` for a separate session directory.

### Remote sessions in Rust (`vanora_core::remote`)

A session carries requests in both directions. For example, a peer can send a
prompt, then receive an `interaction_request` for permission to run a tool and
return the decision with `reply_interaction`.

Add custom private CA roots (in addition to WebPKI/OS roots, preserving full
hostname and chain verification) with `RemotePeer::with_additional_ca_pem`:

```rust,no_run
use vanora_core::remote::RemotePeer;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let ca_bundle = std::fs::read("/path/to/private-ca.pem")?;
    let _peer = RemotePeer::with_additional_ca_pem(
        "https://vanora.example:7717",
        "owner-or-session-grant-token",
        &ca_bundle,
    )?;
    Ok(())
}
```

`RemoteSessionCoordinator` tracks one session, reconnecting with backoff while
preserving the event cursor. Use `spawn` for a full snapshot (branches over 128
entries populate `snapshot.flat_entries` with an empty `snapshot.tree.tree`), or
`spawn_recent(peer, session_id, after_cursor, 50)` to fetch a recent page and
load older pages with `RemotePeer::session_history_before`.

```rust,no_run
use vanora_core::remote::{
    RemotePeer, RemoteSessionConnectionStatus, RemoteSessionCoordinator,
    RemoteSessionUpdate,
};

async fn read_remote_session(
    peer: RemotePeer,
    session_id: String,
) -> anyhow::Result<()> {
    let mut session = RemoteSessionCoordinator::spawn_recent(peer, session_id, None, 50)?;
    while let Some(update) = session.next_update().await {
        match update {
            RemoteSessionUpdate::Snapshot(snapshot) => {
                let _ = (
                    snapshot.state,
                    snapshot.messages.messages,
                    snapshot.tree,
                    snapshot.flat_entries,
                    snapshot.recent_history,
                    snapshot.active_run,
                    snapshot.last_run,
                    snapshot.active_bash,
                    snapshot.last_bash,
                    snapshot.active_compaction,
                    snapshot.last_compaction,
                );
            }
            RemoteSessionUpdate::RequestOutcomeUnknown { command, command_id, .. } => {
                eprintln!("{command} ({command_id}) outcome unknown; inspect history first");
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

- Consume updates continuously (bounded channel applies backpressure).
- `PendingInteractionsReset` clears local pending prompts before replaying the
  server's active set.
- `401`, `403`, `404 session_not_found`, and `409 session_archived` emit
  `Connection(Rejected)` and stop the stream; network errors, unmarked `404`,
  and `503` retry with backoff (honoring `Retry-After` up to 5 s).
- Commands are never replayed automatically; disconnects mid-request emit
  `RequestOutcomeUnknown`. Use `send_request` with a stable `requestId` for
  explicit retries (see [Idempotent RPC envelope](#idempotent-rpc-envelope)).
- Non-success HTTP responses expose `RemoteServerHttpError` as an `anyhow` error
  source (`error.downcast_ref::<RemoteServerHttpError>().map(RemoteServerHttpError::status)`).

## User-level daemon

```sh
vanora daemon start    # background server on 127.0.0.1:0
vanora daemon status   # print service state, URL, and PID; exit 1 if stopped
vanora daemon stop     # graceful shutdown (65 s wait)
vanora daemon restart  # stop and start the background server
vanora daemon enable   # install and start a user login service
vanora daemon disable  # stop and remove the user login service
vanora daemon run      # run the shared Core in the foreground for a supervisor
vanora                 # attach TUI, starting daemon if needed
vanora --daemon        # same, but fail instead of running a private Core
vanora --no-daemon     # run a private Core inside this TUI process
```

The TUI is always a client of a Core. By default it uses this shared daemon, so
every terminal and paired device sees the same conversations live. See
[architecture.md](architecture.md) for the options that need a private Core and
for how terminals reconnect after the daemon restarts.

`vanora daemon enable` registers a user-level login service running
`vanora daemon run` so the shared Core starts automatically when you sign in and
restarts on crashes:

- Linux: `systemd --user` unit at `~/.config/systemd/user/vanora.service`
  (honoring `$XDG_CONFIG_HOME`).
- macOS: `launchd` LaunchAgent at
  `~/Library/LaunchAgents/com.vanora.daemon.plist`.
- Windows: current-user startup entry `VanoraDaemon` under
  `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` with a windowless
  crash-restarting supervisor.

While the service is enabled for the active discovery file, `vanora daemon start`,
`stop`, and `restart` coordinate with the OS service manager so `stop` shuts down
the running server cleanly without disabling login autostart, and `disable` stops
the server and removes the service registration.

`vanora daemon start` writes `url`, `token`, and `pid` atomically to
`$VANORA_DAEMON_FILE` (default `~/.vanora/run/daemon.json`, mode `0600` on Unix)
and writes the default log to `~/.vanora/logs/daemon.log` (waits up to 15 s for
startup). A custom discovery file keeps its log beside it. On Unix it stops
via `SIGTERM`; on Windows via a named shutdown event (with executable validation
against PID reuse). Pass `--daemon-file <path>` to `vanora serve`, or run
`vanora daemon run`, to publish the same file under an external supervisor.

The file also names the daemon's local endpoints, which serve this same API to
the user who started it, without a port or TLS and still with the owner token:

| Field | Value |
| --- | --- |
| `localEndpoints` | A list of `{"kind","path"}`. `unix` is the Unix domain socket on Linux and macOS; `windowsPipe` is the named pipe on Windows, for versions of Vanora Desktop that do not know `localSocket`. |
| `localSocket` | Windows only: the path of the native `AF_UNIX` stream socket that terminals and Vanora Desktop use. It is not in the list because those older versions reject a list with any other kind. |

`vanora daemon status` prints them, and `--json` includes both fields. See
[Local connections](architecture.md#local-connections) for who may connect and
for the Windows versions that have the socket.

`vanora` opens a new session in the shared daemon unless `--session <id>` or
`--resume <id>` names one. Options that configure a whole Core, such as
`--api-key` or `--plugin`, are sent with each conversation the terminal opens,
and the daemon configures that conversation from them. `--daemon` cannot be
combined with `--no-daemon`, `--server` or `--host`; without it, a daemon of
another Vanora version, which keeps running until `vanora daemon stop`, makes
the terminal run a private Core instead. Private Cores run alongside the
daemon. The daemon inherits the environment of the terminal that started it.
Disconnecting leaves active runs and automatic goal continuation running.
Linux, macOS and Windows default to `--permission-mode ask`. A failed sandbox
startup blocks restricted commands. Hosts without a command
sandbox, including Android, default to `full-access` (see [sandbox.md](sandbox.md)).
For unattended full access, start with
`vanora serve --daemon-file <path> --permission-mode allow`.

## HTTP API

Protected routes require `Authorization: Bearer <token>` (owner token, paired
device token, or single-session grant token; no user accounts or trusted-proxy
identity headers). Responses carry `protocolVersion: 4`.

| Method | Path | Access | Purpose |
| --- | --- | --- | --- |
| `GET` | `/v2/health` | Public | Health status and `protocolVersion`. |
| `GET` | `/v2/access` | Owner, paired, grant | Return authenticated principal (`owner`, `paired`, or grant details). |
| `GET` | `/v2/models` | Owner, paired, `full` | List currently authenticated provider models (credential-free metadata). |
| `GET` | `/v2/sessions` | Owner, paired, grant | List active sessions (`sessions` + `sessionSummaries`, each with its Core-host `cwd`, and with `team` for an open session that joined one, which is listed even before its first message; grants see only their session) and the [`listRevision`](#session-list-changes) they were read at. |
| `GET` | `/v2/sessions/events` | Owner, paired | Upgrade to a WebSocket that reports [session list changes](#session-list-changes). |
| `GET` | `/v2/sessions?archived=true` | Owner, paired | List archived sessions (includes `archivedAtMs`). |
| `POST` | `/v2/sessions` | Owner, paired | Start a session with server startup configuration. |
| `POST` | `/v2/session-requests` | Owner, paired | Idempotently create or fork a session by `requestId`. |
| `POST` | `/v2/sessions/import` | Owner, paired | Import a raw JSONL session export (up to 32 MiB; returns `201`). |
| `POST` | `/v2/sessions/import-file` | Owner | Import a JSONL session export from an absolute `path` on the Core host, with no upload limit (returns `201`). |
| `PUT` | `/v2/sessions/{session_id}/archive` | Owner, paired | Archive a session and stop its worker (`archivedAtMs`). |
| `DELETE` | `/v2/sessions/{session_id}/archive` | Owner, paired | Restore an archived session. |
| `GET` | `/v2/sessions/{session_id}/snapshot` | Owner, paired, matching grant | Full session state, flat `entries`, `leafId`, live activity, and `cursor`. |
| `GET` | `/v2/sessions/{session_id}/snapshot/recent` | Owner, paired, matching grant | State, recent active-branch page, `recentHistory.olderBefore`, and `cursor`. |
| `GET` | `/v2/sessions/{session_id}/history` | Owner, paired, matching grant | Ancestor page preceding `before={entry_id}`. |
| `PATCH` | `/v2/sessions/{session_id}` | Owner, paired | Rename (`{"name":"…"}`). |
| `DELETE` | `/v2/sessions/{session_id}` | Owner, paired | Delete saved session (`409 session_in_use` while peers are connected or work is pending). |
| `GET` | `/v2/sessions/{session_id}/path-completions?prefix=…` | Owner, paired, `full` | Up to 20 workspace-relative `{ path, isDirectory }` completions. |
| `GET` | `/v2/sessions/{session_id}/sandbox/status` | Owner, paired | Execution host readiness (`headline`, `markdown` and [`capabilities`](sandbox.md#sandbox-status)). |
| `GET` / `PUT` | `/v2/sessions/{session_id}/project-plugin-trust` | Owner, paired | Read or save SHA-256 plugin trust (`409` on hash drift, `422` if unverified). |
| `POST` | `/v2/sessions/{session_id}/history/search` | Owner, paired | Search unarchived workspace sessions (`query`, optional `limit`); an empty query lists the workspace's sessions. |
| `GET` | `/v2/sessions/{session_id}/history/search/{match_id}/{entry_id}` | Owner, paired | Fetch a search hit's entry and branch. |
| `GET` | `/v2/sessions/{session_id}/export.html` | Owner, paired, matching grant | Download standalone HTML snapshot (`Cache-Control: no-store`). |
| `GET` | `/v2/sessions/{session_id}/export.jsonl` | Owner, paired | Download raw session JSONL. |
| `GET` | `/v2/sessions/{session_id}/previews/{preview_id}` | Owner, paired, matching grant | Download latest HTML preview on active branch. |
| `POST` | `/v2/sessions/{session_id}/fork` | Owner, paired | Fork through a selected entry (`entryId`, `position`: `before` or `at`). |
| `GET` / `POST` | `/v2/sessions/{session_id}/grants` | Owner | List active grants or mint a `view`/`message`/`full` bearer grant. |
| `DELETE` | `/v2/grants/{grant_id}` | Owner | Revoke a grant (`404` if unknown or already revoked). |
| `GET` | `/v2/sessions/{session_id}/ws` | Owner, paired, matching grant | Upgrade to WebSocket RPC and event stream. |
| `GET` | `/v2/connection` | Owner, paired, grant | Upgrade to a WebSocket that carries [several sessions](#several-sessions-on-one-connection); a grant reaches only its own. |
| `GET` | `/v2/durable/task-kinds` | Owner | List registered Durable `{ kind, version }` definitions. |
| `POST` / `GET` | `/v2/durable/tasks` | Owner | Submit a task (optional `requestId`) or page records (`after`, `limit` `1–200`, default `50`). |
| `GET` / `DELETE` | `/v2/durable/tasks/{task_id}` | Owner | Read task state/outcome or request cooperative abort. |
| `POST` | `/v2/durable/tasks/{task_id}/signals` | Owner | Deliver a versioned signal to a waiting task. |
| `GET` | `/v2/durable/submissions/{submission_id}` | Owner | Read admission record (`placed`, `done`, or `unanswered` with `reason`). |
| `GET` | `/v2/durable/conversations/{conversation_id}/entries` | Owner | Read or page Durable transcript entries. |

Failed snapshot, pagination, and WebSocket upgrade responses may include header
`x-vanora-error-code` and JSON `{"error":{"code","message","retryable"}}`
(e.g. `404 session_not_found`, `404 session_entry_not_found`,
`409 session_archived`, `503 session_restore_failed` with `Retry-After`).

`GET /v2/models` returns `{ provider, id, name, api, reasoning, input, contextWindow, maxTokens }`
per authenticated model:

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

### Idempotent session creation and forks

`POST /v2/session-requests` takes a `requestId` (1–256 UTF-8 bytes, shared
across create and fork operations in the server's data directory; mismatched
parameters return `409 request_id_conflict`):

```json
{"type":"create","requestId":"app-operation-1"}
{"type":"fork","requestId":"app-operation-2","sourceSessionId":"<session-id>","entryId":"<entry-id>","position":"before"}
```

The target session ID is reserved in SQLite before opening. Retries return the
live or persisted session (or open a fresh draft if an unused draft expired);
fork replays preserve prompt prefill text/images even after archiving the
source. Rust helpers: `create_session_with_request_id` and
`fork_session_with_request_id`.

### Paging history, import/export, and archive

- **Recent history:** `snapshot/recent` and `history?before=<id>` accept
  `limit` `1–200` (default `50`), target 1 MiB of serialized entries (returning
  one oversized entry whole), and set `Cache-Control: no-store`. Ancestor paging
  follows the anchor's stored `parent_id` chain (`before` is exclusive; omitted
  `olderBefore` marks the root).
- **Forking:** `POST /v2/sessions/{id}/fork` accepts optional `entryId` and
  `position` (`before` default — user entries only, returning prefill
  text/images; `at` includes the entry; omit `entryId` to copy through the
  active leaf). Copied entries get new IDs without rebinding WebSockets (unlike
  WebSocket `fork`/`clone`).
- **Export / import / share:** `GET …/export.html` downloads `vanora-session-<id>.html`
  (works offline from the worker after restart; `RemotePeer::download_session_html`).
  Core serves 8 downloads of the owner and paired devices and 4 of guests at a
  time; more wait their turn. A download breaks off when its client reads
  nothing for 30 seconds or loses its access.
  In remote TUI tabs, `/export [path]` downloads to the local computer (`.jsonl` uses
  `export.jsonl`), `/import <path>` uploads up to 32 MiB (`409` on
  existing/reserved/archived/deleted ID, `400` malformed, `413` oversized;
  recorded `cwd` must exist on the Core host; a tab on this computer's Core
  has it read the file instead, with no size limit), and [`/share`](session-sharing.md)
  uploads a snapshot using Core owner access and your local Vanora sign-in.
  An imported session starts with the permissions of a new one. Permissions,
  plan mode and additional directories recorded in the file stay out of force,
  and the next prompt says so.
- **Archive:** `PUT …/archive` persists `archivedAtMs`, closes WebSockets,
  cancels active work, and discards queued input (idempotent). Archived sessions
  return `409 session_archived` on snapshot/WS/fork/export until restored via
  `DELETE …/archive`. Rust helpers: `archive_session`, `list_archived_sessions`,
  `restore_session`.

### Session list changes

`GET /v2/sessions/events` tells an owner or paired client when to list its
sessions again, so a conversation started on another device, such as in a
terminal on the computer, appears without a manual refresh. Request
WebSocket subprotocol `vanora.sessions.v1`. Ignore frames of unknown types.

```json
{"type":"sessions_changed","revision":"7311046127408316417"}
```

The first frame reports the current revision. Another follows when a session
is created (a new conversation appears with its first message), imported,
forked, renamed (automatic titles included), archived, restored or deleted;
changes close together may share one frame. New messages in an existing
session send none. `GET /v2/sessions` and `GET /v2/workspaces/sessions`
return the revision they were read at as `listRevision`. List again when a
frame's revision differs from your last listing's, comparing for equality
only: a restarted Core starts a new series. The socket uses the session
sockets' [liveness](#reconnect-liveness-and-snapshots) limits and closes when
the paired device is revoked or remote access stops. Only changes made through
this Core are reported, so a terminal started with `--no-daemon` or a
headless run, which writes through a private Core, sends none.

Another frame names every session that runs or has messages waiting, so that a
client can mark it in the list:

```json
{"type":"sessions_active","sessions":[{"sessionId":"…","running":true,"pendingMessageCount":1}]}
```

It is sent when the socket opens and after each change. Sessions missing from
the latest one are idle.

### Grants

`POST /v2/sessions/{session_id}/grants` accepts:

```json
{"permission":"message","expiresInMs":3600000,"participantName":"Alice"}
```

- `expiresInMs`: optional positive integer (omit for non-expiring; `0` or
  overflow returns `400`).
- `participantName`: optional authoritative display name (1–48 single-line
  non-control chars; overrides `?participantName=` on WebSocket connect).
- `bearerToken` is returned only once at creation. `GET …/grants` omits tokens
  and expired entries.
- Sessions with personal desktop history require
  `"confirmPersonalDesktopHistory": true` (otherwise `409 personal_desktop_history_confirmation_required`).
- Revocation and expiry are enforced on every inbound WebSocket RPC and polled
  once per second on idle connections.

### Durable tasks

Two version-1 workflows are built in (owner-only; `RemotePeer` exposes
matching wrappers using JSON values):

- **`server.wait_for_signal`**: submit
  `{"kind":"server.wait_for_signal","input":{"signal":"approval","key":"change-42"},"requestId":"approval-change-42"}`.
  Deliver a signal via `POST /v2/durable/tasks/{id}/signals` with
  `{"signal":"approval","key":"change-42","version":1,"value":{"approved":true}}`.
  Reports `duplicate` (live repeat), `closed` (finished), `404` (unknown task),
  or `400 invalid` (mismatched `signal`/`key`; early valid signals are retained).
- **`vanora.agent`**: submit
  `{"kind":"vanora.agent","input":{"prompt":"Fix the failing test"},"requestId":"agent-run-1"}`
  (optional `abandonOnRestart: true` aborts with reason `restart` on restart;
  `background: true`, blank `prompt`, or unknown kind returns `400`). Returns
  `task`, `submission`, and `entry`. Transcript entries live in `durable.sqlite`
  (`/v2/durable/conversations/{conversationId}/entries`, with the
  `conversationId` of the task) as `message` and `tool_result` records.
  - Every submission starts a conversation of its own, so a task sees only its
    own prompt, messages, and tool results. Up to eight tasks run at the same
    time and share the workspace. A task cannot continue an earlier
    conversation. Its history is not compacted, so it ends with
    `generation_failed` once it exceeds the model's context window.
  - Reuses the server's provider, model, workspace, permissions, MCP servers,
    and subagent config. The [platform defaults](sandbox.md) apply. Without an
    interactive frontend, any call needing approval or `ask` fails closed. Background
    subagents are rejected; Goal, TODO, and CodeMode store state are in-memory
    only.
  - Crashed tasks resume from their last committed checkpoint (up to 4 restarts;
    the 5th faults). Inspection tools are `replay_safe`; mutating tools
    (`bash`, `write`, `edit`, `write_stdin`, `subagent`, `codemode`, MCP) are
    at-least-once.

`requestId` shares one namespace across both workflows; reusing a key with
different kind, input, or options returns `409`.

**Paging Durable lists and transcripts:** `GET /v2/durable/tasks` accepts
`after` and `limit` (`1–200`, default `50`; invalid values return `400` with
`durable_tasks_invalid_limit` / `durable_tasks_invalid_after`).
`GET /v2/durable/conversations/{id}/entries` returns all entries without query
params, or a forward page with `limit` (`1–200`, default `50`) and exclusive
`after` (emitting `nextAfter` only when more entries exist). Pass `order=commit`
(used by `RemotePeer::get_durable_conversation_entries_page`) to follow
commit order using opaque entry cursors; omitting `order` sorts by entry ID.
Invalid pagination returns `400` (`durable_entries_invalid_limit`,
`durable_entries_invalid_after`, `durable_entries_unknown_after`).

## Access matrix

| Capability | Owner | Paired device | `view` grant | `message` grant | `full` grant |
| --- | --- | --- | --- | --- | --- |
| Read state, history, commands | Yes | Yes | Yes | Yes | Yes |
| Download HTML (`GET …/export.html`) | Yes | Yes | Yes | Yes | Yes |
| `prompt`, `steer`, `follow_up` | Yes | Yes | No | Yes | Yes |
| Answer `ask` (addressed to self / `"everyone"`) | Yes | Yes | No | Yes | Yes |
| Answer ordinary permission and plan requests | Yes | Single-user | No | No | Single-user |
| Answer an owner-only request, including [additional sandbox permissions](sandbox.md#additional-sandbox-permissions) | Yes | No | No | No | No |
| `abort`, `clear_queue`, `!bash`, model/thinking, `compact` | Yes | Yes | No | No | Yes |
| List models (`GET /v2/models`, `get_available_*`) | Yes | Yes | No | No | Yes |
| Change sandbox / approval policy | Yes | Yes | No | No | No |
| Create, archive, rename, delete, fork, switch session | Yes | Yes | No | No | No |
| Manage grants, Durable tasks, live Computer Use controls | Yes | No | No | No | No |
| Write HTML directly on host (`export_html` RPC) | Yes (writable, non-task) | No | No | No | No |

Read-only RPCs allowed for all grant levels: `get_state`, `get_messages`,
`get_fork_messages`, `get_entries`, `get_tree`, `get_last_assistant_text`,
`get_session_stats`, and `get_commands`.

`get_session_stats` reports `tokens` with `cacheRead` and `cacheWrite` counts,
plus `cacheReadKnown` and `cacheWriteKnown`. Each flag is true if any request
with prompt usage reported that counter, including a measured zero. A count of
zero with a false flag means the counter was unavailable.
`tokens.total` counts every prompt token either way, cache-read included.
`cacheByModel` reports the same cache counts under each `provider/model` label,
with `knownRead` and `knownWrite` per label. `cacheBySource` groups the same
usage by request purpose, including assistant turns, compaction, and recorded
side requests. Each row includes all prompt tokens in `prompt` and those from
requests reporting a cache read count in `reportedPrompt`.

### Multi-user shared sessions

Minting a `message` grant (`POST …/grants` or `m` in `/access`) enables
multi-user room mode for that session:

- **Identity & presence:** each WebSocket resolves `MessageAuthor` (`id`,
  `name`, `role`). A grant's `participantName` overrides `?participantName=`
  (or `--participant-name`), falling back to `Owner`, `Paired-<short>`, or
  `Guest-<short>`. Ephemeral `session_participants_changed` events announce
  presence (also in `get_state.participants`). Model context renders
  non-chitchat turns as `[Name (role)]: ...`.
- **3-way room routing:**
  - `chitchat`: persisted and broadcast with `roomClass: "chitchat"`, settles
    with `session_settled.silent = true`, excluded from model/worker context.
  - `advise`: brief read-only reply (may delegate to read-only explorers).
  - `command`: top-level agent uses coordination tools (`agent`, `workflow`,
    `task_*`, `send_message`, `list_agents`, `agent_workspaces`, `ask`, `todo`,
    `goal`) and delegates workspace reads, edits, and shell calls to isolated
    worker subagents.
  - Shortcuts: `/chat <msg>` forces `chitchat`; `/advise <msg>` forces `advise`;
    `@vanora` / `@ai` / `@agent` skips `chitchat`. A leading `[[NO_REPLY]]`
    sentinel also settles silently.
- **Targeted `ask`:** optional `target` (name, ID, or `"everyone"`, default
  current speaker). Only the addressed participant or Host Owner may reply;
  answers include `"<Name> (<role>) answered:\n..."`.
- **Owner approvals & privacy:** `Permission` (`owner_only: true`, `requested_by`)
  and `PlanApproval` require Host Owner approval. Collaborator turns clamp
  `danger-full-access` to `workspace-write` + `on-request`, and personal desktop
  `computer_use` is disabled. Turns of `message` and `full` grants are
  collaborator turns in every session, and those of paired devices only in a
  session with a `message` grant. A run of the owner becomes a collaborator's when
  it takes in such a message or an answer to a question, and
  stays one until it ends. Work that was already running keeps its access. Runs
  that Core starts for the results of a collaborator's background work have the
  same limits. Sensitive paths (`.env*`, `~/.ssh`, `~/.aws`,
  `~/.kube`, `~/.vanora/auth.json`, `state.sqlite`, private keys/tokens) are
  denied to file tools, sensitive host env vars are stripped from shell
  processes, and a session `SecretRedactor` replaces known host secrets, API
  keys, owner tokens, and grant tokens with `[redacted]` across outputs,
  permission payloads, streams, and subagent summaries.
- **At-rest credential encryption:** Provider tokens in `~/.vanora/auth.json`,
  IM secrets in `~/.vanora/im.json`, and paired host credentials in
  `state.sqlite` are automatically field-encrypted with AES-256-GCM when an
  unlocked OS credential store (macOS Keychain, Windows DPAPI, or Linux
  `org.freedesktop.secrets`) is available for the default `~/.vanora`
  directory, leaving non-secret metadata readable. For a custom `--agent-dir`
  or headless server, set `VANORA_CREDENTIALS_KEY` (at least 16 bytes),
  provision `$CREDENTIALS_DIRECTORY/vanora-credentials-key` via systemd
  `LoadCredential=`, or opt into the OS credential store with
  `VANORA_CREDENTIAL_STORE=keychain`. When no key source is available—or when
  `VANORA_CREDENTIAL_STORE=file` is set—writes fall back to user-only `0600`
  files. Existing plaintext entries remain readable and upgrade in place on the
  next login, refresh, or save.

## WebSocket protocol

Text frames carry one JSON RPC record each (32 MiB limit; binary frames fail
parse). Commands enqueue in arrival order; responses may interleave and finish
out of order, correlated by distinct caller-supplied `id`. Unknown `type` values
return `unknown command: <type>` with the caller's `id`; malformed JSON or
invalid fields return an uncorrelated `command: "parse"` failure.

A client opens one socket per session (`GET /v2/sessions/{session_id}/ws`) or
follows any number of them on one shared connection. Both carry the same records.

### Several sessions on one connection

`GET /v2/connection` takes the same subprotocol and credentials. A client
attaches each session as a **subscription** and names it with a string of its
choice (1–64 bytes, unique among its open subscriptions):

| Client sends | Meaning |
| --- | --- |
| `{"type":"subscribe","subscription":"a","sessionId":"…","after":123}` | Attach. The session socket's connect options go in as fields: `after`, `subagents`, `hostDispatchV1`, `participantName`, `vanoraExtensions`, `piHistory`. |
| `{"type":"record","subscription":"a","record":{…}}` | One record, as the session socket accepts it. |
| `{"type":"credit","subscription":"a","bytes":65536}` | This much output was consumed (see below). |
| `{"type":"unsubscribe","subscription":"a"}` | Detach. The session and its run go on. |

| Core sends | Meaning |
| --- | --- |
| `{"type":"subscribed","subscription":"a","sessionId":"…"}` | Attached; its records follow. |
| `{"type":"record","subscription":"a","record":{…}}` | One record, as the session socket sends it. |
| `{"type":"unsubscribed","subscription":"a","error":{"status":404,"code":"session_not_found","message":"…"}}` | The subscription ended; nothing follows for it. `error` is absent after `unsubscribe`; it holds the status, `code` and `retryAfter` (seconds) the session socket's upgrade would have returned, `401` when a grant was revoked and `503` when the session's worker stopped. |
| `{"type":"error","message":"…"}` | A frame named no usable subscription. |

- **Independence:** commands of one subscription run in the order sent, without
  waiting for another subscription's. A subscription that is refused, ends or
  falls behind leaves the others alone. Each has its own event cursor; after a
  lost connection, subscribe again with every session's last one as `after`.
  Commands are never replayed.
- **Flow control:** the Core sends up to 8 MiB of a subscription's output ahead
  of its `credit`. Count the UTF-8 bytes of each `record` value, except of
  responses, `interaction_request` and `interaction_resolved`, which are always
  sent. Output held back too long is resynchronized like that of any
  [slow client](#reconnect-liveness-and-snapshots).
- **Limits:** 256 subscriptions per connection (`429` beyond). When too many
  commands wait on one subscription, the next one fails without running. Frames
  may be 1 KiB larger than the 32 MiB record they carry.
- **Older Cores** answer `404`. Open a socket per session there, which every
  Core supports. Ignore frame types you do not know.

In Rust, clones of a `RemotePeer` given a `SharedConnection`
(`RemotePeer::with_shared_connection`) do all of this, including the fallback.
`GET /v2/diagnostics/queues` reports the open session connections and attached
sessions as `sessionConnections`.

### Commands

- **Run control:** `prompt` (responds on acceptance), `steer` and `follow_up`
  (join the active run, or start one like `prompt`), `abort` (works from
  attachment preparation through generation), `clear_queue`.
  For a manual retry, an owner or paired client can resubmit the prompt and
  images with `"intent":{"retry":"<failed-entry-uuid>"}` on an idle session.
  Use the latest failed entry marked `canRetry`. Core clears that failure
  from the saved conversation while retaining partial output and prior
  automatic retry records. It rejects stale or shared branch targets.
- **Direct shell:** `bash` (`command`, optional `excludeFromContext`, no default
  timeout), `abort_bash`. Emits `bash_execution_start` / `update` (`delta`) /
  `end` with `executionId`. Response returns `output`, `cancelled`, `truncated`,
  optional `exitCode`, `fullOutputPath`, and `fullOutputError`.
- **Compaction:** `compact` (optional `customInstructions`) on an idle session.
  Returns token estimates, `retainedMessages`, optional `firstKeptEntryId`, and
  optional `usage` (`input`, `output`, `cacheRead`, `cacheWrite`, `totalTokens`,
  `cost`).
- **Model & thinking:** `get_available_models`, `get_available_thinking_levels`,
  `set_model`, `cycle_model`, `set_thinking_level`, `cycle_thinking_level`,
  `get_scoped_models`, `set_scoped_models` (ordered `{ provider, modelId, thinkingLevel? }`;
  empty restores all; `saveDefault: true` updates Core `enabledModels` for
  owner/paired).
  - For Vanora API, Codex and OpenAI Responses models with `supportsFast: true` in
    `get_available_models`, send `fast: true` with `set_model` to request the
    priority tier. This may increase usage or API costs. Omit `fast` or set it
    to `false` to select standard speed.
  - `{"type":"set_thinking_level","level":"default"}` returns to the model's
    own default thinking level, which then follows the model when it changes.
  - Idle `set_model` / `set_thinking_level` apply immediately and emit
    `session_model_changed` / `session_thinking_level_changed`. Reselecting the
    active model refreshes provider credentials without emitting an event.
  - Mid-run calls queue for the next turn boundary (`pending: true`; deferred
    `cycle_model` returns `{"pending": true}`). `get_state` updates only when
    the applied event carrying `promptId` and `runId` is published (a running
    `set_thinking_level` also emits an acceptance event without `promptId`/`runId`).
    Model projections include only credential-free fields (`provider`, `id`,
    `name`, `api`, `modelSpeed`, `supportsFast`, `fastDescription`, `supportsPersistent`,
    `reasoning`, `thinkingLevelMap`,
    `input`, `contextWindow`, `maxTokens`, `cost`, `promptCache`, `inputLimits`).
- **Settings & permissions:** `set_steering_mode`, `set_follow_up_mode` (apply
  immediately; worker-lifetime only), `set_auto_compaction`, `set_auto_retry`
  (queued mid-run with `pending: true`; saved on active branch),
  `set_image_auto_resize` (`enabled`, optional `saveDefault: true` saves
  `images.autoResize` for owner/paired; emits `image_auto_resize_changed`),
  `set_permission_preset`, `set_permissions` (accepted mid-turn for subsequent
  tool calls). The `set_permissions` reply includes `preset`, `permission`
  and [`sandboxCapabilities`](sandbox.md#sandbox-status).
- **Session metadata & goals:** `set_session_name` (trimmed, non-empty; allowed
  mid-run), `set_goal` (`set`, `replace` with `expected_goal_id`, `edit`,
  `pause`, `resume`, `clear`, `read_objective`; allowed mid-run; optional
  `images`; objectives > 4,000 chars save to
  `.vanora/goal-attachments/<uuid>/goal-objective.md` — see
  [goal commands](agent-state.md#goal-command)).
- **History & branching:** `new_session` (aborts work, optional `parentSession`,
  rebinds WS), `fork`, `clone` (both rebind WS), `set_entry_label` (emits
  `session_entry_label_changed`), `navigate_tree` (optional `summarize`,
  `customInstructions`; emits `session_history_changed`; while the summary is
  written, `abort` cancels the navigation and prompts wait), `checkpoint`
  ([list, preview and restore](json-mode.md#checkpoints), owner-only in idle,
  writable non-task sessions), `export_html` (optional
  `outputPath` ending in `.html`/`.htm`; parent directory must exist; writes on
  Core host; owner-only in writable non-task sessions).
- **Reads & resources:** `get_state`, `get_messages` (optional `limit` `1–200`,
  ~1 MiB cap, returns `olderBefore`), `get_fork_messages` (`activeBranchOnly`,
  `includeImages`), `get_entries` (`since` exclusive, append order), `get_tree`
  (fails cleanly if JSON nesting limit is exceeded), `get_last_assistant_text`,
  `get_session_stats`, `get_commands` (lists prompt templates and `skill:*`
  entries; all grant levels may read, owner/paired/`message`/`full` may invoke —
  see [Prompt templates](json-mode.md#prompt-templates) and
  [Skills](json-mode.md#skills)), `reload_workspace_resources` (emits
  `workspace_resources_reloaded`; TUI `/reload` also reloads local themes and
  keybindings), `get_plan_quota` (owner and paired devices; `data.quota` is the
  subscription quota of the session's provider account, or null; waits for a
  running turn to end).
- **Preferences** (owner and paired devices; wait for a running turn to end):
  `set_transport` (`transport`: `sse`, `websocket`, `websocket-cached` or
  `auto`), `set_install_telemetry` (`enabled`), `set_compaction_trigger`
  (`percent` 1–100, or omitted for the default) and `set_subagent_role_model`
  (`role`, optional `model`).
- **Titles:** `enable_automatic_title` (owner and paired devices) has the Core
  title the conversation from its first message, as described in
  [Automatic session titles](side-questions.md#automatic-session-titles). The
  terminal sends it for conversations on its own machine; RPC mode rejects it.
- **Interactions:** `reply_interaction` (`interactionId`, `response`) returns
  `data.status` of `accepted` (`success: true`), `not_pending`, or `wrong_kind`
  (keeps pending). See [Asking the user](ask.md#protocol) for `ask` payloads.
  The following example approves a single tool call.

  ```json
  {"type":"reply_interaction","id":"approval-42","interactionId":123456789,"response":{"type":"permission","value":"allow_once"}}
  ```

  A `bash` permission prompt with
  `kind.input.sandboxPermissions: "with_additional_permissions"` requires
  the Host Owner to reply with `allow_scoped_once` or `deny`.
  A `request_permissions` prompt accepts `allow_turn`, `allow_resources_session`
  or `deny` for the displayed resource. Ordinary `once_only` prompts accept
  only `allow_once` or `deny`. See
  [Additional sandbox permissions](sandbox.md#additional-sandbox-permissions).

  An `interaction_request` raised by an idempotently submitted prompt carries
  `submissionRef`, the SHA-256 hex digest of the WebSocket envelope's
  `requestId`. It is stable on replay and distinct from the prompt's `id`.
  Frontends using it to correlate a private delivery must keep their randomly
  generated `requestId` private. The reference does not grant access or
  authority to answer. `interaction_response` remains accepted
  without RPC acknowledgment. Everyone receives `interaction_resolved` when
  closed. Disconnecting all peers leaves pending interactions open until
  resolved, cancelled by shutdown, or lost on crash.
- **Teams, workflows, processes, and subagents:** (answered immediately even
  mid-run, except `send_team_message` which runs when the turn yields; see
  [subagents.md](subagents.md)):
  - Owner/paired: `get_team`, `join_team` (optional `team`), `leave_team`,
    `get_team_session` (`session`, optional `known` revision; ~160 latest entries,
    `unchanged: true` when matching), `send_team_message`.
  - Write access: `get_workflows`, `stop_workflow`, `get_processes`,
    `stop_process`, `send_subagent_message` (`taskId`, `mode`: `steer`/`follow_up`),
    `stop_subagent` (`taskId`), `get_subagent_history` (`taskId`, optional `step`,
    optional `after` revision; 256 KiB page cap, `more: true` if truncated).
  - Connect with `?subagents=true` (write access) to receive cursorless
    `subagent_runs` snapshots (throttled to 100 ms; running output to 250 ms;
    prompts truncated to 1 KiB, outputs/errors to 4 KiB, activity/log/origin to
    256 bytes). A step's `delivery` says what became of the changes from its
    worktree: `held`, `resumable`, `pending`, `deferred`, `integrated` or
    `discarded`.

`get_state` reports `sessionId`, optional `sessionName`, `messageCount`,
`model`, `thinkingLevel`, `autoCompactionEnabled`, `autoRetryEnabled`,
`autoResizeImages`, `goal`, `todos`, `plan`, `permission` (`sandboxMode`,
`approvalPolicy`, `autoReview`), `permissionPreset` (or `custom`),
[`sandboxCapabilities`](sandbox.md#sandbox-status), `isBusy`,
`isBashRunning`, `isCompacting`, `pendingMessageCount`, `pendingSteeringCount`,
`pendingFollowUpCount`, and (in multi-user sessions) `participants`.

### Idempotent RPC envelope

Wrap retryable commands in `rpc_request` with a unique per-session `requestId`
(UUID recommended; `new_session`, `fork`, and `clone` are rejected inside this
envelope):

```json
{"type":"rpc_request","requestId":"peer-generated-stable-key","command":{"type":"prompt","id":"connection-local-id","message":"Continue the task"}}
```

- Same `requestId` + same payload (ignoring command `id`) replays the cached
  response without re-dispatching; different payload fails.
- Ledger stores up to 1,024 keys per session in SQLite (SHA-256 of `requestId`,
  fingerprint, state, timestamp — no prompt text or response bodies). Full
  ledgers reject new keyed requests rather than evicting unexpired keys.
- Completed and restart-unknown keys expire after 15 minutes (in-flight claims
  do not expire while running). Same-process responses > 64 KiB or exceeding the
  1 MiB per-session cache budget, and any claim after a server restart, report
  completed/unknown without re-executing; inspect session history before sending
  a new `requestId`.

### Runtime events

Runtime events share the lifecycle record names from
[Event format](json-mode.md#event-format) (`agent_start`, `turn_start`,
`message_start`, `message_update`, `message_end`, `tool_execution_start`,
`tool_execution_update`, `tool_execution_end`, `turn_end`, `agent_error`,
`agent_end`, `auto_retry_start`, `auto_retry_end`, `compaction_start`,
`compaction_end`, `agent_settled`), plus:

- `session_settled`: terminal `outcome` is `completed`, `aborted`, or `failed`
  (prefer `outcome` over `success`, which only reflects whether the core call
  returned normally).
- `session_model_changed`, `session_thinking_level_changed`,
  `session_settings_changed` (`steeringMode`, `followUpMode`,
  `autoCompactionEnabled`, `autoRetryEnabled`), `session_queue_changed`
  (`steeringCount`, `followUpCount`, `isBusy`), `scoped_models_changed`,
  `image_auto_resize_changed`, `goal_todo_state_changed`.

Every runtime event in a prompt run carries the top-level `promptId` and a
server-generated `runId` (shared by queued `steer`, `follow_up`, and
`streamingBehavior` prompt items drained during that run). During generation,
`steer` requests an interruption and starts another model request under
the same `runId`. A `turn_end` with `message.stopReason` set to `steered`
leaves the run active. During tool execution, `steer` waits for the current
batch's results, including calls that need approval. `bash` can return a
running session early while waiting for output, and `write_stdin` can end
its output wait after sending input. The next request includes the tool
results followed by the steering message.
Use `follow_up` to wait until the current work finishes.

`compaction_start` and `compaction_end` add `compactionId`, `outcome`
(`completed`, `skipped`, `aborted`, `failed`), and `commandId` (for manual
compaction). Cancellation is signaled by `agent_settled.aborted` and
`session_settled.outcome`.

In Rust, `SessionEventEnvelope::state_change()` and
`SessionStateChange::apply_to` apply state-change envelopes to a snapshot in
order.

#### WebSocket steering

Once the provider returns a response ID, Vanora handles steering on the
active WebSocket according to the endpoint.

- On the public OpenAI Responses API, Vanora lets the current response
  finish before sending new input. It never requests Codex Responses Lite.
- On the official Codex endpoint, Vanora sends `response.interrupt` for
  Responses Lite models and lets other models finish normally.
- Custom Codex endpoints and custom OpenAI Responses gateways with
  WebSocket enabled receive `response.interrupt`.

Even if the interrupt is rejected or never acknowledged, Vanora reads
until the matching `response.completed` or `response.incomplete` with
reason `interrupted`. Completed items enter history. Calls that have yet
to run receive `aborted before dispatch` and unfinished items are discarded.

When the retained history matches the provider's response, Vanora can reuse
the socket and send just the new input with `previous_response_id`.

A WebSocket connection alone does not guarantee support for interruption.
If the stream cannot be settled or the ID is unavailable, Vanora drops it
and sends the revised history in a new request. HTTP streams use this path
directly. If the endpoint rejects `previous_response_id` before generation,
Vanora retries with the complete history. The provider determines whether
a disconnect stops generation and billing. See the
[transport settings](json-mode.md#default-settings).

## Reconnect, liveness, and snapshots

Disconnecting a WebSocket leaves accepted worker tasks running. Live and
replayed events wrap as:

```json
{"type":"session_event","sessionId":"…","cursor":123,"event":{}}
```

Treat `cursor` as opaque and monotonic per in-memory worker (randomized base per
worker). Reconnect with `?after=<cursor>` to replay missed events;
`server_event_stream_ready` announces the starting cursor. A stream opened
without `after` during a run first receives that run's `agent_start`,
`turn_start` and the output not yet in the saved history, as plain events
without a cursor, then the pending interactions. All authorized peer roles
(`owner`, paired, `view`, `message`, `full`) receive session events. An
interaction request a tool call made carries that call's `toolCallId`.

Two connect options serve clients that report a conversation the way Pi's
JSONL RPC does, such as `vanora --mode rpc`: `?vanoraExtensions=true` also
sends runtime `warning` and `tool_execution_preview` events, live only and
without a cursor, and `?piHistory=true` encodes messages, session entries and
`get_state` in Pi's form.

- **Liveness:** server and `RemoteSessionCoordinator` send WebSocket `Ping`
  after 15 s idle and drop the socket after 30 s silence. Both send a record
  above 64 KiB in WebSocket fragments with a `Ping` and a `Pong` after each, so
  a slow connection shows progress. The server also counts the bytes of a record
  that is still arriving. Rust transport timeouts: 20 s WebSocket upgrade, 30 s
  for each fragment, 30 s idle HTTP read (applies end-to-end through Relay).
- **HTTPS connections:** Core closes an HTTP/1.1 connection that waits 2 minutes
  for its next request, and any connection that sends nothing in its first
  2 minutes. This does not cut requests, replies or WebSockets in progress. A
  Core that other devices can pair with keeps at most 128 connections to other
  computers, 64 of them to one address, and refuses further ones.
- **Event journal & resync:** retains up to 256 records and 8 MiB in memory
  (256 KiB max per record). If a cursor is evicted, an event is oversized, the
  server restarts, or a subscriber lags (which may also drop cursorless
  interaction resolutions), the server emits `server_resync_required` followed
  by an authoritative snapshot of all currently pending `interaction_request`
  records (zero records if none are pending; racing live duplicates are
  suppressed). Peers clear local pending interactions and reload state via
  snapshot or `get_messages` + `get_state`.
- **Snapshot fields (`GET …/snapshot`):**
  - `contextUsage` (when available on full and recent snapshots) reports `tokens`, `contextWindow`, and `percent`. During a run, follow `context_usage` events with `tokens` and `context_window`. After compaction, the count and percentage can be null until the next response.
  - `entries` (flat append-ordered list of `{ id, parent_id, created_at_ms, kind, data }`) and `leafId`.
  - `activeRun`: `{ runId, promptId?, turn?, events, truncated? }` (up to 2,048 events / 1 MiB / 256 KiB per event). The events cover what the run did after its last saved entry, so they can start or finish a tool call that a message in `entries` already holds: match tool events to calls by `toolCallId` instead of showing the call twice.
  - `lastRun`: `{ runId, outcome }` (persisted across restart; unfinished markers report `interrupted`).
  - `activeBash` / `lastBash`: start metadata + latest 64 KiB output (8 KiB command preview, `commandTruncated`/`truncated`), terminal summary (`executionId`, `success`, `cancelled`, `exitCode`/`error`, optional `id` up to 1,024 bytes; in-memory only).
  - `activeCompaction` / `lastCompaction`: `compactionId`, `reason` (`manual`/`threshold`/`overflow`), `commandId`/`runId`, terminal `outcome` (in-memory only; committed checkpoints persist as `compaction` entries in the session JSONL, including opaque Responses and Codex checkpoints under `details`).
