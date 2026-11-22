//! Standalone Discord channel adapter. `vanora channel discord` runs the same
//! adapter from the main `vanora` executable.

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    vanora_channel_discord::run().await
}
