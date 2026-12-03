# AGENTS.md

Guidance for coding agents working in the Vanora repository. Vanora is a Rust
coding agent: a TUI and headless CLI front end over a shared runtime, with a
server mode, an IM bridge, and a sandboxed shell.

## Project facts

- Rust workspace, edition 2024 (`[workspace.package]` in the root `Cargo.toml`).
- License: GPL-3.0-or-later. Package versions come from `version.workspace = true`.
- Default build member is `crates/vanora-cli`; the `vanora` binary is its entry point.
- Dependency versions are pinned with `=` in `[workspace.dependencies]`. Do not
  loosen a pin or add a dependency without a reason; prefer `workspace = true`.
- TLS is `ring`-only. The AWS and Google SDKs are configured with default features
  off so they do not pull in their own TLS stacks. Preserve that when touching
  provider dependencies.
- `crates/vanora-sandbox` (crate `agent-sandbox`) and `crates/vanora-tui-sdk`
  (crate `vanora-tui-sdk`) are Git submodules excluded from the root workspace.
  Both must be checked out for the workspace to build; CI initializes them
  recursively via `submodules: recursive` or `.github/actions/checkout-sandbox`.

## Layout

| Path | Contents |
| --- | --- |
| `crates/vanora-core` | Shared runtime: sessions, agent loop, providers, tools, permissions, MCP, LSP, plugins, sandbox glue |
| `crates/vanora-cli` | `vanora` binary: headless CLI, JSON mode, RPC mode |
| `crates/vanora-tui` | Terminal UI (ratatui + crossterm), themes in `themes/` |
| `crates/vanora-tui-sdk` | TUI runtime and widget SDK submodule (excluded from the root workspace) |
| `crates/vanora-server` | Server mode: HTTP/WebSocket API, session workers, durable runs |
| `crates/vanora-client` | Client of the server API used by other front ends |
| `crates/vanora-protocol` | Command and durable-run types shared across crates |
| `crates/vanora-session` | Session snapshot, entry, and summary types |
| `crates/vanora-durable` | Durable execution store, harness, and types |
| `crates/vanora-browser` | Managed browser automation backend (Chromium CDP and Firefox WebDriver BiDi) |
| `crates/vanora-computer-use` | Scoped desktop inspection and input automation (macOS, Windows, and Linux) |
| `crates/vanora-im` | IM bridge, channel protocol, and adapter SDK |
| `examples/plugins/im/` | Telegram, Discord, Feishu/Lark, and WeCom channel plugin examples |
| `crates/vanora-sandbox` | OS sandbox submodule (excluded from the root workspace) |
| `docs/` | User and architecture documentation per feature |
| `examples/` | Example plugins and prompts |

Docs in `docs/` are feature-scoped (`server.md`, `mcp.md`, `sandbox.md`,
`subagents.md`, `im.md`, ...). When a change alters behavior a doc describes,
update that doc in the same change.

## Commands

These are the exact commands CI runs (`.github/workflows/ci.yml`); use them
locally so results match.

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo build --release --locked --package vanora-cli
```

CI also checks the pinned `crates/vanora-sandbox` and `crates/vanora-tui-sdk`
submodules against their own manifests. On Linux:

```bash
cargo fmt --manifest-path crates/vanora-sandbox/Cargo.toml --all -- --check
cargo clippy --manifest-path crates/vanora-sandbox/Cargo.toml -p agent-sandbox -p agent-sandbox-core -p linux-agent-sandbox --all-targets --locked -- -D warnings
cargo test --manifest-path crates/vanora-sandbox/Cargo.toml --workspace --locked

cargo fmt --manifest-path crates/vanora-tui-sdk/Cargo.toml --all -- --check
cargo clippy --manifest-path crates/vanora-tui-sdk/Cargo.toml --all-targets -- -D warnings
cargo test --manifest-path crates/vanora-tui-sdk/Cargo.toml
```

On Windows:

```bash
cargo clippy --manifest-path crates/vanora-sandbox/Cargo.toml -p agent-sandbox -p windows-agent-sandbox --all-targets --locked -- -D warnings
cargo test --manifest-path crates/vanora-sandbox/Cargo.toml --workspace --locked
```

On macOS:

```bash
cargo clippy --manifest-path crates/vanora-sandbox/Cargo.toml -p agent-sandbox -p macos-agent-sandbox --all-targets --locked -- -D warnings
cargo test --manifest-path crates/vanora-sandbox/Cargo.toml -p agent-sandbox -p macos-agent-sandbox --locked
```

Faster inner loop while the AWS/Google SDKs are not needed:

```bash
cargo build -p vanora-cli --no-default-features
```

CI treats every clippy warning as an error, so run clippy before considering
work done. Formatting is enforced separately by `cargo fmt`.

Test selection during development:

```bash
cargo test -p vanora-core <test_name>
cargo test -p vanora-tui perf_bench -- --ignored --nocapture --test-threads=1
```

`perf_bench` is a timing harness ignored by default; run it in release mode when
touching TUI rendering.

## Testing conventions

- Unit tests live in the crate under test, either as a `mod tests` in the file or
  as a sibling module (for example `crates/vanora-core/src/mcp/tests.rs`).
- Integration tests live in `crates/<crate>/tests/`. `crates/vanora-cli/tests`
  drives the built binary end to end; `crates/vanora-server/tests/integration`
  has a `main.rs` plus one file per scenario, with shared helpers in `common/`.
- Tests that must run without a provider or network use a fixture provider and
  offline paths (see `local_sessions.rs`), so keep suites runnable offline.
- Plain `#[test]` is enough for most cases; tokio tests are used where async is
  needed.

## Editing rules

- Keep `vanora-tui-sdk` usable by independent Ratatui applications. Put reusable
  terminal I/O, rendering, and widget primitives there. Keep Vanora session
  state, slash commands, plugin host APIs and examples, and product-specific
  panels in the main repository.
- `.merge-files` lists files that are merged across a rewrite and therefore need
  coordinated edits:
  `crates/vanora-core/src/permissions.rs`, `settings.rs`, `tools/mod.rs`, and
  `crates/vanora-tui/src/{commands,input,lib}.rs`. Edit these deliberately; do not
  restructure them casually.
- `Cargo.lock` is committed and CI builds with `--locked`. Any dependency change
  must update the lock file.
- `.gitignore` excludes `/target/`, `/crates/*/target/`, `/.vanora/` (local
  session state), `/.cargo-home/`, and `.env` files (except `.env.example`). Do
  not commit them.
- `.gitleaks.toml` runs secret scanning. Do not commit credentials; the allowlist
  only covers build output and a few known non-secret literals.
- Keep changes inside the workspace. `.git` and `.env` files are off limits.

## Style

- Comments explain why, not what. The codebase uses full-sentence `//` comments
  above non-obvious decisions, and crate or module docs (`//!`) at file tops.
- Public API changes belong in the library crate (`lib.rs` modules) with the CLI
  and TUI as thin front ends; avoid duplicating runtime logic in a front end.
- Error handling uses `anyhow` in application paths and `thiserror` for error
  types, matching the workspace dependencies.
