# Standalone channel adapters

Vanora includes private text chat for Telegram, Discord, Feishu (Lark), and
WeCom. Use `/im` to configure it directly; the built-in receiver already covers
private text messages, attachments, images, and buttons.

These examples are standalone programs for the `vanora_plugin_sdk::channel`
protocol. They demonstrate the features the built-in text chat does not have:
group chats, streaming edits, attachments, and buttons. They are not plugin
packages, have no `plugin.json`, and are never installed with
`vanora plugin add`. An operator builds one and points an IM channel at it
with an explicit `command`.

These are demonstrations, not supported products. They are not packaged, not
published, and not installed by any command. Adding one to `im.json` is a
manual edit you make yourself; Vanora does not migrate an existing built-in
account to a standalone adapter for you.

Each adapter uses the `native-channel` feature of `vanora-plugin-sdk` and
builds without the Vanora application. The examples share a separate
`examples/` workspace with its own lockfile.

| Platform | Cargo package and executable | Built-in name |
| --- | --- | --- |
| [Telegram](telegram) | `vanora-channel-telegram` | `telegram` |
| [Discord](discord) | `vanora-channel-discord` | `discord` |
| [Feishu and Lark](feishu) | `vanora-channel-feishu` | `feishu`, `lark` |

The [Telegram setup-guide package](telegram/setup-guide) is separate: it is an
ordinary plugin package with a setup note for `/im telegram --guide`. It does
not contain or launch an adapter.

## Build and select one explicitly

From the repository root, for Telegram on Linux or macOS:

```sh
cargo build --release --locked --manifest-path examples/Cargo.toml -p vanora-channel-telegram
mkdir -p ~/.vanora/im/plugins
install -m 755 examples/target/release/vanora-channel-telegram ~/.vanora/im/plugins/
```

On Windows, copy the emitted `.exe` from `examples/target/release/` into
`%USERPROFILE%\.vanora\im\plugins\`.

Pair the bot with the matching `/im` command first. Press `d` in `/im` to
disconnect the built-in account before switching to the adapter, so only one
receiver runs per bot. Then edit `~/.vanora/im.json` by hand: keep the channel
entry's `name` and `env`, remove `"managed"`, set `"enabled"` to `true`, and
replace `"adapter"` with `"command": ["/absolute/path/to/vanora-channel-telegram"]`.
Restart the bridge.

The instance name stays the platform default (`telegram`, `discord`, or
`feishu`), or whatever `*_INSTANCE` was already set to, so owner entries such
as `telegram:123456789` and existing group policies keep working. The built-in
names remain reserved for built-in text chat: setting `"adapter": "telegram"`
always selects the built-in receiver, never this program. See the
[IM bridge documentation](../../../docs/im.md#standalone-channel-adapters).
