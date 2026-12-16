//! Check the shared JSON Schema subset used by deferred inputs and subagent outputs.

use anyhow::{Result, bail};
use serde_json::Value;

/// Paths only include schema keys and array indices. Diagnostics must never echo input values.
/// Tool-specific parsers still enforce conditional constraints and domain rules.
pub(crate) fn validate(value: &Value, schema: &Value, path: &str) -> Result<()> {
    if let Some(types) = schema.get("type") {
        let matches = |kind: &str| match kind {
            "object" => value.is_object(),
            "array" => value.is_array(),
            "string" => value.is_string(),
            "number" => value.is_number(),
            "integer" => value.as_i64().is_some() || value.as_u64().is_some(),
            "boolean" => value.is_boolean(),
            "null" => value.is_null(),
            _ => false,
        };
        let accepted = match types {
            Value::String(kind) => matches(kind),
            Value::Array(kinds) => kinds.iter().filter_map(Value::as_str).any(matches),
            _ => true,
        };
        if !accepted {
            bail!("{path} must have type {types}");
        }
    }
    if let Some(options) = schema.get("enum").and_then(Value::as_array)
        && !options.contains(value)
    {
        bail!("{path} must be one of the declared enum values");
    }
    if let Some(required) = schema.get("required").and_then(Value::as_array)
        && let Some(object) = value.as_object()
    {
        for key in required.iter().filter_map(Value::as_str) {
            if !object.contains_key(key) {
                bail!("missing {path}.{key}");
            }
        }
    }
    if let (Some(properties), Some(object)) = (
        schema.get("properties").and_then(Value::as_object),
        value.as_object(),
    ) {
        for (key, child) in properties {
            if let Some(value) = object.get(key) {
                validate(value, child, &format!("{path}.{key}"))?;
            }
        }
    }
    if let (Some(items), Some(array)) = (schema.get("items"), value.as_array()) {
        for (index, item) in array.iter().enumerate() {
            validate(item, items, &format!("{path}[{index}]"))?;
        }
    }
    Ok(())
}
