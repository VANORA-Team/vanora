# Language servers

Vanora ships two read-only tools backed by Language Server Protocol servers:

- `lsp` — definitions, references, hover, document symbols, workspace symbols.
- `lsp_diagnostics` — compiler and analyzer diagnostics for one or more files.

Servers start lazily on the first call that needs them, one process per server
per workspace, and are reused for later calls. They are killed when the
workspace is dropped.

## Starting a server needs approval in a sandboxed session

The tools only read, but the server they start does not run in the OS
sandbox: it runs as you, and many servers run code from the workspace while
they index it. rust-analyzer runs build scripts and procedural macros,
typescript-language-server prefers the workspace's own TypeScript, and gopls
may fetch the toolchain `go.mod` names. A sandboxed command can write all of
that, so in a session whose shell commands are confined (any sandbox mode but
`danger-full-access`, and also while the sandbox is unavailable) the first
call that would start a server asks you first, as an escalated command does.

The prompt names the server, its command and arguments, the workspace, and
the project's `.vanora/lsp.json` entry for that server when there is one.
**Allow once** starts the server, which then serves later calls until it
stops; **Allow this session** also covers restarts of that server until the
session's permissions change. Each server is asked for separately.
Automatic review does not decide this: like project MCP configuration, it is
your decision. An `approval_policy` of `never`, or a granular policy without
`sandbox-approval`, refuses the start. A server that started under full access
asks again before it serves a sandboxed session. Full-access sessions start
servers without asking.

Writes to the project's `.vanora` folder with the `write` and `edit` tools
need approval for the same reason: what is there configures Vanora for the
project.

## Built-in presets

| ID | Command | Extensions | Default language ID |
| --- | --- | --- | --- |
| `rust-analyzer` | `rust-analyzer` | `.rs` | `rust` |
| `clangd` | `clangd` | `.c` `.h` `.cc` `.cpp` `.cxx` `.hh` `.hpp` `.hxx` `.m` `.mm` | `cpp` |
| `typescript-language-server` | `typescript-language-server --stdio` | `.ts` `.tsx` `.mts` `.cts` `.js` `.jsx` `.mjs` `.cjs` | `typescript`/`javascript` |
| `pyright` | `pyright-langserver --stdio` | `.py` `.pyi` | `python` |
| `gopls` | `gopls` | `.go` | `go` |
| `lua-language-server` | `lua-language-server` | `.lua` | `lua` |

The executable must be on `PATH`. A missing executable fails the call that
would start it; it does not fail session startup.

## Configuration

User configuration lives in `~/.vanora/lsp.json`. A workspace may add
`.vanora/lsp.json` in its root. A missing file is ignored.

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

`extensions` are matched case-insensitively; a missing leading dot is added.
`languageId` is used for every extension that is not listed in `languageIds`.
`initializationOptions` goes into `initialize`; `settings` is sent as
`workspace/didChangeConfiguration` and answers `workspace/configuration`
sections. `env` is added to the child environment.

`timeoutMs` is the per-request timeout, from 1000 to 120000; the default is
20000. Values outside that range are ignored.

User configuration may add servers or replace fields of a preset. A
user-defined server that claims an extension takes precedence over a preset.
Disable the preset to replace it without keeping both processes.

Project configuration may only override an existing server's `settings`,
`initializationOptions`, `extensions`, `languageId`, `languageIds`, and
`disabled`. Entries that set `command`, `args`, or `env`, and entries for
servers that do not already exist, are rejected. Configuration diagnostics
are included in the error when the tool cannot select a server. This keeps a
cloned repository from introducing a command that the user did not configure;
new servers belong in the user file. Settings can still change what a server
runs, so in a sandboxed session the approval to start a server shows the
project's entry for it (see above). The configuration is read once, when the
session starts, so a later edit cannot change which server an approval
covers.

## Tool parameters

`lsp` requires `operation` and `path`. `path` selects the server by file
extension and must stay inside the workspace.

| Operation | Required parameters | Result |
| --- | --- | --- |
| `definition` | `line`, `character` | `path:line:character` for each definition |
| `references` | `line`, `character` | `path:line:character` for each reference; `includeDeclaration` adds the declaration |
| `hover` | `line`, `character` | Markdown or plain text hover contents |
| `document_symbols` | — | Indented symbol tree with kinds and positions |
| `workspace_symbols` | `query` | `path:line:character: Kind name` for matching symbols |

`line` and `character` are 1-based. `character` counts Unicode characters, not
UTF-8 bytes; the client converts to the encoding negotiated with the server
(UTF-16 by default, UTF-8 or UTF-32 when the server selects it). `limit` caps
result rows (default 100, maximum 1000). `timeoutMs` overrides the configured
timeout for this call.

`lsp_diagnostics` requires exactly one of `path` (one file) or `paths` (up to
50 files). `severity` is `errors`, `warnings` (the default: errors and
warnings), or `all`.

## Output limits

- Definitions, references, and workspace symbols: `limit` rows, then a count
  of omitted results.
- Document symbols: `limit` rows including nested children.
- Diagnostics: 100 rows per file; each message is capped at 4 KiB.
- Hover: 16 KiB.
- The whole tool result is capped at 64 KiB by the normal tool output limit.

## Server lifecycle and failures

The client sends `initialize` with the workspace root as `rootUri` and
`workspaceFolders`, then `initialized`. It advertises document synchronization,
hover, definition link, references, document symbols, workspace symbols, and
pull diagnostics, and accepts `utf-16`, `utf-8`, or `utf-32` positions.

Documents use full synchronization: the first request for a file sends
`textDocument/didOpen` with the current UTF-8 contents, and later changes send
an incremented `textDocument/didChange` with the complete text.

rust-analyzer and clangd report workspace loading, indexing, and checking
through `$/progress`. The tools wait for these phases to finish and for 250 ms
of quiet after the last one. If work remains when the request timeout expires,
the tool returns a retryable error. Servers that report no such progress get
a one-second grace period.

The client retries navigation and diagnostic queries when the server returns
`ContentModified` (`-32801`). It also retries empty navigation results while
the server is warming up in its first fifteen seconds. Each query can make up
to five additional attempts within its original request deadline.

Diagnostics use `textDocument/diagnostic` when the server advertises
`diagnosticProvider`. The client sends the previous `resultId` and reuses an
`unchanged` report. Otherwise it waits for `textDocument/publishDiagnostics`
for the current document version to stay unchanged for 250 ms. A server that
never publishes diagnostics fails that file with a timeout instead of
reporting a clean file.

Requests time out after the configured or per-call timeout. Cancelling the tool
call sends `$/cancelRequest` and returns an aborted error. A server that exits
fails pending requests with its exit status and the tail of its stderr; the
next call starts a fresh server.

## Boundaries

- Only local workspaces are supported; custom or remote tool filesystems have
  no LSP tools.
- The tools only read. They do not apply edits, rename symbols, format files,
  run code actions, or expose call hierarchies.
- Diagnostics run only when `lsp_diagnostics` is called; edits and writes do
  not trigger them automatically.
- A server error such as an unsupported request is returned as the tool error;
  capabilities are not pre-filtered beyond pull versus push diagnostics.
- Only the workspace root is sent as a folder. Adding or removing workspace
  folders at runtime is not implemented.
