//! Validate self-contained JSON Schema contracts for tools and subagent output.

use std::{
    collections::{HashSet, VecDeque},
    sync::{Arc, Mutex},
};

use anyhow::{Result, bail};
use jsonschema::{ValidationError, Validator, error::ValidationErrorKind};
use serde_json::Value;

// A session calls the same contracts repeatedly. Bound the cache because MCP
// servers and structured subagent output can introduce arbitrary new schemas.
const MAX_VALIDATORS: usize = 128;
static VALIDATORS: Mutex<VecDeque<(Value, Arc<Validator>)>> = Mutex::new(VecDeque::new());

fn validator(schema: &Value) -> Result<Arc<Validator>> {
    {
        let mut cache = VALIDATORS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(index) = cache.iter().position(|(key, _)| key == schema) {
            let entry = cache.remove(index).expect("located cached validator");
            let validator = Arc::clone(&entry.1);
            cache.push_back(entry);
            return Ok(validator);
        }
    }
    // External resource retrieval is disabled. A tool declaration is untrusted
    // data and must never cause a local file read or a network request.
    let compiled = Arc::new(jsonschema::validator_for(schema).map_err(|error| {
        if matches!(error.kind(), ValidationErrorKind::Referencing(_)) {
            anyhow::anyhow!("the declared schema contains an unresolved reference; provide a self-contained schema")
        } else {
            anyhow::anyhow!("the declared JSON Schema is invalid ({})", error.kind().keyword())
        }
    })?);
    let mut cache = VALIDATORS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some((_, existing)) = cache.iter().find(|(key, _)| key == schema) {
        return Ok(Arc::clone(existing));
    }
    if cache.len() >= MAX_VALIDATORS {
        cache.pop_front();
    }
    cache.push_back((schema.clone(), Arc::clone(&compiled)));
    Ok(compiled)
}

/// Paths only include schema keys and array indices. Diagnostics must never echo
/// input values or arbitrary keys from maps, even for an invalid MCP request.
/// Tool-specific parsers still enforce domain rules that JSON Schema cannot express.
pub(crate) fn validate(value: &Value, schema: &Value, path: &str) -> Result<()> {
    let validator =
        validator(schema).map_err(|error| anyhow::anyhow!("Cannot validate {path}: {error}"))?;
    if let Err(error) = validator.validate(value) {
        let mut names = HashSet::new();
        declared_names(schema, &mut names);
        let mut limit = 12;
        let message = diagnostic(&error, schema, value, path, &names, &mut limit);
        bail!("{}", message.chars().take(2400).collect::<String>());
    }
    Ok(())
}

fn declared_names<'a>(schema: &'a Value, names: &mut HashSet<&'a str>) {
    match schema {
        Value::Object(object) => {
            if let Some(properties) = object.get("properties").and_then(Value::as_object) {
                names.extend(properties.keys().map(String::as_str));
            }
            for (key, child) in object {
                if !matches!(key.as_str(), "const" | "enum" | "default" | "examples") {
                    declared_names(child, names);
                }
            }
        }
        Value::Array(children) => {
            for child in children {
                declared_names(child, names);
            }
        }
        _ => {}
    }
}

fn append_property(path: &mut String, property: &str) {
    if !property.is_empty()
        && property
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        path.push('.');
        path.push_str(property);
    } else {
        path.push('[');
        path.push_str(&serde_json::to_string(property).expect("serialize property name"));
        path.push(']');
    }
}

fn diagnostic(
    error: &ValidationError<'_>,
    schema: &Value,
    value: &Value,
    root_path: &str,
    names: &HashSet<&str>,
    remaining: &mut usize,
) -> String {
    let mut path = root_path.to_owned();
    let mut current = value;
    // JSON Pointer tokens that contain only digits can also name object
    // properties. Inspect the instance to distinguish them from array indices.
    for token in error.instance_path().as_str().split('/').skip(1) {
        let key = token.replace("~1", "/").replace("~0", "~");
        if current.is_array()
            && let Ok(index) = key.parse::<usize>()
        {
            path.push_str(&format!("[{index}]"));
            current = current.get(index).unwrap_or(&Value::Null);
        } else {
            if names.contains(key.as_str()) {
                append_property(&mut path, &key);
            } else {
                path.push_str("[property]");
            }
            current = current.get(&key).unwrap_or(&Value::Null);
        }
    }
    *remaining = remaining.saturating_sub(1);
    match error.kind() {
        ValidationErrorKind::Required { property } => {
            if let Some(property) = property.as_str() {
                append_property(&mut path, property);
            }
            format!("missing {path}")
        }
        ValidationErrorKind::AdditionalProperties { .. }
        | ValidationErrorKind::UnevaluatedProperties { .. } => {
            let allowed = error
                .schema_path()
                .as_str()
                .rsplit_once('/')
                .and_then(|(pointer, _)| schema.pointer(pointer))
                .and_then(|parent| parent.get("properties"))
                .and_then(Value::as_object)
                .map(|properties| {
                    properties
                        .keys()
                        .map(String::as_str)
                        .collect::<Vec<_>>()
                        .join(", ")
                });
            match allowed {
                Some(allowed) if !allowed.is_empty() => {
                    format!("{path} contains undeclared fields; allowed fields: {allowed}")
                }
                _ => format!("{path} contains undeclared fields"),
            }
        }
        ValidationErrorKind::OneOfNotValid { context } | ValidationErrorKind::AnyOf { context } => {
            let mut message = format!("{path} does not match any declared argument form");
            for (index, errors) in context.iter().enumerate() {
                if *remaining == 0 {
                    break;
                }
                if let Some(error) = errors.first() {
                    message.push_str(&format!(
                        "; form {}: {}",
                        index + 1,
                        diagnostic(error, schema, value, root_path, names, remaining)
                    ));
                }
            }
            message
        }
        ValidationErrorKind::OneOfMultipleValid { .. } => format!(
            "{path} matches more than one mutually exclusive argument form; choose exactly one"
        ),
        ValidationErrorKind::PropertyNames { .. } => {
            format!("{path} contains a property name not allowed by the schema")
        }
        // These diagnostics can contain input-derived data even in the library's
        // masked display. Keep the failing constraint and safe path only.
        ValidationErrorKind::Custom { .. }
        | ValidationErrorKind::RegexEngineFailure { .. }
        | ValidationErrorKind::BacktrackLimitExceeded { .. }
        | ValidationErrorKind::Referencing(_)
        | ValidationErrorKind::FromUtf8 { .. } => format!(
            "{path} could not satisfy the {} constraint",
            error.kind().keyword()
        ),
        _ => error.masked_with(path).to_string(),
    }
}
