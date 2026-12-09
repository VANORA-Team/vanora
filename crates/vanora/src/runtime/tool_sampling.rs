//! Tool metadata and JSON Schema conversion for provider constrained sampling.

use std::collections::HashSet;

use anyhow::{Result, bail};
use serde_json::{Value, json};

use crate::runtime::model::ToolSpec;

/// Whether a tool requests provider-side strict JSON Schema sampling.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum StrictSampling {
    /// Use strict sampling when the provider accepts the schema; otherwise fall back.
    Prefer,
    /// Require strict sampling and fail when the provider or schema cannot support it.
    Require,
}

/// Provider-side constrained sampling metadata attached to a tool definition.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum ConstrainedSampling {
    JsonSchema {
        strict: StrictSampling,
    },
    // Provider adapters already preserve Pi's grammar path, but no built-in tool
    // requests grammar sampling yet.
    #[allow(dead_code)]
    Grammar {
        openai_lark: Option<String>,
        openai_regex: Option<String>,
    },
}

/// OpenAI's grammar custom-tool representation and the string argument that carries its input.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct GrammarSampling {
    pub syntax: &'static str,
    pub definition: String,
    pub input_property: String,
}

/// Stateful conversion of grammar input deltas into the JSON argument text used by Pi.
#[derive(Clone, Debug, Default)]
pub(crate) struct GrammarToolInputBuffer {
    input: String,
    started: bool,
    closed: bool,
}

impl GrammarToolInputBuffer {
    pub(crate) fn input(&self) -> &str {
        &self.input
    }
}

/// Resolve an OpenAI grammar variant and validate its single required string input property.
///
/// Unsupported models leave the tool as an ordinary function tool, matching Pi's fallback.
pub(crate) fn resolve_grammar_constrained_sampling(
    tool: &ToolSpec,
    supports_openai_grammar_tools: bool,
) -> Result<Option<GrammarSampling>> {
    let Some(ConstrainedSampling::Grammar {
        openai_lark,
        openai_regex,
    }) = tool.constrained_sampling.as_ref()
    else {
        return Ok(None);
    };
    if !supports_openai_grammar_tools {
        return Ok(None);
    }

    let lark = openai_lark
        .as_deref()
        .filter(|definition| !definition.trim().is_empty());
    let regex = openai_regex
        .as_deref()
        .filter(|definition| !definition.trim().is_empty());
    let Some((syntax, definition)) = lark
        .map(|definition| ("lark", definition))
        .or_else(|| regex.map(|definition| ("regex", definition)))
    else {
        bail!(
            "Tool {:?} cannot use grammar constrained sampling: no supported grammar variant was provided.",
            tool.name
        );
    };

    let input_property = infer_grammar_input_property(tool).map_err(|error| {
        anyhow::anyhow!(
            "Tool {:?} cannot use grammar constrained sampling: {error}.",
            tool.name
        )
    })?;
    Ok(Some(GrammarSampling {
        syntax,
        definition: definition.to_owned(),
        input_property,
    }))
}

/// Resolve every declared tool's OpenAI grammar input property by tool name.
pub(crate) fn resolve_grammar_tool_input_properties(
    tools: &[ToolSpec],
    supports_openai_grammar_tools: bool,
) -> Result<std::collections::BTreeMap<String, String>> {
    let mut properties = std::collections::BTreeMap::new();
    for tool in tools {
        if let Some(grammar) =
            resolve_grammar_constrained_sampling(tool, supports_openai_grammar_tools)?
        {
            properties.insert(tool.name.to_owned(), grammar.input_property);
        }
    }
    Ok(properties)
}

/// Append a grammar input delta and return its JSON-escaped argument delta.
pub(crate) fn append_grammar_tool_input_json_delta(
    buffer: &mut GrammarToolInputBuffer,
    input_property: &str,
    input_delta: &str,
) -> Result<Option<String>> {
    if buffer.closed {
        bail!("grammar tool input for property {input_property:?} changed after it was closed");
    }
    if input_delta.is_empty() {
        return Ok(None);
    }
    buffer.input.push_str(input_delta);
    let start = grammar_tool_input_json_start(buffer, input_property);
    let escaped = serde_json::to_string(input_delta)?;
    Ok(Some(format!("{start}{}", &escaped[1..escaped.len() - 1])))
}

/// Close grammar input, checking that a provider's final value extends the streamed value.
pub(crate) fn close_grammar_tool_input_json(
    buffer: &mut GrammarToolInputBuffer,
    input_property: &str,
    final_input: Option<&str>,
) -> Result<Option<String>> {
    if buffer.closed {
        if final_input.is_none_or(|final_input| final_input == buffer.input.as_str()) {
            return Ok(None);
        }
        bail!("grammar tool input for property {input_property:?} changed after it was closed");
    }
    if final_input.is_some_and(|final_input| !final_input.starts_with(&buffer.input)) {
        bail!("grammar tool input for property {input_property:?} changed non-monotonically");
    }
    let rest = final_input.map_or("", |final_input| &final_input[buffer.input.len()..]);
    if let Some(final_input) = final_input {
        buffer.input = final_input.to_owned();
    }
    buffer.closed = true;
    let start = grammar_tool_input_json_start(buffer, input_property);
    let escaped = serde_json::to_string(rest)?;
    Ok(Some(format!(
        "{start}{}\"}}",
        &escaped[1..escaped.len() - 1]
    )))
}

/// Extract a grammar tool's raw input string, reporting the tool name on malformed calls.
pub(crate) fn get_grammar_tool_input(
    tool_name: &str,
    arguments: &Value,
    input_property: &str,
) -> Result<String> {
    arguments
        .get(input_property)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "Grammar tool call {tool_name:?} requires argument {input_property:?} to be a string."
            )
        })
}

fn grammar_tool_input_json_start(
    buffer: &mut GrammarToolInputBuffer,
    input_property: &str,
) -> String {
    if buffer.started {
        return String::new();
    }
    buffer.started = true;
    let property = serde_json::to_string(input_property).expect("serializing a string cannot fail");
    format!("{{{property}:") + "\""
}

fn infer_grammar_input_property(tool: &ToolSpec) -> Result<String> {
    if tool.input_schema.get("type").and_then(Value::as_str) != Some("object") {
        bail!("grammar constrained sampling requires an object parameter schema");
    }
    let Some(required) = tool.input_schema.get("required").and_then(Value::as_array) else {
        bail!("grammar constrained sampling requires exactly one required string property");
    };
    if required.len() != 1 {
        bail!("grammar constrained sampling requires exactly one required string property");
    }
    let Some(property) = required[0].as_str() else {
        bail!("grammar constrained sampling requires exactly one required string property");
    };
    let Some(property_schema) = tool
        .input_schema
        .get("properties")
        .and_then(Value::as_object)
        .and_then(|properties| properties.get(property))
    else {
        bail!("grammar constrained sampling requires a properties entry for {property}");
    };
    if property_schema.get("type").and_then(Value::as_str) != Some("string") {
        bail!("grammar constrained sampling property {property} must have type string");
    }
    Ok(property.to_owned())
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

    if let Some(items) = schema.get("items")
        && items.is_array()
    {
        bail!("tuple schemas are unsupported");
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
