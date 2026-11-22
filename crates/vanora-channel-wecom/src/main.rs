//! Standalone WeCom channel adapter. `vanora channel wecom` runs the same
//! adapter from the main `vanora` executable.

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    vanora_channel_wecom::run().await
}
