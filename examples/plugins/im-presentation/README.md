# IM reply heading example

This ordinary Wasm plugin publishes `im.example.reply-heading`. It reuses the
native bridge's final markdown (including any tool status and notices) and adds
an `**Reply**` heading. It does not receive a chat address, read the session, or
request any permissions.

## Build and install

From the repository root, with the `wasm32-wasip2` target installed:

```sh
cargo build --release --locked --manifest-path examples/Cargo.toml \
  -p vanora-plugin-im-presentation --target wasm32-wasip2
trial=$(mktemp -d)
mkdir -p "$trial/package"
cp examples/plugins/im-presentation/plugin.json "$trial/package/"
cp examples/target/wasm32-wasip2/release/vanora_plugin_im_presentation.wasm \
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
reply. This example leaves blank and already-headed messages unchanged. The
host still owns destinations, message sizes, delivery, and approvals.

Run the native checks without a Wasm target:

```sh
cargo test --manifest-path examples/Cargo.toml --locked -p vanora-plugin-im-presentation
```
