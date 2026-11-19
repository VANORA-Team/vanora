//! Chat IM bridge: drives Vanora sessions from platform-neutral channel adapters.

pub mod config;
pub mod supervisor;

use std::path::Path;

use anyhow::{Context, Result};
use tokio::sync::{mpsc, watch};
use vanora_channel::{AdapterRecord, ChatKind, ChatRef};

pub use config::{ChannelConfig, ImConfig, ServerConfig};
pub use supervisor::{Channel, InboundRecord, spawn_channels};

/// Run the bridge until the process receives Ctrl-C.
pub async fn run(config_path: &Path) -> Result<()> {
    let config = ImConfig::load(config_path)?;
    let state = config.state_path();
    let state_dir = state.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(state_dir)
        .with_context(|| format!("create IM state directory {}", state_dir.display()))?;
    let spool_root = state_dir.join("spool");
    std::fs::create_dir_all(&spool_root)
        .with_context(|| format!("create IM spool directory {}", spool_root.display()))?;

    let (inbound, mut inbound_rx) = mpsc::channel(256);
    let (shutdown, _) = watch::channel(false);
    let channels = spawn_channels(&config, inbound, &shutdown, &spool_root).await?;
    for channel in &channels {
        eprintln!(
            "vanora im: channel {} ready (instance {}, text limit {} {:?})",
            channel.name,
            channel.instance,
            channel.capabilities.text.max_len,
            channel.capabilities.text.length_unit
        );
    }

    let logger = tokio::spawn(async move {
        while let Some(record) = inbound_rx.recv().await {
            log_inbound(&record);
        }
    });

    let result = tokio::signal::ctrl_c().await;
    let _ = shutdown.send(true);
    logger.abort();
    result.context("listen for Ctrl-C")
}

fn log_inbound(record: &InboundRecord) {
    match &record.record {
        AdapterRecord::Message(message) => eprintln!(
            "vanora im: [{}] message from {} in {}: {}",
            record.channel,
            message.sender.id,
            chat_label(&message.chat),
            first_line(&message.text)
        ),
        AdapterRecord::Action(action) => eprintln!(
            "vanora im: [{}] action {} from {} in {}",
            record.channel,
            action.value,
            action.sender.id,
            chat_label(&action.chat)
        ),
        AdapterRecord::Notice(notice) => eprintln!(
            "vanora im: [{}] {:?}: {}",
            record.channel, notice.level, notice.message
        ),
        AdapterRecord::Hello(_) | AdapterRecord::Reply(_) => {}
    }
}

fn chat_label(chat: &ChatRef) -> String {
    match chat.kind {
        ChatKind::Unknown => chat.id.clone(),
        kind => format!("{kind:?}:{}", chat.id),
    }
}

fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or_default()
}
