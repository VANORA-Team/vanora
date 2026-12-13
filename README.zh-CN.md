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
  <img src="https://img.shields.io/badge/platforms-Linux%20%C2%B7%20macOS%20%C2%B7%20Windows%20%C2%B7%20Termux-3B82F6?style=flat&colorA=222222" alt="Linux、macOS、Windows、Termux" />
  <img src="https://img.shields.io/badge/sandbox-Bubblewrap%20%7C%20Seatbelt%20%7C%20MXC-2DD4BF?style=flat&colorA=222222" alt="OS Sandbox" />
  <img src="https://img.shields.io/badge/codemode-rquickjs-A855F7?style=flat&colorA=222222" alt="Embedded QuickJS CodeMode" />
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-GPL--3.0--or--later-58A6FF?style=flat&colorA=222222" alt="GPL-3.0-or-later License" /></a>
</p>

一套共享 Rust 运行时，统一驱动交互式 TUI、脚本化 CLI / JSON / RPC、多会话服务端、WebRTC 远程中继和聊天 IM 桥接。

**40+** 模型供应商 · **10** 种流式协议 · **系统级沙箱** · **嵌入式 JS CodeMode** · **浏览器与桌面控制** · **IM 桥接**。

## 构建与运行

构建使用当前 stable Rust。Rustup 跟随 `rust-toolchain.toml` 选择的 stable channel。
三个子模块均公开。已有检出可运行 `git submodule update --init --recursive` 初始化子模块。

```sh
git clone --recurse-submodules https://github.com/VANORA-Team/vanora.git
cd vanora
cargo build --release --locked -p vanora --bin vanora
```

只构建无头 CLI 和服务端可运行 `cargo build --locked -p vanora --no-default-features`。单独构建核心库可运行 `cargo build --locked -p vanora-core`。

Linux 需要安装系统的 `bubblewrap` 包。macOS 使用系统自带的 Seatbelt。[受支持的 Windows 11](docs/sandbox.md#windows-installation) 上，`vanora.exe` 已集成 Microsoft MXC。详见[沙箱构建说明](docs/sandbox.md#building-from-source)。

Android 设备可下载 [Termux 的 ARM64、x86-64 或通用包](docs/termux.md)，也可从源码编译。

在项目目录运行 `vanora`，进入后使用 `/login`（API Key 或内置 OAuth）、`/model` 和 `/thinking`。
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

Agent 工作时，按 **Enter** 或用 `/steer` 调整当前任务。Vanora 会中断正在生成的回复，带上补充消息重新请求模型。如果工具正在执行，会先等它完成。要等当前任务完成后再处理新消息，用 `/follow-up` 或按 **Alt+Enter**（Windows 和 WSL 下为 **Ctrl+Q**）。

也可以用 `/fork` 开新标签页，或把 `/model` 和 `/thinking` 切换排到下一轮生效。临时想顺手问一句、又不想打乱主对话？敲 `/btw` 就能在浮窗里直接问，复用当前上下文缓存，也不写入对话历史。

![Agent 干活时用 /btw 浮窗顺手提问，不打断当前任务也不写入主对话。](assets/screenshots/tui-workspace-btw.gif)

_[临时快问（/btw）](docs/side-questions.md)_

### 02 · 持久化目标、待办与非阻塞 `ask` 表单

用 `/goal <目标>` 定好目标，Vanora 会自己一步步往下推，卡住了能察觉，重启也能接着干。输入 `/goal` 可以在对话里查看进度，输入 `/goal edit` 可以修改目标。遇到拿不准的地方，输入框上方会弹出多标签 `ask` 表单——不会卡住后台，你按自己的节奏填完就行。

![用 /goal 跟踪目标和待办进度，遇到需要确认的地方弹出不阻塞后台的 ask 表单。](assets/screenshots/tui-goal-ask.gif)

_[目标与 TODO](docs/agent-state.md) · [用户提问](docs/ask.md)_

### 03 · 独立 Git Worktree 中的并行子 Agent

互不冲突的活可以拆给 `worker`、`explorer`、`reviewer` 几个子 Agent，各自在独立的 Git worktree 里并行跑，不会互相改乱文件；也能用 `workflow` 串起多步流程，或者用 `/team` 跨标签协作。随时打开 `/sidebar` 看进度和完整记录，不用等主任务跑完，想调方向或叫停随时动手。

![多个子 Agent 在后台并行干活，打开 /sidebar 实时看进度并汇总结果。](assets/screenshots/tui-subagents-sidebar.gif)

_[子 Agent、工作流与团队](docs/subagents.md)_

### 04 · 嵌入式 CodeMode，用一段脚本并发调用工具

读十个文件不用跟模型来回聊十轮。借助内置的 JS 沙箱（CodeMode），模型直接写一段 JavaScript，一口气并发调用内置工具和 MCP、自动找工具、存中间状态，最后只把提炼后的结果交回主对话——默认隔离本机文件和网络，既省 token 又安心。

![模型在 CodeMode 里跑一段 JS 脚本并发读文件并汇总结果，按 Ctrl+O 可展开看脚本和输出。](assets/screenshots/tui-codemode.gif)

_[嵌入式 CodeMode](docs/codemode.md)_

### 05 · 系统级 Shell 沙箱与细粒度权限控制

Agent 的 `bash` 和手动输入的 `!` 命令在 Linux 上使用 Bubblewrap 和 seccomp，在 macOS 上使用 Seatbelt，在 Windows 上使用 Microsoft MXC ProcessContainer。Android 新会话默认使用 `full-access`，Shell 命令以 Termux 应用权限执行。在受信工作区中，Agent 可以为单条命令申请[额外沙箱权限](docs/sandbox.md#additional-sandbox-permissions)。用 `--sandbox-mode` 和 `--approval-policy` 分别设置隔离级别和确认策略，也可以用 `/permissions` 切换预设。Workspace Trust 管理仓库配置的信任。

![跑 Shell 命令前先弹出权限确认，放行后在系统沙箱里安全执行。](assets/screenshots/tui-permissions.gif)

_[系统沙箱与权限](docs/sandbox.md)_

### 06 · 浏览器自动化与桌面控制（Computer Use）

Computer Use 让视觉模型查看并操作已授权的 macOS、Windows 和 Linux 桌面。托管浏览器后端支持 Chromium（CDP）和 Firefox（WebDriver BiDi），提供 DOM 快照和视口截图。

![托管 Chromium 和 Firefox 浏览器控制，以及 macOS、Windows 和 Linux 上按授权范围访问桌面的架构图。](assets/diagrams/browser-computer-use.svg)

_[托管浏览器](docs/browser.md) · [Computer Use](docs/computer-use.md) · [设计文档](docs/computer-use-design.md)_

### 07 · 40+ 模型供应商、原生 LSP 与 MCP 开箱即用

用 `/login` 和 `/model` 随时切换 40+ 家内置供应商和 10 种一键 OAuth 登录（兼容 10 种主流流式接口），也可以在 `models.json` 里接自己的自定义接口。内置 6 种常见语言的 LSP 预设（`rust-analyzer`、`clangd`、`tsserver`、`pyright`、`gopls`、`lua-language-server`），开箱就能做代码跳转和报错检查，同时支持本地和远程 MCP 服务。

![用 /login 打开供应商列表，配 API Key 或一键 OAuth 登录，已连上的账号一目了然。](assets/screenshots/tui-login-providers.png)

_[LSP](docs/lsp.md) · [MCP](docs/mcp.md)_

### 08 · 多机服务端与聊天 IM 桥接

把 `vanora serve` 跑在有代码或显卡的机器上，用 `/remote` 局域网配对、`/host-task` 跨机派活。终端里敲 `/im`，按 6 步向导就能接上 **Telegram**、**Discord**、**飞书 / Lark** 和 **企业微信**。

![跟着 /im 向导测通聊天机器人，用一次性配对码就能连上手机聊天端。](assets/screenshots/tui-im-wizard.png)

_[服务端](docs/server.md) · [聊天 IM 桥接](docs/im.md)_

### 09 · 脚本化 CLI、JSON / RPC 与离线搜索

同一套内核既能跑交互界面，也能直接接进脚本里：管道单次问答用 `-p`，要结构化事件流用 `--mode json`，给别的程序做常驻双向集成就用 `--mode rpc`。每次对话都按树状结构存成本地 JSONL 文件，随时用 `vanora search` 离线翻历史，或者导出成 HTML。

通过 `vanora --mode acp` 可在 Zed 等支持 Agent Client Protocol 的编辑器里使用 Vanora（[编辑器接入文档](docs/acp.md)），或用 `vanora --mode mcp` 将 Vanora 会话作为 MCP Server 暴露给外部宿主（[对外 MCP 文档](docs/mcp.md#expose-vanora-as-an-mcp-server)）。

![在终端命令行里直接调用 Vanora：检查沙箱、管道问答（-p）、JSON/RPC 输出和离线历史搜索。](assets/screenshots/cli-json-rpc-sandbox.png)

_[JSON 模式、RPC 与会话](docs/json-mode.md)_

### 10 · 随时撤回与重做，连同代码一起回滚

改偏了也不用手动还原。Vanora 会用 Git 快照默默记下每轮改动：敲 `/undo` 就能把上一轮对话和工作区里的文件修改一起撤回，原提示词也会退回输入框方便你改完再发；想恢复时敲一次 `/redo` 就能整段还原。搭配 `/tree` 原地切分支、`/fork` 分叉到新标签，随便试错都不怕弄乱。

![使用 /undo 将上一轮对话与工作区文件修改一起回滚并退回提示词，再用 /redo 一键恢复。](assets/screenshots/tui-undo-redo.gif)

_[撤销与重做](docs/json-mode.md#undo-and-redo) · [会话历史](docs/json-mode.md)_

### 11 · 自由扩展，适配你的工作流

日常定制可以直接写 `AGENTS.md`、Prompt 模板、Skills、自定义子 Agent 或换套主题；想玩得更深，还能用 JS 或独立进程写带校验的插件、用 Teahouse 给终端加交互弹窗，甚至用 Rust 自己接一套聊天软件通道。

![用 Teahouse 做的交互式终端弹窗插件，能直接读取当前会话并筛选查看详情。](assets/screenshots/tui-plugin-demo.png)

_[TUI 插件](docs/tui-plugins.md) · [TUI SDK](docs/tui-sdk.md) · [示例](examples/)_

## 一套 Rust 运行时，_驱动所有入口_。

根 Cargo 工作区有四个成员。默认应用 `vanora` 提供 CLI，默认启用 `vanora-tui`。两者共用 `vanora-core` 的会话 API、服务端和 IM 桥接。`vanora-plugin-sdk` 提供插件接口。产品构建使用根目录的 `Cargo.lock`、精确锁定的直接依赖版本和三个固定版本的 Git 子模块，TLS 使用 `ring`。[插件与适配器示例](examples/Cargo.toml) 使用自己的工作区和锁文件。

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/diagrams/architecture-overview-dark.svg" />
  <source media="(prefers-color-scheme: light)" srcset="assets/diagrams/architecture-overview-light.svg" />
  <img src="assets/diagrams/architecture-overview-light.svg" alt="Vanora 共享运行时架构图：各前端入口通过应用运行时调度底层能力。" />
</picture>

| 分层 | 代码 |
| :--- | :--- |
| **核心运行时与 CLI** | [`vanora`](crates/vanora)（`src/cli`：无头 CLI、JSON 模式、RPC 模式；`src/main.rs` 为入口） · [`vanora-core` 共享运行时](crates/vanora-core/src/runtime)，包含[会话记录与持久任务存储](crates/vanora-core/src/runtime/storage) · [`protocol`](crates/vanora-core/src/protocol) |
| **终端界面** | [`vanora-tui`](crates/vanora-tui) · [Teahouse](crates/teahouse) *（子模块）* |
| **沙箱与界面控制** | `vanora-sandbox` *（子模块）* · [`browser_use`](crates/vanora-core/src/browser_use) · [`computer_use`](crates/vanora-core/src/computer_use) |
| **服务端、远程会话与 IM** | [`src/server`](crates/vanora-core/src/server) · [`remote`](crates/vanora-core/src/remote) · [`im`](crates/vanora-core/src/im) · [`examples/plugins/im/`](examples/plugins/im/README.md) |
| **插件** | [`vanora-plugin-sdk`](crates/vanora-plugin-sdk) · [`wasm_host`](crates/vanora-core/src/wasm_host) · `tenon` *（子模块）* |

## 文档与开源协议

各特性完整文档位于 [`docs/`](docs/)。工作区开发规范与 CI 验证命令（`cargo fmt`、`clippy`、`test`）见 [AGENTS.md](AGENTS.md)。本项目基于 [GPL-3.0-or-later](LICENSE) 开源。

## 致谢

Vanora 的设计参考了 [Pi](https://github.com/earendil-works/pi)，并移植了部分实现。感谢 Pi 的作者和贡献者。相关代码和素材的来源及许可证原文见[第三方声明](THIRD_PARTY_NOTICES.md)。
