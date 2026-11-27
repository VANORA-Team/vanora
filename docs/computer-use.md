# Computer Use

Vanora's `computer_use` tool lets an image-capable model inspect and operate a graphical test desktop or a desktop source selected by the user. It can verify the actual rendering of a native app, browser page, simulator, or terminal running a TUI. The desktop helper runs on the machine that owns the graphical session. [Design](computer-use-design.md)

## Enable a test desktop

Create `~/.vanora/computer-use.json` on the execution host. The user's configuration lists which test desktops are available to a workspace. The helper path, workspace, and any authority file are absolute paths. This example assumes an existing dedicated X11 display `:91` with a valid Xauthority file.

Set `VANORA_COMPUTER_USE_CONFIG` to an absolute configuration file path when launching a Vanora process with its own desktop settings.

```json
{
  "testDesktops": {
    "gui-tests": {
      "helper": "/path/to/vanora",
      "args": ["computer-use", "helper"],
      "workspace": "/path/to/project",
      "control": true,
      "launch": {
        "kind": "x11",
        "display": ":91",
        "xauthority": "/path/to/test-display/Xauthority"
      }
    }
  }
}
```

`control` defaults to `false`. With control enabled, the model can open the desktop, use `bash` with its returned `desktopSessionId`, and navigate the application by taking screenshots and sending actions. The helper and subprocess use the same configured X11 display and authority. On a dedicated macOS or Windows graphical test login, use `"launch": {"kind": "current_session"}` to launch the app in that login.

For ordinary shell commands, omit `desktopSessionId` or pass `null`.

To allow clipboard writes, add `"clipboardWrite": true` alongside `"control": true`. The model requests the same flag when opening a control grant. Paste is available when the resulting session reports `capabilities.clipboardWrite`. An `act` with `{"type":"type","method":"paste","text":"Example"}` replaces the desktop clipboard with that text and sends the platform paste shortcut to the verified target. It accepts up to 4 KiB of printable UTF-8. This requires helper protocol v7 and a backend with clipboard support.

If the dedicated X11 desktop has its own AT-SPI bus, set `launch.accessibilityBus` to its single local Unix address, such as `unix:path=/path/to/test-display/at-spi-bus`. Vanora passes the address to the helper and sets `AT_SPI_BUS_ADDRESS` for applications launched through that desktop grant. Configure a bus belonging to the dedicated test session.

A `bash` launch still goes through command permission checks. If the configured shell sandbox keeps the test display socket or desktop out of reach, the launch requires an explicitly authorized command outside that shell sandbox. Run untrusted test projects in a dedicated test account or VM so this access remains within the test environment. When a grant ends, Vanora releases input and terminates still-running process sessions it started through that grant. [Shell sandbox](sandbox.md)

### Verify a delegated Host task

On the destination Host, set the test desktop's `workspace` to the project directory selected when submitting the task. A task submitted with the destination's owner credentials can use the matching test desktop during its foreground run. The desktop settings come from the destination Host's user configuration. The model runs project commands from the selected directory inside the verified private checkout, with the destination's command policy in effect.

Open the task details through `/host-task` and press Enter to attach to its session. Use `/computer preview`, `/computer pause`, `/computer resume`, or `/computer stop` to inspect and control its grant. The task run owns the grant. Closing the preview leaves the task running, and completing or cancelling the run closes its grant. [Host tasks](server.md#delegate-work-to-another-host)

## Connect a Windows service to a test desktop

Start the helper listener from an unlocked, dedicated graphical login using the unpacked Windows build. Set `$runtimeSid` to the account SID of the service runtime or the enabled SID of that service. A Windows service ordinarily runs in session 0. Set `--runtime-session` for a runtime in a different Windows session.

```powershell
.\vanora.exe computer-use listen --name gui-tests --runtime-sid $runtimeSid --allow-control
```

The listener prints the helper account SID and session ID. In the runtime account's `.vanora/computer-use.json`, use a `windowsPipe` entry for each registered test desktop. Replace the workspace, helper SID and session ID below with the values for the actual deployment.

```json
{
  "testDesktops": {
    "gui-tests": {
      "workspace": "C:/work/project",
      "windowsPipe": {
        "name": "gui-tests",
        "helperSid": "S-1-5-21-100-200-300-1001",
        "sessionId": 2
      },
      "control": true
    }
  }
}
```

The listener grants pipe access to the configured runtime SID and accepts the configured Windows runtime session. The runtime checks the pipe owner's SID and the helper's Windows session before exchanging desktop messages. The endpoint is local to that machine. Keep the listener running in the test login and update the runtime configuration if that login's session ID changes. [Windows named pipe access rights](https://learn.microsoft.com/en-us/windows/win32/ipc/named-pipe-security-and-access-rights)

When the runtime disconnects, the listener closes the helper's input and waits for the helper to release desktop input before accepting another connection. The listener exits with an error if the helper cannot confirm release.

Observation is the default. Enable control with `--allow-control` in the graphical login and `control: true` in the runtime configuration. Clipboard writes also require `--allow-clipboard-write` and `clipboardWrite: true`. Start test applications in the graphical login. With an active registered Windows control grant, desktop-bound `process.start` returns `capability_unavailable` because the service has no verified launcher in that login.

## Expose a test desktop over MCP

An MCP 2025-11-25 client can launch this command as a local stdio server.

```sh
vanora computer-use mcp --workspace /path/to/project --environment gui-tests
```

The command exposes the `computer_use` tool for that configured test desktop. The default grants observation. To allow input, start the server with `--allow-control` and enable `control` for the named environment. Use the same `open`, `select`, `observe`, and `accessibility` calls as in Vanora. The MCP response includes the image and any live accessibility data returned by the selected source. A `close` for the active desktop session interrupts an in-flight input call. The close succeeds after the helper confirms input release. The interrupted call retains its own request ID and omits the frame. Closing the client connection ends the desktop grant. [MCP stdio transport](https://modelcontextprotocol.io/specification/2025-11-25/basic/transports#stdio)

For paste, also pass `--allow-clipboard-write` and enable `clipboardWrite` in the environment configuration. The client requests clipboard access when opening a control grant.

A successful `computer_use` `status` call includes `executionHost` alongside the session state. This is the operating system hostname of the Vanora process running the desktop grant, including when a registered Host runs a remote task. MCP includes the same field in `structuredContent`.

## Share a local desktop source

In the local TUI, add a `personalDesktop` entry to the same user configuration. Set its `helper`, `args`, `workspace`, and optional `control` fields as above. When the model requests the source, Vanora asks the user to authorize observation or control, then prompts for a target. Screen images are sent to the current model service. A single window can be shared for observation. Sending global mouse or keyboard input requires selecting a display.

With `clipboardWrite` enabled for the personal desktop, giving the model control and letting it replace clipboard text are two separate prompts. The clipboard write permission applies to that desktop grant. An action may report `clipboard_changed` if the clipboard was modified but the paste shortcut could not be confirmed. Check the new screenshot before retrying.

On macOS, approve observation in Vanora and choose one window or display in the system sharing picker. Desktop helper protocol v8 and a matching `VanoraDesktop.app` enable this flow without a separate Screen Recording grant. The chosen source provides screenshots. Dismiss the picker to cancel, or use the macOS menu bar sharing control or `/computer stop` to end an active grant. Control and configured test desktops use the Screen Recording permission in System Settings. [Apple ScreenCaptureKit source selection](https://developer.apple.com/videos/play/wwdc2023/10053/?time=1521)

On Windows, approve the request in Vanora and choose the source in the system's Windows Graphics Capture dialog. This requires desktop helper protocol v5. Control requires a display whose identity the system provides to Vanora. A picked window or a source with an opaque identity supports observation. Dismissing the dialog cancels the request. A configured test desktop uses its existing authorization and can open without the interactive dialog. [Windows Graphics Capture](https://learn.microsoft.com/en-us/windows/apps/develop/media-authoring-processing/screen-capture)

Use `/computer status` and `/computer preview` in the TUI to inspect the current grant, including its execution host and selected source. Use `/computer stop` to revoke the grant. Stopping is independent of the model's current call. An open preview reports when no grant remains or when its connection closes. The remote server offers live controls and preview on an explicitly opted-in owner connection. [Server desktop events](server.md)

With desktop helper protocol v6, use `/computer pause` to take over the desktop during the current run. Vanora clears the preview, interrupts the current input batch, and confirms the pause after releasing held keys and buttons. The model can check status while you work. Use `/computer resume` to reuse the grant after Vanora verifies it and captures a fresh frame. Previously issued frames and accessibility references expire. The preview accepts `P` to pause, `R` to resume, and `S` to stop.

When a desktop grant is paused or revoked before the model starts responding, Vanora rebuilds the pending model request without those desktop observations. Requests that carry desktop observations use SSE with Codex and skip provider continuation when the provider supports that option.

In an interactive session with file writes enabled, ask Vanora to save the latest screenshot to a new workspace-relative `.png` path. Confirm the frame and destination when prompted. The file is created in the execution host's workspace and remains after the desktop grant closes. The tool result records the path. If the screenshot is replaced or the desktop grant closes before the save, request a new screenshot.

## Platform setup

| Platform | Requirements |
| --- | --- |
| Linux X11 | A reachable local X11 display with Composite and XTEST. Xvfb can provide a dedicated test display. Run `vanora computer-use --display :91 status` to check capabilities in that display. |
| Linux Wayland | A desktop with the XDG ScreenCast portal and, for control, the RemoteDesktop portal. The chooser grants access to the selected source. Paste also requires clipboard access from the portal. Install `gst-launch-1.0` and the GStreamer `pipewiresrc`, `videoconvert`, `videoflip`, `pngenc`, and `fdsink` elements for image capture. The helper uses the portal's input interface and reports unsupported targets or actions. |
| macOS | A macOS 14 or later graphical login and the signed `VanoraDesktop.app` beside `vanora`. Extract both from the macOS CI archive for your architecture, or build the helper from source. For configured test desktops and local control, grant the helper Screen Recording. For input, also grant Accessibility in System Settings. |
| Windows | An unlocked, interactive Windows desktop with Windows Graphics Capture. Input requires the target to permit normal input at the helper's integrity level. Run the helper in the same login session as the test application. |

On Windows, keyboard input, paste, and wheel input that may follow focus require the foreground window to fit entirely within the shared display.

On Wayland, Vanora applies PipeWire stream orientation metadata before displaying the frame and mapping pointer coordinates. Some KWin virtual outputs return upside-down images without reporting a transform. For a capture you have confirmed is affected, launch Vanora on the desktop host with `VANORA_COMPUTER_USE_WAYLAND_VIDEO_DIRECTION=vert` to flip the frames vertically. The default `auto` uses the stream metadata.

Wayland control also requires access to the compositor's public output metadata from the helper's graphical session. When an output is rotated, scaled, moved, added, or removed, Vanora ends the control grant. The helper checks this layout before each keyboard press, including modifier keys, and during a hold. If it detects a change during a hold, it stops the action and releases the held keys. Open a new grant to obtain current pointer coordinates from the portal.

On a Wayland desktop with multiple outputs, Vanora provides pointer control on the chosen stream. Keyboard input and clipboard paste require a single output because the portal routes keyboard events through the desktop session's focus. [Remote Desktop portal](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.RemoteDesktop.html)

KDE's RemoteDesktop portal can deliver wheel steps as smooth pointer-axis movement. A small scroll may produce no visible change in a control that waits for a whole wheel step. [KDE portal implementation](https://github.com/KDE/xdg-desktop-portal-kde/blob/v6.7.5/src/waylandintegration.cpp#L281-L292)

On macOS, the current desktop grant ends when the helper detects a lock, login-session switch, or sleep. Closing the selected window or disconnecting the selected display ends its scoped grant. Losing Screen Recording closes grants that use that permission. Losing Accessibility closes a control grant. Open a new grant after unlocking or restoring permissions. `computer-use status` checks the graphical login and reports available input capabilities. Vanora checks idle helpers for revocation and clears the preview and any desktop-bound process sessions while the model is waiting.

The macOS helper verifies the focused window through Accessibility before sending keyboard input or pasting. It dispatches keyboard events to the application it verified and releases a held key in that same application. For a display grant, the focused window must fit entirely within the selected display. If the helper cannot confirm the focus or its scope, it returns `target_unsafe`. [Quartz events](https://developer.apple.com/documentation/coregraphics/cgevent)

On macOS and Windows, the `accessibility` action reads control roles, labels, and visible static text in the authorized window. For a display grant, the focused window must fit entirely within the selected display. The model receives the result for the live grant, and tool history keeps the node count and truncation status. Password fields are skipped. Screenshots provide the pixels and coordinate frame for visual verification and pointer input. On macOS, grant Accessibility to the bundled helper to enable this action. [Apple Accessibility API](https://developer.apple.com/documentation/applicationservices/axuielement_h)

When a control grant returns an `invokable` list in its accessibility snapshot, use `invoke` with the `desktopSessionId`, `snapshotId`, and an `elementId` from that list. The reference expires after 60 seconds or when a new snapshot, input operation, target change, or failed full screenshot invalidates it. A failed full screenshot also clears the previous accessibility tree from the next model request. The model can request a fresh tree from an accessible source. An invocation consumes the snapshot and returns a fresh screenshot when available. On macOS, the current bundled helper supports the default press action for eligible buttons, checkboxes, and radio buttons in the focused authorized window. On Windows, eligible visible controls in the foreground window use the native UI Automation Invoke pattern. [Windows UI Automation Invoke](https://learn.microsoft.com/en-us/windows/win32/winauto/uiauto-implementinginvoke)

On Linux X11, select a window whose X11 process ID, title, and bounds uniquely match an AT-SPI window. For a dedicated desktop, set `launch.accessibilityBus` as shown above. For a personal desktop, set `VANORA_COMPUTER_USE_X11_A11Y_BUS` on the execution host to the trusted local AT-SPI bus for that session. Ambiguous windows and toolkits that report different coordinates can still be observed by screenshot. Wayland portal sources currently support screenshot observation. [AT-SPI Accessible interface](https://gnome.pages.gitlab.gnome.org/at-spi2-core/devel-docs/doc-org.a11y.atspi.Accessible.html)

On an X11 test desktop, a focused GTK 3 window can also offer `invoke` for visible, enabled buttons whose AT-SPI bridge supplies a stable identity and a single default click action. Other toolkits can provide read-only snapshots when their window identity matches.

Run `vanora computer-use status` on the execution host to check the selected backend. On Wayland it checks whether the ScreenCast portal advertises display or window capture and verifies that `gst-launch-1.0` runs. When `gst-inspect-1.0` is installed, it also reports which required capture element is missing. Input capabilities stay disabled until a portal grant is opened. For a controlled test, ask the model to open `gui-tests`, launch a fixture app, take a screenshot, exercise a visible control, then confirm what changed in a new screenshot.

### macOS packaging and signing

The macOS CI jobs produce `vanora-aarch64-apple-darwin.tar.gz` and `vanora-x86_64-apple-darwin.tar.gz`. CI extracts each archive, verifies that the CLI and helper match its architecture, and checks the extracted helper's signature.

For private submodules, configure the Actions secret `VANORA_CI_REPOSITORIES_TOKEN` with read access to this repository and its Sandbox and TUI SDK submodule repositories. Self-hosted jobs use runner Git credentials without prompting when the secret is absent. A manual Rust CI run can select `windows_hosted` to build and test on GitHub-hosted Windows. The Linux workspace checks gate all release builds. After they pass, Linux, Windows, and macOS jobs can run in parallel. Windows and macOS run their native workspace checks before compiling their release binaries. Native graphical acceptance uses the resulting package in a dedicated graphical login.

The helper build uses an ad hoc signature by default and verifies the bundle with strict `codesign` checks. For deployments that need a persistent signing identity across updates, install the signing certificate and its private key in the build Mac's keychain and build the helper beside `vanora` with that identity. Keep the bundle identifier and signing identity consistent between releases.

```bash
VANORA_MACOS_HELPER_SIGNING_IDENTITY='Developer ID Application: Your Team (TEAMID)' \
  bash crates/vanora-computer-use/src/macos/build-helper.sh /path/to/install
```

CI accepts the same identity as an Actions variable when the runner's keychain already contains the certificate and private key.

## Verification

`cargo test -p vanora-protocol -p vanora-computer-use --locked` runs the protocol, session, framing, capture pipeline, and cancellation tests. The ignored Xvfb tests create private displays and exercise window capture and input, including scaled and cropped frame coordinates and rejection of an old frame after resizing.

From a dedicated graphical test login, run the smoke script for the unpacked release. On macOS, grant Screen Recording and Accessibility to `VanoraDesktop.app` before running the script. The macOS script verifies the bundle signature and checks the CLI's diagnostic in a temporary installation without the bundle. Both scripts run packaged observation and invocation tests before running the platform's native capture, input, and accessibility fixtures.

```sh
bash crates/vanora-computer-use/src/macos/smoke.sh /path/to/install
```

```powershell
powershell -NoProfile -File crates/vanora-computer-use/src/windows/smoke.ps1 -VanoraPath C:\path\to\vanora.exe
```

Add `--verify-provider /path/to/evidence` on macOS or `-VerifyProvider C:\path\to\evidence` on Windows to save the fixture screenshot that reaches the model and its verification receipt. Python 3 runs the loopback provider check with a temporary observation-only desktop configuration.

Add `--verify-input /path/to/input-evidence` on macOS or `-VerifyInput C:\path\to\input-evidence` on Windows to run the model-driven input scenario. Python 3 with Tk launches a native window in the dedicated graphical login. The loopback provider finds the controls in the actual PNG and issues a click, a held drag, pointer movement, scrolling, F5, and text entry. The fixture records native input, and the provider verifies the repaint and the closed grant. Use separate evidence directories when enabling both provider checks.

The macOS smoke cancels a native key hold after the fixture reports key-down, checks for key-up, and verifies that the fixture can receive another key. The Windows smoke pauses the installed helper during a native key hold, verifies key-up, and checks that resume requires a fresh frame for input. It also minimizes and restores a scoped window, checks that its target ID stays the same, and verifies that destroying the window closes the grant while it is idle.

Add `--verify-clipboard` to the macOS script or `-VerifyClipboard` to the Windows script to verify that the unpacked CLI and helper paste exact Unicode into a native editor and capture its repaint. This opt-in test replaces the test desktop's current clipboard with fixture text.

On macOS, add `--verify-revocation` for the interactive lock and permission tests. When prompted, lock the screen for at least five seconds, then unlock it. The original control grant must stay closed and a new grant must work. Next, turn off Accessibility for `Vanora Desktop`. Its control grant must close while the observation grant still captures the fixture. At the next prompt, turn off Screen Recording and check that the observation grant closes. Restore both permissions after the run.

To verify macOS source-scoped observation, turn off Screen Recording for `Vanora Desktop` and run the macOS smoke script with `--verify-native-picker` by itself. Dismiss the first picker, share the fixture window, and stop sharing from the menu bar. Share the same window again when prompted. The test checks the fixture pixels and input rejection, then closes the fixture window while keeping its application running and checks that the installed CLI revokes the grant.

For a negative-origin macOS display, arrange a display to the left of or above the primary display and add `--verify-negative-origin`. The fixture verifies its Quartz origin and actual backing scale, then checks input coordinates against the scaled screenshot and a crop.

On the dedicated Windows test desktop, add `-NativePicker` to exercise a cancelled chooser, a rejected window control request, and a successful window capture. The script identifies the fixture window at each prompt. On a host where Windows exposes the monitor identity, also add `-NativePickerDisplayControl` and choose the display showing the fixture. The fixture checks that it receives pointer input at the location found in the screenshot.

Add `-VerifySessionLock` to exercise actual Windows session notifications. When prompted, press Win+L, keep the desktop locked for at least two seconds, then unlock the same session. The old control grant must remain closed after unlock, and a new grant must capture the display.

To exercise negative screen coordinates on Windows, arrange a second display to the left of or above the primary display before running the smoke script. The coordinate fixture prefers a suitable display with a negative origin and prints its actual screen origin.

On Windows, add `-VerifyMixedDpi` to move the coordinate fixture between displays with different effective DPI. The test verifies that the old frame cannot send input and checks clicks in a fresh screenshot and crop on the destination display.

For the Windows service path, run the bridge smoke script with Python and Tk on a dedicated test VM. Its `fixture` mode runs from the unlocked graphical login. Its `verify` mode uses an administrator console and a disposable Windows service whose SCM-aware launcher runs the unpacked `vanora serve` in session 0. Point the runtime's OpenAI Responses base URL at the smoke script's loopback provider port, configure the registered test desktop and use the script's fixture credential. When prompted, bring the fixture window to the foreground and keep it focused through the F2 test. The script checks both process identities, rejects an ordinary interactive caller, saves the model's native window PNG, and verifies that `process.start` reports the missing desktop launcher. It terminates the verified disposable runtime during an F2 hold to check early release in the interactive fixture. The `fixture --help` and `verify --help` commands list their arguments. [Windows service smoke script](../crates/vanora-core/src/computer_use_transport/fixtures/windows_service_bridge_smoke.py)

To exercise the unpacked CLI and its private helper connection on X11, macOS, or Windows, open a visible test window with a unique title and contrasting content on a dedicated desktop. Set `VANORA_DESKTOP_SMOKE_BINARY` to the absolute installed `vanora` or `vanora.exe` path and `VANORA_DESKTOP_SMOKE_WINDOW` to the exact window title. For a private X11 display, set `VANORA_DESKTOP_SMOKE_X11_DISPLAY` to its display number, such as `:91`. On macOS, leave `VANORA_MACOS_DESKTOP_HELPER` unset so the installed CLI finds its bundled helper.

```sh
cargo test -p vanora-core --lib --locked installed_desktop_helper_observes_the_selected_window -- --ignored
```

The test checks the installed diagnostics, captures and decodes a PNG of the selected window, verifies the observation grant refuses an action batch, and waits for the helper to release the desktop so another process can acquire it. Wayland uses the portal's native source picker for window selection.

On a dedicated test desktop with a focused button fixture, set `VANORA_DESKTOP_SMOKE_INITIAL_LABEL` to its exact accessible name and `VANORA_DESKTOP_SMOKE_ACTIVATED_LABEL` to its name after one invocation. The corresponding test opens a control grant, verifies that the button changes both its accessible name and captured pixels, and checks that replaying the operation ID or submitting the consumed reference again causes no new invocation.

```sh
cargo test -p vanora-core --lib --locked installed_desktop_helper_invokes_the_selected_control -- --ignored
```

On Linux, `cargo test -p vanora-computer-use --locked accessibility_runtime -- --ignored` verifies the X11 accessibility scope on a private Xvfb display and AT-SPI bus. The fixture requires `dbus-run-session`, the AT-SPI bus service, and Python 3 with D-Bus and GTK 3 bindings.

On a dedicated Wayland desktop with GTK 4 and PyGObject, run the installed helper's first-input regression and select the fullscreen green fixture's display in the native portal chooser. Use the GNOME Activities overview to bring the chooser forward if the fixture covers it. Allow remote interaction, then let the test send the first drag. The fixture reports the actual start and end coordinates. A headless GNOME session without an existing pointer exercises virtual pointer creation.

```sh
VANORA_DESKTOP_SMOKE_BINARY=/path/to/install/vanora \
  cargo test -p vanora-core --lib --locked installed_wayland_helper_drags_as_its_first_input -- --ignored --nocapture
```

### Screenshot delivery to the model

On a dedicated graphical test login, configure a test desktop that uses the unpacked Vanora executable as its helper. Open a visible native test window with a unique title. From the repository root, run the following with Python 3, substituting the installation path, configured workspace, environment ID and window title.

```sh
python3 crates/vanora-core/src/computer_use_transport/fixtures/installed_provider_smoke.py --vanora /path/to/install/vanora --workspace /path/to/project --environment gui-tests --window "Native test window" --evidence-dir /path/to/evidence
```

The installed CLI opens an observation grant and sends the selected window's image to a loopback Responses fixture. The fixture checks the PNG dimensions against the frame metadata and verifies that subsequent model input contains no images once the grant closes. The evidence directory receives `provider-frame.png` and `provider-receipt.json` with the executable and image hashes.

To run the input scenario directly on a private X11 display, pass an absolute path to the unpacked executable.

```sh
python3 crates/vanora-core/src/computer_use_transport/fixtures/installed_provider_smoke.py --ephemeral --verify-input --vanora /path/to/install/vanora --display :91 --evidence-dir /path/to/input-evidence
```

The input scenario also saves `provider-after.png` and `native-input-events.jsonl` with the repaint and the verified event order.

### Native terminal preview

Use a dedicated graphical login with a true-color terminal, such as Windows Terminal, iTerm2, or Kitty. Run the preview source in a separate graphical session from the terminal window so both desktop grants can stay open. On a configured Linux test desktop with GTK 4 and PyGObject, use a desktop-bound `process.start` to launch `python3 crates/vanora-core/src/computer_use_transport/fixtures/terminal_preview.py`. Select **Vanora Terminal Preview Fixture** and observe it. Keep the desktop grant active and attach the installed Vanora TUI to the same server session with owner access.

Give the terminal window a unique title and launch the unpacked Vanora there. On macOS and Linux, write the shell PID (`$$`) to a file before using `exec` to launch Vanora. In Windows Terminal, start Vanora with PowerShell's `Start-Process -NoNewWindow -PassThru`, save the returned object's `Id`, and call `WaitForExit()` on that object so Vanora owns terminal input. Close the preview before starting the test.

Set `VANORA_DESKTOP_SMOKE_BINARY` to the absolute installed executable path, `VANORA_DESKTOP_SMOKE_WINDOW` to the exact window title, and `VANORA_TERMINAL_SMOKE_TUI_PID` to the recorded process ID. Set `VANORA_DESKTOP_SMOKE_X11_DISPLAY` when capturing a private X11 display. Set `VANORA_TERMINAL_SMOKE_ARTIFACTS` to an existing empty directory to save the captured terminal PNGs.

```sh
cargo test -p vanora-core --lib --locked installed_terminal_renders_computer_use_preview -- --ignored --nocapture
```

Follow the prompts in the test output. The test checks the live process's executable path at every capture stage, verifies all four colors after resizing, and checks that Escape dismisses the preview. It then reopens the preview and checks that pressing `S` clears the desktop image while the preview remains open.
