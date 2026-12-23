# TUI plugins

A plugin package can declare a local WebAssembly Component
(`vanora:plugin@2.0.0`) frontend alongside its backend runtime and resources.
Discovery uses the same `--plugin` paths, settings, `.vanora/plugins/`, and
user plugin directory as backend plugins, and is disabled by `--no-plugins`.
Project packages require explicit trust (`--trust-project` or `/trust`) or a
matching SHA-256 hash in user `trustedPlugins`. Plugin directories listed in
project settings must resolve inside the project and undergo the same hash
check. On remote tabs, frontend plugins run locally while routing authorized
queries through the active host connection.

## Manifest (`plugin.json`)

Compile to a `vanora:plugin@2.0.0` WebAssembly Component (`.wasm`) and declare its
frontend entry and capabilities in `plugin.json`. The published package is
self-contained: [`vanora-plugin-sdk`](../crates/vanora-plugin-sdk) includes the
[WIT contract](../crates/vanora-plugin-sdk/wit/vanora.wit) used by both the SDK
and the host, so compiling a plugin does not require the Vanora source tree:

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

`tui.entry` (or `ui.tui` as a relative `.wasm` path inside the plugin root) is
also accepted. Each plugin runs on a dedicated Wasm host worker with:

- `16 MiB` linear memory and `10,000` table elements
- `40 ms` CPU epoch budget per `tui-init` / `tui-update` callback (with trap recovery)
- `256 KiB` JSON payload limit per callback
- Content-addressed AOT `.cwasm` caching under the user cache directory

## Activation and `tui-init` / `tui-update` contract

### 1. Command registration (`activate`)

On load, the TUI calls `activate(config-json)` and reads slash commands from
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

Command names must be `1..=64` characters matching `[a-z0-9_-]` (up to 64 per
plugin) and cannot override built-ins. Plugin commands are available in idle,
writable sessions. Add an optional `"settingsLabel"` to a command to show a
searchable row in `/settings`. The row uses the command description and calls
`tui-init` with empty arguments. It follows the same availability rules as the
slash command. Closing the panel returns to the previous settings selection and
search.

### 2. Opening a panel (`tui-init`)

Running `/<name> [args]` invokes `tui-init(name, args, ctx)` where `ctx`
provides `session_id`, `cwd`, `host_id`, and `view_only`. It returns:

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

`"panel"` is accepted as an alias for `"view"`, and `"requests"` for
`"effects"`.

### 3. Events, async results, and completion (`tui-update`)

`tui-update(name, event-json, state-json, ctx)` handles subsequent events:

- **Control events:**
  - `{ "kind": "change", "id": "<input-id>", "value": "..." }`
  - `{ "kind": "select", "id": "<list-id>", "index": 0, "item": "<item-id>" }`
  - `{ "kind": "submit", "id": "<control-id>", "value": "..." }`
  - `{ "kind": "cancel" }` (on `Esc`; closes the panel unless a replacement `view`/`panel` is returned)
- **Async query results:**
  - `{ "kind": "result", "id": "<req-id>", "ok": true, "value": ... }`
  - `{ "kind": "result", "id": "<req-id>", "ok": false, "error": "..." }`
- **Argument completion** (`"hasCompletion": true`):
  - `event-json = { "kind": "complete", "prefix": "...", "preceding": "..." }`, `state-json = "null"`.
  - Returns `[{ "value": "...", "label": "...", "description": "..." }]` (or `{ "completions": [...] }`).

### 4. Controls, layout bounds, and rendering

Supported declarative controls inside `controls` / `children`:

- `text`: `{ "kind": "text", "text": "..." }`
- `input`: `{ "kind": "input", "id": "...", "label": "...", "value": "..." }`
- `list`: `{ "kind": "list", "id": "...", "items": [{ "id": "...", "label": "..." }], "selected": 0 }`
- `row` / `column`: `{ "kind": "row" | "column", "children": [...] }`

Trees are validated on every callback (`depth <= 8`, `<= 256` total nodes,
unique interactive control IDs). Draw frames use cached views without invoking
Wasm exports.

#### Native settings pages

Set `"presentation": "settings"` on a view to use the same dock and row
styles as `/settings`. Include it on each replacement view that should stay
docked. Omitting it uses the popup presentation.

```json
{
  "view": {
    "presentation": "settings",
    "title": "Review preferences",
    "focus": "options",
    "controls": [
      {
        "kind": "list",
        "id": "options",
        "items": [
          {
            "id": "show-resolved",
            "label": "Show resolved findings",
            "value": "Off",
            "description": "Include resolved findings in future reviews."
          }
        ]
      }
    ]
  }
}
```

A list item can include an optional string `value` for the aligned value
column and `description` for the hint below the selected row. Typing while a
list has focus searches its labels. `select` reports the original item index
and ID even after filtering, and `submit` sends the item ID as `value`. Inputs
send the edited text in `change` and `submit` events. Tab moves focus between
lists and inputs. The dock lays out `row` and `column` children vertically in
their original order.

Setting `blockedKind` (`"permission"`, `"question"`, or `"login"`) emits an
OSC 7501 `state=blocked` terminal status with that kind and panel title while
open.

## Capabilities and permissions

Host queries and draft mutations are brokered by `crates/vanora-tui/src` based on manifest
declarations and session state:

| Capability / Operation | Required manifest declarations | Behavior |
| --- | --- | --- |
| `getSession`, `listSessions` | `"permissions": { "session": "read" }` | Reads the current session summary or up to 200 summaries from the local `SessionStore` or remote `RemotePeer`. |
| `recentMessages` | `"permissions": { "session": "read" }` and `"session.recentMessages"` in `ui.tui.capabilities` (or `permissions.tui`) | Reads up to `limit` (max `50`, `<= 64 KiB` UTF-8) recent visible `user`/`assistant` messages (`[{ "role": "user" \| "assistant", "text": "..." }]`), excluding thinking blocks and synthetic shell metadata. |
| `draftInsert` / `{ "kind": "draft.insert", "text": "..." }` | `"draft.insert"` in `ui.tui.capabilities` (or `permissions.tui`) | Allowed only during direct user interaction (`tui-init` or user-driven `tui-update`) in writable sessions; rejected on async result delivery. Strips terminal escape/control sequences, inserts at the cursor (undoable), and does not auto-submit. |

| `pluginSetup` | `"permissions": { "session": "read" }` | Reads the plugin's own persisted configuration (with schema defaults), the configured chat channels and their bound services, trusted workspaces, and the current model list. A local tab with a running daemon also reports each managed account's connection status. |
| `pluginApply` | `"permissions": { "session": "read" }`, direct user interaction | Validates and persists a new configuration for the plugin, and can bind one of its services to managed channels. The running plugin catalog is reloaded and, on a local tab, the daemon reloads its chat accounts. Rejected for async result delivery and view-only sessions. |
| `testMessage` | `"permissions": { "session": "read" }`, direct user interaction | Delivers a short test message through the local Core to the owner conversation of every running account bound to one of the plugin's services. The Core owns those adapter connections, so the panel never opens a second one; accounts with no owner conversation yet are reported per channel in `reasons`, and `sent` counts the deliveries. |

A plugin's setup panel can therefore drive its whole onboarding flow: read the
current state, let the user pick channels and workspaces, then persist the
result and reload. None of these operations accept credentials, executable
names, or filesystem paths; a plugin can only read and write its own
configuration and bind its own declared service.

### Reporting model usage from a backend plugin

For model calls billed outside Vanora, declare `"permissions": { "appendUsage": true }`
in the manifest. A WebAssembly backend can then call
`host::session::append_usage(&record)`.

```json
{
  "kind": "subagent",
  "provider": "example",
  "model": "small",
  "note": "repository search",
  "usage": { "input": 21, "output": 7, "cacheRead": 12, "cost": { "total": 0.25 } }
}
```

Report input and output token counts separately from optional `cacheRead` and
`cacheWrite` counts. The optional `cost.total` is in US dollars. Each report
adds to the model’s session totals and stays out of conversation history.
Avoid reporting calls Vanora already counted. Read-only views and TUI panel
callbacks cannot submit usage. Session read permission alone grants no write access.

## Reloading and `/trust`

`/reload` unloads current TUI plugin registrations, closes open plugin panels,
aborts in-flight async queries, shuts down old Wasm workers, and re-discovers
the catalog.

Any file change inside `.vanora/plugins/<name>/` changes its SHA-256 digest and
invalidates saved trust on the next load or `/reload`. For signed packages,
approve the updated signature via `/trust` before running `/reload`.

## Plugin management

`/plugins` lists installed plugins and lets you enable, disable, or reload the
catalog. Local tabs support **A** (install into the current project) and
**Delete** (remove after confirming). Core owner tabs show the running Core
catalog. A Core that other devices can pair with takes changes only on its own
computer, so manage its plugins there. On any other Core the tab can also
enable, disable, and reload plugins; install or remove package files on the
Core host before reloading.

## Publisher signatures

`/trust` verifies an Ed25519 signature over the package contents and saves
approvals only for packages signed by a key in `trustedPluginSigners` (a map
from signer names to base64 Ed25519 public keys in user `settings.json`, or in
the Core user's settings for remote hosts).

Sign the final package contents before packing (the command prints the signer
and public key):

```sh
vanora plugin sign ./my-plugin --signer my-publisher --key /path/to/publisher.pk8
vanora plugin pack ./my-plugin
```

`--key` takes a PKCS#8 DER Ed25519 private key kept outside the plugin
directory. Unsigned local packages can be loaded via local package install or
explicit trust options.
