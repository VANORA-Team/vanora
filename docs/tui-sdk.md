# Teahouse TUI SDK

`crates/teahouse` is a pinned Git submodule with its own Cargo manifest,
lockfile, examples, and tests, consumed by the `vanora` package's TUI module
(`crates/vanora/src/tui`) via a path dependency. The pinned release still
uses the Cargo package name `vanora-tui-sdk`.

The SDK provides terminal I/O, frame scheduling, rendering, and reusable
widgets. `crates/vanora/src/tui` holds session state, transcript/composer logic, slash
commands, and the plugin host (see [TUI plugins](tui-plugins.md)).

## Check out and test

Initialize pinned submodules from the repository root:

```sh
git submodule update --init --recursive
```

The SDK URL in `.gitmodules` points to the public GitHub repository over HTTPS.
Use a per-command override when the SDK commit is available from a local repository.
The submodule configuration key retains its old name for existing checkouts.

```sh
git -c protocol.file.allow=always \
    -c submodule.crates/vanora-tui-sdk.url=/path/to/vanora-tui-sdk \
    submodule update --init -- crates/teahouse
```

Run the example and tests using the SDK manifest:

```sh
cargo run --locked --manifest-path crates/teahouse/Cargo.toml --example log_viewer
cargo test --locked --manifest-path crates/teahouse/Cargo.toml
```

## Integration and settings

Vanora's TUI uses the SDK runtime in both screen modes, delegating custom panel
layout through the frame callback, mounting a shared list for the theme picker,
and rendering plugin views as SDK popups.

Outer margins are controlled by **TUI margins** in `/settings` (or `tuiMargins`
in `settings.json`): `0–16`, default `1`, applied equally to all four edges and
automatically shrunk on small terminals.
