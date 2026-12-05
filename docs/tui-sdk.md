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

Open **TUI margins** in Vanora's `/settings` to adjust the outer margins in
either screen mode. Use ← and → on **Size** to set all four edges together to
a value from 0 to 16. The default is **1**, and **0** removes the margin. The
TUI reduces the size equally on all edges when the terminal is small. Press
Enter to apply the setting across tabs. `tuiMargins` stores the numeric size in
`settings.json`.

`Panel::focused_input` exposes the focused widget's text and mount address.
The application uses that address to match asynchronous input to the same
mounted widget and handles its own clipboard shortcuts and copy policy.
