//! Long WebSocket messages in parts, so that a slow connection shows progress.

use tokio_tungstenite::tungstenite::{
    Bytes, Message, Utf8Bytes,
    protocol::frame::{
        Frame,
        coding::{Data, OpCode},
    },
};

/// Arrives within seconds even over a very slow connection. Only records with
/// images or a long conversation need more than one.
const FRAGMENT_BYTES: usize = 64 * 1024;

/// What to send for one text message, in this order and with no other data in
/// between.
///
/// In one frame, neither side could tell a long text on a slow connection from
/// a dead connection. So a long one goes out in fragments, each followed by a
/// ping and a pong:
/// - The receiver takes the pings as signs of life.
/// - Its answers tell the sender how far the text got, whatever the buffers on
///   the way still hold.
/// - The pongs are for the Android app. Its OkHttp client pings every 20
///   seconds and ends the connection if the previous ping has no answer yet.
///   That answer waits behind the fragments already on their way, but OkHttp
///   takes any pong for it.
pub(crate) fn text_messages(text: String) -> Vec<Message> {
    if text.len() <= FRAGMENT_BYTES {
        return vec![Message::Text(text.into())];
    }
    let text = Utf8Bytes::from(text);
    let bytes: &Bytes = text.as_ref();
    let mut messages = Vec::new();
    let mut start = 0;
    while start < text.len() {
        let end = text.floor_char_boundary(start + FRAGMENT_BYTES);
        let kind = if start == 0 {
            Data::Text
        } else {
            Data::Continue
        };
        let fragment = bytes.slice(start..end);
        messages.extend([
            Message::Frame(Frame::message(
                fragment,
                OpCode::Data(kind),
                end == text.len(),
            )),
            Message::Ping(Bytes::new()),
            Message::Frame(Frame::pong(Bytes::new())),
        ]);
        start = end;
    }
    messages
}

#[cfg(test)]
mod tests {
    use anyhow::{Context, Result};
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::{WebSocketStream, tungstenite::protocol::Role};

    use super::*;

    #[tokio::test]
    async fn a_long_text_arrives_whole_with_pings_between_its_parts() -> Result<()> {
        // Every limit of a part falls into one of these characters.
        let text = "€".repeat(FRAGMENT_BYTES);
        let (near, far) = tokio::io::duplex(FRAGMENT_BYTES);
        let mut sender = WebSocketStream::from_raw_socket(near, Role::Client, None).await;
        let mut receiver = WebSocketStream::from_raw_socket(far, Role::Server, None).await;
        let send = async {
            for message in text_messages(text.clone()) {
                sender.send(message).await?;
            }
            anyhow::Ok(())
        };
        let receive = async {
            let mut pings = 0;
            loop {
                match receiver.next().await.context("a message")?? {
                    Message::Text(received) => {
                        assert!(received.as_str() == text);
                        assert_eq!(pings, text.len() / FRAGMENT_BYTES);
                        return anyhow::Ok(());
                    }
                    Message::Ping(_) => pings += 1,
                    _ => {}
                }
            }
        };
        tokio::try_join!(send, receive)?;
        Ok(())
    }
}
