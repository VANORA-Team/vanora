# TUI plugins

A plugin package can declare a local TUI entry alongside its existing backend runtime and
resources. The TUI discovers packages through the same `--plugin` paths, settings, project plugin
directory and user plugin directory as backend plugins. A project package requires explicit project
trust or a matching saved package hash. `--no-plugins` disables frontend discovery too. The local
TUI loads the frontend when you connect to a remote Vanora host.

Plugin directories listed in project settings must resolve inside that project.
They follow the same hash trust check as `.vanora/plugins/`. Saved
`trustedPlugins` hashes come from user settings.

## Try the example

Start Vanora with the example package from the repository root.

```sh
cargo run --locked -p vanora-cli --bin vanora -- --plugin "$PWD/crates/vanora-tui-sdk/plugins/examples/plugin-demo"
```

If Vanora opens the sign-in panel at startup, press Esc to return to the prompt.
Type `/plugin` to find `/plugin-demo` in completion, then run it. Type a filter such as `br` and
press Enter to view Bravo. Tab moves focus between the list and filter. In the list, the arrow
keys change the selection. Esc returns from the detail view and another Esc closes the panel.
`/plugin-demo br` opens with the same filter. Tab completion after the command also suggests
matching filter values. Run `/help plugin-demo` to see the command's description and argument
hint. Plugin commands are available in idle, writable sessions.

Open a configured host with `/host` and run `/plugin-demo` in that host's tab. The panel shows
the host and session that supplied its data. Use the regular tab shortcuts or click the tab
strip in fullscreen mode to switch hosts while a panel is open. Returning to the original
tab restores its panel.

## Plugin API

The SDK submodule carries the [v1 plugin author guide](../crates/vanora-tui-sdk/plugins/README.md),
[JavaScript type declarations](../crates/vanora-tui-sdk/plugins/tui-v1.d.ts),
and [example package](../crates/vanora-tui-sdk/plugins/examples/plugin-demo).
The manifest, registration callbacks, panel controls, and events are documented
with the pinned SDK revision.

A returned panel object may optionally set `blockedKind` (`"permission"`,
`"question"`, or `"login"`) so the TUI reports an OSC 7501 `state=blocked`
terminal status with that kind and the panel title while the panel is open.

Running `/reload` replaces frontend registrations, closes plugin panels, and
cancels their pending requests. An edit invalidates saved project plugin trust.
Use `/trust` to approve the new package hash, then run `/reload`.
