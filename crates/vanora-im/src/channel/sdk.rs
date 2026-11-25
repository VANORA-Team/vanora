//! Adapter-side helpers for the channel protocol.
//!
//! An adapter writes [`Hello`], reads [`HelloOk`], and then exchanges records.
//! [`AdapterSession`] keeps framing and handshake validation in one place.
//! [`serve`] runs the rest of the adapter loop on top of it: every action runs
//! in its own task with a deadline and always gets one reply, records the
//! adapter cannot decode are answered, and inbound platform records are
//! written as they arrive. Adapters only implement [`Platform`].
//!
//! [`InboundFilter`] drops messages the bridge would ignore before their
//! attachments are downloaded, and [`ChatLanes`] keeps each chat's inbound
//! records in order while slow downloads for different chats run side by side.

mod filter;
mod inbound;
mod lanes;
mod runner;

use anyhow::{Result, bail};
use tokio::io::{AsyncBufRead, AsyncWrite};

pub use filter::InboundFilter;
pub use inbound::{DURABLE_INBOUND, INBOUND_JOURNAL_DIRECTORY, InboundJournal};
pub use lanes::{ChatLanes, lane_key};
pub use runner::{DEFAULT_ACTION_DEADLINE, Inbound, Performed, Platform, ServeOptions, serve};

use crate::channel::{
    codec::{RecordReader, write_record},
    protocol::{AdapterRecord, BridgeRecord, Hello, HelloOk, PROTOCOL_VERSION},
};

/// An adapter's side of one bridge connection.
pub struct AdapterSession<R, W> {
    reader: RecordReader<R>,
    writer: W,
    hello_ok: HelloOk,
}

impl<R, W> AdapterSession<R, W>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    /// Write `hello` and wait for the bridge handshake.
    pub async fn start(reader: R, mut writer: W, hello: Hello) -> Result<Self> {
        crate::channel::protocol::validate_hello(&hello)?;
        let mut reader = RecordReader::new(reader, crate::channel::MAX_RECORD_BYTES);
        write_record(&mut writer, &AdapterRecord::Hello(hello)).await?;
        let line = reader
            .next_record()
            .await?
            .ok_or_else(|| anyhow::anyhow!("bridge closed the channel before the handshake"))?;
        let record: BridgeRecord = serde_json::from_slice(&line)
            .map_err(|error| anyhow::anyhow!("decode hello_ok: {error}"))?;
        let BridgeRecord::HelloOk(hello_ok) = record else {
            bail!("bridge sent {record:?} instead of a hello_ok handshake");
        };
        if hello_ok.protocol != PROTOCOL_VERSION {
            bail!(
                "bridge protocol version {} is not supported by this adapter (expected {PROTOCOL_VERSION})",
                hello_ok.protocol
            );
        }
        Ok(Self {
            reader,
            writer,
            hello_ok,
        })
    }

    /// The bridge handshake response.
    pub fn hello_ok(&self) -> &HelloOk {
        &self.hello_ok
    }

    /// Read the next action from the bridge. `Ok(None)` means the bridge
    /// closed the channel.
    ///
    /// Cancel safe: it may race other work in `tokio::select!`.
    pub async fn next_action(&mut self) -> Result<Option<BridgeRecord>> {
        let Some(line) = self.reader.next_record().await? else {
            return Ok(None);
        };
        let record: BridgeRecord = serde_json::from_slice(&line)
            .map_err(|error| anyhow::anyhow!("decode bridge record: {error}"))?;
        match record {
            BridgeRecord::HelloOk(_) => bail!("bridge sent a second hello_ok handshake"),
            action => Ok(Some(action)),
        }
    }

    /// Write an adapter record to the bridge.
    pub async fn send(&mut self, record: AdapterRecord) -> Result<()> {
        write_record(&mut self.writer, &record).await
    }

    /// Acknowledge one outbound action.
    pub async fn reply(&mut self, reply: crate::channel::protocol::ActionReply) -> Result<()> {
        self.send(AdapterRecord::Reply(reply)).await
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{BufReader, duplex};

    use super::*;
    use crate::channel::{
        codec::read_record,
        protocol::{Capabilities, ChatKind, ChatRef, Document, Hello, PostAction},
    };

    fn hello() -> Hello {
        Hello {
            protocol: PROTOCOL_VERSION,
            channel: "test".into(),
            instance: "test".into(),
            account: None,
            capabilities: Capabilities::minimal(1024),
        }
    }

    #[tokio::test]
    async fn session_performs_the_handshake_and_exchanges_actions() {
        let (adapter_side, bridge_side) = duplex(4096);
        let (adapter_read, adapter_write) = tokio::io::split(adapter_side);
        let (bridge_read, bridge_write) = tokio::io::split(bridge_side);

        let adapter = tokio::spawn(async move {
            AdapterSession::start(BufReader::new(adapter_read), adapter_write, hello())
                .await
                .expect("handshake")
        });
        let mut bridge_read = BufReader::new(bridge_read);
        let hello_record: AdapterRecord = serde_json::from_slice(
            &read_record(&mut bridge_read, crate::channel::MAX_RECORD_BYTES)
                .await
                .unwrap()
                .unwrap(),
        )
        .expect("decode hello");
        assert!(matches!(hello_record, AdapterRecord::Hello(_)));
        let mut bridge_write = bridge_write;
        write_record(
            &mut bridge_write,
            &BridgeRecord::HelloOk(HelloOk {
                protocol: PROTOCOL_VERSION,
                durable_inbound: false,
                bridge: "test".into(),
                spool_dir: "/tmp".into(),
                locale: "en".into(),
                allowed_senders: None,
            }),
        )
        .await
        .expect("hello_ok");

        let mut session = adapter.await.expect("adapter task");
        write_record(
            &mut bridge_write,
            &BridgeRecord::Post(Box::new(PostAction {
                id: "a1".into(),
                chat: ChatRef {
                    id: "c1".into(),
                    thread_id: None,
                    kind: ChatKind::Dm,
                    title: None,
                },
                document: Document {
                    markdown: "hello".into(),
                    buttons: Vec::new(),
                    attachments: Vec::new(),
                },
                reply_to: None,
                options: Default::default(),
            })),
        )
        .await
        .expect("post");
        let action = session.next_action().await.expect("action").expect("some");
        assert_eq!(action.action_id(), Some("a1"));
    }
}
