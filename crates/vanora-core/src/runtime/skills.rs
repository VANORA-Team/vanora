//! Markdown skills discovered from the workspace and configured directories.

use std::{
    collections::HashSet,
    fmt::Write as _,
    fs::File,
    io::Read as _,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use anyhow::{Context, Result, ensure};
use ignore::WalkBuilder;
use indexmap::{IndexMap, map::Entry};

use crate::runtime::{PromptTemplateScope, prompt_templates::parse_markdown_resource};

const SKILL_FILE: &str = "SKILL.md";
const MAX_SKILL_BYTES: u64 = 1024 * 1024;
const MAX_EXPANDED_PROMPT_BYTES: usize = 24 * 1024 * 1024;

/// Metadata for one configured Markdown skill.
#[derive(Clone, Debug)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub path: PathBuf,
    pub scope: PromptTemplateScope,
    pub source: &'static str,
    pub disable_model_invocation: bool,
    body: String,
    bundle_root: Option<PathBuf>,
}

/// The skills loaded for a session, in discovery order.
#[derive(Clone, Debug, Default)]
pub struct SkillCatalog {
    skills: IndexMap<String, Skill>,
}

impl SkillCatalog {
    /// Discover user, workspace, and explicit paths in Pi's precedence order.
    /// The first skill of a given name wins.
    pub fn discover(
        workspace: Option<&Path>,
        user_dirs: &[PathBuf],
        explicit_paths: &[PathBuf],
    ) -> Self {
        let mut loader = SkillLoader::default();
        for path in user_dirs {
            if let Ok(root) = path.canonicalize()
                && root.is_dir()
            {
                loader.load_directory(&root, PromptTemplateScope::User, "auto");
            }
        }
        if let Some(workspace) = workspace.and_then(|path| path.canonicalize().ok()) {
            for relative in [".vanora/skills", ".agents/skills"] {
                if let Ok(root) = workspace.join(relative).canonicalize()
                    && root.starts_with(&workspace)
                    && root.is_dir()
                {
                    loader.load_directory(&root, PromptTemplateScope::Project, "auto");
                }
            }
        }
        for path in explicit_paths {
            match path.canonicalize() {
                Ok(root) if root.is_dir() => {
                    loader.load_directory(&root, PromptTemplateScope::Temporary, "local");
                }
                Ok(file) if file.is_file() && is_markdown(path) => {
                    loader.load_file(path, file, PromptTemplateScope::Temporary, "local", None)
                }
                Ok(_) => log::info!(
                    "vanora: skill path is not a Markdown file: {}",
                    path.display()
                ),
                Err(error) => log::warn!(
                    "vanora: could not resolve skill path {}: {error}",
                    path.display()
                ),
            }
        }
        loader.catalog
    }

    /// Iterate over both automatically announced and manually invoked skills.
    pub fn iter(&self) -> impl Iterator<Item = &Skill> {
        self.skills.values()
    }

    pub(crate) fn expand(&self, input: String) -> Result<String> {
        let Some(invocation) = input.strip_prefix("/skill:") else {
            return Ok(input);
        };
        let (name, args) = invocation.split_once(' ').unwrap_or((invocation, ""));
        let Some(skill) = self.skills.get(name) else {
            return Ok(input);
        };
        let args = args.trim();
        let base = skill.path.parent().expect("skill path has a parent");
        let mut expanded = format!(
            "<skill name=\"{}\" location=\"{}\">\nReferences are relative to {}.\n\n{}\n</skill>",
            escape_xml(&skill.name),
            escape_xml(&usable_path(&skill.path)),
            usable_path(base),
            skill.body,
        );
        if !args.is_empty() {
            ensure!(
                expanded.len() + 2 + args.len() <= MAX_EXPANDED_PROMPT_BYTES,
                "Expanded skill prompt exceeds 24 MiB",
            );
            expanded.push_str("\n\n");
            expanded.push_str(args);
        }
        Ok(expanded)
    }

    pub(crate) fn append_to_system_prompt(&self, prompt: &mut String) {
        let mut skills = self
            .iter()
            .filter(|skill| !skill.disable_model_invocation)
            .peekable();
        if skills.peek().is_none() {
            return;
        }
        prompt.push_str(concat!(
            "\n\nThe following skills provide specialized instructions for specific tasks.\n",
            "The read tool can also load configured skill files and their bundled references.\n",
            "Use the read tool to load a skill's file when the task matches its description.\n",
            "Resolve relative paths against the skill's directory. Use absolute paths in tool calls.\n\n",
            "<available_skills>\n",
        ));
        for skill in skills {
            writeln!(
                prompt,
                "  <skill>\n    <name>{}</name>\n    <description>{}</description>\n    <location>{}</location>\n  </skill>",
                escape_xml(&skill.name),
                escape_xml(&skill.description),
                escape_xml(&usable_path(&skill.path)),
            )
            .expect("writing to a string cannot fail");
        }
        prompt.push_str("</available_skills>");
    }

    /// Select a root for the existing canonical containment check in the read tool.
    pub(crate) fn read_root(&self, input: &Path) -> Option<&Path> {
        if !input.is_absolute() {
            return None;
        }
        let input = dunce::simplified(input);
        self.iter()
            .filter_map(|skill| match &skill.bundle_root {
                Some(root) if input.starts_with(dunce::simplified(root)) => Some(root.as_path()),
                _ if input == dunce::simplified(&skill.path) => skill.path.parent(),
                _ => None,
            })
            .max_by_key(|root| root.components().count())
    }
}

/// `path` as shells and other programs take it. Few of them accept the `\\?\`
/// prefix that Windows gives a resolved path, or a `/` after it.
fn usable_path(path: &Path) -> std::borrow::Cow<'_, str> {
    dunce::simplified(path).to_string_lossy()
}

#[derive(Default)]
struct SkillLoader {
    catalog: SkillCatalog,
    seen_paths: HashSet<PathBuf>,
}

impl SkillLoader {
    fn load_directory(&mut self, root: &Path, scope: PromptTemplateScope, source: &'static str) {
        let bundles = Arc::new(Mutex::new(HashSet::<PathBuf>::new()));
        let filter_bundles = Arc::clone(&bundles);
        let scan_root = root.to_path_buf();
        let walker = WalkBuilder::new(root)
            .parents(false)
            .git_global(false)
            .git_exclude(false)
            .require_git(false)
            .add_custom_ignore_filename(".fdignore")
            .follow_links(true)
            .sort_by_file_name(|a, b| (a != SKILL_FILE, a).cmp(&(b != SKILL_FILE, b)))
            .filter_entry(move |entry| {
                let path = entry.path();
                entry.file_name() != "node_modules"
                    && !path.parent().is_some_and(|parent| {
                        filter_bundles
                            .lock()
                            .expect("serial walker")
                            .contains(parent)
                    })
                    && (!entry.path_is_symlink()
                        || path
                            .canonicalize()
                            .is_ok_and(|target| target.starts_with(&scan_root)))
            })
            .build();

        for entry in walker.filter_map(|entry| entry.ok()) {
            if !entry.file_type().is_some_and(|kind| kind.is_file()) {
                continue;
            }
            let declared = entry.file_name() == SKILL_FILE;
            if !declared && (entry.depth() != 1 || !is_markdown(entry.path())) {
                continue;
            }
            let path = entry.path();
            let Ok(file) = path.canonicalize() else {
                continue;
            };
            if !file.starts_with(root) {
                continue;
            }
            let bundle_root = if declared {
                // SKILL.md is visited ahead of all siblings. Prune the rest
                // of this directory even if its manifest fails validation.
                let parent = path.parent().expect("walked file has a parent");
                bundles
                    .lock()
                    .expect("serial walker")
                    .insert(parent.to_path_buf());
                parent
                    .canonicalize()
                    .ok()
                    .filter(|parent| file.starts_with(parent))
            } else {
                None
            };
            self.load_file(path, file, scope, source, bundle_root);
        }
    }

    fn load_file(
        &mut self,
        path: &Path,
        file: PathBuf,
        scope: PromptTemplateScope,
        source: &'static str,
        bundle_root: Option<PathBuf>,
    ) {
        if self.seen_paths.contains(&file) {
            return;
        }
        let skill = match read_skill(path, &file, scope, source, bundle_root) {
            Ok(Some(skill)) => skill,
            Ok(None) => return,
            Err(error) => {
                log::warn!("vanora: could not load skill {}: {error:#}", path.display());
                return;
            }
        };
        match self.catalog.skills.entry(skill.name.clone()) {
            Entry::Vacant(slot) => {
                self.seen_paths.insert(file);
                slot.insert(skill);
            }
            Entry::Occupied(existing) => log::warn!(
                "vanora: skill '{}' from {} is already defined by {}",
                skill.name,
                path.display(),
                existing.get().path.display(),
            ),
        }
    }
}

fn read_skill(
    path: &Path,
    file: &Path,
    scope: PromptTemplateScope,
    source: &'static str,
    bundle_root: Option<PathBuf>,
) -> Result<Option<Skill>> {
    ensure!(file.to_str().is_some(), "skill paths must be valid UTF-8");
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Ok(None);
    }
    ensure!(
        metadata.len() <= MAX_SKILL_BYTES,
        "skill file exceeds 1 MiB"
    );
    let mut text = String::new();
    File::open(file)?
        .take(MAX_SKILL_BYTES + 1)
        .read_to_string(&mut text)?;
    ensure!(
        text.len() as u64 <= MAX_SKILL_BYTES,
        "skill file exceeds 1 MiB"
    );
    let declared = path.file_name().is_some_and(|name| name == SKILL_FILE);
    let (metadata, body) = match parse_markdown_resource(&text) {
        Ok(resource) => resource,
        Err(_) if !declared => return Ok(None),
        Err(error) => return Err(error).context("parse skill frontmatter"),
    };
    let Some(description) = metadata["description"]
        .as_str()
        .filter(|desc| !desc.trim().is_empty())
    else {
        ensure!(!declared, "skill description is required");
        return Ok(None);
    };
    let name = metadata["name"]
        .as_str()
        .filter(|name| !name.is_empty())
        .or_else(|| parent_name(path))
        .or_else(|| parent_name(file))
        .context("skill has no name or parent directory name")?;
    if name.encode_utf16().count() > 64
        || name.starts_with('-')
        || name.ends_with('-')
        || name.contains("--")
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
    {
        log::warn!(
            "vanora: skill name {name:?} in {} does not follow the Agent Skills naming rules",
            path.display()
        );
    }
    if description.encode_utf16().count() > 1024 {
        log::warn!(
            "vanora: skill description in {} exceeds 1024 characters",
            path.display()
        );
    }
    Ok(Some(Skill {
        name: name.to_owned(),
        description: description.to_owned(),
        path: file.to_path_buf(),
        scope,
        source,
        disable_model_invocation: metadata["disable-model-invocation"].as_bool() == Some(true),
        body: body.trim().to_owned(),
        bundle_root,
    }))
}

fn parent_name(path: &Path) -> Option<&str> {
    path.parent()?.file_name()?.to_str()
}

fn is_markdown(path: &Path) -> bool {
    path.extension().is_some_and(|extension| extension == "md")
}

fn escape_xml(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn write(root: &Path, relative: &str, body: &str) -> PathBuf {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, body).unwrap();
        path
    }

    #[test]
    fn discovers_skills_in_configured_order_and_respects_ignore_files() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        let user = temp.path().join("user");
        let explicit = write(
            temp.path(),
            "explicit/manual.md",
            "---\nname: manual\ndescription: Explicit selection\n---\nUse this.",
        );
        let explicit_lint = write(
            temp.path(),
            "explicit/lint.md",
            "---\nname: lint\ndescription: Explicit lint\n---\nLint this.",
        );
        let project_skills = project.join(".vanora/skills");
        write(&project_skills, ".gitignore", "git-ignored/\n");
        write(&project_skills, ".ignore", "ignored/\n");
        write(&project_skills, ".fdignore", "fd-ignored/\n");
        write(
            &project_skills,
            "bundle/SKILL.md",
            "---\ndescription: Parent bundle\n---\nBundle instructions.",
        );
        write(
            &project_skills,
            "root.md",
            "---\nname: root-skill\ndescription: Root Markdown\n---\nRoot instructions.",
        );
        for path in [
            "bundle/nested/SKILL.md",
            "git-ignored/SKILL.md",
            "ignored/SKILL.md",
            "fd-ignored/SKILL.md",
            ".hidden/SKILL.md",
            "node_modules/SKILL.md",
            "misc/nested.md",
        ] {
            write(
                &project_skills,
                path,
                "---\nname: excluded\ndescription: Excluded\n---\n",
            );
        }
        write(
            &project_skills,
            "invalid/SKILL.md",
            "I am missing a description.",
        );
        write(
            &project_skills,
            "broken/SKILL.md",
            "---\ndescription: [\n---\n",
        );
        write(
            &project,
            ".agents/skills/portable/SKILL.md",
            "---\nname: portable\ndescription: Portable skill\n---\n",
        );
        write(
            &user,
            "duplicate/SKILL.md",
            "---\nname: manual\ndescription: Lower priority\n---\n",
        );
        write(
            &user,
            "user-skill/SKILL.md",
            "---\ndescription: User default\n---\n",
        );

        let catalog = SkillCatalog::discover(Some(&project), &[user], &[explicit, explicit_lint]);
        let discovered: Vec<_> = catalog
            .iter()
            .map(|skill| {
                (
                    skill.name.as_str(),
                    skill.description.as_str(),
                    skill.scope,
                    skill.source,
                )
            })
            .collect();
        assert_eq!(
            discovered,
            [
                (
                    "manual",
                    "Lower priority",
                    PromptTemplateScope::User,
                    "auto"
                ),
                (
                    "user-skill",
                    "User default",
                    PromptTemplateScope::User,
                    "auto"
                ),
                (
                    "bundle",
                    "Parent bundle",
                    PromptTemplateScope::Project,
                    "auto"
                ),
                (
                    "root-skill",
                    "Root Markdown",
                    PromptTemplateScope::Project,
                    "auto"
                ),
                (
                    "portable",
                    "Portable skill",
                    PromptTemplateScope::Project,
                    "auto"
                ),
                (
                    "lint",
                    "Explicit lint",
                    PromptTemplateScope::Temporary,
                    "local"
                ),
            ]
        );
    }

    #[test]
    fn advertises_visible_metadata_and_expands_manual_skills_from_the_snapshot() {
        let temp = tempfile::tempdir().unwrap();
        let visible = write(
            temp.path(),
            "visible/SKILL.md",
            "---\nname: 'review&inspect'\ndescription: 'Review <files> & read.'\n---\nBody stays out of the prompt.",
        );
        let manual = write(
            temp.path(),
            "manual/SKILL.md",
            "\u{feff}---\r\nname: manual\r\ndescription: Private routing description\r\ndisable-model-invocation: true\r\n---\r\nRead the reference.\r\n",
        );
        let catalog = SkillCatalog::discover(None, &[temp.path().into()], &[]);
        let mut prompt = String::from("Base prompt");
        catalog.append_to_system_prompt(&mut prompt);
        assert!(prompt.contains("load configured skill files and their bundled references"));
        assert!(prompt.contains("<name>review&amp;inspect</name>"));
        assert!(prompt.contains("<description>Review &lt;files&gt; &amp; read.</description>"));
        assert!(prompt.contains(&escape_xml(
            &dunce::canonicalize(&visible).unwrap().to_string_lossy()
        )));
        assert!(!prompt.contains("Body stays out"));
        assert!(!prompt.contains("Private routing description"));

        fs::write(&manual, "Replacement after discovery").unwrap();
        let manual = dunce::canonicalize(&manual).unwrap();
        let expanded = catalog
            .expand("/skill:manual   /literal $1\nfollow-up ".into())
            .unwrap();
        assert_eq!(
            expanded,
            format!(
                "<skill name=\"manual\" location=\"{}\">\nReferences are relative to {}.\n\nRead the reference.\n</skill>\n\n/literal $1\nfollow-up",
                escape_xml(&manual.to_string_lossy()),
                manual.parent().unwrap().display(),
            )
        );
        assert_eq!(
            catalog.expand("/skill:missing keep".into()).unwrap(),
            "/skill:missing keep"
        );
    }

    #[test]
    fn scopes_external_reads_to_bundles_and_selected_files() {
        let temp = tempfile::tempdir().unwrap();
        let bundle = write(
            temp.path(),
            "bundle/SKILL.md",
            "---\ndescription: A bundle\n---\n",
        );
        let standalone = write(
            temp.path(),
            "loose/skill.md",
            "---\ndescription: A file\n---\n",
        );
        let oversized = write(
            temp.path(),
            "oversized/SKILL.md",
            "---\ndescription: Too big\n---\n",
        );
        File::options()
            .write(true)
            .open(&oversized)
            .unwrap()
            .set_len(MAX_SKILL_BYTES + 1)
            .unwrap();
        let catalog = SkillCatalog::discover(
            None,
            &[temp.path().into()],
            std::slice::from_ref(&standalone),
        );
        let bundle = bundle.canonicalize().unwrap();
        let root = bundle.parent().unwrap();
        let standalone = standalone.canonicalize().unwrap();
        assert_eq!(catalog.read_root(&bundle), Some(root));
        assert_eq!(
            catalog.read_root(&root.join("references/guide.md")),
            Some(root)
        );
        assert_eq!(catalog.read_root(&standalone), standalone.parent());
        assert_eq!(
            catalog.read_root(&standalone.with_file_name("unrelated.md")),
            None
        );
        assert_eq!(catalog.read_root(&oversized.canonicalize().unwrap()), None);
        assert_eq!(catalog.read_root(Path::new("bundle/SKILL.md")), None);
    }

    #[cfg(unix)]
    #[test]
    fn excludes_symlinks_that_leave_a_configured_discovery_root() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("workspace");
        let external = write(
            temp.path(),
            "external/SKILL.md",
            "---\nname: external\ndescription: External skill\n---\n",
        );
        let valid = write(
            &workspace,
            ".vanora/skills/allowed/SKILL.md",
            "---\ndescription: Local skill\n---\n",
        );
        let skills = workspace.join(".vanora/skills");
        symlink(external.parent().unwrap(), skills.join("directory-link")).unwrap();
        symlink(&external, skills.join("file-link.md")).unwrap();
        fs::create_dir_all(workspace.join(".agents")).unwrap();
        symlink(external.parent().unwrap(), workspace.join(".agents/skills")).unwrap();

        let catalog = SkillCatalog::discover(Some(&workspace), &[], &[]);
        let loaded: Vec<_> = catalog.iter().map(|skill| skill.path.as_path()).collect();
        assert_eq!(loaded, [valid.canonicalize().unwrap()]);
        assert_eq!(catalog.read_root(&external.canonicalize().unwrap()), None);
    }
}
