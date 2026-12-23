# Wasm plugins

Vanora plugins are WebAssembly components built with `vanora-plugin-sdk`.
WebAssembly is the only code runtime: there is no process or embedded-script
plugin backend. This page describes the contract a plugin author works against.
The frontend-specific parts are in [TUI plugins](tui-plugins.md), and the chat
integration is in [Chat IM bridge](im.md).

## Package

A package is a directory with `plugin.json` and a `plugin.wasm` component.

```json
{
  "apiVersion": 2,
  "id": "my-plugin",
  "version": "0.1.0",
  "runtime": { "kind": "wasm", "entry": "plugin.wasm" },
  "provides": ["my.service"],
  "permissions": { "storage": true, "schedule": true }
}
```

`vanora plugin add <dir|.vpkg>` verifies the package, records its digest and
approved permissions in `plugins.lock`, and refuses a manifest that asks for a
removed runtime kind or a retired executable resource. `vanora plugin config`
reads and writes a plugin's configuration and can attach it to chat channels.

An installed plugin loads only with the permissions that were approved. If its
manifest later asks for others, it stays off with a warning until
`vanora plugin add` or `vanora plugin update <id>` installs it again and you
approve them.

A project can bring its own copy of an installed plugin in `.vanora/plugins`.
The copy replaces the installed plugin in that workspace once it is trusted and
enabled. Until then the installed plugin stays active there.

A package with no `runtime` is a declarative bundle: it contributes resources
and TUI entries but runs no code.

## Permissions

Everything a plugin can reach is listed in `permissions`. An undeclared
capability fails with `permission-denied` rather than degrading silently.

| Key | Grants |
| --- | --- |
| `fs` | `read` or `workspace-read-write` access below the session directory |
| `exec` | the host's confined command runner (runtime logic only; a Wasm plugin never runs `exec` itself) |
| `session` | `read` access to session metadata, messages, and entries |
| `appendUsage` | reporting model usage billed outside Vanora |
| `tools` | calling named host tools through the brokered tool caller |
| `net` | hosts the brokered HTTP client may contact |
| `secretEnvs` | environment names a request may inject as headers |
| `storage` | the plugin's own quota-bounded SQLite key-value store |
| `interaction` | `ask` and `notify` user interaction |
| `loop` | `followUp`, `steer`, `abort`, `contextRewrite`, `toolMask`, `beforeCompact` |
| `llm` | one-shot completions |
| `subagents` | creating and controlling child agents |
| `schedule` | durable delayed `scheduled` callbacks |
| `messaging` | sending to an authorized chat binding |
| `events` | asynchronous notifications, listed by exact name |
| `publish` | publishing events in the `plugin.<id>.` namespace |
| `seams` | runtime seams such as `webhook` |
| `tui` | TUI queries such as `session.recentMessages` |

A plugin cannot write the files that define it: its manifest, its signature, the
components and resources the manifest names, and `plugins.lock`. This holds even
if `fs` grants write access to the directory they are in.

## Entry points

`Plugin::register` declares tools, slash commands, hook subscriptions, seams,
and TUI panels. The host then calls:

- `execute_tool` and `execute_command` for what the plugin registered;
- `on_hook` for lifecycle and agent-loop events, including `scheduled`;
- `on_context_build` to project or summarize transcript items;
- `handle_service` for calls from other plugins and from chat channels;
- `invoke_seam` for runtime seams;
- `tui_init` and `tui_update` for declarative panels.

The `tool_call` and `tool_result` hooks also run for the calls that a CodeMode
or workflow script makes. If a hook changes the content of such a result, the
script receives that text instead of the tool's structured value.

`session_id` and `cwd` arrive in the session context. A hook or service that
runs outside a session receives an empty context, so a plugin must check it
before assuming session-scoped authority.

## Services

A plugin that lists a name in `provides` is reachable from plugins that list the
same name in `requires` through `host::service::call`. Vanora's chat bridge calls
a service when a channel names it as `presentationService`, `behaviorService`, or
`agentService`.

A channel-driven service call carries no session actions and keeps only
`storage`, `net`, and `secretEnvs`.

## Durable schedules

`host::schedule::wake(key, after_ms, payload)` asks the host to call the
plugin's `scheduled` hook after the delay. One timer exists per `(plugin, key)`:
scheduling again replaces it, `cancel` removes it, and `list` shows what is
pending. Timers live in the Core's Durable store, so a restart still delivers a
callback that came due. Delivery is retried with a growing backoff, and the
callback receives a stable `id` so a plugin can make its side effects
idempotent.

A plugin that you installed receives its callbacks whether or not a session is
open. A plugin of a project receives them only while a session is open in that
workspace, or if the Core was started there. Otherwise the callback is dropped
after about two and a half minutes of retries.

A periodic task reschedules itself from its `scheduled` callback. The delay is
bounded to at least one second and at most one year.

## Notifications

A plugin subscribes by listing an exact event name in `permissions.events` and
implementing `on_event`. Vanora publishes notifications such as
`im.message.received` and the agent lifecycle names. A subscriber receives them
asynchronously through a bounded per-plugin queue; a slow or failing subscriber
cannot delay the work that produced the event. An observer runs with its own
declared storage only — no workspace, session actions, or service calls.

A plugin publishes its own events by listing exact names under `permissions.publish`
inside its `plugin.<id>.` namespace and calling `host::events::publish`.

## Chat bindings

`host::messaging::send(binding, text)` delivers a short message to a chat that
the plugin already received an authorized event for. The binding is opaque, is
only valid while that chat still owns the session that produced it, and cannot
be forged from model output or user text. A message to an unknown or expired
binding is refused.

## Limits

- 64 MiB of memory and 10,000 table elements for backend plugins; 16 MiB for
  TUI frontends.
- TUI callbacks have 40 ms of CPU; hooks 5 s; tools, services, and seams 60 s.
- Key-value storage is quota-bounded (16 MiB per plugin) with 1 KiB keys.
- Event payloads are at most 64 KiB, and each subscriber holds a bounded queue.
- A trap taints the instance until the host recreates it.

## Testing

`vanora-plugin-sdk` runs a plugin natively with `NativePluginRunner` and
`MockHost`, so plugin logic can be unit-tested without a Wasm target. The host
side of a feature — channel routing, scheduling, event delivery — belongs in the
Vanora test suite. Test the observable contract: what a plugin receives, what
the host does with its response, and what survives a restart.
