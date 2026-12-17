//! Standalone Feishu/Lark channel adapter.

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    vanora_channel_feishu::run().await
}
