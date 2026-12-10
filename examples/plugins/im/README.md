# IM channel plugin examples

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

Open the TUI and use the matching `/im` command to configure and pair the
bot. For a standalone bridge or manual configuration, see the
[IM bridge documentation](../../../docs/im.md).

## Selecting a native adapter through an ordinary plugin

The [package manifest](telegram/package/plugin.json) declares the adapter
executable in `resources.imAdapter` and the `im_channel` permission. Installing
this ordinary plugin does not launch the adapter; a channel opts in explicitly.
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
copied manifest. Set `"adapter": "plugin:vanora-telegram-adapter"` on the
selected channel in `im.json`, provide the bot's credentials in that channel's
`env`, and restart the bridge. `--agent-dir` must match for install and launch.
See [packaged adapters](../../../docs/im.md#packaged-adapters) for the trust
and environment rules. `"adapter": "telegram"` and `/im telegram` still
work with the legacy binary installation.
