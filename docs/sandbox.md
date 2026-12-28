# OS sandbox

Vanora runs agent `bash` calls and manual `!` commands inside a host-level OS
sandbox on Linux, macOS, and Windows, backed by the pinned `crates/vanora-sandbox`
submodule (`agent_sandbox::Sandbox`) and embedded in the `vanora` executable.

| Platform | Confinement | Setup |
| --- | --- | --- |
| Windows | Microsoft MXC ProcessContainer. | [Native ProcessContainer with denied paths](#windows-installation) on x64 or ARM64. |
| Linux | Fresh namespaces per command via Bubblewrap and seccomp. | System `bubblewrap` package and unprivileged user namespaces. |
| macOS | Seatbelt profile per command. | System `/usr/bin/sandbox-exec` and process inspection. |
| [Android (Termux)](termux.md) | Commands run as the Termux app. New sessions default to `full-access`. | None. |
| Others | No command sandbox. New sessions default to `full-access`. | |

On platforms without a command sandbox, the system default is `full-access`
and `sandbox.json` is ignored. Shell commands run with the current user's
permissions. Select `read-only` to refuse shell commands. Explicit
`workspace-write` settings also resolve to `read-only` and preserve the
approval policy. A failed sandbox startup on Linux, macOS, or Windows never grants
full access.

### Sandbox status

When the sandbox is enabled but cannot start, restricted shell commands are
refused. Check readiness with `vanora sandbox status` (or `/sandbox status` in
the TUI). The CLI exits with status `1` when the sandbox is unavailable.
A session whose sandbox failed to start retries before each prompt.

`vanora sandbox status --json` reports `isReady`, `mode`, `networkRequest`, and
`capabilities` for the current workspace (or `--workspace <path>`). A disabled
sandbox can report `ok: true` with `isReady: false`. In the TUI, `/sandbox status`
also shows the current session's permissions.

RPC `get_state` and `set_permissions` return `sandboxCapabilities` for the
session. Both reports include `backend`, `policyVersion`, `limitations`, and
the following fields.

| Field | Meaning |
| --- | --- |
| `supported` | Restrictions available on the execution host after probing the backend. |
| `allowed` | Resource classes permitted by host policy and network settings. Individual paths and destinations still need validation. |
| `requestable` | Additional permissions the agent can request in this session. |
| `effective` | Current `mode`, `network`, and `toolRootCount`. `readRootCount`, `writeRootCount` and `domainCount` count active resource grants for default commands. |

Unconfined sessions can omit `sandboxCapabilities` or return `null`. If
the sandbox fails to start, the supported flags are false and
`effective.network` is `null`.

A command can see the workspace, its private temporary files, runtime files
and configured tool roots. Windows also shares [installed tools and platform
directories](#windows-commands-tool-roots-and-git) read-only. An outside directory can be hidden even if the
host user can read it. For example, listing the parent of the workspace may
show only the workspace. Request the specific directory needed to read a
sibling project. File tools run on the host and have a separate access policy.

A session reuses its sandbox across commands. Concurrent commands and
commands with [additional sandbox permissions](#additional-sandbox-permissions)
use separate sandboxes. Commands use a private home, temporary directory,
and cache. Linux can reuse temporary files between commands in the same
sandbox. Background processes terminate with the command. Cancelled,
timed-out, or failed commands release their sandbox session. Idle sandboxes
close after 10 minutes or when the session ends.

On Unix, `bash` calls and manual `!` commands use `bash -c`. Outside the
sandbox they inherit Vanora's environment and skip login profiles. Export
any required `PATH` changes before starting Vanora, or use `bash -lc '…'`
for a command that needs a login profile.

The model's `bash` tool rejects explicit delay commands such as `sleep` and
standalone `wait`. For a running command, use `write_stdin` to inspect available
output or send input. `write_stdin` can also wait for exit with `waitMs` (up to
30 seconds). Sessions with completion delivery enabled receive the exit status
and retained output automatically. If a command is still running after the
background estimate (`bash.expectedMs`, 10 minutes by default), the session
receives one check-in. Use `write_stdin` with a fresh `expectedMs` to schedule
the next check.

When a sandboxed `bash` command fails, its result gives the agent a short note
with the network state and writable locations that applied. The note is
separate from the command's own output.

Only shell commands run inside the OS sandbox. Language servers run as the
host user and request approval before starting in sandboxed sessions (see
[lsp.md](lsp.md)). Shell network restrictions do not apply to `web_search`,
`web_fetch`, `image_generate`, MCP, or model requests.

### Protected paths

- Sandboxed commands and the host-side `write`, `edit`, `image_generate`, and `apply_patch` tools
  cannot write to `.git`. Other dotfiles, including `.env`, stay writable in a
  writable workspace; protect them with `denyWrite` when a project needs that.
- `<workspace>/.vanora` is write-protected by default so sandboxed
  commands cannot alter project configuration.
  Explicit `write`, `edit`, or `apply_patch` calls to `.vanora` require
  outside-sandbox approval.
  Vanora refuses writes through unapproved symlinks and writes to `.vanora`
  during delegated Host tasks.

For a Host task or subagent checkout under `.vanora`, the sandbox exposes
only the selected workspace. Its parent and sibling checkouts stay private.

Write protection still permits reads. The [host policy](#host-policy) applies
to sandboxed commands and the built-in file tools. Use `denyRead` to block
access and hide entries from `ls`, `find` and `grep`. Use `denyWrite` to
prevent changes. File tools refuse hard links when the applicable rules
cannot exclude a protected alias.

For sandboxed commands, this covers `.git` and `.vanora` at the top of every
writable directory, even if they do not exist, and the repositories that exist
below it when the command starts. The directory of a submodule without a
repository is read-only as a whole. On Linux and Windows a command can create a
new repository in any other directory. The next command cannot write to its
`.git`. Before you run Git in a directory that a command created, consider that
the configuration of a repository can start programs.

While a command runs, a missing `.git` or `.vanora` appears as an empty
directory. Your own programs can use it, so `git init` works as usual, and what
you put there stays. `git clone <url> .` refuses such a workspace until the
command ends, and `cargo init` creates no repository there. On Windows you
cannot rename the workspace, or a directory that contains a repository, while a
command runs.

In WSL, keep projects below your Linux home directory. A Windows drive such as
`/mnt/c` also finds `.git` under other names, such as `.GIT`, and the sandbox
can protect only one of them. Commands can therefore only read a project there,
while file tools can still write. A command that has to write needs approval to
run outside the sandbox. Vanora for Windows has no such limit.

On Linux, newly created matches for `denyWrite` globs can
remain visible until the command exits. See the
[Linux](../crates/vanora-sandbox/src/backend/linux/README.md#known-limits) and
[Windows](../crates/vanora-sandbox/src/backend/windows/README.md) backend guides.

## Building from source

Building the `vanora` package includes the OS sandbox runtime on Linux, macOS, and Windows:

```sh
cargo build --release --locked -p vanora
```

- **Linux:** `target/release/vanora` dispatches the sandbox runner in-binary
  before spawning threads. Installed outside writable workspaces, it executes
  itself directly. Launched from inside a writable checkout (such as
  `./target/release/vanora`), it stages a verified copy under
  `$XDG_STATE_HOME/vanora/sandbox/runtime/<sha256>/linux-sandbox-runner`
  (default `~/.local/state/vanora/sandbox`), which must lie outside the
  workspace and policy bind roots. Install the distribution's `bubblewrap`
  package. `/usr/bin/bwrap` must support `--as-pid-1`, `--bind-fd`, and
  `--ro-bind-fd`. AppArmor and container policies must allow user namespaces
  and seccomp. Remove any obsolete `runnerPath` setting.
- **macOS** uses the system Seatbelt launcher. macOS privacy settings still
  apply to the workspace.
- **Windows** builds include the Microsoft MXC Rust SDK. When running
  `vanora.exe` from a writable workspace, the sandbox protects the executable
  as read-only and applies the usual workspace policy to other files. Windows
  could load a library that a command puts beside the executable. Terminal
  commands therefore start from a private copy of `vanora.exe` in the
  temporary directory.

### Windows installation

The x64 and ARM64 builds of `vanora.exe` link the official
[Microsoft MXC Rust SDK](https://crates.io/crates/mxc-sdk/1.2.0).
The usual Cargo build produces the complete executable. For regular use,
install it in a trusted location outside writable workspaces.

Run `vanora sandbox status --workspace <DIR>` to check the host. Vanora asks
MXC whether native ProcessContainer can enforce the requested policy with
denied paths and without changing host ACLs. Each command still gets a fresh
container and an SDK check of its actual request.

On first use, Vanora runs Windows PowerShell in temporary containers to verify
file access and network restrictions. New sessions and `/sandbox` reuse successful
checks for the same Windows user and machine. Windows build or patch changes,
architecture changes and updates to the sandbox, MXC or probe version trigger
new checks. Nested write grants under read-only directories need their own
check. Failed checks are never persisted.

Vanora stores the successful version markers under
`HKCU\Software\Classes\Local Settings\Software\Vanora\AgentSandbox\MXC`.
If Windows version information or the cache is unavailable, Vanora runs
the checks again. A required check that fails blocks sandboxed commands.

Vanora performs the same checks on unlisted builds, including Insider previews.
Keep Windows security updates current. The [Microsoft ProcessContainer support
matrix](https://github.com/microsoft/mxc/blob/v1.2.0/docs/backends/process-container/os-version-support.md)
lists the releases and updates Microsoft supports. A successful probe cannot
verify that every security update is installed.

**Diagnostic data.** On supported Windows builds with Microsoft telemetry
routing, MXC collects required diagnostic data about lifecycle events,
categorized failures and process exits, including random correlation IDs.
This collection operates outside the command's network restrictions and has
no per-request opt-out. See [MXC diagnostic data](https://github.com/microsoft/mxc/blob/v1.2.0/docs/telemetry.md)
and the [Microsoft Privacy Statement](https://privacy.microsoft.com/privacystatement).

**Upgrading or removing Vanora.** Close running sessions and stop any Vanora
server. Replace or remove `vanora.exe`.
This backend installs no persistent broker service, accounts or firewall
rules. If you previously provisioned a Windows sandbox service, follow that
release's uninstall instructions with its matching tools before deleting
them. Installing the current package leaves those older resources in place.

## Permissions

Session permissions combine two independent axes:

- `sandbox_mode`: `read-only`, `workspace-write`, or `danger-full-access`.
- `approval_policy`: `on-request`, `untrusted`, `never`, or `granular`.

| Policy | Behavior |
| --- | --- |
| `on-request` | Prompts for explicit `ask` rules and calls outside confinement (automatic review can evaluate out-of-confinement calls when enabled, but cannot approve one that is too long to be shown to it in full). |
| `untrusted` | Same as `on-request`, plus prompts for shell commands without a matching allow rule or session grant, even inside the sandbox. |
| `never` | Denies any call requiring approval. |
| `granular[:categories]` | Enables only listed approval routes: `sandbox-approval`, `rules`, `project-mcp`, `project-agents`. Bare `granular` disables all four. |

`danger-full-access` and separately approved `require_escalated` commands run
outside sandbox confinement and sandbox network policy. If the host explicitly
configures `denyRead` or `denyWrite` entries in `sandbox-policy.json` or
`linux-policy.json`, Vanora refuses unconfined commands, including with
`enabled: false`. Use a restricted session to run commands under those rules.
File tools still enforce their own protected paths. In `workspace-write`, `write`, `edit`,
and `apply_patch` accept relative or absolute paths inside the workspace; paths
outside the workspace follow the approval policy. A patch is judged on every
path it names, including both sides of a move, and rules written for `Write`
or `Edit` select the files a patch changes.

### Presets

`/permissions` presets set the sandbox mode, approval policy, automatic review,
and whether the session requests networking for sandboxed commands.

| Preset | Sandbox mode | Approval policy | Automatic review | Sandbox networking |
| --- | --- | --- | --- | --- |
| `ask-for-approval` | `workspace-write` | `on-request` | off | Inherit settings |
| `approve-for-me` | `workspace-write` | `on-request` | on | Inherit settings |
| `approve-for-me-with-network` | `workspace-write` | `on-request` | on | Request direct access |
| `full-access` | `danger-full-access` | `never` | off | Unconfined |
| `read-only` | `read-only` | `on-request` | off | Inherit settings |

Use `vanora --permissions approve-for-me-with-network` to select this preset
at startup. An explicit `network.mode` in `sandbox.json` takes precedence.
Direct access requires `"network": "unrestricted"` in the host policy. On
Linux, set it in `~/.config/vanora/sandbox/linux-policy.json` (or under
`$XDG_CONFIG_HOME`). See [Host policy](#host-policy).

### Default permissions

In the local TUI, open `/settings` → **Default permissions**, choose a preset,
and press Enter. The next local session uses it, including a tab opened with
`/new`. Choose **System default** to clear the preference. Use `/permissions`
to change only the current session. Resuming a session restores its recorded
permissions when present. An imported session, or a session file opened from
outside your session directories, starts with the permissions of a new session
instead. A saved plan cannot grant broader access on exit.
For example, if an older macOS plan recorded full access without a matching
session permission, Vanora keeps the current limits and warns you on the next
prompt. Use `/permissions` after leaving plan mode to review them.

You can also set `defaultPermissions` in your user `~/.vanora/settings.json`
(or the settings file under `--agent-dir` or `VANORA_AGENT_DIR`).

```json
{
  "defaultPermissions": "approve-for-me"
}
```

The local TUI ignores this key in project settings. Headless runs, servers,
and remote sessions keep their own permission policies. Choosing `full-access`
as the default disables sandbox confinement and approval prompts across local
TUI workspaces.

For a single launch, use `vanora --permissions read-only`. Both `--permissions`
and `--permission-mode` take precedence over the saved default. Explicit
`--sandbox-mode`, `--approval-policy`, and `--auto-review` flags override the
corresponding preset values. Combinations that match no preset display as
`custom`. Plan mode narrows `sandbox_mode` to `read-only`
without altering `approval_policy`. If you change permissions while planning,
the new settings apply when you exit, including through plan approval.

### Interactive approvals and rules

Approval prompts show the call, the policy reason, tool justification (when
supplied), and options. The TUI prints commands, text for a running shell, the
servers of an MCP file, and the input of tools without a view of their own in
full, with control characters spelled out. The options are:

- **Allow once**: approves a single call.
- **Allow this session**: matches the same tool, arguments, working directory,
  permission settings, and confinement.
- **Allow prefix**: offered for literal `bash` prefixes (scoped to working
  directory, permission settings, confinement, and escalation scope; compound
  commands and explicit `ask` rules prompt normally).

An explicit `ask` rule requires a fresh decision every time. For an ordinary
permission prompt with `kind.once_only: true`, use `allow_once` or `deny`.

Scroll long approval details in the TUI with `PageUp`/`PageDown`, and expand the
card of the call, such as the diff of a file change, with `Ctrl+O`. A key answers
a prompt only once the prompt is on screen and your typing has paused for a
second. Until then, what you type stays in your draft.

In parallel tool batches, already-authorized calls keep running while one
approval prompt is open; prompts are resolved sequentially so a new session or
prefix grant can cover later calls in the batch. A `bash` call that requests
[additional sandbox permissions](#additional-sandbox-permissions) always
requires separate approval.

Session grants expire when effective permissions change, plan mode toggles, the
workspace or executor is replaced, or a session is resumed. Background scripts
started under earlier permissions lose those grants and cannot apply pending
effects. Updating `/permissions` mid-turn applies to subsequent calls and
expires pending approvals from earlier settings.

For standing rules across sessions, add `allow` rules to
`~/.vanora/permissions.json`. `.vanora/permissions.json` in the workspace can
add `deny` and `ask` rules:

```json
{
  "allow": ["Bash(git status:*)", "Bash(cargo test:*)"]
}
```

`ask` and `deny` rules cover more spellings than `allow` rules do:

- A rule for files, such as `Read(secrets/**)`, covers a file however its path is
  written: with `..`, through a link, and in another letter case on Windows and
  macOS. `Read` rules also cover `lsp`, `lsp_diagnostics`, and `grep`, which
  leaves covered files out of a larger search and says how many.
- A rule for a command, such as `Bash(rm:*)`, also covers the command behind
  shell keywords, variable assignments, and common launchers such as `sudo`,
  `timeout`, and `xargs`.

Legacy `ProcessStart(...)` rules match `bash` prefixes; whole-tool `Process`
rules match `bash` and `write_stdin`. Standing prefix allows match literal
commands only (shell expansions, operators, and command launchers still follow
the normal policy). Explicit `ask`/`deny` rules, protected paths, and plan or
read-only restrictions take precedence. An explicit `ask` rule for project MCP
requires both `rules` and `project-mcp` under a `granular` policy.

In RPC `set_permissions`, pass a granular policy as:

```json
{"type":"set_permissions","approvalPolicy":{"granular":{"rules":true,"projectMcp":true}}}
```

Omitted categories default to disabled.

### Additional sandbox permissions

In a [trusted workspace](json-mode.md#workspace-trust), `bash` can request
access to directories outside the workspace or to specific network
destinations. For example, a build can read an installed SDK and write
its output to a separate directory.

```json
{
  "command": "./build.sh --sdk /opt/acme-sdk --output /srv/builds/project-a",
  "sandboxPermissions": "with_additional_permissions",
  "justification": "Read the installed SDK and write this project's build output.",
  "additionalPermissions": {
    "fileSystem": {
      "readRoots": ["/opt/acme-sdk"],
      "writeRoots": ["/srv/builds/project-a"]
    }
  }
}
```

The Host Owner can **Allow once** or **Deny** the request. Approval applies
to this command and its child processes until they exit or are stopped.
`write_stdin` keeps the same permissions. The command stays sandboxed and
the session defaults are unchanged. The tool result includes the approved
paths and destinations in `details.effectiveAdditionalPermissions`.

| `sandboxPermissions` value | Effect |
| --- | --- |
| `use_default` or omitted | Uses the session's normal access and any active turn or session resource grants |
| `with_additional_permissions` | Requests additional access for this command |
| `require_escalated` | Requests execution outside the sandbox under the escalation policy. Offered only when a user or the automatic reviewer can answer, so not in headless runs without automatic review |

When a command has a known resource requirement beyond its current access,
the agent should request approval before the first attempt. If a sandbox
restriction becomes apparent during execution, the agent can request the
required resource before retrying. A refusal by the owner, reviewer or host
policy ends attempts at that operation while it is in force. When the
session's permissions change, the agent is told with its next request that
refusals caused by the previous permissions no longer apply. Refusals by the
owner still hold.

For ordinary workspace commands, only `command` is required. Omit the
permission fields to use the session defaults. Both `require_escalated` and
`with_additional_permissions` require a nonempty `justification`.

For `bash`, only `with_additional_permissions` accepts additional resources.
Specify at least one in `additionalPermissions`. Omit `prefixRule` and
`desktopSessionId` or set them to `null`.
Use absolute paths to existing directories outside the workspace. A parent
directory can be granted. A read-only parent leaves a writable workspace
writable. For nested ordinary grants the most specific directory wins.
The same directory cannot have both access levels. Host denials, tool roots
and managed checkouts retain their protections. Wildcards,
`..`, home directories, credential stores and conflicting or protected roots
are rejected. The host resolves aliases and rechecks directory identities
before launch. Read-only sessions cannot request write roots.

An active sandbox, a trusted workspace and an interactive owner are required.
Plan mode, delegated Host tasks, multi-user privacy mode, `never` and granular
policies without `sandbox-approval` block these requests. If any resource is
unsupported or outside host policy, the entire request is rejected.

For a `bash` permission interaction, inspect `kind.input.sandboxPermissions`.
When it is `with_additional_permissions`, show the complete command,
`justification`, normalized `additionalPermissions` and `approvalScope`. The
scope contains `workspace`, `host` (execution OS), `backend`, `policyVersion`
and `mode`. Only the Host Owner may answer. Use the pending interaction's ID
in [RPC or WebSocket replies](server.md#websocket-protocol).

```json
{"type":"reply_interaction","id":"review-42","interactionId":42,"response":{"type":"permission","value":"allow_scoped_once"}}
```

Use `deny` to reject the request. Ordinary `allow_once`, `allow_session`, and
`allow_prefix` replies return `wrong_kind` and leave the request pending. A client unable to display
the whole scope should decline it. Discard a pending prompt when it resolves
or is cancelled.

#### Approving resources across commands

When several commands need the same access, the top-level agent can call
`request_permissions` without running a command. For example, to read a
shared library and write build output, the agent can request

```json
{
  "justification": "Read the shared library and save the build output.",
  "additionalPermissions": {
    "fileSystem": {"readRoots": ["/srv/library"], "writeRoots": ["/srv/builds"]}
  }
}
```

The Host Owner reviews each new directory or proxy destination separately.
Resources already approved for the session keep that approval. A parent
grant includes its children. Declining a separate request for a child does
not revoke an existing parent grant. For `kind.tool_name: "request_permissions"`, display the full
`justification`, `additionalPermissions` and `approvalScope`. Each prompt
accepts `allow_turn`, `allow_resources_session` or `deny`. The tool returns
the decisions grouped under `turn`, `session` and `denied`.

Turn grants last through the current user request, including subsequent model
calls. They expire when the request ends or a new user message takes over.
Session grants follow the [session approval lifetime](#interactive-approvals-and-rules).
Commands using expired access are stopped. Grants apply to default sandboxed
`bash` calls, including those in CodeMode. They do not authorize a command
that otherwise needs confirmation, change a one-command request, or transfer
to manual `!` commands, desktop launches, file tools or subagents.

## Settings

Vanora reads `~/.vanora/sandbox.json`. If it is missing, Vanora checks
`$VANORA_AGENT_DIR/sandbox.json` (default `~/.vanora/agent/sandbox.json`).
`USERPROFILE` supplies the home directory when `HOME` is unset. Check
`vanora sandbox status` for the selected path. Keep the settings and host
policy outside the workspace in regular files. On Unix they must have a
single hard link and no group or other write permission. Reopen the session
after changing settings or host policy.

| Field | Default | Meaning |
| --- | --- | --- |
| `enabled` | `true` | `false` explicitly selects unconfined local execution. Linux verifies the opt-out file and its parent directories. Combining this with an explicit `offline` or `proxy-only` request is invalid. |
| `mode` | `workspace-write` | Configured mode used for the host check. The session's permission axes select its execution mode. |
| `networkAccess` | `false` | Legacy flag used when `network` is omitted. `true` requests direct networking. |
| `network.mode` | unset | Explicit `offline`, `proxy-only` or `unrestricted` request. Overrides `networkAccess`. |
| `toolRoots` | `[]` | Extra trusted read-only tool directories. A leading `~/` expands to the home directory. Grant specific directories such as `~/.cargo/bin`. |

### Host policy

Place `sandbox-policy.json` beside the selected `sandbox.json`. This file
limits what the owner may authorize. For example, the following policy
permits requests under two existing directories and blocks one project
secret. Adapt the absolute paths to the execution host.

```json
{
  "readRoots": ["/opt/acme-sdk"],
  "writeRoots": ["/srv/builds"],
  "denyRead": ["/srv/project/secrets"],
  "denyWrite": ["/srv/project/release-config"]
}
```

- Omit `readRoots` or `writeRoots` to allow individual requests subject to
  the remaining checks. An empty list disables that class of request.
  Listing a directory in this file never grants it automatically.
- `denyRead` and `denyWrite` select exact absolute paths. Use the separate
  Linux policy for Linux-specific glob rules.
- `network` sets an upper bound. Offline is always permitted. Each other
  mode requires the matching host policy. Linux uses
  [its own policy](#linux-proxy-only-networking) for the initial limit and
  destination rules. The shared policy can further restrict it to offline.
- On macOS, `domains` lists exact destinations for `proxy-only`. Windows
  rejects proxy requests. On Linux, leave `domains` empty in this file.

### Networking

| Goal | `sandbox.json` | Host policy |
| --- | --- | --- |
| Force offline operation | `{"network":{"mode":"offline"}}` | Any permitted configuration |
| Start offline and allow requests for specific destinations | Omit `network` and `networkAccess` | `proxy-only` with permitted destinations on Linux or macOS |
| Use the managed proxy by default | `{"network":{"mode":"proxy-only"}}` | Matching proxy policy with destinations |
| Allow direct connections for ordinary sandboxed commands | `{"network":{"mode":"unrestricted"}}` | Explicit `"network":"unrestricted"` |

An explicit offline request blocks domain grants. Direct networking and the
managed proxy have separate permission checks. The agent cannot request
direct networking through `additionalPermissions`.

To request access to specific destinations, include `network` in
`additionalPermissions` alongside any `fileSystem` request.

```json
{"network":{"domains":["index.crates.io","static.crates.io:443"]}}
```

Use exact ASCII DNS names with an optional nonzero TCP port (default 443).
The request excludes IP literals and wildcards. Each host and port must pass
the host policy. Tools must honor the supplied HTTP proxy variables. Ignoring
them gives no direct route. The proxy accepts HTTP CONNECT and bodyless
HTTP GET or HEAD, checks the resolved addresses and checks redirected
destinations on each new request. A CONNECT tunnel authorizes the destination
socket. It cannot verify the TLS name, URL or content sent through it.

### Linux proxy-only networking

Request `proxy-only` in `~/.vanora/sandbox.json` (leaving `networkAccess` unset
or `false`):

```json
{"network":{"mode":"proxy-only"}}
```

Allow destinations in the Linux host policy at
`~/.config/vanora/sandbox/linux-policy.json` (honoring `$XDG_CONFIG_HOME`):

```json
{
  "network": "proxy-only",
  "proxyDomains": {
    "index.crates.io": "allow",
    "static.crates.io": "allow"
  }
}
```

Only the host policy grants egress (default deny; deny rules win over allow
rules). The proxy supports HTTP `CONNECT` and bodyless HTTP `GET`/`HEAD` via
proxy environment variables (tools that ignore proxy env vars are not routed).
See the
[Linux backend guide](../crates/vanora-sandbox/src/backend/linux/README.md#proxy-only-egress)
for rule syntax. `readRoots` and `writeRoots` in `linux-policy.json`
apply to every command. The same fields in `sandbox-policy.json` only limit
what the agent can request.

### macOS proxy-only networking

On macOS, put the following fields in `sandbox-policy.json` and choose the
matching request behavior in [Networking](#networking).

```json
{"network":"proxy-only","domains":["index.crates.io:443","static.crates.io:443"]}
```

The [Seatbelt backend](../crates/vanora-sandbox/src/backend/macos/README.md)
checks that a command can reach its authenticated proxy endpoint and cannot
reach another listening port. Domain requests require this probe to succeed.
System privacy controls can limit access further. Process cleanup uses a
separate process group and inherited sandbox identity. It lacks a PID
namespace and recovery after a host crash.

## Windows commands, tool roots, and Git

Sandboxed `bash` calls on Windows use Windows PowerShell 5.1, including
approved escalations from such sessions. Unconfined sessions prefer native
Git Bash and fall back to Windows PowerShell. The tool name stays `bash` in
the protocol.

Vanora discovers local directories from its Windows `PATH` at session startup.
A new executable in an existing shared directory is available on the next
command. Restart Vanora after changing the Windows environment so it receives
the new `PATH`. Use `vanora sandbox status --json` to see the effective
`toolRoots` and `platformReadRoots`.

- The default read-only platform directories are Windows, Program Files,
  Program Files (x86), ProgramData, the current user's local Programs folder
  and Scoop's apps folder. These directories supply SDKs, DLLs and package data.
- Vanora also looks for user installations including Cargo and rustup, Go,
  .NET tools, Scoop shims, npm and standalone Python. Windows Store activation
  aliases cannot start Python in MXC. If no native interpreter is on the path,
  Vanora looks for a local Python installation and a cached Codex Python runtime.
- The sandbox can read **all files** under shared directories. Keep private data
  outside tool directories. The default grants exclude drive roots, the entire
  user profile, temporary directories and known credential directories.
  The host policy's `readRoots` limits automatic grants. Set it to `[]` to
  disable automatic grants and use `toolRoots` for explicitly selected tools.
  Windows can still provide implicit system access through package ACLs.

When a bare command resolves to a PowerShell script with a matching `.cmd`
launcher in the same directory, Vanora uses the launcher. This also applies
to tools installed after startup. PowerShell invokes pip through Python.
Node preserves symlinks when resolving modules and entry points. pnpm
defaults to copying packages into a hoisted layout to avoid creating links
that would prevent later sandbox launches. Junctions and symbolic links in
writable directories can fail the workspace check. Hard links are allowed
when every link to the file is in a writable part of the sandbox.
With CMake available, common `tar -cf` and compressed archive creation commands
use its libarchive frontend. Network access still follows the session policy.

MXC denies network ingress and host loopback. Outbound access defaults to
offline. The [MXC host proxy configuration](https://github.com/microsoft/mxc/blob/v1.2.0/docs/backends/process-container/networking.md)
would require additional private-network ingress. Vanora therefore refuses
`proxy-only` and per-command domain grants on Windows.

For Git ownership checks inside the sandbox, Vanora injects a command-only
`safe.directory` entry (without editing your Git config) for:

- Repositories you own or already list in `~/.gitconfig` or
  `~/.config/git/config` (`include` directives are not followed).
- The repository root of a workspace trusted through Workspace Trust (trusting
  a subdirectory such as `C:\work\repo\src` does not cover `C:\work\repo`).
- Cloned worktrees created for subagents.

At a trusted repository root on a secondary drive, use `git` in PowerShell.
Vanora starts Git from the private temporary directory with that worktree
and Git directory selected. This avoids an inaccessible parent during
working-directory resolution. Invoking `git.exe` directly skips this
compatibility behavior. Git metadata remains read-only.
