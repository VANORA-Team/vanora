//! Standalone Telegram channel adapter.

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    vanora_channel_telegram::run().await
}
