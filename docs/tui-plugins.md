# TUI plugins

A plugin package can declare a local WebAssembly Component (`vanora:plugin@2.0.0`) frontend
alongside its backend runtime and resources. The TUI discovers packages through the same `--plugin`
paths, settings, project plugin directory (`.vanora/plugins/`), and user plugin directory as
backend plugins. A project package requires explicit project trust (`--trust-project` or `/trust`) or a
matching saved package hash in user `trustedPlugins` settings. `--no-plugins` disables frontend
discovery too. When connected to a remote Vanora host, the local TUI loads and executes frontend
plugins locally while routing authorized session queries through the active tab's host connection.

Plugin directories listed in project settings must resolve inside that project and follow the same
SHA-256 package hash check as `.vanora/plugins/`.

## Manifest (`plugin.json`)

TUI plugins compile to a `vanora:plugin@2.0.0` WebAssembly Component (`.wasm`, see `wit/vanora.wit`
and `crates/vanora-plugin-sdk`) and declare their frontend entry and capabilities in `plugin.json`:

```json
{
  "apiVersion": 2,
  "name": "review-helper",
  "version": "0.2.0",
  "description": "Interactive session review panel.",
  "runtime": {
    "kind": "wasm",
    "entry": "plugin.wasm"
  },
  "ui": {
    "tui": {
      "entry": "plugin.wasm",
      "capabilities": ["session.recentMessages", "draft.insert"]
    }
  },
  "permissions": {
    "session": "read"
  }
}
```

`tui.entry` (or `ui.tui` pointing to a relative `.wasm` path inside the plugin root) is also
accepted. Each loaded TUI plugin runs on a dedicated `vanora-wasm-host` worker with:

- `16 MiB` linear memory limit and `10,000` table element ceiling
- `40ms` CPU epoch budget per `tui-init` / `tui-update` callback (with automatic trap recovery)
- `256 KiB` maximum JSON input/output payload per callback
- Content-addressed AOT `.cwasm` caching under the user cache directory

## Activation and `tui-init` / `tui-update` contract

### 1. Command registration (`activate`)

On load, the TUI invokes `activate(config-json)` and reads registered slash commands from
`"tuiCommands"` (or `"commands"`):

```json
{
  "tuiCommands": [
    {
      "name": "review",
      "description": "Inspect recent findings and quote into composer",
      "argumentHint": "[filter]",
      "hasCompletion": true
    }
  ]
}
```

Command names must be `1..=64` characters matching `[a-z0-9_-]` (up to 64 commands per plugin) and
cannot override built-in slash commands. Plugin commands are available in idle, writable sessions.

### 2. Opening a panel (`tui-init`)

Running `/<name> [args]` invokes `tui-init(name, args, ctx)` where `ctx` (`session-ctx`) provides
`session_id`, `cwd`, `host_id`, and `view_only`. `tui-init` returns an effect JSON object:

```json
{
  "view": {
    "title": "Review Findings",
    "focus": "findings",
    "blockedKind": "question",
    "controls": [
      {
        "kind": "row",
        "children": [
          {
            "kind": "column",
            "children": [
              { "kind": "text", "text": "Select an item to quote:" },
              {
                "kind": "list",
                "id": "findings",
                "items": [{ "id": "f1", "label": "Missing bounds check" }],
                "selected": 0
              }
            ]
          },
          {
            "kind": "column",
            "children": [
              { "kind": "input", "id": "filter", "label": "Filter", "value": "" }
            ]
          }
        ]
      }
    ]
  },
  "state": { "selected": "f1" },
  "effects": [
    { "kind": "query", "id": "recent", "operation": "recentMessages", "limit": 20 }
  ]
}
```

Both `"view"` and `"panel"` are accepted for the panel specification, and both `"effects"` and
`"requests"` are accepted for host queries.

### 3. Events, async results, and completion (`tui-update`)

`tui-update(name, event-json, state-json, ctx)` handles all subsequent interactions:

- **Control events**:
  - `{ "kind": "change", "id": "<input-id>", "value": "..." }`
  - `{ "kind": "select", "id": "<list-id>", "index": 0, "item": "<item-id>" }`
  - `{ "kind": "submit", "id": "<control-id>", "value": "..." }`
  - `{ "kind": "cancel" }` (sent on `Esc`; closes the panel unless a replacement `view`/`panel` is returned)
- **Async query delivery**:
  - `{ "kind": "result", "id": "<req-id>", "ok": true, "value": ... }`
  - `{ "kind": "result", "id": "<req-id>", "ok": false, "error": "..." }`
- **Argument completion** (when `"hasCompletion": true`):
  - Invoked with `event-json = { "kind": "complete", "prefix": "...", "preceding": "..." }` and `state-json = "null"`.
  - Returns `[{ "value": "...", "label": "...", "description": "..." }]` (or `{ "completions": [...] }`).

### 4. Controls, layout bounds, and rendering

Supported declarative controls inside `controls` / `children`:

- `text`: `{ "kind": "text", "text": "..." }`
- `input`: `{ "kind": "input", "id": "...", "label": "...", "value": "..." }`
- `list`: `{ "kind": "list", "id": "...", "items": [{ "id": "...", "label": "..." }], "selected": 0 }`
- `row` / `column`: `{ "kind": "row" | "column", "children": [...] }`

Widget trees are validated on every callback and bounded to **depth `<= 8`** and **`<= 256` total
nodes**, with unique interactive control IDs across the panel. Terminal `draw` frames strictly
render the cached `vanora-tui-sdk` `Panel` widget tree and never invoke Wasm exports.

Setting optional `blockedKind` (`"permission"`, `"question"`, or `"login"`) causes the TUI to emit
an OSC 7501 `state=blocked` terminal status with that kind and the panel title while open.

## Capabilities and permissions

All host queries and draft mutations are brokered by `vanora-tui` according to manifest permissions
and session state:

| Capability / Operation | Required manifest declarations | Behavior |
| --- | --- | --- |
| `getSession`, `listSessions` | `"permissions": { "session": "read" }` | Reads current session summary or up to 200 session summaries from the tab's local `SessionStore` or remote `RemoteServerClient`. |
| `recentMessages` | `"permissions": { "session": "read" }` and `"session.recentMessages"` in `ui.tui.capabilities` (or `permissions.tui`) | Reads up to `limit` (max `50`, `<= 64 KiB` total UTF-8 text) recent visible `user` and `assistant` messages (`[{ "role": "user" \| "assistant", "text": "..." }]`), excluding internal thinking blocks and synthetic shell metadata. |
| `draftInsert` / `{ "kind": "draft.insert", "text": "..." }` | `"draft.insert"` in `ui.tui.capabilities` (or `permissions.tui`) | Allowed **only** during direct user interaction (`tui-init` on command execution or `tui-update` from user input) in a writable (non-`viewOnly`) session; rejected on background async result delivery. Strips terminal escape/control sequences, inserts into the composer at the cursor (undoable), and never auto-submits. |

## Reloading and `/trust`

Running `/reload` unloads current TUI plugin registrations, closes any open plugin panel, aborts
in-flight async requests, and shuts down old Wasm worker instances before discovering and
activating the updated catalog.

Modifying any file in a project plugin package (`.vanora/plugins/<name>/`) changes its SHA-256
package digest and invalidates saved trust on the next load or `/reload`. For signed packages,
review the new signature with `/trust` after the publisher signs the updated package, then run
`/reload` to activate it.

## Plugin management

Open `/plugins` to see installed plugins, enable or disable the selected plugin,
or reload the catalog. In a local tab, press **A** to install a package into the
current project or **Delete** to remove the selected package after confirming.
In a Core owner tab, the panel manages the running Core catalog. Install or
remove package files on the Core host before reloading.

## Publisher signatures

`/trust` verifies an Ed25519 signature over the package contents and shows whether
the signer is trusted. It saves approvals only for packages signed by a trusted
publisher. Trusted public keys belong in user `settings.json` under
`trustedPluginSigners`, a map from signer names to base64 Ed25519 public keys.
Obtain the key from the publisher through a trusted channel. On a remote Core,
set the keys in the Core user's settings.

Authors can add the detached `plugin.sig` file before packing. The signing
command prints the signer and public key for distribution.

```sh
vanora plugin sign ./my-plugin --signer my-publisher --key /path/to/publisher.pk8
vanora plugin pack ./my-plugin
```

The key is an Ed25519 private key in PKCS#8 DER format and stays outside the
plugin directory. Sign the final package contents. Editing them invalidates the
signature. Unsigned local development packages can still be installed through
the package manager or loaded via the existing explicit local trust options.
