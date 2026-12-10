# grill-me

Reference v2 WebAssembly Component plugin (`vanora:plugin@2.0.0`) written in Rust with `vanora-plugin-sdk`.
Demonstrates a chat-driven design stress-test interview across TUI, headless CLI, RPC, and server sessions.

## Files

| File | Description |
|---|---|
| `plugin.json` | v2 plugin manifest (`runtime.kind = "wasm"`, `entry = "plugin.wasm"`, `fs: true`, `session: "read"`) |
| `Cargo.toml` | Rust crate manifest (`vanora-plugin-grill-me`, `cdylib` + `rlib`) |
| `src/lib.rs` | Idiomatic `vanora-plugin-sdk` implementation and native `MockHost` unit tests |
| `tests/guest.c` | Optional freestanding C ABI guest used by the `c_abi_guest_executes_full_grill_me_workflow` portability check |
| `tests/wasm_component.rs` | On-demand Wasm Component builders and `wasmtime` verification suite |
| `plugin.wasm` | Not checked in. The runtime entry named by `plugin.json`; build it with `vanora plugin dev` (see below) |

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
root, run the native SDK unit tests and the manifest checks:

```sh
cargo test --locked --manifest-path examples/Cargo.toml -p vanora-plugin-grill-me
```

The suite deliberately does not commit a `plugin.wasm` binary, and no ordinary
test reads or writes that path. Tests that need a compiled guest are
`#[ignore]`d and build it on demand from one of these two sources:

| Test | Source | Requires |
|---|---|---|
| `source_built_rust_guest_executes_full_grill_me_workflow`, `source_built_rust_guest_matches_rust_sdk_output` | `src/lib.rs` via `VANORA_GRILL_ME_CORE_WASM` | `wasm32-unknown-unknown` target |
| `c_abi_guest_executes_full_grill_me_workflow` | `tests/guest.c` via `clang` | `clang` with a `wasm32` target |

#### Source-built Rust guest

Build the core module for `wasm32-unknown-unknown` and point
`VANORA_GRILL_ME_CORE_WASM` at it. The tests encode the module with
`wit_component::ComponentEncoder::module`, so the component's world comes from
the metadata the SDK guest bakes in; an invalid path, a module without metadata,
or an already encoded component fails the test instead of being skipped.

```sh
rustup target add wasm32-unknown-unknown
cargo build --locked --release --manifest-path examples/Cargo.toml \
  -p vanora-plugin-grill-me --target wasm32-unknown-unknown --target-dir target/examples-wasm
export VANORA_GRILL_ME_CORE_WASM="$PWD/target/examples-wasm/wasm32-unknown-unknown/release/vanora_plugin_grill_me.wasm"

# SDK-level workflow and Rust/native parity inside `wasmtime`.
cargo test --locked --manifest-path examples/Cargo.toml \
  -p vanora-plugin-grill-me --test wasm_component -- --ignored source_built_rust_guest

# Host-level smoke through the real `PluginManager` (`/grill-me`, tools, GRILL-ME.md).
cargo test --locked -p vanora --lib real_grill_me_wasm_plugin_executes -- --ignored
```

Linux CI runs both of these filtered invocations after its workspace and
example test suites. It builds the guest once with the command above (using
`--target-dir` under `$RUNNER_TEMP`) and exports the same variable, so no test
compilation or Rust-to-Wasm toolchain is added to the ordinary suites.

#### Optional C ABI fixture

`tests/guest.c` is a freestanding Canonical ABI implementation of the same
plugin. It has no component metadata of its own, so the test embeds
`crates/vanora-plugin-sdk/wit` with `wit_component::embed_component_metadata`
before encoding. The check is opt-in and is never a substitute for the Rust
guest in CI:

```sh
cargo test --locked --manifest-path examples/Cargo.toml \
  -p vanora-plugin-grill-me --test wasm_component -- --ignored c_abi_guest
```

#### Loading the plugin in Vanora

`plugin.json` names `plugin.wasm` as the runtime entry, which is not checked in.
Build it, including the component wrapping, into the package directory:

```sh
vanora plugin dev examples/plugins/grill-me --once
```

That writes `examples/plugins/grill-me/plugin.wasm`, which the package's
`.gitignore` excludes. Load it by installing or linking the package directory
as described in [`docs/tui-plugins.md`](../../../docs/tui-plugins.md).

## Acceptance Criteria

- Slash command `grill-me` is registered by the plugin and returns the structured interview prompt.
- Model tools include `grill_record_turns` and `grill_save_results`.
- Any `resolved` turn missing a non-empty `userAnswer` rejects the entire batch without partial state mutation.
- Saved Markdown includes Plan, Shared Understanding, Questions and Answers, Agreed Decisions, Open Risks, and Next Decision Needed.
- `../escape.md` and absolute output paths are rejected.
- Concurrent sessions remain completely isolated and clean up on `session_shutdown`.
