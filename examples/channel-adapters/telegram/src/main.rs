//! Standalone Telegram channel adapter.

#[tokio::main]
async fn main() {
    if let Err(error) = vanora_channel_telegram::run().await {
        vanora_plugin_sdk::channel::sdk::exit(&error);
    }
}
