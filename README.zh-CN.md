<p align="center">
  <img src="assets/hero.svg" alt="vanora" />
</p>

<p align="center">
  <strong>原生 Rust 终端编程 Agent：内置系统级沙箱、多 Agent 协作、嵌入式 CodeMode、浏览器与桌面控制、多机服务和 IM 桥接。</strong>
</p>

<p align="center">
  Language: <a href="README.md">English</a> | <strong>简体中文</strong>
</p>

<p align="center">
  <img src="https://img.shields.io/badge/Rust-Edition%202024-DEA584?style=flat&colorA=222222&logo=rust&logoColor=white" alt="Rust Edition 2024" />
  <img src="https://img.shields.io/badge/platforms-Linux%20%C2%B7%20macOS%20%C2%B7%20Windows-3B82F6?style=flat&colorA=222222" alt="Linux, macOS, Windows" />
  <img src="https://img.shields.io/badge/sandbox-Linux%20NS%20%7C%20Win%20Broker-2DD4BF?style=flat&colorA=222222" alt="OS Sandbox" />
  <img src="https://img.shields.io/badge/codemode-rquickjs-A855F7?style=flat&colorA=222222" alt="Embedded QuickJS CodeMode" />
  <img src="https://img.shields.io/badge/MCP%20%26%20LSP-Native-3FB950?style=flat&colorA=222222" alt="Native MCP and LSP" />
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-GPL--3.0--or--later-58A6FF?style=flat&colorA=222222" alt="GPL-3.0-or-later License" /></a>
</p>

**Vanora** 是用 Rust 编写的原生编程 Agent。所有前端共用同一套核心运行时（`vanora-core`），统一驱动交互式 `ratatui` 终端界面、无头 CLI / JSON / RPC、多会话 HTTP(S)/WebSocket 服务端、自托管 WebRTC 移动中继以及聊天 IM 桥接。

**40+** 内置模型供应商 · **10** 种原生流式协议 · **13** 个 crate（`11` 个工作区成员 + `2` 个子模块）· **系统级 Shell 沙箱** · **嵌入式 `rquickjs`** CodeMode · **托管浏览器与桌面控制** · **Telegram / Discord / 飞书 / 企业微信**。

![Vanora Rust 共享运行时架构图：前端（TUI、无头 CLI、Server、IM 桥接与 Relay）经由 vanora-core 统一调度系统沙箱、嵌入式 QuickJS CodeMode、托管浏览器、原生 Computer Use、LSP 与 MCP。](assets/diagrams/architecture-overview.svg)

---

## 构建与安装

Vanora 是 Rust Edition 2024 工作区，包含两个锁定的 Git 子模块（`crates/vanora-sandbox` 负责系统级 Shell 沙箱，`crates/vanora-tui-sdk` 提供 TUI 运行时和前端插件能力），构建前需初始化子模块：

```sh
git clone --recurse-submodules https://github.com/VANORA-Team/vanora.git
cd vanora

# 如果已克隆仓库但未拉取子模块：
git submodule update --init --recursive

# 构建 Release 可执行文件（包含 vanora 及对应平台的沙箱辅助程序）
cargo build --release --locked --package vanora-cli
```

> [!TIP]
> 本地开发如果暂不需要 AWS Bedrock 或 Google Vertex AI，可以跳过默认特性以大幅缩短编译时间：
> ```sh
> cargo build -p vanora-cli --no-default-features
> ```

**Release 构建与 CI 产物（`.github/workflows/ci.yml`）：**

| 平台 | 目标架构 | 打包可执行文件 |
| :--- | :--- | :--- |
| **Linux** | `x86_64`、`aarch64`、`loongarch64`、`riscv64gc` | `vanora`、`linux-sandbox-runner` |
| **Windows** | `x86_64-pc-windows-msvc` | `vanora.exe`、`sandbox-broker.exe`、`sandbox-runner.exe`、`sandbox-provisioner.exe` |
| **macOS** | `aarch64-apple-darwin`、`x86_64-apple-darwin` | `vanora`、已签名的 `VanoraDesktop.app` |

**首次启动：**

```sh
cd /path/to/your/project
vanora
```

在 Windows 上，首次使用沙箱可运行一次 `vanora sandbox install`（触发一次 UAC 授权）来配置隔离账户和代理服务。进入 TUI 后，使用 `/login` 填 API Key 或走 OAuth 登录，`/model` 选模型，`/thinking` 调推理强度（`off`、`minimal`、`low`、`medium`、`high`、`xhigh`、`max`），随时运行 `vanora update --models` 更新模型目录。

---

## 核心能力

### 01 · 原生 Rust TUI，干活时也能随时操作

基于 `ratatui`、`crossterm` 和 [`vanora-tui-sdk`](docs/tui-sdk.md) 构建的多标签、多主机终端界面，Agent 运行期间你不需要停下来干等：

![Vanora 实机运行截图：TUI 读取 Cargo.toml 与 crates/ 渲染 Markdown 表格，并在底部状态栏上方以 /btw 旁路卡片复用 Prompt Cache 回答 TLS 问题。](assets/screenshots/tui-workspace-btw.png)

- **运行中不阻塞：** 继续写下一条草稿、发 **Steer（立即转向）** 或 **Follow-up（排队续接）**，实时查看当前轮次计数与流式上下文占用；`/session`、`/todos`、`/goal`、`/fork`（新标签页分叉）、`/search`（`Ctrl+Shift+H` 搜历史）在运行期间全部可用，`/model` 与 `/thinking` 的切换会自动排到下一轮生效。
- **旁路快问（`/btw`）：** 想顺手问个问题但不想污染主对话？`/btw` 会复用当前会话的 Prompt Cache，结果浮在输入框上方，不写入对话上下文；单独输 `/btw` 可回看历史旁路问答。_[旁路问答文档](docs/side-questions.md)_
- **结构化 `ask` 提问表单：** 模型一次最多发 8 个关联问题（支持单选、多选和自由输入），默认**非阻塞**（模型边干活你边答），关键节点可切**阻塞**等待确认。_[用户提问文档](docs/ask.md)_
- **持久化目标与待办（`/goal`、`/todos`、`Alt+O`）：** 为会话设定长期目标，支持 `--tokens` 预算和 `--turns` 轮次上限；活跃目标会自动续跑、检测卡死与额度限制，重启恢复后状态不丢。_[目标与 TODO 文档](docs/agent-state.md)_
- **富文本渲染与 HTML 原型预览：** 终端内直接渲染 Markdown、代码高亮、LaTeX、Mermaid 图表、内联图片（`/image`）与明暗主题（`/theme`）；模型生成独立交互式 HTML 原型后，点开卡片即可在本机浏览器预览。_[HTML 原型预览](docs/server.md#preview-an-html-prototype)_

![Vanora 实机运行截图：展示持久化 Goal、内联 Plan 1/3 待办进度条，以及停靠在输入框上方的双标签非阻塞 ask 提问表单（Backoff 与 Checks）。](assets/screenshots/tui-goal-ask.png)

---

### 02 · 子 Agent、Git Worktree 隔离、工作流与团队协作

并行拆分任务互不踩文件、用脚本编排多阶段流水线，或者让多个独立会话组成协作团队：

![Vanora 实机运行截图：并行派发 explorer 与 reviewer 子 Agent，并在右侧打开 /sidebar 实时查看已完成的批量子 Agent 状态与快捷操作。](assets/screenshots/tui-subagents-sidebar.png)

| 内置角色 / 机制 | 职责与隔离方式 | 配置与工具 |
| :--- | :--- | :--- |
| **`default` / `worker`** | 在独立 Git worktree 中实施代码修改与测试（默认 `isolation = "worktree"`） | `agent`（单任务、并行 `tasks`、顺序 `chain`）、`agent_workspaces` |
| **`explorer`** | 只读代码库调研（仅当工具白名单为纯只读工具时允许 `isolation = "none"`） | `read`、`grep`、`find`、`ls`、`lsp`、`lsp_diagnostics`、`web_fetch`、`web_search` |
| **`reviewer`** | 审查 Diff 与代码缺陷，支持按 JSON `schema` 返回结构化结果 | 在 `~/.vanora/agents/*.toml` 或 `.vanora/agents/*.toml` 自定义角色 |
| **`workflow`** | 用嵌入式 JS 编排多阶段子 Agent（`agent()`、`parallel()`、`pipeline()`、`phase()`），支持 `@options` 超时 | `workflow`（`status`、`result`、`cancel`）、`task_list`、`task_get`、`task_stop` |
| **Team 会话** | 显式加入（`/team join [name]`）的跨标签/跨仓库协作，带独立共享任务板与邮箱；未加入前彼此不可见 | `team_session_list`、`team_task_create`/`claim`/`update`/`list`、`send_message` |

用 `/sidebar` 打开右侧实时边栏（或 `/tasks` 全屏页），即可实时查看所有子 Agent、Workflow 和团队成员状态，按 `Enter` 钻看完整工具调用与思考记录，无需等主会话回合结束就能立即发转向（`s`）、追加（`f`）或中止。_[子 Agent 与团队文档](docs/subagents.md)_

---

### 03 · 嵌入式 QuickJS CodeMode 与纵深系统级沙箱

Vanora 将进程内脚本沙箱（`rquickjs`）与操作系统级 Shell 沙箱（`crates/vanora-sandbox`）组合为双层防护，配合双轴权限策略和目录级工作区信任（Workspace Trust）：

![Vanora 实机运行截图：嵌入式 rquickjs CodeMode 脚本在 0.0 秒内并发调用 tools.read 与 tools.ls 并返回精简 JSON 摘要。](assets/screenshots/tui-codemode.png)

- **嵌入式 `rquickjs` CodeMode（`codemode`）：** 在进程内运行模型编写的异步 JS，**屏蔽** `std`/`os`、Node API、模块加载器、定时器、`WebAssembly` 以及宿主机文件系统和网络（默认 256 MiB 堆 / 512 KiB 栈限制）。脚本可通过 `tools.*` 并发调用内置工具和 MCP、用 BM25 检索工具（`ALL_TOOLS`、`searchTools()`、`describeTool()`）、按分支读写键值存储（`store()` / `load()`）、调用 `models.classify()` / `models.generateImages()`，并支持 Tokio 后台异步单元（`yield_time_ms`、`codemode_wait`、`codemode_terminate`）。_[CodeMode 文档](docs/codemode.md)_
- **系统级 Shell 沙箱（`crates/vanora-sandbox`）：** 同时限制 Agent 的 `bash`/`process` 命令以及用户手动输入的 `!` 命令：
  - **Linux：** 随主程序附带 `linux-sandbox-runner`，每条命令自动在全新的非特权命名空间中隔离执行，无需安装配置。
  - **Windows：** 通过独立受限本地账户与 `sandbox-broker` 代理服务管控登录、文件 ACL、防火墙规则、桌面与 Job 对象，提供 `vanora sandbox [status|install|upgrade|reinstall|uninstall|sync|suggest|trust]` 全套运维命令。
- **双轴权限与工作区信任：** `--sandbox-mode`（`read-only`、`workspace-write`、`danger-full-access`）与 `--approval-policy`（`on-request`、`untrusted`、`never`、`granular:...`）两个维度独立组合，也可直接选用预设（`ask-for-approval`、`approve-for-me`、`full-access`、`read-only`）。支持 `--auto-review` 在弹审批前自动评估越界调用、单次/会话/命令前缀放行、`~/.vanora/permissions.json` 常驻规则以及 `vanora workspace-trust` 目录信任管理。_[系统沙箱与权限文档](docs/sandbox.md)_

![Vanora 实机运行截图：/permissions 权限预设面板，展示 Ask for approval、Approve for me、Full access 与 Read only 策略。](assets/screenshots/tui-permissions.png)

---

### 04 · 托管浏览器控制与原生 Computer Use

让具备视觉能力的模型直接验证网页交互和原生桌面应用界面：

![Vanora 视觉验证与 UI 自动化架构图：左侧为会话级 Chromium CDP 与 Firefox WebDriver BiDi 托管浏览器，右侧为 macOS、Windows、Linux 原生 Computer Use 捕获控制、TUI 实时接管与 MCP stdio 导出。](assets/diagrams/browser-computer-use.svg)

- **托管浏览器（`vanora-browser`）：** 在 TUI 中用 `/browser start chromium`（私有管道 Chrome DevTools Protocol）或 `/browser start firefox --headless`（托管 `geckodriver` + WebDriver BiDi）拉起会话专属浏览器。独立临时 Profile 隔离 Cookie 与标签页，支持标签管理、DOM 快照、按元素引用点击/输入、滚动以及直接把视口截图送给视觉模型，会话退出自动回收进程。_[托管浏览器文档](docs/browser.md)_
- **原生桌面控制（`vanora-computer-use`）：** 跨平台观察和操作测试桌面或用户共享的窗口/显示器——**macOS**（ScreenCaptureKit 系统共享选择器 + 签名 `VanoraDesktop.app`）、**Windows**（Windows Graphics Capture + Session 0 服务命名管道监听 `vanora computer-use listen`）、**Linux**（X11 / Wayland Portal + AT-SPI 无障碍树）。
- **TUI 实时预览、人工接管与 MCP 导出：** 用 `/computer preview` 在真彩终端里实时监看画面，随时暂停接管（`/computer pause` / `P`、`/computer resume` / `R`、`/computer stop` / `S`，立即释放按键），也能用 `vanora computer-use mcp --workspace /path --environment <name>` 将测试桌面作为标准 MCP stdio 服务暴露给其他客户端。_[Computer Use 指南](docs/computer-use.md) · [设计文档](docs/computer-use-design.md)_

---

### 05 · 原生 LSP、MCP 与 40+ 模型供应商

![Vanora 实机运行截图：/login 内置账号与 OAuth 供应商选择列表，涵盖 Anthropic、GitHub Copilot、Kimi For Coding、Meta、OpenAI、OpenAI Codex、OpenRouter、Radius、Vanora API 与 xAI。](assets/screenshots/tui-login-providers.png)

- **语言服务器协议（`lsp`、`lsp_diagnostics`）：** 按工作区按需懒启动只读语义分析工具（`definition`、`references`、`hover`、`document_symbols`、`workspace_symbols` 以及单/多文件诊断），内置 6 套预设——**`rust-analyzer`**、**`clangd`**、**`typescript-language-server`**、**`pyright`**、**`gopls`**、**`lua-language-server`**，支持 `~/.vanora/lsp.json` 自定义及 `.vanora/lsp.json` 安全覆盖。_[LSP 文档](docs/lsp.md)_
- **Model Context Protocol（`~/.vanora/mcp.json`、`.vanora/mcp.json`）：** 同时支持 `stdio` 和 Streamable HTTP（带 `Last-Event-ID` SSE 断线重连、`Mcp-Session-Id` 协商、`auth.provider` 复用并自动刷新 OAuth 凭据、MCP Resources 读写），提供 `codemode`（默认）、`deferred`（配合 BM25 `tool_search` 按需加载）、`direct`、`hidden` 四种工具暴露模式。_[MCP 文档](docs/mcp.md)_
- **40+ 内置供应商与 10 种原生流式协议：** 涵盖 Anthropic、OpenAI、OpenAI Codex、Azure OpenAI、Google Gemini、Google Vertex AI、Amazon Bedrock、DeepSeek、通义千问 Token Plan、Kimi For Coding、MiniMax、Moonshot AI、智谱 Z.AI、小米、蚂蚁百灵、Mistral、Groq、Cerebras、xAI、Meta、OpenRouter、GitHub Copilot、Fireworks、Together、Baseten、NVIDIA、Cloudflare Workers AI / AI Gateway、Hugging Face、Vercel AI Gateway、OpenCode、Radius、TypeSafe、Vanora API 等，并可通过 `models.json` 接入任意自定义端点。内置 10 种交互式 OAuth 登录流程，同时支持 API Key、AWS SSO/Profile 与 Google ADC。

---

### 06 · 服务端模式、多主机委派、自托管中继与聊天 IM 桥接

把算力和执行留在你掌控的机器上，模型密钥与会话记录始终留在本机，同时从多台电脑、手机或聊天软件接入：

![Vanora 实机运行截图：/im 6 步聊天桥接配置向导，支持 Telegram、Discord、飞书、Lark 与企业微信（WeCom）。](assets/screenshots/tui-im-wizard.png)

- **多会话服务端（`vanora serve`）：** 单个常驻异步 Rust 进程（`axum` + `ring` TLS），通过 HTTP(S) 与 WebSocket（`vanora-protocol`）承载多路 `AgentSession` Worker，支持 `full` / `view` 访问授权、后台守护发现（`--daemon-file`）以及可崩溃恢复的事务性持久任务（`vanora-durable`）。
- **多主机 TUI 与可验证任务委派：** 用 `/remote` 通过局域网 mDNS / 二维码和证书固定配对其他电脑（`vanora remote-control`），用 `/host` 浏览远端目录、对比算力容量和管理远端凭据，通过 `/host-task` 将校验过指纹的工作区快照委派给远端主机执行并在本地实时审批交互。_[服务端与多主机文档](docs/server.md)_
- **自托管中继（`vanora relay`）：** 通过自建信令服务以 WebRTC 连接移动端，由本机 RPC Worker 直接执行会话，API Key 与完整会话记录不离开宿主机。_[Relay 配置](docs/server.md#connect-a-self-hosted-vanora-relay)_
- **聊天 IM 桥接（`vanora serve --im` / `vanora im` / `/im`）：** 支持从 **Telegram**、**Discord**、**飞书 / Lark** 和 **企业微信（WeCom）** 驱动服务端会话。在 TUI 里输入 `/im` 即可按 6 步向导完成建机器人、验凭据、6 位配对码绑定和配置保存；支持流式编辑回复、审批/提问按钮、SQLite 持久投递队列以及 Rust 通道插件 SDK（`vanora_im::channel`）。_[IM 桥接文档](docs/im.md) · [IM 插件示例](examples/plugins/im/README.md)_

```sh
# 同时启动 HTTP/WebSocket 服务端和聊天 IM 桥接
vanora serve --listen 127.0.0.1:7717 --im

# 启动本地 TUI 并直接连到已配对远端主机的指定工作区
vanora --host build --workspace /srv/projects/engine

# 通过自托管中继把工作区共享给移动端
vanora relay --workspace /path/to/project --signal-url wss://relay.example/v1/signal
```

---

### 07 · 无头 CLI、JSON 事件流、JSONL RPC 与无损会话树

所有本地运行模式共用同一套 `AgentSession` 引擎和版本化追加式 JSONL 存储（`~/.vanora/sessions/`）：

![Vanora 实机命令行输出截图：依次执行 vanora --version、通过 Linux 命名空间检查的 vanora sandbox status、单次 -p 打印、--mode json 事件流、--mode rpc get_state 与离线 vanora search。](assets/screenshots/cli-json-rpc-sandbox.png)

```sh
# 单次打印模式（管道输入或重定向输出时也会自动进入文本模式）
git diff | vanora -p "检查这些改动有没有边界条件问题"

# 单次结构化 JSONL 事件流
vanora --mode json --provider anthropic --model '<model-id>' "总结仓库各个 crate 的职责" > events.jsonl

# 常驻双向 JSONL RPC 子进程（支持 prompt、steer、follow-up、交互回复及实时 computer_use 控制）
vanora --mode rpc

# 离线浏览、搜索、续接或导出历史会话（无需模型 API Key）
vanora --list-sessions --tool-dir .
vanora search "retry policy" --tool-dir .
vanora --continue --print "总结一下上次做到哪里了"
vanora --export <SESSION_ID> transcript.html
```

会话历史永不覆盖：在 `/tree` 中回到任意节点原地切分支，用 `/fork` 在新标签页克隆会话，用 `/compact` 压缩长上下文，用 `vanora search` / `/search`（`Ctrl+Shift+H`）或本地 `session_search` 工具跨会话检索，用 `/find`（`Ctrl+F`）在当前会话内高亮查找。_[JSON 模式、RPC 与会话文档](docs/json-mode.md)_

---

### 08 · 插件与扩展体系

![Vanora 实机运行截图：通过 vanora-tui-sdk 加载运行的 /plugin-demo JavaScript 前端插件弹窗，支持实时筛选与会话数据展示。](assets/screenshots/tui-plugin-demo.png)

| 需求 | 扩展方式 | 路径 / 文档 |
| :--- | :--- | :--- |
| 仓库级长期规则与开发约定 | **`AGENTS.md`** 上下文文件 | 仓库根目录（受 Workspace Trust 保护） |
| 常用 `/` 提示词复用 | **Prompt Templates** | [`examples/prompts/`](examples/prompts/) |
| 按需加载的领域工作流 | **Skills** | `settings.json` / 工作区配置 |
| 自定义子 Agent 角色与权限 | **TOML 子 Agent 定义** | `~/.vanora/agents/*.toml` · `.vanora/agents/*.toml`（[子 Agent 文档](docs/subagents.md)） |
| 自定义终端配色方案 | **TUI 主题** | [`crates/vanora-tui/themes/`](crates/vanora-tui/themes/)（`/theme`） |
| 自定义后端工具、命令与钩子 | **QuickJS / 独立进程插件**（`plugin.json` 权限清单 + 哈希信任） | [`examples/plugins/grill-me/`](examples/plugins/grill-me/README.md)（`--plugin`、`/trust`、`/reload`） |
| 交互式 TUI 弹窗与面板 | **TUI 前端插件**（`vanora-tui-sdk`） | [TUI 插件](docs/tui-plugins.md) · [TUI SDK](docs/tui-sdk.md) |
| 接入新的聊天平台 | **IM 通道插件**（`vanora_im::channel` JSONL SDK） | [`examples/plugins/im/`](examples/plugins/im/README.md)（[IM 文档](docs/im.md)） |

---

## 工作区架构

| Crate / 目录 | 职责 |
| :--- | :--- |
| [`crates/vanora-cli`](crates/vanora-cli) | `vanora` 主程序（TUI、`-p`、`--mode json`/`rpc`、`serve`、`im`、`channel`、`sandbox`、`search`、`relay`、`remote-control`、`workspace-trust`、`computer-use`、`update`）及各平台沙箱辅助程序 |
| [`crates/vanora-core`](crates/vanora-core) | 共享运行时：`AgentSession`、40+ 模型供应商与 10 种原生协议、内置工具、权限、系统沙箱胶水、嵌入式 `rquickjs` CodeMode 与工作流、子 Agent/团队、目标/TODO、MCP、LSP、HTML 预览、插件系统 |
| [`crates/vanora-tui`](crates/vanora-tui) | 基于 `ratatui` + `crossterm` 的终端界面、主题、Markdown/LaTeX/Mermaid 渲染、多主机标签页、侧边栏、`/btw` 与 `ask` 表单 |
| `crates/vanora-tui-sdk` *（子模块）* | 独立 Rust TUI SDK 与 v1 JavaScript 前端插件运行时（[文档](docs/tui-sdk.md)） |
| `crates/vanora-sandbox` *（子模块）* | `agent-sandbox` 宿主机级 Shell 沙箱库及 Linux/Windows 执行器（[文档](docs/sandbox.md)） |
| [`crates/vanora-browser`](crates/vanora-browser) | 托管 Chromium（CDP）与 Firefox（WebDriver BiDi）浏览器自动化（[文档](docs/browser.md)） |
| [`crates/vanora-computer-use`](crates/vanora-computer-use) | macOS、Windows、Linux（X11/Wayland）原生桌面捕获、无障碍信息与输入控制（[文档](docs/computer-use.md)） |
| [`crates/vanora-server`](crates/vanora-server) | 常驻 HTTP(S)/WebSocket 服务端、会话 Worker、局域网配对、主机任务委派与持久运行（[文档](docs/server.md)） |
| [`crates/vanora-client`](crates/vanora-client) | 面向 `vanora-server` 的鉴权 HTTP/WebSocket 客户端（`rustls` + `ring`），供远程 TUI 和其他前端使用 |
| [`crates/vanora-protocol`](crates/vanora-protocol) | 各 crate 共享的 LF 分隔 JSONL RPC、WebSocket、浏览器与鉴权类型协议 |
| [`crates/vanora-session`](crates/vanora-session) | 版本化追加式 JSONL 会话存储、分支树、检索与 HTML 导出 |
| [`crates/vanora-durable`](crates/vanora-durable) | 事务性持久化对话、任务提交与可恢复状态机引擎 |
| [`crates/vanora-im`](crates/vanora-im) | 平台无关的 IM 桥接（`vanora im` / `vanora serve --im`）与 Rust 通道适配器 SDK（[文档](docs/im.md)） |
| [`examples/plugins/im/`](examples/plugins/im/README.md) | Telegram、Discord、飞书/Lark、企业微信参考通道插件 crate |

---

## 安全与供应链加固

- **精确依赖锁定：** 根目录 [`Cargo.toml`](Cargo.toml) 中所有依赖均以 `=` 锁定精确版本，提交 `Cargo.lock`，CI 全程 `--locked` 构建与测试。
- **纯 `ring` TLS 栈：** `rustls` 仅链接 `ring`；AWS Bedrock 与 Google Vertex SDK 均关闭默认特性，避免引入其他 TLS 实现。
- **分层信任边界：** Workspace Trust 控制仓库级配置加载；项目插件走哈希锁定信任（`/trust`）；项目 MCP 覆盖受会话权限策略把关；Linux / Windows 均提供系统级 Shell 沙箱隔离。
- **凭据防泄漏扫描：** 仓库配置 `.gitleaks.toml` 规则扫描敏感凭据。

---

## 本地开发与验证

以下命令与 CI（`.github/workflows/ci.yml`）完全一致：

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo build --release --locked --package vanora-cli
```

快速开发编译（跳过 AWS/Google SDK）与定向测试：

```sh
cargo build -p vanora-cli --no-default-features
cargo test -p vanora-core <test_name>
cargo test -p vanora-tui perf_bench -- --ignored --nocapture --test-threads=1
```

---

## 文档索引

所有按特性拆分的详细文档均在 [`docs/`](docs/) 目录下：

- **交互体验**：[目标与 TODO](docs/agent-state.md) · [用户提问（`ask`）](docs/ask.md) · [旁路问答（`/btw`）](docs/side-questions.md)
- **并发与沙箱**：[子 Agent、工作流与团队](docs/subagents.md) · [嵌入式 CodeMode](docs/codemode.md) · [系统沙箱与权限](docs/sandbox.md)
- **浏览器与桌面**：[托管浏览器](docs/browser.md) · [Computer Use 指南](docs/computer-use.md) · [Computer Use 设计](docs/computer-use-design.md)
- **协议与工具**：[语言服务器（LSP）](docs/lsp.md) · [MCP 服务器](docs/mcp.md) · [JSON 模式、RPC 与会话](docs/json-mode.md)
- **远程与聊天**：[服务端、多主机与 Relay](docs/server.md) · [聊天 IM 桥接](docs/im.md)
- **扩展开发**：[TUI 插件](docs/tui-plugins.md) · [Vanora TUI SDK](docs/tui-sdk.md)

## 参与贡献与开源协议

工作区开发约定与编辑规范见 [AGENTS.md](AGENTS.md)。本项目采用 [GPL-3.0-or-later 协议](LICENSE)开源。
