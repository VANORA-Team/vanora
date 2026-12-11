# Vanora server mode

`vanora serve` runs a single long-lived headless server hosting in-process async
`AgentSession` workers (one per session). Work is serialized within each
session while distinct sessions progress concurrently. Clients interact over
HTTP(S) and WebSocket (`vanora::protocol`, protocol version `4`, subprotocol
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

Use `/remote` to host or pair a Core over a Relay or on the local network (one
active invitation per transport), and `/host` to reopen paired hosts.

In `/remote` → **Advanced…**, configure the Relay URL, invitation hostname, or
**Listen interface** (**Automatic** or a specific Wi-Fi/Ethernet/VPN interface,
re-resolved at startup; default port `7717`, CLI equivalent
`remote-control start --lan --listen IP:PORT`). Stop an already running Core
with `vanora remote-control stop` before changing its interface.

### Public or self-hosted Relay

Vanora defaults to `wss://relay.vanora.dev` (sign in with `/login` to the same
Vanora account on both machines). For a self-hosted
[Vanora Relay](https://github.com/VANORA-Team/vanora-relay) implementing
`vanora.relay.v1` with short-code support, set the same HTTPS/WSS root URL
in **Advanced…** or `VANORA_RELAY_URL` on both machines. Set
`VANORA_RELAY_ACCESS_TOKEN` on each machine too.

- **Host** — choose **Host this computer over Relay**. Press **C** to copy the
  20-character code, shown as `XXXX-XXXX-XXXX-XXXX-XXXX`. It works once,
  expires after five minutes, and **R** replaces it. When a device appears on
  the same screen, press **Enter** to approve or **Backspace** to decline.
  Core keeps the encrypted Relay tunnel open in the background until stopped.
- **Client** — choose **Pair with a Relay host**, enter the code, and press
  **Enter**. Vanora checks the code on the configured Relay with the client's
  local credentials.
- **Headless host** — `vanora remote-control pair --relay` prints the code. On the controller, run `vanora remote-control pair-with` and enter the code. This saves the host profile for `vanora --host <name>`.
  `vanora remote-control pending` shows the incoming request ID. Use
  `vanora remote-control approve <id>` or `vanora remote-control decline <id>`.

Devices paired through the retired Relay personal-circle protocol need a fresh pairing code after upgrading the host and controller.

On the official Relay, setting `"relay_auto_approve_same_account": true` in
the host's `~/.vanora/remote.json` automatically approves requests from the
same Vanora account. Self-hosted nodes using a static token always require
manual approval.

### Local network (LAN)

- **Host:** open `/remote` → **Host this computer on LAN**, or run:

  ```sh
  vanora remote-control start --lan
  vanora remote-control pair [--name <label>]
  ```

  Vanora picks an interface (override with `--listen 192.168.1.20:7717`) and
  generates its TLS certificate automatically. The host stays running after the
  TUI/terminal closes. Pairing displays a single-use 20-character code and QR
  code containing the address and code (5-minute TTL; press **C** to copy, **R**
  to rotate; redirecting CLI stdout emits the full invitation text).
- **Client:** open `/remote` → **Pair with a LAN host**, enter the code (uses
  mDNS discovery) or paste the QR invitation link (connects directly — use this
  when mDNS/multicast is blocked, such as over VPN). The client saves its
  device credential and pins the host certificate. Reconnect via `/host` or
  `vanora --host <host-name>`.

Open `/remote` → **Paired devices…** to see the hosts this computer has paired
with and the devices allowed to access this computer. To revoke incoming
access, select that device, press **D**, then confirm with **Y**. The local
Core must be running to list or revoke incoming devices. The same operations
are available on the host with `vanora remote-control devices` and
`vanora remote-control revoke <id>`.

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
- Opening a directory for the first time prompts for workspace trust
  (defaulting to restricted mode, saved on the Core). Change trust via **Host
  menu → Workspace trust**; revoking trust closes affected workers so sessions
  reopen in restricted mode.
- Trusted workspaces also surface sessions from their project `sessionDir`.
  Opening one copies it under its original ID into the Core's active store
  (existing Core sessions take precedence for the same ID).

Workspace & capacity HTTP routes (owner or paired device):

- `GET /v2/workspaces?path=...` / `POST /v2/workspaces` (`{"path":...}`): browse
  (defaults to startup dir) or create directories.
- `GET /v2/workspaces/sessions?path=...` / `POST /v2/workspaces/sessions`: list
  or create sessions in a directory.
- `GET /v2/sessions/{session_id}/workspace`: return canonical directory and trust.
- `GET /v2/workspaces/trust?path=...` / `PUT /v2/workspaces/trust` (`path`,
  `trusted`): read or update trust (`409` if canonical resolution changed).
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
  policy. On Windows and macOS, in-place and temporary host tasks enforce a
  `read-only` boundary.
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
- `/host-task purpose <host> <description>`: record a client-side purpose label.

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

### Device circle host API

Core can publish this computer to multiple device circles with independently scoped workspaces. The trusted
host controller supplies each circle's verified Vanora account IDs and the
workspaces the device owner chose to share. Core scopes task access to the
circle and account. The same account can use a fresh credential on another
device to continue observing its tasks.

The host controller calls these routes using the Core owner token:

| Method and path | Body |
| --- | --- |
| `PUT /v2/shared-circles/{circle}/publication` | `revision`, `memberAccountIds`, `workspaces` containing `id`, `name`, and a canonical local `path` for each published workspace. |
| `POST /v2/shared-circles/{circle}/credentials` | `accountId` of the verified member. Returns a five-minute `bearerToken` and `expiresAtMs`. |

Use UUIDs for circle, account, workspace, and task IDs. Increment the revision
by one for each change after the initial publication. Send updates in order so
Core can apply every revocation even if a member later rejoins. Retrying the
current revision with the same content is safe. Publish an empty workspace list
to withdraw the whole device from that circle.

The member calls these routes using the issued circle bearer token:

| Method and path | Operation |
| --- | --- |
| `GET /v2/shared-circles/{circle}/workspaces` | List published workspace IDs and display names. |
| `PUT /v2/shared-circles/{circle}/workspaces/{workspace}/tasks/{task}` | Start a task with `{"prompt":"..."}`. Retry the same ID and prompt if the response is lost. |
| `GET /v2/shared-circles/{circle}/tasks` | List the member's recent tasks in currently published workspaces. |
| `GET /v2/shared-circles/{circle}/tasks/{task}` | Observe one of the member's tasks. |
| `DELETE /v2/shared-circles/{circle}/tasks/{task}` | Cancel one of the member's tasks. |

Tasks use Core's built-in workspace tools and the host's configured model.
Shell commands and process-based tools are disabled for this API. A workspace
publication pins the directory identity so a replaced path cannot silently
become a shared workspace.

Removing a member, withdrawing a workspace, or replacing its path stops
affected tasks when Core receives the updated publication.
A member's lost connection or expired credential leaves already-running tasks active.
Vanora uses the configured Relay for membership and ordered publication updates. Cross-account invitations require OAuth.
The local owner-only `/v2/shared-circle-relay/{circle}` API publishes this computer, `/refresh` applies pending updates, and `/request` makes an encrypted request to a published device. `GET /v2/relay-workspaces` reads the local Relay workspace settings and `PUT` replaces them with an array of `{name, path}`. The host keeps the paths locally and checks the resulting permissions on every workspace and task request.
The device's tunnel exposes the scoped workspace and task routes through a certificate-pinned TLS connection.

#### Device circles in the TUI

Sign in with `/login vanora`, then open `/circle`. To use a self-hosted Relay, open `/circle <relay-url> <token-file>` with either the static Token or the OAuth access token for that deployment. Core rereads that file for new requests and synchronization.

- Open **Device default folders** and enter the directories this device can share across circles, one per line. An empty list closes access to all directories after you save it.
- Open a circle and choose **Add this device** to add or update this computer in that circle:
  - Choose **Use device default** to follow this device's complete default folder list automatically as it changes (ideal for a personal development circle).
  - Choose **Choose specific folders for this circle** (or **Choose folders for this circle** before defaults are set) to share only selected paths in a team circle. When device defaults are set, the circle can use only directories that also appear in the default list; removing a directory from the default list applies to both circles and stops affected tasks.
- Any circle member can generate a one-use invitation for another OAuth account. Joining grants access to the folders devices share in that circle. The TUI highlights invitations that grant access to devices using device defaults. Static-only Relay deployments use one account.
- Select another member and choose **Remove member** to revoke their access and withdraw their devices from the circle. Choose **Leave circle** to remove your own account. The circle closes when the last member leaves.
- Select a device you published and choose **Withdraw device** to stop sharing its folders in that circle.

Select an online device to browse its workspaces and manage tasks. The circle and device screens refresh after Relay sends an online, offline, or publication event. Core keeps published devices synchronized in the background after the TUI closes.

`/host` also lists published devices from your circles. Look for `[Circle]` and the circle name next to each device. If a device is shared in two circles, select the entry for the workspaces and tasks you want to access. Press Esc from the device menu to return to the host list. To list devices from a self-hosted Relay, open `/circle <relay-url> <token-file>` in the same tab first.

#### Run a circle from the terminal

Run `vanora circle list` to find joined circles and `vanora circle create "Team"` to create one. Run `vanora circle invite <circle-id>` and `vanora circle join <invitation>` to add an OAuth account. To restrict a code to one account, append its ID to the invite command. Use `--confirm-inherited-access` to explicitly approve an invitation that includes devices following their Relay workspace settings or to publish with inherited access in a circle that has other members.

For a self-hosted Relay, pass `--relay URL --token-file FILE` to the circle commands that contact Relay. Save the deployment's static Token or current OAuth access token in `FILE`.

On the host, start Core and set its local workspace permissions.

```sh
vanora remote-control start
vanora circle relay-workspaces allowed-workspaces.json
vanora circle publish <personal-circle-id>
vanora circle publish <team-circle-id> team.json
```

`allowed-workspaces.json` contains the local list, for example `[{"name":"Project","path":"/absolute/path/to/project"}]`. Run `vanora circle relay-workspaces` without a file to inspect the list. Publishing without a manifest uses the computer’s name and follows the local list. Pass a manifest like `{"name":"Build machine"}` to use a custom name. To allow only one directory in the team circle, use this `team.json` manifest.

```json
{
  "name": "Build machine",
  "workspaces": [{"name":"Project","path":"/absolute/path/to/project"}]
}
```

Core assigns stable workspace IDs and keeps paths on the host. To change the team selection, edit its manifest and publish it again. Core persists the sync settings after successful publication. To explicitly manage circles when running `vanora serve` or `vanora remote-control start`, you can repeat `--circle <circle-id>` and set `--circle-relay URL --circle-token-file FILE` for a self-hosted Relay. For CLI access to a foreground Core, set `VANORA_DAEMON_FILE` and pass the same path to `serve --daemon-file`.

On a member's machine, `vanora circle devices <circle-id>` lists published devices and their online status. Add `--watch` for updates as they happen. Start a local Core with `vanora remote-control start` to access a device.

```sh
vanora circle device <circle-id> <host-id> workspaces
vanora circle device <circle-id> <host-id> run <workspace-id> "Review this workspace"
vanora circle device <circle-id> <host-id> tasks
vanora circle device <circle-id> <host-id> status <task-id>
vanora circle device <circle-id> <host-id> cancel <task-id>
```

Choose an explicit `--task-id <uuid>` when you want to retry a submission with the same ID and prompt after losing its response. Use `vanora circle withdraw <circle-id> <host-id>` to stop sharing a device.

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

`vanora remote-control start` (or `enable`) launches the user-level Core daemon
(`status` prints URL and PID; `stop` shuts it down). Defaults to
`127.0.0.1:7717`. For a remote listener, provide `VANORA_SERVER_TOKEN` and TLS:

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
  Non-loopback listeners require `--tls-cert` (PEM chain matching the client
  hostname), `--tls-key`, and `VANORA_SERVER_TOKEN` (at least 32 visible ASCII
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
| `~/.vanora/sessions/` (or `sessionDir`) | Session JSONL files. |
| `~/.vanora/grants.sqlite` | Share grant metadata and token hashes. |
| `~/.vanora/rpc-requests.sqlite` | RPC idempotency fingerprints, session request reservations, prompt run state, archive timestamps. |
| `~/.vanora/durable.sqlite` | Optional Durable task store. If it cannot be opened, `vanora serve` logs a warning and starts without `/v2/durable/*`. |

### Rust client (`vanora::client`)

Add custom private CA roots (in addition to WebPKI/OS roots, preserving full
hostname and chain verification) with `RemoteServerClient::with_additional_ca_pem`:

```rust,no_run
use vanora::client::RemoteServerClient;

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

`RemoteSessionCoordinator` tracks one session, reconnecting with backoff while
preserving the event cursor. Use `spawn` for a full snapshot (branches over 128
entries populate `snapshot.flat_entries` with an empty `snapshot.tree.tree`), or
`spawn_recent(client, session_id, after_cursor, 50)` to fetch a recent page and
load older pages with `RemoteServerClient::session_history_before`.

```rust,no_run
use vanora::client::{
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
vanora daemon start    # detached server on 127.0.0.1:0
vanora daemon status   # print URL and PID; exit 1 if stopped
vanora daemon stop     # graceful shutdown (10 s wait)
vanora --daemon        # attach TUI, starting daemon if needed
```

`vanora daemon start` writes `url`, `token`, and `pid` atomically to
`$VANORA_DAEMON_FILE` (default `~/.vanora/daemon.json`, mode `0600` on Unix) and
logs to `daemon.log` beside it (waits up to 15 s for startup). On Unix it stops
via `SIGTERM`; on Windows via a named shutdown event (with executable validation
against PID reuse). Pass `--daemon-file <path>` to `vanora serve` to publish the
same file under an external supervisor.

`vanora --daemon` opens a new session unless `--session <id>` is given and
cannot be combined with `--server`, `--server-token`, local provider flags, or
`--resume`. Disconnecting leaves active runs and automatic goal continuation
running. Defaults to `--permission-mode ask` (`read-only` on macOS; see
[sandbox.md](sandbox.md)). For unattended full access, start with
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
| `GET` | `/v2/sessions` | Owner, paired, grant | List active sessions (`sessions` + `sessionSummaries`; grants see only their session). |
| `GET` | `/v2/sessions?archived=true` | Owner, paired | List archived sessions (includes `archivedAtMs`). |
| `POST` | `/v2/sessions` | Owner, paired | Start a session with server startup configuration. |
| `POST` | `/v2/session-requests` | Owner, paired | Idempotently create or fork a session by `requestId`. |
| `POST` | `/v2/sessions/import` | Owner, paired | Import a raw JSONL session export (up to 32 MiB; returns `201`). |
| `PUT` | `/v2/sessions/{session_id}/archive` | Owner, paired | Archive a session and stop its worker (`archivedAtMs`). |
| `DELETE` | `/v2/sessions/{session_id}/archive` | Owner, paired | Restore an archived session. |
| `GET` | `/v2/sessions/{session_id}/snapshot` | Owner, paired, matching grant | Full session state, flat `entries`, `leafId`, live activity, and `cursor`. |
| `GET` | `/v2/sessions/{session_id}/snapshot/recent` | Owner, paired, matching grant | State, recent active-branch page, `recentHistory.olderBefore`, and `cursor`. |
| `GET` | `/v2/sessions/{session_id}/history` | Owner, paired, matching grant | Ancestor page preceding `before={entry_id}`. |
| `PATCH` | `/v2/sessions/{session_id}` | Owner, paired | Rename (`{"name":"…"}`). |
| `DELETE` | `/v2/sessions/{session_id}` | Owner, paired | Delete saved session (`409 session_in_use` if clients/work remain). |
| `GET` | `/v2/sessions/{session_id}/path-completions?prefix=…` | Owner, paired, `full` | Up to 20 workspace-relative `{ path, isDirectory }` completions. |
| `GET` | `/v2/sessions/{session_id}/sandbox/status` | Owner, paired | Sandbox readiness (`headline` and `markdown`). |
| `GET` / `PUT` | `/v2/sessions/{session_id}/project-plugin-trust` | Owner, paired | Read or save SHA-256 plugin trust (`409` on hash drift, `422` if unverified). |
| `POST` | `/v2/sessions/{session_id}/history/search` | Owner, paired | Search unarchived workspace sessions (`query`, optional `limit`). |
| `GET` | `/v2/sessions/{session_id}/history/search/{match_id}/{entry_id}` | Owner, paired | Fetch a search hit's entry and branch. |
| `GET` | `/v2/sessions/{session_id}/export.html` | Owner, paired, matching grant | Download standalone HTML snapshot (`Cache-Control: no-store`). |
| `GET` | `/v2/sessions/{session_id}/export.jsonl` | Owner, paired | Download raw session JSONL. |
| `GET` | `/v2/sessions/{session_id}/previews/{preview_id}` | Owner, paired, matching grant | Download latest HTML preview on active branch. |
| `POST` | `/v2/sessions/{session_id}/fork` | Owner, paired | Fork through a selected entry (`entryId`, `position`: `before` or `at`). |
| `GET` / `POST` | `/v2/sessions/{session_id}/grants` | Owner | List active grants or mint a `view`/`message`/`full` bearer grant. |
| `DELETE` | `/v2/grants/{grant_id}` | Owner | Revoke a grant (`404` if unknown or already revoked). |
| `GET` | `/v2/sessions/{session_id}/ws` | Owner, paired, matching grant | Upgrade to WebSocket RPC and event stream. |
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
  (works offline from the worker after restart; `RemoteServerClient::download_session_html`).
  In remote TUI tabs, `/export [path]` downloads to the client (`.jsonl` uses
  `export.jsonl`), `/import <path>` uploads up to 32 MiB (`409` on
  existing/reserved/archived/deleted ID, `400` malformed, `413` oversized;
  recorded `cwd` must exist on the Core host), and [`/share`](session-sharing.md)
  uploads a snapshot using Core owner access and your local Vanora sign-in.
- **Archive:** `PUT …/archive` persists `archivedAtMs`, closes WebSockets,
  cancels active work, and discards queued input (idempotent). Archived sessions
  return `409 session_archived` on snapshot/WS/fork/export until restored via
  `DELETE …/archive`. Rust helpers: `archive_session`, `list_archived_sessions`,
  `restore_session`.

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

Two version-1 workflows are built in (owner-only; `RemoteServerClient` exposes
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
  (`/v2/durable/conversations/1/entries`) as `message` and `tool_result` records.
  - Reuses the server's provider, model, workspace, permissions (`ask` default;
    `read-only` on macOS), MCP servers, and subagent config. With no interactive
    frontend, any call needing approval or `ask` fails closed. Background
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
(used by `RemoteServerClient::get_durable_conversation_entries_page`) to follow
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
| Approve `Permission` / `PlanApproval` | Yes | Yes | No | No | Yes (single-user); owner-only in multi-user |
| `abort`, `clear_queue`, `!bash`, model/thinking, `compact` | Yes | Yes | No | No | Yes |
| List models (`GET /v2/models`, `get_available_*`) | Yes | Yes | No | No | Yes |
| Change sandbox / approval policy | Yes | Yes | No | No | No |
| Create, archive, rename, delete, fork, switch session | Yes | Yes | No | No | No |
| Manage grants, Durable tasks, live Computer Use controls | Yes | No | No | No | No |
| Write HTML directly on host (`export_html` RPC) | Yes (writable, non-task) | No | No | No | No |

Read-only RPCs allowed for all grant levels: `get_state`, `get_messages`,
`get_fork_messages`, `get_entries`, `get_tree`, `get_last_assistant_text`,
`get_session_stats`, and `get_commands`.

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
- **Owner approvals & privacy:** `Permission` (`ownerOnly: true`, `requestedBy`)
  and `PlanApproval` require Host Owner approval. Collaborator turns clamp
  `danger-full-access` to `workspace-write` + `on-request`, and personal desktop
  `computer_use` is disabled. Sensitive paths (`.env*`, `~/.ssh`, `~/.aws`,
  `~/.kube`, `~/.vanora/auth.json`, `grants.sqlite`, private keys/tokens) are
  denied to file tools, sensitive host env vars are stripped from shell
  processes, and a session `SecretRedactor` replaces known host secrets, API
  keys, owner tokens, and grant tokens with `[redacted]` across outputs,
  permission payloads, streams, and subagent summaries.

## WebSocket protocol

Text frames carry one JSON RPC record each (32 MiB limit; binary frames fail
parse). Commands enqueue in arrival order; responses may interleave and finish
out of order, correlated by distinct caller-supplied `id`. Unknown `type` values
return `unknown command: <type>` with the caller's `id`; malformed JSON or
invalid fields return an uncorrelated `command: "parse"` failure.

### Commands

- **Run control:** `prompt` (responds on acceptance), `steer`, `follow_up`,
  `abort` (works from attachment preparation through generation), `clear_queue`.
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
  - Idle `set_model` / `set_thinking_level` apply immediately and emit
    `session_model_changed` / `session_thinking_level_changed`. Reselecting the
    active model refreshes provider credentials without emitting an event.
  - Mid-run calls queue for the next turn boundary (`pending: true`; deferred
    `cycle_model` returns `{"pending": true}`). `get_state` updates only when
    the applied event carrying `promptId` and `runId` is published (a running
    `set_thinking_level` also emits an acceptance event without `promptId`/`runId`).
    Model projections include only credential-free fields (`provider`, `id`,
    `name`, `api`, `reasoning`, `thinkingLevelMap`, `input`, `contextWindow`,
    `maxTokens`, `cost`, `promptCache`, `inputLimits`).
- **Settings & permissions:** `set_steering_mode`, `set_follow_up_mode` (apply
  immediately; worker-lifetime only), `set_auto_compaction`, `set_auto_retry`
  (queued mid-run with `pending: true`; saved on active branch),
  `set_image_auto_resize` (`enabled`, optional `saveDefault: true` saves
  `images.autoResize` for owner/paired; emits `image_auto_resize_changed`),
  `set_permission_preset`, `set_permissions` (accepted mid-turn for subsequent
  tool calls).
- **Session metadata & goals:** `set_session_name` (trimmed, non-empty; allowed
  mid-run), `set_goal` (`set`, `replace` with `expected_goal_id`, `edit`,
  `pause`, `resume`, `clear`, `read_objective`; allowed mid-run; optional
  `images`; objectives > 4,000 chars save to
  `.vanora/goal-attachments/<uuid>/goal-objective.md` — see
  [goal commands](agent-state.md#goal-command)).
- **History & branching:** `new_session` (aborts work, optional `parentSession`,
  rebinds WS), `fork`, `clone` (both rebind WS), `set_entry_label` (emits
  `session_entry_label_changed`), `navigate_tree` (optional `summarize`,
  `customInstructions`; emits `session_history_changed`), `undo`, `redo`
  ([Undo and redo](json-mode.md#undo-and-redo)), `export_html` (optional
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
  keybindings).
- **Interactions:** `reply_interaction` (`interactionId`, `response`) returns
  `data.status` of `accepted` (`success: true`), `not_pending`, or `wrong_kind`
  (keeps pending). See [Asking the user](ask.md#protocol) for `ask` payloads.
  Example permission approval:

  ```json
  {"type":"reply_interaction","id":"approval-42","interactionId":123456789,"response":{"type":"permission","value":"allow_once"}}
  ```

  An `interaction_request` raised by an idempotently submitted prompt carries
  `submissionRef`, the SHA-256 hex digest of the WebSocket envelope's
  `requestId`. It is stable on replay and distinct from the prompt's `id`.
  Frontends using it to correlate a private delivery must keep their randomly
  generated `requestId` private. The reference does not grant access or
  authority to answer. `interaction_response` remains accepted
  without RPC acknowledgment. Everyone receives `interaction_resolved` when
  closed. Disconnecting all clients leaves pending interactions open until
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
    256 bytes).

`get_state` reports `sessionId`, optional `sessionName`, `messageCount`,
`model`, `thinkingLevel`, `autoCompactionEnabled`, `autoRetryEnabled`,
`autoResizeImages`, `goal`, `todos`, `plan`, `permission` (`sandboxMode`,
`approvalPolicy`, `autoReview`), `permissionPreset` (or `custom`), `isBusy`,
`isBashRunning`, `isCompacting`, `pendingMessageCount`, `pendingSteeringCount`,
`pendingFollowUpCount`, and (in multi-user sessions) `participants`.

### Idempotent RPC envelope

Wrap retryable commands in `rpc_request` with a unique per-session `requestId`
(UUID recommended; `new_session`, `fork`, and `clone` are rejected inside this
envelope):

```json
{"type":"rpc_request","requestId":"client-generated-stable-key","command":{"type":"prompt","id":"connection-local-id","message":"Continue the task"}}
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
`streamingBehavior` prompt items drained during that run). `compaction_start` /
`end` add `compactionId`, `outcome` (`completed`, `skipped`, `aborted`,
`failed`), and `commandId` (for manual compaction). Cancellation is signaled by
`agent_settled.aborted` and `session_settled.outcome`.

In Rust, `SessionEventEnvelope::state_change()` and
`SessionStateChange::apply_to` apply state-change envelopes to a snapshot in
order.

## Reconnect, liveness, and snapshots

Disconnecting a WebSocket leaves accepted worker tasks running. Live and
replayed events wrap as:

```json
{"type":"session_event","sessionId":"…","cursor":123,"event":{}}
```

Treat `cursor` as opaque and monotonic per in-memory worker (randomized base per
worker). Reconnect with `?after=<cursor>` to replay missed events;
`server_event_stream_ready` announces the starting cursor. All authorized client
roles (`owner`, paired, `view`, `message`, `full`) receive session events.

- **Liveness:** server and `RemoteSessionCoordinator` send WebSocket `Ping`
  after 15 s idle and drop the socket after 30 s silence. Rust client timeouts:
  20 s WebSocket upgrade, 30 s idle HTTP read (applies end-to-end through Relay).
- **Event journal & resync:** retains up to 256 records and 8 MiB in memory
  (256 KiB max per record). If a cursor is evicted, an event is oversized, the
  server restarts, or a subscriber lags (which may also drop cursorless
  interaction resolutions), the server emits `server_resync_required` followed
  by an authoritative snapshot of all currently pending `interaction_request`
  records (zero records if none are pending; racing live duplicates are
  suppressed). Clients clear local pending interactions and reload state via
  snapshot or `get_messages` + `get_state`.
- **Snapshot fields (`GET …/snapshot`):**
  - `entries` (flat append-ordered list of `{ id, parent_id, created_at_ms, kind, data }`) and `leafId`.
  - `activeRun`: `{ runId, promptId?, turn?, events, truncated? }` (up to 2,048 events / 1 MiB / 256 KiB per event).
  - `lastRun`: `{ runId, outcome }` (persisted across restart; unfinished markers report `interrupted`).
  - `activeBash` / `lastBash`: start metadata + latest 64 KiB output (8 KiB command preview, `commandTruncated`/`truncated`), terminal summary (`executionId`, `success`, `cancelled`, `exitCode`/`error`, optional `id` up to 1,024 bytes; in-memory only).
  - `activeCompaction` / `lastCompaction`: `compactionId`, `reason` (`manual`/`threshold`/`overflow`), `commandId`/`runId`, terminal `outcome` (in-memory only; committed checkpoints persist as `compaction` entries in the session JSONL, including opaque Codex native payloads under `details`).
