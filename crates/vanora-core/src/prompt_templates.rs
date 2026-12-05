//! Markdown prompt commands shared by headless frontends.

use std::{
    borrow::Cow,
    collections::HashMap,
    fs,
    io::{ErrorKind, Read},
    path::{Path, PathBuf, absolute},
    sync::LazyLock,
};

use anyhow::{Result, ensure};
use indexmap::IndexMap;
use regex::{Captures, Regex};
use serde::Serialize;
use yaml_rust2::{Event, Yaml, YamlLoader, parser::Parser};

const MAX_TEMPLATE_BYTES: u64 = 1024 * 1024;
const MAX_EXPANDED_BYTES: usize = 24 * 1024 * 1024;
const MAX_METADATA_COST: usize = 8 * 1024 * 1024;
const MAX_METADATA_DEPTH: usize = 64;

static PLACEHOLDER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\$\{([0-9]+|ARGUMENTS|@):-([^}]*)\}|\$\{@:([0-9]+)(?::([0-9]+))?\}|\$(ARGUMENTS|@|[0-9]+)")
        .expect("valid prompt template placeholder pattern")
});

/// Where a template was selected.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PromptTemplateScope {
    Project,
    User,
    Temporary,
}

/// Metadata for a command without its Markdown body.
#[derive(Clone, Debug)]
pub struct PromptTemplateCommand {
    pub name: String,
    pub description: String,
    pub argument_hint: Option<String>,
    pub path: PathBuf,
    pub scope: PromptTemplateScope,
    pub source: &'static str,
}

#[derive(Clone, Debug)]
struct PromptTemplate {
    command: PromptTemplateCommand,
    content: String,
}

/// A snapshot of available prompt commands, in resolution order.
#[derive(Clone, Debug, Default)]
pub struct PromptTemplates {
    templates: IndexMap<String, PromptTemplate>,
}

impl PromptTemplates {
    /// Discover templates in Pi's precedence order: the selected user
    /// directory, the workspace's .vanora/prompts directory, then explicit
    /// paths.
    pub fn discover(
        workspace: Option<&Path>,
        user_dir: Option<&Path>,
        explicit_paths: &[PathBuf],
    ) -> Self {
        let project_dir = workspace.and_then(|workspace| {
            let workspace = workspace.canonicalize().ok()?;
            let directory = workspace.join(".vanora/prompts").canonicalize().ok()?;
            directory.starts_with(&workspace).then_some(directory)
        });
        Self::load(project_dir.as_deref(), user_dir, explicit_paths)
    }

    /// Load the user directory, the project directory, then explicit paths in
    /// Pi's precedence order. The first successfully loaded template of a
    /// given name wins.
    pub fn load(
        project_dir: Option<&Path>,
        user_dir: Option<&Path>,
        explicit_paths: &[PathBuf],
    ) -> Self {
        let mut catalog = Self::default();
        if let Some(directory) = user_dir {
            catalog.load_directory(directory, PromptTemplateScope::User, "auto");
        }
        if let Some(directory) = project_dir {
            catalog.load_directory(directory, PromptTemplateScope::Project, "auto");
        }
        for path in explicit_paths {
            let result = fs::metadata(path).and_then(|metadata| {
                let path = absolute(path)?;
                if metadata.is_dir() {
                    catalog.load_directory(&path, PromptTemplateScope::Temporary, "local");
                } else if metadata.is_file() {
                    catalog.load_file(&path, PromptTemplateScope::Temporary, "local", None);
                }
                Ok(())
            });
            if let Err(error) = result {
                log::warn!(
                    "vanora: could not inspect prompt template {}: {error}",
                    path.display()
                );
            }
        }
        catalog
    }

    /// List commands using the same catalog that handles input.
    pub fn commands(&self) -> impl Iterator<Item = &PromptTemplateCommand> {
        self.templates.values().map(|template| &template.command)
    }

    /// Expand an invocation once. Unknown commands and ordinary input pass through.
    pub fn expand(&self, input: String) -> Result<String> {
        let Some(invocation) = input.strip_prefix('/') else {
            return Ok(input);
        };
        let (name, arguments) = invocation.split_at(argument_end(invocation));
        let Some(template) = self.templates.get(name) else {
            return Ok(input);
        };

        let mut expanded = String::with_capacity(template.content.len());
        let mut arguments_parsed = None;
        let mut offset = 0;
        for captures in PLACEHOLDER.captures_iter(&template.content) {
            let placeholder = captures.get(0).expect("capture always includes the match");
            write_expanded(
                &mut expanded,
                &template.content[offset..placeholder.start()],
            )?;
            let args = arguments_parsed.get_or_insert_with(|| parse_command_args(arguments));
            write_substitution(&mut expanded, &captures, args)?;
            offset = placeholder.end();
        }
        write_expanded(&mut expanded, &template.content[offset..])?;
        Ok(expanded)
    }

    fn load_directory(
        &mut self,
        directory: &Path,
        scope: PromptTemplateScope,
        source: &'static str,
    ) {
        let result = absolute(directory).and_then(|directory| {
            let root = directory.canonicalize()?;
            let mut files = fs::read_dir(&root)?
                .filter_map(|entry| match entry {
                    Ok(entry) => Some(entry.file_name()),
                    Err(error) => {
                        log::warn!(
                            "vanora: could not read a prompt template path in {}: {error}",
                            directory.display()
                        );
                        None
                    }
                })
                .collect::<Vec<_>>();
            files.sort_unstable();
            for file in files {
                self.load_file(&directory.join(file), scope, source, Some(&root));
            }
            Ok(())
        });
        if let Err(error) = result
            && error.kind() != ErrorKind::NotFound
        {
            log::warn!(
                "vanora: could not read prompt templates in {}: {error}",
                directory.display()
            );
        }
    }

    fn load_file(
        &mut self,
        path: &Path,
        scope: PromptTemplateScope,
        source: &'static str,
        directory: Option<&Path>,
    ) {
        let Some(name) = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_suffix(".md"))
            .filter(|name| !name.is_empty())
        else {
            return;
        };
        if self.templates.contains_key(name) {
            return;
        }
        match read_template(path, name, scope, source, directory) {
            Ok(Some(template)) => {
                self.templates.insert(name.to_owned(), template);
            }
            Ok(None) => {}
            Err(error) => {
                log::warn!(
                    "vanora: could not load prompt template {}: {error:#}",
                    path.display()
                );
            }
        }
    }
}

fn read_template(
    path: &Path,
    name: &str,
    scope: PromptTemplateScope,
    source: &'static str,
    directory: Option<&Path>,
) -> Result<Option<PromptTemplate>> {
    let target = match path.canonicalize() {
        Ok(target) => target,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if directory.is_some_and(|directory| !target.starts_with(directory)) {
        return Ok(None);
    }
    let metadata = target.metadata()?;
    if !metadata.is_file() {
        return Ok(None);
    }
    ensure!(
        metadata.len() <= MAX_TEMPLATE_BYTES,
        "template exceeds the 1 MiB file limit"
    );

    let mut text = String::new();
    fs::File::open(&target)?
        .take(MAX_TEMPLATE_BYTES + 1)
        .read_to_string(&mut text)?;
    ensure!(
        text.len() as u64 <= MAX_TEMPLATE_BYTES,
        "template exceeds the 1 MiB file limit"
    );
    let (metadata, content) = parse_markdown_resource(&text)?;
    let description = frontmatter_string(&metadata, "description")
        .map_or_else(|| fallback_description(&content), str::to_owned);
    let argument_hint = frontmatter_string(&metadata, "argument-hint").map(str::to_owned);
    Ok(Some(PromptTemplate {
        command: PromptTemplateCommand {
            name: name.to_owned(),
            description,
            argument_hint,
            path: path.to_path_buf(),
            scope,
            source,
        },
        content,
    }))
}

/// Parse bounded YAML metadata and normalize a Markdown resource body.
pub(crate) fn parse_markdown_resource(text: &str) -> Result<(Yaml, String)> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    if let Some((header, body)) = split_frontmatter(&text) {
        return Ok((
            read_frontmatter(header)?,
            body.trim_matches(command_whitespace).to_owned(),
        ));
    }
    Ok((Yaml::Null, text))
}

fn split_frontmatter(text: &str) -> Option<(&str, &str)> {
    let rest = text.strip_prefix("---\n")?;
    let mut offset = 0;
    for line in rest.split_inclusive('\n') {
        if line.trim_end_matches('\n') == "---" {
            return Some((&rest[..offset], &rest[offset + line.len()..]));
        }
        offset += line.len();
    }
    None
}

fn read_frontmatter(source: &str) -> Result<Yaml> {
    // The YAML loader clones anchored values and their aliases. Account for
    // those copies before constructing the tree so metadata stays bounded.
    let mut parser = Parser::new_from_str(source);
    let mut budget = MAX_METADATA_COST;
    let mut containers = vec![(0, 0, 0)];
    let mut anchors = HashMap::new();
    const NODE_COST: usize = 64;
    loop {
        let (event, _) = parser.next_token()?;
        let (anchor, cost, depth, new_cost) = match event {
            Event::MappingStart(anchor, _) | Event::SequenceStart(anchor, _) => {
                ensure!(
                    containers.len() <= MAX_METADATA_DEPTH,
                    "YAML frontmatter is nested too deeply"
                );
                budget = consume_metadata_budget(budget, NODE_COST)?;
                containers.push((anchor, NODE_COST, 1));
                continue;
            }
            Event::MappingEnd | Event::SequenceEnd => {
                let (anchor, cost, depth) =
                    containers.pop().expect("YAML parser balances collections");
                (anchor, cost, depth, 0)
            }
            Event::Scalar(value, _, anchor, _) => {
                let cost = NODE_COST + value.len();
                (anchor, cost, 0, cost)
            }
            Event::Alias(anchor) => {
                let (cost, depth) = anchors.get(&anchor).copied().unwrap_or((NODE_COST, 0));
                (0, cost, depth, cost)
            }
            Event::StreamEnd => break,
            _ => continue,
        };
        ensure!(
            depth <= MAX_METADATA_DEPTH,
            "YAML frontmatter is nested too deeply"
        );
        budget = consume_metadata_budget(budget, new_cost)?;
        if anchor != 0 {
            budget = consume_metadata_budget(budget, cost)?;
            anchors.insert(anchor, (cost, depth));
        }
        let (_, parent_cost, parent_depth) = containers.last_mut().expect("root YAML frame");
        *parent_cost += cost;
        *parent_depth = (*parent_depth).max(depth + 1);
    }
    let mut documents = YamlLoader::load_from_str(source)?;
    ensure!(
        documents.len() <= 1,
        "expected one YAML frontmatter document"
    );
    Ok(documents.pop().unwrap_or(Yaml::Null))
}

fn consume_metadata_budget(remaining: usize, cost: usize) -> Result<usize> {
    remaining
        .checked_sub(cost)
        .ok_or_else(|| anyhow::anyhow!("YAML frontmatter exceeds the metadata expansion limit"))
}

fn frontmatter_string<'a>(metadata: &'a Yaml, key: &str) -> Option<&'a str> {
    metadata[key].as_str().filter(|value| !value.is_empty())
}

fn fallback_description(content: &str) -> String {
    let first_line = content
        .lines()
        .find(|line| !line.trim_matches(command_whitespace).is_empty())
        .unwrap_or_default();
    let mut units = 0;
    for (offset, character) in first_line.char_indices() {
        units += character.len_utf16();
        if units > 60 {
            return format!("{}...", &first_line[..offset]);
        }
    }
    first_line.to_owned()
}

fn command_whitespace(character: char) -> bool {
    // Match the whitespace set of the Pi command parser's JavaScript regex.
    character == '\u{feff}' || (character.is_whitespace() && character != '\u{0085}')
}

fn argument_end(text: &str) -> usize {
    text.find(command_whitespace).unwrap_or(text.len())
}

fn parse_command_args(mut text: &str) -> Vec<Cow<'_, str>> {
    let mut args = Vec::new();
    loop {
        text = text.trim_start_matches(command_whitespace);
        let Some(first) = text.chars().next() else {
            return args;
        };
        if matches!(first, '\'' | '"')
            && let Some((mut value, rest)) = read_quoted_argument(&text[1..], first)
        {
            let (suffix, rest) = rest.split_at(argument_end(rest));
            if !suffix.is_empty() {
                value.to_mut().push_str(suffix);
            }
            args.push(value);
            text = rest;
        } else {
            let (value, rest) = text.split_at(argument_end(text));
            args.push(Cow::Borrowed(value));
            text = rest;
        }
    }
}

fn read_quoted_argument(text: &str, quote: char) -> Option<(Cow<'_, str>, &str)> {
    let mut chars = text.char_indices();
    let mut value = String::new();
    let mut unescaped_start = 0;
    while let Some((index, character)) = chars.next() {
        if character == quote {
            let argument = if unescaped_start == 0 {
                Cow::Borrowed(&text[..index])
            } else {
                value.push_str(&text[unescaped_start..index]);
                Cow::Owned(value)
            };
            return Some((argument, chars.as_str()));
        }
        if character == '\\' && chars.as_str().starts_with(quote) {
            value.push_str(&text[unescaped_start..index]);
            value.push(quote);
            chars.next();
            unescaped_start = index + 2;
        }
    }
    None
}

fn selected_arguments<'a, 'input>(
    target: &str,
    args: &'a [Cow<'input, str>],
) -> &'a [Cow<'input, str>] {
    if matches!(target, "ARGUMENTS" | "@") {
        return args;
    }
    target
        .parse::<usize>()
        .ok()
        .and_then(|index| index.checked_sub(1))
        .and_then(|index| args.get(index))
        .map(std::slice::from_ref)
        .unwrap_or_default()
}

fn write_substitution(
    output: &mut String,
    captures: &Captures<'_>,
    args: &[Cow<'_, str>],
) -> Result<()> {
    let selected = if let Some(target) = captures.get(1) {
        let selected = selected_arguments(target.as_str(), args);
        if selected.is_empty() || matches!(selected, [value] if value.is_empty()) {
            return write_expanded(output, &captures[2]);
        }
        selected
    } else if let Some(start) = captures.get(3) {
        let start = start
            .as_str()
            .parse::<usize>()
            .unwrap_or(usize::MAX)
            .saturating_sub(1);
        let end = captures.get(4).map_or(args.len(), |length| {
            start
                .saturating_add(length.as_str().parse().unwrap_or(usize::MAX))
                .min(args.len())
        });
        args.get(start..end).unwrap_or_default()
    } else {
        selected_arguments(&captures[5], args)
    };
    for (index, value) in selected.iter().enumerate() {
        if index != 0 {
            write_expanded(output, " ")?;
        }
        write_expanded(output, value)?;
    }
    Ok(())
}

fn write_expanded(output: &mut String, value: &str) -> Result<()> {
    ensure!(
        value.len() <= MAX_EXPANDED_BYTES - output.len(),
        "expanded prompt template exceeds the 24 MiB limit"
    );
    output.push_str(value);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_pi_quoting_and_literal_backslashes() {
        let cases = [
            (
                r#" "say \"hi\"" 'it\'s here' can't C:\dir\file "" tail "#,
                vec![
                    "say \"hi\"",
                    "it's here",
                    "can't",
                    r"C:\dir\file",
                    "",
                    "tail",
                ],
            ),
            (r#"say "hello world"#, vec!["say", "\"hello", "world"]),
            (
                r#"'first part'suffix "abc\""#,
                vec!["first partsuffix", r#""abc\""#],
            ),
            (
                "\"new\nline\" 日本語\u{feff}café\u{0085}🎉",
                vec!["new\nline", "日本語", "café\u{0085}🎉"],
            ),
        ];
        for (input, expected) in cases {
            let args = parse_command_args(input);
            assert_eq!(
                args.iter().map(|arg| arg.as_ref()).collect::<Vec<_>>(),
                expected
            );
        }
    }

    #[test]
    fn expands_placeholders_once_and_keeps_unrecognized_commands_literal() -> Result<()> {
        let directory = tempfile::tempdir()?;
        fs::write(
            directory.path().join("review.md"),
            "${1:-fallback $2}|$2|${@:2:2}|${@:0}|${@:1:0}|$ARGUMENTS|$@|$100|${@:-none}|$UNKNOWN",
        )?;
        fs::write(directory.path().join("plain.md"), "/review argument\n")?;
        let catalog = PromptTemplates::load(Some(directory.path()), None, &[]);
        assert_eq!(
            catalog.expand("/review\n\"\" 'literal $1' extra".to_owned())?,
            "fallback $2|literal $1|literal $1 extra| literal $1 extra|| literal $1 extra| literal $1 extra|| literal $1 extra|$UNKNOWN",
        );
        assert_eq!(
            catalog.expand("/review \"\"".to_owned())?,
            "fallback $2||||||||none|$UNKNOWN",
        );
        assert_eq!(catalog.expand("/plain".to_owned())?, "/review argument\n");
        for input in ["/unknown", " /review", "//review", "review", "/"] {
            assert_eq!(catalog.expand(input.to_owned())?, input);
        }
        Ok(())
    }

    #[test]
    fn discovers_templates_in_precedence_order_with_yaml_metadata() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let workspace = directory.path().join("workspace");
        let project = workspace.join(".vanora/prompts");
        let user = directory.path().join("user");
        let explicit = directory.path().join("explicit");
        for root in [&project, &user, &explicit] {
            fs::create_dir_all(root)?;
        }
        fs::create_dir(project.join("nested"))?;
        fs::write(project.join("nested/ignored.md"), "nested")?;
        fs::write(project.join("ignored.txt"), "ignored")?;
        fs::write(
            project.join("review.md"),
            "\u{feff}---\r\ndescription: >-\r\n  Review changes\r\n  in this project.\r\nargument-hint: '[focus]'\r\n---\r\n\r\nInspect 👋 $1.\r\n",
        )?;
        fs::write(project.join("build.md"), "project build")?;
        fs::write(
            project.join("malformed.md"),
            "---\ndescription: Broken: not YAML\n---\nunavailable",
        )?;
        fs::write(user.join("build.md"), "user build")?;
        fs::write(user.join("personal.md"), "  \r\npersonal command\r\n")?;
        fs::write(explicit.join("build.md"), "explicit build")?;
        fs::write(explicit.join("lint.md"), "explicit lint")?;

        let catalog = PromptTemplates::discover(Some(&workspace), Some(&user), &[explicit]);
        assert_eq!(
            catalog
                .commands()
                .map(|command| command.name.as_str())
                .collect::<Vec<_>>(),
            ["build", "personal", "review", "lint"]
        );
        assert_eq!(
            catalog.expand("/review correctness".to_owned())?,
            "Inspect 👋 correctness."
        );
        assert_eq!(catalog.expand("/build".to_owned())?, "user build");
        assert_eq!(
            catalog.expand("/personal".to_owned())?,
            "  \npersonal command\n"
        );

        let commands = catalog.commands().collect::<Vec<_>>();
        let review = commands[2];
        assert_eq!(review.scope, PromptTemplateScope::Project);
        assert_eq!(review.source, "auto");
        assert_eq!(review.description, "Review changes in this project.");
        assert_eq!(review.argument_hint.as_deref(), Some("[focus]"));
        assert_eq!(review.path.file_name().unwrap(), "review.md");
        assert!(review.path.is_absolute());
        assert_eq!(commands[0].scope, PromptTemplateScope::User);
        assert_eq!(commands[0].source, "auto");
        assert_eq!(commands[1].scope, PromptTemplateScope::User);
        assert_eq!(commands[1].description, "personal command");
        assert_eq!(commands[3].scope, PromptTemplateScope::Temporary);
        assert_eq!(commands[3].source, "local");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn confines_automatically_discovered_templates_to_their_directory() -> Result<()> {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir()?;
        let workspace = directory.path().join("workspace");
        let project = workspace.join(".vanora/prompts");
        let foreign = directory.path().join("foreign");
        let outside = foreign.join("outside.md");
        fs::create_dir_all(workspace.join(".vanora"))?;
        fs::create_dir(&foreign)?;
        fs::write(&outside, "outside configured directories")?;
        symlink(&foreign, &project)?;

        let catalog = PromptTemplates::discover(Some(&workspace), None, &[]);
        assert_eq!(catalog.commands().count(), 0);
        fs::remove_file(&project)?;
        fs::create_dir(&project)?;
        fs::write(project.join("inside.md"), "inside the project")?;
        symlink(project.join("inside.md"), project.join("alias.md"))?;
        symlink(&outside, project.join("escape.md"))?;

        let catalog = PromptTemplates::discover(Some(&workspace), None, &[outside]);
        assert_eq!(
            catalog
                .commands()
                .map(|command| command.name.as_str())
                .collect::<Vec<_>>(),
            ["alias", "inside", "outside"]
        );
        assert_eq!(catalog.expand("/alias".to_owned())?, "inside the project");
        assert_eq!(catalog.expand("/escape".to_owned())?, "/escape");
        Ok(())
    }

    #[test]
    fn rejects_oversized_expansions_without_limiting_plain_input() -> Result<()> {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("repeat.md"), "$@".repeat(25))?;
        let catalog = PromptTemplates::load(Some(directory.path()), None, &[]);
        let argument = "x".repeat(1024 * 1024);
        let error = catalog.expand(format!("/repeat {argument}")).unwrap_err();
        assert!(error.to_string().contains("24 MiB"));
        let unmatched = format!("/unknown {argument}");
        assert_eq!(catalog.expand(unmatched.clone())?, unmatched);
        Ok(())
    }
}
