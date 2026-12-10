# grill-me

Reference v2 WebAssembly Component plugin (`vanora:plugin@2.0.0`) written in Rust with `vanora-plugin-sdk`.
Demonstrates a chat-driven design stress-test interview across TUI, headless CLI, RPC, and server sessions.

## Files

| File | Description |
|---|---|
| `plugin.json` | v2 plugin manifest (`runtime.kind = "wasm"`, `entry = "plugin.wasm"`, `fs: true`, `session: "read"`) |
| `Cargo.toml` | Rust crate manifest (`vanora-plugin-grill-me`, `cdylib` + `rlib`) |
| `src/lib.rs` | Idiomatic `vanora-plugin-sdk` implementation and native `MockHost` unit tests |
| `plugin.wasm` | Prebuilt WebAssembly Component binary targeting `world vanora:plugin/vanora-plugin@2.0.0` |
| `tests/wasm_component.rs` | End-to-end Wasm Component builder & `wasmtime` verification suite |

## Behavior

1. `/grill-me [plan or goal]` initializes per-session interview state, records the target plan, and returns an interview prompt for the session queue.
2. The model investigates codebase-answerable facts first, then asks one focused question at a time in normal chat.
3. After each explicit user answer, the model calls `grill_record_turns` to append validated Q&A turns (`resolved`, `open`, or `needs-codebase-check`).
4. When the interview concludes, the model calls `grill_save_results`, which validates the relative path and writes Markdown via `host::fs::write` (default `GRILL-ME.md`).

## Permissions

```json
{
  "fs": true,
  "session": "read",
  "tools": [],
  "exec": false
}
```

- Reads current session context only (`session_id`, `cwd`).
- Writes strictly inside the session working directory; both the plugin and the host enforce relative-path confinement.
- Does not execute external commands or host tools.

## SDK & WIT Surface Used

- `Registrar::on(HookEvent::SessionStart / HookEvent::SessionShutdown)`
- `Registrar::command` (`grill-me`)
- `Registrar::tool` (`grill_record_turns`, `grill_save_results`)
- `SessionCtx::session_id`
- `host::info` (`host.log`)
- `host::fs::write` (`host.fs-write`)

## Building & Testing

This example uses the standalone `examples/` workspace. From the repository
root, run the native SDK unit tests and the `wasmtime` component checks:

```sh
cargo test --locked --manifest-path examples/Cargo.toml -p vanora-plugin-grill-me
```

When compiling from Rust directly to `wasm32-wasip2`:

```sh
cargo build --release --locked --manifest-path examples/Cargo.toml -p vanora-plugin-grill-me --target wasm32-wasip2
cp examples/target/wasm32-wasip2/release/vanora_plugin_grill_me.wasm examples/plugins/grill-me/plugin.wasm
```

### Verify the source-built guest in Vanora

Linux CI builds the Rust guest and loads it with Vanora's `PluginManager`,
using the component metadata supplied by the SDK. To run the same check from
the repository root without touching the example package:

```sh
rustup target add wasm32-unknown-unknown
cargo build --locked --release --manifest-path examples/Cargo.toml \
  -p vanora-plugin-grill-me --target wasm32-unknown-unknown --target-dir target/examples-wasm
VANORA_GRILL_ME_CORE_WASM="$PWD/target/examples-wasm/wasm32-unknown-unknown/release/vanora_plugin_grill_me.wasm" \
  cargo test --locked -p vanora real_grill_me_wasm_plugin_executes
```

The environment variable takes a core module, not an already encoded
component. An invalid path or module fails the test. With the variable
unset, the test loads the previously built component for compatibility.

## Acceptance Criteria

- Slash command `grill-me` is registered by the plugin and returns the structured interview prompt.
- Model tools include `grill_record_turns` and `grill_save_results`.
- Any `resolved` turn missing a non-empty `userAnswer` rejects the entire batch without partial state mutation.
- Saved Markdown includes Plan, Shared Understanding, Questions and Answers, Agreed Decisions, Open Risks, and Next Decision Needed.
- `../escape.md` and absolute output paths are rejected.
- Concurrent sessions remain completely isolated and clean up on `session_shutdown`.
