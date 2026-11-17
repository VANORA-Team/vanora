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

/// A subagent definition parsed from one Markdown file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubagentDefinition {
    /// Stable identifier. Currently this is the validated frontmatter `name`.
    pub id: String,
    pub name: String,
    pub description: String,
    /// Tool names explicitly listed by the definition.
    pub tools: Vec<String>,
    /// Optional provider model selector.
    pub model: Option<String>,
    /// Instructions from the Markdown body after the frontmatter.
    pub instructions: String,
}

/// Read Markdown subagent definitions from the explicitly supplied directories.
///
/// Files are non-recursively discovered by the `.md` extension and returned in
/// ID order. In [`AgentScope::Both`], project definitions replace user
/// definitions with the same ID. Duplicate IDs within either individual scope
/// are errors.
pub fn discover_agents(
    user_dir: impl AsRef<Path>,
    project_dir: impl AsRef<Path>,
    scope: AgentScope,
) -> Result<Vec<SubagentDefinition>> {
    let user_dir = user_dir.as_ref();
    let project_dir = project_dir.as_ref();
    let mut definitions = BTreeMap::new();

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
        description,
        tools: fields.tools.unwrap_or_default(),
        model: fields.model.filter(|model| !model.trim().is_empty()),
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

        let recognized = matches!(key, "name" | "description" | "tools" | "model");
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
