//! Standalone Feishu/Lark channel adapter.

#[tokio::main]
async fn main() {
    if let Err(error) = vanora_channel_feishu::run().await {
        vanora_plugin_sdk::channel::sdk::exit(&error);
    }
}
