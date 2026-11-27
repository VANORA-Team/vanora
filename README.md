<p align="center">
  <img src="assets/hero.svg" alt="vanora" />
</p>

<p align="center">
  <strong>A native Rust coding agent with OS-level sandboxing, subagents, embedded CodeMode, browser &amp; desktop control, server mode, and an IM bridge.</strong>
</p>

<p align="center">
  Language: <strong>English</strong> | <a href="README.zh-CN.md">简体中文</a>
</p>

<p align="center">
  <img src="https://img.shields.io/badge/Rust-Edition%202024-DEA584?style=flat&colorA=222222&logo=rust&logoColor=white" alt="Rust Edition 2024" />
  <img src="https://img.shields.io/badge/platforms-Linux%20%C2%B7%20macOS%20%C2%B7%20Windows-3B82F6?style=flat&colorA=222222" alt="Linux, macOS, Windows" />
  <img src="https://img.shields.io/badge/sandbox-Linux%20NS%20%7C%20Win%20Broker-2DD4BF?style=flat&colorA=222222" alt="OS Sandbox" />
  <img src="https://img.shields.io/badge/codemode-rquickjs-A855F7?style=flat&colorA=222222" alt="Embedded QuickJS CodeMode" />
  <img src="https://img.shields.io/badge/MCP%20%26%20LSP-Native-3FB950?style=flat&colorA=222222" alt="Native MCP and LSP" />
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-GPL--3.0--or--later-58A6FF?style=flat&colorA=222222" alt="GPL-3.0-or-later License" /></a>
</p>

**Vanora** is a native Rust coding agent built as a single shared runtime (`vanora-core`) driving an interactive `ratatui` TUI, headless CLI/JSON/RPC modes, a multi-session HTTP(S)/WebSocket server, a self-hosted WebRTC mobile relay, and a chat IM bridge.

**40+** built-in model providers · **10** native streaming APIs · **13** crates (`11` workspace + `2` submodules) · **OS shell sandbox** · **Embedded `rquickjs`** CodeMode · **Chromium / Firefox &amp; Computer Use** · **Telegram / Discord / Feishu / WeCom**.

![Vanora shared Rust runtime architecture connecting TUI, CLI, server, IM bridge, and relay frontends through vanora-core to OS sandbox, embedded QuickJS CodeMode, managed browser, native computer use, LSP, and MCP.](assets/diagrams/architecture-overview.svg)

---

## Build & Install

Vanora is a Rust workspace (Edition 2024) with two pinned Git submodules (`crates/vanora-sandbox` for OS shell confinement and `crates/vanora-tui-sdk` for the TUI runtime and frontend plugins).

```sh
git clone --recurse-submodules https://github.com/VANORA-Team/vanora.git
cd vanora

# If you already cloned without submodules:
git submodule update --init --recursive

# Build Vanora
cargo build --release --locked --package vanora-cli
```

> [!TIP]
> For a faster development inner loop when you do not need AWS Bedrock or Google Vertex AI, build without default features:
> ```sh
> cargo build -p vanora-cli --no-default-features
> ```

**CI release packages**

| Platform | Architectures | Package contents |
| :--- | :--- | :--- |
| **Linux** | `x86_64`, `aarch64`, `loongarch64`, `riscv64gc` | `vanora` and the Linux runtime from the Sandbox submodule |
| **Windows** | `x86_64` | `vanora.exe` and the Windows runtime from the Sandbox submodule |
| **macOS** | `aarch64`, `x86_64` | `vanora` and signed `VanoraDesktop.app` |

For source builds on Linux and Windows, build Vanora first, then build the platform's runtime from the Sandbox submodule into the same directory. [Sandbox build commands](docs/sandbox.md#building-from-source)

**First run:**

```sh
cd /path/to/your/project
vanora
```

On Windows, run `vanora sandbox install` once (one UAC prompt) to provision the locked-down sandbox account and broker service. Inside the TUI, use `/login` to configure an API key or OAuth sign-in, `/model` to select a model, and `/thinking` to adjust reasoning effort (`off`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`). Refresh model catalogs anytime with `vanora update --models`.

---

## Core Capabilities

### 01 · Native Rust TUI built for continuous flow

Built on `ratatui`, `crossterm`, and [`vanora-tui-sdk`](docs/tui-sdk.md), the interactive terminal keeps you productive without interrupting active runs:

![Live Vanora TUI inspecting Cargo.toml and crates/ into a formatted Markdown table while answering a /btw prompt-cache side question above the powerline status bar.](assets/screenshots/tui-workspace-btw.png)

- **Work while the agent works:** keep typing your next draft, queue **Steer** or **Follow-up** messages, track the live turn counter and streaming context gauge, inspect `/session`, `/todos`, `/goal`, `/fork` into a new tab, search history (`/search` / `Ctrl+Shift+H`), or queue `/model` and `/thinking` changes for the next run.
- **Side questions (`/btw`):** ask a quick question alongside the current conversation. `/btw` reuses the provider's prompt cache without appending to the conversation transcript, and `/btw` alone browses earlier side questions. _[Side questions](docs/side-questions.md)_
- **Structured `ask` forms:** the model can ask up to 8 related questions in one docked form (single-select, multi-select, and free-text answers) in **non-blocking** mode (default — the agent keeps working while you answer) or **blocking** mode. _[Asking the user](docs/ask.md)_
- **Persistent Goals & TODOs (`/goal`, `/todos`, `Alt+O`):** attach a session-scoped objective with optional `--tokens` budget and `--turns` cap. Active goals continue automatically across passes, detect stalls or provider limits, and survive restarts. _[Agent goals and TODOs](docs/agent-state.md)_
- **Rich rendering & HTML prototypes:** renders Markdown, syntax-highlighted code, LaTeX, Mermaid diagrams, inline raster images (`/image`), dark/light themes (`/theme`), and interactive self-contained HTML preview cards that open locally in your browser. _[HTML previews](docs/server.md#preview-an-html-prototype)_

![Live Vanora TUI showing a tracked Goal, inline Plan 1/3 TODO progress checklist, and a docked 2-tab non-blocking ask form (Backoff and Checks) while the agent stays ready.](assets/screenshots/tui-goal-ask.png)

---

### 02 · Subagents, Git worktree isolation, workflows & opt-in teams

Delegate independent work without colliding in the same working tree, compose multi-stage JavaScript pipelines, or coordinate across separate tabs and repositories:

![Live Vanora TUI dispatching parallel explorer and reviewer subagents with the right-hand /sidebar open showing completed batch status and inline navigation controls.](assets/screenshots/tui-subagents-sidebar.png)

| Built-in Role / Mechanism | Scope & Behavior | Configuration / Tools |
| :--- | :--- | :--- |
| **`default` / `worker`** | Implements scoped edits and tests inside an isolated Git worktree (`isolation = "worktree"` by default) | `agent` (single, parallel `tasks`, ordered `chain`), `agent_workspaces` |
| **`explorer`** | Read-only codebase investigation (`isolation = "none"` allowed only for read-only tool allowlists) | `read`, `grep`, `find`, `ls`, `lsp`, `lsp_diagnostics`, `web_fetch`, `web_search` |
| **`reviewer`** | Audits diffs and code changes; supports validated JSON `schema` responses | Custom overrides in `~/.vanora/agents/*.toml` and `.vanora/agents/*.toml` |
| **`workflow`** | Orchestrates subagents via embedded JS (`agent()`, `parallel()`, `pipeline()`, `phase()`) with `@options` deadlines | `workflow` (`status`, `result`, `cancel`), `task_list`, `task_get`, `task_stop` |
| **Team Sessions** | Opt-in cross-session collaboration (`/team join [name]`) with isolated task boards and mailboxes; invisible until joined | `team_session_list`, `team_task_create`/`claim`/`update`/`list`, `send_message` |

Open the live sidebar with `/sidebar` (or `/tasks` full-page) to watch running subagents, workflows, and team sessions, drill into full tool/reasoning history (`Enter`), or steer (`s`), follow-up (`f`), and stop tasks immediately without waiting for the parent turn. _[Read the subagents & teams guide](docs/subagents.md)_

---

### 03 · Embedded QuickJS CodeMode & defense-in-depth OS sandbox

Vanora layers an in-process JavaScript script sandbox (`rquickjs`) inside a host-level OS shell sandbox (`crates/vanora-sandbox`), governed by two independent permission axes and directory-level Workspace Trust:

![Live Vanora TUI executing an embedded rquickjs CodeMode script calling tools.read and tools.ls in parallel and returning a compact JSON workspace summary in 0.0s.](assets/screenshots/tui-codemode.png)

- **Embedded `rquickjs` CodeMode (`codemode`):** runs model-written async JS in-process with **zero** `std`/`os` modules, Node APIs, module loader, timers, `WebAssembly`, or ambient FS/network access (256 MiB heap / 512 KiB stack cap). Scripts invoke built-in and MCP tools concurrently via `tools.*`, discover tools with BM25 (`ALL_TOOLS`, `searchTools()`, `describeTool()`), persist branch-scoped JSON state (`store()` / `load()`), call `models.classify()` / `models.generateImages()`, and run as background Tokio cells (`yield_time_ms`, `codemode_wait`, `codemode_terminate`). _[CodeMode docs](docs/codemode.md)_
- **OS Shell Sandbox (`crates/vanora-sandbox`):** confines both agent `bash`/`process` commands and user `!` commands at the OS level:
  - **Linux:** fresh unprivileged namespaces per command via the bundled `linux-sandbox-runner` (zero setup).
  - **Windows:** locked-down local sandbox account managed by `sandbox-broker` (ACLs, firewall filters, desktops, Job objects), managed with `vanora sandbox [status|install|upgrade|reinstall|uninstall|sync|suggest|trust]`.
- **Two-Axis Permissions & Workspace Trust:** combine `--sandbox-mode` (`read-only`, `workspace-write`, `danger-full-access`) independently with `--approval-policy` (`on-request`, `untrusted`, `never`, `granular:...`), or pick a preset (`ask-for-approval`, `approve-for-me`, `full-access`, `read-only`). Enable `--auto-review` to assess out-of-sandbox calls before prompting, approve once / session / prefix, configure standing rules in `~/.vanora/permissions.json`, and manage trusted directories with `vanora workspace-trust`. _[OS sandbox & permissions](docs/sandbox.md)_

![Live Vanora TUI /permissions panel showing Ask for approval, Approve for me, Full access, and Read only presets.](assets/screenshots/tui-permissions.png)

---

### 04 · Managed browser automation & native Computer Use

Let image-capable models inspect and drive real web apps and native desktop GUIs directly from the session:

![Vanora visual verification and UI automation diagram showing session-scoped Chromium CDP and Firefox WebDriver BiDi browser control alongside native macOS, Windows, and Linux Computer Use with live TUI takeover and MCP stdio export.](assets/diagrams/browser-computer-use.svg)

- **Managed Browser (`vanora-browser`):** start a session-scoped browser with `/browser start chromium` (Chrome DevTools Protocol over a private pipe) or `/browser start firefox --headless` (WebDriver BiDi through managed `geckodriver`). Each session owns an isolated temporary profile, exposes tab navigation, DOM snapshots, element-reference clicks/fills, scrolling, and sends viewport screenshots directly to vision models. _[Managed browser docs](docs/browser.md)_
- **Native Computer Use (`vanora-computer-use`):** observe and control configured test desktops or user-shared desktop sources across **macOS** (ScreenCaptureKit system sharing picker + signed `VanoraDesktop.app`), **Windows** (Windows Graphics Capture + Session-0 service named-pipe listener `vanora computer-use listen`), and **Linux** (X11 / Wayland portal + AT-SPI accessibility).
- **Live preview, human takeover & MCP export:** inspect live frames in true-color terminals with `/computer preview`, pause and take over input immediately (`/computer pause` / `P`, `/computer resume` / `R`, `/computer stop` / `S`), or expose any configured test desktop to external MCP clients via `vanora computer-use mcp --workspace /path --environment <name>`. _[Computer Use guide](docs/computer-use.md) · [Design](docs/computer-use-design.md)_

---

### 05 · Native LSP, MCP & 40+ model providers

![Live Vanora TUI /login account selector listing built-in OAuth and subscription providers including Anthropic, GitHub Copilot, Kimi For Coding, Meta, OpenAI, OpenAI Codex, OpenRouter, Radius, Vanora API, and xAI.](assets/screenshots/tui-login-providers.png)

- **Language Server Protocol (`lsp`, `lsp_diagnostics`):** lazy per-workspace read-only semantic navigation (`definition`, `references`, `hover`, `document_symbols`, `workspace_symbols`) and pull/push diagnostics with 6 built-in presets — **`rust-analyzer`**, **`clangd`**, **`typescript-language-server`**, **`pyright`**, **`gopls`**, and **`lua-language-server`** — customizable via `~/.vanora/lsp.json` and safe project overrides in `.vanora/lsp.json`. _[LSP docs](docs/lsp.md)_
- **Model Context Protocol (`~/.vanora/mcp.json`, `.vanora/mcp.json`):** connects `stdio` and Streamable HTTP servers with SSE server-push reconnects (`Last-Event-ID`), `Mcp-Session-Id` negotiation, `auth.provider` OAuth token refresh, MCP resources (`list_mcp_resources`, `read_mcp_resource`), and 4 per-server/per-tool exposure modes: `codemode` (default), `deferred` (loaded on demand via BM25 `tool_search`), `direct`, and `hidden`. _[MCP docs](docs/mcp.md)_
- **40+ Built-in Providers & 10 Native Streaming APIs:** Anthropic, OpenAI, OpenAI Codex, Azure OpenAI, Google Gemini, Google Vertex AI, Amazon Bedrock, DeepSeek, Qwen Token Plan, Kimi For Coding, MiniMax, Moonshot AI, Z.AI, Xiaomi, Ant Ling, Mistral, Groq, Cerebras, xAI, Meta, OpenRouter, GitHub Copilot, Fireworks, Together, Baseten, NVIDIA, Cloudflare Workers AI / AI Gateway, Hugging Face, Vercel AI Gateway, OpenCode, Radius, TypeSafe, Vanora API, plus custom endpoints in `models.json`. Includes 10 built-in interactive OAuth sign-in flows alongside API keys, AWS profiles/SSO, and Google ADC.

---

### 06 · Server mode, multi-host delegation, self-hosted relay & chat IM bridge

Run Vanora wherever your code, GPUs, or test desktops live while keeping credentials and session history on the host you control:

![Live Vanora TUI /im 6-step guided chat bridge setup wizard for Telegram, Discord, Feishu, Lark, and WeCom.](assets/screenshots/tui-im-wizard.png)

- **Multi-Session Server (`vanora serve`):** a single long-lived async Rust process (`axum` + `ring` TLS) hosting in-process `AgentSession` workers over HTTP(S) and WebSocket (`vanora-protocol`), with `full` / `view` session grants, daemon discovery (`--daemon-file`), and transactional durable runs (`vanora-durable`).
- **Multi-Host TUI & Verified Task Delegation:** pair machines on your LAN with `/remote` (mDNS + QR code + TLS certificate pinning, managed via `vanora remote-control`), browse remote directories and manage host credentials with `/host`, compare host capacity, and delegate verified workspace-snapshot tasks to another host with `/host-task`. _[Server & multi-host docs](docs/server.md)_
- **Self-Hosted Vanora Relay (`vanora relay`):** pair a mobile client over WebRTC through a self-hosted signaling server while running a local RPC worker so provider credentials and session transcripts never leave your workstation. _[Relay setup](docs/server.md#connect-a-self-hosted-vanora-relay)_
- **Chat IM Bridge (`vanora serve --im` / `vanora im` / `/im`):** drive server sessions from **Telegram**, **Discord**, **Feishu / Lark**, and **WeCom**. Run `/im` in the TUI for a guided 6-step setup (bot creation, credential check, 6-digit owner pairing, config save). Supports streaming replies, inline approval/question buttons, durable SQLite delivery, and a standalone Rust adapter SDK (`vanora_im::channel`). _[Chat IM bridge docs](docs/im.md) · [IM plugin examples](examples/plugins/im/README.md)_

```sh
# Start the HTTP/WebSocket server together with the IM bridge
vanora serve --listen 127.0.0.1:7717 --im

# Connect a local TUI to a paired remote host and workspace
vanora --host build --workspace /srv/projects/engine

# Share a workspace with mobile via self-hosted relay
vanora relay --workspace /path/to/project --signal-url wss://relay.example/v1/signal
```

---

### 07 · Headless CLI, JSON event stream, JSONL RPC & lossless session trees

Every execution mode shares the exact same `AgentSession` runtime and versioned append-only JSONL store (`~/.vanora/sessions/`):

![Live terminal capture running vanora --version, vanora sandbox status passing Linux namespace checks, one-shot -p print mode, --mode json event stream, --mode rpc get_state, and offline vanora search.](assets/screenshots/cli-json-rpc-sandbox.png)

```sh
# One-shot print mode (also triggered automatically when stdin/stdout is piped)
git diff | vanora -p "Review these changes for edge cases"

# One-shot structured JSONL event stream
vanora --mode json --provider anthropic --model '<model-id>' "Summarize workspace crates" > events.jsonl

# Long-lived bidirectional JSONL RPC process (supports prompt, steer, follow-up, interactions & live computer_use controls)
vanora --mode rpc

# Browse, search, resume, or export saved sessions offline (no API key required)
vanora --list-sessions --tool-dir .
vanora search "retry policy" --tool-dir .
vanora --continue --print "Summarize where we left off"
vanora --export <SESSION_ID> transcript.html
```

Branch anywhere in-place with `/tree`, open a fork in a new tab with `/fork`, compact long histories with `/compact`, search across sessions with `vanora search` / `/search` (`Ctrl+Shift+H`) or the local `session_search` tool, and search within a conversation via `/find` (`Ctrl+F`). _[JSON mode, RPC & sessions docs](docs/json-mode.md)_

---

### 08 · Plugins & customization

![Live Vanora TUI running the vanora-tui-sdk /plugin-demo JavaScript frontend plugin popup with live filtering and session data.](assets/screenshots/tui-plugin-demo.png)

| Need | Mechanism | Location / Docs |
| :--- | :--- | :--- |
| Persistent repo rules & conventions | **`AGENTS.md`** context files | Workspace root (gated by Workspace Trust) |
| Reusable `/` prompt templates | **Prompt Templates** | [`examples/prompts/`](examples/prompts/) |
| On-demand domain workflows | **Skills** | Configured in `settings.json` / workspace |
| Specialized subagent personas | **TOML Subagent Definitions** | `~/.vanora/agents/*.toml` · `.vanora/agents/*.toml` ([Subagents](docs/subagents.md)) |
| Custom terminal color palettes | **TUI Themes** | [`crates/vanora-tui/themes/`](crates/vanora-tui/themes/) (`/theme`) |
| Backend tools, commands & hooks | **QuickJS / Process Plugins** (`plugin.json`, hash-pinned trust) | [`examples/plugins/grill-me/`](examples/plugins/grill-me/README.md) (`--plugin`, `/trust`, `/reload`) |
| Interactive TUI panels & popups | **TUI Frontend Plugins** (`vanora-tui-sdk`) | [TUI Plugins](docs/tui-plugins.md) · [TUI SDK](docs/tui-sdk.md) |
| New chat platform integrations | **IM Channel Plugins** (`vanora_im::channel` JSONL SDK) | [`examples/plugins/im/`](examples/plugins/im/README.md) ([IM docs](docs/im.md)) |

---

## Workspace Architecture

| Crate / Path | Role |
| :--- | :--- |
| [`crates/vanora-cli`](crates/vanora-cli) | `vanora` binary (TUI, `-p`, `--mode json`/`rpc`, `serve`, `im`, `channel`, `sandbox`, `search`, `relay`, `remote-control`, `workspace-trust`, `computer-use`, `update`) + platform sandbox helper binaries |
| [`crates/vanora-core`](crates/vanora-core) | Shared runtime: `AgentSession`, 40+ providers & 10 native APIs, built-in tools, permissions, OS sandbox glue, embedded `rquickjs` CodeMode & workflows, subagents/teams, goals/TODOs, MCP, LSP, HTML preview, plugins |
| [`crates/vanora-tui`](crates/vanora-tui) | `ratatui` + `crossterm` terminal UI, themes, Markdown/LaTeX/Mermaid rendering, multi-host tabs, sidebar, `/btw`, `ask` forms |
| `crates/vanora-tui-sdk` *(submodule)* | Independent Rust TUI SDK and v1 JavaScript TUI plugin runtime ([docs](docs/tui-sdk.md)) |
| `crates/vanora-sandbox` *(submodule)* | `agent-sandbox` host-level OS confinement library and Linux/Windows runners ([docs](docs/sandbox.md)) |
| [`crates/vanora-browser`](crates/vanora-browser) | Managed Chromium (CDP) and Firefox (WebDriver BiDi) browser automation ([docs](docs/browser.md)) |
| [`crates/vanora-computer-use`](crates/vanora-computer-use) | Native macOS, Windows, and Linux (X11/Wayland) desktop capture, accessibility & input control ([docs](docs/computer-use.md)) |
| [`crates/vanora-server`](crates/vanora-server) | Long-lived HTTP(S)/WebSocket server, session workers, LAN pairing, host-task delegation, durable runs ([docs](docs/server.md)) |
| [`crates/vanora-client`](crates/vanora-client) | Authenticated HTTP/WebSocket client (`rustls` + `ring`) for remote TUI tabs and external front ends |
| [`crates/vanora-protocol`](crates/vanora-protocol) | Typed LF-delimited JSONL RPC, WebSocket, browser, and provider-auth protocol definitions |
| [`crates/vanora-session`](crates/vanora-session) | Versioned append-only JSONL session storage, branching, search, and HTML export |
| [`crates/vanora-durable`](crates/vanora-durable) | Transactional durable conversation, submission, and task state machine harness |
| [`crates/vanora-im`](crates/vanora-im) | Platform-neutral IM bridge (`vanora im` / `vanora serve --im`) and Rust channel adapter SDK ([docs](docs/im.md)) |
| [`examples/plugins/im/`](examples/plugins/im/README.md) | Reference IM channel adapter crates for Telegram, Discord, Feishu/Lark, and WeCom |

---

## Security & Supply-Chain Hardening

- **Exact dependency pins:** every crate in [`Cargo.toml`](Cargo.toml) is pinned with `=` and built against the committed `Cargo.lock` with `--locked`.
- **`ring`-only TLS stack:** `rustls` uses `ring` exclusively; AWS Bedrock and Google Vertex SDKs disable default features so alternate TLS stacks are never linked.
- **Layered confinement:** Workspace Trust gates project configuration; project plugins require hash-pinned approval (`/trust`); project MCP overlays respect session permission gates; OS sandboxing confines shell execution on Linux and Windows.
- **Secret scanning:** repository checks run `.gitleaks.toml` rules to prevent accidental credential commits.

---

## Development & Verification

These match the exact checks enforced in CI (`.github/workflows/ci.yml`):

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo build --release --locked --package vanora-cli
```

Fast local loop without AWS/Google SDKs and targeted tests:

```sh
cargo build -p vanora-cli --no-default-features
cargo test -p vanora-core <test_name>
cargo test -p vanora-tui perf_bench -- --ignored --nocapture --test-threads=1
```

---

## Documentation Hub

All feature-scoped documentation lives in [`docs/`](docs/):

- **Interactive Workflow**: [Goals & TODOs](docs/agent-state.md) · [Asking the User (`ask`)](docs/ask.md) · [Side Questions (`/btw`)](docs/side-questions.md)
- **Concurrency & Sandboxing**: [Subagents, Workflows & Teams](docs/subagents.md) · [Embedded CodeMode](docs/codemode.md) · [OS Sandbox & Permissions](docs/sandbox.md)
- **Browser & Desktop**: [Managed Browser](docs/browser.md) · [Computer Use](docs/computer-use.md) · [Computer Use Design](docs/computer-use-design.md)
- **Protocols & Tooling**: [Language Servers (LSP)](docs/lsp.md) · [MCP Servers](docs/mcp.md) · [JSON Mode, RPC & Sessions](docs/json-mode.md)
- **Remote & Chat**: [Server Mode, Multi-Host & Relay](docs/server.md) · [Chat IM Bridge](docs/im.md)
- **Extensibility**: [TUI Plugins](docs/tui-plugins.md) · [Vanora TUI SDK](docs/tui-sdk.md)

## Contributing & License

See [AGENTS.md](AGENTS.md) for workspace conventions and editing guidelines. Released under the [GPL-3.0-or-later License](LICENSE).
