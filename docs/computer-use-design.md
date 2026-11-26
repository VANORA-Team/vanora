# Vanora 跨平台 Computer Use 设计

Vanora 给模型提供一个 `computer_use` 工具，用于查看软件实际渲染的画面、操作界面并验证结果。工具覆盖 Linux、macOS 和 Windows 上的原生应用、Web 应用、模拟器以及真实终端模拟器中的 TUI。本地 TUI、RPC 和 `vanora serve` 共享同一套工具协议。截图和输入发生在运行目标应用的图形会话里。

首版交付完整的截图、鼠标、键盘和停止控制流程。交互任务可以接入已登录桌面，自动化任务可以使用专用测试桌面。两种模式使用相同的模型工具，但有各自的授权和启动方式。

## 参考设计

| 参考 | 用在 Vanora 的设计 |
| --- | --- |
| OpenAI Computer Use | 按顺序执行一批鼠标键盘动作，回传新画面，让模型确认操作的实际结果。 [OpenAI 动作协议](https://developers.openai.com/api/docs/guides/tools-computer-use#execute-the-requested-actions) |
| Anthropic Computer Use | 以模型看到的截图像素为坐标，局部放大也返回可操作的画面。批次遇到失败时停止后续动作。 [Anthropic 工具协议](https://platform.claude.com/docs/en/agents-and-tools/tool-use/computer-use-tool) |
| Claude Code CLI | 本机桌面按应用授权，用户可以随时接管，同一桌面在同一时间只交给一个会话控制。 [Claude Code Computer Use](https://code.claude.com/docs/en/computer-use) |
| Cursor 自托管 Agent | 由运行应用的 worker 提供桌面能力。Linux 可接入现有 X11 显示，也可分配独立测试桌面。 [Cursor 自托管桌面](https://cursor.com/docs/cloud-agent/self-hosted/computer-use) |

## 运行架构

```mermaid
flowchart LR
    M[模型] <-->|工具调用与图片| C[Vanora Core]
    U[本地 TUI 或远程客户端] <-->|授权 停止 预览| C
    C <-->|私有管道| H[图形会话中的桌面助手]
    H <-->|目标选择 截图 输入| D[已登录桌面或专用测试桌面]
    C -->|process.start| E[工作区命令执行器]
    E -->|启动被测程序| D
```

**Core** 校验工具参数、处理 Vanora 权限、持有桌面控制会话，并把已编码的帧接进模型。桌面助手负责系统授权、目标识别、坐标转换、输入和取消。每个图形会话的助手统一仲裁控制权，避免两个本地进程或两个服务端会话同时驱动同一键鼠。

**桌面助手** 运行在目标图形会话中，以该会话普通用户身份访问系统 API。Core 从用户配置启动指定助手，通过子进程继承的私有标准输入输出管道通信。握手协商协议版本，每条命令校验关联 ID 和授权范围。服务端需要在具备图形能力的执行主机上运行。选定源、系统窗口句柄、显示连接和授权令牌留在执行侧。运行不受信任的项目时，用独立账户或 VM 隔离项目与个人桌面助手。

**命令执行器** 负责构建和启动。为 `process.start` 增加可选 `desktopSessionId`，由执行器验证其归属，并从已授权的测试桌面取得启动参数。Linux 执行器只把该测试显示所需的 socket 和凭据传给程序。桌面运行能力缺失时，启动返回错误，用户仍可通过原有 `process` 运行普通命令。退出控制会话后，已登录桌面的应用由原用户管理，按任务创建的测试环境和进程按其生命周期清理。 [命令执行器](../crates/vanora-core/src/tool_command.rs) · [沙箱](sandbox.md)

### 桌面来源

| 来源 | 目标怎么选 | 谁能授权 |
| --- | --- | --- |
| 已登录桌面 | 由用户在目标主机上的系统选择器或桌面助手里选择窗口、应用或显示器。助手返回该选定范围的可用能力。 | 授权 Vanora 会话的操作者确认用途，主机桌面用户通过本机界面选定来源并授予 OS 权限。 |
| 专用测试桌面 | 使用主机管理员预配置的环境，或按任务启动独立桌面。`targets` 可以列出该桌面里的窗口，再显式选择。 | 主机管理员为指定工作区和用户预授权。任务启动的应用沿用工作区的命令和网络约束。 |

`vanora serve` 在执行主机上找已配置的桌面助手。手机、远程 TUI 或桌面客户端可以作为控制界面，所见画面来自执行主机。要验证另一台机器上的应用，把任务派到那台配置了桌面能力的 Vanora Host，由目标 Host 执行构建、启动和验证。 [Vanora Server](server.md) · [Host 协调入口](../crates/vanora-core/src/tools/host_coordination.rs)

一次测试从 `open` 分配或连接测试桌面开始。模型用返回的 `desktopSessionId` 启动被测程序，然后等待窗口出现。窗口匹配通过 `targets` 和 `select` 完成，`observe` 和 `act` 在选定目标上反复运行。测试完成时关闭控制会话，按环境配置清理临时显示和该任务启动的进程。个人窗口的流程从用户选择目标直接进入 `observe` 和 `act`。

## 模型工具协议

`computer_use` 使用一个按 `action` 区分的 JSON 参数对象。普通支持工具调用和图片输入的模型即可使用。Anthropic 与 OpenAI 的原生 computer tool 可以作为后续适配器，共用相同的授权、坐标和执行逻辑。

| `action` | 参数 | 行为 |
| --- | --- | --- |
| `open` | `source`、`access`、`purpose`，可选 `clipboardWrite` | `source.kind` 为 `user_selected` 或 `test_desktop`。后者的 `environmentId` 来自主机配置。`access` 为 `observe` 或 `control`。开启 `clipboardWrite` 需要控制授权。返回 `desktopSessionId`、实际获准范围、能力和首帧。 |
| `status` | `desktopSessionId` | 返回状态、执行主机、已授权范围、目标和实际能力。 |
| `targets` | `desktopSessionId` | 列出当前授权范围内可访问的目标。测试桌面可以列举自己的窗口，个人桌面只返回已共享的来源。 |
| `select` | `desktopSessionId`、`targetId` | 切到当前授权范围内的目标，返回新帧。目标超出范围时需要走新的 `open`。 |
| `observe` | `desktopSessionId`，可选 `crop` | 返回当前画面。`crop` 引用一张全图的 `frameId` 和其中的像素矩形，从同一源帧生成放大图。 |
| `accessibility` | `desktopSessionId` | 从当前授权目标读取结构化界面快照。返回 `snapshotId`、按层级排列的控件角色、标签、可读静态文本和截断状态。后端缺少可访问性观察能力时返回 `capability_unavailable`。 |
| `invoke` | `desktopSessionId`、`snapshotId`、`elementId`，可选 `observeAfter` | 执行快照中列出的控件默认操作。需要控制授权。默认在执行后返回新的截图。 |
| `act` | `desktopSessionId`、`frameId`、`actions`，可选 `observeAfter` | 按序执行动作。默认回传操作后的最新可用帧。 |
| `export` | `desktopSessionId`、`frameId`、`path` | 交互式会话中，用户确认后把当前帧保存为执行主机工作区里的新 PNG。Core 检查文件权限并复核当前授权和帧，结果记录工作区相对路径。 |
| `close` | `desktopSessionId` | 停止当前控制、释放资源。对已关闭的同一会话重复调用时返回关闭状态。 |

`actions` 中的每个动作由 `type` 区分。点坐标使用图片左上角为原点，`x` 向右、`y` 向下。`crop` 的结构为 `{frameId, x, y, width, height}`。

平台后端把各自的无障碍 API 结果转换为通用快照。支持元素操作的后端在控制授权下可以通过 `invokable` 列出节点索引与临时元素引用。引用绑定当前授权和目标，最长有效 60 秒。新快照、目标切换、输入操作或授权结束会使旧引用失效。助手在分派前消费快照，后端重新核对窗口、元素身份及可用操作。操作 ID 仍用于去重，交付未知时应先重新观察。快照内容和引用只随活动桌面授权进入模型上下文，工具记录保留节点数和截断状态。助手协议 v3 保留只读快照，v4 增加元素操作。可选的对外 MCP 接入沿用同一套授权、引用和失效规则。 [DSH Computer Use 参考](https://github.com/deepseek-ai/deepseek-harness/blob/master/docs/subsystems/computer-use.md)

| `type` | 字段及语义 |
| --- | --- |
| `move` | `x`、`y`。移动指针。 |
| `click` | `x`、`y`、可选 `button` 和 `count`。默认左键单击。支持 `left`、`right`、`middle` 和双击。 |
| `drag` | `path`，由至少两个 `{x, y}` 点组成。执行器在起点按下鼠标、沿路径移动并释放。 |
| `scroll` | `x`、`y`、`deltaX`、`deltaY`。以逻辑滚动步数描述方向和距离，正值向右或向下。后端转换成平台滚动单位。 |
| `keypress` | `key`，可选 `modifiers` 和 `holdMs`。使用 `Enter`、`Escape`、`ArrowDown` 等逻辑键名以及 `Ctrl`、`Shift`、`Alt`、`Meta` 修饰键。后端按键盘布局映射，操作结束释放。 |
| `type` | `text` 和可选 `method`。默认 `keyboard`，`paste` 需要剪贴板写入能力。换行、Tab 和确认键用 `keypress` 显式提交。 |
| `wait` | `durationMs`。耗用批次时间预算。等待后的画面由 `observeAfter` 返回。 |

以下调用在一张窗口截图里点击输入框、键入内容并检查结果。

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

响应由结构化元数据和可选的图片内容块组成。图片直接进入模型上下文。`outcome` 为 `completed`、`partial` 或 `failed`，失败结果带 `error.code` 和从零起算的 `failedActionIndex`，前置校验失败时省略索引。`observation` 为 `fresh`、`unavailable` 或 `skipped`。`delivery` 为 `sent`、`not_sent` 或 `unknown`，描述最后一个已尝试的输入动作。`sent` 表示输入已送达 OS，应用是否接受或产生了预期结果由后续观察判断。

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

首版限制每批 8 个动作、总执行时间 10 秒和每次输入 4 KiB UTF-8 文本。批次执行前校验整个参数对象、动作数和当前能力。每个观察只返回一张符合当前模型限制的图片。帧优先保留文字清晰度，缩放后文字过小时可以主动请求局部放大。无障碍树和元素级操作属于可协商的扩展。元素引用绑定目标和快照版本，遵守与坐标操作相同的授权范围。

### 截图坐标与输入

1. **以最终发给模型的图片为准。** Core 先按模型图像限制编码和缩放，再登记帧的宽高与截图坐标到原始捕获坐标的变换。需要验证 provider 序列化后尺寸一致。帧允许包含裁切、旋转、高 DPI 和多显示器原点。局部放大图有自己的 `frameId`，并保留回到原图的映射。
2. **每次输入前核对目标。** 检查帧和桌面会话归属、窗口身份、有效采集区域和平台坐标映射。键盘输入检查焦点，鼠标输入检查命中范围。窗口移动、显示布局变更、失焦、遮挡或窗口句柄被复用时，原坐标不能继续用。执行器返回错误和可取得的新帧。
3. **短批次容纳可预见的操作。** 同一窗口内先点输入框再打字可以合并。操作预期会弹窗、换页或重排布局时，把之后依赖新布局的点击放到下一批。几何校验能发现窗口和显示环境变化，应用在相同位置换了控件时仍要靠新截图确认。
4. **输入授权按 OS 实际作用范围显示。** 某些后端可以只截一扇窗口，但键鼠事件会进入整个活动桌面。这时单窗口授权仅开放观察。要用全局输入，须明确授予该桌面的控制权，再以焦点和命中检查降低误操作。无法确认目标的操作返回 `target_unsafe`。

### 状态、取消与失败

会话状态从 `authorizing` 进入 `active` 或 `closed`。活动会话遇到用户接管、焦点异常或捕获源暂时不可用时进入 `paused`。用户接管后由用户恢复控制，焦点或捕获暂时变化后由新观察重新校验目标。等待系统选择器时可取消。同一桌面每次只能有一个控制会话。锁屏、助手断连或退出、会话结束、权限或工作区变更时撤销会话。恢复历史会话和分支会话时新建控制授权。

服务端为每批生成会话内递增的 `operationId`，助手在当前授权有效期间保留最近一次批次的参数和结果。相同 ID 和参数可读取该结果。更早的 ID，或用相同 ID 提交不同参数，均被拒绝。执行发生部分失败时保留成功前缀，剩余动作跳过。动作可能已发出但确认丢失时返回 `delivery_unknown`。Core 禁止自动重放这批输入，重新连接后先观察应用状态。

`close`、用户停止和连接关闭走独立于动作队列的取消路径。执行器停止发新事件并释放本次控制按下的键和按钮。助手和 Core 互相监测连接。取消后返回的系统授权结果立即关闭，避免迟到的授权重新启用控制。长按和拖动由有界操作管理，在正常取消和可恢复断连时清理。助手崩溃后旧会话作废，重启时需要重新授权。

助手协议 v6 的暂停和恢复由当前会话所有者发起。暂停保持原生授权，确认键鼠释放后才回执。模型只能查询状态，旧预览、帧和无障碍引用失效，操作 ID 高水位保留。恢复须在同一前台运行中重新验证授权并取得新帧。暂停期间授权结束时，模型不能在该运行中自行重新打开桌面。

助手协议 v8 增加选源能力查询。本机操作者批准个人桌面请求后，Core 按本次的观察或控制权限查询系统选择器是否可用。查询本身不打开选择界面。Windows 要求系统选择器。其他后端可在系统选择器不可用时使用既有的本机选择流程。打开系统选择器后，用户取消就结束本次申请。协议 v1–v7 继续沿用各自的选源流程。

| 错误 | 调用方怎么处理 |
| --- | --- |
| `backend_unavailable`、`capability_unavailable` | 提示缺少的后端、OS 能力或权限。尝试选择具有相应能力的环境。 |
| `permission_denied`、`desktop_busy` | 停止本次执行。已有会话释放桌面后，可发起新的授权请求。 |
| `frame_stale`、`target_changed`、`target_unsafe` | 停止余下动作。在可用的授权范围内观察新画面。 |
| `snapshot_stale` | 重新读取当前授权目标的无障碍快照。 |
| `user_paused` | 等待所有者恢复同一授权。恢复后先取新帧再输入。 |
| `capture_unavailable` | 保留可确认的动作结果。提示用户恢复可见窗口或解除锁屏，再取帧。 |
| `delivery_unknown`、`cancelled` | 检查已知成功前缀。输入状态不明时先观察。 |

## Linux、macOS 和 Windows 后端

### Linux

- **Wayland 已登录桌面。** ScreenCast Portal 选择共享源，GStreamer 使用获得授权的 PipeWire 连接取帧。RemoteDesktop Portal 协商键鼠权限，通过 `Notify*` 接口发送输入。鼠标绝对坐标使用所选 stream 的逻辑尺寸。键盘事件由桌面会话的焦点决定，助手仅在单输出桌面上开放键盘、文本和剪贴板粘贴。单窗口授权只开放观察，控制需要明确选择显示器。 [ScreenCast](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.ScreenCast.html) · [RemoteDesktop](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.RemoteDesktop.html)
- **X11 和无头测试。** 对 X11 应用使用任务专用 Xvfb 加轻量窗口管理器作为首个测试后端。采集 X11 帧，使用 XTEST 发送输入，应用与助手接入同一个授权显示。主机同时支持管理员配置的独立 TigerVNC 桌面。原生 Wayland 应用需要独立 compositor 和经过验收的捕获与输入接口，作为另一种测试环境。 [Xvfb](https://www.x.org/X11R6/) · [XTEST](https://www.x.org/docs/Xext/xtestlib.pdf) · [Weston](https://wayland.pages.freedesktop.org/weston/toc/running-weston.html)

### macOS

- 使用有稳定签名身份的用户会话助手。ScreenCaptureKit 捕获选定窗口或显示器。Quartz 发送前台鼠标键盘事件，Accessibility API 可提供焦点和元素信息。屏幕录制与辅助功能分别检查。助手需要验证 Retina 缩放、跨显示器和系统窗口选择。应用对合成 Unicode 键盘事件的支持有差异，`type` 必须通过真实文本输入测试。 [ScreenCaptureKit](https://developer.apple.com/documentation/screencapturekit/sccontentfilter) · [Quartz Event Services](https://developer.apple.com/documentation/coregraphics/quartz-event-services) · [Accessibility API](https://developer.apple.com/documentation/applicationservices/axuielement_h) · [Unicode 键盘事件](https://developer.apple.com/documentation/coregraphics/cgevent/keyboardsetunicodestring%28stringlength%3Aunicodestring%3A%29?language=objc)
- 自动化使用带图形登录会话的专用 Mac 或 macOS VM。Vanora 运行时和执行器部署在测试主机上，由该图形会话启动应用。macOS 当前使用本机命令执行器，测试机的独立账户或 VM 提供环境隔离。操作 iOS Simulator 时，目标是该会话内的模拟器窗口。 [Vanora 沙箱支持](sandbox.md)

助手协议 v8 探测 macOS 系统选择器的可用性。图形助手保留 `SCContentSharingPicker` 返回的 `SCContentFilter`，并用它启动该次授权专用的 `SCStream`。作用域限于用户选择的一个窗口或显示器。采集流随授权存续，助手仅保留最近一张完整图像。系统停止共享、锁屏、连接结束或所选过滤器意外改变时，助手结束授权并清除帧。选择还在等待时，停止操作取消待发布的授权，并丢弃迟到的选择结果。Chromium 的实现记录了 `SCScreenshotManager` 在这条路径仍会检查全局录屏权限。 [Apple 源授权说明](https://developer.apple.com/videos/play/wwdc2023/10053/?time=345) · [Chromium 系统选择器实现](https://chromium.googlesource.com/chromium/src/+/main/content/browser/media/capture/native_screen_capture_picker_mac.mm#168)

选源授权通过 `Surface` 返回，只开放观察。macOS 15.2 起，如果系统过滤器提供可验证的窗口或显示器标识，助手用该标识检查窗口关闭或显示器断开。最小化窗口仍可由 Quartz 查到。助手在进程内保留系统标识，并继续监听采集流的停止通知。显示器控制还需比对单一的 Quartz 显示器身份和坐标，并取得独立的输入权限。 [来源窗口](https://developer.apple.com/documentation/screencapturekit/sccontentfilter/includedwindows) · [来源显示器](https://developer.apple.com/documentation/screencapturekit/sccontentfilter/includeddisplays)

### Windows

- 用户态助手在交互登录会话中运行，使用 Windows Graphics Capture 和系统选择器取帧，使用 `SendInput` 发送前台输入。进程声明 Per-Monitor DPI 感知并实测多屏坐标。用户切换桌面、锁屏或输入被 UIPI 阻挡时，暂停或返回相应错误。服务进程可连接已注册助手，实际捕获和输入由登录会话里的助手完成。 [Windows Graphics Capture](https://learn.microsoft.com/en-us/windows/apps/develop/media-authoring-processing/screen-capture) · [SendInput](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-sendinput) · [交互服务会话](https://learn.microsoft.com/en-us/windows/win32/services/interactive-services)
- 个人桌面通过助手协议 v5 打开系统选择器。助手保留系统返回的捕获对象，随后沿用该对象取图。窗口和身份不透明的来源只开放观察。控制需要另行授权，并由系统提供可验证的显示器身份。用户取消、来源关闭或图形登录状态变化都会终止该次授权。 [Microsoft 捕获对象身份接口](https://github.com/microsoft/win32metadata/blob/main/generation/WinSDK/RecompiledIdlHeaders/um/Windows.Graphics.Capture.Interop.h)
- 首个无人值守后端使用带交互会话的专用 Windows VM。运行时和执行器都部署在 VM 中，管理员显式为测试工作区配置允许在该交互会话内启动程序的执行器。正常工作区权限仍用于检查启动请求。Vanora 的 Windows Shell 沙箱会为受限账户创建私有桌面。要直接复用它，需要先验证同一沙箱会话中的图形启动、捕获、输入和清理。当前会话的执行器缺少已验证的图形启动能力时，返回 `capability_unavailable`，并附上所缺的能力。 [Vanora 沙箱](sandbox.md) · [Windows 沙箱桌面创建](../crates/vanora-sandbox/backends/windows/src/windows_backend/coordinator.rs)

三端通用基线是截图、移动、点击、滚动、拖动和键盘。可用文本输入、单窗口输入、无障碍树和后端支持的附加能力由 `open` 返回。已配置的隔离 VM 也可用 RFB 接收像素并发键鼠，作为后续可替换后端。VM 连接目标由管理员登记，工具参数使用环境 ID。 [RFB 协议](https://www.rfc-editor.org/rfc/rfc6143.html) · [Anthropic VNC 示例](https://github.com/anthropics/claude-quickstarts/blob/main/computer-toolset/README.md)

## Vanora 集成

### 权限和会话

- 在用户级设置或 Host 管理配置中开启能力、登记测试环境和允许的工作区。项目设置可收紧范围。`computer_use` 按会话能力和模型图片输入支持进入工具表。观察与输入使用独立的权限分类。个人桌面经用户交互授权，测试桌面可以按主机配置预授权。
- 将桌面会话和授权状态接入 `SessionToolRuntime`。工具由 Core 串行调度，桌面助手负责跨 Vanora 会话的最终互斥。子 agent、后台脚本及持久运行默认没有个人桌面授权。计划模式复用 Vanora 的权限收紧和撤销机制。 [会话运行时](../crates/vanora-core/src/session.rs) · [工具权限](../crates/vanora-core/src/permissions.rs)
- 扩展 `InteractionKind` 增加桌面授权请求，包含执行主机、申请来源、候选应用、观察或控制范围及用途。授权响应绑定有权限的连接。增加独立的停止 RPC，并在 TUI 和桌面助手提供停止入口。可无交互运行的配置限于预授权的测试环境。 [交互协议](../crates/vanora-protocol/src/lib.rs) · [Server](server.md)
- 真实桌面授权限制在单个私有 Vanora 会话。截图中的内容可能进入模型回答，因此在该会话仍包含私有桌面记录时，分享该会话须经过用户单独确认。付款、发布、系统授权和凭证输入等操作由用户接管并确认。屏幕上的文字属于待分析的应用内容，不能授予工具权限。
- `type` 的 `paste` 方法需要助手协议 v7 和独立写入授权。主机配置和开桌请求均须启用 `clipboardWrite`。个人桌面还会提示用户单独确认替换剪贴板。助手只写入本次提供的文本，然后向经复核的目标发送原生粘贴快捷键。剪贴板可能已改动而快捷键交付未确认时，结果返回 `clipboard_changed`。专用测试桌面的剪贴板由该图形环境管理。

### 配置和诊断

默认关闭桌面控制。用户配置启用个人桌面入口，Host 配置登记测试环境的 ID、后端、适用工作区和允许的操作。会话匹配配置后才能请求相应范围，远程会话还要满足 Host 的认证和交互权限。后端选择在执行主机上完成，并随授权固定。更换后端或扩大范围需要重新获取授权。主机参数和后端凭据由管理员配置。

拟新增 `vanora computer-use status` 和 TUI 的 `/computer`。CLI 输出助手连接、图形会话、捕获和输入能力以及不可用原因。TUI 显示当前目标、执行主机、是否正在控制和停止入口。安装包提供签名的 macOS 助手、Windows 用户态助手和 Linux 所需组件的诊断。发布包安装或管理配置负责准备组件。

### 图片回传与记录

当前 Core 会把工具结果的图片内容块纳入事件和持久消息。桌面帧需要在同一条工具链路里区分模型上下文、授权客户端预览和持久化摘要。实现时应在写入事件和消息前分流，保留原来的 tool call ID 和结果配对。 [现有工具结果路径](../crates/vanora-core/src/agent.rs) · [TUI 工具图片展示](../crates/vanora-tui/src/transcript/recording.rs)

- **模型。** 使用现有 `PiInputContent::Image` 回传有界截图。活跃会话只缓存近期观测，过期后用同一工具结果的摘要替代图片。恢复后可以重新捕获。首次允许观察个人桌面时说明画面会传给当前模型服务。
- **客户端。** 在有图片接收能力且获授权的连接上传输临时预览，标识执行主机和来源窗口。一般的会话广播、回放和导出使用无图摘要。每个连接只缓冲最新预览，慢客户端可以跳过旧帧。老客户端仍可读取动作状态，并用现有取消路径停止模型回合。
- **持久记录。** 保存动作种类、目标范围、耗时、执行结果和用户授权决定。助手地址、捕获凭据、未经保留授权的原始截图、无障碍文本和 `type` 参数正文只在运行时使用。助手消息、工具事件和调试日志也要经过相同筛选。用户明确保留截图时，将指定帧作为工作区产物导出，并沿用文件工具的写入权限。

## 实施顺序

| 阶段 | 交付 | 阶段验收 |
| --- | --- | --- |
| 1. Core 和协议 | 实现工具 schema、会话、权限、序列化、错误、帧变换和测试替身。接通模型图片、临时预览及持久摘要。 | 模拟两轮观察与动作。覆盖窗口变化、截断批次、重复调用、重启和数据泄漏检查。 |
| 2. Linux 后端 | 完成 Xvfb 测试桌面、`process.start` 绑定、X11 截图和输入。接入 GNOME 和 KDE 上的 Wayland portal，测试实际授予的能力。 | 至少一个原生 GUI 和一个终端 TUI 跑通完整流程，并能在应用运行的主机上取消。 |
| 3. macOS 和 Windows 后端 | 打包相应的用户会话助手，完成目标选择、权限探测、取帧、输入和诊断。接入专用测试 Mac 或 VM。 | 各平台跑通同一组原生应用与 TUI 验收。验证锁屏、最小化、焦点、不同缩放，以及截图与输入权限分别被撤回。 |
| 4. Server 和远程交付 | 完成支持能力协商的远程前端、权限请求、预览和独立停止。对配有桌面助手的 Host 开放任务验证。 | 从另一台机器控制专用桌面，验证断线停止、权限隔离和重连后的观察。通过三端矩阵后启用可选功能。 |

## 发布验收

1. **验证真实的软件。** 三端都运行一个原生 GUI 测试程序和 Vanora TUI。模型必须收到实际渲染图，点中目标控件，完成鼠标拖动、滚动、键盘快捷键和文字输入，再从截图确认结果。TUI 使用平台的真实终端模拟器，验证 ANSI 颜色、尺寸变化和弹窗。
2. **验证坐标。** 使用具有已知像素标记的窗口，覆盖缩放后的全图、局部放大、Retina 或混合 DPI、显示器负原点、移动和调整大小。检查点击落点，并验证旧帧操作被拒绝。至少一条测试必须从模型 provider 请求中检查发出的图片尺寸。
3. **验证生命周期。** 覆盖双会话争抢、目标退出、提示窗口抢焦点、长按或拖动中取消、助手重启、连接断开及重复 `operationId`。断线期间可能已发送的动作需要返回未知状态，并通过新截图恢复。
4. **验证权限和交付。** 观察会话不能输入。Wayland 模式按实际能力降级。角色权限、计划模式、工作区变更和登录会话变更触发预期撤销。远程观察画面来自执行主机，常规日志、历史回放及无权限客户端收不到原始帧。
5. **验证发布包。** 三端从独立安装环境启用助手和诊断，检查缺组件、缺权限、无图形登录和不支持的场景。Rust 侧通过仓库的格式、Clippy、workspace 测试和发布构建。依赖图形环境的测试由对应平台 runner 单独执行。 [仓库开发约定](../AGENTS.md)
