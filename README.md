<p align="center">
  <img src="assets/hero.svg" alt="vanora" />
</p>

<p align="center">
  <strong>A native Rust coding agent — sandboxed, extensible, and built for continuous flow.</strong>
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

One shared Rust runtime powering an interactive TUI, scriptable CLI/JSON/RPC, a multi-session server, and a chat IM bridge.

**40+** providers · **10** streaming APIs · **OS sandbox** · **Embedded JS CodeMode** · **Browser &amp; Computer Use** · **IM bridge**.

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

Linux requires the system `bubblewrap` package. The `vanora` executable uses Seatbelt on macOS and includes Microsoft MXC on [supported Windows 11 builds](docs/sandbox.md#windows-installation). See [Building from source](docs/sandbox.md#building-from-source).

For Android, see the [Termux builds for ARM64, x86-64 and both architectures in one package](docs/termux.md).

Run `vanora` in any project directory, then use `/login` (API key or built-in OAuth), `/model`, and `/thinking`.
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

While Vanora is working, press **Enter** or use `/steer` to redirect the current task. Vanora cuts short a streaming reply and sends your update in a new model request. Active tools finish first. To queue a message for after the current task, use `/follow-up` or press **Alt+Enter** (**Ctrl+Q** on Windows and WSL).

You can also `/fork` into a new tab or queue `/model` and `/thinking` changes for the next pass. Need a quick answer without cluttering the conversation? `/btw` opens a side card that reuses the session's prompt cache without writing to history.

![Answering a quick side question with /btw while the agent keeps working in the background, without interrupting the main task.](assets/screenshots/tui-workspace-btw.gif)

_[Side questions](docs/side-questions.md)_

### 02 · Persistent goals, TODOs & non-blocking `ask` forms

Set a persistent objective with `/goal <objective>`. Vanora tracks it across turns, detects stalls, and restores progress after restarts. Use `/goal` to see progress in the conversation or `/goal edit` to revise the objective. When the agent needs a decision, it opens a multi-tab `ask` form above the editor — non-blocking by default, so you can answer at your own pace while work continues in the background.

![Tracked /goal with inline TODO progress and a non-blocking multi-tab ask form while background work continues.](assets/screenshots/tui-goal-ask.gif)

_[Goals & TODOs](docs/agent-state.md) · [Asking the user](docs/ask.md)_

### 03 · Parallel subagents in isolated Git worktrees

Split independent work across parallel `worker`, `explorer`, and `reviewer` subagents running in isolated Git worktrees so edits never collide. You can also orchestrate multi-stage pipelines with `workflow` or coordinate across tabs with `/team`. Open `/sidebar` anytime to watch live progress, inspect full transcripts, steer, or stop any subagent without waiting for the main turn.

![Parallel background subagents running simultaneously with /sidebar tracking live progress and combining results.](assets/screenshots/tui-subagents-sidebar.gif)

_[Subagents, workflows & teams](docs/subagents.md)_

_[Independent action review](docs/action-review.md)_ can assess the scope and necessity of proposed tool calls with an optional classifier.

### 04 · Embedded CodeMode for parallel tool scripts

Reading ten files shouldn't take ten back-and-forth turns. With Vanora's built-in JavaScript sandbox (CodeMode), the model writes a single script to call built-in and MCP tools in parallel, search available tools, and keep intermediate state — returning only the distilled result to the conversation, with host filesystem and network access isolated by default.

![Running a single JavaScript script in CodeMode to read and inspect multiple project files in parallel, then expanding the script and summary with Ctrl+O.](assets/screenshots/tui-codemode.gif)

_[Embedded CodeMode](docs/codemode.md)_

### 05 · OS-level shell sandbox & flexible permissions

Agent `bash` calls and manual `!` commands use Bubblewrap and seccomp on Linux, Seatbelt on macOS, and Microsoft MXC ProcessContainer on Windows. Android defaults to `full-access` and runs shell commands with the Termux app's permissions. In a trusted workspace, the agent can request [additional sandbox permissions](docs/sandbox.md#additional-sandbox-permissions) for a single command. Configure isolation (`--sandbox-mode`) and approval rules (`--approval-policy`) independently, switch presets with `/permissions`, and guard untrusted repos with Workspace Trust.

![Inline shell permission prompt asking for confirmation before running a command inside the OS sandbox.](assets/screenshots/tui-permissions.gif)

_[OS sandbox & permissions](docs/sandbox.md)_

### 06 · Managed browser & desktop Computer Use

Computer Use lets vision models inspect and operate authorized macOS, Windows, and Linux desktops. The managed browser backend supports Chromium (CDP) and Firefox (WebDriver BiDi), with DOM snapshots and viewport screenshots.

![Managed Chromium and Firefox browser control and scoped desktop access on macOS, Windows, and Linux.](assets/diagrams/browser-computer-use.svg)

_[Managed browser](docs/browser.md) · [Computer Use](docs/computer-use.md) · [Design](docs/computer-use-design.md)_

### 07 · 40+ providers, native LSP & MCP out of the box

Switch across 40+ built-in providers, 10 native streaming APIs, and 10 interactive OAuth sign-in flows with `/login` and `/model` — or add custom endpoints in `models.json`. Six built-in LSP presets (`rust-analyzer`, `clangd`, `tsserver`, `pyright`, `gopls`, `lua-language-server`) bring code navigation and diagnostics into the session alongside local and remote MCP servers.

![Opening the /login provider selector to manage configured API keys and built-in OAuth accounts.](assets/screenshots/tui-login-providers.png)

_[LSP](docs/lsp.md) · [MCP](docs/mcp.md)_

### 08 · Multi-host server & chat IM bridge

Run `vanora serve` where your code and GPUs live: pair LAN machines with `/remote` and delegate work across hosts with `/host-task`. Or run `/im` for a 6-step wizard bridging **Telegram**, **Discord**, **Feishu / Lark**, and **WeCom**.

![Guided /im setup wizard verifying a chat bot and pairing with a one-time code.](assets/screenshots/tui-im-wizard.png)

_[Server](docs/server.md) · [Chat IM bridge](docs/im.md)_

### 09 · Scriptable CLI, JSON/RPC & offline search

The same core runtime powers one-shot piped commands (`-p`), structured event streams (`--mode json`), and long-lived bidirectional RPC integration (`--mode rpc`). Every conversation is stored locally as a lossless JSONL tree you can search offline (`vanora search`) or export to HTML anytime.

Use `vanora --mode acp` to run Vanora inside Zed or another Agent Client Protocol editor ([Editor setup](docs/acp.md)), or `vanora --mode mcp` to expose Vanora sessions to external MCP hosts ([MCP server](docs/mcp.md#expose-vanora-as-an-mcp-server)).

![Using Vanora from the command line for sandbox checks, piped one-shot prompts (-p), JSON/RPC output modes, and offline session search.](assets/screenshots/cli-json-rpc-sandbox.png)

_[JSON mode, RPC & sessions](docs/json-mode.md)_

### 10 · Instant `/undo` & `/redo` with workspace snapshots

Took a wrong turn? No need to revert files by hand. Vanora quietly snapshots your worktree around each step: `/undo` rolls back the last turn together with its file changes and puts your prompt right back in the editor to tweak, and `/redo` restores the whole staged range in one shot. Pair it with `/tree` to switch branches in place or `/fork` into a new tab anytime.

![Using /undo to rewind a turn and its workspace file changes while returning the prompt to the editor, then restoring both with /redo.](assets/screenshots/tui-undo-redo.gif)

_[Undo & redo](docs/json-mode.md#undo-and-redo) · [Sessions](docs/json-mode.md)_

### 11 · Extensible to fit your workflow

Customize behavior with `AGENTS.md`, prompt templates, skills, TOML subagents, and TUI themes — or go further with hash-verified JavaScript/process plugins, interactive Teahouse terminal popups, and custom Rust IM channel adapters.

![Interactive terminal popup built with Teahouse showing live session data and filterable item details.](assets/screenshots/tui-plugin-demo.png)

_[TUI plugins](docs/tui-plugins.md) · [TUI SDK](docs/tui-sdk.md) · [Examples](examples/)_

## One shared Rust runtime, _every surface_.

The root Cargo workspace has four members. The default application, `vanora`, provides the CLI and enables `vanora-tui` by default. Both use `vanora-core` for sessions, the server, and the IM bridge. Plugins use `vanora-plugin-sdk`. Product builds use the root `Cargo.lock`, exact direct dependency versions, `ring` for TLS, and three pinned Git submodules. [Plugin and adapter examples](examples/Cargo.toml) have their own workspace and lockfile.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/diagrams/architecture-overview-dark.svg" />
  <source media="(prefers-color-scheme: light)" srcset="assets/diagrams/architecture-overview-light.svg" />
  <img src="assets/diagrams/architecture-overview-light.svg" alt="Vanora architecture connecting all frontends through the application runtime." />
</picture>

| Layer | Code |
| :--- | :--- |
| **Runtime & CLI** | [`vanora`](crates/vanora) (`src/cli`: headless CLI, JSON mode, RPC mode; `src/main.rs` entry) · [`vanora-core` runtime](crates/vanora-core/src/runtime), including [transcript and durable storage](crates/vanora-core/src/runtime/storage) · [`protocol`](crates/vanora-core/src/protocol) |
| **Terminal UI** | [`vanora-tui`](crates/vanora-tui) · [Teahouse](crates/teahouse) *(submodule)* |
| **Sandbox & UI Control** | `vanora-sandbox` *(submodule)* · [`browser_use`](crates/vanora-core/src/browser_use) · [`computer_use`](crates/vanora-core/src/computer_use) |
| **Server, Remote Sessions & IM** | [`src/server`](crates/vanora-core/src/server) · [`remote`](crates/vanora-core/src/remote) · [`im`](crates/vanora-core/src/im) · [`examples/plugins/im/`](examples/plugins/im/README.md) |
| **Plugins** | [`vanora-plugin-sdk`](crates/vanora-plugin-sdk) · [`wasm_host`](crates/vanora-core/src/wasm_host) · `tenon` *(submodule)* |

## Docs & License

Full feature guides live in [`docs/`](docs/). Workspace conventions and CI verification commands (`cargo fmt`, `clippy`, `test`) are documented in [AGENTS.md](AGENTS.md). Released under [GPL-3.0-or-later](LICENSE).

## Acknowledgments

Vanora takes inspiration from [Pi](https://github.com/earendil-works/pi) and adapts parts of its implementation. Thanks to Pi's authors and contributors. See the [third-party notices](THIRD_PARTY_NOTICES.md) for source attribution and license text.
