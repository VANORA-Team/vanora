//! Standalone WeCom channel adapter.

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    vanora_channel_wecom::run().await
}
