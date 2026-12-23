# AGENTS.md

Vanora is a Rust coding agent with a TUI, headless CLI, server, and IM bridge.

## Project facts

- The workspace uses Rust edition 2024 and inherits package versions from the
  root `Cargo.toml`. The root workspace contains `crates/vanora` (the default member),
  `crates/vanora-core`, `crates/vanora-datachannel`, `crates/vanora-tui`, and
  `crates/vanora-plugin-sdk`.
  Keep `rust-toolchain.toml` and the CI toolchain on the same channel.
- Pin dependencies exactly in `[workspace.dependencies]` and prefer
  `workspace = true` in member crates. Justify new dependencies or changes to
  pins and update `Cargo.lock` when dependency resolution changes.
- TLS is `ring`-only. The AWS and Google SDKs are configured with default features
  off so they do not pull in their own TLS stacks. Preserve that when touching
  provider dependencies. The one exception is `crates/vanora-datachannel`, whose
  vendored Mbed TLS encrypts the DTLS layer of P2P paths and nothing else.
- The Sandbox, TUI SDK, and Tenon submodules have separate Cargo manifests.
  Initialize pinned dependencies with `git submodule update --init --recursive`.
- Plugin and adapter examples use `examples/Cargo.toml` and their own lockfile.
  Use `--manifest-path examples/Cargo.toml` for workspace checks on examples,
  and keep their shared dependency pins in sync with the product workspace.

## Layout

| Path | Contents |
| --- | --- |
| `crates/vanora-core/src/runtime` | Shared runtime: sessions, agent loop, providers, tools, permissions, MCP, LSP, plugins, sandbox glue |
| `crates/vanora-core/src/runtime/storage` | JSONL session transcripts and the separate SQLite durable task journal |
| `crates/vanora` | `vanora` binary: headless CLI, JSON mode, RPC mode, and the optional terminal UI |
| `crates/vanora/src/cli` | CLI front end: argument parsing, headless modes, and process entry |
| `crates/vanora-tui/src` | Terminal UI (ratatui + crossterm); `themes/` and `assets/` sit at the package root |
| `crates/teahouse` | Teahouse: reusable terminal runtime, streamed transcript, and widgets |
| `crates/vanora-core/src/service` | Session Service: session workers, event journal, approvals, grants; no transport types |
| `crates/vanora-core/src/server` | Server mode: HTTP/WebSocket API and admission in front of the Session Service, durable runs |
| `crates/vanora-core/src/remote` | Host discovery, pairing, bidirectional sessions, and task delegation |
| `crates/vanora-datachannel` | WebRTC data channels for P2P paths: safe bindings and the vendored libdatachannel sources (see `vendor/README.md`) |
| `crates/vanora-core/src/protocol` | Shared command and durable-run types |
| `crates/vanora-core/src/browser_use` | Managed browser automation backend (Chromium CDP and Firefox WebDriver BiDi) |
| `crates/vanora-core/src/computer_use` | Scoped desktop inspection and input automation (macOS, Windows, and Linux) |
| `crates/vanora-core/src/im` | Native IM bridge and adapter supervision |
| `crates/vanora-sandbox` | OS sandbox (crate `agent-sandbox`) |
| `crates/tenon` | Plugin lifecycle and composition library |
| `crates/vanora-core/src/wasm_host` | WebAssembly component host for plugins |
| `crates/vanora-plugin-sdk` | Plugin guest API, WIT contract, and optional native adapter helpers |
| `docs/` | Feature guides |
| `examples/` | Separate plugin and adapter workspace, plus example configurations and prompts |

## Working on changes

- Answer direct questions before editing. Explain complex changes with the
  problem, a concrete example, and the proposed fix.
- Read the relevant implementation in full for audits and broad changes. Look
  at sibling implementations before designing a fix and explain any deviation.
- Ask before removing existing functionality or apparently intentional code
  unless the user has authorized it.
- Update the relevant guide only when a change affects how users configure or
  use a feature, or changes its documented behavior or limitations. Match the
  existing style and level of detail. Omit implementation details, debugging
  history, and fixes that restore documented behavior.
- Keep Teahouse usable by independent Ratatui applications. Put reusable
  terminal I/O, rendering, and widget primitives there. Keep Vanora session
  state, slash commands, plugin host APIs and examples, and product-specific
  panels in the main repository.
- Define configurable application shortcuts in `crates/vanora-tui/src/keymap.rs`
  and use the keymap when dispatching them.
- `.merge-files` lists files that are merged across a rewrite and therefore need
  coordinated edits:
  `crates/vanora-core/src/runtime/permissions.rs`, `settings.rs`, `tools/mod.rs`, and
  `crates/vanora-tui/src/{commands,input,lib}.rs`. Edit these deliberately; do not
  restructure them casually.
- Keep changes inside the workspace. `.git` internals and `.env` files are off
  limits. Keep credentials, local session state, and build output out of commits.

## Style

- Explain non-obvious decisions in full-sentence comments. Use `//!` for crate
  and module documentation.
- Put shared behavior and public APIs in library crates. Keep the CLI and TUI
  as thin front ends. Use `anyhow` in application paths and `thiserror` for
  defined error types.

## Checks and tests

Test runs are evidence for a completed change, not a progress check or a way to
pace the edit loop. Their scope should follow the scope of the change: a focused
edit calls for the tests that exercise it, while a change that crosses module or
crate boundaries calls for a correspondingly broader run. When nothing in the
code changed, there is nothing for tests to prove; documentation, CI, and
configuration changes should be validated by their own means.

### Test design

- Test whether actual behavior matches expectations. Do not write tests for
  unexpected scenarios.
- Extend the test that already covers the behavior. Update its expectations
  when the behavior changes. Add a test only when existing tests cannot cover
  the change without losing focus. Keep it with related tests and explain why
  a new case or file is needed.
- Identify the observable contract each test protects, a plausible regression
  it catches, and why other tests would miss it. Otherwise, merge or remove
  the test. When moving or removing coverage, name the test that still
  verifies the contract.
- Cover each contract once at the strongest boundary that exposes it. Use a
  table for distinct behaviors (`rstest` `#[rstest]` / `#[case]` and
  `pretty_assertions` are available in `[dev-dependencies]` for table-driven
  cases and structured diff output). Avoid equivalent cases across inputs,
  layers, providers, platforms, themes, text directions, and viewports.
- Skip tests of private helpers, internal call order or counts, intermediate
  state, source text, removed features, framework behavior, UI wording, and
  literal defaults. Avoid tests that just copy fixtures through constructors
  or pass valid inputs through unchanged. Assert exact bytes only for data
  that is persisted or parsed downstream.
- Verify that regression tests fail before the fix. Derive expected values
  independently and do not mock the behavior under test. Use existing fixtures
  or real entry points. Keep test-only clocks, delays, budgets, exports, and
  flags out of production code. Await all async results. Do not use sleeps or
  timeouts for synchronization. Never assert on elapsed wall time.

### Local verification

Run format and Clippy checks after code changes.

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo check -p vanora --no-default-features --locked
```

- Run the affected tests, including any test you add or modify. Prefer
  `python3 scripts/test.py --fast` (unit tests for directly modified crates) or
  `python3 scripts/test.py` (`--affected`, unit and integration tests for
  modified crates and reverse dependents); both use `cargo-nextest`
  (`.config/nextest.toml`) when installed and fall back to `cargo test`. For
  targeted filters, use `python3 scripts/test.py -p <crate> <filter>`,
  `cargo nextest run --locked -p <crate> -E 'test(<filter>)'`, or
  `cargo test --locked -p <crate> <filter>`.
- Pass `--coverage` to `python3 scripts/test.py` when checking line coverage
  with `cargo-llvm-cov`. For interactive watch-mode checks during local
  editing, `bacon` (`bacon.toml`) exposes `check`, headless check, Clippy,
  affected tests, and `nextest` shortcuts without running full suites on save.
- Keep unit tests in their module or a sibling test module, and integration
  tests under `crates/<crate>/tests/`. Register new integration test modules in
  the existing consolidated binaries (`crates/vanora-core/tests/server/main.rs`,
  `crates/vanora-core/tests/runtime/main.rs`, and
  `crates/vanora/tests/integration/main.rs`) instead of adding standalone
  `tests/*.rs` binaries that re-link the runtime. Use offline fixtures, such as
  the provider in `crates/vanora/tests/local_sessions.rs`, for
  provider-dependent tests.
- For TUI rendering changes, run
  `cargo test --release -p vanora-tui perf_bench -- --ignored --nocapture --test-threads=1`.
- Use `python3 scripts/build-release.py` to verify the release binary.

### CI

[CI](.github/workflows/ci.yml) runs `Check` and `Test` in parallel: `Check`
verifies workspace and example formatting, headless builds, Clippy, Wasm SDK
packaging, and dependency audits, while `Test` runs the Linux workspace suite
with `cargo nextest run --profile ci --workspace --locked` (plus doctests) and
scoped macOS and Windows `--lib` OS test suites. Each submodule runs its own
checks and tests in its repository. CI treats Clippy warnings as errors.
Run the full workspace test suite locally (`python3 scripts/test.py --all`)
only when the scope of the change warrants it or the user explicitly requests
it.

## Git and reviews

- Check `git status` and stage only the paths changed for the current task. Use a
  concise subject such as `fix(tui): restore focus`.
- Keep commits atomic within each submodule. At the end of the task, update
  all affected submodule pins together in a single commit in the parent
  repository.
- Preserve unrelated staged, unstaged, and untracked changes. Avoid broad
  resets, cleanups, checkout, or stash operations. During a rebase, resolve
  conflicts only in files you changed and ask about conflicts elsewhere.
- Review PRs with `gh pr view`, `gh pr diff`, or fetched refs. Keep the current
  branch unless the user requests a checkout.
