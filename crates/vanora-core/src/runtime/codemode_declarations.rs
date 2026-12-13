//! TypeScript declarations for the tools a CodeMode script can call.
//!
//! `ALL_TOOLS`, `searchTools()`, `describeTool()`, and the model-facing CodeMode
//! description show a tool's description followed by the declaration scripts
//! call. This mirrors Pi's `renderToolSample()` and `schemaToType()`.

use std::collections::HashSet;

use serde_json::{Map, Value};

/// Largest rendered input type, in characters, before it becomes `unknown`.
const DEFAULT_INPUT_SCHEMA_MAX_CHARS: usize = 16_000;
/// Local `$ref` expansions per rendered schema, so shared definitions cannot blow up the output.
const MAX_REF_EXPANSIONS: usize = 32;
/// JSON Schema keywords with a number or string value shown as `@keyword value` property tags.
const TAG_KEYWORDS: &[&str] = &[
    "minimum",
    "exclusiveMinimum",
    "maximum",
    "exclusiveMaximum",
    "multipleOf",
    "minLength",
    "maxLength",
    "pattern",
    "format",
    "minItems",
    "maxItems",
];
/// Tag keywords whose values all hold at once, so only the largest (lower) or smallest (upper) matters.
const LOWER_BOUNDS: &[&str] = &["minimum", "exclusiveMinimum", "minLength", "minItems"];
const UPPER_BOUNDS: &[&str] = &["maximum", "exclusiveMaximum", "maxLength", "maxItems"];
/// Longest property tag; longer ones (large defaults, long patterns) are left out.
const MAX_TAG_CHARS: usize = 80;

/// The identifier a script uses for a tool: characters that are not valid in a
/// JavaScript identifier become `_`.
pub(crate) fn to_codemode_identifier(name: &str) -> String {
    let mut identifier = String::new();
    for character in name.chars() {
        let valid = if identifier.is_empty() {
            character.is_ascii_alphabetic() || character == '_' || character == '$'
        } else {
            character.is_ascii_alphanumeric() || character == '_' || character == '$'
        };
        identifier.push(if valid { character } else { '_' });
    }
    if identifier.is_empty() {
        "_".to_owned()
    } else {
        identifier
    }
}

/// A tool's sample: the description followed by the tool's declaration. Used
/// for tool listings and `ALL_TOOLS` entries.
pub(crate) fn render_tool_sample(
    name: &str,
    description: &str,
    input_schema: &Value,
    output_schema: &Value,
) -> String {
    let declaration = format!(
        "declare const tools: {{ {} }};",
        render_tool_signature(name, input_schema, output_schema)
    );
    format!(
        "{}\n\ncodemode tool declaration:\n```ts\n{}\n```",
        description.trim(),
        declaration
    )
}

/// One tool as a member of the `tools` object: `name(args: T): Promise<R>;`
/// with the name as the identifier scripts use.
pub(crate) fn render_tool_signature(
    name: &str,
    input_schema: &Value,
    output_schema: &Value,
) -> String {
    let input = schema_to_type(input_schema, DEFAULT_INPUT_SCHEMA_MAX_CHARS);
    format!(
        "{}(args: {}): Promise<{}>;",
        to_codemode_identifier(name),
        input,
        render_tool_output_type(output_schema)
    )
}

/// The type a tool call resolves to: the output schema's type, and `unknown`
/// without a schema.
pub(crate) fn render_tool_output_type(schema: &Value) -> String {
    schema_to_type(schema, DEFAULT_INPUT_SCHEMA_MAX_CHARS)
}

/// `### \`id\` (\`raw name\`)` followed by the tool's description and declaration.
pub(crate) fn render_tool_section(
    name: &str,
    description: &str,
    input_schema: &Value,
    output_schema: &Value,
) -> String {
    let id = to_codemode_identifier(name);
    let heading = if id == name {
        format!("### `{id}`")
    } else {
        format!("### `{id}` (`{name}`)")
    };
    format!(
        "{heading}\n{}",
        render_tool_sample(name, description, input_schema, output_schema).trim()
    )
}

/// What a script call resolves to, in one line: `a string`, the field names of
/// an object, the field names of each object in a union, the rendered type when
/// it fits on one line, or a pointer to `describeTool()` for anything longer.
pub(crate) fn describe_output(name: &str, schema: &Value) -> String {
    let rendered = schema_to_type(schema, DEFAULT_INPUT_SCHEMA_MAX_CHARS);
    if rendered == "string" {
        return "a string".to_owned();
    }
    let fields =
        describe_fields(schema, schema, 1).or_else(|| describe_union_fields(schema, schema));
    if let Some(fields) = fields {
        return format!("`{fields}`");
    }
    if !rendered.contains('\n') {
        return format!("`{rendered}`");
    }
    format!(
        "a value; `await describeTool({})` shows its type",
        serde_json::to_string(name).unwrap_or_else(|_| "\"\"".to_owned())
    )
}

/// Convert a JSON Schema to a TypeScript type expression.
pub(crate) fn schema_to_type(schema: &Value, max_chars: usize) -> String {
    let tagged = {
        let mut context = SchemaContext {
            root: schema,
            resolving: HashSet::new(),
            expansions: 0,
            tags: true,
        };
        to_type(schema, &mut context)
    };
    if tagged.chars().count() <= max_chars {
        return tagged;
    }
    let untagged = {
        let mut context = SchemaContext {
            root: schema,
            resolving: HashSet::new(),
            expansions: 0,
            tags: false,
        };
        to_type(schema, &mut context)
    };
    if untagged.chars().count() <= max_chars {
        untagged
    } else {
        "unknown".to_owned()
    }
}

struct SchemaContext<'a> {
    root: &'a Value,
    /// References being expanded on the current path, to stop at recursive types.
    resolving: HashSet<String>,
    expansions: usize,
    /// Whether property comments include constraint tags.
    tags: bool,
}

fn to_type(schema: &Value, context: &mut SchemaContext<'_>) -> String {
    let Value::Object(object) = schema else {
        return match schema {
            Value::Bool(true) => "unknown".to_owned(),
            Value::Bool(false) => "never".to_owned(),
            _ => "unknown".to_owned(),
        };
    };

    if let Some(reference) = object.get("$ref").and_then(Value::as_str) {
        if context.resolving.contains(reference) || context.expansions >= MAX_REF_EXPANSIONS {
            return "unknown".to_owned();
        }
        let Some(target) = resolve_schema_ref(reference, context.root) else {
            return "unknown".to_owned();
        };
        context.expansions += 1;
        context.resolving.insert(reference.to_owned());
        let rendered = to_type(target, context);
        context.resolving.remove(reference);
        return rendered;
    }

    if let Some(value) = object.get("const") {
        return serde_json::to_string(value).unwrap_or_else(|_| "unknown".to_owned());
    }
    if let Some(values) = object.get("enum").and_then(Value::as_array) {
        return union(
            values
                .iter()
                .map(|value| serde_json::to_string(value).unwrap_or_else(|_| "unknown".to_owned()))
                .collect(),
        );
    }

    if let Some(variants) = object
        .get("anyOf")
        .and_then(Value::as_array)
        .or_else(|| object.get("oneOf").and_then(Value::as_array))
    {
        return union(
            variants
                .iter()
                .map(|variant| to_type(variant, context))
                .collect(),
        );
    }
    if let Some(parts) = object.get("allOf").and_then(Value::as_array) {
        let parts = parts
            .iter()
            .map(|part| to_type(part, context))
            .filter(|part| part != "unknown")
            .collect::<Vec<_>>();
        if parts.is_empty() {
            return "unknown".to_owned();
        }
        return parts
            .into_iter()
            .map(|part| {
                if part.contains(" | ") {
                    format!("({part})")
                } else {
                    part
                }
            })
            .collect::<Vec<_>>()
            .join(" & ");
    }

    if let Some(types) = object.get("type").and_then(Value::as_array) {
        return union(
            types
                .iter()
                .map(|entry| {
                    let mut variant = object.clone();
                    variant.insert("type".to_owned(), entry.clone());
                    to_type(&Value::Object(variant), context)
                })
                .collect(),
        );
    }

    match object.get("type").and_then(Value::as_str) {
        Some("string") => "string".to_owned(),
        Some("number" | "integer") => "number".to_owned(),
        Some("boolean") => "boolean".to_owned(),
        Some("null") => "null".to_owned(),
        Some("array") => array_type(object, context),
        Some("object") => object_type(object, context),
        Some(_) => "unknown".to_owned(),
        None => {
            if object.contains_key("properties")
                || object.contains_key("additionalProperties")
                || object.contains_key("required")
            {
                object_type(object, context)
            } else if object.contains_key("items") || object.contains_key("prefixItems") {
                array_type(object, context)
            } else {
                "unknown".to_owned()
            }
        }
    }
}

fn array_type(schema: &Map<String, Value>, context: &mut SchemaContext<'_>) -> String {
    if let Some(items) = schema.get("items")
        && !items.is_array()
    {
        return format!("Array<{}>", to_type(items, context));
    }
    let tuple = schema
        .get("prefixItems")
        .and_then(Value::as_array)
        .or_else(|| schema.get("items").and_then(Value::as_array));
    if let Some(tuple) = tuple
        && !tuple.is_empty()
    {
        return format!(
            "[{}]",
            tuple
                .iter()
                .map(|item| to_type(item, context))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    "unknown[]".to_owned()
}

fn object_type(schema: &Map<String, Value>, context: &mut SchemaContext<'_>) -> String {
    let properties = schema.get("properties").and_then(Value::as_object);
    let required = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|required| {
            required
                .iter()
                .filter_map(Value::as_str)
                .collect::<HashSet<_>>()
        })
        .unwrap_or_default();
    let mut names = properties
        .map(|properties| properties.keys().cloned().collect::<Vec<_>>())
        .unwrap_or_default();
    names.sort();

    let mut members = Vec::with_capacity(names.len() + 1);
    for name in &names {
        let property = properties
            .and_then(|properties| properties.get(name))
            .cloned()
            .unwrap_or(Value::Null);
        let optional = if required.contains(name.as_str()) {
            ""
        } else {
            "?"
        };
        members.push(format!(
            "{}{optional}: {};",
            property_key(name),
            to_type(&property, context)
        ));
    }
    match schema.get("additionalProperties") {
        Some(Value::Bool(false)) => {}
        Some(Value::Bool(true)) => members.push("[key: string]: unknown;".to_owned()),
        Some(additional) => {
            members.push(format!("[key: string]: {};", to_type(additional, context)))
        }
        None if names.is_empty() => members.push("[key: string]: unknown;".to_owned()),
        None => {}
    }
    if members.is_empty() {
        return "{}".to_owned();
    }

    let comments = names
        .iter()
        .map(|name| {
            let property = properties.and_then(|properties| properties.get(name));
            let mut lines = property
                .and_then(|property| property.get("description"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .split(['\r', '\n', '\u{2028}', '\u{2029}'])
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_owned)
                .collect::<Vec<_>>();
            if context.tags
                && let Some(tags) = property.and_then(constraint_tags)
                && !tags.is_empty()
            {
                lines.push(tags);
            }
            lines
        })
        .collect::<Vec<_>>();
    if comments.iter().all(Vec::is_empty) {
        return format!("{{ {} }}", members.join(" "));
    }

    let mut lines = vec!["{".to_owned()];
    for (index, comment) in comments.iter().enumerate() {
        for line in comment {
            lines.push(format!("  // {line}"));
        }
        lines.push(format!("  {}", members[index].replace('\n', "\n  ")));
    }
    for member in members.iter().skip(names.len()) {
        lines.push(format!("  {member}"));
    }
    lines.push("}".to_owned());
    lines.join("\n")
}

/// Constraints of a property that its TypeScript type cannot express, as
/// JSDoc-style tags: `@integer @minimum 1 @maximum 100 @default 20`.
fn constraint_tags(schema: &Value) -> Option<String> {
    let property = schema.as_object()?;
    let variants = property
        .get("anyOf")
        .and_then(Value::as_array)
        .or_else(|| property.get("oneOf").and_then(Value::as_array));
    let non_null = variants
        .map(|variants| {
            variants
                .iter()
                .filter(|variant| variant.get("type").and_then(Value::as_str) != Some("null"))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let branch = if non_null.len() == 1 {
        non_null[0].as_object()
    } else {
        None
    };
    let branches = branch
        .map(|branch| vec![property, branch])
        .unwrap_or_else(|| vec![property]);

    let schemas = branches
        .into_iter()
        .map(|schema| {
            let mut schema = schema.clone();
            if schema.get("exclusiveMinimum") == Some(&Value::Bool(true)) {
                let minimum = schema.get("minimum").cloned().unwrap_or(Value::Null);
                schema.insert("minimum".to_owned(), Value::Null);
                schema.insert("exclusiveMinimum".to_owned(), minimum);
            }
            if schema.get("exclusiveMaximum") == Some(&Value::Bool(true)) {
                let maximum = schema.get("maximum").cloned().unwrap_or(Value::Null);
                schema.insert("maximum".to_owned(), Value::Null);
                schema.insert("exclusiveMaximum".to_owned(), maximum);
            }
            schema
        })
        .collect::<Vec<_>>();

    let is_integer = |schema: &Map<String, Value>| match schema.get("type") {
        Some(Value::String(value)) => value == "integer",
        Some(Value::Array(values)) => values.iter().any(|value| value == "integer"),
        _ => false,
    };
    let mut tags = Vec::new();
    if schemas.iter().any(is_integer) {
        tags.push("@integer".to_owned());
    }
    for keyword in TAG_KEYWORDS {
        let values = schemas
            .iter()
            .map(|schema| schema.get(*keyword))
            .collect::<Vec<_>>();
        if LOWER_BOUNDS.contains(keyword) || UPPER_BOUNDS.contains(keyword) {
            let numbers = values
                .into_iter()
                .flatten()
                .filter_map(Value::as_f64)
                .collect::<Vec<_>>();
            if numbers.is_empty() {
                continue;
            }
            let selected = if LOWER_BOUNDS.contains(keyword) {
                numbers.into_iter().fold(f64::NEG_INFINITY, f64::max)
            } else {
                numbers.into_iter().fold(f64::INFINITY, f64::min)
            };
            tags.push(format!("@{keyword} {}", format_number(selected)));
            continue;
        }
        let mut seen = HashSet::new();
        for value in values.into_iter().flatten() {
            let rendered = match value {
                Value::Number(number) => format_number(number.as_f64().unwrap_or_default()),
                Value::String(value) => value.clone(),
                _ => continue,
            };
            if seen.insert(rendered.clone()) {
                tags.push(format!("@{keyword} {rendered}"));
            }
        }
    }
    if schemas
        .iter()
        .any(|schema| schema.get("uniqueItems") == Some(&Value::Bool(true)))
    {
        tags.push("@uniqueItems".to_owned());
    }
    if let Some(default) = property.get("default")
        && !default.is_null()
        && let Ok(rendered) = serde_json::to_string(default)
    {
        tags.push(format!("@default {rendered}"));
    }
    if property.get("deprecated") == Some(&Value::Bool(true)) {
        tags.push("@deprecated".to_owned());
    }
    Some(
        tags.into_iter()
            .filter(|tag| tag.chars().count() <= MAX_TAG_CHARS)
            .map(|tag| {
                tag.chars()
                    .flat_map(|character| match character {
                        '\r' => "\\u000d".chars().collect::<Vec<_>>(),
                        '\n' => "\\u000a".chars().collect(),
                        '\u{2028}' => "\\u2028".chars().collect(),
                        '\u{2029}' => "\\u2029".chars().collect(),
                        other => vec![other],
                    })
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join(" "),
    )
}

/// The field names of an object schema, `{ output, exit_code, full_output_path? }`,
/// with the fields of object-typed fields `depth` levels deep.
fn describe_fields(schema: &Value, root: &Value, depth: usize) -> Option<String> {
    let resolved = follow_ref(schema, root)?;
    let object = resolved.as_object()?;
    if object.get("type").and_then(Value::as_str) != Some("object") {
        return None;
    }
    let properties = object.get("properties")?.as_object()?;
    let required = object
        .get("required")
        .and_then(Value::as_array)
        .map(|required| {
            required
                .iter()
                .filter_map(Value::as_str)
                .collect::<HashSet<_>>()
        })
        .unwrap_or_default();
    let fields = properties
        .iter()
        .map(|(name, field)| {
            let const_value = follow_ref(field, root).and_then(|field| field.get("const"));
            let nested = if let Some(value) = const_value {
                serde_json::to_string(value).ok()
            } else if depth > 0 {
                describe_fields(field, root, depth - 1)
            } else {
                None
            };
            let optional = if required.contains(name.as_str()) {
                ""
            } else {
                "?"
            };
            format!(
                "{name}{optional}{}",
                nested.map_or_else(String::new, |nested| format!(": {nested}"))
            )
        })
        .collect::<Vec<_>>();
    Some(format!("{{ {} }}", fields.join(", ")))
}

/// The field names of each variant of an `anyOf`/`oneOf` whose variants are all
/// objects, joined by `|`.
fn describe_union_fields(schema: &Value, root: &Value) -> Option<String> {
    let resolved = follow_ref(schema, root)?;
    let object = resolved.as_object()?;
    let variants = object
        .get("anyOf")
        .and_then(Value::as_array)
        .or_else(|| object.get("oneOf").and_then(Value::as_array))?;
    if variants.is_empty() {
        return None;
    }
    let described = variants
        .iter()
        .map(|variant| describe_fields(variant, root, 0))
        .collect::<Option<Vec<_>>>()?;
    Some(described.join(" | "))
}

/// The subschema the local `$ref` chain of `schema` names in `root`.
fn follow_ref<'a>(schema: &'a Value, root: &'a Value) -> Option<&'a Value> {
    let mut seen = HashSet::new();
    let mut current = schema;
    loop {
        let pointer = current as *const Value as usize;
        if !seen.insert(pointer) {
            break;
        }
        let Some(reference) = current.get("$ref").and_then(Value::as_str) else {
            break;
        };
        let Some(target) = resolve_schema_ref(reference, root) else {
            break;
        };
        current = target;
    }
    Some(current)
}

/// The subschema a local `$ref` (`#`, `#/$defs/Item`) names in `root`.
pub(crate) fn resolve_schema_ref<'a>(reference: &str, root: &'a Value) -> Option<&'a Value> {
    if reference != "#" && !reference.starts_with("#/") {
        return None;
    }
    if reference == "#" {
        return matches!(root, Value::Bool(_) | Value::Object(_)).then_some(root);
    }
    let mut current = root;
    for segment in reference[2..]
        .split('/')
        .filter(|segment| !segment.is_empty())
    {
        let decoded = percent_decode(segment)?;
        let key = decoded.replace("~1", "/").replace("~0", "~");
        current = current.as_object()?.get(&key)?;
    }
    match current {
        Value::Bool(_) | Value::Object(_) => Some(current),
        _ => None,
    }
}

fn percent_decode(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let high = *bytes.get(index + 1)?;
            let low = *bytes.get(index + 2)?;
            decoded.push((hex_value(high)? << 4) | hex_value(low)?);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).ok()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn union(types: Vec<String>) -> String {
    let mut unique = Vec::new();
    for value in types {
        if !unique.contains(&value) {
            unique.push(value);
        }
    }
    if unique.iter().any(|value| value == "unknown") {
        return "unknown".to_owned();
    }
    if unique.is_empty() {
        return "never".to_owned();
    }
    unique.join(" | ")
}

fn property_key(name: &str) -> String {
    if is_identifier(name) {
        name.to_owned()
    } else {
        serde_json::to_string(name).unwrap_or_else(|_| "\"\"".to_owned())
    }
}

fn is_identifier(value: &str) -> bool {
    let mut characters = value.chars();
    let Some(first) = characters.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_' || first == '$') {
        return false;
    }
    characters
        .all(|character| character.is_ascii_alphanumeric() || character == '_' || character == '$')
}

fn format_number(value: f64) -> String {
    if value.is_finite() && value.fract() == 0.0 && value.abs() <= 9_007_199_254_740_991.0 {
        format!("{}", value as i64)
    } else {
        value.to_string()
    }
}
