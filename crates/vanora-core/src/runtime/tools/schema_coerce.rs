//! Loose JSON Schema argument coercion aligned with `@earendil-works/pi-schema`.
//!
//! Coercion normalizes common LLM type mismatches (numeric strings, `"true"`/`"false"`
//! booleans, single values where an array is expected, and explicit `null` on optional
//! non-nullable properties) before authorization and execution so built-in, MCP, and
//! plugin tools receive consistent inputs.

use std::collections::HashSet;

use serde_json::{Map, Number, Value};

/// Coerce `input` against a tool's JSON Schema `schema`.
///
/// The operation is idempotent: coercing an already coerced value produces the
/// same value.
pub(crate) fn coerce_tool_arguments(schema: &Value, input: &Value) -> Value {
    coerce_value(schema, input)
}

/// Providers can fill unused sandbox options with null, empty lists or empty
/// objects. Prune known fields from the leaves up so unknown names and values
/// of the wrong type still reach the authorization gate.
pub(super) fn omit_empty_sandbox_options(input: &mut Value) {
    fn omit(object: &mut Value, names: &[&str], is_empty: fn(&Value) -> bool) {
        if let Some(fields) = object.as_object_mut() {
            fields.retain(|key, value| !names.contains(&key.as_str()) || !is_empty(value));
        }
    }

    let Some(extra) = input.get_mut("additionalPermissions") else {
        return;
    };
    let empty_list = |v: &Value| v.is_null() || v.as_array().is_some_and(Vec::is_empty);
    let empty_object = |v: &Value| v.is_null() || v.as_object().is_some_and(Map::is_empty);
    if let Some(files) = extra.get_mut("fileSystem") {
        omit(files, &["readRoots", "writeRoots"], empty_list);
    }
    if let Some(network) = extra.get_mut("network") {
        omit(network, &["domains"], empty_list);
    }
    omit(extra, &["fileSystem", "network"], empty_object);
    omit(input, &["additionalPermissions"], empty_object);
}

fn schema_types(schema: &Value) -> Vec<&str> {
    match schema.get("type") {
        Some(Value::String(kind)) => vec![kind.as_str()],
        Some(Value::Array(items)) => items.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    }
}

fn schema_allows_null(schema: &Value) -> bool {
    let types = schema_types(schema);
    if schema == false
        || (!types.is_empty() && !types.contains(&"null"))
        || schema.get("const").is_some_and(|value| !value.is_null())
        || schema
            .get("enum")
            .and_then(Value::as_array)
            .is_some_and(|values| !values.iter().any(Value::is_null))
    {
        return false;
    }
    if schema
        .get("anyOf")
        .and_then(Value::as_array)
        .is_some_and(|branches| !branches.iter().any(schema_allows_null))
        || schema
            .get("oneOf")
            .and_then(Value::as_array)
            .is_some_and(|branches| {
                branches
                    .iter()
                    .filter(|branch| schema_allows_null(branch))
                    .count()
                    != 1
            })
        || schema
            .get("allOf")
            .and_then(Value::as_array)
            .is_some_and(|branches| !branches.iter().all(schema_allows_null))
    {
        return false;
    }
    // An unconstrained property permits null. Preserve it for full validation
    // when the schema has constraints (such as references) we cannot coerce.
    true
}

fn value_matches_type_name(kind: &str, value: &Value) -> bool {
    match kind {
        "null" => value.is_null(),
        "boolean" => value.is_boolean(),
        "integer" => match value {
            Value::Number(number) => {
                number.is_i64()
                    || number.is_u64()
                    || number
                        .as_f64()
                        .is_some_and(|f| f.is_finite() && f.fract() == 0.0)
            }
            _ => false,
        },
        "number" => value.is_number(),
        "string" => value.is_string(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        _ => false,
    }
}

fn branch_matches_root_type(schema: &Value, value: &Value) -> bool {
    if let Some(expected) = schema.get("const") {
        return value == expected;
    }
    if let Some(values) = schema.get("enum").and_then(Value::as_array) {
        return values.iter().any(|candidate| candidate == value);
    }
    let types = schema_types(schema);
    if !types.is_empty() {
        return types
            .iter()
            .any(|kind| value_matches_type_name(kind, value));
    }
    for key in ["anyOf", "oneOf"] {
        if let Some(branches) = schema.get(key).and_then(Value::as_array) {
            return branches
                .iter()
                .any(|branch| branch_matches_root_type(branch, value));
        }
    }
    if schema.get("properties").is_some_and(Value::is_object) {
        return value.is_object();
    }
    if schema.get("items").is_some_and(Value::is_object) {
        return value.is_array();
    }
    false
}

fn object_matches_branch_constraints(branch: &Value, object: &Map<String, Value>) -> bool {
    if let Some(required) = branch.get("required").and_then(Value::as_array)
        && required
            .iter()
            .filter_map(Value::as_str)
            .any(|key| !object.contains_key(key))
    {
        return false;
    }
    let Some(properties) = branch.get("properties").and_then(Value::as_object) else {
        return true;
    };
    for (key, prop_schema) in properties {
        let Some(val) = object.get(key) else {
            continue;
        };
        if let Some(expected) = prop_schema.get("const")
            && val != expected
        {
            return false;
        }
        if let Some(values) = prop_schema.get("enum").and_then(Value::as_array)
            && !values.iter().any(|candidate| candidate == val)
        {
            return false;
        }
    }
    true
}

fn coerce_value(schema: &Value, value: &Value) -> Value {
    let Some(schema_obj) = schema.as_object() else {
        return value.clone();
    };
    // Composition adds constraints to the surrounding schema. Process the
    // common properties first so branches that only specify conditional
    // requirements cannot skip their types (for example agent.background).
    let mut current = value.clone();
    let types = schema_types(schema);
    let accepts_string = types.contains(&"string");

    if current.is_object()
        && (types.contains(&"object")
            || (types.is_empty() && schema_obj.get("properties").is_some_and(Value::is_object)))
    {
        current = coerce_object(schema_obj, &current);
    } else if !accepts_string
        && types.contains(&"integer")
        && let Value::String(text) = &current
    {
        if let Some(number) = parse_integer_string(text) {
            current = Value::Number(number);
        }
    } else if !accepts_string
        && types.contains(&"number")
        && let Value::String(text) = &current
    {
        if let Some(number) = parse_number_string(text) {
            current = Value::Number(number);
        }
    } else if !accepts_string
        && types.contains(&"boolean")
        && let Value::String(text) = &current
    {
        if let Some(flag) = parse_bool_string(text) {
            current = Value::Bool(flag);
        }
    } else if types.contains(&"array")
        || (types.is_empty() && schema_obj.get("items").is_some_and(Value::is_object))
    {
        let item_schema = schema_obj.get("items").filter(|item| item.is_object());
        if let Value::Array(items) = &current {
            if let Some(item_schema) = item_schema {
                current = Value::Array(
                    items
                        .iter()
                        .map(|item| coerce_value(item_schema, item))
                        .collect(),
                );
            }
        } else {
            let already_matches_other_type = types
                .iter()
                .any(|kind| *kind != "array" && value_matches_type_name(kind, &current));
            let allow_null_wrap = item_schema.is_some_and(schema_allows_null);
            if !already_matches_other_type && (!current.is_null() || allow_null_wrap) {
                let coerced_item = item_schema
                    .map_or_else(|| current.clone(), |item| coerce_value(item, &current));
                current = Value::Array(vec![coerced_item]);
            }
        }
    }

    for union_key in ["anyOf", "oneOf"] {
        if let Some(branches) = schema_obj.get(union_key).and_then(Value::as_array) {
            current = coerce_alternatives(branches, &current);
        }
    }
    if let Some(branches) = schema_obj.get("allOf").and_then(Value::as_array) {
        for branch in branches {
            if branch.get("not").is_some() && branch.as_object().is_some_and(|map| map.len() == 1) {
                continue;
            }
            current = coerce_value(branch, &current);
        }
    }

    current
}

/// Keep an already matching union type, including objects or JSON strings in
/// `edit.edits`, and prefer the branch selected by its required/discriminator fields.
fn coerce_alternatives(branches: &[Value], value: &Value) -> Value {
    let matching = branches
        .iter()
        .filter(|branch| branch_matches_root_type(branch, value))
        .collect::<Vec<_>>();
    if !matching.is_empty() {
        if let Value::Object(map) = value {
            let chosen = matching
                .iter()
                .copied()
                .find(|branch| object_matches_branch_constraints(branch, map))
                .unwrap_or(matching[0]);
            return coerce_value(chosen, value);
        }
        if value.is_array() {
            return coerce_value(matching[0], value);
        }
        return value.clone();
    }
    for branch in branches {
        let coerced = coerce_value(branch, value);
        if coerced != *value && branch_matches_root_type(branch, &coerced) {
            return coerced;
        }
    }
    value.clone()
}

fn coerce_object(schema: &Map<String, Value>, value: &Value) -> Value {
    let Some(map) = value.as_object() else {
        return value.clone();
    };
    let required: HashSet<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let properties = schema.get("properties").and_then(Value::as_object);
    let additional_schema = schema
        .get("additionalProperties")
        .filter(|value| value.is_object());

    let mut out = Map::with_capacity(map.len());
    for (key, val) in map {
        if let Some(prop_schema) = properties.and_then(|props| props.get(key)) {
            if val.is_null() && !required.contains(key.as_str()) && !schema_allows_null(prop_schema)
            {
                continue;
            }
            out.insert(key.clone(), coerce_value(prop_schema, val));
        } else if let Some(add_schema) = additional_schema {
            out.insert(key.clone(), coerce_value(add_schema, val));
        } else {
            out.insert(key.clone(), val.clone());
        }
    }
    Value::Object(out)
}

fn parse_integer_string(text: &str) -> Option<Number> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    trimmed.parse::<i64>().ok().map(Number::from)
}

fn parse_number_string(text: &str) -> Option<Number> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(integer) = trimmed.parse::<i64>() {
        return Some(Number::from(integer));
    }
    let float = trimmed.parse::<f64>().ok()?;
    if !float.is_finite() {
        return None;
    }
    Number::from_f64(float)
}

fn parse_bool_string(text: &str) -> Option<bool> {
    match text.trim() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn coerces_numeric_boolean_array_and_optional_null_fields() {
        let schema = json!({
            "type": "object",
            "properties": {
                "path": {"type": "string"},
                "offset": {"type": "number"},
                "limit": {"type": "integer"},
                "ignoreCase": {"type": "boolean"},
                "paths": {"type": "array", "items": {"type": "string"}},
                "counts": {"type": "array", "items": {"type": "integer"}}
            },
            "required": ["path"]
        });

        let input = json!({
            "path": "src/lib.rs",
            "offset": "12.5",
            "limit": "50",
            "ignoreCase": "true",
            "paths": "src/main.rs",
            "counts": "7"
        });
        let coerced = coerce_tool_arguments(&schema, &input);
        assert_eq!(
            coerced,
            json!({
                "path": "src/lib.rs",
                "offset": 12.5,
                "limit": 50,
                "ignoreCase": true,
                "paths": ["src/main.rs"],
                "counts": [7]
            })
        );
        // Coercion must be idempotent.
        assert_eq!(coerce_tool_arguments(&schema, &coerced), coerced);

        // Optional null properties are stripped unless the schema allows null.
        let with_nulls = json!({
            "path": "src/lib.rs",
            "offset": null,
            "limit": null
        });
        assert_eq!(
            coerce_tool_arguments(&schema, &with_nulls),
            json!({"path": "src/lib.rs"})
        );
    }

    #[test]
    fn preserves_nullable_and_union_schemas_without_over_wrapping() {
        let bash_schema = json!({
            "type": "object",
            "properties": {
                "command": {"type": "string"},
                "desktopSessionId": {"anyOf": [{"type": "string", "minLength": 1}, {"type": "null"}]},
                "timeout": {"type": "number"},
                "tty": {"type": "boolean"}
            },
            "required": ["command"]
        });
        let coerced = coerce_tool_arguments(
            &bash_schema,
            &json!({
                "command": "echo hi",
                "desktopSessionId": null,
                "timeout": "15",
                "tty": "false"
            }),
        );
        assert_eq!(
            coerced,
            json!({
                "command": "echo hi",
                "desktopSessionId": null,
                "timeout": 15,
                "tty": false
            })
        );

        let edit_schema = json!({
            "type": "object",
            "properties": {
                "path": {"type": "string"},
                "edits": {
                    "anyOf": [
                        {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "oldText": {"type": "string"},
                                    "newText": {"type": "string"}
                                },
                                "required": ["oldText", "newText"]
                            }
                        },
                        {
                            "type": "object",
                            "properties": {
                                "oldText": {"type": "string"},
                                "newText": {"type": "string"}
                            },
                            "required": ["oldText", "newText"]
                        },
                        {"type": "string"}
                    ]
                }
            },
            "required": ["path"]
        });

        let single_object = json!({
            "path": "src/lib.rs",
            "edits": {"oldText": "a", "newText": "b"}
        });
        assert_eq!(
            coerce_tool_arguments(&edit_schema, &single_object),
            single_object,
            "an object matching an anyOf branch must not be wrapped into an array"
        );

        let json_string = json!({
            "path": "src/lib.rs",
            "edits": "[{\"oldText\":\"a\",\"newText\":\"b\"}]"
        });
        assert_eq!(
            coerce_tool_arguments(&edit_schema, &json_string),
            json_string,
            "a string matching an anyOf branch must not be wrapped into an array"
        );
    }

    #[test]
    fn ignores_invalid_number_and_boolean_strings() {
        let schema = json!({
            "type": "object",
            "properties": {
                "n": {"type": "number"},
                "i": {"type": "integer"},
                "b": {"type": "boolean"}
            }
        });
        let input = json!({
            "n": "NaN",
            "i": "3.5",
            "b": "yes"
        });
        assert_eq!(coerce_tool_arguments(&schema, &input), input);
    }
}
