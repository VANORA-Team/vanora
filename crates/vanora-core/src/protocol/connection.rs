//! Frames of the connection that carries several sessions at once.
//!
//! `GET /v2/connection` negotiates the same `vanora.v4` subprotocol as the
//! single-session socket and wraps the same records. A client opens one
//! subscription per session it follows and names it with an ID of its choice;
//! every frame except a connection error names the subscription it belongs to.
//!
//! The record inside a `record` frame stays JSON text on both sides
//! ([`ClientFrame`], [`ServerFrame`]), so routing a frame never decodes or
//! re-encodes the record, and its bytes are what a single-session socket
//! carries.

use std::borrow::Cow;

use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use crate::protocol::{MAX_WEBSOCKET_MESSAGE_BYTES, RpcOutputRecord};

/// Longest subscription ID, in UTF-8 bytes.
pub const MAX_SUBSCRIPTION_ID_BYTES: usize = 64;

/// Room for the fields a frame puts around its record: the fixed keys and a
/// subscription ID whose every byte is escaped.
pub const CONNECTION_FRAME_OVERHEAD_BYTES: usize = 1024;

/// Largest message either side accepts. A record that fits a single-session
/// socket fits here.
pub const MAX_CONNECTION_MESSAGE_BYTES: usize =
    MAX_WEBSOCKET_MESSAGE_BYTES + CONNECTION_FRAME_OVERHEAD_BYTES;

/// How much of one subscription the Core sends before the client confirms any
/// of it with `credit`.
///
/// Both sides count the UTF-8 length of the `record` value alone, for every
/// record [`is_flow_controlled`] accepts.
pub const SUBSCRIPTION_WINDOW_BYTES: usize = 8 * 1024 * 1024;

/// Whether `record` counts against its subscription's window. Command replies
/// and interactions do not, so an answer or an approval still reaches a client
/// that fell behind on the conversation's output.
pub fn is_flow_controlled(record: &RpcOutputRecord) -> bool {
    !matches!(
        record,
        RpcOutputRecord::Response(_)
            | RpcOutputRecord::InteractionRequest(_)
            | RpcOutputRecord::InteractionResolved(_)
    )
}

/// What a client asks for when it attaches to a session: the query options of
/// the single-session route, and the fields of a `subscribe` frame.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SubscriptionOptions {
    /// Replay the events after this cursor before live ones.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after: Option<u64>,
    /// Also send snapshots of the session's background subagent runs.
    #[serde(skip_serializing_if = "is_false")]
    pub subagents: bool,
    /// Offer Host task coordination requests to this client. Older frontends
    /// cannot render selection requests, and opting in with the legacy
    /// copy-based flag must not offer the new protocol to them.
    #[serde(rename = "hostDispatchV1", skip_serializing_if = "is_false")]
    pub host_coordination: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub participant_name: Option<String>,
    /// Also send Vanora's extensions to the Pi stream: runtime warnings and
    /// edit previews. A headless run asks for them to report what the agent
    /// reports when it runs in the run's own process.
    #[serde(skip_serializing_if = "is_false")]
    pub vanora_extensions: bool,
    /// Encode messages and session entries in replies the way Pi's JSONL RPC
    /// does, for `vanora --mode rpc`, instead of Vanora's WebSocket form.
    #[serde(skip_serializing_if = "is_false")]
    pub pi_history: bool,
}

fn is_false(value: &bool) -> bool {
    !value
}

/// Why a subscription ended, with the HTTP status the single-session route
/// would have answered.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SubscriptionError {
    pub status: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(default)]
    pub message: String,
    /// Seconds to wait before subscribing again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after: Option<u64>,
}

/// A frame a client sends.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ClientFrame<'a> {
    /// Attach `subscription` to a session.
    Subscribe {
        subscription: Cow<'a, str>,
        session_id: Cow<'a, str>,
        options: SubscriptionOptions,
    },
    /// One input record, as the single-session socket accepts it.
    Record {
        subscription: Cow<'a, str>,
        record: &'a str,
    },
    /// The client consumed `bytes` of flow-controlled records.
    Credit {
        subscription: Cow<'a, str>,
        bytes: u64,
    },
    /// Detach. The session and its run continue.
    Unsubscribe { subscription: Cow<'a, str> },
}

/// A frame a Core sends.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ServerFrame<'a> {
    /// `subscription` is attached; its records follow.
    Subscribed {
        subscription: Cow<'a, str>,
        session_id: Cow<'a, str>,
    },
    /// One output record, as the single-session socket sends it.
    Record {
        subscription: Cow<'a, str>,
        record: &'a str,
    },
    /// `subscription` ended; nothing follows for it.
    Unsubscribed {
        subscription: Cow<'a, str>,
        error: Option<SubscriptionError>,
    },
    /// The Core could not relate a frame to any subscription.
    Error { message: Cow<'a, str> },
    /// A frame a newer Core added. Clients skip it.
    Unknown,
}

/// Why a text message is not a frame.
#[derive(Debug, thiserror::Error)]
pub enum FrameError {
    #[error("invalid connection frame: {0}")]
    Json(#[from] serde_json::Error),
    #[error("connection frame {0:?} is missing {1:?}")]
    Missing(String, &'static str),
    #[error("unknown connection frame type {0:?}")]
    UnknownType(String),
    #[error("a subscription ID must contain 1 to {MAX_SUBSCRIPTION_ID_BYTES} UTF-8 bytes")]
    SubscriptionId,
}

/// Every field of either direction, read in one pass with the record left as
/// text.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Envelope<'a> {
    #[serde(rename = "type", borrow)]
    frame_type: Cow<'a, str>,
    #[serde(default, borrow)]
    subscription: Option<Text<'a>>,
    #[serde(default, borrow)]
    session_id: Option<Text<'a>>,
    #[serde(default, borrow)]
    record: Option<&'a RawValue>,
    #[serde(default)]
    bytes: Option<u64>,
    #[serde(default)]
    error: Option<SubscriptionError>,
    #[serde(default, borrow)]
    message: Option<Text<'a>>,
}

/// A string borrowed from the frame when it needs no unescaping. `Cow` alone
/// always copies inside an `Option`.
#[derive(Deserialize)]
struct Text<'a>(#[serde(borrow)] Cow<'a, str>);

impl<'a> Envelope<'a> {
    fn subscription(&mut self) -> Result<Cow<'a, str>, FrameError> {
        let subscription = self
            .subscription
            .take()
            .ok_or_else(|| self.missing("subscription"))?
            .0;
        if subscription.is_empty() || subscription.len() > MAX_SUBSCRIPTION_ID_BYTES {
            return Err(FrameError::SubscriptionId);
        }
        Ok(subscription)
    }

    fn session_id(&mut self) -> Result<Cow<'a, str>, FrameError> {
        self.session_id
            .take()
            .map(|id| id.0)
            .ok_or_else(|| self.missing("sessionId"))
    }

    fn record(&self) -> Result<&'a str, FrameError> {
        self.record
            .map(RawValue::get)
            .ok_or_else(|| self.missing("record"))
    }

    fn missing(&self, field: &'static str) -> FrameError {
        FrameError::Missing(self.frame_type.clone().into_owned(), field)
    }
}

impl<'a> ClientFrame<'a> {
    /// Read a frame without decoding the record inside it.
    pub fn parse(text: &'a str) -> Result<Self, FrameError> {
        let mut envelope: Envelope<'a> = serde_json::from_str(text)?;
        Ok(match &*envelope.frame_type {
            "subscribe" => Self::Subscribe {
                subscription: envelope.subscription()?,
                session_id: envelope.session_id()?,
                options: serde_json::from_str(text)?,
            },
            "record" => Self::Record {
                subscription: envelope.subscription()?,
                record: envelope.record()?,
            },
            "credit" => Self::Credit {
                subscription: envelope.subscription()?,
                bytes: envelope.bytes.ok_or_else(|| envelope.missing("bytes"))?,
            },
            "unsubscribe" => Self::Unsubscribe {
                subscription: envelope.subscription()?,
            },
            unknown => return Err(FrameError::UnknownType(unknown.to_owned())),
        })
    }

    /// The frame's JSON text.
    pub fn to_json(&self) -> String {
        #[derive(Serialize)]
        #[serde(
            tag = "type",
            rename_all = "camelCase",
            rename_all_fields = "camelCase"
        )]
        enum Wire<'a> {
            Subscribe {
                subscription: &'a str,
                session_id: &'a str,
                #[serde(flatten)]
                options: &'a SubscriptionOptions,
            },
            Credit {
                subscription: &'a str,
                bytes: u64,
            },
            Unsubscribe {
                subscription: &'a str,
            },
        }
        encode(&match self {
            Self::Subscribe {
                subscription,
                session_id,
                options,
            } => Wire::Subscribe {
                subscription,
                session_id,
                options,
            },
            Self::Record {
                subscription,
                record,
            } => return record_frame(subscription, record),
            Self::Credit {
                subscription,
                bytes,
            } => Wire::Credit {
                subscription,
                bytes: *bytes,
            },
            Self::Unsubscribe { subscription } => Wire::Unsubscribe { subscription },
        })
    }
}

impl<'a> ServerFrame<'a> {
    /// Read a frame without decoding the record inside it.
    pub fn parse(text: &'a str) -> Result<Self, FrameError> {
        let mut envelope: Envelope<'a> = serde_json::from_str(text)?;
        Ok(match &*envelope.frame_type {
            "subscribed" => Self::Subscribed {
                subscription: envelope.subscription()?,
                session_id: envelope.session_id()?,
            },
            "record" => Self::Record {
                subscription: envelope.subscription()?,
                record: envelope.record()?,
            },
            "unsubscribed" => Self::Unsubscribed {
                subscription: envelope.subscription()?,
                error: envelope.error,
            },
            "error" => Self::Error {
                message: envelope
                    .message
                    .map_or_else(Default::default, |text| text.0),
            },
            _ => Self::Unknown,
        })
    }

    /// The frame's JSON text.
    pub fn to_json(&self) -> String {
        #[derive(Serialize)]
        #[serde(
            tag = "type",
            rename_all = "camelCase",
            rename_all_fields = "camelCase"
        )]
        enum Wire<'a> {
            Subscribed {
                subscription: &'a str,
                session_id: &'a str,
            },
            Unsubscribed {
                subscription: &'a str,
                #[serde(skip_serializing_if = "Option::is_none")]
                error: Option<&'a SubscriptionError>,
            },
            Error {
                message: &'a str,
            },
            Unknown,
        }
        encode(&match self {
            Self::Subscribed {
                subscription,
                session_id,
            } => Wire::Subscribed {
                subscription,
                session_id,
            },
            Self::Record {
                subscription,
                record,
            } => return record_frame(subscription, record),
            Self::Unsubscribed {
                subscription,
                error,
            } => Wire::Unsubscribed {
                subscription,
                error: error.as_ref(),
            },
            Self::Error { message } => Wire::Error { message },
            Self::Unknown => Wire::Unknown,
        })
    }
}

/// Wrap a record without encoding it again.
fn record_frame(subscription: &str, record: &str) -> String {
    let subscription = encode(subscription);
    let mut frame = String::with_capacity(record.len() + subscription.len() + 48);
    frame.push_str(r#"{"type":"record","subscription":"#);
    frame.push_str(&subscription);
    frame.push_str(r#","record":"#);
    frame.push_str(record);
    frame.push('}');
    frame
}

fn encode(value: &(impl Serialize + ?Sized)) -> String {
    serde_json::to_string(value).expect("a frame holds only strings, numbers and flags")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Clients in other languages build and read these exact shapes.
    #[test]
    fn frames_keep_their_documented_wire_form() {
        let subscribe = ClientFrame::Subscribe {
            subscription: "tab \"1\"".into(),
            session_id: "s".into(),
            options: SubscriptionOptions {
                after: Some(7),
                host_coordination: true,
                ..Default::default()
            },
        };
        let text = r#"{"type":"subscribe","subscription":"tab \"1\"","sessionId":"s","after":7,"hostDispatchV1":true}"#;
        assert_eq!(subscribe.to_json(), text);
        assert_eq!(ClientFrame::parse(text).unwrap(), subscribe);

        // The record travels as written, whitespace and key order included.
        let record = r#"{ "type":"prompt",  "message":"a" }"#;
        let text = format!(r#"{{"type":"record","subscription":"1","record":{record}}}"#);
        let frame = ServerFrame::parse(&text).unwrap();
        assert_eq!(
            frame,
            ServerFrame::Record {
                subscription: "1".into(),
                record,
            }
        );
        assert_eq!(frame.to_json(), text);

        let text = r#"{"type":"unsubscribed","subscription":"1","error":{"status":503,"code":"session_restore_failed","message":"m","retryAfter":1}}"#;
        let frame = ServerFrame::parse(text).unwrap();
        assert!(matches!(
            &frame,
            ServerFrame::Unsubscribed { error: Some(error), .. }
                if error.status == 503 && error.retry_after == Some(1)
        ));
        assert_eq!(frame.to_json(), text);
    }

    #[test]
    fn a_client_skips_frames_and_fields_a_newer_core_added() {
        assert_eq!(
            ServerFrame::parse(r#"{"type":"notice","detail":{"a":1}}"#).unwrap(),
            ServerFrame::Unknown
        );
        assert_eq!(
            ServerFrame::parse(r#"{"type":"unsubscribed","subscription":"1","at":3}"#).unwrap(),
            ServerFrame::Unsubscribed {
                subscription: "1".into(),
                error: None,
            }
        );
    }

    #[test]
    fn the_longest_envelope_fits_the_frame_allowance() {
        let subscription = "\u{1}".repeat(MAX_SUBSCRIPTION_ID_BYTES);
        let frame = ServerFrame::Record {
            subscription: subscription.as_str().into(),
            record: "",
        };
        assert!(frame.to_json().len() <= CONNECTION_FRAME_OVERHEAD_BYTES);
    }
}
