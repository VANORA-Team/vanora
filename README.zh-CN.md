<p align="center">
  <img src="assets/hero.svg" alt="vanora" />
</p>

<p align="center">
  <strong>用 Rust 编写的原生终端编程 Agent —— 自带系统沙箱、自由扩展、为连续开发流而生。</strong>
</p>

<p align="center">
  Language: <a href="README.md">English</a> | <strong>简体中文</strong>
</p>

<p align="center">
  <img src="https://img.shields.io/badge/Rust-Edition%202024-DEA584?style=flat&colorA=222222&logo=rust&logoColor=white" alt="Rust Edition 2024" />
  <img src="https://img.shields.io/badge/platforms-Linux%20%C2%B7%20macOS%20%C2%B7%20Windows-3B82F6?style=flat&colorA=222222" alt="Linux, macOS, Windows" />
  <img src="https://img.shields.io/badge/sandbox-Linux%20NS%20%7C%20Win%20Broker-2DD4BF?style=flat&colorA=222222" alt="OS Sandbox" />
  <img src="https://img.shields.io/badge/codemode-rquickjs-A855F7?style=flat&colorA=222222" alt="Embedded QuickJS CodeMode" />
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-GPL--3.0--or--later-58A6FF?style=flat&colorA=222222" alt="GPL-3.0-or-later License" /></a>
</p>

一套共享 Rust 运行时，统一驱动交互式 TUI、无头 CLI / JSON / RPC、多会话服务端、自托管 WebRTC 中继和聊天 IM 桥接。

**40+** 模型供应商 · **10** 种流式协议 · **13** 个 Rust crate · **系统级沙箱** · **嵌入式 `rquickjs`** · **浏览器与桌面控制** · **IM 桥接**。

## 构建与运行

```sh
git clone --recurse-submodules https://github.com/VANORA-Team/vanora.git
cd vanora
cargo build --release --locked --package vanora-cli
```

在项目目录运行 `vanora`，进入后使用 `/login`（API Key 或内置 OAuth）、`/model` 和 `/thinking`。在 Linux / Windows 从源码构建时，另需从 Sandbox 子模块编译对应平台的沙箱运行组件（[沙箱构建命令](docs/sandbox.md#building-from-source)）；Windows 首次启用沙箱运行一次 `vanora sandbox install`。

```sh
vanora                                      # 交互式 TUI
git diff | vanora -p "检查边界条件"          # 单次打印模式
vanora --mode json "总结仓库结构"            # JSONL 事件流（双向 RPC 用 --mode rpc）
vanora serve --listen 127.0.0.1:7717 --im   # 多会话服务端 + IM 桥接
```

> [!TIP]
> 本地开发暂不需要 AWS Bedrock 或 Google Vertex AI 时，可跳过默认特性加速编译：`cargo build -p vanora-cli --no-default-features`。

## 用 Rust 编写，_开箱即用_。

### 01 · Agent 干活时，你不需要停下来干等

不用盯着进度条发呆。Agent 运行期间照常写下一条草稿、发 **Steer（立即转向）** 或 **Follow-up（排队续接）**、用 `/fork` 开新标签页，或把 `/model` 和 `/thinking` 切换排到下一轮生效。临时想顺手问一句、又不想打乱主对话？用 `/btw` 即可复用当前上下文缓存，在输入框上方浮窗作答，且不写入对话历史。

![Vanora 实机运行截图：TUI 渲染 Markdown 表格，并在输入框上方通过 /btw 浮窗复用上下文缓存回答问题。](assets/screenshots/tui-workspace-btw.png)

_[临时快问（/btw）](docs/side-questions.md)_

### 02 · 持久化目标、待办与非阻塞 `ask` 表单

用 `/goal` 设定长期目标（可选 `--tokens` 预算和 `--turns` 轮次上限），Vanora 会跨轮自动续跑、检测卡死并在重启后完整恢复待办进度。需要你做决策时，模型会在输入框上方弹出多标签 `ask` 表单——默认非阻塞，你按自己的节奏填完，Agent 不会白白卡住。

![Vanora 实机运行截图：展示持久化 Goal、Plan 1/3 待办进度，以及输入框上方的双标签非阻塞 ask 提问表单。](assets/screenshots/tui-goal-ask.png)

_[目标与 TODO](docs/agent-state.md) · [用户提问](docs/ask.md)_

### 03 · 独立 Git Worktree 中的并行子 Agent

把互不干扰的任务拆给 `worker`、`explorer`、`reviewer` 并行跑在各自独立的 Git worktree 里，避免互相踩文件；也可以用嵌入式 JS `workflow` 编排多阶段流水线，或显式 `/team` 跨标签协作。随时打开 `/sidebar` 查看完整调用记录，不用等主回合结束就能转向或叫停任意子任务。

![Vanora 实机运行截图：并行派发 explorer 与 reviewer 子 Agent，并展开右侧 /sidebar 实时查看状态。](assets/screenshots/tui-subagents-sidebar.png)

_[子 Agent、工作流与团队](docs/subagents.md)_

### 04 · 嵌入式 QuickJS CodeMode，并发编排工具调用

不用为了读十个文件反复来回十轮上下文。Vanora 在进程内通过 `rquickjs` 运行模型编写的异步 JavaScript，默认屏蔽宿主机文件系统、网络与 Node API；脚本直接用 `tools.*` 并发调用内置工具和 MCP、按 BM25 检索工具、持久化分支状态，只把提炼后的精简 JSON 交回给模型。

![Vanora 实机运行截图：嵌入式 rquickjs CodeMode 并发调用 tools.read 与 tools.ls 并返回精简摘要。](assets/screenshots/tui-codemode.png)

_[嵌入式 CodeMode](docs/codemode.md)_

### 05 · 纵深系统级 Shell 沙箱与双轴权限

Agent 的 `bash` 会话与你手敲的 `!` 命令都在由 Sandbox 子模块驱动的宿主机 OS 沙箱内执行：Linux 为每条命令自动拉起全新非特权命名空间（零配置），Windows 通过受限本地账户与沙箱代理服务隔离。`--sandbox-mode` 与 `--approval-policy` 双轴独立组合，支持 `/permissions` 快捷预设与 Workspace Trust 目录信任。

![Vanora 实机运行截图：/permissions 权限预设面板，展示 Ask for approval、Approve for me、Full access 与 Read only。](assets/screenshots/tui-permissions.png)

_[系统沙箱与权限](docs/sandbox.md)_

### 06 · 托管浏览器控制与原生 Computer Use

让视觉模型直接看懂并操作真实界面。`/browser start` 为当前会话启动独立 Profile 的 Chromium（CDP）或 Firefox（WebDriver BiDi），支持 DOM 快照与视口截图；原生 Computer Use 覆盖 macOS、Windows 与 Linux 桌面，提供 `/computer preview` 实时预览、随时人工接管以及 stdio MCP 导出。

![托管 Chromium/Firefox 浏览器控制与 macOS、Windows、Linux 原生 Computer Use 架构图。](assets/diagrams/browser-computer-use.svg)

_[托管浏览器](docs/browser.md) · [Computer Use](docs/computer-use.md) · [设计文档](docs/computer-use-design.md)_

### 07 · 40+ 模型供应商、原生 LSP 与 MCP 开箱即用

用 `/login` 和 `/model` 在 40+ 内置供应商、10 种原生流式协议和 10 种内置 OAuth 登录间自由切换，也能通过 `models.json` 接入任意自定义端点。内置 6 套 LSP 预设（`rust-analyzer`、`clangd`、`tsserver`、`pyright`、`gopls`、`lua-language-server`）将语义跳转与诊断接入会话，同时支持 stdio 与 Streamable HTTP MCP 服务器。

![Vanora 实机运行截图：/login 内置账号与 OAuth 模型供应商选择列表。](assets/screenshots/tui-login-providers.png)

_[LSP](docs/lsp.md) · [MCP](docs/mcp.md)_

### 08 · 多机服务端、自托管中继与聊天 IM 桥接

把 `vanora serve` 跑在代码和算力所在的机器上，通过 `/remote` 局域网配对、`/host-task` 跨机委派校验任务，或用 `vanora relay` 经 WebRTC 连接移动端，密钥和会话记录始终留在本机。在 TUI 里输入 `/im`，按 6 步向导即可接入 **Telegram**、**Discord**、**飞书 / Lark** 与 **企业微信**。

![Vanora 实机运行截图：/im 6 步聊天桥接配置向导，支持 Telegram、Discord、飞书、Lark 与企业微信。](assets/screenshots/tui-im-wizard.png)

_[服务端与中继](docs/server.md) · [聊天 IM 桥接](docs/im.md)_

### 09 · 无头 CLI、JSON / RPC 与无损会话树

同一套 `AgentSession` 运行时同时支撑单次 `-p` 打印模式、结构化 `--mode json` 事件流以及常驻双向 `--mode rpc` 子进程。所有对话以版本化追加式 JSONL 树落盘，随时原地切分支（`/tree`）、新标签克隆（`/fork`）、离线搜索（`vanora search`）或导出 HTML 归档。

用 `/undo` 撤销一轮对话及其快照中的工作区改动，用 `/redo` 一次恢复已撤销的整段历史。[撤销与重做](docs/json-mode.md#undo-and-redo)

![Vanora 实机命令行输出截图：依次执行 vanora --version、vanora sandbox status、-p 打印、--mode json、--mode rpc 与 vanora search。](assets/screenshots/cli-json-rpc-sandbox.png)

_[JSON 模式、RPC 与会话](docs/json-mode.md)_

### 10 · 自由扩展，不碰天花板

通过 `AGENTS.md`、Prompt 模板、Skills、TOML 子 Agent 和 TUI 主题定制工作流，也可以基于同一套底层原语开发带哈希校验的 QuickJS/进程插件、交互式 `vanora-tui-sdk` 前端弹窗插件以及自定义 Rust IM 通道适配器。

![Vanora 实机运行截图：通过 vanora-tui-sdk 加载运行的 /plugin-demo JavaScript 前端插件弹窗。](assets/screenshots/tui-plugin-demo.png)

_[TUI 插件](docs/tui-plugins.md) · [TUI SDK](docs/tui-sdk.md) · [示例](examples/)_

## 一套 Rust 运行时，_驱动所有入口_。

全部 13 个 crate（`11` 个工作区成员 + `2` 个子模块）采用精确 `=` 版本锁定、纯 `ring` TLS 栈与 `--locked` CI 构建，让 TUI、CLI、服务端、中继与 IM 桥接都作为 `vanora-core` 之上的轻薄前端运行。

![Vanora Rust 共享运行时架构图：所有前端经由 vanora-core 统一调度底层能力。](assets/diagrams/architecture-overview.svg)

| 分层 | Crate |
| :--- | :--- |
| **核心运行时与 CLI** | [`vanora-cli`](crates/vanora-cli) · [`vanora-core`](crates/vanora-core) · [`vanora-session`](crates/vanora-session) · [`vanora-protocol`](crates/vanora-protocol) · [`vanora-durable`](crates/vanora-durable) |
| **终端界面** | [`vanora-tui`](crates/vanora-tui) · `vanora-tui-sdk` *（子模块）* |
| **沙箱与界面控制** | `vanora-sandbox` *（子模块）* · [`vanora-browser`](crates/vanora-browser) · [`vanora-computer-use`](crates/vanora-computer-use) |
| **服务端、客户端与 IM** | [`vanora-server`](crates/vanora-server) · [`vanora-client`](crates/vanora-client) · [`vanora-im`](crates/vanora-im) · [`examples/plugins/im/`](examples/plugins/im/README.md) |

## 文档与开源协议

各特性完整文档位于 [`docs/`](docs/)。工作区开发规范与 CI 验证命令（`cargo fmt`、`clippy`、`test`）见 [AGENTS.md](AGENTS.md)。本项目基于 [GPL-3.0-or-later](LICENSE) 开源。
