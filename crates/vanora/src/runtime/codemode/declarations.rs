//! Tool declarations, output schemas, and script-side tool discovery.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use serde::Serialize;
use serde_json::Value;
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};
use unicode_segmentation::UnicodeSegmentation;

use crate::runtime::{
    codemode_declarations::{
        describe_output, render_tool_sample, render_tool_section, to_codemode_identifier,
    },
    js_sandbox::output::{CHARS_PER_TOKEN, DEFAULT_INLINE_BUDGET},
    mcp::McpClientManager,
    model::ToolSpec,
};

#[derive(Clone, Serialize)]
pub(super) struct ToolManifestEntry {
    pub(super) name: String,
    js_name: String,
    #[serde(skip_serializing)]
    description: String,
    sample: String,
    #[serde(rename = "outputSchema")]
    output_schema: Value,
    #[serde(skip_serializing)]
    input_schema: Value,
    #[serde(skip_serializing)]
    namespace: Option<String>,
    #[serde(skip_serializing)]
    namespace_description: Option<String>,
    #[serde(skip_serializing)]
    namespace_instructions: Option<String>,
}

impl ToolManifestEntry {
    fn from_spec(tool: &ToolSpec) -> Self {
        Self::from_spec_with_namespace(tool, None, None, None)
    }

    pub(super) fn from_spec_with_namespace(
        tool: &ToolSpec,
        namespace_description: Option<String>,
        namespace_instructions: Option<String>,
        structured_output: Option<&Value>,
    ) -> Self {
        let output_schema = call_output_schema(&tool.name, structured_output);
        let sample = render_tool_sample(
            &tool.name,
            &tool.description,
            &tool.input_schema,
            &output_schema,
        );
        Self {
            name: tool.name.clone(),
            js_name: to_codemode_identifier(&tool.name),
            description: tool.description.clone(),
            sample,
            output_schema,
            input_schema: tool.input_schema.clone(),
            namespace: mcp_namespace(&tool.name).map(str::to_owned),
            namespace_description,
            namespace_instructions,
        }
    }
}

pub(super) struct ToolSearchEntry {
    name: String,
    js_name: String,
    sample: String,
    signature: String,
    search_text: String,
    namespace: Option<String>,
    namespace_description: Option<String>,
    namespace_instructions: Option<String>,
    namespace_text: String,
}

impl From<&ToolManifestEntry> for ToolSearchEntry {
    fn from(tool: &ToolManifestEntry) -> Self {
        let mut parts = vec![tool.description.clone()];
        if let Some((_, summary)) = crate::runtime::tools::DEFERRED_TOOL_HINTS
            .iter()
            .find(|(name, _)| *name == tool.name)
        {
            parts.push((*summary).to_owned());
        }
        // Aliases contribute to discovery without expanding the advertised schema.
        let aliases = match tool.name.as_str() {
            "agent" => "分别排查 独立问题 并行调查 子代理",
            "workflow" => "工作流 阶段依赖 编排",
            "team_session_list" => "团队协作 会话间通信 队友",
            _ => "",
        };
        parts.push(aliases.to_owned());
        let mut seen_refs = HashSet::new();
        append_schema_search_text(
            &tool.input_schema,
            &tool.input_schema,
            &mut parts,
            &mut seen_refs,
        );
        let namespace_text = [
            tool.namespace.clone().unwrap_or_default(),
            tool.namespace_description.clone().unwrap_or_default(),
            tool.namespace_instructions.clone().unwrap_or_default(),
        ]
        .join(" ");
        Self {
            name: tool.name.clone(),
            js_name: tool.js_name.clone(),
            sample: tool.sample.clone(),
            signature: crate::runtime::codemode_declarations::render_tool_signature(
                &tool.name,
                &tool.input_schema,
                &tool.output_schema,
            ),
            search_text: parts
                .into_iter()
                .filter(|part| !part.trim().is_empty())
                .collect::<Vec<_>>()
                .join(" "),
            namespace: tool.namespace.clone(),
            namespace_description: tool.namespace_description.clone(),
            namespace_instructions: tool.namespace_instructions.clone(),
            namespace_text,
        }
    }
}

/// Rank model tool definitions with the same BM25 document used by
/// CodeMode's `searchTools()`. This keeps direct model activation and script
/// discovery consistent.
pub(crate) fn search_tool_specs(query: &str, limit: usize, tools: &[&ToolSpec]) -> Vec<usize> {
    let entries = tools
        .iter()
        .map(|tool| ToolSearchEntry::from(&ToolManifestEntry::from_spec(tool)))
        .collect::<Vec<_>>();
    rank_tools(query, None, limit, &entries)
}

struct IndexedTool<'a> {
    entry_index: usize,
    entry: &'a ToolSearchEntry,
    name_terms: HashSet<String>,
    local_name_terms: Vec<String>,
    text_counts: HashMap<String, usize>,
    text_length: usize,
    namespace_terms: HashSet<String>,
}

struct ScoredTool {
    index: usize,
    exact: bool,
    covered: usize,
    score: f64,
}

fn call_output_schema(name: &str, structured_output: Option<&Value>) -> Value {
    let mut schema = tool_output_schema(name);
    // MCP calls return the complete result envelope. Only structuredContent
    // has the shape advertised by the server's outputSchema.
    if let Some(output) = structured_output
        && let Some(content) = schema.pointer_mut("/properties/structuredContent")
    {
        *content = output.clone();
    }
    schema
}

pub(super) fn tool_output_schema(name: &str) -> Value {
    match name {
        // Bash resolves to one of two shapes: an exited command with an exit
        // code, or a running process session identified by `session_id`.
        "bash" => serde_json::json!({
            "oneOf": [
                {
                    "type": "object",
                    "properties": {
                        "output": {"type": "string"},
                        "truncated": {"type": "boolean"},
                        "full_output_path": {"type": "string"},
                        "full_output_error": {"type": "string"},
                        "exit_code": {"type": "number"},
                        "wall_time_seconds": {"type": "number"}
                    },
                    "required": ["output", "truncated", "exit_code", "wall_time_seconds"],
                    "additionalProperties": false
                },
                {
                    "type": "object",
                    "properties": {
                        "output": {"type": "string"},
                        "truncated": {"type": "boolean"},
                        "full_output_path": {"type": "string"},
                        "full_output_error": {"type": "string"},
                        "session_id": {"type": "string"},
                        "wall_time_seconds": {"type": "number"}
                    },
                    "required": ["output", "truncated", "session_id", "wall_time_seconds"],
                    "additionalProperties": false
                }
            ]
        }),
        "read" => serde_json::json!({
            "anyOf": [
                {"type": "string"},
                {
                    "type": "object",
                    "properties": {
                        "type": {"const": "image"},
                        "data": {"type": "string"},
                        "mimeType": {"type": "string"},
                        "note": {"type": "string"}
                    },
                    "required": ["type", "data", "mimeType", "note"]
                }
            ]
        }),
        "list_mcp_resources" | "list_mcp_resource_templates" => serde_json::json!({
            "type": "object",
            "properties": {
                "resources": {"type": "array", "items": {}},
                "resourceTemplates": {"type": "array", "items": {}},
                "nextCursor": {"type": "string"}
            }
        }),
        "read_mcp_resource" => serde_json::json!({
            "type": "object",
            "properties": {
                "server": {"type": "string"},
                "uri": {"type": "string"},
                "contents": {"type": "array", "items": {}}
            },
            "required": ["server", "uri", "contents"]
        }),
        name if name.starts_with("mcp__") => serde_json::json!({
            "type": "object",
            "properties": {
                "content": {"type": "array", "items": {}},
                "structuredContent": {},
                "isError": {"type": "boolean"}
            },
            "required": ["content"],
            "additionalProperties": true
        }),
        _ => serde_json::json!({"type": "string"}),
    }
}

const CODEMODE_DESCRIPTION_INTRO: &str = concat!(
    "Run JavaScript in a sandbox to combine tool calls, filter or aggregate their output, or use one result to decide the next call. The input is a JSON object whose `code` field contains JavaScript source as a string. The source runs as an async function body in a QuickJS sandbox: top-level `await` and `return` work. No Node, file system, network, or timers; scripts reach the outside world only through tools and `models`.\n",
    "- `await tools.<name>({ ...args })` resolves to a string, or an object if the tool's declaration says so, and rejects with an Error on failure. A tool whose declaration returns an object resolves on failure too when it returned that object, whose fields describe the outcome. Calls still running when the script ends are cancelled.\n",
    "- Optional first line of `code`: `// @options: {\"max_output_tokens\": 10000, \"timeout_ms\": 60000}`",
);

fn describe_codemode_globals() -> String {
    [
        "Globals:",
        "- `text(value)`, `image(dataUrlOrImageBlock)`, `console.log(...)`, and top-level `return` add output; `exit()` ends the script. With several text items, each starts with a `==> text N/M <==` line, and `console` lines follow the other output in one `<console_output>` block. `image()` also saves the image to a temp file and the result names its path.",
        "- `store(key, value)` and `load(key)` keep JSON values across codemode calls.",
        "- Look up signatures before first use with `await api(name, {query, namespace?, limit?})`. Each argument is a separate lookup. `ALL_TOOLS`, `await searchTools(query, { limit?, namespace? })`, `await describeTool(name)`, and `await describeNamespace(name)` cover tools callable from this script. Top-level tools such as `workflow` are exposed through the session catalog.",
        "- `models`: classifiers and image generation.",
    ]
    .join("\n")
}

pub(crate) fn create_description(
    listed: &[ToolSpec],
    mcp: Option<&McpClientManager>,
    inline_budget: Option<usize>,
) -> String {
    description_with_pending(listed, &[], mcp, inline_budget)
}

fn description_with_pending(
    listed: &[ToolSpec],
    pending: &[String],
    mcp: Option<&McpClientManager>,
    inline_budget: Option<usize>,
) -> String {
    let mut sections = vec![
        CODEMODE_DESCRIPTION_INTRO.to_owned(),
        describe_codemode_globals(),
    ];
    if listed.is_empty() && pending.is_empty() {
        return sections.join("\n\n");
    }

    let mut groups: BTreeMap<Option<String>, CatalogGroup> = BTreeMap::new();
    for tool in listed {
        let namespace = mcp_namespace(&tool.name).map(str::to_owned);
        let description = namespace
            .as_deref()
            .and_then(|namespace| mcp.and_then(|mcp| mcp.namespace_description(namespace)))
            .map(str::to_owned);
        let output_schema =
            call_output_schema(&tool.name, mcp.and_then(|m| m.output_schema(&tool.name)));
        let section = render_tool_section(
            &tool.name,
            &tool.description,
            &tool.input_schema,
            &output_schema,
        );
        let cost = section.chars().count().div_ceil(CHARS_PER_TOKEN);
        let group = groups
            .entry(namespace.clone())
            .or_insert_with(|| CatalogGroup {
                namespace,
                description: None,
                entries: Vec::new(),
            });
        if group.description.is_none() {
            group.description = description;
        }
        group.entries.push(CatalogEntry {
            name: tool.name.clone(),
            section,
            cost,
        });
    }
    let groups = groups.into_values().collect::<Vec<_>>();
    let shown = select_catalog(&groups, inline_budget.unwrap_or(DEFAULT_INLINE_BUDGET));
    let mut tool_sections = vec!["Nested tools:".to_owned()];
    if !pending.is_empty() {
        tool_sections.push(format!(
            "MCP namespaces still connecting (use `await api(name)` to wait for one): {}",
            pending.join(", ")
        ));
    }
    for group in &groups {
        let visible = group
            .entries
            .iter()
            .filter(|entry| shown.contains(&entry.name))
            .collect::<Vec<_>>();
        if let Some(namespace) = &group.namespace {
            let listing = if visible.len() == group.entries.len() {
                ""
            } else if visible.is_empty() {
                " (tools not listed)"
            } else {
                " (some tools not listed)"
            };
            let description = group
                .description
                .as_deref()
                .map(|description| format!("\n{description}"))
                .unwrap_or_default();
            tool_sections.push(format!("## {namespace}{listing}{description}"));
        }
        for entry in visible {
            tool_sections.push(entry.section.clone());
        }
    }
    sections.push(tool_sections.join("\n\n"));
    sections.join("\n\n")
}

#[derive(Clone)]
struct CatalogEntry {
    name: String,
    section: String,
    cost: usize,
}

struct CatalogGroup {
    namespace: Option<String>,
    description: Option<String>,
    entries: Vec<CatalogEntry>,
}

fn select_catalog(groups: &[CatalogGroup], budget: usize) -> HashSet<String> {
    let mut queues = groups
        .iter()
        .map(|group| {
            let mut entries = group.entries.clone();
            entries.sort_by_key(|entry| entry.cost);
            entries.into_iter().collect::<VecDeque<_>>()
        })
        .collect::<Vec<_>>();
    let mut shown = HashSet::new();
    let mut remaining = budget;
    loop {
        let mut placed = false;
        for queue in &mut queues {
            let Some(next) = queue.front() else {
                continue;
            };
            if next.cost > remaining {
                queue.clear();
                continue;
            }
            remaining -= next.cost;
            if let Some(entry) = queue.pop_front() {
                shown.insert(entry.name);
                placed = true;
            }
        }
        if !placed {
            break;
        }
    }
    shown
}

/// Add the model-facing CodeMode description and the `Codemode:` call hints to
/// declared tools. `listed` is the set of tools the CodeMode description lists:
/// tools with `codemode` exposure, which are not declared directly.
pub(crate) fn apply_model_tool_descriptions(
    tool_specs: &mut Vec<ToolSpec>,
    listed: &[ToolSpec],
    pending: &[String],
    mcp: &McpClientManager,
    mode: crate::runtime::CodeModeMode,
    inline_budget: Option<usize>,
) {
    if !tool_specs.iter().any(|tool| tool.name == "codemode") {
        return;
    }
    let description = description_with_pending(listed, pending, Some(mcp), inline_budget);
    for tool in tool_specs.iter_mut() {
        if tool.name == "codemode" {
            tool.description = description.clone();
        }
    }
    let script_callable = |name: &str| {
        crate::runtime::tools::is_codemode_tool(name)
            && (!name.starts_with("mcp__")
                || mcp.definitions().iter().any(|tool| tool.name == name))
    };
    if mode == crate::runtime::CodeModeMode::Only {
        tool_specs.retain(|tool| !script_callable(&tool.name));
        return;
    }
    for tool in tool_specs.iter_mut() {
        if !script_callable(&tool.name) || tool.description.contains("Codemode: `tools.") {
            continue;
        }
        let output = describe_output(
            &tool.name,
            &call_output_schema(&tool.name, mcp.output_schema(&tool.name)),
        );
        tool.description.push_str(&format!(
            "\n\nCodemode: `tools.{}(args)` resolves to {output}.",
            to_codemode_identifier(&tool.name)
        ));
    }
}

pub(super) fn encode_discovery_response(
    operation: &str,
    arguments_json: &str,
    tools: &[ToolSearchEntry],
) -> String {
    let response = match discover(operation, arguments_json, tools) {
        Ok(Some(value)) => serde_json::json!({"ok": true, "value": value}),
        Ok(None) => serde_json::json!({"ok": true}),
        Err(error) => serde_json::json!({"ok": false, "error": error}),
    };
    serde_json::to_string(&response).unwrap_or_else(|_| {
        r#"{"ok":false,"error":"could not encode discovery result"}"#.to_owned()
    })
}

fn discover(
    operation: &str,
    arguments_json: &str,
    tools: &[ToolSearchEntry],
) -> std::result::Result<Option<Value>, String> {
    let arguments: Value = serde_json::from_str(arguments_json)
        .map_err(|error| format!("tool discovery arguments are invalid JSON: {error}"))?;
    let arguments = arguments
        .as_array()
        .ok_or_else(|| "tool discovery arguments must be an array".to_owned())?;

    match operation {
        "api" => {
            let sections = arguments
                .iter()
                .map(|argument| lookup_api(argument, tools))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(Some(Value::String(sections.join("\n\n"))))
        }
        "searchTools" => {
            let query = arguments
                .first()
                .and_then(Value::as_str)
                .ok_or_else(|| "searchTools() expects a query string".to_owned())?;
            let options = arguments
                .get(1)
                .filter(|value| !value.is_null())
                .and_then(Value::as_object);
            let limit = match options.and_then(|options| options.get("limit")) {
                None | Some(Value::Null) => 8,
                Some(value) => value
                    .as_u64()
                    .filter(|limit| *limit > 0)
                    .and_then(|limit| usize::try_from(limit).ok())
                    .ok_or_else(|| "searchTools() limit must be a positive integer".to_owned())?,
            };
            let namespace = match options.and_then(|options| options.get("namespace")) {
                None | Some(Value::Null) => None,
                Some(Value::String(namespace)) => Some(namespace.as_str()),
                Some(_) => {
                    return Err("searchTools() namespace must be a string".to_owned());
                }
            };
            let matches = rank_tools(query, namespace, limit, tools);
            let results = matches
                .into_iter()
                .map(|index| {
                    let tool = &tools[index];
                    serde_json::json!({
                        "name": tool.js_name,
                        "description": tool.sample,
                    })
                })
                .collect::<Vec<_>>();
            Ok(Some(Value::Array(results)))
        }
        "describeTool" => {
            let name = arguments
                .first()
                .and_then(Value::as_str)
                .ok_or_else(|| "describeTool() expects a tool name".to_owned())?;
            Ok(tools
                .iter()
                .find(|tool| tool.name == name || tool.js_name == name)
                .map(|tool| Value::String(tool.sample.clone())))
        }
        "describeNamespace" => {
            let name = arguments
                .first()
                .and_then(Value::as_str)
                .ok_or_else(|| "describeNamespace() expects a namespace name".to_owned())?;
            let namespace = tools
                .iter()
                .filter_map(|tool| tool.namespace.as_deref())
                .find(|namespace| namespace_matches(namespace, name));
            let Some(namespace) = namespace else {
                return Ok(None);
            };
            let first = tools
                .iter()
                .find(|tool| tool.namespace.as_deref() == Some(namespace));
            let names = tools
                .iter()
                .filter(|tool| tool.namespace.as_deref() == Some(namespace))
                .map(|tool| tool.js_name.as_str())
                .collect::<Vec<_>>();
            let mut value = serde_json::Map::new();
            value.insert("name".to_owned(), Value::String(namespace.to_owned()));
            if let Some(description) = first
                .and_then(|tool| tool.namespace_description.as_deref())
                .filter(|description| !description.is_empty())
            {
                value.insert(
                    "description".to_owned(),
                    Value::String(description.to_owned()),
                );
            }
            if let Some(instructions) = first
                .and_then(|tool| tool.namespace_instructions.as_deref())
                .filter(|instructions| !instructions.is_empty())
            {
                value.insert(
                    "instructions".to_owned(),
                    Value::String(instructions.to_owned()),
                );
            }
            value.insert("tools".to_owned(), serde_json::json!(names));
            Ok(Some(Value::Object(value)))
        }
        _ => Err(format!("unknown tool discovery operation {operation:?}")),
    }
}

/// Only consult the manifest built for this execution. A hidden or denied
/// tool must never become visible through a shorthand spelling.
fn lookup_api(argument: &Value, tools: &[ToolSearchEntry]) -> Result<String, String> {
    let (query, namespace, limit) = match argument {
        Value::String(text) => {
            if let Some(group) = namespace_signatures(text, tools) {
                return Ok(group);
            }
            let wanted = comparable_name(text);
            let mut named = tools
                .iter()
                .filter(|tool| {
                    let short = tool.name.strip_prefix("mcp__").unwrap_or(&tool.name);
                    !wanted.is_empty()
                        && (comparable_name(&tool.name) == wanted
                            || comparable_name(short) == wanted
                            || comparable_name(short.rsplit("__").next().unwrap_or(short))
                                == wanted)
                })
                .take(5)
                .map(|tool| tool.sample.as_str())
                .peekable();
            if named.peek().is_some() {
                return Ok(named.collect::<Vec<_>>().join("\n\n"));
            }
            (text.as_str(), None, 6)
        }
        Value::Object(options) => {
            let namespace = options
                .get("namespace")
                .map(|v| v.as_str().ok_or("api() expects a namespace string"))
                .transpose()?;
            if let Some(name) = namespace
                && !options.contains_key("query")
            {
                return Ok(namespace_signatures(name, tools).unwrap_or_default());
            }
            let query = options
                .get("query")
                .and_then(Value::as_str)
                .ok_or("api() expects a tool, namespace, or query string")?;
            let limit = options
                .get("limit")
                .map(|value| {
                    value
                        .as_u64()
                        .and_then(|n| usize::try_from(n).ok())
                        .filter(|n| *n > 0)
                        .ok_or("api() limit must be a positive integer")
                })
                .transpose()?
                .unwrap_or(6);
            (query, namespace, limit)
        }
        _ => return Err("api() expects names or search objects".to_owned()),
    };
    Ok(rank_tools(query, namespace, limit, tools)
        .into_iter()
        .enumerate()
        .map(|(position, index)| {
            let tool = &tools[index];
            if position < 2 {
                tool.signature.as_str()
            } else {
                tool.js_name.as_str()
            }
        })
        .collect::<Vec<_>>()
        .join("\n"))
}

fn namespace_signatures(query: &str, tools: &[ToolSearchEntry]) -> Option<String> {
    let members = tools
        .iter()
        .filter(|tool| {
            tool.namespace
                .as_deref()
                .is_some_and(|name| namespace_matches(name, query))
        })
        .collect::<Vec<_>>();
    if members.is_empty() {
        return None;
    }
    let compact = members.iter().map(|t| t.signature.len()).sum::<usize>() > 6000;
    Some(
        members
            .into_iter()
            .map(|t| {
                if compact {
                    t.js_name.as_str()
                } else {
                    t.signature.as_str()
                }
            })
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

fn comparable_name(name: &str) -> String {
    name.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn rank_tools(
    query: &str,
    namespace: Option<&str>,
    limit: usize,
    tools: &[ToolSearchEntry],
) -> Vec<usize> {
    let query_terms = tokenize_search_text(query)
        .into_iter()
        .collect::<BTreeSet<_>>();
    if query_terms.is_empty() || tools.is_empty() || limit == 0 {
        return Vec::new();
    }

    let indexed = tools
        .iter()
        .enumerate()
        .filter(|(_, tool)| {
            namespace.is_none_or(|query| {
                query.is_empty()
                    || tool
                        .namespace
                        .as_deref()
                        .is_some_and(|name| namespace_matches(name, query))
            })
        })
        .map(|(index, tool)| {
            let mut text_counts = HashMap::new();
            for term in tokenize_search_text(&tool.search_text) {
                *text_counts.entry(term).or_insert(0usize) += 1;
            }
            let local_name = tool.name.rsplit("__").next().unwrap_or(&tool.name);
            IndexedTool {
                entry_index: index,
                entry: tool,
                name_terms: tokenize_search_text(if namespace.is_some() {
                    local_name
                } else {
                    &tool.name
                })
                .into_iter()
                .collect(),
                local_name_terms: tokenize_search_text(local_name)
                    .into_iter()
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect(),
                text_length: text_counts.values().copied().sum(),
                text_counts,
                namespace_terms: if namespace.is_some() {
                    HashSet::new()
                } else {
                    tokenize_search_text(&tool.namespace_text)
                        .into_iter()
                        .collect()
                },
            }
        })
        .collect::<Vec<_>>();
    if indexed.is_empty() {
        return Vec::new();
    }

    const K1: f64 = 1.2;
    const B: f64 = 0.75;
    const NAME_WEIGHT: f64 = 3.0;
    const NAMESPACE_WEIGHT: f64 = 0.5;
    let average_length = indexed
        .iter()
        .map(|tool| tool.text_length as f64)
        .sum::<f64>()
        / indexed.len() as f64;
    let average_length = if average_length == 0.0 {
        1.0
    } else {
        average_length
    };
    let idf = query_terms
        .iter()
        .map(|term| {
            let frequency = indexed
                .iter()
                .filter(|tool| {
                    tool.name_terms.contains(term)
                        || tool.text_counts.contains_key(term)
                        || tool.namespace_terms.contains(term)
                })
                .count() as f64;
            (
                term.as_str(),
                (1.0 + (indexed.len() as f64 - frequency + 0.5) / (frequency + 0.5)).ln(),
            )
        })
        .collect::<BTreeMap<_, _>>();
    let full_name_bonus = idf.values().sum::<f64>();
    let normalized_query = normalize_search_name(query);
    let mut matches = Vec::new();

    for tool in &indexed {
        let norm = K1 * (1.0 - B + B * tool.text_length as f64 / average_length);
        let mut score = 0.0;
        let mut covered = 0;
        for term in &query_terms {
            let count = tool.text_counts.get(term).copied().unwrap_or_default() as f64;
            let weight = (if tool.name_terms.contains(term) {
                NAME_WEIGHT
            } else {
                0.0
            }) + (if tool.namespace_terms.contains(term) {
                NAMESPACE_WEIGHT
            } else {
                0.0
            }) + (count * (K1 + 1.0)) / (count + norm);
            if weight > 0.0 {
                covered += 1;
            }
            score += idf.get(term.as_str()).copied().unwrap_or_default() * weight;
        }
        if score == 0.0 {
            continue;
        }
        if !tool.local_name_terms.is_empty()
            && tool
                .local_name_terms
                .iter()
                .all(|term| query_terms.contains(term))
        {
            score += full_name_bonus;
        }
        let normalized_name = normalize_search_name(&tool.entry.name);
        let suffix = format!("__{normalized_query}");
        let exact =
            normalized_name == normalized_query || normalized_name.ends_with(suffix.as_str());
        matches.push(ScoredTool {
            index: tool.entry_index,
            exact,
            covered,
            score,
        });
    }

    matches.sort_by(|left, right| {
        right
            .exact
            .cmp(&left.exact)
            .then_with(|| right.covered.cmp(&left.covered))
            .then_with(|| right.score.total_cmp(&left.score))
    });
    matches
        .into_iter()
        .take(limit)
        .map(|matched| matched.index)
        .collect()
}

fn namespace_matches(namespace: &str, query: &str) -> bool {
    let query_identifier = to_codemode_identifier(query);
    let namespace_identifier = to_codemode_identifier(namespace);
    let wanted = comparable_name(query);
    namespace == query
        || (!wanted.is_empty()
            && (comparable_name(namespace) == wanted
                || comparable_name(&format!("mcp__{namespace}")) == wanted))
        || namespace_identifier == query_identifier
        || format!("mcp__{namespace}") == query
        || to_codemode_identifier(&format!("mcp__{namespace}")) == query_identifier
}

fn normalize_search_name(name: &str) -> String {
    name.trim()
        .chars()
        .flat_map(char::to_lowercase)
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '_' || character == '$' {
                character
            } else {
                '_'
            }
        })
        .collect()
}

pub(super) fn mcp_namespace(name: &str) -> Option<&str> {
    name.strip_prefix("mcp__")?
        .split_once("__")
        .map(|(server, _)| server)
}

fn append_schema_search_text(
    schema: &Value,
    root: &Value,
    parts: &mut Vec<String>,
    seen_refs: &mut HashSet<String>,
) {
    let Some(object) = schema.as_object() else {
        return;
    };
    if let Some(reference) = object.get("$ref").and_then(Value::as_str)
        && seen_refs.insert(reference.to_owned())
        && let Some(target) =
            crate::runtime::codemode_declarations::resolve_schema_ref(reference, root)
    {
        append_schema_search_text(target, root, parts, seen_refs);
    }
    if let Some(description) = object.get("description").and_then(Value::as_str) {
        parts.push(description.to_owned());
    }
    if let Some(properties) = object.get("properties").and_then(Value::as_object) {
        for (name, property) in properties {
            parts.push(name.clone());
            append_schema_search_text(property, root, parts, seen_refs);
        }
    }
    for key in ["items", "anyOf", "oneOf", "allOf"] {
        match object.get(key) {
            Some(Value::Array(items)) => {
                for item in items {
                    append_schema_search_text(item, root, parts, seen_refs);
                }
            }
            Some(item) if key == "items" => append_schema_search_text(item, root, parts, seen_refs),
            _ => {}
        }
    }
}

fn tokenize_search_text(text: &str) -> Vec<String> {
    const STOP_WORDS: &[&str] = &[
        "a", "an", "and", "are", "as", "at", "be", "by", "for", "from", "in", "is", "it", "of",
        "on", "or", "that", "the", "this", "to", "with",
    ];
    let normalized = text.nfc().collect::<String>();
    let characters = normalized.chars().collect::<Vec<_>>();
    let mut words = Vec::new();
    let mut word = String::new();
    let flush = |word: &mut String, words: &mut Vec<String>| {
        if word.is_empty() {
            return;
        }
        let lowered = std::mem::take(word).to_lowercase();
        let terms = if lowered.is_ascii() {
            lowered
                .split_whitespace()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        } else {
            lowered
                .unicode_words()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        for term in terms {
            if STOP_WORDS.contains(&term.as_str()) {
                continue;
            }
            words.push(stem_search_term(&term));
        }
    };
    for (index, character) in characters.iter().copied().enumerate() {
        let previous = index.checked_sub(1).and_then(|index| characters.get(index));
        let next = characters.get(index + 1);
        let camel_boundary = character.is_uppercase()
            && previous.is_some_and(|previous| {
                previous.is_lowercase()
                    || previous.is_numeric()
                    || (previous.is_uppercase() && next.is_some_and(|next| next.is_lowercase()))
            });
        if camel_boundary {
            flush(&mut word, &mut words);
        }
        if character.is_alphanumeric() || is_combining_mark(character) {
            word.push(character);
        } else {
            flush(&mut word, &mut words);
        }
    }
    flush(&mut word, &mut words);
    words
}

fn stem_search_term(term: &str) -> String {
    if !term
        .bytes()
        .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
    {
        return term.to_owned();
    }
    if term.len() > 4 && term.ends_with("ies") {
        return format!("{}y", &term[..term.len() - 3]);
    }
    if term.len() > 4
        && ["ches", "shes", "sses", "xes", "zes"]
            .iter()
            .any(|suffix| term.ends_with(suffix))
    {
        return term[..term.len() - 2].to_owned();
    }
    if term.len() > 3 && term.ends_with('s') && !term.ends_with("ss") {
        return term[..term.len() - 1].to_owned();
    }
    term.to_owned()
}
