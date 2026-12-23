# Managed browser control

The `browser_use` tool operates an already-running managed browser owned by the
session; it does not launch a browser process itself. Managed Chromium and
Firefox instances use isolated temporary profiles that are removed on shutdown
(and reclaimed on the next Firefox launch after an interrupted startup).

The tool was previously named `browser`. Saved tool rules and recorded
transcripts that still use `browser` keep working and are treated as
`browser_use`; tool names match case-insensitively. The stdio lifecycle
requests (`browser_start`, `browser_status`, and `browser_stop`) keep their
names because they are not tool calls.

[Termux](termux.md) can open links in the Android browser. Managed Chromium
and Firefox sessions require a supported desktop runtime.

## Agent workflow

Supported actions are listing, opening, navigating, and closing tabs, snapshots,
clicks, filling inputs, key presses, scrolling, and viewport screenshots.

Actions require an explicit tab ID; `click` and `fill` use element references
from the latest snapshot. Re-snapshot after navigation, reload, or a stale
reference error. If a write returns delivery error `unknown`, inspect the page
before retrying; Vanora never replays unacknowledged writes. Cancelling a
command while awaiting a reply retires the connection before sending another
command.

A page that cannot be loaded, starts a download, or takes longer than 20 seconds
returns `navigation_failed`, and the browser stays open with its other tabs.
With delivery `unknown` the page may still be loading, so look at the tab again
later. The browser only stops when its connection is lost or when input was not
acknowledged.

Screenshots are passed directly to image-capable models. Snapshots and pixel
buffers are transient observations; persisted tool results keep only operation
metadata.

## Permissions and transport

Browser control is scoped to its owning local session and governed by tool
rules and the outside-sandbox approval policy. Plan mode and `read-only`
sessions disallow browser calls.

Chromium connects via
[Chrome DevTools Protocol](https://chromedevtools.github.io/devtools-protocol/)
over a private process pipe. Firefox connects via
[WebDriver BiDi](https://w3c.github.io/webdriver-bidi/) on loopback through a
managed `geckodriver` session.

On Linux, if `TMPDIR` is too long for a Unix socket address, Chromium places
internal sockets in its default temp directory while keeping the profile in
Vanora's temp directory.

## Run native verification

With Chromium/Chrome or Firefox + `geckodriver` installed:

```sh
cargo test --locked -p vanora --test browser_native -- --ignored
```

This verifies rendered pixels, input, reference invalidation, and clean
shutdown.
