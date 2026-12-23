//! Keeps stored JSON at a depth that can be read again.
//!
//! serde_json writes a value of any depth but refuses to read a text with more than 127 levels, so
//! one deep value would make everything stored with it unreadable. What lies too deep is therefore
//! stored as a string with its JSON text. A text that is too deep already is read the same way.

use indexmap::IndexMap;
use serde::de::DeserializeOwned;
use serde_json::{Value, value::RawValue};

/// Levels of arrays and objects that a stored value may have. The distance to 127 is for the
/// record around the value and for the messages that carry it to a client.
const MAX_LEVELS: usize = 100;

/// Replace every array and object that lies too deep in `value` by its JSON text.
pub(super) fn limit(value: &mut Value) {
    limit_to(value, MAX_LEVELS);
}

fn limit_to(value: &mut Value, levels: usize) {
    match value {
        Value::Array(_) | Value::Object(_) if levels == 0 => {
            *value = Value::String(value.to_string());
        }
        Value::Array(items) => {
            for item in items {
                limit_to(item, levels - 1);
            }
        }
        Value::Object(fields) => {
            for field in fields.values_mut() {
                limit_to(field, levels - 1);
            }
        }
        _ => {}
    }
}

/// Parse stored JSON of any depth.
pub(super) fn from_str<T: DeserializeOwned>(text: &str) -> serde_json::Result<T> {
    match serde_json::from_str(text) {
        // serde_json has no other way to tell this error from the rest.
        Err(error) if error.to_string().starts_with("recursion limit exceeded") => {
            serde_json::from_value(parse(text, MAX_LEVELS)?)
        }
        result => result,
    }
}

/// Parse one level at a time. serde_json finds the end of a [`RawValue`] without recursion.
fn parse(text: &str, levels: usize) -> serde_json::Result<Value> {
    match text.trim_start().as_bytes().first() {
        Some(b'[' | b'{') if levels == 0 => Ok(Value::String(text.to_owned())),
        Some(b'[') => serde_json::from_str::<Vec<&RawValue>>(text)?
            .into_iter()
            .map(|item| parse(item.get(), levels - 1))
            .collect(),
        Some(b'{') => serde_json::from_str::<IndexMap<String, &RawValue>>(text)?
            .into_iter()
            .map(|(key, field)| parse(field.get(), levels - 1).map(|field| (key, field)))
            .collect(),
        _ => serde_json::from_str(text),
    }
}
