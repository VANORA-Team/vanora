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
  <img src="https://img.shields.io/badge/platforms-Linux%20%C2%B7%20macOS%20%C2%B7%20Windows-3B82F6?style=flat&colorA=222222" alt="Linux, macOS, Windows" />
  <img src="https://img.shields.io/badge/sandbox-Linux%20NS%20%7C%20Win%20Broker-2DD4BF?style=flat&colorA=222222" alt="OS Sandbox" />
  <img src="https://img.shields.io/badge/codemode-rquickjs-A855F7?style=flat&colorA=222222" alt="Embedded QuickJS CodeMode" />
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-GPL--3.0--or--later-58A6FF?style=flat&colorA=222222" alt="GPL-3.0-or-later License" /></a>
</p>

One shared Rust runtime driving an interactive TUI, headless CLI/JSON/RPC, a multi-session server, a self-hosted WebRTC relay, and a chat IM bridge.

**40+** providers · **10** streaming APIs · **13** Rust crates · **OS sandbox** · **Embedded `rquickjs`** · **Browser &amp; Computer Use** · **IM bridge**.

## Build & Run

```sh
git clone --recurse-submodules https://github.com/VANORA-Team/vanora.git
cd vanora
cargo build --release --locked --package vanora-cli
```

Run `vanora` in any project directory, then use `/login` (API key or built-in OAuth), `/model`, and `/thinking`. For source builds on Linux and Windows, also build the platform sandbox runtime from the Sandbox submodule ([sandbox build commands](docs/sandbox.md#building-from-source)); on Windows, run `vanora sandbox install` once to initialize it.

```sh
vanora                                      # Interactive TUI
git diff | vanora -p "Review edge cases"    # One-shot print mode
vanora --mode json "Summarize this repo"    # JSONL stream (--mode rpc for bidirectional RPC)
vanora serve --listen 127.0.0.1:7717 --im   # Multi-session server + IM bridge
```

> [!TIP]
> Skip AWS Bedrock and Google Vertex SDKs for a faster local build: `cargo build -p vanora-cli --no-default-features`.

## Built in Rust, _batteries included_.

### 01 · Keep working while the agent works

You never have to freeze and wait for a turn to finish. Keep drafting your next message, send **Steer** or **Follow-up** turns, `/fork` into a new tab, or queue `/model` and `/thinking` changes for the next pass. Need a quick answer without polluting the transcript? `/btw` opens a side card that reuses the session's prompt cache.

![Live Vanora TUI inspecting Cargo.toml and crates/ while answering a /btw prompt-cache side question.](assets/screenshots/tui-workspace-btw.png)

_[Side questions](docs/side-questions.md)_

### 02 · Persistent goals, TODOs & non-blocking `ask` forms

Attach a `/goal` with optional `--tokens` and `--turns` budgets and Vanora keeps driving across passes, detecting stalls and surviving restarts with inline plan tracking. When the model needs a decision, it docks a multi-tab `ask` form above the editor — non-blocking by default, so you answer on your own cadence while it keeps making progress.

![Live Vanora TUI showing a tracked Goal, Plan 1/3 TODO progress, and a docked 2-tab non-blocking ask form.](assets/screenshots/tui-goal-ask.png)

_[Goals & TODOs](docs/agent-state.md) · [Asking the user](docs/ask.md)_

### 03 · First-class subagents in isolated Git worktrees

Split independent work across parallel `worker`, `explorer`, and `reviewer` subagents without colliding in the same working tree, orchestrate multi-stage JS pipelines via `workflow`, or coordinate across tabs with opt-in `/team` sessions. Press `/sidebar` anytime to watch live runs, read full transcripts, steer, or stop a worker without interrupting the parent turn.

![Live Vanora TUI dispatching parallel explorer and reviewer subagents with the /sidebar open.](assets/screenshots/tui-subagents-sidebar.png)

_[Subagents, workflows & teams](docs/subagents.md)_

### 04 · Embedded QuickJS CodeMode with parallel tool-calling

Instead of spending ten turns bouncing raw files through the model, Vanora executes model-written async JavaScript in-process via `rquickjs` — with zero ambient filesystem, network, or Node access. Scripts invoke built-in and MCP tools concurrently through `tools.*`, discover tools with BM25, persist branch-scoped state, and return only the distilled JSON answer.

![Live Vanora TUI executing an embedded rquickjs CodeMode script calling tools.read and tools.ls in parallel.](assets/screenshots/tui-codemode.png)

_[Embedded CodeMode](docs/codemode.md)_

### 05 · Defense-in-depth OS shell sandbox & two-axis permissions

Both agent `bash` sessions and manual `!` commands run inside a host-level OS sandbox powered by the Sandbox submodule: fresh unprivileged namespaces per command on Linux (zero setup) or a locked-down local account and sandbox broker on Windows. Combine `--sandbox-mode` and `--approval-policy` independently, switch presets in `/permissions`, and gate repository configs with Workspace Trust.

![Live Vanora TUI /permissions panel showing Ask for approval, Approve for me, Full access, and Read only presets.](assets/screenshots/tui-permissions.png)

_[OS sandbox & permissions](docs/sandbox.md)_

### 06 · Managed browser & native Computer Use

Let vision models inspect and drive real UIs directly from the session. `/browser start` launches an isolated Chromium (CDP) or Firefox (WebDriver BiDi) instance with DOM snapshots and viewport screenshots, while native Computer Use drives macOS, Windows, and Linux desktops with live `/computer preview`, instant human takeover, and stdio MCP export.

![Managed Chromium/Firefox browser control and native macOS, Windows, and Linux Computer Use architecture.](assets/diagrams/browser-computer-use.svg)

_[Managed browser](docs/browser.md) · [Computer Use](docs/computer-use.md) · [Design](docs/computer-use-design.md)_

### 07 · 40+ providers, native LSP & MCP out of the box

Swap across 40+ built-in providers, 10 native streaming APIs, and 10 interactive OAuth sign-in flows via `/login` and `/model` — or define custom endpoints in `models.json`. Six built-in LSP presets (`rust-analyzer`, `clangd`, `tsserver`, `pyright`, `gopls`, `lua-language-server`) wire semantic navigation and diagnostics straight into the session alongside stdio and Streamable HTTP MCP servers.

![Live Vanora TUI /login account selector listing built-in OAuth and model providers.](assets/screenshots/tui-login-providers.png)

_[LSP](docs/lsp.md) · [MCP](docs/mcp.md)_

### 08 · Multi-host server, self-hosted relay & chat IM bridge

Run `vanora serve` where your code and GPUs live, pair LAN hosts with `/remote`, delegate verified workspace tasks via `/host-task`, or pair mobile clients over WebRTC with `vanora relay` so keys never leave your machine. Run `/im` in the TUI for a guided 6-step setup bridging **Telegram**, **Discord**, **Feishu / Lark**, and **WeCom**.

![Live Vanora TUI /im 6-step guided chat bridge setup wizard for Telegram, Discord, Feishu, Lark, and WeCom.](assets/screenshots/tui-im-wizard.png)

_[Server & relay](docs/server.md) · [Chat IM bridge](docs/im.md)_

### 09 · Headless CLI, JSON/RPC & lossless session trees

The same `AgentSession` runtime drives one-shot `-p` print mode, structured `--mode json` event streams, and long-lived bidirectional `--mode rpc` subprocesses. Every conversation writes to a versioned append-only JSONL tree you can branch in-place (`/tree`), fork into tabs (`/fork`), search offline (`vanora search`), and export to HTML.

Use `/undo` to take back a request and its recorded workspace changes, and `/redo` to restore the staged range. [Undo and redo](docs/json-mode.md#undo-and-redo)

![Live terminal capture running vanora --version, vanora sandbox status, -p print mode, --mode json, --mode rpc, and vanora search.](assets/screenshots/cli-json-rpc-sandbox.png)

_[JSON mode, RPC & sessions](docs/json-mode.md)_

### 10 · Extensible without outgrowing the harness

Shape Vanora with `AGENTS.md`, prompt templates, skills, TOML subagents, and TUI themes — or build hash-trusted QuickJS/process plugins, interactive `vanora-tui-sdk` frontend popups, and custom Rust IM channel adapters using the same primitives as the built-ins.

![Live Vanora TUI running the vanora-tui-sdk /plugin-demo JavaScript frontend plugin popup.](assets/screenshots/tui-plugin-demo.png)

_[TUI plugins](docs/tui-plugins.md) · [TUI SDK](docs/tui-sdk.md) · [Examples](examples/)_

## One shared Rust runtime, _every surface_.

All 13 crates (`11` workspace members + `2` submodules) compile against exact `=` dependency pins, a `ring`-only TLS stack, and `--locked` CI builds — keeping the TUI, CLI, server, relay, and IM bridge thin front ends over `vanora-core`.

![Vanora shared Rust runtime architecture connecting all frontends through vanora-core.](assets/diagrams/architecture-overview.svg)

| Layer | Crates |
| :--- | :--- |
| **Runtime & CLI** | [`vanora-cli`](crates/vanora-cli) · [`vanora-core`](crates/vanora-core) · [`vanora-session`](crates/vanora-session) · [`vanora-protocol`](crates/vanora-protocol) · [`vanora-durable`](crates/vanora-durable) |
| **Terminal UI** | [`vanora-tui`](crates/vanora-tui) · `vanora-tui-sdk` *(submodule)* |
| **Sandbox & UI Control** | `vanora-sandbox` *(submodule)* · [`vanora-browser`](crates/vanora-browser) · [`vanora-computer-use`](crates/vanora-computer-use) |
| **Server, Client & IM** | [`vanora-server`](crates/vanora-server) · [`vanora-client`](crates/vanora-client) · [`vanora-im`](crates/vanora-im) · [`examples/plugins/im/`](examples/plugins/im/README.md) |

## Docs & License

Full feature guides live in [`docs/`](docs/). Workspace conventions and CI verification commands (`cargo fmt`, `clippy`, `test`) are documented in [AGENTS.md](AGENTS.md). Released under [GPL-3.0-or-later](LICENSE).
