# IM channel plugin examples

Each example builds an independent executable that connects a chat platform
to the Vanora IM bridge using the `vanora_im::channel` protocol.

| Plugin | Cargo package and executable | TUI setup |
| --- | --- | --- |
| [Telegram](telegram) | `vanora-channel-telegram` | `/im telegram` |
| [Discord](discord) | `vanora-channel-discord` | `/im discord` |
| [Feishu and Lark](feishu) | `vanora-channel-feishu` | `/im feishu` or `/im lark` |
| [WeCom](wecom) | `vanora-channel-wecom` | `/im wecom` |

From the repository root, build the plugin you want. For Telegram on Linux or
macOS, run:

```sh
cargo build --release --locked -p vanora-channel-telegram
mkdir -p ~/.vanora/im/plugins
install -m 755 target/release/vanora-channel-telegram ~/.vanora/im/plugins/
```

On Windows, copy the emitted `.exe` from `target/release/` into
`%USERPROFILE%\.vanora\im\plugins\`. You can also place the plugin in the
same directory as the Vanora executable on any platform.

Open the TUI and use the matching `/im` command to configure and pair the
bot. For a standalone bridge or manual configuration, see the
[IM bridge documentation](../../../docs/im.md).
