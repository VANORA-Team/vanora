# OS sandbox

Vanora runs agent `bash` calls and manual `!` commands inside a host-level OS
sandbox on Linux and Windows, backed by the pinned `crates/vanora-sandbox`
submodule (`agent_sandbox::Sandbox`) and embedded in the `vanora` executable.

| Platform | Confinement | Setup |
| --- | --- | --- |
| Windows | Per-user AppContainer profiles, write-restricted tokens, package-scoped file permissions, and Windows Job objects. | None. Starts with ordinary user permissions. |
| Linux | Fresh unprivileged namespaces per command via `vanora`'s in-binary runner. | Kernel must allow unprivileged user namespaces. |
| macOS | No command sandbox. New sessions default to `full-access`. | None. |
| [Android (Termux)](termux.md) | Commands run as the Termux app. New sessions default to `full-access`. | None. |
| Others | No command sandbox. New sessions default to `full-access`. | |

On platforms without a command sandbox, the system default is `full-access`
and `sandbox.json` is ignored. Shell commands run with the current user's
permissions. Select `read-only` to refuse shell commands. Explicit
`workspace-write` settings also resolve to `read-only` and preserve the
approval policy. A failed sandbox startup on Linux or Windows never grants
full access.

When the sandbox is enabled but cannot start, restricted shell commands are
refused. Check readiness with `vanora sandbox status` (or `/sandbox status` in
the TUI), which runs the readiness probe without registering or opening a
workspace. The CLI exits with status `1` when the sandbox is unavailable. A
session whose sandbox failed to start retries before each prompt.

On Linux, failed `unshare` calls report the process, the requested namespaces,
and the OS error. The readiness check runs in a child of Vanora, and each
command sets up its namespaces in the runner. AppArmor and container policies
must allow the corresponding requests in both contexts. `ENOSPC` points to a
namespace quota or nesting limit.

A session reuses its sandbox across commands (including a private temp folder
on Windows; large directory trees take longer to grant AppContainer access).
Concurrent commands use separate sandbox sessions. Each command gets a fresh
process tree whose background processes terminate with it. Cancelled,
timed-out, or failed commands release their sandbox session, and idle sandboxes
close after 10 minutes or when the session ends.

The model's `bash` tool rejects explicit delay commands such as `sleep` and
standalone `wait`. For a running command, use `write_stdin` to inspect available
output or send input. Sessions with completion delivery enabled receive the
exit status and retained output automatically.

Only shell commands run inside the OS sandbox; language servers run as the host
user and request approval before starting in sandboxed sessions (see
[lsp.md](lsp.md)). Windows AppContainers have no network capabilities, so
`proxy-only` and `unrestricted` network modes are unsupported on Windows.

### Protected paths

In both the Linux and Windows OS sandboxes and in host-side `write`/`edit`
tools:

- `.git` and `.env` are hard-protected against writes.
- `<workspace>/.vanora` is write-protected by default (including a read-only
  guard when absent) so sandboxed commands cannot alter project configuration.
  Explicit `write`/`edit` calls to `.vanora` require outside-sandbox approval;
  symlinks resolving into `.vanora` without approval and writes during
  delegated Host tasks are refused.

On Windows, Vanora checks the suspended process's write and append permissions
before running the command. It refuses to start the command if those permissions
are present on a protected entry or on the root of a read-only workspace, or
if it cannot verify them.

## Building from source

Building the `vanora` package includes the OS sandbox runtime on Linux and Windows:

```sh
cargo build --release --locked -p vanora
```

- **Linux:** `target/release/vanora` dispatches the sandbox runner in-binary
  before spawning threads. Installed outside writable workspaces, it executes
  itself directly. Launched from inside a writable checkout (such as
  `./target/release/vanora`), it stages a verified copy under
  `$XDG_STATE_HOME/vanora/sandbox/runtime/<sha256>/linux-sandbox-runner`
  (default `~/.local/state/vanora/sandbox`), which must lie outside the
  workspace and policy bind roots.
- **Windows:** run `target\release\vanora.exe` from a project folder; the
  AppContainer is created on demand under the current user.

## Permissions

Session permissions combine two independent axes:

- `sandbox_mode`: `read-only`, `workspace-write`, or `danger-full-access`.
- `approval_policy`: `on-request`, `untrusted`, `never`, or `granular`.

| Policy | Behavior |
| --- | --- |
| `on-request` | Prompts for explicit `ask` rules and calls outside confinement (automatic review can evaluate out-of-confinement calls when enabled). |
| `untrusted` | Same as `on-request`, plus prompts for shell commands without a matching allow rule or session grant, even inside the sandbox. |
| `never` | Denies any call requiring approval. |
| `granular[:categories]` | Enables only listed approval routes: `sandbox-approval`, `rules`, `project-mcp`, `project-agents`. Bare `granular` disables all four. |

`danger-full-access` and separately approved `require_escalated` commands run
outside sandbox confinement and sandbox network policy. Protected paths and
explicit permission rules still apply. In `workspace-write`, `write` and `edit`
accept relative or absolute paths inside the workspace; paths outside the
workspace follow the approval policy.

### Presets

`/permissions` presets expand into both axes plus automatic review:

| Preset | Sandbox mode | Approval policy | Automatic review |
| --- | --- | --- | --- |
| `ask-for-approval` | `workspace-write` | `on-request` | off |
| `approve-for-me` | `workspace-write` | `on-request` | on |
| `full-access` | `danger-full-access` | `never` | off |
| `read-only` | `read-only` | `on-request` | off |

### Default permissions

In the local TUI, open `/settings` → **Default permissions**, choose a preset,
and press Enter. The next local session uses it, including a tab opened with
`/new`. Choose **System default** to clear the preference. Use `/permissions`
to change only the current session. Resuming a session restores its recorded
permissions when present.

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
without altering `approval_policy`, restoring the saved mode on exit.

### Interactive approvals and rules

Approval prompts show the policy reason, tool justification (when supplied),
and options:

- **Allow once**: approves a single call.
- **Allow this session**: matches the same tool, arguments, working directory,
  permission settings, and confinement.
- **Allow prefix**: offered for literal `bash` prefixes (scoped to working
  directory, permission settings, confinement, and escalation scope; compound
  commands and explicit `ask` rules prompt normally).

Scroll long approval details in the TUI with `PageUp`/`PageDown`. In parallel
tool batches, already-authorized calls keep running while one approval prompt
is open; prompts are resolved sequentially so a new session or prefix grant can
cover later calls in the batch.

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

## Settings

Settings live in `~/.vanora/sandbox.json` (falling back to
`$VANORA_AGENT_DIR/sandbox.json`, default `~/.vanora/agent/sandbox.json`, when
only that file exists; `USERPROFILE` is used when `HOME` is unset).

| Field | Default | Meaning |
| --- | --- | --- |
| `enabled` | `true` | `false` selects the local executor. On Linux only a trusted file outside the workspace may opt out. Cannot be combined with `network.mode` `offline` or `proxy-only`. |
| `mode` | `workspace-write` | Default sandbox mode (`workspace-write`, `read-only`, or `danger-full-access`). |
| `networkAccess` | `false` | Legacy flag used only when `network` is omitted; `true` requests unrestricted networking subject to backend policy. |
| `network.mode` | unset | Overrides `networkAccess`. Must be `offline`, `proxy-only` (Linux only), or `unrestricted` inside a non-null `network` object. |
| `runnerPath` | unset | Linux test override for the sandbox runner path (or set `VANORA_SANDBOX_RUNNER`). |
| `toolRoots` | `[]` | Extra directories exposed to sandboxed commands (`~` expands to home). On Windows, granted read/execute access per command. |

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
[Linux backend guide](../crates/vanora-sandbox/backends/linux/README.md#proxy-only-egress)
for rule syntax. The runner version must match Vanora. This policy applies only
to sandboxed shell commands, not `web_search`, `web_fetch`, MCP, or model
requests.

## Windows commands, tool roots, and Git

Windows AppContainer sessions use Windows PowerShell 5.1 for shell commands,
including approved escalations. Inside the AppContainer, PowerShell runs in a
multithreaded apartment (MTA) by default. COM components that require a
single-threaded apartment may be incompatible. Approved escalations run
outside the AppContainer with PowerShell's usual threading model.

Unconfined sessions prefer Git Bash and fall back to Windows PowerShell.
Add specific user tool directories (such as
`~\.cargo\bin`) to `toolRoots` when commands need binaries outside the workspace.

For Git ownership checks inside the AppContainer, Vanora injects a command-only
`safe.directory` entry (without editing your Git config) for:

- Repositories you own or already list in `~/.gitconfig` or
  `~/.config/git/config` (`include` directives are not followed).
- The repository root of a workspace trusted through Workspace Trust (trusting
  a subdirectory such as `C:\work\repo\src` does not cover `C:\work\repo`).
- Cloned worktrees created for subagents.
