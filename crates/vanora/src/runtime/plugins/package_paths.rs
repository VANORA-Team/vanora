//! Shared validation for installed package IDs and portable archive paths.

use std::path::{Component, Path};

use anyhow::{Result, anyhow, bail, ensure};

pub(crate) const MAX_PACKAGE_BYTES: usize = 64 * 1024 * 1024;

pub(crate) fn validate_package_id(id: &str) -> Result<()> {
    let trimmed = id.trim();
    ensure!(!trimmed.is_empty(), "plugin id must not be empty");
    ensure!(
        trimmed == id,
        "plugin id {id:?} must not have leading or trailing whitespace"
    );
    ensure!(
        !matches!(id, "." | "..") && !id.starts_with('.') && !id.contains(".."),
        "plugin id {id:?} must not start with '.' or contain '..'"
    );
    ensure!(
        id.len() <= 128
            && id
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_')),
        "plugin id {id:?} may only contain ASCII letters, digits, '-', and '_'"
    );
    Ok(())
}

pub(crate) fn validate_package_path(rel: &str) -> Result<()> {
    ensure!(!rel.is_empty(), "archive entry path must not be empty");
    ensure!(
        !rel.starts_with('/') && !rel.starts_with('\\') && !rel.contains('\\'),
        "archive entry path {rel:?} must use forward-slash relative segments"
    );
    ensure!(
        !rel.chars().any(|ch| ch.is_control() || ch == '\0'),
        "archive entry path {rel:?} contains control characters"
    );
    // Path::components folds repeated separators and internal `.`. They
    // must be rejected before two archive names turn into one destination.
    ensure!(
        rel.split('/').all(|part| !matches!(part, "" | "." | "..")),
        "disallowed or noncanonical path segment in {rel:?}"
    );
    let path = Path::new(rel);
    let mut count = 0usize;
    for component in path.components() {
        match component {
            Component::Normal(part) => {
                let text = part
                    .to_str()
                    .ok_or_else(|| anyhow!("non-UTF-8 path segment in {rel:?}"))?;
                ensure!(
                    !text.is_empty() && text != "." && text != ".." && !text.contains(':'),
                    "disallowed path segment {text:?} in {rel:?}"
                );
                count += 1;
            }
            _ => bail!("disallowed path traversal or root component in {rel:?}"),
        }
    }
    ensure!(
        count > 0,
        "archive entry path {rel:?} has no normal segments"
    );
    Ok(())
}
