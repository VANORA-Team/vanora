//! Discovery and parsing of user- and project-defined subagents.
//!
//! This module only reads definitions. It deliberately does not infer either
//! directory from the environment or create directories; callers choose the
//! directories and the scope explicitly.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

/// Which configured subagent directories to inspect.
///
/// There is no default: the caller must select a scope for each discovery.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentScope {
    User,
    Project,
    Both,
}

/// Built-in role identifiers available without a definition file.
pub const BUILTIN_AGENT_IDS: [&str; 4] = ["default", "worker", "explorer", "reviewer"];

/// Where a subagent's effective model came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubagentModelSource {
    Definition,
    Project,
    User,
    Parent,
}

impl SubagentModelSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::Definition => "definition",
            Self::Project => "project",
            Self::User => "user",
            Self::Parent => "parent",
        }
    }
}

/// One model selector from settings, tagged with the layer that supplied it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubagentRoleModel {
    pub model: String,
    pub source: SubagentModelSource,
}

/// Settings for built-in and custom subagent roles from `subagents`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SubagentModels {
    /// Fallback model for every role.
    pub model: Option<SubagentRoleModel>,
    /// Per-role model overrides keyed by the definition id.
    pub roles: BTreeMap<String, SubagentRoleModel>,
}

/// Effective model for one subagent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedSubagentModel {
    pub model: String,
    pub source: SubagentModelSource,
}

impl SubagentModels {
    /// Resolve a definition's model in precedence order: definition, role,
    /// global, then the parent session model. An explicit `inherit` anywhere
    /// stops at the parent model.
    pub fn resolve(
        &self,
        role: &str,
        definition_model: Option<&str>,
        parent_model: &str,
    ) -> ResolvedSubagentModel {
        if let Some(model) = definition_model
            .map(str::trim)
            .filter(|model| !model.is_empty())
        {
            return resolved_or_parent(model, SubagentModelSource::Definition, parent_model);
        }
        if let Some(entry) = self.roles.get(role) {
            return resolved_or_parent(&entry.model, entry.source, parent_model);
        }
        if let Some(entry) = &self.model {
            return resolved_or_parent(&entry.model, entry.source, parent_model);
        }
        ResolvedSubagentModel {
            model: parent_model.to_owned(),
            source: SubagentModelSource::Parent,
        }
    }
}

fn resolved_or_parent(
    model: &str,
    source: SubagentModelSource,
    parent_model: &str,
) -> ResolvedSubagentModel {
    if model.eq_ignore_ascii_case("inherit") {
        ResolvedSubagentModel {
            model: parent_model.to_owned(),
            source: SubagentModelSource::Parent,
        }
    } else {
        ResolvedSubagentModel {
            model: model.to_owned(),
            source,
        }
    }
}
/// How a subagent's working tree is isolated.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SubagentIsolation {
    #[default]
    Worktree,
    /// Read-only definitions may use the parent working tree directly.
    None,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubagentDefinition {
    /// Stable identifier. Currently this is the validated frontmatter `name`.
    pub id: String,
    pub name: String,
    /// Whether this definition is a code-provided built-in role.
    pub builtin: bool,
    pub description: String,
    /// Tool names explicitly listed by the definition.
    pub tools: Vec<String>,
    /// Optional provider model selector.
    pub model: Option<String>,
    pub isolation: SubagentIsolation,
    /// Instructions from the Markdown body after the frontmatter.
    pub instructions: String,
}

fn builtin_agents() -> Vec<SubagentDefinition> {
    vec![
        SubagentDefinition {
            id: "default".to_owned(),
            name: "default".to_owned(),
            builtin: true,
            description: "Use for independent general-purpose work when no specialized role fits.".to_owned(),
            tools: Vec::new(),
            model: None,
            isolation: SubagentIsolation::Worktree,
            instructions: "Complete the assigned task independently. Inspect before changing, keep the diff minimal, and report what changed and how it was checked. Do not merge into the parent checkout.".to_owned(),
        },
        SubagentDefinition {
            id: "worker".to_owned(),
            name: "worker".to_owned(),
            builtin: true,
            description: "Use for a scoped implementation or fix that can run independently in an isolated worktree.".to_owned(),
            tools: ["read", "write", "edit", "bash", "process", "grep", "find", "ls"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
            model: None,
            isolation: SubagentIsolation::Worktree,
            instructions: "Implement the assigned change in your worktree. Read the surrounding code first, keep the diff minimal, and run focused checks. Report changed files and test results. Do not merge into the parent checkout.".to_owned(),
        },
        SubagentDefinition {
            id: "explorer".to_owned(),
            name: "explorer".to_owned(),
            builtin: true,
            description: "Use to map unfamiliar code, trace a flow, or gather evidence without editing.".to_owned(),
            tools: ["read", "grep", "find", "ls"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
            model: None,
            isolation: SubagentIsolation::Worktree,
            instructions: "Stay read-only. Trace the real execution path, cite files and symbols, and report risks. Do not edit files.".to_owned(),
        },
        SubagentDefinition {
            id: "reviewer".to_owned(),
            name: "reviewer".to_owned(),
            builtin: true,
            description: "Use to review a diff for correctness, regressions, and missing tests.".to_owned(),
            tools: ["read", "grep", "find", "ls"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
            model: None,
            isolation: SubagentIsolation::Worktree,
            instructions: "Review without editing. Lead with concrete correctness, regression, and missing-test findings. Avoid style-only comments.".to_owned(),
        },
    ]
}

/// Read Markdown subagent definitions from the explicitly supplied directories.
///
/// Built-in roles are always included. Files are non-recursively discovered by
/// the `.md` extension and returned in ID order. User definitions replace
/// built-in roles with the same ID; in [`AgentScope::Both`], project definitions
/// replace user definitions. Duplicate IDs within either individual scope are
/// errors.
pub fn discover_agents(
    user_dir: impl AsRef<Path>,
    project_dir: impl AsRef<Path>,
    scope: AgentScope,
) -> Result<Vec<SubagentDefinition>> {
    let user_dir = user_dir.as_ref();
    let project_dir = project_dir.as_ref();
    let mut definitions = builtin_agents()
        .into_iter()
        .map(|definition| (definition.id.clone(), definition))
        .collect::<BTreeMap<_, _>>();

    match scope {
        AgentScope::User => read_scope(user_dir, &mut definitions)?,
        AgentScope::Project => read_scope(project_dir, &mut definitions)?,
        AgentScope::Both => {
            read_scope(user_dir, &mut definitions)?;
            let mut project_definitions = BTreeMap::new();
            read_scope(project_dir, &mut project_definitions)?;
            definitions.extend(project_definitions);
        }
    }

    Ok(definitions.into_values().collect())
}

fn read_scope(
    directory: &Path,
    definitions: &mut BTreeMap<String, SubagentDefinition>,
) -> Result<()> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("read subagent directory {}", directory.display()));
        }
    };

    let mut paths = entries
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<std::io::Result<Vec<_>>>()
        .with_context(|| format!("list subagent directory {}", directory.display()))?;
    paths.sort();
    let mut source_paths = BTreeMap::<String, PathBuf>::new();

    for path in paths {
        if path.extension().is_none_or(|extension| extension != "md") || !path.is_file() {
            continue;
        }
        let definition = parse_definition(&path)?;
        if let Some(previous_path) = source_paths.get(&definition.id) {
            bail!(
                "duplicate subagent id {:?} in {} and {}",
                definition.id,
                previous_path.display(),
                path.display()
            );
        }
        source_paths.insert(definition.id.clone(), path);
        definitions.insert(definition.id.clone(), definition);
    }

    Ok(())
}

fn parse_isolation(value: Option<&str>, path: &Path) -> Result<SubagentIsolation> {
    match value.map(str::trim) {
        None | Some("") | Some("worktree") => Ok(SubagentIsolation::Worktree),
        Some("none") => Ok(SubagentIsolation::None),
        Some(other) => bail!(
            "invalid subagent isolation {other:?} in {}; expected `worktree` or `none`",
            path.display()
        ),
    }
}

/// `isolation: none` is only allowed for a non-empty, fully read-only tool set.
pub fn validate_definition_isolation(definition: &SubagentDefinition) -> Result<()> {
    if definition.isolation != SubagentIsolation::None {
        return Ok(());
    }
    if definition.tools.is_empty() {
        bail!(
            "subagent {:?} uses isolation `none` but does not list tools; list only read-only tools",
            definition.id
        );
    }
    const READ_ONLY: &[&str] = &["read", "grep", "find", "ls", "lsp", "lsp_diagnostics"];
    if let Some(tool) = definition
        .tools
        .iter()
        .find(|tool| !READ_ONLY.contains(&tool.as_str()))
    {
        bail!(
            "subagent {:?} uses isolation `none` with non-read-only tool {tool:?}",
            definition.id
        );
    }
    Ok(())
}

fn parse_definition(path: &Path) -> Result<SubagentDefinition> {
    let source = fs::read_to_string(path)
        .with_context(|| format!("read subagent definition {}", path.display()))?;
    let (frontmatter, instructions) = split_frontmatter(&source)
        .with_context(|| format!("parse subagent definition {}", path.display()))?;
    let fields = parse_frontmatter(frontmatter)
        .with_context(|| format!("parse frontmatter in {}", path.display()))?;

    let name = fields
        .name
        .filter(|name| !name.trim().is_empty())
        .with_context(|| {
            format!(
                "subagent definition {} is missing a non-empty name",
                path.display()
            )
        })?;
    validate_name(&name).with_context(|| format!("invalid subagent name in {}", path.display()))?;
    let description = fields
        .description
        .filter(|description| !description.trim().is_empty())
        .with_context(|| {
            format!(
                "subagent definition {} is missing a non-empty description",
                path.display()
            )
        })?;

    Ok(SubagentDefinition {
        id: name.clone(),
        name,
        builtin: false,
        description,
        tools: fields.tools.unwrap_or_default(),
        model: fields.model.filter(|model| !model.trim().is_empty()),
        isolation: parse_isolation(fields.isolation.as_deref(), path)?,
        instructions: instructions.trim().to_owned(),
    })
}

fn split_frontmatter(source: &str) -> Result<(&str, &str)> {
    let source = source.strip_prefix('\u{feff}').unwrap_or(source);
    let mut lines = source.split_inclusive('\n');
    let first = lines.next().unwrap_or_default();
    if first.trim_end_matches(['\r', '\n']) != "---" {
        bail!("expected `---` at the start of the file");
    }

    let frontmatter_start = first.len();
    let mut offset = frontmatter_start;
    for line in lines {
        let line_without_newline = line.trim_end_matches(['\r', '\n']);
        if line_without_newline.trim() == "---" {
            return Ok((
                &source[frontmatter_start..offset],
                &source[offset + line.len()..],
            ));
        }
        offset += line.len();
    }
    bail!("unterminated frontmatter; expected closing `---`")
}

#[derive(Default)]
struct ParsedFields {
    name: Option<String>,
    description: Option<String>,
    tools: Option<Vec<String>>,
    model: Option<String>,
    isolation: Option<String>,
}

fn parse_frontmatter(frontmatter: &str) -> Result<ParsedFields> {
    let lines = frontmatter.lines().collect::<Vec<_>>();
    let mut fields = ParsedFields::default();
    let mut seen = HashSet::new();
    let mut index = 0;

    while index < lines.len() {
        let line = lines[index];
        index += 1;
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if line.starts_with(char::is_whitespace) {
            // Nested values for unknown keys are intentionally ignored. A
            // `tools` block is consumed together with its parent field below.
            continue;
        }

        let (key, raw_value) = line
            .split_once(':')
            .with_context(|| format!("expected a `key: value` frontmatter entry: {line:?}"))?;
        let key = key.trim();
        if key.is_empty() {
            bail!("frontmatter contains an empty key");
        }

        let recognized = matches!(
            key,
            "name" | "description" | "tools" | "model" | "isolation"
        );
        if recognized && !seen.insert(key.to_owned()) {
            bail!("frontmatter contains duplicate `{key}` fields");
        }

        let value = strip_yaml_comment(raw_value.trim()).trim();
        match key {
            "name" => fields.name = Some(parse_scalar(value)?),
            "description" => {
                if let Some(header) = parse_block_scalar_header(value)? {
                    fields.description = Some(parse_block_scalar(&lines, &mut index, header)?);
                } else {
                    fields.description = Some(parse_scalar(value)?);
                }
            }
            "model" => fields.model = Some(parse_scalar(value)?),
            "isolation" => fields.isolation = Some(parse_scalar(value)?),
            "tools" => {
                if value.is_empty() {
                    let mut tools = Vec::new();
                    while index < lines.len() {
                        let candidate = lines[index];
                        let candidate_trimmed = candidate.trim();
                        if candidate_trimmed.is_empty() || candidate_trimmed.starts_with('#') {
                            index += 1;
                            continue;
                        }
                        if !candidate.starts_with(char::is_whitespace) {
                            break;
                        }
                        let item = candidate_trimmed
                            .strip_prefix('-')
                            .map(str::trim)
                            .with_context(|| {
                                format!("expected a `- tool` item in tools list: {candidate:?}")
                            })?;
                        let item = parse_scalar(strip_yaml_comment(item).trim())?;
                        if !item.is_empty() {
                            tools.push(item);
                        }
                        index += 1;
                    }
                    fields.tools = Some(tools);
                } else {
                    fields.tools = Some(parse_tools(value)?);
                }
            }
            // Unknown top-level keys are ignored, including their values.
            _ => {}
        }
    }

    Ok(fields)
}

fn validate_name(name: &str) -> Result<()> {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        bail!("name must not be empty");
    };
    if !first.is_ascii_lowercase() && !first.is_ascii_digit() {
        bail!("name must start with a lowercase ASCII letter or digit");
    }
    if !chars.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-' || ch == '_') {
        bail!("name may contain only lowercase ASCII letters, digits, `-`, and `_`");
    }
    Ok(())
}

fn parse_tools(value: &str) -> Result<Vec<String>> {
    let value = value.trim();
    let contents = if value.starts_with('[') {
        value
            .strip_suffix(']')
            .with_context(|| format!("unterminated tools list: {value:?}"))?
            .trim()
    } else {
        value
    };
    split_yaml_items(contents)
}

fn split_yaml_items(value: &str) -> Result<Vec<String>> {
    let mut items = Vec::new();
    let mut start = 0;
    let mut quote = None;
    let chars = value.char_indices().collect::<Vec<_>>();
    let mut index = 0;

    while index < chars.len() {
        let (position, ch) = chars[index];
        match quote {
            Some('"') if ch == '\\' => index += 1,
            Some(current) if ch == current => {
                if current == '\'' && chars.get(index + 1).is_some_and(|(_, next)| *next == '\'') {
                    index += 1;
                } else {
                    quote = None;
                }
            }
            None if ch == '\'' || ch == '"' => quote = Some(ch),
            None if ch == ',' => {
                push_tool_item(&mut items, &value[start..position])?;
                start = position + ch.len_utf8();
            }
            _ => {}
        }
        index += 1;
    }
    if quote.is_some() {
        bail!("unterminated quoted tool name in {value:?}");
    }
    push_tool_item(&mut items, &value[start..])?;
    Ok(items)
}

fn push_tool_item(items: &mut Vec<String>, raw: &str) -> Result<()> {
    let item = parse_scalar(strip_yaml_comment(raw.trim()).trim())?;
    if !item.is_empty() {
        items.push(item);
    }
    Ok(())
}

fn parse_scalar(value: &str) -> Result<String> {
    let value = value.trim();
    if value.is_empty() || value == "null" || value == "~" {
        return Ok(String::new());
    }
    if let Some(value) = value.strip_prefix('"') {
        let mut content = String::new();
        let mut chars = value.chars();
        let mut closed = false;
        while let Some(ch) = chars.next() {
            match ch {
                '"' => {
                    if chars.any(|rest| !rest.is_whitespace()) {
                        bail!("unexpected text after quoted scalar: {value:?}");
                    }
                    closed = true;
                    break;
                }
                '\\' => {
                    let escaped = chars.next().with_context(|| {
                        format!("trailing escape in double-quoted scalar: {value:?}")
                    })?;
                    content.push(match escaped {
                        '\\' => '\\',
                        '"' => '"',
                        'n' => '\n',
                        'r' => '\r',
                        't' => '\t',
                        other => {
                            bail!("unsupported escape sequence `\\{other}` in scalar")
                        }
                    });
                }
                other => content.push(other),
            }
        }
        if !closed {
            bail!("unterminated double-quoted scalar: {value:?}");
        }
        return Ok(content);
    }
    if let Some(quoted) = value.strip_prefix('\'') {
        let mut output = String::new();
        let mut chars = quoted.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '\'' {
                if chars.peek() == Some(&'\'') {
                    chars.next();
                    output.push('\'');
                    continue;
                }
                if chars.any(|rest| !rest.is_whitespace()) {
                    bail!("unexpected text after quoted scalar: {value:?}");
                }
                return Ok(output);
            }
            output.push(ch);
        }
        bail!("unterminated single-quoted scalar: {value:?}");
    }
    Ok(value.to_owned())
}

#[derive(Clone, Copy)]
struct BlockScalarHeader {
    folded: bool,
    chomping: Chomping,
    indentation: Option<usize>,
}

#[derive(Clone, Copy)]
enum Chomping {
    Clip,
    Strip,
    Keep,
}

/// Parse the small, useful subset of YAML block-scalar headers used by agent
/// descriptions. Returning `None` means this is an ordinary scalar; a value
/// beginning with `|` or `>` must be a valid block-scalar header.
fn parse_block_scalar_header(value: &str) -> Result<Option<BlockScalarHeader>> {
    let Some(style) = value.chars().next() else {
        return Ok(None);
    };
    if style != '|' && style != '>' {
        return Ok(None);
    }

    let mut chomping = None;
    let mut indentation = None;
    for modifier in value[style.len_utf8()..].chars() {
        match modifier {
            '+' | '-' if chomping.is_none() => {
                chomping = Some(if modifier == '+' {
                    Chomping::Keep
                } else {
                    Chomping::Strip
                });
            }
            '1'..='9' if indentation.is_none() => {
                indentation = Some(modifier.to_digit(10).expect("ASCII digit") as usize);
            }
            _ => bail!("invalid YAML block-scalar header: {value:?}"),
        }
    }

    Ok(Some(BlockScalarHeader {
        folded: style == '>',
        chomping: chomping.unwrap_or(Chomping::Clip),
        indentation,
    }))
}

fn parse_block_scalar(
    lines: &[&str],
    index: &mut usize,
    header: BlockScalarHeader,
) -> Result<String> {
    let start = *index;
    while *index < lines.len() {
        let line = lines[*index];
        if line.trim().is_empty() {
            if line.contains('\t') {
                bail!("tabs are not allowed in YAML block-scalar indentation: {line:?}");
            }
            *index += 1;
            continue;
        }

        let indentation = line.bytes().take_while(|byte| *byte == b' ').count();
        if indentation == 0 {
            if line.starts_with('\t') {
                bail!("tabs are not allowed in YAML block-scalar indentation: {line:?}");
            }
            break;
        }
        *index += 1;
    }

    let raw_lines = &lines[start..*index];
    let content_indentation = match header.indentation {
        Some(indentation) => indentation,
        None => raw_lines
            .iter()
            .find(|line| !line.trim().is_empty())
            .map(|line| line.bytes().take_while(|byte| *byte == b' ').count())
            .unwrap_or(1),
    };

    let mut content_lines = Vec::with_capacity(raw_lines.len());
    for line in raw_lines {
        if line.trim().is_empty() {
            content_lines.push("");
            continue;
        }
        let indentation = line.bytes().take_while(|byte| *byte == b' ').count();
        if indentation < content_indentation {
            bail!(
                "block-scalar line is indented by {indentation} spaces, expected at least {content_indentation}: {line:?}"
            );
        }
        content_lines.push(&line[content_indentation..]);
    }

    let mut value = if header.folded {
        fold_block_lines(&content_lines)
    } else {
        let mut value = String::new();
        for line in &content_lines {
            value.push_str(line);
            value.push('\n');
        }
        value
    };

    match header.chomping {
        Chomping::Keep => {}
        Chomping::Strip => value.truncate(value.trim_end_matches('\n').len()),
        Chomping::Clip => {
            let had_trailing_newline = value.ends_with('\n');
            value.truncate(value.trim_end_matches('\n').len());
            if had_trailing_newline {
                value.push('\n');
            }
        }
    }
    Ok(value)
}

fn fold_block_lines(lines: &[&str]) -> String {
    let mut value = String::new();
    let mut index = 0;

    // Leading empty lines are preserved as line breaks before the first text
    // line. A run of k empty lines between ordinary lines folds to k line
    // breaks (rather than k + 1), while a trailing run keeps all physical
    // line breaks for the chomping indicator to handle below.
    while index < lines.len() && lines[index].is_empty() {
        value.push('\n');
        index += 1;
    }

    while index < lines.len() {
        let current = lines[index];
        value.push_str(current);
        index += 1;

        if index == lines.len() {
            value.push('\n');
            break;
        }

        if lines[index].is_empty() {
            let blank_start = index;
            while index < lines.len() && lines[index].is_empty() {
                index += 1;
            }
            let blank_count = index - blank_start;

            if index == lines.len() {
                for _ in 0..=blank_count {
                    value.push('\n');
                }
                break;
            }

            let next = lines[index];
            let more_indented =
                current.starts_with(char::is_whitespace) || next.starts_with(char::is_whitespace);
            let line_break_count = blank_count + if more_indented { 1 } else { 0 };
            for _ in 0..line_break_count {
                value.push('\n');
            }
            value.push_str(next);
            index += 1;
            continue;
        }

        let next = lines[index];
        if current.starts_with(char::is_whitespace) || next.starts_with(char::is_whitespace) {
            value.push('\n');
        } else {
            value.push(' ');
        }
    }

    value
}

fn strip_yaml_comment(value: &str) -> &str {
    let mut quote = None;
    let chars = value.char_indices().collect::<Vec<_>>();
    let mut index = 0;
    while index < chars.len() {
        let (position, ch) = chars[index];
        match quote {
            Some('"') if ch == '\\' => index += 1,
            Some(current) if ch == current => {
                if current == '\'' && chars.get(index + 1).is_some_and(|(_, next)| *next == '\'') {
                    index += 1;
                } else {
                    quote = None;
                }
            }
            None if ch == '\'' || ch == '"' => quote = Some(ch),
            None if ch == '#'
                && (position == 0 || value[..position].ends_with(char::is_whitespace)) =>
            {
                return &value[..position];
            }
            _ => {}
        }
        index += 1;
    }
    value
}

/// Maximum characters of the parent system prompt spent on the agent catalog.
pub const MAX_SUBAGENT_CATALOG_CHARS: usize = 4_000;

/// Render the configured agents as a compact system-prompt block. The model
/// chooses a subagent by matching these descriptions to the task.
pub fn available_subagents_prompt(definitions: &[SubagentDefinition]) -> String {
    if definitions.is_empty() {
        return String::new();
    }
    let closing = "</available_subagents>";
    let mut output = String::from("<available_subagents>\n");
    let mut truncated = false;
    for definition in definitions {
        let description = one_line(&definition.description, 240);
        let line = format!("- {}: {}\n", definition.id, description);
        if output.len() + line.len() + closing.len() > MAX_SUBAGENT_CATALOG_CHARS {
            truncated = true;
            break;
        }
        output.push_str(&line);
    }
    if truncated {
        output.push_str("- ... more agents; call subagent({action: \"list\"})\n");
    }
    output.push_str(closing);
    output
}

/// Remove the catalog block before a child agent receives the parent prompt.
pub fn strip_subagent_catalog(prompt: &str) -> String {
    let Some(start) = prompt.find("<available_subagents>") else {
        return prompt.to_owned();
    };
    let Some(relative_end) = prompt[start..].find("</available_subagents>") else {
        return prompt.to_owned();
    };
    let end = start + relative_end + "</available_subagents>".len();
    let mut output = String::with_capacity(prompt.len());
    output.push_str(prompt[..start].trim_end());
    output.push_str(prompt[end..].trim_start());
    output
}

fn one_line(text: &str, max_chars: usize) -> String {
    let mut output = String::new();
    for word in text.split_whitespace() {
        if !output.is_empty() {
            output.push(' ');
        }
        output.push_str(word);
    }
    if output.chars().count() > max_chars {
        let mut truncated = output
            .chars()
            .take(max_chars.saturating_sub(1))
            .collect::<String>();
        truncated.push('\u{2026}');
        truncated
    } else {
        output
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_agent(directory: &Path, name: &str, description: &str) -> Result<()> {
        fs::create_dir_all(directory)?;
        fs::write(
            directory.join(format!("{name}.md")),
            format!(
                "---\nname: {name}\ndescription: {description}\ntools: [read]\n---\nInstructions\n"
            ),
        )?;
        Ok(())
    }

    #[test]
    fn builtins_are_available_in_every_scope() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let user = directory.path().join("user");
        let project = directory.path().join("project");
        for scope in [AgentScope::User, AgentScope::Project, AgentScope::Both] {
            let definitions = discover_agents(&user, &project, scope)?;
            assert!(definitions.iter().all(|definition| definition.builtin));
            let mut ids = definitions
                .iter()
                .map(|definition| definition.id.as_str())
                .collect::<Vec<_>>();
            ids.sort_unstable();
            let mut expected = BUILTIN_AGENT_IDS.to_vec();
            expected.sort_unstable();
            assert_eq!(ids, expected);
        }
        Ok(())
    }

    #[test]
    fn user_and_project_definitions_override_builtins() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let user = directory.path().join("user");
        let project = directory.path().join("project");
        write_agent(&user, "worker", "user worker")?;
        write_agent(&project, "worker", "project worker")?;

        let definitions = discover_agents(&user, &project, AgentScope::Both)?;
        let worker = definitions
            .iter()
            .find(|definition| definition.id == "worker")
            .expect("worker definition");
        assert_eq!(worker.description, "project worker");
        assert!(!worker.builtin);

        let definitions = discover_agents(&user, &project, AgentScope::User)?;
        let worker = definitions
            .iter()
            .find(|definition| definition.id == "worker")
            .expect("worker definition");
        assert_eq!(worker.description, "user worker");
        assert!(!worker.builtin);
        Ok(())
    }

    #[test]
    fn model_resolution_prefers_definition_role_global_parent() {
        let models = SubagentModels {
            model: Some(SubagentRoleModel {
                model: "global/model".to_owned(),
                source: SubagentModelSource::User,
            }),
            roles: BTreeMap::from([(
                "worker".to_owned(),
                SubagentRoleModel {
                    model: "role/model".to_owned(),
                    source: SubagentModelSource::Project,
                },
            )]),
        };

        assert_eq!(
            models.resolve("worker", Some("definition/model"), "parent/model"),
            ResolvedSubagentModel {
                model: "definition/model".to_owned(),
                source: SubagentModelSource::Definition,
            }
        );
        assert_eq!(
            models.resolve("worker", None, "parent/model"),
            ResolvedSubagentModel {
                model: "role/model".to_owned(),
                source: SubagentModelSource::Project,
            }
        );
        assert_eq!(
            models.resolve("reviewer", None, "parent/model"),
            ResolvedSubagentModel {
                model: "global/model".to_owned(),
                source: SubagentModelSource::User,
            }
        );
        assert_eq!(
            SubagentModels::default().resolve("worker", None, "parent/model"),
            ResolvedSubagentModel {
                model: "parent/model".to_owned(),
                source: SubagentModelSource::Parent,
            }
        );
        assert_eq!(
            SubagentModels::default().resolve("worker", Some("inherit"), "parent/model"),
            ResolvedSubagentModel {
                model: "parent/model".to_owned(),
                source: SubagentModelSource::Parent,
            }
        );
    }
    #[test]
    fn isolation_none_requires_read_only_tools() {
        let mut definition = builtin_agents().pop().expect("a built-in");
        definition.isolation = SubagentIsolation::None;
        assert!(validate_definition_isolation(&definition).is_ok());
        definition.tools.push("write".to_owned());
        assert!(validate_definition_isolation(&definition).is_err());
        definition.tools = Vec::new();
        assert!(validate_definition_isolation(&definition).is_err());
    }

    #[test]
    fn parses_isolation_none() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let user = directory.path().join("user");
        write_agent(&user, "reader", "Read-only")?;
        fs::write(
            user.join("reader.md"),
            "---\nname: reader\ndescription: Read-only\ntools: [read]\nisolation: none\n---\nRead.\n",
        )?;
        let definitions =
            discover_agents(&user, directory.path().join("project"), AgentScope::User)?;
        let reader = definitions
            .iter()
            .find(|definition| definition.id == "reader")
            .expect("reader");
        assert_eq!(reader.isolation, SubagentIsolation::None);
        Ok(())
    }

    #[test]
    fn catalog_lists_builtins_one_line_each() {
        let catalog = available_subagents_prompt(&builtin_agents());
        assert!(catalog.starts_with("<available_subagents>"));
        assert!(catalog.ends_with("</available_subagents>"));
        assert!(catalog.contains("- worker: Use for a scoped implementation"));
        assert!(catalog.contains("- reviewer: Use to review"));
        assert_eq!(catalog.lines().count(), 6);
    }

    #[test]
    fn catalog_collapses_multiline_descriptions_and_respects_budget() {
        let definitions = (0..20)
            .map(|index| SubagentDefinition {
                id: format!("agent-{index}"),
                name: format!("agent-{index}"),
                builtin: false,
                description: format!("first line\nsecond line {}", "x".repeat(400)),
                tools: Vec::new(),
                model: None,
                isolation: SubagentIsolation::Worktree,
                instructions: String::new(),
            })
            .collect::<Vec<_>>();
        let catalog = available_subagents_prompt(&definitions);
        assert!(catalog.chars().count() <= MAX_SUBAGENT_CATALOG_CHARS);
        assert!(catalog.contains("more agents"));
        assert!(catalog.contains("- agent-0: first line second line"));
    }

    #[test]
    fn strip_removes_only_the_catalog_block() {
        let prompt = "base prompt\n\n<available_subagents>\n- worker: do work\n</available_subagents>\n\ntail instructions";
        let stripped = strip_subagent_catalog(prompt);
        assert!(stripped.contains("base prompt"));
        assert!(stripped.contains("tail instructions"));
        assert!(!stripped.contains("available_subagents"));
    }
}
