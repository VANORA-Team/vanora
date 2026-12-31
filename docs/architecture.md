# Architecture: one Core, many clients

Every Vanora conversation runs in a **Core**: the server that owns
the agent loop, tools, approvals, persistence and the event stream. The terminal
UI, the mobile app, other terminals and the headless modes are all clients of a
Core and reach it through the same `vanora.v4` HTTP and WebSocket protocol
([server.md](server.md)). There is no second way to run a conversation, so what
one client sees, every client sees; the headless modes use a private Core of
their own (see [Headless frontends](#headless-frontends)).

```text
 terminal UI ──┐                        ┌── conversation A ── agent, tools, journal
 terminal UI ──┼── HTTP + WebSocket ──► │
 phone (LAN or ┤      (vanora.v4)        Core
   Relay) ─────┘                        └── conversation B ── agent, tools, journal
```

## Where the Core runs

| Mode | How it starts | Who can reach it |
| --- | --- | --- |
| Shared Core (default) | The first `vanora` that needs it runs `vanora daemon start`, the same way whether Remote is on or off | Every terminal of the user, and paired devices while Remote is on |
| Private Core (`--no-daemon`) | Inside the terminal's own process, on `127.0.0.1` at a random port | Only that terminal; it stops when the terminal exits |

The shared Core publishes its URL, owner token and PID in the discovery file
(`$VANORA_DAEMON_FILE`, default `~/.vanora/run/daemon.json`, mode `0600`). A
private Core's owner token never leaves the process, and it keeps its own Core
state, so private Cores run next to the shared Core and each other over the same
saved conversations.

Both modes run the same server code and the terminal uses the same client code
for both; only the address differs. `--daemon` asks for the shared Core and
fails instead of falling back.

### Local connections

Terminals reach the shared Core over a Unix domain socket that carries the same
HTTP and WebSocket protocol, with the owner token, and needs neither a port nor
TLS. Only the user who started the Core can connect.

| Platform | Endpoint | Who may connect |
| --- | --- | --- |
| Linux, macOS and other Unixes | A stream socket next to the discovery file (`localEndpoints` lists it as `unix`) | The folder has mode `0700` and the socket `0600`; the Core checks the user ID of each connection |
| Windows | A native `AF_UNIX` stream socket (`localSocket` names it), in a folder of its own, such as `~\.vanora\run\daemon.ipc\core.sock` | Access control on that folder admits only the user; both ends check the user the other end's process runs as |

Windows needs Windows 10 version 1803, Windows Server 2019 or later, and the
folder must be on a local NTFS volume. A socket address holds 107 bytes, so for
a longer path, or a discovery file on a network share, the socket goes to
`~\.vanora\ipc` instead. If the Core cannot create the socket,
`daemon.log` has the reason, and a terminal treats it like any shared Core it
cannot reach: it says so and runs a private Core, or fails with `--daemon`. It
does not fall back to loopback HTTPS.

Vanora Desktop uses the same socket. On Windows the Core also serves a named
pipe (`localEndpoints` lists it as `windowsPipe`) for versions of Desktop that
do not know the socket yet; terminals never use it.

The Core still listens on `127.0.0.1` over HTTPS. Relay tunnels end there, and
other local programs may use it as the public API.

Every launch uses the shared Core. Options that would configure a whole Core
(`--api`, `--api-key`, `--base-url`, `--google-cloud-project`,
`--google-cloud-location`, `--provider` without `--model`, `--model` without
`--provider`, `--models`, `--permission-mode`, `--action-review`, `--plugin`,
`--no-plugins` and `--trust-project`, and the terminal's `VANORA_PROVIDER` and
`VANORA_API_KEY`) travel with each conversation the terminal opens, and the
shared Core configures that conversation from them the way a private Core would
configure itself. Options a Core can change in a running conversation (`--provider` with
`--model`, `--thinking`, `--permissions`, `--sandbox-mode`,
`--approval-policy`, `--auto-review`) are applied to it after it opens.
Neither kind applies to conversations the terminal resumes, except that
`--tool-dir` reopens a resumed conversation in that folder. If the shared Core
cannot be started or
reached, or runs another version of Vanora (as after an upgrade), the terminal
runs a private Core with a notice; `vanora daemon stop` lets the next terminal
start a shared Core of its own version.

The shared Core inherits the environment of the process that started it.
Variables exported later in another shell do not reach it; restart it with
`vanora daemon stop`, or use `--no-daemon` for a one-off environment.

## Live conversations on every client

- **One connection per terminal and Core.** All tabs a terminal has on a Core
  follow their conversations over one
  [shared connection](server.md#several-sessions-on-one-connection). Each tab
  keeps its own event cursor and flow control, so closing or stalling one does
  not touch the others. Tabs on different Cores use different connections, and
  so do different terminals. A Core that predates it gets a socket per tab.
- **Event journal.** A Core numbers every event of a conversation. A client
  opens the stream after the cursor it has seen and receives the events it
  missed, then live ones. A gap the journal cannot fill asks the client to
  reload the history.
- **Joining a run.** A client that opens a stream without a cursor while a run
  is in progress receives the run's start, the turn in progress and the output
  that is not in the saved history yet, then the open approvals and questions,
  then live events. A terminal that opens a conversation the phone started
  shows the same streaming reply and the same pending approval.
- **Answering.** An approval, question or plan review can be answered from any
  client allowed to write; the first answer settles it and the others withdraw
  it.
- **Steering.** Prompts, steering and follow-ups from any client go into the
  conversation's queue in the Core, in order.
- **Side questions** (`/btw`) are answered for the asking connection only and
  saved as usage once the turn ends.

## Remote

Remote access is a switch on the running shared Core; turning it on or off
never restarts the Core or changes how Vanora runs. The shared Core always
starts on loopback with its TLS identity. While Remote is on it also listens
on the computer's private addresses (or the address set in `/remote`) and
keeps its Relay connection; turning Remote off closes them. A computer that
never turns Remote on exposes nothing to its network. Only a Core started by
an older Vanora, which cannot take Remote, is replaced the first time Remote is
turned on, after confirmation; running turns end and terminals reconnect on
their own. Conversations in a private Core (`--no-daemon`) stay on that
terminal.

## Lifecycle and reconnection

- Starting, replacing and stopping the shared Core hold a lifecycle lock, so
  two terminals never start two Cores.
- A Core that ends abruptly leaves its socket file behind. The next start
  removes it, but only after finding that nobody listens on it; a live socket,
  a link or another file is never touched.
- A terminal that loses its Core retries with backoff, reading the discovery
  file again on each try: a restarted Core has a new address and owner token.
  It waits until the Core is started again rather than restarting a stopped Core
  on its own.
- The first tab that reaches the Core again opens the next shared connection and
  the other tabs join it. Each replays its missed events by cursor. A prompt
  whose outcome it cannot tell is reported as uncertain instead of being sent
  again.

## One writer per conversation

A run holds the conversation's writer lock for as long as it writes. Two Cores
(for example a `--no-daemon` terminal and the shared Core) cannot write the same
conversation at once; the second run fails with "session in use". Before each
run a Core reads the conversation again if another Core changed it, and its
clients reload the history.

## Settings on this machine

A Core reads a workspace's settings, MCP servers, plugins, prompt templates,
skills and saved `defaultModel` when it opens a session there, so changes made
since the Core started apply to the next conversation. A terminal on the same
machine edits the same files (`/mcp`, `/role-models`, `/plugins`, `/trust`,
`/workspace-trust`) and sends the preferences a running conversation takes at
once (transport, install telemetry, compaction trigger, subagent role models)
to its Core.

## Headless frontends

`vanora -p`, `--mode json`, `--mode rpc`, `--mode acp` and `--mode mcp` run
their conversations in a private Core inside their own process, the way
`--no-daemon` does. Each builds a conversation from its own options, hands it
to that Core and drives it as a Core client over loopback with an owner token
that never leaves the process, then stops the Core when it exits. Every
conversation therefore runs on the Core's execution path, while a headless run
still uses only its own environment and leaves nothing running.

- **Text and JSON** send each prompt and print its run's events; JSON mode
  writes them without the Core's run metadata.
- **RPC** relays its stdio client to the Core in Pi's dialect (see the
  `piHistory` and `vanoraExtensions` connect options in
  [server.md](server.md)). `new_session`, `fork` and `clone` replace the
  conversation in place, and `switch_session` opens the saved conversation
  in a new worker of the same Core.
- **ACP and MCP** serve every session of the process in one Core; editor
  approvals and questions travel as Core interaction requests.

Their conversations go to the same session store, where every client finds
them in the history, and the writer lock keeps two Cores from writing one
conversation at once.

## Code map

| Path | Role |
| --- | --- |
| `crates/vanora-core/src/service` | The Session Service: sessions, workers, event journal, approvals, grants. It names no transport |
| `crates/vanora-core/src/server` | The Core's API in front of that service: HTTP and WebSocket routes, admission, pairing |
| `crates/vanora-core/src/server/multiplex.rs` | The connection that carries several sessions |
| `crates/vanora-core/src/server/ipc.rs` | The Core's local endpoints: the Unix domain socket, and the named pipe for older versions of Vanora Desktop on Windows |
| `crates/vanora-core/src/local_socket` | Native `AF_UNIX` sockets and private access control on Windows |
| `crates/vanora-core/src/remote` | The client: `RemotePeer`, session streams |
| `crates/vanora-core/src/remote/shared.rs` | The client's side of that connection |
| `crates/vanora-core/src/remote/p2p.rs` | WebRTC data channels for direct P2P remote paths |
| `crates/vanora-core/src/secret_vault.rs` | AES-256-GCM envelope encryption for stored credentials (`auth.json`, `im.json`, `paired_hosts`), backed by OS credential stores or explicit server keys |
| `crates/vanora/src/cli/serve.rs` | `vanora serve` and the private Core (`start_embedded`) |
| `crates/vanora/src/cli/daemon.rs` | `vanora daemon` and the lifecycle lock |
| `crates/vanora/src/cli/remote_control.rs` | Starting the shared Core and its Remote switches |
| `crates/vanora-core/src/server/pairing/listeners.rs` | The LAN listeners a Core opens while Remote is on |
| `crates/vanora/src/cli/headless_core.rs` | The private Core of a headless run |
| `crates/vanora/src/cli/headless_prompts.rs` | Prompting that Core from text, JSON, ACP and MCP runs |
| `crates/vanora/src/cli/rpc/bridge.rs` | `--mode rpc` relayed to that Core |
| `crates/vanora-tui/src/local_core.rs` | Which Core a terminal uses, and reconnecting to it |
| `crates/vanora-tui/src/workers.rs` | Each tab's part of the terminal's connection to a Core |
