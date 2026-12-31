<p align="center">
  <img src="assets/hero.svg" alt="vanora" />
</p>

<p align="center">
  <strong>原生 Rust 编程 Agent —— 极速、沙箱隔离，在所有设备间保持心流不中断。</strong>
</p>

<p align="center">
  Language: <a href="README.md">English</a> | <strong>简体中文</strong>
</p>

<p align="center">
  <img src="https://img.shields.io/badge/Rust-Edition%202024-DEA584?style=flat&colorA=222222&logo=rust&logoColor=white" alt="Rust Edition 2024" />
  <img src="https://img.shields.io/badge/platforms-Linux%20%C2%B7%20macOS%20%C2%B7%20Windows%20%C2%B7%20Termux-3B82F6?style=flat&colorA=222222" alt="Linux、macOS、Windows、Termux" />
  <img src="https://img.shields.io/badge/sandbox-Bubblewrap%20%7C%20Seatbelt%20%7C%20MXC-2DD4BF?style=flat&colorA=222222" alt="OS Sandbox" />
  <img src="https://img.shields.io/badge/codemode-rquickjs-A855F7?style=flat&colorA=222222" alt="Embedded QuickJS CodeMode" />
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-GPL--3.0--or--later-58A6FF?style=flat&colorA=222222" alt="GPL-3.0-or-later License" /></a>
</p>

一个原生 Rust 单文件程序，同时驱动你的终端、编辑器、远端服务器、手机与聊天群——所有入口实时连着同一场工作。

- **零负担，秒启动**：纯 Rust 单文件交付，无需安装和维护 Node.js、Python 或 Electron 运行时。
- **边跑边聊，心流不断**：回复生成中随时插话改方向、开浮窗顺手快问，把长任务放心地交给后台持续推进。
- **走到哪，接力到哪**：在终端开干、去 Zed 看代码、出门用手机或聊天软件审批指路，进度实时同步。
- **默认安全，放心放权**：命令默认跑在系统级沙箱里，登录凭据自动存入系统钥匙串加密保护。

**45+** 模型供应商 · **11** 种流式协议 · **系统沙箱与钥匙串保护** · **CodeMode** · **浏览器与桌面控制** · **远程 P2P 与 IM 桥接** · **Wasm 插件**。

## 构建与运行

构建使用当前 stable Rust。Rustup 跟随 `rust-toolchain.toml` 选择的 stable channel。
三个子模块均公开。已有检出可运行 `git submodule update --init --recursive` 初始化子模块。

```sh
git clone --recurse-submodules https://github.com/VANORA-Team/vanora.git
cd vanora
cargo build --release --locked -p vanora --bin vanora
```

只构建无头 CLI 和服务端可运行 `cargo build --locked -p vanora --no-default-features`。单独构建核心库可运行 `cargo build --locked -p vanora-core`。

Linux 需要安装系统的 `bubblewrap` 包。macOS 使用系统自带的 Seatbelt。Windows 版 `vanora.exe` 已集成 Microsoft MXC，并在运行时[检测系统的隔离能力](docs/sandbox.md#windows-installation)。详见[沙箱构建说明](docs/sandbox.md#building-from-source)。

Android 设备可下载 [Termux 的 ARM64、x86-64 或通用包](docs/termux.md)，也可从源码编译。

使用 `vanora update --check` / `vanora update`（或在 TUI 中执行 `/update`）检查并安装预编译新版本；如需关闭启动时后台检查，可在 `~/.vanora/settings.json` 中设置 `"checkForUpdates": false` 或设置环境变量 `VANORA_NO_UPDATE_CHECK=1`。

在项目目录运行 `vanora`，它会自动启动或连接到本机共享 Core（传入 `--no-daemon` 可运行独立进程）。进入后使用 `/login`、`/model` 和 `/thinking`。
输入 `/exit` 或 `/quit` 即可退出 TUI。
TUI 恢复终端后，运行时诊断信息会从缓冲区输出到标准错误。

```sh
vanora                                      # 交互式 TUI
git diff | vanora -p "检查边界条件"          # 单次打印模式
vanora --mode json "总结仓库结构"            # JSONL 事件流（双向 RPC 用 --mode rpc）
vanora --mode acp                         # 供 Zed 等编辑器通过 stdio 启动
vanora --mode mcp                         # 作为 stdio MCP Server 暴露给外部 Agent
vanora serve --listen 127.0.0.1:7717 --im   # 多会话服务端 + IM 桥接
```

## 用 Rust 编写，_开箱即用_。

### 01 · Agent 干活时，你不需要停下来干等

不用干等一轮回复跑完才能改主意。按 **Enter** 或用 `/steer` 随时插话调整方向，或者用 `/follow-up`（**Alt+Enter**；Windows 和 WSL 下为 **Ctrl+Q**）把下一件事排进队列。

随时用 `/fork` 分出新标签页，把 `/model` 和 `/thinking` 切换排到下一轮，也可以用 `/checkpoint` 和 `/tree` 一键回溯对话与文件改动。想顺手问一句又不想打乱主对话？敲 `/btw` 就能在浮窗里快问，不写入主历史。

![Agent 干活时用 /btw 浮窗顺手提问，不打断当前任务也不写入主对话。](assets/screenshots/tui-workspace-btw.gif)

_[临时快问（/btw）](docs/side-questions.md) · [检查点与对话树](docs/agent-state.md)_

### 02 · 持久化目标、待办与非阻塞 `ask` 表单

把多步任务交给 `/goal <目标>`：Vanora 会自己一轮轮往下推，卡住了能察觉，重启也能接着干——随时敲 `/goal` 看进度，或用 `/goal edit` 调整目标。遇到需要拍板的地方，输入框上方会弹出多标签 `ask` 表单，后台继续推进不卡顿。

![用 /goal 跟踪目标和待办进度，遇到需要确认的地方弹出不阻塞后台的 ask 表单。](assets/screenshots/tui-goal-ask.gif)

_[目标与 TODO](docs/agent-state.md) · [用户提问](docs/ask.md)_

### 03 · 独立 Git Worktree 中的并行子 Agent

把互不冲突的活拆给内置的 `worker`、`explorer`、`planner`、`reviewer` 子 Agent，或自定义角色并用 `/role-models` 分别指定模型。写代码的子 Agent 各自跑在独立的 Git worktree 里，改动互不踩踏；也可以用 `workflow` 和 `/team` 编排多步协作，随时打开 `/sidebar` 实时看进度、纠偏或叫停。

![多个子 Agent 在后台并行干活，打开 /sidebar 实时看进度并汇总结果。](assets/screenshots/tui-subagents-sidebar.gif)

_[子 Agent、工作流与团队](docs/subagents.md)_

_[独立动作审查（Action Review）](docs/action-review.md)_可在执行前评估待执行工具调用的必要性与影响范围。

### 04 · 嵌入式 CodeMode，一段脚本并发调用工具

读十个文件不用跟模型来回聊十轮。借助内置的 JavaScript 沙箱（CodeMode），模型写一段小脚本就能并发调用内置工具和 MCP，最后只把提炼后的结果交回主对话——更省 Token、更快，且默认与本机文件和网络隔离。

![模型在 CodeMode 里跑一段 JS 脚本并发读文件并汇总结果，按 Ctrl+O 可展开看脚本和输出。](assets/screenshots/tui-codemode.gif)

_[嵌入式 CodeMode](docs/codemode.md)_

### 05 · 系统级沙箱与钥匙串凭据保护

Shell 命令在 Linux、macOS 和 Windows 上均运行于原生系统沙箱中（Android Termux 按应用权限运行），配合 Workspace Trust、`/permissions` 一键预设，以及受信仓库中按需授予的[单次额外权限](docs/sandbox.md#additional-sandbox-permissions)。

登录凭据、IM 密钥和已配对主机令牌会自动通过系统钥匙串加密保护（无头服务端亦支持独立密钥），多人共享会话还会自动对敏感输出脱敏。

![跑 Shell 命令前先弹出权限确认，放行后在系统沙箱里安全执行。](assets/screenshots/tui-permissions.gif)

_[系统沙箱与权限](docs/sandbox.md) · [凭据加密与隐私保护](docs/server.md)_

### 06 · 浏览器自动化与桌面控制（Computer Use）

当终端还不够用时，为视觉模型提供可控的「眼睛和手」。Computer Use 让模型查看并操作已授权的 macOS、Windows 和 Linux 桌面；托管浏览器则直接驱动 Chromium 和 Firefox 检查页面、截图并验证界面改动。

![托管 Chromium 和 Firefox 浏览器控制，以及 macOS、Windows 和 Linux 上按授权范围访问桌面的架构图。](assets/diagrams/browser-computer-use.svg)

_[托管浏览器](docs/browser.md) · [Computer Use](docs/computer-use.md) · [设计文档](docs/computer-use-design.md)_

### 07 · 45+ 模型供应商、原生 LSP 与 MCP 开箱即用

用 `/login` 和 `/model` 随时切换 45+ 家内置供应商、11 种流式协议和 10 种一键 OAuth 登录，或在 `models.json` 里接入本地与自定义接口。内置 Rust、C/C++、TypeScript/JavaScript、Python、Go 与 Lua 的 LSP 预设，开箱提供代码跳转和编译诊断，并可随时通过 `/mcp` 管理本地和远程 MCP 服务。

![用 /login 打开供应商列表，配 API Key 或一键 OAuth 登录，已连上的账号一目了然。](assets/screenshots/tui-login-providers.png)

_[LSP](docs/lsp.md) · [MCP](docs/mcp.md)_

### 08 · 多机协同、远程直连与聊天 IM 桥接

把重编译和 GPU 任务留在工作站，走到哪都能实时接手。不重启即可打开 `/remote`，局域网一键配对，跨网自动走 Relay 或直连 P2P；用 `/host` 切换主机，用 `/host-task` 跨机派活。

更习惯在聊天软件里发消息？敲 `/im` 几步即可接入后台常驻的 **Telegram**、**Discord**、**飞书 / Lark** 和 **企业微信**机器人，支持团队群聊，关掉终端也持续在线。

![跟着 /im 向导测通聊天机器人，用一次性配对码就能连上手机聊天端。](assets/screenshots/tui-im-wizard.png)

_[服务端](docs/server.md) · [远程设备与 P2P](docs/remote-devices.md) · [聊天 IM 桥接](docs/im.md)_

### 09 · 脚本化 CLI、编辑器接入与离线搜索

同一套运行时既能管道单次问答（`-p`）、输出结构化事件流（`--mode json`），也能跑常驻双向 RPC（`--mode rpc`）。用 `vanora --mode acp` 直接接入 Zed 等编辑器（[编辑器接入文档](docs/acp.md)），或用 `vanora --mode mcp` 对外提供 MCP 服务（[对外 MCP 文档](docs/mcp.md#expose-vanora-as-an-mcp-server)）。所有对话都支持离线搜索（`vanora search`）、导出 HTML（`/export`）和脱敏链接分享（`/share`）。

![在终端命令行里直接调用 Vanora：检查沙箱、管道问答（-p）、JSON/RPC 输出和离线历史搜索。](assets/screenshots/cli-json-rpc-sandbox.png)

_[JSON 模式、RPC 与会话](docs/json-mode.md) · [会话分享与导出](docs/session-sharing.md)_

### 10 · 自由扩展，适配你的工作流

日常定制可以直接写 `AGENTS.md`、Prompt 模板、Skills、子 Agent 或换套主题；想要更深度的扩展，可以编写沙箱隔离的 WebAssembly 插件、基于 Teahouse 的交互式终端弹窗，或运行独立的 Rust IM 通道适配器。

![用 Teahouse 做的交互式终端弹窗插件，能直接读取当前会话并筛选查看详情。](assets/screenshots/tui-plugin-demo.png)

_[Wasm 插件](docs/plugins.md) · [TUI 插件](docs/tui-plugins.md) · [Teahouse TUI SDK](docs/tui-sdk.md) · [示例](examples/)_

## 一套共享 Rust 运行时，_驱动所有入口_。

根 Cargo 工作区包含五个成员：`vanora`（CLI 主程序，默认启用 `vanora-tui`）、`vanora-core`（共享运行时、Session Service、HTTP/WebSocket 服务端、凭据加密保险库与 IM 桥接）、`vanora-datachannel`（P2P 远程路径的 WebRTC 数据通道）、`vanora-tui` 与 `vanora-plugin-sdk`。每一场对话都运行在 **Core** 中，终端、编辑器、手机和聊天机器人统一以客户端身份接入，实时同步同一状态（[架构设计](docs/architecture.md)）。产品构建使用根目录 `Cargo.lock`、精确锁定的直接依赖版本、全链路 `ring` HTTPS/WSS TLS（仅 `vanora-datachannel` 使用内嵌 Mbed TLS 加密 P2P 路径的 DTLS 层）以及三个固定版本的 Git 子模块。[插件与适配器示例](examples/Cargo.toml) 拥有独立的工作区与锁文件。

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/diagrams/architecture-overview-dark.svg" />
  <source media="(prefers-color-scheme: light)" srcset="assets/diagrams/architecture-overview-light.svg" />
  <img src="assets/diagrams/architecture-overview-light.svg" alt="Vanora 共享运行时架构图：各前端入口通过应用运行时调度底层能力。" />
</picture>

| 分层 | 代码 |
| :--- | :--- |
| **核心运行时、保险库与 CLI** | [`vanora`](crates/vanora)（`src/cli`：无头 CLI、JSON/RPC、ACP、MCP、daemon） · [`vanora-core` 共享运行时](crates/vanora-core/src/runtime)，包含[会话记录与持久任务存储](crates/vanora-core/src/runtime/storage) · [`secret_vault.rs`](crates/vanora-core/src/secret_vault.rs) · [`protocol`](crates/vanora-core/src/protocol) |
| **终端界面** | [`vanora-tui`](crates/vanora-tui) · [Teahouse](crates/teahouse) *（子模块）* |
| **沙箱与界面控制** | `vanora-sandbox` *（子模块）* · [`browser_use`](crates/vanora-core/src/browser_use) · [`computer_use`](crates/vanora-core/src/computer_use) |
| **Core、远程 P2P 与 IM** | [`service`](crates/vanora-core/src/service) · [`server`](crates/vanora-core/src/server) · [`remote`](crates/vanora-core/src/remote) · [`vanora-datachannel`](crates/vanora-datachannel) · [`im`](crates/vanora-core/src/im) · [`examples/plugins/im-chat-behavior/`](examples/plugins/im-chat-behavior/README.md) · [`examples/channel-adapters/`](examples/channel-adapters/README.md) |
| **插件** | [`vanora-plugin-sdk`](crates/vanora-plugin-sdk) · [`wasm_host`](crates/vanora-core/src/wasm_host) · `tenon` *（子模块）* |

## 文档与开源协议

各特性完整文档位于 [`docs/`](docs/)。工作区开发规范与 CI 验证命令（`cargo fmt`、`clippy`、`test`）见 [AGENTS.md](AGENTS.md)。本项目基于 [GPL-3.0-or-later](LICENSE) 开源。

## 致谢

Vanora 的设计参考了 [Pi](https://github.com/earendil-works/pi)，并移植了部分实现。感谢 Pi 的作者和贡献者。相关代码和素材的来源及许可证原文见[第三方声明](THIRD_PARTY_NOTICES.md)。
