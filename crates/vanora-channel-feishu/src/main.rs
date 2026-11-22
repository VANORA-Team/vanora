//! Standalone Feishu/Lark channel adapter. `vanora channel feishu` runs the
//! same adapter from the main `vanora` executable.

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    vanora_channel_feishu::run().await
}
