# OS sandbox

Vanora runs the agent's shell commands, and the `!` commands you type, in a
host-level sandbox on Windows and Linux. The sandbox itself lives in the
separate Sandbox repository. Vanora checks it out as a Git submodule at
`crates/vanora-sandbox` and uses its `agent_sandbox::Sandbox` API to open
workspaces, run commands and probe readiness. On both Linux and Windows,
`vanora` is a single self-contained executable that dispatches the sandbox
entry points directly from `main()`—there are no separate helper executables
to build or ship alongside it.

| Platform | How commands are confined | Installation |
| --- | --- | --- |
| Windows | A separate, locked-down local account. A broker service owns its logons, file permissions, firewall filters, desktops and Job objects. `vanora` talks to the service in-process. | `vanora sandbox install` provisions the account and the service through one UAC prompt using `vanora.exe` itself. |
| Linux | Fresh unprivileged namespaces per command, built by `vanora`'s in-binary sandbox runner. | None. The kernel must allow unprivileged user namespaces. |
| macOS | The OS sandbox is temporarily disabled. Shell commands in full-access sessions run locally. | None. |
| Others | No OS sandbox backend. Restricted shell commands are refused. | |

New macOS sessions default to `full-access`. The `ask-for-approval` and
`approve-for-me` presets use `full-access` on a macOS host, including when a
session is resumed. Plan mode and explicit read-only sessions still support
read-only tools and block shell commands on macOS. `vanora sandbox status` and
`/sandbox status` report the disabled state. macOS ignores the OS sandbox
settings file during this period.

When the sandbox is enabled but cannot start, Vanora refuses restricted
shell commands rather than running them locally. `danger-full-access` and
explicitly disabling the sandbox (when no restricted network is requested)
are separate user choices, not startup fallbacks.
`vanora sandbox status` (or `/sandbox` in the TUI) uses the `agent-sandbox`
readiness probe for the configured default mode without
opening a workspace: opening one records the folder for good, and later
sessions in any folder below it would run in it. It reports how to fix known
startup failures. A session can use a different mode through its permission
preset or explicit overrides.

A session keeps its sandbox between commands. On Windows, the first command
in a sandbox builds a session for the sandbox account (a logon, a temporary
folder, file grants, firewall filters, a desktop and a runner process), which
takes a tenth of a second or more; later commands reuse it and start in a few
milliseconds. Vanora builds that session in the background when the session
starts, so the first command finds it ready. The first session in a folder
new to the sandbox also grants the sandbox account access to every file
below it, once; in a large tree, such as one with build output, that takes
minutes. A command that waits more than five seconds for its sandbox says so
in its output. Commands that run at the same
time each get a sandbox of their own. Only a command that ended normally
hands its sandbox on: one that was cancelled, timed out or failed releases
its session. Each command still gets a fresh process tree, and its
background processes end with it. Like unsandboxed commands, a command's
standard input is empty and closed, so a program that reads it ends instead
of waiting. The temporary folder (`TEMP`, `HOME`)
persists between commands of a session. Idle sandboxes are closed after ten
minutes and when the session ends. The Windows service lets one user hold at
most 32 sandbox sessions at a time, since each takes a logon, a runner and a
desktop from a limited system heap; a command beyond that fails with a
message that says so.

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
On Windows, a sandboxed command cannot connect anywhere itself, but name
lookups go through the DNS Client service and `\\host\share` paths through
the SMB redirector, which the sandbox's firewall filters do not cover; data
can leak through the names a command looks up.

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
- **Windows**: `target\release\vanora.exe` is a single self-contained
  executable that dispatches the sandbox broker, runner, and provisioner roles
  in-binary. Run `vanora sandbox install` once to provision the service from
  a trusted release directory. The folder you launch from is independent of
  service setup. The broker opens project workspaces on demand.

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

The same subcommands exist as `vanora sandbox <subcommand>` and, in the TUI,
`/sandbox <subcommand>`. In a remote tab, `/sandbox` and `/sandbox status`
show sandbox readiness on the connected Core host for that session's
workspace. Owner and paired-device access can read this report. Run
management operations on that host. Windows installation,
reinstallation, upgrade and removal use the host's UAC prompt.

Sandbox status describes the host installation and its configured defaults.
Use `/permissions` to see the sandbox mode and approval policy active in
the session.

| Subcommand | What it does |
| --- | --- |
| `status` (default) | Shows the settings, readiness and detected features. It shows the built-in runtime; on Windows it also shows service state and Git trust. The CLI exits with 1 while the sandbox is unavailable. |
| `install` | Windows: provisions the account and broker service (UAC) using `vanora.exe`, starts the service, then grants the tool roots. Use `--workspace PATH` to explicitly publish a project policy during installation. |
| `reinstall` | Windows: provisions the service again and keeps the published workspace policy by default. Use `--workspace PATH` to move that policy. |
| `upgrade` | Windows: updates the installed service from `vanora.exe`, keeping the account, DPAPI, policy, capability and recovery state. Run it after updating Vanora. |
| `uninstall` | Windows: revokes the tool-root grants, then removes the service and the account (UAC). `sandbox.json` is kept. |
| `sync` | Windows: grants the sandbox account read/execute on `toolRoots` and revokes roots removed since the last sync. No UAC: you own those folders. |
| `suggest` | Windows: lists `PATH` folders under your profile that hold tools sandboxed commands cannot reach. `suggest --add` (`/sandbox suggest add`) adds them all and syncs. |
| `trust` | Windows: lets sandboxed Git use the repository that contains the current folder (see [Git](#git-on-windows)). |

A session whose sandbox could not start retries before each prompt. It adopts
a repaired sandbox, but a blocked session does not automatically switch to
local execution on later retries: recover the sandbox or explicitly choose
`danger-full-access`. Replacing the executor ends the
session's approvals. A session that already runs sandboxed keeps working
when the service restarts, as `upgrade` makes it: its next command connects
again and opens the workspace.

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
| `toolRoots` | `[]` | Folders whose tools sandboxed commands may run. `~` expands to the home folder. On Linux the backend reads `toolRoots` from `$VANORA_AGENT_DIR/sandbox.json` (default `~/.vanora/agent/sandbox.json`). |
| `installRoot` | `C:\ProgramData\Vanora\Sandbox` | Windows: the machine-managed provisioning folder (`VANORA_SANDBOX_INSTALL_ROOT`). Never put it in a source checkout. |
| `pipeName` | `\\.\pipe\agent-sandbox-control` | Windows: the broker's control pipe (`VANORA_SANDBOX_PIPE`). Commands connect to it too. |
| `serviceName` | `WindowsAgentSandboxBroker` | Windows: the broker service (`VANORA_SANDBOX_SERVICE`). |
| `gitTrustedFolders` | `[]` | Windows: repositories sandboxed Git may use. `vanora sandbox trust` adds to it. |

Environment variables win over the matching field. `vanora sandbox suggest
--add` and `trust` edit `sandbox.json` as JSON and keep fields they do not
know.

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

## Windows service deployment

The current Windows backend connects to a provisioned service. `vanora.exe`
includes the broker, workload runner, and provisioner roles in-binary:
`install` and `upgrade` invoke `vanora.exe` elevated through one UAC prompt to
stage itself into `installRoot` as `sandbox-broker.exe` and
`sandbox-runner.exe`. The service uses those protected copies, so replacing
`vanora.exe` does not upgrade a running service. Use `vanora sandbox upgrade`
to keep account, policy and recovery state while updating the runtime.

By default, setup creates a workspace policy template. A project receives a
derived policy when the broker opens it for sandboxed commands. With an
explicit `--workspace`, setup publishes that project as a workspace.

`install`, `reinstall` and `upgrade` accept `--from EXE` in the CLI and TUI.
Use it to provision the service while working in a directory with its own
copy of `vanora.exe`. Select a known-good Windows release in a folder outside
sandbox workspaces that only you and administrators can modify.

```powershell
vanora sandbox install --from "C:\Program Files\Vanora\vanora.exe"
```

In the TUI, use `/sandbox install --from "C:\Program Files\Vanora\vanora.exe"`.
Vanora checks the source file and its folder before requesting UAC. The
provisioner checks the source and service paths again before writing them.
Only the explicit provisioning operation requests UAC. A standard-user
backend that works without a service is not yet available.

## The shell on Windows

Sandboxed commands run in the same shell as unsandboxed ones, the one the
`bash` tool's description names: Git Bash when Vanora finds it, Windows
PowerShell otherwise. The sandbox runs only the shells it registered when it
was provisioned: a Git for Windows installed for all users (under Program
Files) or found on `PATH`. The sandbox account cannot run one installed only
for your user under your profile. After installing Git for Windows on a
machine whose sandbox was provisioned without it, run `vanora sandbox
reinstall`; until then sandboxed commands fail with a message that says so.
`upgrade` keeps the registered shells.

## Tool roots on Windows

Sandboxed commands run as an account that cannot read your profile, so tools
installed under it (Scoop, `~\.cargo\bin`, pnpm, uv) fail inside the sandbox
even when they are on `PATH`. List their folders in `toolRoots`, or pick them
with `suggest`, then run `sync`:

```json
{
  "toolRoots": [
    "~\\scoop\\shims",
    "~\\scoop\\apps\\git",
    "~\\.cargo\\bin",
    "~\\.rustup"
  ]
}
```

The provisioner grants the sandbox account read/execute on exactly these
folders and records them in `~/.vanora/agent/sandbox-tool-roots.json`, so a
later sync revokes roots you removed and `uninstall` revokes them all. It
refuses a root that is not a local folder, one that overlaps the install root
or Vanora's agent folder, one that contains the profiles folder, and a whole
profile or `AppData` folder; `suggest` maps junctions such as Scoop's
`apps\<app>\current` to their stable parent. Grant tool folders only: `~\.cargo` as a whole holds
`credentials.toml`. When a tool root covers your rustup home (`RUSTUP_HOME`,
or `~\.rustup`), sandboxed commands get it as `RUSTUP_HOME`, so rustup proxies
find their toolchains.

The first grant on a large tree propagates to every file below it and can
take minutes.

When a sandboxed command fails because its shell cannot find a program that
your own `PATH` has in a folder under your profile that no tool root covers,
its output names the program and the folder and points to `suggest --add`.

## Display language on Windows

Windows tools in the sandbox (`cmd`, PowerShell, MSVC) answer in the display
language you chose in Windows, as they do outside it: each new session copies
your language preference into the sandbox account's profile. Before, they
answered in the system's language, so on a system whose language differs from
yours their messages came out in another language and code page.

## Visual Studio on Windows

MSVC's `link.exe` and `cl.exe` report usage to a telemetry helper,
`VCTIP.EXE`, that cannot work in the sandbox: each link then waits about a
third of a second, and each C or C++ compile about two thirds, for a helper
that fails. `install` and `upgrade` deny the sandbox account read access to
every `VCTIP.EXE` of the installed Visual Studio and Build Tools, so the tools
skip it and run as fast as outside the sandbox. Your own builds are not
affected. Run `vanora sandbox upgrade` after installing or updating Visual
Studio; `uninstall` removes the entries.

## Git on Windows

Because the sandbox account does not own your repositories, Git would refuse
them inside the sandbox with "detected dubious ownership". Sandboxed Git
trusts what your own Git trusts: a repository you own, or one your global
Git configuration lists in `safe.directory` (`~/.gitconfig` or
`~/.config/git/config`; includes are not followed). Sandboxed commands in
such a repository get its root as a Git `safe.directory` value, for those
commands only; your own Git configuration is not changed. The sandbox cannot
write `.git`, so the configuration and hooks sandboxed Git honors are yours,
and they run inside the sandbox.

For another repository, such as one created from an elevated prompt or by
another account, `vanora sandbox trust` (or `/sandbox trust`) records the
repository that contains the current folder in `gitTrustedFolders`.
Sandboxed commands in a trusted repository get its root and the repositories
below it as `safe.directory` values.

Subagents that work in a repository Vanora cloned for them get that clone as a
safe directory without asking.

## Service problems

`status` reads the service with `sc.exe query` and, while it runs, connects to
its control pipe to ask which optional features it supports, without opening
a session. A stopped service is reported with the command that starts it
(`sc.exe start WindowsAgentSandboxBroker` from an elevated prompt). The broker
stops itself with a Windows error code when its startup or a health check
fails and writes the cause to `<installRoot>\state\service-state.json`, which
only administrators can read.

`read-only` mode needs a service that reports the `read-only` feature;
otherwise `status` reports the sandbox as unavailable for that mode, rather
than running commands with a writable project, and suggests `upgrade`.
