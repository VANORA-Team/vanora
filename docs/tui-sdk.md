# Vanora TUI SDK

Vanora pins the independent Rust SDK repository as a Git submodule at
`crates/vanora-tui-sdk`. The SDK has its own Cargo manifest, lockfile, Rust
examples, and tests. The Vanora TUI uses a Cargo path dependency to the pinned
checkout.

The SDK owns terminal I/O, frame scheduling, rendering, and reusable widgets.
The Vanora TUI owns session state, the transcript and composer, slash commands,
and the frontend plugin host. Plugin API documentation and examples belong in
the Vanora repository. See [TUI plugins](tui-plugins.md) for the host contract.

## Check out the SDK

From the Vanora checkout, initialize the pinned submodules.

```sh
git submodule update --init --recursive
```

The SDK URL in `.gitmodules` resolves next to Vanora's Git remote. Use a
per-command override when the SDK commit is available from a local repository.

```sh
git -c protocol.file.allow=always \
    -c submodule.crates/vanora-tui-sdk.url=/path/to/vanora-tui-sdk \
    submodule update --init -- crates/vanora-tui-sdk
```

Run the SDK example and tests using its manifest.

```sh
cargo run --locked --manifest-path crates/vanora-tui-sdk/Cargo.toml --example log_viewer
cargo test --locked --manifest-path crates/vanora-tui-sdk/Cargo.toml
```

The running Vanora TUI uses this runtime for both screen modes. The transcript,
composer, command completion, host and session management, login, and permission
panels keep their application state and Ratatui layout through the frame callback.
The theme picker mounts a shared list and displays its selection in the dock.
The plugin host renders frontend views with SDK popups.

Vanora routes clipboard input by focus. `Ctrl+V` pastes into the focused
field, including search boxes and inputs in SDK popups. `Ctrl+X` or
`Ctrl+Shift+C` copies the focused field. In the model scope editor,
`Ctrl+X` clears the scope and `Ctrl+Shift+C` copies the search text.
Masked credentials accept paste.
In `/resume`, clipboard shortcuts follow the search or rename field while
editing. The delete confirmation keeps its keyboard and mouse focus until
you confirm or cancel.

Click **focus message** or press `Alt+C` to focus a displayed status or
diagnostic. Use the same copy shortcut to copy its full text. Press
`Esc` to return to the previous control. The host uses the SDK's
`Panel::focused_input` to read a plugin input and identify its mount.

On Konsole, Vanora paints the active tab with a rectangular background so its
edges align with the title cells. Powerline symbols can still be used elsewhere
in the status line.
