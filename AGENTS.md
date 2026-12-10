# AGENTS.md

Vanora is a Rust coding agent with a TUI, headless CLI, server, and IM bridge.

## Project facts

- The workspace uses Rust edition 2024 and inherits package versions from the
  root `Cargo.toml`. The root workspace contains `crates/vanora` (the default member)
  and `crates/vanora-plugin-sdk`.
  Keep `rust-toolchain.toml` and the CI toolchain on the same channel.
- Pin dependencies exactly in `[workspace.dependencies]` and prefer
  `workspace = true` in member crates. Justify new dependencies or changes to
  pins and update `Cargo.lock` when dependency resolution changes.
- TLS is `ring`-only. The AWS and Google SDKs are configured with default features
  off so they do not pull in their own TLS stacks. Preserve that when touching
  provider dependencies.
- The Sandbox, TUI SDK, and Tenon submodules have separate Cargo manifests.
  Initialize pinned dependencies with `git submodule update --init --recursive`.
- Plugin and adapter examples use `examples/Cargo.toml` and their own lockfile.
  Use `--manifest-path examples/Cargo.toml` for workspace checks on examples,
  and keep their shared dependency pins in sync with the product workspace.

## Layout

| Path | Contents |
| --- | --- |
| `crates/vanora/src/runtime` | Shared runtime: sessions, agent loop, providers, tools, permissions, MCP, LSP, plugins, sandbox glue |
| `crates/vanora/src/runtime/storage` | JSONL session transcripts and the separate SQLite durable task journal |
| `crates/vanora` | `vanora` binary: headless CLI, JSON mode, RPC mode, and the ratatui terminal UI |
| `crates/vanora/src/cli` | CLI front end: argument parsing, headless modes, and process entry |
| `crates/vanora/src/tui` | Terminal UI (ratatui + crossterm); `themes/` and `assets/` sit at the package root |
| `crates/teahouse` | Teahouse: reusable terminal runtime, streamed transcript, and widgets |
| `crates/vanora/src/server` | Server mode: HTTP/WebSocket API, session workers, durable runs |
| `crates/vanora/src/client` | Client of the server API used by other front ends |
| `crates/vanora/src/protocol` | Shared command and durable-run types |
| `crates/vanora/src/browser_use` | Managed browser automation backend (Chromium CDP and Firefox WebDriver BiDi) |
| `crates/vanora/src/desktop` | Scoped desktop inspection and input automation (macOS, Windows, and Linux) |
| `crates/vanora/src/im` | Native IM bridge and adapter supervision |
| `crates/vanora-sandbox` | OS sandbox (crate `agent-sandbox`) |
| `crates/tenon` | Plugin lifecycle and composition library |
| `crates/vanora/src/wasm_host` | WebAssembly component host for plugins |
| `crates/vanora-plugin-sdk` | Plugin guest API, WIT contract, and optional native adapter helpers |
| `docs/` | Feature guides |
| `examples/` | Separate plugin and adapter workspace, plus example configurations and prompts |

## Working on changes

- Answer direct questions before editing. Explain complex changes with the
  problem, a concrete example, and the proposed fix.
- Read the relevant implementation in full for audits and broad changes. Look
  at sibling implementations before designing a fix and explain any deviation.
- Ask before removing existing functionality or apparently intentional code
  unless the user has authorized it. Update the relevant guide in `docs/` when
  a change affects the functionality or usage the guide is meant to explain.
- Keep Teahouse usable by independent Ratatui applications. Put reusable
  terminal I/O, rendering, and widget primitives there. Keep Vanora session
  state, slash commands, plugin host APIs and examples, and product-specific
  panels in the main repository.
- Define configurable application shortcuts in `crates/vanora/src/tui/keymap.rs`
  and use the keymap when dispatching them.
- `.merge-files` lists files that are merged across a rewrite and therefore need
  coordinated edits:
  `crates/vanora/src/runtime/permissions.rs`, `settings.rs`, `tools/mod.rs`, and
  `crates/vanora/src/tui/{commands,input,mod}.rs`. Edit these deliberately; do not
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

1. 每个测试必须能回答三件事：保护哪个可观察契约、哪个可信回归会让它失败、为什么现有测试抓不到。缺任何一条，删除或并入拥有该契约的测试。
2. 一个契约、一个所有者，放在能观察它的最强边界。先扩现有测试，再考虑新建文件或用例。
3. 测试必须能失败：回归测试在修复前必须失败；不断言代码自己产出的值；不 mock 被断言的行为；不留下未 await 的结果。
4. 不跨抽象层、provider、平台、主题、文字方向、视口重复覆盖。行为不同才用一张表；同路径输入不复制用例。
5. 不测私有 helper、内部调用顺序/次数、中间状态、源码文本、已删除功能的墓碑、框架行为、只复制 fixture 的构造器、已合法输入的透传、UI 文案和默认字面量。精确字节只在 downstream 解析或持久化时才断言。
6. 不为测试加生产 seam（now、delay、budget、test-only export/flag）。用现有 fixture 或真实入口。
7. 不用 sleep/timeout 同步测试；不断言墙钟速度。
8. 删除或移动覆盖时，必须指出哪个测试仍然证明该契约。行为变化时改写拥有者，不保留旧测试再并排加新测试。
9. 新测试只在现有测试无法承载契约、又不会失焦时才加，并在变更里说明原因。

### Local verification

Run format and Clippy checks after code changes.

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
```

- Run the affected tests, including any test you add or modify. Use
  `cargo test --locked -p <crate> <filter>` to select a test or group of tests.
- Keep unit tests in their module or a sibling test module, and integration
  tests under `crates/<crate>/tests/`. Use offline fixtures, such as the provider
  in `crates/vanora/tests/local_sessions.rs`, for provider-dependent tests.
- For TUI rendering changes, run
  `cargo test --release -p vanora perf_bench -- --ignored --nocapture --test-threads=1`.
- Use `python3 scripts/build-release.py` to verify the release
  binary. For fast local builds without the AWS and Google providers, use
  `cargo build -p vanora --no-default-features`.

### CI

[CI](.github/workflows/ci.yml) tests both the product and example workspaces with
`--workspace --locked` and defines platform-specific submodule checks. CI treats
Clippy warnings as errors.
Run the full workspace test suite locally only when the scope of the change
warrants it or the user explicitly requests it.

## Git and reviews

- Commit only when the user asks. Check `git status` and stage only the paths
  changed for the current task. Use a concise subject such as `fix(tui): restore focus`.
- Preserve unrelated staged, unstaged, and untracked changes. Avoid broad
  resets, cleanups, checkout, or stash operations. During a rebase, resolve
  conflicts only in files you changed and ask about conflicts elsewhere.
- Review PRs with `gh pr view`, `gh pr diff`, or fetched refs. Keep the current
  branch unless the user requests a checkout.
