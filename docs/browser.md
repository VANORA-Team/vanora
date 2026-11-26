# Managed browser control

A local Vanora TUI session can start a browser for the agent to inspect and
operate. Each session owns its browser process and temporary profile. The
browser starts with a separate set of tabs, cookies, and settings.

## Start and stop

```text
/browser start chromium
/browser start firefox --headless
/browser status
/browser stop
```

Use a locally installed Chrome or Chromium, or Firefox. Firefox also requires
[geckodriver](https://firefox-source-docs.mozilla.org/testing/geckodriver/).
Vanora searches for the browser and driver locally. To use a specific binary,
set `VANORA_CHROMIUM`, `VANORA_FIREFOX`, or `VANORA_GECKODRIVER` before starting
the TUI.

The default opens a visible browser window. With `--headless`, the browser still
renders pages and captures their pixels. Closing the session releases its
browser and invalidates its tab and element references.

## Agent workflow

Ask the agent to open the development server, verify a page interaction, and
take a screenshot. The `browser` tool supports listing and opening tabs,
navigation and closing, snapshots, clicks, filling, key presses, scrolling,
and viewport screenshots.

Actions address explicit tab IDs. Click and fill use the element references
from a snapshot. Take another snapshot after navigation, reload, or a stale
reference error. After a delivery error of `unknown`, inspect the page before
choosing what to do next. Vanora does not replay a write after losing its
acknowledgement.

Screenshots reach an image-capable model as image input. Browser snapshots
and pixels are temporary observations. The persisted tool results contain
operation metadata.

## Permissions and transport

Browser control is local to its owning TUI session. The model uses the existing
tool rules and outside-sandbox approval policy. Plan mode and read-only
sessions prohibit browser tool execution.

Chromium uses [Chrome DevTools Protocol](https://chromedevtools.github.io/devtools-protocol/)
over a private process pipe. Firefox uses
[WebDriver BiDi](https://w3c.github.io/webdriver-bidi/) on loopback through the
managed geckodriver session. Model-facing tool parameters do not expose driver
endpoints or arbitrary protocol commands.

On Linux, Chromium uses its default temporary directory for internal sockets
when `TMPDIR` is too long for a Unix socket address. The managed profile remains
in Vanora's temporary directory.

## Run native verification

Install the engine binaries and set the overrides above if needed. Run each
test family in the intended platform environment.

```sh
cargo test --locked -p vanora-browser --test native -- --ignored
cargo test --locked -p vanora-cli --test browser_tui -- --ignored
```

Set `VANORA_BROWSER_TEST_VISIBLE=1` to check visible mode. Record the operating
system, browser and driver versions, and whether the display is physical or
virtual. The browser conformance test exercises both tab targets, image pixels,
trusted input, reference invalidation, and clean shutdown. The TUI test checks
actual rendered pixels arriving in a loopback model request.

Set `VANORA_BROWSER_TEST_BINARY` to an absolute path to exercise an installed
or release Vanora binary with the same TUI test.
