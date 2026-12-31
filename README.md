<p align="center">
  <img src="assets/hero.svg" alt="vanora" />
</p>

<p align="center">
  <strong>A native Rust coding agent — fast, sandboxed, and built to stay in flow across every device.</strong>
</p>

<p align="center">
  Language: <strong>English</strong> | <a href="README.zh-CN.md">简体中文</a>
</p>

<p align="center">
  <img src="https://img.shields.io/badge/Rust-Edition%202024-DEA584?style=flat&colorA=222222&logo=rust&logoColor=white" alt="Rust Edition 2024" />
  <img src="https://img.shields.io/badge/platforms-Linux%20%C2%B7%20macOS%20%C2%B7%20Windows%20%C2%B7%20Termux-3B82F6?style=flat&colorA=222222" alt="Linux, macOS, Windows, Termux" />
  <img src="https://img.shields.io/badge/sandbox-Bubblewrap%20%7C%20Seatbelt%20%7C%20MXC-2DD4BF?style=flat&colorA=222222" alt="OS Sandbox" />
  <img src="https://img.shields.io/badge/codemode-rquickjs-A855F7?style=flat&colorA=222222" alt="Embedded QuickJS CodeMode" />
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-GPL--3.0--or--later-58A6FF?style=flat&colorA=222222" alt="GPL-3.0-or-later License" /></a>
</p>

One single-binary Rust agent that powers your terminal, your editor, your server, your phone, and your team chat — all connected to the same live work.

- **Single binary, zero runtime tax.** Pure Rust with instant startup — no Node, Python, or Electron runtime to install or maintain.
- **Stay in flow while it works.** Steer mid-reply, ask quick side questions without cluttering history, and leave long goals running in the background.
- **Pick up from anywhere.** Start in your terminal, review in Zed, and approve or steer from your phone or chat app without losing your place.
- **Safe by default.** Commands run inside a native OS sandbox, and saved credentials are automatically protected by your system keychain.

**45+** providers · **11** streaming APIs · **OS sandbox &amp; keychain** · **CodeMode** · **Browser &amp; Computer Use** · **Remote P2P &amp; IM** · **Wasm plugins**.

## Build & Run

Build with a current stable Rust. Rustup follows the stable channel selected in `rust-toolchain.toml`.
The three submodules are public. For an existing checkout, initialize them with
`git submodule update --init --recursive`.

```sh
git clone --recurse-submodules https://github.com/VANORA-Team/vanora.git
cd vanora
cargo build --release --locked -p vanora --bin vanora
```

Use `cargo build --locked -p vanora --no-default-features` for the headless CLI and server, or `cargo build --locked -p vanora-core` for the core library alone.

Linux requires the system `bubblewrap` package. The `vanora` executable uses Seatbelt on macOS. On Windows it includes Microsoft MXC and [checks isolation capabilities at runtime](docs/sandbox.md#windows-installation). See [Building from source](docs/sandbox.md#building-from-source).

For Android, see the [Termux builds for ARM64, x86-64 and both architectures in one package](docs/termux.md).

Check for or install prebuilt releases with `vanora update --check` / `vanora update` (or `/update` in the TUI); disable background startup checks with `"checkForUpdates": false` in `~/.vanora/settings.json` or `VANORA_NO_UPDATE_CHECK=1`.

Run `vanora` in any project directory — it automatically starts or connects to your shared local Core (`--no-daemon` runs an isolated Core instead). Then use `/login`, `/model`, and `/thinking`.
Use `/exit` or `/quit` to close the TUI.
Buffered runtime diagnostics are printed to stderr after the TUI restores the terminal.

```sh
vanora                                      # Interactive TUI
git diff | vanora -p "Review edge cases"    # One-shot print mode
vanora --mode json "Summarize this repo"    # JSONL stream (--mode rpc for bidirectional RPC)
vanora --mode acp                         # ACP over stdio for Zed and other editors
vanora --mode mcp                         # MCP server over stdio for external agents
vanora serve --listen 127.0.0.1:7717 --im   # Multi-session server + IM bridge
```

## Built in Rust, _batteries included_.

### 01 · Keep working while the agent works

Never sit idle waiting for a reply to finish. Press **Enter** or use `/steer` to redirect the task mid-flight, or queue what comes next with `/follow-up` (**Alt+Enter**; **Ctrl+Q** on Windows and WSL).

You can `/fork` into a fresh tab, queue `/model` and `/thinking` switches for the next pass, or roll back both conversation and files with `/checkpoint` and `/tree`. Need a quick answer without cluttering the thread? `/btw` pops a side card that stays out of your history.

![Answering a quick side question with /btw while the agent keeps working in the background, without interrupting the main task.](assets/screenshots/tui-workspace-btw.gif)

_[Side questions](docs/side-questions.md) · [Checkpoints &amp; session tree](docs/agent-state.md)_

### 02 · Persistent goals, TODOs & non-blocking `ask` forms

Hand off multi-step work with `/goal <objective>`. Vanora keeps driving toward the target across turns, detects stalls, and picks right back up after restarts — use `/goal` to check progress or `/goal edit` to adjust course anytime. When the agent needs your call, it opens a multi-tab `ask` form above the editor without pausing background work.

![Tracked /goal with inline TODO progress and a non-blocking multi-tab ask form while background work continues.](assets/screenshots/tui-goal-ask.gif)

_[Goals & TODOs](docs/agent-state.md) · [Asking the user](docs/ask.md)_

### 03 · Parallel subagents in isolated Git worktrees

Split independent work across built-in `worker`, `explorer`, `planner`, and `reviewer` subagents — or your own custom roles with per-role models (`/role-models`). Editing agents work in isolated Git worktrees so changes never collide, while `workflow` and `/team` coordinate multi-stage jobs. Open `/sidebar` anytime to watch live transcripts, steer, or stop any subagent without waiting on the main turn.

![Parallel background subagents running simultaneously with /sidebar tracking live progress and combining results.](assets/screenshots/tui-subagents-sidebar.gif)

_[Subagents, workflows & teams](docs/subagents.md)_

_[Independent action review](docs/action-review.md)_ can check proposed tool calls for necessity and scope before execution.

### 04 · Embedded CodeMode for parallel tool scripts

Reading ten files shouldn't take ten back-and-forth turns. With Vanora's embedded JavaScript sandbox (CodeMode), the model writes one short script to call built-in and MCP tools in parallel and return only the distilled answer — faster, leaner on tokens, and isolated from your host filesystem and network by default.

![Running a single JavaScript script in CodeMode to read and inspect multiple project files in parallel, then expanding the script and summary with Ctrl+O.](assets/screenshots/tui-codemode.gif)

_[Embedded CodeMode](docs/codemode.md)_

### 05 · OS-level sandbox & system keychain protection

Shell commands run inside native OS sandboxes on Linux, macOS, and Windows (Android Termux runs with the app's permissions), paired with Workspace Trust, quick `/permissions` presets, and [scoped one-command access](docs/sandbox.md#additional-sandbox-permissions) when a trusted task needs more.

Saved logins, IM tokens, and paired-host credentials are encrypted automatically with your OS keychain — or a server key in headless environments — and sensitive values are scrubbed in shared sessions.

![Inline shell permission prompt asking for confirmation before running a command inside the OS sandbox.](assets/screenshots/tui-permissions.gif)

_[OS sandbox & permissions](docs/sandbox.md) · [Credential encryption & privacy](docs/server.md)_

### 06 · Managed browser & desktop Computer Use

Give vision models controlled eyes and hands when the terminal isn't enough. Computer Use lets models see and operate authorized macOS, Windows, and Linux desktops, while the managed browser backend drives Chromium and Firefox directly to inspect pages, capture screenshots, and verify UI changes.

![Managed Chromium and Firefox browser control and scoped desktop access on macOS, Windows, and Linux.](assets/diagrams/browser-computer-use.svg)

_[Managed browser](docs/browser.md) · [Computer Use](docs/computer-use.md) · [Design](docs/computer-use-design.md)_

### 07 · 45+ providers, native LSP & MCP out of the box

Switch effortlessly across 45+ built-in providers, 11 streaming APIs, and 10 one-click OAuth sign-ins with `/login` and `/model` — or plug in local and custom endpoints in `models.json`. Built-in LSP presets for Rust, C/C++, TypeScript/JavaScript, Python, Go, and Lua bring real code navigation and compiler diagnostics into the session alongside local and remote MCP servers (`/mcp`).

![Opening the /login provider selector to manage configured API keys and built-in OAuth accounts.](assets/screenshots/tui-login-providers.png)

_[LSP](docs/lsp.md) · [MCP](docs/mcp.md)_

### 08 · Pick up from any machine, phone, or chat app

Leave heavy builds and GPU jobs on your workstation and stay in control from anywhere. Toggle `/remote` on without restarting to pair devices on your LAN or connect across networks over Relay and direct P2P, switch machines with `/host`, or delegate tasks with `/host-task`.

Prefer chat? `/im` walks you through connecting background-managed bots for **Telegram**, **Discord**, **Feishu / Lark**, and **WeCom** — complete with team group chats — that stay online even after you close the terminal.

![Guided /im setup wizard verifying a chat bot and pairing with a one-time code.](assets/screenshots/tui-im-wizard.png)

_[Server](docs/server.md) · [Remote devices & P2P](docs/remote-devices.md) · [Chat IM bridge](docs/im.md)_

### 09 · Scriptable CLI, editor integration & offline search

The same runtime powers piped one-shot commands (`-p`), structured event streams (`--mode json`), and long-lived bidirectional RPC (`--mode rpc`). Run `vanora --mode acp` inside Zed or any ACP editor ([Editor setup](docs/acp.md)), or `vanora --mode mcp` to expose Vanora to external MCP hosts ([MCP server](docs/mcp.md#expose-vanora-as-an-mcp-server)). Every conversation stays locally searchable offline (`vanora search`), exportable to HTML (`/export`), and shareable as a redacted link (`/share`).

![Using Vanora from the command line for sandbox checks, piped one-shot prompts (-p), JSON/RPC output modes, and offline session search.](assets/screenshots/cli-json-rpc-sandbox.png)

_[JSON mode, RPC & sessions](docs/json-mode.md) · [Session sharing & export](docs/session-sharing.md)_

### 10 · Extensible to fit your workflow

Customize everyday behavior with `AGENTS.md`, prompt templates, skills, subagents, and themes — or extend Vanora safely with sandboxed WebAssembly plugins, interactive terminal popups powered by Teahouse, and standalone Rust IM channel adapters.

![Interactive terminal popup built with Teahouse showing live session data and filterable item details.](assets/screenshots/tui-plugin-demo.png)

_[Wasm plugins](docs/plugins.md) · [TUI plugins](docs/tui-plugins.md) · [Teahouse TUI SDK](docs/tui-sdk.md) · [Examples](examples/)_

## One shared Rust runtime, _every surface_.

The root Cargo workspace has five members: `vanora` (the CLI binary, enabling `vanora-tui` by default), `vanora-core` (shared runtime, Session Service, HTTP/WebSocket server, credential vault, and IM bridge), `vanora-datachannel` (WebRTC data channels for P2P remote paths), `vanora-tui`, and `vanora-plugin-sdk`. Every conversation runs in a **Core** that terminals, editors, phones, and IM bots reach as clients, so every surface shows the same live state ([architecture](docs/architecture.md)). Product builds use the root `Cargo.lock`, exact direct dependency pins, `ring`-only TLS for all HTTPS/WSS traffic (with `vanora-datachannel`'s vendored Mbed TLS encrypting only the DTLS layer of P2P paths), and three pinned Git submodules. [Plugin and adapter examples](examples/Cargo.toml) have their own workspace and lockfile.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/diagrams/architecture-overview-dark.svg" />
  <source media="(prefers-color-scheme: light)" srcset="assets/diagrams/architecture-overview-light.svg" />
  <img src="assets/diagrams/architecture-overview-light.svg" alt="Vanora architecture connecting all frontends through the application runtime." />
</picture>

| Layer | Code |
| :--- | :--- |
| **Runtime, Vault & CLI** | [`vanora`](crates/vanora) (`src/cli`: headless CLI, JSON/RPC, ACP, MCP, daemon) · [`vanora-core` runtime](crates/vanora-core/src/runtime), including [transcript & durable storage](crates/vanora-core/src/runtime/storage) · [`secret_vault.rs`](crates/vanora-core/src/secret_vault.rs) · [`protocol`](crates/vanora-core/src/protocol) |
| **Terminal UI** | [`vanora-tui`](crates/vanora-tui) · [Teahouse](crates/teahouse) *(submodule)* |
| **Sandbox & UI Control** | `vanora-sandbox` *(submodule)* · [`browser_use`](crates/vanora-core/src/browser_use) · [`computer_use`](crates/vanora-core/src/computer_use) |
| **Core, Remote P2P & IM** | [`service`](crates/vanora-core/src/service) · [`server`](crates/vanora-core/src/server) · [`remote`](crates/vanora-core/src/remote) · [`vanora-datachannel`](crates/vanora-datachannel) · [`im`](crates/vanora-core/src/im) · [`examples/plugins/im-chat-behavior/`](examples/plugins/im-chat-behavior/README.md) · [`examples/channel-adapters/`](examples/channel-adapters/README.md) |
| **Plugins** | [`vanora-plugin-sdk`](crates/vanora-plugin-sdk) · [`wasm_host`](crates/vanora-core/src/wasm_host) · `tenon` *(submodule)* |

## Docs & License

Full feature guides live in [`docs/`](docs/). Workspace conventions and CI verification commands (`cargo fmt`, `clippy`, `test`) are documented in [AGENTS.md](AGENTS.md). Released under [GPL-3.0-or-later](LICENSE).

## Acknowledgments

Vanora takes inspiration from [Pi](https://github.com/earendil-works/pi) and adapts parts of its implementation. Thanks to Pi's authors and contributors. See the [third-party notices](THIRD_PARTY_NOTICES.md) for source attribution and license text.
