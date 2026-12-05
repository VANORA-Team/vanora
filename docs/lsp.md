# Language servers

Vanora provides two read-only tools backed by Language Server Protocol servers:

- `lsp`: definitions, references, hover, document symbols, workspace symbols.
- `lsp_diagnostics`: compiler and analyzer diagnostics for one or more files.

Servers start lazily on first use (one process per server per workspace), are
reused across calls, and terminate when the workspace is dropped.

## Approval in sandboxed sessions

Language servers run directly as the host user outside the OS sandbox and may
execute workspace code during indexing (for example, `rust-analyzer` build
scripts/proc macros, workspace TypeScript versions, or `gopls` toolchain
fetches). In any session where shell commands are confined (every sandbox mode
except `danger-full-access`, or when the sandbox is unavailable), the first
call starting a server prompts for approval showing the server command,
arguments, workspace, and any `.vanora/lsp.json` override.

- **Allow once** starts the server until it exits.
- **Allow this session** also permits restarts until session permissions change.
- Approval is requested per server and always decided by the user (automatic
  review does not approve it).
- `approval_policy = never`, or a `granular` policy without `sandbox-approval`,
  refuses server startup.
- A server started under `danger-full-access` prompts before serving a
  sandboxed session.

## Built-in presets

| ID | Command | Extensions | Default language ID |
| --- | --- | --- | --- |
| `rust-analyzer` | `rust-analyzer` | `.rs` | `rust` |
| `clangd` | `clangd` | `.c` `.h` `.cc` `.cpp` `.cxx` `.hh` `.hpp` `.hxx` `.m` `.mm` | `cpp` |
| `typescript-language-server` | `typescript-language-server --stdio` | `.ts` `.tsx` `.mts` `.cts` `.js` `.jsx` `.mjs` `.cjs` | `typescript`/`javascript` |
| `pyright` | `pyright-langserver --stdio` | `.py` `.pyi` | `python` |
| `gopls` | `gopls` | `.go` | `go` |
| `lua-language-server` | `lua-language-server` | `.lua` | `lua` |

Executables must be on `PATH`. A missing binary fails only the tool call that
needs it.

## Configuration

User config lives in `~/.vanora/lsp.json`; optional project overrides live in
`<workspace>/.vanora/lsp.json`. Configuration is read once at session startup,
and missing files are ignored.

```json
{
  "timeoutMs": 30000,
  "servers": {
    "rust-analyzer": {
      "settings": {"rust": {"analyzer": {"checkOnSave": false}}}
    },
    "my-lang": {
      "command": "my-language-server",
      "args": ["--stdio"],
      "extensions": [".mine"],
      "languageId": "mine",
      "languageIds": {".mine": "mine"},
      "initializationOptions": {"strict": true},
      "settings": {"myLang": {"lint": true}},
      "env": {"MY_LANG_HOME": "/opt/my-lang"},
      "disabled": false
    }
  }
}
```

- `extensions`: matched case-insensitively (leading `.` added if omitted).
- `languageId`: fallback language ID for extensions absent from `languageIds`.
- `initializationOptions`: passed to `initialize`.
- `settings`: sent via `workspace/didChangeConfiguration` and returned for
  `workspace/configuration`.
- `env`: added to the server process environment.
- `timeoutMs`: per-request timeout in ms (`1000–120000`, default `20000`;
  out-of-range values are ignored).

User config may define new servers or override preset fields; a user server
claiming an extension overrides a preset (set `disabled: true` on the preset to
avoid running both).

Project config may only override `settings`, `initializationOptions`,
`extensions`, `languageId`, `languageIds`, and `disabled` on existing servers.
Entries that declare new servers or set `command`, `args`, or `env` are
rejected and surfaced in selection errors.

## Tool parameters

`lsp` requires `operation` and a workspace-local `path` (used to pick the
server by extension):

| Operation | Required parameters | Result |
| --- | --- | --- |
| `definition` | `line`, `character` | `path:line:character` per definition |
| `references` | `line`, `character` | `path:line:character` per reference (`includeDeclaration` optional) |
| `hover` | `line`, `character` | Markdown or plain text hover content |
| `document_symbols` | — | Indented symbol tree with kinds and positions |
| `workspace_symbols` | `query` | `path:line:character: Kind name` for matching symbols |

`line` and `character` are 1-based Unicode scalar offsets, converted to the
server's negotiated encoding (`utf-16` default, `utf-8`, or `utf-32`). `limit`
caps rows (default `100`, max `1000`). `timeoutMs` overrides the configured
timeout per call.

`lsp_diagnostics` requires exactly one of `path` (single file) or `paths` (up
to 50 files). `severity` is `errors`, `warnings` (default: errors and
warnings), or `all`.

## Output limits

- Definitions, references, workspace symbols, and document symbols (including
  nested children): capped at `limit` rows, reporting any omitted count.
- Diagnostics: 100 rows per file, 4 KiB per message.
- Hover: 16 KiB.
- Overall tool output: capped at 64 KiB.

## Lifecycle and diagnostics

The client initializes with the workspace root as `rootUri` and
`workspaceFolders`, uses full document synchronization (`didOpen` / `didChange`
with complete UTF-8 text), and advertises `utf-16`, `utf-8`, and `utf-32`
position encodings.

- **Indexing wait:** waits for `$/progress` phases (plus 250 ms idle) on
  servers such as `rust-analyzer` and `clangd`, returning a retryable error on
  timeout; servers without progress receive a 1-second grace period.
- **Retries:** retries navigation/diagnostic queries up to five times within
  the request deadline on `ContentModified` (`-32801`), and retries empty
  navigation results during the server's first 15 seconds.
- **Diagnostics mode:** uses pull diagnostics (`textDocument/diagnostic` with
  `resultId` reuse) when advertised; otherwise waits for
  `textDocument/publishDiagnostics` on the current version to settle for
  250 ms (timing out if never published).
- **Cancellation and crashes:** cancelling sends `$/cancelRequest`. If a server
  exits, pending calls fail with its exit status and stderr tail, and the next
  call starts a fresh server.

## Scope

- Local workspaces only (no remote or custom tool filesystems).
- Read-only navigation and diagnostics; diagnostics run only when
  `lsp_diagnostics` is called.
- Only the workspace root is registered as a workspace folder.
- Unsupported server requests return the server's LSP error directly.
