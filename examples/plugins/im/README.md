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
