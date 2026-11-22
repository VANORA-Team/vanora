//! Standalone Telegram channel adapter. `vanora channel telegram` runs the
//! same adapter from the main `vanora` executable.

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    vanora_channel_telegram::run().await
}
