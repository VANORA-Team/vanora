# IM channel plugin examples

Vanora includes basic private text chat. Use `/im` to configure it directly.
Choose one of these plugins for features such as groups, attachments, or
streaming edits.

Each example builds an independent executable that connects a chat platform
to the Vanora IM bridge using the `vanora_plugin_sdk::channel` protocol.

Each adapter uses the `native-channel` feature of `vanora-plugin-sdk` and
builds without the Vanora application. The examples share a separate
`examples/` workspace with its own lockfile.

| Plugin | Cargo package and executable | TUI setup |
| --- | --- | --- |
| [Telegram](telegram) | `vanora-channel-telegram` | `/im telegram` |
| [Discord](discord) | `vanora-channel-discord` | `/im discord` |
| [Feishu and Lark](feishu) | `vanora-channel-feishu` | `/im feishu` or `/im lark` |
| [WeCom](wecom) | `vanora-channel-wecom` | `/im wecom` |

Build the adapter from the separate `examples/` workspace. This builds the
adapter with the channel API, not the Vanora application. From the repository
root, for Telegram on Linux or macOS, run:

```sh
cargo build --release --locked --manifest-path examples/Cargo.toml -p vanora-channel-telegram
mkdir -p ~/.vanora/im/plugins
install -m 755 examples/target/release/vanora-channel-telegram ~/.vanora/im/plugins/
```

On Windows, copy the emitted `.exe` from `examples/target/release/` into
`%USERPROFILE%\.vanora\im\plugins\`. You can also place the plugin in the
same directory as the Vanora executable on any platform.

Use the matching `/im` command to pair the bot. The wizard saves a built-in
account. Press `d` in `/im` to disconnect it before switching to a plugin.
Remove `"managed"`, set `"enabled"` to `true`, and replace the `"adapter"` field
in `~/.vanora/im.json` with `"command": ["/absolute/path/to/vanora-channel-telegram"]`
using the path to your installed executable. Restart the bridge. See the
[IM bridge documentation](../../../docs/im.md).

## Selecting a native adapter through an ordinary plugin

The [package manifest](telegram/package/plugin.json) declares the adapter
executable in `resources.imAdapter` and the `im_channel` permission. It also
declares a `resources.imSetupGuides` note, which `/im telegram --guide
vanora-telegram-adapter` shows on the setup panel's **Create bot** step.
Installing this ordinary plugin does not launch the adapter, and the guide only
reads the verified manifest without starting anything; a channel opts in to
launching explicitly. The example note is a bot-creation tip that still applies
after the wizard saves `"adapter": "telegram"`; the packaged-adapter switch
below is a separate, manual edit.

From the repository root on Linux or macOS:

```sh
cargo build --release --locked --manifest-path examples/Cargo.toml -p vanora-channel-telegram
package=target/telegram-adapter-package
mkdir -p "$package"
cp examples/plugins/im/telegram/package/plugin.json "$package/"
cp examples/target/release/vanora-channel-telegram "$package/"
vanora plugin add "$package"
```

On Windows, copy the `.exe` and append `.exe` to `resources.imAdapter` in the
copied manifest. Disconnect any managed receiver for this bot, remove
`"managed"`, set `"enabled"` to `true`, and set `"adapter": "plugin:vanora-telegram-adapter"` on the
selected channel in `im.json`, provide the bot's credentials in that channel's
`env`, and restart the bridge. `--agent-dir` must match for install and launch.
See [packaged adapters](../../../docs/im.md#packaged-adapters) for the trust
and environment rules, and [package setup guides](../../../docs/im.md#package-setup-guides)
for the guide text rules.
