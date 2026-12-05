# OS sandbox

Vanora runs the agent's shell commands, and the `!` commands you type, in a
host-level sandbox on Windows and Linux. The sandbox itself lives in the
separate Sandbox repository. Vanora checks it out as a Git submodule at
`crates/vanora-sandbox` and uses its `agent_sandbox::Sandbox` API to open
workspaces, run commands and probe readiness. Vanora ships the sandbox runtime
inside the executable on Linux and Windows.

| Platform | How commands are confined | Installation |
| --- | --- | --- |
| Windows | Per-user AppContainer profiles, package-scoped file permissions, and Windows Job objects. | None. Vanora starts the sandbox with ordinary user permissions. |
| Linux | Fresh unprivileged namespaces per command, built by `vanora`'s in-binary sandbox runner. | None. The kernel must allow unprivileged user namespaces. |
| macOS | The OS sandbox is temporarily disabled. Shell commands in full-access sessions run locally. | None. |
| Others | No OS sandbox backend. Restricted shell commands are refused. | |

New macOS sessions default to `read-only`. Workspace-write presets and saved
workspace-write settings use read-only confinement while the host has no OS
sandbox. These sessions support read-only tools and refuse shell commands.
Select `full-access` explicitly to run local shell commands. `vanora sandbox
status` and `/sandbox status` report the disabled state. macOS ignores the OS
sandbox settings file during this period.

When the sandbox is enabled but cannot start, Vanora refuses restricted
shell commands rather than running them locally. `danger-full-access` and
explicitly disabling the sandbox (when no restricted network is requested)
are separate user choices, not startup fallbacks.
`vanora sandbox status` (or `/sandbox status` in the TUI) uses the `agent-sandbox`
readiness probe for the configured default mode without
opening a workspace: opening one records the folder for good, and later
sessions in any folder below it would run in it. It reports how to fix known
startup failures. A session can use a different mode through its permission
preset or explicit overrides.

A session keeps its sandbox between commands, including a private temporary
folder on Windows. Windows grants the AppContainer access to the workspace
and configured tool roots for each command. Applying those permissions takes
longer for large trees. Concurrent commands use separate sessions. Commands
get a fresh process tree, and background processes end with it. A cancelled,
timed-out, or failed command releases its session. Idle sandboxes close after
ten minutes or when the session ends.

Only shell commands run in the sandbox. Language servers started by the
`lsp` tools run as you, so in a sandboxed session each one asks before it
starts (see [lsp.md](lsp.md)). Both the Linux and Windows OS sandboxes
write-protect `<workspace>/.vanora` alongside `.git` and `.env` by default
(blocking writes to existing files and, when absent, creating a read-only
guard so project MCP, LSP, plugin, and permission configuration cannot be
modified by sandboxed shell commands). Host-side `write` and `edit` tools
enforce the same boundary: `.git` and `.env` are hard-protected paths, and
writes to `<workspace>/.vanora` are write-protected by default and require
outside-sandbox approval under the session's approval policy (symlinks
resolving into `.vanora` without outside-sandbox authorization, as well as
writes to `.vanora` during delegated Host tasks, are refused).
The Windows AppContainer runs without network capabilities. Explicit
`proxy-only` and `unrestricted` network requests are unsupported in the
Windows sandbox.

## Building from source

A normal Cargo build of `vanora-cli` builds everything the OS sandbox needs on
both Linux and Windows, with no extra script or environment variable:

```sh
cargo build --release --locked -p vanora-cli
```

- **Linux**: `target/release/vanora` is a single self-contained executable that
  dispatches the sandbox runner in-binary before spawning any threads (omit
  `--release` for a debug build). When installed outside writable workspaces,
  `vanora` executes itself directly with no copy. If launched directly from
  inside a writable checkout (such as `./target/release/vanora` inside the
  Vanora repository), Vanora stages a verified copy in the sandbox state
  directory (`$XDG_STATE_HOME/vanora/sandbox/runtime/<sha256>/linux-sandbox-runner`,
  default `~/.local/state/vanora/sandbox`) so sandboxed commands cannot
  overwrite the runner. That state directory must be outside the workspace and
  any other policy bind roots. `vanora sandbox status` checks readiness without
  staging or creating a sandbox session.
- **Windows**: Run `target\release\vanora.exe` from a project folder. Vanora
  creates the AppContainer on demand under the current user.

## Permissions

A session has two independent axes:

- `sandbox_mode`: `read-only`, `workspace-write`, or `danger-full-access`.
- `approval_policy`: `on-request`, `untrusted`, `never`, or `granular`.

With `on-request`, explicit ask rules and calls outside confinement require
approval. Automatic review can assess calls outside confinement when enabled.
`untrusted` also asks before shell commands without a matching trusted rule
or grant. `never` denies calls that need approval. Explicitly choosing
`danger-full-access` bypasses sandbox confinement, including the sandbox
network settings. A separately authorized `require_escalated` command from a
working sandbox also runs outside its network policy. Ordinary approvals do
not turn a blocked executor into a local one. Protected paths and explicit
permission rules still apply.

In `workspace-write` mode, `write` and `edit` can use either a relative path
or an absolute path within the workspace. Both forms match the same workspace
path rules. `.git` and `.env` are protected paths, and `<workspace>/.vanora` is
write-protected by default in both the Linux and Windows OS sandboxes and in
host-side `write`/`edit` tools; paths outside the workspace and explicit writes
to `.vanora` follow the session's approval policy.

When approval is needed, the Core sends its policy reason to the frontend.
The approval panel also shows the justification requested by the tool when
one is supplied. **Allow once** approves one call. **Allow this session**
applies to the same tool and execution arguments in the same working directory,
permission settings, and confinement. **Allow prefix** appears when `bash`
proposes a matching literal command prefix. It can cover
different literal arguments for that tool in the same working directory,
permission settings, confinement, and escalation scope. The frontend shows
the words to be approved. Compound commands and explicit ask rules keep
their usual approval behavior.

The TUI wraps the command, reason, justification, and proposed prefix. When
the approval panel exceeds the space above the editor, Page Up and Page Down
scroll the full details in the conversation while the approval keys stay at
the bottom.

An approval holds the tool call that requested it. Other calls in the same
parallel batch can run while the prompt is open if they are already authorized.
Approvals are handled one at a time so a new session or prefix grant can cover
later calls in the batch. The model receives results in call order and starts
its next response once the batch finishes.

Session approvals expire when effective permissions change, plan mode is
entered or left, or the workspace or command executor is replaced. Reapplying
the same permissions keeps approvals. Resuming a saved session starts with a
fresh approval lifetime. Background scripts started under previous
permissions cannot reuse their approvals or apply pending script effects.

For a command prefix that should carry across sessions, add a standing
`allow` rule to `~/.vanora/permissions.json`. The working-directory
overlay at `.vanora/permissions.json` can add `deny` and `ask` rules.
For example, the following user rules cover two command prefixes.

```json
{
  "allow": ["Bash(git status:*)", "Bash(cargo test:*)"]
}
```

Existing `ProcessStart(...)` rules match the same command prefix on `bash`.
Existing whole-tool `Process` rules apply to `bash` and `write_stdin`.

Standing prefix allows cover literal commands. Shell expansions, shell
operators, and command launchers still follow the ordinary permission
policy. Protected paths, hard sandbox limits, and explicit `ask` or
`deny` rules take precedence. Approval buttons only affect the current call
or session.

A granular policy lists the approval routes the session may use. For example,
`--approval-policy granular:rules,project-mcp` enables prompts for explicit
ask rules and project MCP configuration. The available categories are
`sandbox-approval`, `rules`, `project-mcp`, and `project-agents`. Bare
`granular` disables all four. Changing the approval policy leaves the
sandbox mode independent.

An explicit ask rule takes precedence over an ordinary sandbox approval.
Protected paths, deny rules, and plan or read-only restrictions still apply.
Project trust that requires a prompt remains a human decision. An explicit
ask rule for project MCP needs both `rules` and `project-mcp`. Regular MCP
tool calls continue to use the existing tool permission rules.

RPC clients can send a granular `approvalPolicy` in `set_permissions`:

```json
{"type":"set_permissions","approvalPolicy":{"granular":{"rules":true,"projectMcp":true}}}
```

Omitted categories are disabled. The TUI's `/permissions` picker shows the
approval routes in force for the active Core session. You can open the picker
while a turn is running. New tool calls use the updated preset, and pending
approvals from the previous settings expire.

The `/permissions` presets expand into both axes and the automatic-review flag:

| Preset | Sandbox mode | Approval policy | Automatic review |
| --- | --- | --- | --- |
| `ask-for-approval` | `workspace-write` | `on-request` | off |
| `approve-for-me` | `workspace-write` | `on-request` | on |
| `full-access` | `danger-full-access` | `never` | off |
| `read-only` | `read-only` | `on-request` | off |

`--sandbox-mode`, `--approval-policy`, and `--auto-review` override the preset,
and explicit values win over `--permission-preset` and `--permission-mode`.
On macOS, custom `workspace-write` configurations use `danger-full-access`
with their configured approval policy. This includes writable relay workers.
Axes that match no preset are labelled `custom`. Plan mode narrows only the
sandbox mode to `read-only` and restores the saved mode when it ends; the
approval policy is unchanged. Explicit ask rules can restrict an otherwise
allowed operation. Plan mode and read-only restrictions still deny mutations,
and a `never` policy denies a call if a rule requires approval.
With `--approval-policy untrusted`, shell commands need approval even inside
the sandbox. A matching user allow rule or an existing session grant can
approve the command. Deny rules and the plan-mode sandbox still apply.

## Commands

Use `vanora sandbox status` or `/sandbox status` to check the host runtime and
readiness for a workspace. In a remote tab this report is for the connected
Core host. Use `/permissions` for the active session's sandbox mode and
approval policy. The CLI status command exits with 1 when the sandbox is
unavailable.

A session whose sandbox could not start retries before each prompt and adopts
a working sandbox when one becomes available.

## Settings

Settings live in `~/.vanora/sandbox.json` (or the legacy
`$VANORA_AGENT_DIR/sandbox.json`, default `~/.vanora/agent/sandbox.json`, when
only that one exists). `HOME` is the home folder, or `USERPROFILE` when `HOME`
is unset.

| Field | Default | Meaning |
| --- | --- | --- |
| `enabled` | `true` | `false` uses the local executor. On Linux only a trusted settings file outside the workspace can opt out. Combining it with `offline` or `proxy-only` in `network.mode` is a configuration error. |
| `mode` | `workspace-write` | `workspace-write`, `read-only` or `danger-full-access`. The session's sandbox mode chooses the mode in effect; a permission preset expands into it. |
| `networkAccess` | `false` | Legacy network request, used only when `network` is omitted. `true` requests unrestricted networking, subject to the backend policy. |
| `network.mode` | unset | Overrides `networkAccess`. Requests `offline`, `proxy-only` (Linux only), or `unrestricted`. If present, `network` must be an object with a valid `mode`, not `null`. |
| `runnerPath` | | Linux test harnesses only: an explicit trusted runner path (`VANORA_SANDBOX_RUNNER`). The `vanora` binary uses its built-in runner. |
| `toolRoots` | `[]` | Folders to make available to sandboxed commands. `~` expands to the home folder. Windows grants the AppContainer read/execute access for each command. |

The Linux runner override can be set through `VANORA_SANDBOX_RUNNER`.

### Linux proxy-only networking

Request the mode in `~/.vanora/sandbox.json`:

```json
{"network":{"mode":"proxy-only"}}
```

Leave the legacy `networkAccess` unset or `false` so an older client stays
offline. Separately, grant destinations in the Linux host policy, normally
`~/.config/vanora/sandbox/linux-policy.json` (`$XDG_CONFIG_HOME` is honoured):

```json
{
  "network": "proxy-only",
  "proxyDomains": {
    "index.crates.io": "allow",
    "static.crates.io": "allow"
  }
}
```

Only the host policy controls destinations. No allow rule means no egress;
a matching deny takes priority. The proxy supports HTTP CONNECT and
bodyless HTTP GET/HEAD. It supplies proxy environment variables to the
command but does not provide transparent routing for tools that ignore them.
See the [Linux backend guide](../crates/vanora-sandbox/backends/linux/README.md#proxy-only-egress)
for rule syntax and local address handling. Use a runner built with the same
version as Vanora; a mismatched or unavailable runner does not enable direct
networking.

Status shows the configured request, not proof that a host policy grants it.
The mode applies to sandboxed shell commands, not to Web search, Web fetch,
MCP, or model requests. Explicit `danger-full-access` and separately
authorized out-of-sandbox commands are outside the sandbox network policy.

## Windows commands and tool roots

Vanora uses Git Bash when available and Windows PowerShell otherwise. The
AppContainer runs under the current user with its own package identity. It
gets access to the project, a private temporary directory, and explicitly
configured tool roots. Windows can also make system resources available to
AppContainers through its platform permissions.

Add user-installed tools to `toolRoots` when they are inaccessible inside the
sandbox. Grant the tool directory itself, such as `~\.cargo\bin`, to keep
other profile files private.

## Git on Windows

Git checks repository ownership before reading its configuration. Vanora
passes a `safe.directory` entry for a repository you own or one your global
Git configuration lists in `safe.directory` (`~/.gitconfig` or
`~/.config/git/config`; includes are not followed). Sandboxed commands in
such a repository get its root as a Git `safe.directory` value, for those
commands only; your own Git configuration is not changed. The sandbox cannot
write `.git`, so the configuration and hooks sandboxed Git honors are yours,
and they run inside the sandbox.

When you trust a workspace through Workspace Trust, the sandbox also passes
a `safe.directory` entry for that workspace’s repository root. For example,
trusting `C:\work\repo` authorizes that repository. Trusting only
`C:\work\repo\src` leaves the enclosing repository subject to Git’s
ownership checks and your global Git configuration.

Subagents that work in a repository Vanora cloned for them get that clone as a
safe directory without asking.
