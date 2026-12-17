# IM chat behavior (Wasm plugin)

This ordinary Wasm plugin demonstrates the two opt-in per-channel services of
the IM bridge. It publishes `im.example.reply-heading` and
`im.example.chat-surface`. It does not receive a chat address, read the
session, launch a program, or request any permissions.

This is a demonstration, not a product feature. Copy the pattern into your own
plugin rather than depending on the example.

## Build and install

From the repository root, with the `wasm32-wasip2` target installed:

```sh
cargo build --release --locked --manifest-path examples/Cargo.toml \
  -p vanora-plugin-im-chat-behavior --target wasm32-wasip2
trial=$(mktemp -d)
mkdir -p "$trial/package"
cp examples/plugins/im-chat-behavior/plugin.json "$trial/package/"
cp examples/target/wasm32-wasip2/release/vanora_plugin_im_chat_behavior.wasm \
  "$trial/package/plugin.wasm"
vanora plugin add --agent-dir "$trial/config" --yes "$trial/package"
```

Put your trial bridge configuration in `$trial/im.json`. Start with a valid
[IM config](../../../docs/im.md#configuration), set `state` to an absolute path
inside `$trial`, and add this property to just the channel you want to change:

```json
"presentationService": "im.example.reply-heading"
```

Start the embedded bridge with `vanora serve --agent-dir "$trial/config" --im
"$trial/im.json"`, or the standalone bridge with `vanora im --agent-dir
"$trial/config" --config "$trial/im.json"` and a configured server. An instance
without this property still uses native rendering. To remove the property,
edit `im.json` and restart the bridge. After disabling the plugin on disk,
restart a standalone bridge; for the embedded bridge you can reload the
server's plugin catalog instead.

## Service contract

The host calls `render` with `instance` (the configured channel name),
`defaultMarkdown` (the reply as Vanora would send it), and `settled: true`.
Return `{ "markdown": "…" }` to replace the text or `null` to keep the native
reply. This example adds an `**Reply**` heading and leaves blank or
already-headed messages unchanged. The host still owns destinations, message
sizes, delivery, and approvals.

## Customize live chat behavior

Set `"behaviorService": "im.example.chat-surface"` on one channel to opt in
independently of its final reply style. This service:

- Labels live updates `_streaming…_` while keeping the native text and tool status.
- Chooses numbered replies instead of buttons for requests in the same chat; private owner-DM approvals keep their native buttons.
- Maps `/where` to `/status` and `/continue <id>` to `/use <id>`.
- Records unmentioned messages in configured groups as human chat, without a model reply.

The bridge owns the original command arguments, verifies the caller and the
interaction, and chooses the destination. This service cannot grant access or
answer an interaction. Missing, busy, or invalid responses keep native behavior.

Run the native checks without a Wasm target:

```sh
cargo test --manifest-path examples/Cargo.toml --locked -p vanora-plugin-im-chat-behavior
```
