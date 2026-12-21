//! Function parameters for Chat Completions endpoints that reject top-level combinators.
//!
//! OpenAI's Chat Completions API refuses a function whose parameters have `oneOf`,
//! `anyOf`, `allOf` or `not` at the top level, even when the tool is not strict
//! ("Invalid schema for function 'edit': schema must have type 'object' and not have
//! 'oneOf'/'anyOf'/'allOf'/'enum'/'const'/'not' at the top level"). Several built-in
//! tools, and many MCP tools, describe alternative argument sets that way, and one such
//! tool fails every request that offers it. The Responses API accepts these schemas, so
//! only Chat Completions requests are rewritten.
//!
//! [`without_top_level_combinators`] merges the alternatives into one object schema
//! and says in each affected property's description which alternative needs it.
//! Each tool still validates its own arguments, so the looser schema changes what the
//! model is told, not what Vanora accepts.

use std::net::IpAddr;

use serde_json::{Map, Value, json};

const TOP_LEVEL_COMBINATORS: [&str; 6] = ["oneOf", "anyOf", "allOf", "enum", "const", "not"];

/// Whether a Chat Completions endpoint accepts top-level combinators in function
/// parameters. Local servers (llama.cpp, vLLM, LM Studio, Ollama) hand the schema to
/// their own template or grammar and accept them. OpenAI does not, and a remote gateway
/// cannot be told apart from one that forwards to it.
pub(super) fn accepts_top_level_combinators(provider: &str, base_url: &str) -> bool {
    if provider == super::llama_cpp::ID {
        return true;
    }
    let Ok(url) = reqwest::Url::parse(base_url) else {
        return false;
    };
    let ip = match url.host() {
        Some(url::Host::Domain(host)) => {
            let host = host.to_ascii_lowercase();
            return host == "localhost" || host.ends_with(".localhost") || host.ends_with(".local");
        }
        Some(url::Host::Ipv4(ip)) => IpAddr::V4(ip),
        Some(url::Host::Ipv6(ip)) => IpAddr::V6(ip),
        None => return false,
    };
    ip.is_loopback() || crate::protocol::lan::is_lan_ip(ip)
}

/// Rewrite function parameters without top-level combinators.
///
/// Properties that only the alternatives define join the top-level properties, and a
/// property every alternative requires stays required. A property that an alternative
/// narrows keeps its top-level schema. `not`, `enum` and `const` at the top level have
/// no counterpart in a single object schema and are left to the tool's validation.
pub(super) fn without_top_level_combinators(schema: Value) -> Value {
    let Value::Object(mut root) = schema else {
        return schema;
    };
    if !TOP_LEVEL_COMBINATORS
        .iter()
        .any(|key| root.contains_key(*key))
    {
        return Value::Object(root);
    }
    for key in ["not", "enum", "const"] {
        root.remove(key);
    }
    let mut properties = match root.remove("properties") {
        Some(Value::Object(properties)) => properties,
        _ => Map::new(),
    };
    let mut required = string_list(root.get("required"));

    let mut groups = Vec::new();
    for (key, exclusive) in [("oneOf", true), ("anyOf", false)] {
        if let Some(Value::Array(variants)) = root.remove(key) {
            groups.push(Group::new(variants, exclusive));
        }
    }
    // Every member of allOf applies, so its properties and requirements join the
    // root. Alternatives nested in a member become groups of their own.
    if let Some(Value::Array(members)) = root.remove("allOf") {
        for member in members {
            let Value::Object(mut member) = member else {
                continue;
            };
            if let Some(Value::Object(added)) = member.remove("properties") {
                for (name, property) in added {
                    properties.entry(name).or_insert(property);
                }
            }
            required.extend(string_list(member.get("required")));
            for (key, exclusive) in [("oneOf", true), ("anyOf", false)] {
                if let Some(Value::Array(variants)) = member.remove(key) {
                    groups.push(Group::new(variants, exclusive));
                }
            }
        }
    }

    for group in &groups {
        group.merge_properties(&mut properties);
        required.extend(group.required_by_every_variant());
        if !root.contains_key("additionalProperties") && group.closes_every_variant() {
            root.insert("additionalProperties".to_owned(), Value::Bool(false));
        }
    }
    for group in &groups {
        group.describe(&mut properties);
    }

    let mut unique = Vec::new();
    for name in required {
        if !unique.contains(&name) {
            unique.push(name);
        }
    }
    if !properties.is_empty() {
        root.insert("properties".to_owned(), Value::Object(properties));
    }
    if !unique.is_empty() {
        root.insert("required".to_owned(), json!(unique));
    }
    Value::Object(root)
}

/// The alternatives of one `oneOf` or `anyOf`.
struct Group {
    variants: Vec<Variant>,
    exclusive: bool,
}

struct Variant {
    schema: Map<String, Value>,
    required: Vec<String>,
    excluded: Vec<String>,
}

impl Variant {
    fn allows(&self, name: &str) -> bool {
        if self.excluded.iter().any(|excluded| excluded == name) {
            return false;
        }
        // A closed alternative accepts only the properties it lists.
        self.schema.get("additionalProperties") != Some(&Value::Bool(false))
            || self
                .schema
                .get("properties")
                .and_then(Value::as_object)
                .is_some_and(|properties| properties.contains_key(name))
    }

    /// The values an alternative gives `name` with `const` or `enum`.
    fn values(&self, name: &str) -> Option<Vec<Value>> {
        let property = self.schema.get("properties")?.get(name)?;
        if let Some(value) = property.get("const") {
            return Some(vec![value.clone()]);
        }
        property.get("enum")?.as_array().cloned()
    }

    /// The required properties that name this alternative, as in "oldText and newText".
    fn label(&self) -> Option<String> {
        (!self.required.is_empty()).then(|| self.required.join(" and "))
    }
}

impl Group {
    fn new(variants: Vec<Value>, exclusive: bool) -> Self {
        let variants = variants
            .into_iter()
            .map(|variant| {
                let schema = match variant {
                    Value::Object(schema) => schema,
                    _ => Map::new(),
                };
                Variant {
                    required: string_list(schema.get("required")),
                    excluded: excluded_properties(schema.get("not")),
                    schema,
                }
            })
            .collect();
        Self {
            variants,
            exclusive,
        }
    }

    fn merge_properties(&self, properties: &mut Map<String, Value>) {
        let mut candidates: Vec<(String, Vec<Value>)> = Vec::new();
        for variant in &self.variants {
            let Some(variant_properties) =
                variant.schema.get("properties").and_then(Value::as_object)
            else {
                continue;
            };
            for (name, property) in variant_properties {
                if properties.contains_key(name) {
                    continue;
                }
                match candidates
                    .iter_mut()
                    .find(|(candidate, _)| candidate == name)
                {
                    Some((_, schemas)) => schemas.push(property.clone()),
                    None => candidates.push((name.clone(), vec![property.clone()])),
                }
            }
        }
        for (name, schemas) in candidates {
            properties.insert(name, merge_property_schemas(schemas));
        }
    }

    fn required_by_every_variant(&self) -> Vec<String> {
        let Some((first, rest)) = self.variants.split_first() else {
            return Vec::new();
        };
        first
            .required
            .iter()
            .filter(|name| rest.iter().all(|variant| variant.required.contains(name)))
            .cloned()
            .collect()
    }

    fn closes_every_variant(&self) -> bool {
        !self.variants.is_empty()
            && self.variants.iter().all(|variant| {
                variant.schema.get("additionalProperties") == Some(&Value::Bool(false))
                    && variant
                        .schema
                        .get("properties")
                        .is_some_and(Value::is_object)
            })
    }

    /// The property whose `const` or `enum` tells every alternative apart, such as `action`.
    fn discriminator(&self) -> Option<&str> {
        let first = self.variants.first()?;
        let names = first.schema.get("properties")?.as_object()?.keys();
        names.map(String::as_str).find(|name| {
            self.variants
                .iter()
                .all(|variant| variant.values(name).is_some())
        })
    }

    /// Append to each property's description which alternatives require or allow it.
    fn describe(&self, properties: &mut Map<String, Value>) {
        let discriminator = self.discriminator();
        let count = self.variants.len();
        for (name, property) in properties.iter_mut() {
            if Some(name.as_str()) == discriminator {
                continue;
            }
            let required_in = self.indices(|variant| variant.required.contains(name));
            let allowed_in = self.indices(|variant| variant.allows(name));
            let mut notes = Vec::new();
            if let Some(discriminator) = discriminator {
                if !required_in.is_empty() && required_in.len() < count {
                    notes.push(format!(
                        "Required when {discriminator} is {}.",
                        self.discriminator_values(discriminator, &required_in)
                    ));
                }
                if allowed_in.len() < count && !allowed_in.is_empty() {
                    notes.push(if allowed_in == required_in {
                        "Omit it otherwise.".to_owned()
                    } else {
                        format!(
                            "Allowed only when {discriminator} is {}.",
                            self.discriminator_values(discriminator, &allowed_in)
                        )
                    });
                }
            } else {
                if !required_in.is_empty() && required_in.len() < count {
                    let labels = self
                        .variants
                        .iter()
                        .filter_map(Variant::label)
                        .collect::<Vec<_>>();
                    let quantity = if self.exclusive {
                        "exactly"
                    } else {
                        "at least"
                    };
                    notes.push(format!("Provide {quantity} one of: {}.", labels.join("; ")));
                }
                let allowed_labels = allowed_in
                    .iter()
                    .map(|index| self.variants[*index].label())
                    .collect::<Option<Vec<_>>>();
                if allowed_in.len() < count
                    && allowed_in != required_in
                    && let Some(labels) = allowed_labels.filter(|labels| !labels.is_empty())
                {
                    notes.push(format!("Allowed only with {}.", labels.join(", or with ")));
                }
            }
            if !notes.is_empty() {
                append_description(property, &notes.join(" "));
            }
        }
    }

    fn indices(&self, matches: impl Fn(&Variant) -> bool) -> Vec<usize> {
        self.variants
            .iter()
            .enumerate()
            .filter(|(_, variant)| matches(variant))
            .map(|(index, _)| index)
            .collect()
    }

    fn discriminator_values(&self, discriminator: &str, indices: &[usize]) -> String {
        let mut values = Vec::new();
        for index in indices {
            for value in self.variants[*index]
                .values(discriminator)
                .unwrap_or_default()
            {
                let value = value
                    .as_str()
                    .map_or_else(|| value.to_string(), str::to_owned);
                if !values.contains(&value) {
                    values.push(value);
                }
            }
        }
        match values.as_slice() {
            [] => String::new(),
            [only] => only.clone(),
            [first, second] => format!("{first} or {second}"),
            [rest @ .., last] => format!("{}, or {last}", rest.join(", ")),
        }
    }
}

/// One schema for a property that several alternatives define. Alternatives that
/// each fix a value, like a discriminator's `const`, become one `enum`.
fn merge_property_schemas(schemas: Vec<Value>) -> Value {
    let mut distinct = Vec::new();
    for schema in schemas {
        if !distinct.contains(&schema) {
            distinct.push(schema);
        }
    }
    if distinct.len() == 1 {
        return distinct.remove(0);
    }
    let fixed_values = distinct
        .iter()
        .map(|schema| {
            let object = schema.as_object()?;
            if !object
                .keys()
                .all(|key| matches!(key.as_str(), "const" | "enum" | "type" | "description"))
            {
                return None;
            }
            match (object.get("const"), object.get("enum")) {
                (Some(value), None) => Some(vec![value.clone()]),
                (None, Some(Value::Array(values))) => Some(values.clone()),
                _ => None,
            }
        })
        .collect::<Option<Vec<_>>>();
    let Some(fixed_values) = fixed_values else {
        return json!({"anyOf": distinct});
    };
    let mut values = Vec::new();
    for value in fixed_values.into_iter().flatten() {
        if !values.contains(&value) {
            values.push(value);
        }
    }
    let mut merged = Map::new();
    if values.iter().all(Value::is_string) {
        merged.insert("type".to_owned(), json!("string"));
    }
    merged.insert("enum".to_owned(), Value::Array(values));
    if let Some(description) = distinct
        .iter()
        .find_map(|schema| schema.get("description").cloned())
    {
        merged.insert("description".to_owned(), description);
    }
    Value::Object(merged)
}

/// Properties an alternative forbids through `not: {required: [name]}`, alone or as
/// one of several such cases under `anyOf` or `oneOf`.
fn excluded_properties(not: Option<&Value>) -> Vec<String> {
    let Some(not) = not else {
        return Vec::new();
    };
    let single = |schema: &Value| match string_list(schema.get("required")).as_slice() {
        [name] if schema.as_object().is_some_and(|object| object.len() == 1) => Some(name.clone()),
        _ => None,
    };
    if let Some(name) = single(not) {
        return vec![name];
    }
    ["anyOf", "oneOf"]
        .iter()
        .filter_map(|key| not.get(*key)?.as_array())
        .flatten()
        .filter_map(single)
        .collect()
}

fn string_list(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

fn append_description(property: &mut Value, note: &str) {
    let Some(property) = property.as_object_mut() else {
        return;
    };
    let description = match property.get("description").and_then(Value::as_str) {
        Some(existing) if !existing.is_empty() => format!("{existing} {note}"),
        _ => note.to_owned(),
    };
    property.insert("description".to_owned(), Value::String(description));
}
