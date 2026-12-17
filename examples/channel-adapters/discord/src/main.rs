//! Standalone Discord channel adapter.

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    vanora_channel_discord::run().await
}
