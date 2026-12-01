# Managed browser control

The `browser` tool operates a managed browser owned by its session. A browser
must already be running; the tool does not launch one, and the TUI no longer
provides a launcher. Managed Chromium and Firefox instances use temporary
profiles, separate from your everyday browser profile. On Unix, a Firefox
controller that exits releases a pipe to stop its browser process group.
A separate process then removes the private profile. The next Firefox
launch also reclaims abandoned profiles from interrupted startups.

## Agent workflow

With a running managed browser, the `browser` tool supports listing and opening tabs,
navigation and closing, snapshots, clicks, filling, key presses, scrolling,
and viewport screenshots.

Actions address explicit tab IDs. Click and fill use the element references
from a snapshot. Take another snapshot after navigation, reload, or a stale
reference error. After a delivery error of `unknown`, inspect the page before
choosing what to do next. Vanora does not replay a write after losing its
acknowledgement.

If a browser command is cancelled while awaiting its reply, Vanora retires
that connection before sending another command.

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

Install Chromium or Chrome, or install Firefox and geckodriver. Run the native
test in the intended platform environment.

```sh
cargo test --locked -p vanora-browser --test native -- --ignored
```

The native test checks rendered pixels, input, reference invalidation, and
clean shutdown.
