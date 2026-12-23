# Teahouse TUI SDK

`crates/teahouse` is a pinned Git submodule with its own Cargo manifest,
lockfile, examples, and tests, consumed by `vanora-tui`
(`crates/vanora-tui/src`) via a path dependency. The Cargo package is `teahouse`;
Vanora keeps the `vanora-tui-sdk` dependency alias for its existing imports.

The SDK provides terminal I/O, frame scheduling, streaming text and Markdown
layout, source-based document selection, reusable editing and list state, and
composable widgets. `crates/vanora-tui/src` owns session state, transcript
composition and application-specific presentation, slash commands, and the
plugin host (see [TUI plugins](tui-plugins.md)).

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
    -c submodule.crates/vanora-tui-sdk.url=/path/to/teahouse \
    submodule update --init -- crates/teahouse
```

Run the standalone examples and tests using the SDK manifest:

```sh
cargo run --locked --manifest-path crates/teahouse/Cargo.toml --example log_viewer
cargo run --locked --manifest-path crates/teahouse/Cargo.toml --example single_chat
cargo run --locked --manifest-path crates/teahouse/Cargo.toml --example multi_session
cargo run --locked --manifest-path crates/teahouse/Cargo.toml --example panes
cargo run --locked --manifest-path crates/teahouse/Cargo.toml --example markdown
cargo run --locked --manifest-path crates/teahouse/Cargo.toml --example notebook
cargo run --locked --manifest-path crates/teahouse/Cargo.toml --example pausable_question
cargo test --locked --manifest-path crates/teahouse/Cargo.toml
```

## Integration and settings

Vanora's TUI uses the SDK runtime in both screen modes, delegating custom panel
layout through the frame callback, mounting a shared list for the theme picker,
and rendering plugin views as SDK popups.

Assistant replies, `/btw` answers and agent pages share the Markdown layout
engine. Vanora supplies its theme, syntax palette, supported diagrams, formula
rendering and link policy. Links to a section or a file, which a terminal cannot
follow, show the section's title or the path, and `<details>` blocks are always
open. The transcript cache uses parser checkpoints for
streaming text and source mappings for selection and the scrolled reading
position. The prompt composer uses `EditorLayout`, and edit previews use the
SDK's diff-row formatter. See the [extension guide](../crates/teahouse/docs/extending.md)
for the public APIs available to standalone Ratatui applications.

Open `/settings` and type to filter setting names. Search ignores case and
matches letters in order, so `img` matches **Image width**. Separate words
with spaces or `/` to match them in any order, such as `width image`.
Use `↑`/`↓` or `PgUp`/`PgDn` to navigate and `Enter` to change a value or
open a submenu. `Space` also activates the selection when the search is empty.
`Esc` returns from a submenu with the search intact or closes the settings list.

**TUI margins** in `/settings` (`tuiMargins` in `settings.json`) sets the outer
inset in terminal cells. `0` places the frame at the terminal edges. `1` leaves
one column on each side and one row above and below. The setting ranges from
`0` to `16`, defaults to `1`, and shrinks on small terminals. **Output padding**
controls spacing inside the transcript when margins are enabled.
Use `←`/`→` to preview the margins, `Enter` to save, or `Esc` to cancel.
