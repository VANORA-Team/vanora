# Computer Use

`computer_use` lets an image-capable model inspect and operate a configured
test desktop or a user-selected local desktop source (native apps, web pages,
simulators, or terminal TUIs). The helper runs on the machine owning the
graphical session. See [Design](computer-use-design.md).

## Enable a test desktop

Create `~/.vanora/computer-use.json` on the execution host (or set
`VANORA_COMPUTER_USE_CONFIG` to an absolute file path). All file and directory
paths must be absolute:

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

- `control` defaults to `false` (observation only). When `true`, the model can
  pass the returned `desktopSessionId` to `bash` to launch apps on that display
  and send screenshots/actions. Omit `desktopSessionId` (or pass `null`) for
  ordinary commands.
- On a dedicated macOS or Windows graphical test login, use
  `"launch": {"kind": "current_session"}`.
- Add `"clipboardWrite": true` alongside `"control": true` (and request it on
  `open`) to enable `{"type":"type","method":"paste","text":"..."}` (up to
  4 KiB printable UTF-8; replaces the desktop clipboard and sends the platform
  paste shortcut; requires helper protocol v7).
- For a dedicated X11 AT-SPI bus, set `launch.accessibilityBus` (e.g.
  `unix:path=/path/to/test-display/at-spi-bus`); Vanora forwards it to the
  helper and sets `AT_SPI_BUS_ADDRESS` for launched apps.

`bash` launches still obey command permissions; if the shell sandbox blocks the
display socket, launching requires an authorized out-of-sandbox command. Run
untrusted projects inside a dedicated test account or VM. Ending a grant
releases input and terminates process sessions launched under it (see
[Shell sandbox](sandbox.md)).

### Verify a delegated Host task

On the destination Host, set the test desktop's `workspace` to the task's
execution directory. Tasks submitted with owner credentials can open that test
desktop for the duration of their foreground run. Use `/host-task` (`Enter` to
attach) to inspect or manage the grant; completing or cancelling the run closes
it (see [Host tasks](server.md#delegate-work-to-another-host)).

## Connect a Windows service to a test desktop

In an unlocked dedicated graphical login, start the helper listener with the
service runtime's account SID (use `--runtime-session` if the runtime is not in
session `0`):

```powershell
.\vanora.exe computer-use listen --name gui-tests --runtime-sid $runtimeSid --allow-control
```

The listener prints the helper SID and session ID. Reference them in the
runtime account's `.vanora/computer-use.json`:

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

Both sides verify peer SID and Windows session ID over the local named pipe
([Windows named pipe security](https://learn.microsoft.com/en-us/windows/win32/ipc/named-pipe-security-and-access-rights)).
Update `sessionId` if the login session changes. When the runtime disconnects,
the listener waits for the helper to confirm input release before accepting
another connection (exiting with an error if release fails).

Pass `--allow-clipboard-write` with `clipboardWrite: true` to enable paste.
Start test applications directly in the graphical login; `bash` with
`desktopSessionId` returns `capability_unavailable` from a service runtime.

## Expose a test desktop over MCP

Launch as a local stdio MCP `2025-11-25` server:

```sh
vanora computer-use mcp --workspace /path/to/project --environment gui-tests
```

Defaults to observation; pass `--allow-control` (with `control: true`) for
input and `--allow-clipboard-write` (with `clipboardWrite: true`) for paste.
`close` interrupts any in-flight input call (which keeps its request ID without
a frame) and succeeds once input is released. Closing the client connection
ends the grant.

`status` (and MCP `structuredContent`) includes `executionHost`, the OS
hostname running the grant. Partial input batches report `completedActions`,
`failedActionIndex`, and `delivery` for the failed action (`not_sent` if
cancelled between actions).

## Share a local desktop source

Add a `personalDesktop` entry (`helper`, `args`, `workspace`, optional
`control` and `clipboardWrite`) to `~/.vanora/computer-use.json`. When
requested, Vanora prompts for authorization before target selection and sends
captured images to the active model service. Windows can be shared for
observation; global input requires selecting a display. Clipboard write
permission prompts separately per grant; if clipboard text changed before the
paste shortcut could be confirmed, the call returns `clipboard_changed`.

- **macOS:** source-scoped observation uses the system sharing picker
  (`Vanora.app` + helper protocol v8) without requiring a global Screen
  Recording grant. Stop sharing from the menu bar. Control and configured test
  desktops require Screen Recording (and Accessibility for input) in System
  Settings.
- **Windows:** opens the Windows Graphics Capture picker (helper protocol v5).
  Control requires a display whose identity Windows exposes; windows and opaque
  sources are observation-only.

If a grant is paused or revoked before a model response begins, pending desktop
observations are stripped from the request. Requests carrying desktop
observations use SSE on Codex and disable provider continuation where supported.

To save the latest frame to a new workspace-relative `.png` in an interactive
session with file writes enabled, ask Vanora to export it and confirm the
prompt.

## Platform setup

Run `vanora computer-use status` on the execution host (`--display :91` on X11)
to verify backend capabilities.

| Platform | Requirements |
| --- | --- |
| Linux X11 | Reachable local X11 display with Composite and XTEST (e.g. Xvfb). |
| Linux Wayland | XDG ScreenCast portal (plus RemoteDesktop portal for control and clipboard access for paste), `gst-launch-1.0`, and GStreamer plugins `pipewiresrc`, `videoconvert`, `videoflip`, `pngenc`, `fdsink` (`gst-inspect-1.0` reports missing elements). |
| macOS | Unlocked graphical login on macOS 14+. Grant `/Applications/Vanora.app` Screen Recording for test desktops/control and Accessibility for input. |
| Windows | Unlocked interactive desktop with Windows Graphics Capture. Helper must run in the same login session and integrity level as the target. |

### Platform notes

- **Wayland:** PipeWire orientation metadata is applied automatically; set
  `VANORA_COMPUTER_USE_WAYLAND_VIDEO_DIRECTION=vert` (default `auto`) if a KWin
  virtual output sends unflagged inverted frames. Output layout changes (rotate,
  scale, move, add/remove) end active control grants and release held keys.
  Multi-output setups support pointer input on the selected stream; keyboard
  and paste require a single output. On KDE, small wheel steps may be delivered
  as smooth axis events and ignored by discrete-step controls.
- **macOS:** lock, sleep, session switch, target close/disconnect, or revoked
  permissions end the grant (checked on idle helpers too). Keyboard/paste
  verifies focus via Accessibility and dispatches directly to that app; for
  display grants, the focused window must fit inside the display (otherwise
  `target_unsafe`).
- **Windows:** keyboard, paste, and focus-following wheel input require the
  foreground window to fit inside the shared display.

### Accessibility snapshots and `invoke`

- **macOS & Windows:** `accessibility` reads control roles, labels, and visible
  static text (skipping password fields; display grants require the focused
  window inside the display; macOS requires Accessibility permission).
- **Linux X11:** matches windows whose PID, title, and bounds uniquely match an
  AT-SPI window. Set `launch.accessibilityBus` for test desktops or
  `VANORA_COMPUTER_USE_X11_A11Y_BUS` for personal desktops. Wayland portal
  sources currently support screenshot observation only.
- **`invoke`:** when a control snapshot returns `invokable`, pass
  `desktopSessionId`, `snapshotId`, and `elementId`. References expire after
  60 s or on any new snapshot, input call, target change, or failed full
  screenshot (which also drops the prior tree from model context). Supported on
  macOS (buttons, checkboxes, radio buttons), Windows (UI Automation Invoke),
  and X11 test desktops (focused GTK 3 buttons with a single default click).

### macOS packaging and signing

Install `vanora-aarch64-apple-darwin.pkg` (Apple Silicon) or
`vanora-x86_64-apple-darwin.pkg` (Intel). The installer places `Vanora.app` in
`/Applications` and symlinks `/usr/local/bin/vanora` (move any existing manual
binary aside first). Point `helper` at `/usr/local/bin/vanora` with
`["computer-use", "helper"]`. In System Settings → Privacy & Security, grant
permissions to `/Applications/Vanora.app`.

Build the installer locally from the repository root:

```bash
python3 scripts/build-release.py
bash crates/vanora/src/desktop/macos/build-installer.sh target/release/vanora target/Vanora.pkg
```

Builds default to an ad hoc app signature and unsigned installer. For signed
releases, install the certificates in the keychain and set
`VANORA_MACOS_HELPER_SIGNING_IDENTITY` (Developer ID Application) and
`VANORA_MACOS_INSTALLER_SIGNING_IDENTITY` (Developer ID Installer). Keep the
bundle ID and signing identity stable across releases so macOS preserves
permissions. For public distribution, notarize the package with Apple
([notarization guide](https://developer.apple.com/documentation/security/notarizing-macos-software-before-distribution)).

## Verification

Unit, protocol, capture pipeline, and cancellation tests (add `-- --ignored`
for private Xvfb integration tests):

```sh
cargo test -p vanora --lib --locked protocol::computer_use::
cargo test -p vanora --lib --locked desktop::
```

### Platform smoke scripts

Run from a dedicated graphical login against an installed package (Python 3 +
Tk required for loopback provider/input modes; use separate evidence directories
when combining them):

```sh
bash crates/vanora/src/desktop/macos/smoke.sh /Applications/Vanora.app
```

```powershell
powershell -NoProfile -File crates/vanora/src/desktop/windows/smoke.ps1 -VanoraPath C:\path\to\vanora.exe
```

| macOS flag | Windows flag | Checks |
| --- | --- | --- |
| `--verify-provider <dir>` | `-VerifyProvider <dir>` | Saves model-delivered PNG and receipt via loopback provider. |
| `--verify-input <dir>` | `-VerifyInput <dir>` | End-to-end click, drag, move, scroll, F5, and text entry. |
| `--verify-clipboard` | `-VerifyClipboard` | Unicode paste into a native editor (overwrites clipboard). |
| `--verify-revocation` | `-VerifySessionLock` | Interactive screen lock (plus Accessibility / Screen Recording toggle on macOS). |
| `--verify-native-picker` | `-NativePicker` | System source picker cancel, observation, and input rejection (`-NativePickerDisplayControl` adds monitor control on Windows; run macOS with Screen Recording off). |
| `--verify-negative-origin` | *(arrange secondary monitor left/above)* | Negative-origin display coordinate mapping and crop clicks. |
| — | `-VerifyMixedDpi` | Cross-DPI window move, stale-frame rejection, and fresh crop clicks. |

For the Windows service pipe path, run
[`windows_service_bridge_smoke.py`](../crates/vanora/src/runtime/computer_use_transport/fixtures/windows_service_bridge_smoke.py)
(`fixture --help` in the interactive login; `verify --help` from an elevated
console against a session-0 service).

### Targeted ignored tests

| Test / script | Required environment / setup |
| --- | --- |
| `cargo test -p vanora --lib --locked installed_desktop_helper_observes_the_selected_window -- --ignored` | `VANORA_DESKTOP_SMOKE_BINARY`, `VANORA_DESKTOP_SMOKE_WINDOW`, optional `VANORA_DESKTOP_SMOKE_X11_DISPLAY` (leave `VANORA_MACOS_DESKTOP_HELPER` unset on macOS). |
| `cargo test -p vanora --lib --locked installed_desktop_helper_invokes_the_selected_control -- --ignored` | Same as above, plus `VANORA_DESKTOP_SMOKE_INITIAL_LABEL` and `VANORA_DESKTOP_SMOKE_ACTIVATED_LABEL`. |
| `cargo test -p vanora --lib --locked desktop::linux::x11::tests::accessibility_runtime -- --ignored` | Linux: `dbus-run-session`, AT-SPI bus service, Python 3 with D-Bus and GTK 3. |
| `cargo test -p vanora --lib --locked installed_wayland_helper_drags_as_its_first_input -- --ignored --nocapture` | Wayland with GTK 4 + PyGObject and `VANORA_DESKTOP_SMOKE_BINARY`. |
| `python3 crates/vanora/src/runtime/computer_use_transport/fixtures/installed_provider_smoke.py` | `--vanora <bin> --workspace <dir> --environment <id> --window "<title>" --evidence-dir <dir>` (or `--ephemeral --verify-input --display :91` on X11). |
| `cargo test -p vanora --lib --locked installed_terminal_renders_computer_use_preview -- --ignored --nocapture` | True-color terminal in a separate graphical session from the preview fixture (`terminal_preview.py`); set `VANORA_DESKTOP_SMOKE_BINARY`, `VANORA_DESKTOP_SMOKE_WINDOW`, `VANORA_TERMINAL_SMOKE_TUI_PID`, `VANORA_TERMINAL_SMOKE_ARTIFACTS` (empty dir), and optional `VANORA_DESKTOP_SMOKE_X11_DISPLAY`. |
