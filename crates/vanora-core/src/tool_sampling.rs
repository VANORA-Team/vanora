//! Tool metadata and JSON Schema conversion for provider constrained sampling.

use std::collections::HashSet;

use anyhow::{Result, bail};
use serde_json::{Value, json};

/// Whether a tool requests provider-side strict JSON Schema sampling.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum StrictSampling {
    /// Use strict sampling when the provider accepts the schema; otherwise fall back.
    Prefer,
    /// Require strict sampling and fail when the provider or schema cannot support it.
    Require,
}

/// Provider-side constrained sampling metadata attached to a tool definition.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ConstrainedSampling {
    JsonSchema { strict: StrictSampling },
}

const UNSUPPORTED_STRICT_SCHEMA_KEYS: &[&str] = &[
    "$ref",
    "$defs",
    "definitions",
    "allOf",
    "oneOf",
    "patternProperties",
    "dependentSchemas",
    "dependencies",
    "unevaluatedProperties",
    "propertyNames",
    "contains",
    "prefixItems",
    "not",
    "if",
    "then",
    "else",
];

/// Convert a tool schema to the strict subset expected by provider constrained sampling.
///
/// The input is cloned and validated before conversion. Optional object properties are made
/// nullable and required, while object schemas are closed with `additionalProperties: false`.
pub(crate) fn make_strict_json_schema(schema: &Value) -> Result<Value> {
    let mut schema = schema.clone();
    if !schema.is_object() {
        bail!("root schema must have type object");
    }
    make_json_schema_node_strict(&mut schema)?;
    if schema.get("type").and_then(Value::as_str) != Some("object") {
        bail!("root schema must have type object");
    }
    Ok(schema)
}

fn make_json_schema_node_strict(schema: &mut Value) -> Result<()> {
    let Some(schema_object) = schema.as_object() else {
        bail!("boolean schemas are unsupported");
    };

    for key in UNSUPPORTED_STRICT_SCHEMA_KEYS {
        if schema_object.contains_key(*key) {
            bail!("{key} schemas are unsupported");
        }
    }

    if !schema_object.contains_key("type")
        && !schema_object.contains_key("anyOf")
        && !schema_object.contains_key("enum")
    {
        bail!("schemas without a type are unsupported");
    }

    if let Some(any_of) = schema.get("anyOf") {
        let Some(variants) = any_of.as_array() else {
            bail!("anyOf must contain at least one schema");
        };
        if variants.is_empty() {
            bail!("anyOf must contain at least one schema");
        }
        if variants.iter().any(is_structured_schema) {
            bail!("object and array unions are unsupported");
        }
    }
    if let Some(variants) = schema.get_mut("anyOf").and_then(Value::as_array_mut) {
        for variant in variants {
            make_json_schema_node_strict(variant)?;
        }
    }

    if let Some(items) = schema.get("items") {
        if items.is_array() {
            bail!("tuple schemas are unsupported");
        }
    }
    if let Some(items) = schema.get_mut("items") {
        make_json_schema_node_strict(items)?;
    }

    let is_object_schema = schema.get("type").and_then(Value::as_str) == Some("object");
    if schema.get("properties").is_some() && !is_object_schema {
        bail!("properties require type object");
    }
    if !is_object_schema {
        return Ok(());
    }

    if schema
        .get("additionalProperties")
        .is_some_and(|additional_properties| additional_properties != &Value::Bool(false))
    {
        bail!("schema-valued or true additionalProperties is unsupported");
    }

    if schema
        .get("properties")
        .is_some_and(|properties| !properties.is_object())
    {
        bail!("object properties must be a schema map");
    }
    if let Some(required) = schema.get("required") {
        let Some(required) = required.as_array() else {
            bail!("object required must be a string array");
        };
        if required.iter().any(|key| !key.is_string()) {
            bail!("object required must be a string array");
        }
    }

    let property_names: Vec<String> = schema
        .get("properties")
        .and_then(Value::as_object)
        .map(|properties| properties.keys().cloned().collect())
        .unwrap_or_default();
    let required: HashSet<String> = schema
        .get("required")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    if required
        .iter()
        .any(|key| !property_names.iter().any(|property| property == key))
    {
        bail!("required contains an unknown property");
    }

    if let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut) {
        for name in &property_names {
            let property_schema = properties
                .get_mut(name)
                .expect("property names were collected from this map");
            make_json_schema_node_strict(property_schema)?;
            if !required.contains(name) && !schema_allows_null(property_schema) {
                *property_schema = json!({
                    "anyOf": [property_schema.clone(), {"type": "null"}]
                });
            }
        }
    }

    let schema_object = schema
        .as_object_mut()
        .expect("object schema was checked before mutation");
    schema_object.insert(
        "required".to_owned(),
        Value::Array(property_names.into_iter().map(Value::String).collect()),
    );
    schema_object.insert("additionalProperties".to_owned(), Value::Bool(false));
    Ok(())
}

fn is_structured_schema(schema: &Value) -> bool {
    has_schema_type(schema, "object")
        || has_schema_type(schema, "array")
        || schema.get("properties").is_some()
        || schema.get("items").is_some()
}

fn has_schema_type(schema: &Value, expected: &str) -> bool {
    match schema.get("type") {
        Some(Value::String(schema_type)) => schema_type == expected,
        Some(Value::Array(schema_types)) => schema_types
            .iter()
            .any(|schema_type| schema_type.as_str() == Some(expected)),
        _ => false,
    }
}

fn schema_allows_null(schema: &Value) -> bool {
    if schema.get("type").and_then(Value::as_str) == Some("null")
        || has_schema_type(schema, "null")
        || schema.get("const").is_some_and(Value::is_null)
        || schema
            .get("enum")
            .and_then(Value::as_array)
            .is_some_and(|values| values.iter().any(Value::is_null))
    {
        return true;
    }
    schema
        .get("anyOf")
        .and_then(Value::as_array)
        .is_some_and(|variants| variants.iter().any(schema_allows_null))
}
