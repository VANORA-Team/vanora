//! Session summaries read from the record stream without building entry payloads.
//!
//! A listing needs the header, the entry tree, and a few message fields, while
//! the entries themselves can hold megabytes of tool output. Each record is
//! therefore read into a flat structure whose entry payload is reduced to a
//! [`MessageDigest`]: the summary fields are kept and everything else is
//! skipped without being materialized as JSON values.

use std::collections::HashMap;
use std::fmt;
use std::io::BufRead;
use std::marker::PhantomData;
use std::path::Path;

use serde::Deserialize;
use serde::de::{self, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::Value;

use crate::{
    EntryId, SESSION_SCHEMA_VERSION, SessionError, SessionId, SessionSummary, normalize_preview,
    truncate_preview,
};

/// One JSONL record with only the fields a summary reads.
///
/// The on-disk record is an internally tagged enum, which serde buffers in
/// full before choosing a variant. This flat form is read in one pass, and the
/// caller checks that the fields its record type requires are present.
#[derive(Deserialize)]
struct SummaryRecord {
    #[serde(rename = "type")]
    record_type: SummaryRecordType,
    version: u32,
    #[serde(default)]
    id: Option<SessionId>,
    #[serde(default)]
    created_at_ms: Option<u64>,
    #[serde(default, deserialize_with = "present")]
    metadata: Option<Value>,
    #[serde(default)]
    entry: Option<SummaryEntry>,
    #[serde(default)]
    entry_id: Option<EntryId>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum SummaryRecordType {
    Header,
    Entry,
    ActiveLeaf,
}

#[derive(Deserialize)]
struct SummaryEntry {
    id: EntryId,
    parent_id: Option<EntryId>,
    created_at_ms: u64,
    kind: String,
    data: Picked<MessageDigest>,
}

/// Keep a present field even when it is JSON `null`, which header metadata
/// may legitimately be.
fn present<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

/// What one entry contributes to a summary.
struct EntrySummary {
    parent_id: Option<EntryId>,
    user_preview: Option<String>,
    assistant_preview: Option<String>,
    message_timestamp: Option<u64>,
}

impl EntrySummary {
    /// Mirror `user_message_text`, `assistant_message_text`, and
    /// `message_timestamp` on the digest of one entry.
    fn new(entry: SummaryEntry) -> Self {
        let SummaryEntry {
            parent_id,
            created_at_ms,
            kind,
            data: Picked(digest),
            ..
        } = entry;
        let mut summary = Self {
            parent_id,
            user_preview: None,
            assistant_preview: None,
            message_timestamp: None,
        };
        if kind != "message" {
            return summary;
        }
        let payload = digest.payload.as_ref().unwrap_or(&digest.own);
        let message_type = digest.message_type.as_deref();
        let is_user = matches!(message_type, Some("user" | "user_at" | "user_with_images"));
        let is_assistant = message_type == Some("assistant");
        if is_user && !digest.rpc_bash {
            summary.user_preview = payload
                .string
                .as_deref()
                .or(payload.text.as_deref())
                .map(message_preview);
        }
        if is_assistant {
            summary.assistant_preview = payload
                .text
                .as_deref()
                .filter(|text| !text.trim().is_empty())
                .or(payload.replay.first_text.as_deref())
                .map(message_preview);
        }
        if is_user || is_assistant {
            summary.message_timestamp = Some(
                payload
                    .timestamp
                    .or(payload.replay.timestamp)
                    .unwrap_or(created_at_ms),
            );
        }
        summary
    }
}

fn message_preview(text: &str) -> String {
    truncate_preview(&normalize_preview(text), 120)
}

/// Summarize one session record stream with the same validation as a full
/// load. A torn final record is ignored, exactly as a load ignores it.
pub(crate) fn read_summary(
    mut reader: impl BufRead,
    path: &Path,
    expected_id: SessionId,
) -> Result<SessionSummary, SessionError> {
    let mut line = String::new();
    let mut line_number = 0usize;
    let mut header: Option<(u64, Value)> = None;
    let mut entries: Vec<EntrySummary> = Vec::new();
    let mut indices: HashMap<EntryId, usize> = HashMap::new();
    let mut active_leaf = None;
    let mut saw_head = false;

    loop {
        line.clear();
        let read = reader
            .read_line(&mut line)
            .map_err(|source| SessionError::io(path.to_path_buf(), source))?;
        if read == 0 {
            break;
        }
        line_number += 1;
        if line.trim().is_empty() {
            continue;
        }
        let record: SummaryRecord = match serde_json::from_str(&line) {
            Ok(record) => record,
            Err(_) if !line.ends_with('\n') => break,
            Err(source) => {
                return Err(SessionError::InvalidJsonLine {
                    path: path.to_path_buf(),
                    line: line_number,
                    source,
                });
            }
        };
        if record.version != SESSION_SCHEMA_VERSION {
            return Err(SessionError::UnsupportedVersion {
                path: path.to_path_buf(),
                line: line_number,
                version: record.version,
            });
        }
        let sequence_error = move |message: String| SessionError::InvalidRecordSequence {
            path: path.to_path_buf(),
            line: line_number,
            message,
        };
        match record.record_type {
            SummaryRecordType::Header => {
                if header.is_some() {
                    return Err(sequence_error("header must be the first record".into()));
                }
                let (Some(id), Some(created_at_ms), Some(metadata)) =
                    (record.id, record.created_at_ms, record.metadata)
                else {
                    return Err(sequence_error("header record is incomplete".into()));
                };
                if id != expected_id {
                    return Err(SessionError::SessionIdMismatch {
                        path: path.to_path_buf(),
                        expected: expected_id,
                        actual: id,
                    });
                }
                header = Some((created_at_ms, metadata));
            }
            SummaryRecordType::Entry => {
                if header.is_none() {
                    return Err(sequence_error("entry appears before header".into()));
                }
                let Some(entry) = record.entry else {
                    return Err(sequence_error("entry record has no entry".into()));
                };
                if indices.contains_key(&entry.id) {
                    return Err(sequence_error(format!("duplicate entry ID {}", entry.id)));
                }
                if let Some(parent_id) = entry.parent_id
                    && !indices.contains_key(&parent_id)
                {
                    return Err(sequence_error(format!(
                        "parent entry {parent_id} is missing or appears later"
                    )));
                }
                indices.insert(entry.id, entries.len());
                entries.push(EntrySummary::new(entry));
            }
            SummaryRecordType::ActiveLeaf => {
                if header.is_none() {
                    return Err(sequence_error(
                        "active-leaf record appears before header".into(),
                    ));
                }
                if let Some(entry_id) = record.entry_id
                    && !indices.contains_key(&entry_id)
                {
                    return Err(sequence_error(format!(
                        "active leaf {entry_id} does not exist"
                    )));
                }
                active_leaf = record.entry_id;
                saw_head = true;
            }
        }
    }

    let Some((created_at_ms, metadata)) = header else {
        return Err(SessionError::InvalidRecordSequence {
            path: path.to_path_buf(),
            line: 1,
            message: "session file is empty".into(),
        });
    };
    if !saw_head {
        return Err(SessionError::InvalidRecordSequence {
            path: path.to_path_buf(),
            line: line_number,
            message: "active-leaf record is missing".into(),
        });
    }

    // Parents precede their children, so walking up from the leaf terminates.
    let mut on_branch = vec![false; entries.len()];
    let mut cursor = active_leaf;
    while let Some(index) = cursor.and_then(|id| indices.get(&id).copied()) {
        on_branch[index] = true;
        cursor = entries[index].parent_id;
    }
    // Like `SessionSnapshot::first_message_preview`, a session without an
    // active leaf falls back to every entry in persisted order.
    let selected = || {
        entries
            .iter()
            .zip(&on_branch)
            .filter(|(_, on_branch)| active_leaf.is_none() || **on_branch)
            .map(|(entry, _)| entry)
    };
    let first_message_preview = selected()
        .find_map(|entry| entry.user_preview.clone())
        .or_else(|| selected().find_map(|entry| entry.assistant_preview.clone()));
    let last_message_at_ms = selected().filter_map(|entry| entry.message_timestamp).max();

    let metadata = metadata.as_object();
    let metadata_text = |key: &str| {
        metadata
            .and_then(|metadata| metadata.get(key))
            .and_then(Value::as_str)
    };
    Ok(SessionSummary {
        id: expected_id,
        created_at_ms,
        display_name: metadata_text("name").map(str::to_owned),
        entry_count: entries.len(),
        active_leaf,
        cwd: metadata_text("cwd")
            .filter(|cwd| !cwd.trim().is_empty())
            .map(str::to_owned),
        last_message_at_ms,
        first_message_preview,
        parent_session: metadata_text("parentSession")
            .filter(|id| !id.trim().is_empty())
            .map(str::to_owned),
    })
}

/// A JSON value read leniently, the way `Value` accessors read it: the kinds a
/// summary field uses are kept, and every other kind is consumed and ignored
/// instead of failing the record.
trait Pick: Default {
    fn string(_value: &str) -> Self {
        Self::default()
    }

    fn unsigned(_value: u64) -> Self {
        Self::default()
    }

    fn boolean(_value: bool) -> Self {
        Self::default()
    }

    fn object<'de, A: MapAccess<'de>>(mut map: A) -> Result<Self, A::Error> {
        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
        Ok(Self::default())
    }

    fn array<'de, A: SeqAccess<'de>>(mut seq: A) -> Result<Self, A::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(Self::default())
    }
}

/// Deserializes any JSON value into a [`Pick`] type.
struct Picked<T>(T);

impl<'de, T: Pick> Deserialize<'de> for Picked<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer
            .deserialize_any(PickVisitor(PhantomData))
            .map(Picked)
    }
}

struct PickVisitor<T>(PhantomData<T>);

impl<'de, T: Pick> Visitor<'de> for PickVisitor<T> {
    type Value = T;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("any JSON value")
    }

    fn visit_bool<E: de::Error>(self, value: bool) -> Result<T, E> {
        Ok(T::boolean(value))
    }

    fn visit_i64<E: de::Error>(self, _value: i64) -> Result<T, E> {
        Ok(T::default())
    }

    fn visit_u64<E: de::Error>(self, value: u64) -> Result<T, E> {
        Ok(T::unsigned(value))
    }

    fn visit_f64<E: de::Error>(self, _value: f64) -> Result<T, E> {
        Ok(T::default())
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<T, E> {
        Ok(T::string(value))
    }

    fn visit_unit<E: de::Error>(self) -> Result<T, E> {
        Ok(T::default())
    }

    fn visit_none<E: de::Error>(self) -> Result<T, E> {
        Ok(T::default())
    }

    fn visit_some<D: Deserializer<'de>>(self, deserializer: D) -> Result<T, D::Error> {
        deserializer.deserialize_any(self)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<T, A::Error> {
        T::array(seq)
    }

    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<T, A::Error> {
        T::object(map)
    }
}

/// Object keys a digest reads; every other key is skipped.
#[derive(Default)]
enum Key {
    Type,
    RpcBash,
    Payload,
    Text,
    Timestamp,
    Replay,
    Content,
    #[default]
    Other,
}

impl Pick for Key {
    fn string(value: &str) -> Self {
        match value {
            "type" => Self::Type,
            "vanoraRpcBash" => Self::RpcBash,
            "payload" => Self::Payload,
            "text" => Self::Text,
            "timestamp" => Self::Timestamp,
            "replay" => Self::Replay,
            "content" => Self::Content,
            _ => Self::Other,
        }
    }
}

#[derive(Default)]
struct JsonString(Option<String>);

impl Pick for JsonString {
    fn string(value: &str) -> Self {
        Self(Some(value.to_owned()))
    }
}

#[derive(Default)]
struct JsonU64(Option<u64>);

impl Pick for JsonU64 {
    fn unsigned(value: u64) -> Self {
        Self(Some(value))
    }
}

#[derive(Default)]
struct JsonBool(bool);

impl Pick for JsonBool {
    fn boolean(value: bool) -> Self {
        Self(value)
    }
}

/// The summary fields of one message entry's `data`.
#[derive(Default)]
struct MessageDigest {
    message_type: Option<String>,
    rpc_bash: bool,
    /// The `payload` field, when present (even as `null`).
    payload: Option<PayloadDigest>,
    /// Fields read from `data` itself, which stand in for a missing payload.
    own: PayloadDigest,
}

impl Pick for MessageDigest {
    fn object<'de, A: MapAccess<'de>>(mut map: A) -> Result<Self, A::Error> {
        let mut digest = Self::default();
        while let Some(Picked(key)) = map.next_key::<Picked<Key>>()? {
            match key {
                Key::Type => {
                    let Picked(JsonString(message_type)) =
                        map.next_value::<Picked<JsonString>>()?;
                    digest.message_type = message_type;
                }
                Key::RpcBash => {
                    let Picked(JsonBool(rpc_bash)) = map.next_value::<Picked<JsonBool>>()?;
                    digest.rpc_bash = rpc_bash;
                }
                Key::Payload => {
                    let Picked(payload) = map.next_value::<Picked<PayloadDigest>>()?;
                    digest.payload = Some(payload);
                }
                key => {
                    if !digest.own.read_field(&key, &mut map)? {
                        map.next_value::<IgnoredAny>()?;
                    }
                }
            }
        }
        Ok(digest)
    }
}

/// The summary fields of a message payload.
#[derive(Default)]
struct PayloadDigest {
    /// The payload itself, when it is a JSON string.
    string: Option<String>,
    text: Option<String>,
    timestamp: Option<u64>,
    replay: ReplayDigest,
}

impl PayloadDigest {
    /// Read the value of `key` when this digest uses it. Returns `false`, with
    /// the value still unread, for a key it does not use.
    fn read_field<'de, A: MapAccess<'de>>(
        &mut self,
        key: &Key,
        map: &mut A,
    ) -> Result<bool, A::Error> {
        match key {
            Key::Text => {
                let Picked(JsonString(text)) = map.next_value::<Picked<JsonString>>()?;
                self.text = text;
            }
            Key::Timestamp => {
                let Picked(JsonU64(timestamp)) = map.next_value::<Picked<JsonU64>>()?;
                self.timestamp = timestamp;
            }
            Key::Replay => {
                let Picked(replay) = map.next_value::<Picked<ReplayDigest>>()?;
                self.replay = replay;
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
}

impl Pick for PayloadDigest {
    fn string(value: &str) -> Self {
        Self {
            string: Some(value.to_owned()),
            ..Self::default()
        }
    }

    fn object<'de, A: MapAccess<'de>>(mut map: A) -> Result<Self, A::Error> {
        let mut digest = Self::default();
        while let Some(Picked(key)) = map.next_key::<Picked<Key>>()? {
            if !digest.read_field(&key, &mut map)? {
                map.next_value::<IgnoredAny>()?;
            }
        }
        Ok(digest)
    }
}

/// The summary fields of a Pi replay record.
#[derive(Default)]
struct ReplayDigest {
    timestamp: Option<u64>,
    /// The first non-blank text block of `content`.
    first_text: Option<String>,
}

impl Pick for ReplayDigest {
    fn object<'de, A: MapAccess<'de>>(mut map: A) -> Result<Self, A::Error> {
        let mut digest = Self::default();
        while let Some(Picked(key)) = map.next_key::<Picked<Key>>()? {
            match key {
                Key::Timestamp => {
                    let Picked(JsonU64(timestamp)) = map.next_value::<Picked<JsonU64>>()?;
                    digest.timestamp = timestamp;
                }
                Key::Content => {
                    let Picked(ContentText(text)) = map.next_value::<Picked<ContentText>>()?;
                    digest.first_text = text;
                }
                _ => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(digest)
    }
}

/// The first non-blank `text` block of a replay content array.
#[derive(Default)]
struct ContentText(Option<String>);

impl Pick for ContentText {
    fn array<'de, A: SeqAccess<'de>>(mut seq: A) -> Result<Self, A::Error> {
        let mut found = None;
        while found.is_none() {
            let Some(Picked(block)) = seq.next_element::<Picked<TextBlock>>()? else {
                return Ok(Self(None));
            };
            if block.is_text {
                found = block.text.filter(|text| !text.trim().is_empty());
            }
        }
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(Self(found))
    }
}

#[derive(Default)]
struct TextBlock {
    is_text: bool,
    text: Option<String>,
}

impl Pick for TextBlock {
    fn object<'de, A: MapAccess<'de>>(mut map: A) -> Result<Self, A::Error> {
        let mut block = Self::default();
        while let Some(Picked(key)) = map.next_key::<Picked<Key>>()? {
            match key {
                Key::Type => {
                    let Picked(JsonString(block_type)) = map.next_value::<Picked<JsonString>>()?;
                    block.is_text = block_type.as_deref() == Some("text");
                }
                Key::Text => {
                    let Picked(JsonString(text)) = map.next_value::<Picked<JsonString>>()?;
                    block.text = text;
                }
                _ => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(block)
    }
}
