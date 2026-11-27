# OS sandbox

Vanora runs the agent's shell commands, and the `!` commands you type, in a
host-level sandbox on Windows and Linux. The sandbox itself lives in the
separate Sandbox repository. Vanora checks it out as a Git submodule at
`crates/vanora-sandbox` and uses its `agent_sandbox::Sandbox` API to open
workspaces, run commands and probe readiness. The library selects the backend
and its default runtime paths.

| Platform | How commands are confined | Installation |
| --- | --- | --- |
| Windows | A separate, locked-down local account. A broker service owns its logons, file permissions, firewall filters, desktops and Job objects. `vanora` talks to the service in-process. | `vanora sandbox install` provisions the account and the service through one UAC prompt. |
| Linux | Fresh unprivileged namespaces per command, built by `linux-sandbox-runner`, which ships next to `vanora`. | None. |
| Others | No sandbox: commands run with your permissions. | |

When the sandbox cannot start, Vanora runs commands with the local executor
instead, under the session's approval rules. `vanora sandbox status` (or
`/sandbox` in the TUI) uses the `agent-sandbox` readiness probe for the
configured default mode without opening a workspace. It reports how to fix
known startup failures. A session can use a different mode through its
permission preset or explicit overrides.

## Building from source

CI packages the native sandbox programs from the pinned Sandbox workspace
alongside Vanora. When building Vanora locally, build the sandbox programs
for your host from the repository root so Cargo places them next to Vanora.

On Linux:

```sh
cargo build --release --locked --manifest-path crates/vanora-sandbox/Cargo.toml --target-dir target --package linux-agent-sandbox --bin linux-sandbox-runner
```

On Windows:

```powershell
cargo build --release --locked --manifest-path crates/vanora-sandbox/Cargo.toml --target-dir target --package windows-agent-sandbox --bin sandbox-broker --bin sandbox-runner --bin sandbox-provisioner
target\release\vanora.exe sandbox install
```

## Permissions

A session has two independent axes:

- `sandbox_mode`: `read-only`, `workspace-write`, or `danger-full-access`.
- `approval_policy`: `on-request`, `untrusted`, `never`, or `granular`.

With `on-request`, explicit ask rules and calls outside confinement require
approval. Automatic review can assess calls outside confinement when enabled.
`untrusted` also asks before shell commands without a matching trusted rule
or grant. `never` denies calls that need approval. `danger-full-access`
disables sandbox confinement. Protected paths and explicit permission rules
still apply.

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
management operations in the workspace on that host. Windows installation,
reinstallation, upgrade and removal use the host's UAC prompt.

Sandbox status describes the host installation and its configured defaults.
Use `/permissions` to see the sandbox mode and approval policy active in
the session.

| Subcommand | What it does |
| --- | --- |
| `status` (default) | Shows the settings, readiness and detected features. On Windows it also shows the sandbox programs, the service, tool roots and Git trust. The CLI exits with 1 while the sandbox is unavailable. |
| `install` | Windows: provisions the account and broker service (UAC) for the current folder with the programs next to `vanora.exe`, starts the service, then grants the tool roots. |
| `reinstall` | Windows: provisions everything again from scratch. |
| `upgrade` | Windows: moves the installed service to the programs next to `vanora.exe`, keeping the account, DPAPI, policy, capability and recovery state. Run it after updating Vanora. |
| `uninstall` | Windows: revokes the tool-root grants, then removes the service and the account (UAC). `sandbox.json` is kept. |
| `sync` | Windows: grants the sandbox account read/execute on `toolRoots` and revokes roots removed since the last sync. No UAC: you own those folders. |
| `suggest` | Windows: lists `PATH` folders under your profile that hold tools sandboxed commands cannot reach. `suggest --add` (`/sandbox suggest add`) adds them all and syncs. |
| `trust` | Windows: lets sandboxed Git use the repository that contains the current folder (see [Git](#git-on-windows)). |

A session builds its command executor when it starts, so open a new tab
(`/new`) after `install` for its commands to run in the sandbox.

## Settings

Settings live in `~/.vanora/sandbox.json` (or the legacy
`$VANORA_AGENT_DIR/sandbox.json`, default `~/.vanora/agent/sandbox.json`, when
only that one exists). `HOME` is the home folder, or `USERPROFILE` when `HOME`
is unset.

| Field | Default | Meaning |
| --- | --- | --- |
| `enabled` | `true` | `false` runs commands with the local executor. |
| `mode` | `workspace-write` | `workspace-write`, `read-only` or `danger-full-access`. The session's sandbox mode chooses the mode in effect; a permission preset expands into it. |
| `networkAccess` | `false` | Request network access for sandboxed commands. The backend policy can require offline execution. |
| `runnerPath` | | Linux: the `linux-sandbox-runner` to use (`VANORA_SANDBOX_RUNNER`). |
| `toolRoots` | `[]` | Folders whose tools sandboxed commands may run. `~` expands to the home folder. |
| `installRoot` | `C:\ProgramData\Vanora\Sandbox` | Windows: the machine-managed provisioning folder (`VANORA_SANDBOX_INSTALL_ROOT`). Never put it in a source checkout. |
| `pipeName` | `\\.\pipe\agent-sandbox-control` | Windows: the broker's control pipe (`VANORA_SANDBOX_PIPE`). Commands connect to it too. |
| `serviceName` | `WindowsAgentSandboxBroker` | Windows: the broker service (`VANORA_SANDBOX_SERVICE`). |
| `gitTrustedFolders` | `[]` | Windows: repositories sandboxed Git may use. `vanora sandbox trust` adds to it. |

Environment variables win over the matching field. `vanora sandbox suggest
--add` and `trust` edit `sandbox.json` as JSON and keep fields they do not
know.

## The Windows programs

`vanora` is the sandbox's client: it opens workspaces, runs commands and asks
the service what it supports in its own process, through `agent-sandbox`.
The service runs three programs of its own, which ship next to `vanora.exe`
and are built from the same vendored crate, so their protocols always match
the client:

| Program | Role |
| --- | --- |
| `sandbox-broker.exe` | The broker service. |
| `sandbox-runner.exe` | Started by the broker as the sandbox account for each workload. |
| `sandbox-provisioner.exe` | Installs, upgrades and removes the account and the service (elevated); grants and suggests tool roots (as you). |

`install` and `upgrade` hand the broker and runner to the provisioner, which
stages its own copies under `installRoot`; the service keeps running those
copies when Vanora is updated, until the next `upgrade`. Nothing is
downloaded. `VANORA_SANDBOX_BIN_DIR` names another folder that holds the three
programs, for example a development build of them.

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

## Git on Windows

Because the sandbox account does not own your repositories, Git inside the
sandbox refuses them with "detected dubious ownership". `vanora sandbox trust`
(or `/sandbox trust`) records the repository that contains the current folder
in `gitTrustedFolders`. Sandboxed commands in a trusted repository get its
root and the repositories below it as Git `safe.directory` values, for those
commands only; your own Git configuration is not changed. Trusting a
repository lets sandboxed Git run its hooks and configuration inside the
sandbox.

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
