# Vanora 跨平台 Computer Use 设计

`computer_use` 工具让支持图片输入的模型查看图形界面渲染结果、执行鼠标键盘或控件操作并验证变化，覆盖 Linux、macOS 和 Windows 上的原生应用、Web 应用、模拟器以及终端 TUI。本地 TUI、RPC 和 `vanora serve` 共用同一套工具协议，截图和输入始终发生在目标应用所在的图形会话中。

交互式任务可接入用户选定的已登录桌面来源，自动化任务可使用专用测试桌面；两者共用同一工具接口，各自独立授权和启动。

## 运行架构

```mermaid
flowchart LR
    M[模型] <-->|工具调用与图片| C[Vanora Core]
    U[本地 TUI 或远程客户端] <-->|授权 停止 预览| C
    C <-->|私有管道| H[图形会话中的桌面助手]
    H <-->|目标选择 截图 输入| D[已登录桌面或专用测试桌面]
    C -->|bash| E[工作区命令执行器]
    E -->|启动被测程序| D
```

- **Core**：校验工具参数、执行权限检查、持有桌面控制会话，并将编码后的帧送入模型上下文。
- **桌面助手**：以目标图形会话的普通用户身份运行，通过私有 stdio 管道（或 Windows 命名管道）与 Core 通信，负责系统授权、目标识别、坐标映射、输入发送、取消以及跨会话控制权仲裁（同一桌面同一时间仅允许一个控制会话）。选定源、窗口句柄、显示连接和授权令牌均留在执行主机。运行不受信任项目时，应使用独立账户或 VM 隔离个人桌面。
- **命令执行器**：`bash` 支持可选的 `desktopSessionId`，验证归属后从已授权的测试桌面注入启动参数（例如 Linux 的显示 socket 与凭据）。缺少桌面启动能力时返回错误。授权结束时，按生命周期清理该任务启动的进程和临时显示。[命令执行器](../crates/vanora-core/src/runtime/tool_command.rs) · [沙箱](sandbox.md)

### 桌面来源

| 来源 | 目标选择 | 授权方式 |
| --- | --- | --- |
| 已登录桌面 | 由主机用户在系统选择器或桌面助手中选择窗口、应用或显示器。 | 会话操作者确认用途，桌面用户在系统界面选定来源并授予 OS 权限。 |
| 专用测试桌面 | 使用主机预配置环境或按任务启动的独立桌面；通过 `targets` 列举窗口并由 `select` 选中。 | 主机配置为指定工作区预授权；任务启动的应用沿用工作区命令与网络约束。 |

`vanora serve` 在执行主机上调用本地桌面助手，远程客户端收到的画面来自执行主机。跨机器验证时，可将任务派发到具备桌面能力的 Vanora Host。[Vanora Server](server.md) · [Host 协调入口](../crates/vanora-core/src/runtime/tools/host_coordination.rs)

## 模型工具协议

`computer_use` 接收以 `action` 区分的 JSON 对象：

| `action` | 参数 | 行为 |
| --- | --- | --- |
| `open` | `source`、`access`、`purpose`，可选 `clipboardWrite` | `source.kind` 为 `user_selected` 或 `test_desktop`（带 `environmentId`）；`access` 为 `observe` 或 `control`（`clipboardWrite` 需控制授权）。返回 `desktopSessionId`、实际范围、能力与首帧。 |
| `status` | `desktopSessionId` | 返回会话状态、执行主机、已授权范围、目标与实际能力。 |
| `targets` | `desktopSessionId` | 列出当前授权范围内可访问的目标（测试桌面列举窗口，个人桌面仅返回已共享来源）。 |
| `select` | `desktopSessionId`、`targetId` | 切换到当前授权范围内的目标并返回新帧；超出范围需重新 `open`。 |
| `observe` | `desktopSessionId`，可选 `crop` | 返回当前画面。`crop`（`{frameId, x, y, width, height}`）从指定全图生成局部放大图。 |
| `accessibility` | `desktopSessionId` | 读取当前授权目标的无障碍树快照，返回 `snapshotId`、控件角色、标签、可读静态文本与截断状态；不支持时返回 `capability_unavailable`。 |
| `invoke` | `desktopSessionId`、`snapshotId`、`elementId`，可选 `observeAfter` | 触发快照中可操作控件的默认动作（需控制授权），默认返回操作后截图。 |
| `act` | `desktopSessionId`、`frameId`、`actions`，可选 `observeAfter` | 按顺序执行一批输入动作，默认返回最新可用帧。 |
| `export` | `desktopSessionId`、`frameId`、`path` | 交互式会话经用户确认后，将指定帧保存为执行主机工作区内的新 PNG 文件。 |
| `close` | `desktopSessionId` | 停止控制并释放资源；对已关闭会话幂等返回关闭状态。 |

坐标原点为图片左上角，`x` 向右、`y` 向下。支持元素调用的后端在控制授权下通过 `invokable` 返回临时元素引用，绑定当前授权与目标且最长有效 60 秒；新快照、目标切换、输入操作、全图失败或授权结束都会使其失效。调用前消费快照并复核窗口、元素身份与可用操作，快照正文与引用仅留在活动授权的模型上下文中，工具记录仅保留节点数与截断状态。

### 动作类型（`actions[].type`）

| `type` | 字段及语义 |
| --- | --- |
| `move` | `x`、`y`：移动指针。 |
| `click` | `x`、`y`，可选 `button`（`left`/`right`/`middle`，默认 `left`）和 `count`（默认 `1`）。 |
| `drag` | `path`（至少两个 `{x, y}` 点）：起点按下、沿路径移动并释放。 |
| `scroll` | `x`、`y`、`deltaX`、`deltaY`：逻辑滚动步数，正值向右或向下。 |
| `keypress` | `key`（如 `Enter`、`Escape`、`ArrowDown`），可选 `modifiers`（`Ctrl`/`Shift`/`Alt`/`Meta`）和 `holdMs`。 |
| `type` | `text`，可选 `method`（默认 `keyboard`；`paste` 需 `clipboardWrite` 能力）。换行、Tab 和确认键通过 `keypress` 发送。 |
| `wait` | `durationMs`：消耗批次时间预算，等待后由 `observeAfter` 返回画面。 |

调用示例：

```json
{
  "action": "act",
  "desktopSessionId": "desktop_42",
  "frameId": "frame_8",
  "actions": [
    {"type": "click", "x": 412, "y": 186, "button": "left", "count": 1},
    {"type": "type", "text": "视觉验收"}
  ],
  "observeAfter": true
}
```

响应包含结构化元数据和可选图片块。`outcome` 为 `completed`、`partial` 或 `failed`（失败时附 `error.code` 及从零起算的 `failedActionIndex`，前置校验失败时省略索引）；`observation` 为 `fresh`、`unavailable` 或 `skipped`；`delivery` 描述最后一个已尝试动作的投递状态（`sent`、`not_sent` 或 `unknown`）。

```json
{
  "desktopSessionId": "desktop_42",
  "targetId": "window_3",
  "outcome": "completed",
  "completedActions": 2,
  "delivery": "sent",
  "observation": "fresh",
  "frame": {"frameId": "frame_9", "width": 1280, "height": 800}
}
```

单批最多 8 个动作、总时长 10 秒、单次输入 4 KiB UTF-8 文本；执行前统一校验参数与能力。每次观察仅返回一张符合当前模型图像限制的图片。

### 坐标映射与输入校验

1. **以发给模型的图片为坐标系**：Core 先按模型限制编码与缩放，再登记帧宽高及到原始捕获坐标的变换（含裁切、旋转、高 DPI 与多屏负原点）。局部放大图拥有独立 `frameId` 并保留到原图的映射。
2. **输入前复核目标**：校验帧与会话归属、窗口身份、有效采集区域、焦点（键盘）及命中范围（鼠标）。窗口移动、显示布局变化、失焦、遮挡或句柄复用时拒绝原坐标并返回错误与可用新帧。
3. **短批次操作**：预期触发弹窗、跳转或重排的操作拆分为下一批，在获得新截图后再点击。
4. **授权按 OS 实际作用范围划分**：若后端只能单窗口截图但键鼠事件作用于整个桌面，则单窗口授权仅开放观察；全局输入须明确授予显示器控制权，无法确认目标时返回 `target_unsafe`。

### 状态、幂等与取消

会话状态为 `authorizing` → `active` / `closed`，遇到所有者暂停、焦点异常或捕获源暂不可用时进入 `paused`。锁屏、助手断连或退出、会话结束、权限或工作区变更时撤销授权；恢复或分支会话需重新授权。

- **操作去重**：服务端为每批分配会话内递增的 `operationId`，助手在当前授权内缓存最近一次参数与结果。相同 ID 与参数返回缓存结果，更早 ID 或同 ID 不同参数均被拒绝。部分失败时保留成功前缀并跳过后续动作；确认丢失时返回 `delivery_unknown`，禁止自动重放，须先重新观察。
- **取消与暂停**：`close`、用户停止和断连走独立取消通道，停止发送新事件并释放已按下的键鼠；等待系统选择器时取消会丢弃迟到的选择结果。协议 v6 起支持会话所有者发起暂停与恢复：暂停保留原生授权、确认键鼠释放并使旧帧与无障碍引用失效；恢复须在同一前台运行中复核授权并取新帧。
- **选源探测**：协议 v8 起，本机操作者批准个人桌面请求后，Core 先查询系统选择器是否可用（不弹出界面）。Windows 要求系统选择器；其他平台在不可用时回退已有本机选择流程。

| 错误 | 处理方式 |
| --- | --- |
| `backend_unavailable`、`capability_unavailable` | 提示缺少的后端、OS 能力或权限，改选支持的环境。 |
| `permission_denied`、`desktop_busy` | 停止执行；待桌面释放后重新申请授权。 |
| `frame_stale`、`target_changed`、`target_unsafe` | 停止余下动作，重新观察当前授权范围。 |
| `snapshot_stale` | 重新读取无障碍快照。 |
| `user_paused` | 等待所有者恢复同一授权，恢复后先取新帧再输入。 |
| `capture_unavailable` | 保留已知结果，待窗口恢复可见或解锁后再取帧。 |
| `delivery_unknown`、`cancelled` | 检查已成功前缀，先观察应用状态再决定后续动作。 |

## 平台后端

三端基线能力为截图、移动、点击、滚动、拖动和键盘；文本输入、无障碍树、元素调用与剪贴板粘贴按 `open` 返回的能力协商。

### Linux

- **Wayland 已登录桌面**：通过 [ScreenCast Portal](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.ScreenCast.html) 选源并经 GStreamer/PipeWire 取帧，通过 [RemoteDesktop Portal](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.RemoteDesktop.html) 发送输入。指针使用 stream 逻辑尺寸；单窗口授权仅开放观察，键盘、文本与粘贴仅在单输出桌面上启用。
- **X11 与无头测试**：支持专用 [Xvfb](https://www.x.org/X11R6/)（加轻量窗口管理器）和管理员配置的独立 TigerVNC 桌面，通过 X11 取帧、[XTEST](https://www.x.org/docs/Xext/xtestlib.pdf) 发送输入。原生 Wayland 测试需独立 compositor（如 [Weston](https://wayland.pages.freedesktop.org/weston/toc/running-weston.html)）。

### macOS

- 使用签名稳定的用户会话助手，经 [ScreenCaptureKit](https://developer.apple.com/documentation/screencapturekit/sccontentfilter) 捕获、[Quartz Event Services](https://developer.apple.com/documentation/coregraphics/quartz-event-services) 发送前台输入、[Accessibility API](https://developer.apple.com/documentation/applicationservices/axuielement_h) 读取焦点与控件。
- 源级观察使用 `SCContentSharingPicker` 返回的 `SCContentFilter` 启动专用 `SCStream`（避免 `SCScreenshotManager` 触发全局录屏权限检查），进程内仅保留最近一帧；macOS 15.2+ 利用 [`includedWindows`](https://developer.apple.com/documentation/screencapturekit/sccontentfilter/includedwindows) / [`includeddisplays`](https://developer.apple.com/documentation/screencapturekit/sccontentfilter/includeddisplays) 监测关闭或断开。系统停止共享、锁屏或流异常时撤销授权。显示器控制另需比对 Quartz 显示器身份并取得输入权限。
- 自动化使用带图形登录会话的专用 Mac 或 macOS VM，由独立账户或 VM 提供隔离。[沙箱支持](sandbox.md)

### Windows

- 用户态助手运行在交互登录会话中，声明 Per-Monitor DPI 感知，通过 [Windows Graphics Capture](https://learn.microsoft.com/en-us/windows/apps/develop/media-authoring-processing/screen-capture) 取帧、[SendInput](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-sendinput) 发送前台输入。服务进程通过受 ACL 与会话校验的本地命名管道连接登录会话中的助手。
- 个人桌面通过协议 v5 打开系统选择器并复用返回的捕获对象；窗口和身份不透明的来源仅开放观察，控制需可验证的显示器身份（[Capture Interop](https://github.com/microsoft/win32metadata/blob/main/generation/WinSDK/RecompiledIdlHeaders/um/Windows.Graphics.Capture.Interop.h)）。切换桌面、锁屏或 UIPI 拦截时暂停或报错。
- 无人值守测试使用带交互登录的专用 Windows VM，由管理员配置执行器；缺少已验证图形启动能力时返回 `capability_unavailable`。[沙箱](sandbox.md)

## 权限、集成与记录

- **权限与会话**：默认关闭，在用户设置或 Host 配置中开启，项目设置可进一步收紧。观察与输入分开授权；桌面会话由 `SessionToolRuntime` 串行调度，子 agent、后台脚本和持久运行默认不获得个人桌面授权。计划模式按权限收紧规则撤销授权。[会话运行时](../crates/vanora-core/src/runtime/session.rs) · [工具权限](../crates/vanora-core/src/runtime/permissions.rs) · [交互协议](../crates/vanora-core/src/protocol/computer_use.rs)
- **隐私与剪贴板**：包含个人桌面记录的会话在分享前须单独确认。屏幕文字视为普通应用内容，不能授予工具权限。`type` 的 `paste` 需协议 v7 及独立 `clipboardWrite` 授权（个人桌面单独弹窗确认）；剪贴板已改写但粘贴快捷键未确认时返回 `clipboard_changed`。
- **诊断**：`vanora computer-use status` 输出助手连接、图形会话与捕获/输入能力。
- **数据分流**（[工具结果路径](../crates/vanora-core/src/runtime/agent.rs) · [TUI 展示](../crates/vanora/src/tui/transcript/recording.rs)）：
  - **模型**：通过 `PiInputContent::Image` 传入有界截图，过期后以摘要替换。首次观察个人桌面时提示画面将发送给当前模型服务。
  - **客户端**：仅向具图像能力且已授权的连接推送临时预览（每个连接仅保留最新帧）；普通广播、回放与导出使用无图摘要。
  - **持久记录**：保存动作类型、目标范围、耗时、结果与授权决定；助手地址、捕获凭据、未导出的原始截图、无障碍正文和 `type` 输入正文仅在运行时保留。

## 验收要点

1. **真实界面**：三端各验证原生 GUI 与真实终端 TUI 的截图、点击、拖动、滚动、快捷键与文本输入。
2. **坐标精度**：覆盖缩放全图、局部放大、Retina/混合 DPI、负原点多屏、窗口移动/缩放及旧帧拒绝，并核对发往 provider 的实际图片尺寸。
3. **生命周期**：覆盖双会话互斥、目标关闭、弹窗抢焦点、长按/拖动取消、助手重启、断连与重复 `operationId`。
4. **权限与数据隔离**：验证观察会话禁止输入、Wayland 能力降级、计划模式/锁屏/权限撤回时撤销，以及原始帧不泄漏到日志、回放或无权限客户端。
5. **打包验证**：在独立安装环境中验证签名助手、诊断输出与缺失权限提示，Rust 侧通过常规格式、Clippy、测试与发布构建。[开发约定](../AGENTS.md)
