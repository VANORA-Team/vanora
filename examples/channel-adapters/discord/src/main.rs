//! Standalone Discord channel adapter.

#[tokio::main]
async fn main() {
    if let Err(error) = vanora_channel_discord::run().await {
        vanora_plugin_sdk::channel::sdk::exit(&error);
    }
}
