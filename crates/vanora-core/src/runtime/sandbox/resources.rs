//! The host resolves every requested resource before showing the approval.
//! The owner can approve resources across commands. Each execution still
//! receives a fresh, single-use grant bound to one executor and command.

use super::*;
use crate::runtime::{CancellationToken, permissions::SessionPermissions};
use agent_sandbox::{
    Capability, NetworkTarget, ResourcePolicy, backend_name, platform_limitations,
};
use anyhow::ensure;
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

pub(crate) const SCOPED: &str = "with_additional_permissions";
pub(crate) const REQUEST_PERMISSIONS: &str = "request_permissions";

/// An omitted ceiling permits a human to authorize a directory. An empty
/// ceiling forbids all additional directories of that class.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
struct HostPolicy {
    read_roots: Option<Vec<PathBuf>>,
    write_roots: Option<Vec<PathBuf>>,
    deny_read: Vec<PathBuf>,
    deny_write: Vec<PathBuf>,
    network: Option<NetworkMode>,
    domains: Vec<String>,
}

/// Parse resource names and types before policy lookup, without touching the host.
#[derive(Clone, Debug, Default)]
pub(crate) struct AdditionalPermissions {
    pub(crate) read_roots: Vec<PathBuf>,
    pub(crate) write_roots: Vec<PathBuf>,
    pub(crate) domains: Vec<NetworkTarget>,
}

impl AdditionalPermissions {
    fn value(&self) -> Value {
        json!({
            "fileSystem":{"readRoots":self.read_roots,"writeRoots":self.write_roots},
            "network":{"domains":self.domains.iter().map(|v| format!("{}:{}",v.host,v.port)).collect::<Vec<_>>()}
        })
    }

    pub(crate) fn parse(extra: &Value) -> Result<Option<Self>> {
        if extra.is_null() {
            return Ok(None);
        }
        let groups = extra
            .as_object()
            .context("additionalPermissions must be an object")?;
        let mut request = Self::default();
        for (group, value) in groups {
            let path = format!("additionalPermissions.{group}");
            ensure!(
                matches!(group.as_str(), "fileSystem" | "network"),
                "unknown field {path}"
            );
            if value.is_null() {
                continue;
            }
            let fields = value
                .as_object()
                .with_context(|| format!("{path} must be an object"))?;
            for (name, list) in fields {
                let field = format!("{path}.{name}");
                match (group.as_str(), name.as_str()) {
                    ("fileSystem", "readRoots") => {
                        request.read_roots = resource_list(list, &field)?
                    }
                    ("fileSystem", "writeRoots") => {
                        request.write_roots = resource_list(list, &field)?
                    }
                    ("network", "domains") => {
                        let domains = resource_list::<String>(list, &field)?;
                        request.domains = targets(&domains).context(field)?;
                    }
                    _ => bail!("unknown field {field}"),
                }
            }
        }
        let empty = request.read_roots.is_empty()
            && request.write_roots.is_empty()
            && request.domains.is_empty();
        Ok((!empty).then_some(request))
    }
}

fn resource_list<'a, T: From<&'a str>>(list: &'a Value, field: &str) -> Result<Vec<T>> {
    if list.is_null() {
        return Ok(Vec::new());
    }
    list.as_array()
        .with_context(|| format!("{field} must be an array of strings"))?
        .iter()
        .enumerate()
        .map(|(i, item)| {
            item.as_str()
                .filter(|s| !s.trim().is_empty())
                .map(T::from)
                .with_context(|| format!("{field}[{i}] must be a non-empty string"))
        })
        .collect()
}

fn targets(domains: &[String]) -> Result<Vec<NetworkTarget>> {
    let mut result = Vec::new();
    for domain in domains {
        let (host, port) = domain.split_once(':').unwrap_or((domain, "443"));
        let port = port
            .parse::<u16>()
            .context("invalid_request: expected a nonzero TCP port")?;
        ensure!(
            port != 0
                && host.is_ascii()
                && host.len() <= 253
                && host.contains('.')
                && host.parse::<std::net::IpAddr>().is_err()
                && host.split('.').all(|label| !label.is_empty()
                    && label.len() <= 63
                    && !label.starts_with('-')
                    && !label.ends_with('-')
                    && label
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')),
            "invalid_request: expected an exact DNS name with an optional port"
        );
        result.push(NetworkTarget {
            host: host.to_ascii_lowercase(),
            port,
        });
    }
    result.sort();
    result.dedup();
    Ok(result)
}

fn within(path: &Path, root: &Path) -> bool {
    windows::path_is_within(path, root)
}

fn overlap(a: &Path, b: &Path) -> bool {
    within(a, b) || within(b, a)
}

fn normalize_directory(path: &Path) -> Result<PathBuf> {
    ensure!(
        path.is_absolute()
            && !path
                .components()
                .any(|part| part == std::path::Component::ParentDir)
            && path
                .to_str()
                .is_some_and(|s| !s.contains(['*', '?']) && !s.chars().any(char::is_control)),
        "invalid_request: directory paths must be absolute without wildcards or '..'"
    );
    let resolved = dunce::canonicalize(path)
        .with_context(|| format!("invalid_request: cannot resolve {}", path.display()))?;
    ensure!(
        resolved.is_dir() && resolved.parent().is_some(),
        "invalid_request: expected an existing non-root directory"
    );
    let home = home_dir().context("cannot establish the host home directory")?;
    let home = dunce::canonicalize(&home).unwrap_or(home);
    ensure!(
        !within(&home, &resolved)
            && !crate::runtime::privacy::is_privacy_protected_path(&resolved)
            && ![
                ".vanora",
                ".ssh",
                ".aws",
                ".azure",
                ".gnupg",
                ".kube",
                ".docker",
                ".config",
                ".cargo/credentials",
                ".cargo/credentials.toml",
                ".git-credentials"
            ]
            .iter()
            .any(|name| overlap(&resolved, &home.join(name)))
            && !crate::runtime::explicit_agent_dir().is_some_and(|agent| overlap(
                &resolved,
                &dunce::canonicalize(&agent).unwrap_or(agent)
            )),
        "policy_denied: personal data and host credentials cannot be granted"
    );
    Ok(resolved)
}

fn normalize_roots(roots: &mut Vec<PathBuf>, ceiling: Option<&[PathBuf]>) -> Result<()> {
    for root in roots.iter_mut() {
        *root = normalize_directory(root)?;
        if let Some(allowed) = ceiling {
            ensure!(
                allowed.iter().any(|base| within(root, base)),
                "policy_denied: {} is outside the host policy",
                root.display()
            );
        }
    }
    roots.sort();
    roots.dedup();
    Ok(())
}

#[cfg(windows)]
fn file_information(
    file: &std::fs::File,
) -> Result<windows_sys::Win32::Storage::FileSystem::BY_HANDLE_FILE_INFORMATION> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the file holds the handle open and info is writable.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(info)
}

/// Opens a directory to hold or pin it.
///
/// Rust shares delete access by default. A held directory keeps sharing it,
/// so the user can move or remove the folder while a session holds it, as on
/// Unix, and the next check finds the change. A pinned directory does not
/// share it on Windows, so no program can rename or remove it until the pin
/// is dropped.
fn open_directory(path: &Path, pin: bool) -> Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        };
        let shared = FILE_SHARE_READ | FILE_SHARE_WRITE;
        options
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .share_mode(if pin {
                shared
            } else {
                shared | FILE_SHARE_DELETE
            });
    }
    #[cfg(not(windows))]
    let _ = pin;
    let handle = options
        .open(path)
        .with_context(|| format!("cannot bind directory {}", path.display()))?;
    ensure!(
        handle.metadata()?.is_dir(),
        "grant_expired: directory replaced"
    );
    Ok(handle)
}

/// Approved directories pinned while a command launches.
///
/// The check before a launch confirms that each approved path still names
/// the approved directory. On Windows it also pins each one, so that from
/// that check until the command has started no other program can rename an
/// approved directory and put another folder or a junction at its path. Unix
/// cannot pin a directory's name; this holds nothing useful there.
#[must_use = "approved directories stay pinned only while this is held"]
#[derive(Debug, Default)]
pub(super) struct LaunchPins(Vec<std::fs::File>);

/// A directory handle keeps the approved object alive even if its name is
/// moved. Compare the new lookup with that object immediately before launch.
#[derive(Debug)]
struct Directory {
    path: PathBuf,
    handle: std::fs::File,
}

impl Directory {
    fn open(path: &Path) -> Result<Self> {
        Ok(Self {
            path: path.to_path_buf(),
            handle: open_directory(path, false)?,
        })
    }

    /// Confirms that the path still names the approved directory.
    fn check(&self) -> Result<()> {
        self.confirm(false).map(drop)
    }

    /// Confirms the directory as [`Self::check`] does, and pins it until the
    /// returned handle is dropped.
    fn pin(&self) -> Result<std::fs::File> {
        self.confirm(true)
    }

    fn confirm(&self, pin: bool) -> Result<std::fs::File> {
        let current = open_directory(&self.path, pin)?;
        #[cfg(unix)]
        let identity = |file: &std::fs::File| -> Result<_> {
            use std::os::unix::fs::MetadataExt;
            let m = file.metadata()?;
            Ok((m.dev(), m.ino()))
        };
        #[cfg(windows)]
        let identity = |file: &std::fs::File| -> Result<_> {
            let info = file_information(file)?;
            Ok((
                info.dwVolumeSerialNumber,
                info.nFileIndexHigh,
                info.nFileIndexLow,
            ))
        };
        #[cfg(any(unix, windows))]
        ensure!(
            identity(&self.handle)? == identity(&current)?,
            "grant_expired: directory identity changed"
        );
        ensure!(
            dunce::canonicalize(&self.path)? == self.path,
            "grant_expired: directory alias changed"
        );
        Ok(current)
    }
}

fn read_policy_file(path: &Path, workspace: &Path) -> Result<Option<Vec<u8>>> {
    let metadata = match path.symlink_metadata() {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        result => result?,
    };
    ensure!(
        metadata.is_file() && !within(&dunce::canonicalize(path)?, workspace),
        "policy_denied: sandbox policy must be a regular file outside the workspace"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            metadata.nlink() == 1 && metadata.mode() & 0o022 == 0,
            "policy_denied: insecure sandbox policy file"
        );
    }
    Ok(Some(std::fs::read(path)?))
}

fn read_host_policy(settings: &Path, workspace: &Path) -> Result<(HostPolicy, Option<Vec<u8>>)> {
    let path = settings.with_file_name("sandbox-policy.json");
    let Some(bytes) = read_policy_file(&path, workspace)? else {
        return Ok((HostPolicy::default(), None));
    };
    let policy: HostPolicy =
        serde_json::from_slice(&bytes).context("invalid sandbox-policy.json")?;
    for path in policy.deny_read.iter().chain(&policy.deny_write) {
        ensure!(
            path.is_absolute()
                && path.parent().is_some()
                && !path
                    .components()
                    .any(|part| part == std::path::Component::ParentDir)
                && !dunce::simplified(path)
                    .to_string_lossy()
                    .contains(['*', '?']),
            "policy_denied: expected an exact absolute path in sandbox-policy.json"
        );
    }
    Ok((policy, Some(bytes)))
}

/// Host file tools retain these restrictions even if the command backend
/// cannot start. A command's extra roots never change the file tool policy.
#[derive(Debug, Default)]
pub(crate) struct FileDenials {
    read: Vec<PathBuf>,
    write: Vec<PathBuf>,
}

impl FileDenials {
    pub(crate) fn load(workspace: &Path) -> Result<Self> {
        if OS_SANDBOX_DISABLED {
            return Ok(Self::default());
        }
        let Ok(paths) = SandboxPaths::from_environment() else {
            return Ok(Self::default());
        };
        let (policy, _) = read_host_policy(paths.selected()?, workspace)?;
        let mut rules = Self {
            read: policy.deny_read,
            write: policy.deny_write,
        };
        for paths in [&mut rules.read, &mut rules.write] {
            for i in 0..paths.len() {
                let resolved = crate::runtime::privacy::canonicalize_best_effort(&paths[i])
                    .context("policy_denied: cannot resolve protected path")?;
                if resolved != paths[i] {
                    paths.push(resolved);
                }
            }
        }
        Ok(rules)
    }

    pub(crate) fn check_read(&self, path: &Path) -> Result<()> {
        self.check(path, false)
    }

    pub(crate) fn check_write(&self, path: &Path) -> Result<()> {
        self.check(path, true)
    }

    fn covers(denied: &Path, path: &Path) -> bool {
        // Only fold names for denials. Applying this to a grant would widen
        // it on a case-sensitive volume.
        #[cfg(target_os = "macos")]
        {
            use unicode_normalization::UnicodeNormalization;
            let fold = |p: &Path| {
                PathBuf::from(p.to_string_lossy().nfd().collect::<String>().to_lowercase())
            };
            fold(path).starts_with(fold(denied))
        }
        #[cfg(windows)]
        {
            within(path, denied)
                || path.file_name().is_some_and(|name| {
                    name.to_string_lossy()
                        .split_once(':')
                        .is_some_and(|(file, _)| within(&path.with_file_name(file), denied))
                })
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        path.starts_with(denied)
    }

    fn check(&self, path: &Path, write: bool) -> Result<()> {
        let writes = if write { self.write.as_slice() } else { &[] };
        if self.read.is_empty() && writes.is_empty() {
            return Ok(());
        }
        let resolved = crate::runtime::privacy::canonicalize_best_effort(path)
            .context("policy_denied: cannot resolve file tool path")?;
        ensure!(
            !self
                .read
                .iter()
                .chain(writes)
                .any(|denied| Self::covers(denied, path) || Self::covers(denied, &resolved)),
            "access denied by host policy: {}",
            path.display()
        );
        // Another name for a file may be inside a hidden directory. A path
        // comparison alone cannot authorize a multiply linked file.
        match resolved.metadata() {
            Ok(meta) if meta.is_file() => {
                #[cfg(unix)]
                ensure!(
                    std::os::unix::fs::MetadataExt::nlink(&meta) == 1,
                    "access denied by host policy: ambiguous hard link"
                );
                #[cfg(windows)]
                {
                    use std::os::windows::fs::OpenOptionsExt;
                    let file = std::fs::OpenOptions::new().access_mode(0).open(&resolved)?;
                    ensure!(
                        file_information(&file)?.nNumberOfLinks == 1,
                        "access denied by host policy: ambiguous hard link"
                    );
                }
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        Ok(())
    }
}

fn host_layout() -> agent_sandbox::HostLayout {
    agent_sandbox::HostLayout::new(".vanora", "vanora/sandbox")
        .expect("valid Vanora sandbox layout")
}

impl HostPolicy {
    fn requires_file_confinement(&self) -> Result<bool> {
        Ok(!self.deny_read.is_empty()
            || !self.deny_write.is_empty()
            || host_layout().requires_file_confinement()?)
    }
}

pub(crate) const CONFINEMENT_REQUIRED: &str =
    "host file denials require a sandbox, so unconfined commands are unavailable";

pub(crate) fn check_local_policy(workspace: &Path, settings: Option<&Path>) -> Result<()> {
    if OS_SANDBOX_DISABLED {
        return Ok(());
    }
    let paths;
    let settings = match settings {
        Some(settings) => settings,
        None => {
            paths = SandboxPaths::from_environment()?;
            paths.selected()?
        }
    };
    let (policy, _) = read_host_policy(settings, workspace)?;
    ensure!(
        !policy.requires_file_confinement()?,
        "policy_denied: {CONFINEMENT_REQUIRED}"
    );
    Ok(())
}

fn host_configuration(config: &SandboxExecutorConfig) -> Result<(HostPolicy, String)> {
    let mut digest = Sha256::new();
    let (policy, policy_bytes) = read_host_policy(&config.settings_file, &config.workspace_root)?;
    if let Some(bytes) = read_policy_file(&config.settings_file, &config.workspace_root)? {
        digest.update(b"sandbox.json");
        digest.update(Sha256::digest(&bytes));
        let current: SandboxSettings = serde_json::from_slice(&bytes)?;
        ensure!(
            current.enabled == config.settings.enabled
                && current.tool_roots == config.settings.tool_roots
                && current.requested_network() == config.settings.requested_network(),
            "grant_expired: reload sandbox settings"
        );
    }
    if let Some(version) = host_layout().policy_version()? {
        digest.update(version);
    }
    if let Some(bytes) = policy_bytes {
        digest.update(b"sandbox-policy.json");
        digest.update(Sha256::digest(&bytes));
    }
    use std::fmt::Write;
    let mut version = String::with_capacity(64);
    for byte in digest.finalize() {
        write!(version, "{byte:02x}")?;
    }
    Ok((policy, version))
}

/// A single resolved policy per executor. A pool belongs to just this authority.
#[derive(Debug)]
pub struct SandboxAuthority {
    pub(super) config: SandboxExecutorConfig,
    #[cfg(windows)]
    pub(super) shell_bootstrap: String,
    pub(super) resources: ResourcePolicy,
    policy: HostPolicy,
    pub(crate) version: String,
    ceiling: NetworkMode,
    has_proxy_destinations: bool,
    pub(super) supported: Vec<Capability>,
    pub(crate) requires_file_confinement: bool,
    /// The workspace is on a drive that finds `.git` by other names as well,
    /// such as `/mnt/c` in WSL. The sandbox can protect only one of them.
    commands_only_read: bool,
    workspace: Directory,
}

pub(super) const COMMANDS_ONLY_READ: &str = "Shell commands can only read this project, because its drive also finds .git under other names, such as .GIT, and the sandbox can protect only one of them. File tools can still write. Move the project to a case-sensitive file system (in WSL, below your Linux home folder) to let commands write.";

impl std::ops::Deref for SandboxAuthority {
    type Target = SandboxExecutorConfig;
    fn deref(&self) -> &Self::Target {
        &self.config
    }
}

impl SandboxAuthority {
    pub(super) fn resolve(mut config: SandboxExecutorConfig) -> Result<Self> {
        ensure!(
            config.workspace_root.is_absolute(),
            "sandbox workspace must be an absolute path"
        );
        config.ensure_enabled()?;
        config.workspace_root = dunce::canonicalize(&config.workspace_root)?;
        let workspace = Directory::open(&config.workspace_root)?;
        let (mut policy, version) = host_configuration(&config)?;
        for roots in [&mut policy.read_roots, &mut policy.write_roots]
            .into_iter()
            .flatten()
        {
            normalize_roots(roots, None)?;
        }
        let mut resources = ResourcePolicy {
            layout: host_layout(),
            managed_checkout: config
                .managed_checkout
                .as_ref()
                .map(dunce::canonicalize)
                .transpose()?,
            deny_read: policy.deny_read.clone(),
            deny_write: policy.deny_write.clone(),
            ..Default::default()
        };
        let home = home_dir().context("HOME or USERPROFILE must be an absolute path")?;
        for root in &config.settings.tool_roots {
            resources
                .tool_roots
                .push(normalize_directory(&windows::expand_home(root, &home))?);
        }
        #[cfg(windows)]
        {
            // Optional defaults obey the same read ceiling as requested roots.
            // Skip an installation if it overlaps a denial or a workspace.
            let allowed = |candidate: PathBuf| {
                let root = normalize_directory(&candidate).ok()?;
                (within(&root, &candidate)
                    && within(&candidate, &root)
                    && !overlap(&root, &config.workspace_root)
                    && !overlap(&root, &config.settings_file)
                    && !resources
                        .managed_checkout
                        .as_ref()
                        .is_some_and(|p| overlap(&root, p))
                    && !resources.deny_read.iter().any(|p| overlap(&root, p))
                    && policy
                        .read_roots
                        .as_ref()
                        .is_none_or(|allowed| allowed.iter().any(|p| within(&root, p))))
                .then_some(root)
            };
            for root in windows::tools::installed(&home)
                .into_iter()
                .filter_map(&allowed)
            {
                if !resources
                    .tool_roots
                    .iter()
                    .any(|p| within(&root, p) && within(p, &root))
                {
                    resources.tool_roots.push(root);
                }
            }
            resources.read_roots = windows::tools::platform_roots(&home)
                .into_iter()
                .filter_map(allowed)
                .collect();
        }
        let requested = config.requested_network();
        let destinations = targets(&policy.domains)?;
        let commands_only_read = agent_sandbox::finds_other_spellings(&config.workspace_root);
        let limits = SandboxConfig::new(&config.workspace_root)
            .read_only(commands_only_read || config.settings.mode == SandboxMode::ReadOnly)
            .resources(resources.clone())
            .network_limits(policy.network, &destinations, requested)?;
        if requested == NetworkMode::ProxyOnly {
            resources.domains = destinations;
        }
        Ok(Self {
            requires_file_confinement: policy.requires_file_confinement()?,
            #[cfg(windows)]
            shell_bootstrap: windows::tools::bootstrap(&resources.tool_roots),
            config,
            resources,
            policy,
            version,
            ceiling: limits.ceiling,
            has_proxy_destinations: limits.has_proxy_destinations,
            supported: Vec::new(),
            commands_only_read,
            workspace,
        })
    }

    /// The mode that commands run in when the session has `mode`.
    pub(crate) fn command_mode(&self, mode: SandboxMode) -> SandboxMode {
        if self.commands_only_read && mode == SandboxMode::WorkspaceWrite {
            SandboxMode::ReadOnly
        } else {
            mode
        }
    }

    pub(super) fn verify(&self) -> Result<()> {
        ensure!(
            !self.session_network_revoked(),
            "the session's network permissions changed"
        );
        self.workspace.check()?;
        self.verify_policy()
    }

    /// Verifies the authority as [`Self::verify`] does, and pins the
    /// workspace until the command it is about to start has started.
    pub(super) fn pin(&self) -> Result<LaunchPins> {
        let workspace = self.workspace.pin()?;
        self.verify_policy()?;
        Ok(LaunchPins(vec![workspace]))
    }

    fn verify_policy(&self) -> Result<()> {
        ensure!(
            host_configuration(self)?.1 == self.version,
            "grant_expired: sandbox policy changed, reload the session"
        );
        Ok(())
    }

    pub(super) fn check_escalation(&self) -> Result<()> {
        ensure!(
            !self.requires_file_confinement,
            "policy_denied: {CONFINEMENT_REQUIRED}"
        );
        self.verify()
    }

    /// The network access of a command that has no grant of its own.
    pub(crate) fn command_network(&self) -> NetworkMode {
        if self.session_network_revoked() {
            NetworkMode::Offline
        } else {
            self.requested_network()
        }
    }

    fn allows_domains(&self) -> bool {
        self.supported.contains(&Capability::ProxyDomains)
            && self.ceiling == NetworkMode::ProxyOnly
            && self.requested_network() != NetworkMode::Unrestricted
            && self
                .settings
                .network
                .as_ref()
                .is_none_or(|network| network.mode != NetworkMode::Offline)
            && self.has_proxy_destinations
    }

    fn allowed(&self) -> Requestable {
        Requestable {
            read_roots: self
                .policy
                .read_roots
                .as_ref()
                .is_none_or(|roots| !roots.is_empty()),
            write_roots: self
                .policy
                .write_roots
                .as_ref()
                .is_none_or(|roots| !roots.is_empty()),
            domains: self.allows_domains(),
        }
    }

    pub(super) fn host_capabilities(&self) -> Value {
        self.capabilities(
            self.settings.mode,
            Requestable::default(),
            &Default::default(),
        )
    }

    fn capabilities(
        &self,
        mode: SandboxMode,
        requestable: Requestable,
        grants: &AdditionalPermissions,
    ) -> Value {
        let mut limitations = Vec::new();
        let allowed = self.allowed();
        if !allowed.domains {
            limitations.push(
                if self
                    .settings
                    .network
                    .as_ref()
                    .is_some_and(|n| n.mode == NetworkMode::Offline)
                {
                    "An explicit offline setting blocks domain grants."
                } else {
                    "Domain grants require a working managed proxy with allowed destinations."
                },
            );
        }
        if self.requires_file_confinement {
            limitations.push(CONFINEMENT_REQUIRED);
        }
        if !allowed.read_roots || !allowed.write_roots {
            limitations.push("The host limits additional directory requests.");
        }
        let command_mode = self.command_mode(mode);
        if command_mode != mode {
            limitations.push(COMMANDS_ONLY_READ);
        }
        limitations.extend_from_slice(platform_limitations());
        let network = (!self.session_network_revoked()).then(|| {
            if grants.domains.is_empty() {
                self.requested_network()
            } else {
                NetworkMode::ProxyOnly
            }
        });
        json!({
            "backend": backend_name(), "policyVersion":self.version,
            "supported": {"readRoots":self.supported.contains(&Capability::ReadRoots),
                          "writeRoots":self.supported.contains(&Capability::WriteRoots),
                          "domains":self.supported.contains(&Capability::ProxyDomains),
                          "offline":self.supported.contains(&Capability::NetworkIsolation),
                          "unrestricted":self.supported.contains(&Capability::DirectNetwork), "privateTemp":true},
            "allowed":allowed,
            "requestable":requestable,
            "effective":{
                "mode":command_mode,
                "network":network,
                "toolRootCount":self.resources.tool_roots.len(),
                "readRootCount":grants.read_roots.len(), "writeRootCount":grants.write_roots.len(),
                "domainCount":grants.domains.len()
            },
            "limitations":limitations
        })
    }

    pub(super) fn sdk_config(
        &self,
        mode: SandboxMode,
        resources: &ResourcePolicy,
    ) -> Result<SandboxConfig> {
        ensure!(
            mode != SandboxMode::DangerFullAccess && !OS_SANDBOX_DISABLED,
            "sandbox_unavailable: expected a restricted desktop session"
        );
        let mut resources = resources.clone();
        // A scoped approval records only the extra directories. Merge platform
        // defaults here so they never appear as newly requested permissions.
        for root in &self.resources.read_roots {
            if !resources.read_roots.contains(root) {
                resources.read_roots.push(root.clone());
            }
        }
        let config = SandboxConfig::new(&self.workspace_root)
            .read_only(self.command_mode(mode) == SandboxMode::ReadOnly)
            .resources(resources);
        Ok(config)
    }

    pub(super) fn probe(&mut self, mode: SandboxMode) -> Result<()> {
        self.supported =
            Sandbox::probe_capabilities(&self.sdk_config(mode, &self.resources)?)?.capabilities;
        Ok(())
    }
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Requestable {
    pub read_roots: bool,
    pub write_roots: bool,
    pub domains: bool,
}

impl Requestable {
    pub(crate) fn any(&self) -> bool {
        self.read_roots || self.write_roots || self.domains
    }
}

/// Who can answer a request for access beyond the sandbox during a run.
///
/// The model is offered only requests that somebody can answer. Authorization
/// does not use this: it still routes and refuses each call by itself.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct AccessReview {
    /// The client shows the owner the exact directories and hosts requested.
    pub(crate) resources: bool,
    /// A user or the automatic reviewer can approve leaving the sandbox.
    pub(crate) escalation: bool,
}

impl AccessReview {
    /// `automatic` says that the policy sends requests to an automatic
    /// reviewer and that the run has one.
    pub(crate) fn new(
        interaction: Option<&crate::runtime::InteractionClient>,
        automatic: bool,
    ) -> Self {
        Self {
            resources: interaction
                .is_some_and(crate::runtime::InteractionClient::supports_sandbox_review),
            escalation: interaction.is_some() || automatic,
        }
    }
}

/// Resource selectors have the same syntax under every permission policy.
fn resource_arguments_schema(allowed: &Requestable) -> Value {
    let mut resources = json!({});
    if allowed.read_roots || allowed.write_roots {
        let mut fs = json!({});
        let roots = json!({"type":"array","items":{"type":"string","minLength":1},
            "description":"Absolute paths of existing directories outside the workspace, including parents. No wildcards or '..'."});
        if allowed.read_roots {
            fs["readRoots"] = roots.clone();
        }
        if allowed.write_roots {
            fs["writeRoots"] = roots;
        }
        resources["fileSystem"] =
            json!({"type":"object","properties":fs,"additionalProperties":false});
    }
    if allowed.domains {
        resources["network"] = json!({"type":"object","additionalProperties":false,
            "properties":{"domains":{"type":"array","items":{"type":"string","minLength":1},
                "description":"Exact DNS names, optionally with a port. Defaults to port 443."}}});
    }
    json!({"type":"object",
        "description":"Only for with_additional_permissions. Request at least one resource and give a justification. Omit prefixRule and desktopSessionId or set both to null.",
        "properties":resources,"additionalProperties":false})
}

/// The advertised capability subset steers normal calls. Recognized permission
/// requests still go through authorization, which can accept or deny them using
/// the current policy and the existing approval protocol.
pub(crate) fn validation_schema(name: &str, schema: &Value) -> Value {
    let mut schema = schema.clone();
    let props = schema["properties"]
        .as_object_mut()
        .expect("shell/resource input properties");
    if name == "bash" {
        props
            .get_mut("sandboxPermissions")
            .expect("shell permission selector")["enum"] =
            json!(["use_default", "require_escalated", SCOPED]);
    }
    let all = Requestable {
        read_roots: true,
        write_roots: true,
        domains: true,
    };
    props.insert(
        "additionalPermissions".to_owned(),
        resource_arguments_schema(&all),
    );
    schema
}

impl SessionPermissions {
    /// The sandbox mode of shell commands. It can be narrower than the
    /// session's mode, which file tools follow.
    pub(crate) fn shell_sandbox_mode(&self) -> SandboxMode {
        let mode = self.effective_sandbox_mode();
        self.sandbox_authority
            .as_ref()
            .map_or(mode, |host| host.command_mode(mode))
    }

    /// How the session's ordinary commands run.
    pub(crate) fn command_confinement(&self) -> CommandConfinement {
        let mode = self.effective_sandbox_mode();
        if self.sandbox_active && mode != SandboxMode::DangerFullAccess {
            CommandConfinement::Sandbox(mode)
        } else {
            CommandConfinement::Unconfined
        }
    }

    /// The shell that runs the session's commands. While a required sandbox
    /// is unavailable, this is the shell commands get once it starts.
    pub(crate) fn tool_shell(&self) -> &'static ToolShell {
        let mode = self.effective_sandbox_mode();
        let awaits_sandbox =
            self.sandbox_refusal.is_some() && mode != SandboxMode::DangerFullAccess;
        ToolShell::for_confinement(if awaits_sandbox {
            CommandConfinement::Sandbox(mode)
        } else {
            self.command_confinement()
        })
    }

    pub(crate) fn sandbox_capabilities(&self, interactive: bool) -> Option<Value> {
        let mode = self.effective_sandbox_mode();
        if self.sandbox_refusal.is_some() {
            return Some(json!({
                "backend":backend_name(), "policyVersion":null,
                "supported":{"readRoots":false,"writeRoots":false,"domains":false,"offline":false,
                    "unrestricted":false,"privateTemp":false},
                "allowed":Requestable::default(), "requestable":Requestable::default(),
                "effective":{"mode":mode,"network":null,"toolRootCount":0},
                "limitations":["The executor refused shell commands. Check sandbox status and host policy."]
            }));
        }
        if mode == SandboxMode::DangerFullAccess {
            return None;
        }
        let host = self.sandbox_authority.as_ref()?;
        let requestable = if interactive {
            self.requestable()
        } else {
            Requestable::default()
        };
        let mut snapshot = host.capabilities(
            mode,
            requestable,
            &self.approved_resources(interactive).unwrap_or_default(),
        );
        if let Some(reason) = self.resource_request_limit(interactive)
            && let Some(limits) = snapshot["limitations"].as_array_mut()
        {
            limits.push(json!(reason));
        }
        Some(snapshot)
    }

    /// The directories and hosts the owner has approved for ordinary commands.
    pub(crate) fn approved_resources(&self, interactive: bool) -> Option<AdditionalPermissions> {
        let approved = interactive
            && self.resources.active()
            && !self.approval_lifetime.is_cancelled()
            && self.requestable().any();
        approved.then(|| self.resources.additional())
    }

    /// Why this session cannot request single directories or hosts, when the
    /// reason is known.
    pub(crate) fn resource_request_limit(&self, interactive: bool) -> Option<&'static str> {
        let host = self.sandbox_authority.as_ref()?;
        if interactive {
            self.resource_restriction(host)
        } else {
            Some("The client cannot review sandbox resource requests.")
        }
    }

    /// A catalog can survive several changes of mode during the same turn.
    /// Name the shell that runs commands now, and remove the previous grant
    /// shape before adding the current one.
    pub(crate) fn apply_sandbox_tools(
        &self,
        specs: &mut [crate::runtime::model::ToolSpec],
        review: AccessReview,
    ) {
        let Some(bash) = specs.iter_mut().find(|spec| spec.name == "bash") else {
            return;
        };
        bash.description = crate::runtime::tools::bash_description(self.tool_shell());
        let Some(props) = bash.input_schema["properties"].as_object_mut() else {
            return;
        };
        props.remove("additionalPermissions");
        let Some(modes) = props
            .get_mut("sandboxPermissions")
            .and_then(|v| v["enum"].as_array_mut())
        else {
            return;
        };
        modes.clear();
        modes.push(json!("use_default"));
        let escalation = review.escalation
            && self.sandbox_active
            && self.sandbox_refusal.is_none()
            && self.effective_sandbox_mode() != SandboxMode::DangerFullAccess
            && !self.plan.is_active()
            && self.effective_axes().approval.asks_for_approval()
            && !self
                .sandbox_authority
                .as_ref()
                .is_some_and(|host| host.requires_file_confinement);
        if escalation {
            modes.push(json!("require_escalated"));
        }
        let allowed = self.requestable();
        let scoped = review.resources && allowed.any();
        if scoped {
            modes.push(json!(SCOPED));
        }
        let mut description =
            String::from("Omit for ordinary commands. use_default uses the session policy.");
        if scoped {
            description.push_str(" with_additional_permissions requests specific sandbox resources for one command. Omit prefixRule or use null.");
        }
        if escalation {
            description.push_str(" require_escalated asks to run outside the sandbox. Give a reason and omit additionalPermissions.");
        }
        props.get_mut("sandboxPermissions").expect("mode field")["description"] =
            json!(description);
        if !scoped {
            return;
        }
        props.insert(
            "additionalPermissions".to_owned(),
            resource_arguments_schema(&allowed),
        );
    }

    fn resource_restriction(&self, host: &SandboxAuthority) -> Option<&'static str> {
        if !self.sandbox_active
            || self.sandbox_refusal.is_some()
            || self.effective_sandbox_mode() == SandboxMode::DangerFullAccess
        {
            Some("Resource grants require an active sandbox.")
        } else if !host.workspace_trusted {
            Some("Resource grants require a trusted workspace.")
        } else if self.host_task_checkout.is_some() || self.protects_host_secrets() {
            Some("This delegated or private session cannot request sandbox resources.")
        } else if self.plan.is_active() {
            Some("Resource grants are unavailable while planning.")
        } else if !self.effective_axes().approval.asks_for_approval() {
            Some("Sandbox approvals are disabled by the session policy.")
        } else {
            None
        }
    }

    pub(crate) fn requestable(&self) -> Requestable {
        let Some(host) = self.sandbox_authority.as_ref() else {
            return Requestable::default();
        };
        if self.resource_restriction(host).is_some() {
            return Requestable::default();
        }
        let mut allowed = host.allowed();
        allowed.read_roots &= host.supported.contains(&Capability::ReadRoots);
        allowed.write_roots &= self.shell_sandbox_mode() == SandboxMode::WorkspaceWrite
            && host.supported.contains(&Capability::WriteRoots);
        allowed
    }
}

/// A reusable approval retains the original directory handle. Resolving a
/// path again after the owner answers could grant a replacement directory.
#[derive(Clone, Debug)]
enum Resource {
    Read(Arc<Directory>),
    Write(Arc<Directory>),
    Domain(NetworkTarget),
}

impl Resource {
    fn same_scope(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Read(a), Self::Read(b)) | (Self::Write(a), Self::Write(b)) => a.path == b.path,
            (Self::Domain(a), Self::Domain(b)) => a == b,
            _ => false,
        }
    }

    fn add_to(&self, extra: &mut AdditionalPermissions) {
        match self {
            Self::Read(dir) => extra.read_roots.push(dir.path.clone()),
            Self::Write(dir) => extra.write_roots.push(dir.path.clone()),
            Self::Domain(domain) => extra.domains.push(domain.clone()),
        }
    }

    fn verify(&self) -> Result<()> {
        self.confirm(false).map(drop)
    }

    fn confirm(&self, pin: bool) -> Result<Option<std::fs::File>> {
        match self {
            Self::Read(dir) | Self::Write(dir) => {
                let confirmed = if pin {
                    dir.pin().map(Some)
                } else {
                    dir.check().map(|()| None)
                };
                confirmed.context("grant_expired: approved directory changed")
            }
            Self::Domain(_) => Ok(None),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ResourceGrants {
    pub(crate) enabled: bool,
    authority: Option<Arc<SandboxAuthority>>,
    session: Vec<Resource>,
    turn: Vec<Resource>,
    turn_lifetime: CancellationToken,
}

/// Dropping the prompt future also revokes turn access for running shells.
pub(crate) struct ResourceTurn(CancellationToken);

impl Drop for ResourceTurn {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

impl ResourceGrants {
    pub(crate) fn begin_turn(&mut self) -> ResourceTurn {
        self.turn.clear();
        std::mem::take(&mut self.turn_lifetime).cancel();
        ResourceTurn(self.turn_lifetime.clone())
    }

    pub(crate) fn clear(&mut self) {
        self.turn.clear();
        self.session.clear();
        self.authority = None;
    }

    pub(crate) fn active(&self) -> bool {
        !self.session.is_empty() || (!self.turn.is_empty() && !self.turn_lifetime.is_cancelled())
    }

    fn active_resources(&self) -> impl Iterator<Item = &Resource> {
        self.session.iter().chain(
            self.turn
                .iter()
                .filter(|_| !self.turn_lifetime.is_cancelled()),
        )
    }

    fn additional(&self) -> AdditionalPermissions {
        let mut extra = AdditionalPermissions::default();
        for item in self.active_resources() {
            item.add_to(&mut extra);
        }
        extra.read_roots.sort();
        extra.write_roots.sort();
        extra.domains.sort();
        extra
    }

    fn check(&self, permissions: &SessionPermissions) -> Result<()> {
        if let Some(authority) = &self.authority {
            ensure!(
                permissions
                    .sandbox_authority
                    .as_ref()
                    .is_some_and(|host| Arc::ptr_eq(host, authority)),
                "grant_expired: sandbox authority changed"
            );
        }
        for item in self.active_resources() {
            item.verify()?;
        }
        Ok(())
    }
}

/// The normalized scope can be presented as a single command request or as
/// individual resources. It cannot itself start a command.
#[derive(Debug)]
pub(crate) struct PreparedResources {
    authority: Arc<SandboxAuthority>,
    pub(super) resources: ResourcePolicy,
    items: Vec<Resource>,
    requested_domains: Vec<NetworkTarget>,
    mode: SandboxMode,
}

impl PreparedResources {
    pub(crate) fn prepare(
        additional: AdditionalPermissions,
        root: &Path,
        permissions: &SessionPermissions,
    ) -> Result<Self> {
        let mut read = additional.read_roots;
        let mut write = additional.write_roots;
        let domains = additional.domains;
        let allowed = permissions.requestable();
        ensure!(
            read.is_empty() || allowed.read_roots,
            "policy_denied: additional read roots unavailable"
        );
        ensure!(
            write.is_empty() || allowed.write_roots,
            "policy_denied: additional write roots unavailable"
        );
        ensure!(
            domains.is_empty() || allowed.domains,
            "capability_unavailable: scoped proxy access unavailable"
        );
        let authority = permissions
            .sandbox_authority
            .clone()
            .context("sandbox_unavailable")?;
        let mode = permissions.effective_sandbox_mode();
        ensure!(
            dunce::canonicalize(root)? == authority.workspace_root,
            "policy_denied: different workspace"
        );
        authority.verify()?;
        normalize_roots(&mut read, authority.policy.read_roots.as_deref())?;
        normalize_roots(&mut write, authority.policy.write_roots.as_deref())?;
        let mut resources = authority.resources.clone();
        for path in read.iter().chain(&write) {
            ensure!(
                !within(path, &authority.workspace_root),
                "policy_denied: {} is already inside the workspace; set sandboxPermissions=use_default and omit additionalPermissions",
                path.display()
            );
            // An ancestor adds access to siblings. The backend keeps the
            // workspace's own mount and all protected paths more specific.
            ensure!(
                !overlap(path, &authority.settings_file)
                    && !resources
                        .deny_read
                        .iter()
                        .any(|denied| within(path, denied)),
                "policy_denied: directory overlaps a protected resource"
            );
        }
        for path in &write {
            ensure!(
                !resources
                    .tool_roots
                    .iter()
                    .chain(&authority.resources.read_roots)
                    .any(|tool| overlap(path, tool))
                    && !read
                        .iter()
                        .any(|other| within(path, other) && within(other, path))
                    && !resources
                        .deny_write
                        .iter()
                        .any(|denied| within(path, denied)),
                "policy_denied: write root overlaps a read-only resource"
            );
        }
        let mut items = Vec::new();
        for path in &read {
            items.push(Resource::Read(Arc::new(Directory::open(path)?)));
        }
        for path in &write {
            items.push(Resource::Write(Arc::new(Directory::open(path)?)));
        }
        items.extend(domains.iter().cloned().map(Resource::Domain));
        resources.read_roots = read;
        resources.write_roots = write;
        if !domains.is_empty() {
            if !authority.policy.domains.is_empty() {
                let allowed = targets(&authority.policy.domains)?;
                ensure!(
                    domains.iter().all(|domain| allowed.contains(domain)),
                    "policy_denied: proxy target outside host policy"
                );
            }
            resources.domains.clone_from(&domains);
        }
        Sandbox::probe(&authority.sdk_config(mode, &resources)?).context(
            "sandbox_unavailable: cannot start the sandbox with the requested resources",
        )?;
        Ok(Self {
            authority,
            resources,
            items,
            requested_domains: domains,
            mode,
        })
    }

    // The host's default proxy destinations are not part of a directory request.
    pub(crate) fn additional_permissions(&self) -> Value {
        json!({
            "fileSystem":{"readRoots":self.resources.read_roots,"writeRoots":self.resources.write_roots},
            "network":{"domains":self.requested_domains.iter().map(|v| format!("{}:{}",v.host,v.port)).collect::<Vec<_>>()}
        })
    }

    pub(crate) fn approval_input(&self, input: &Value) -> Value {
        let mut input = input.clone();
        input["additionalPermissions"] = self.additional_permissions();
        input["approvalScope"] = json!({"workspace":self.authority.workspace_root, "host": std::env::consts::OS,
            "backend": backend_name(), "policyVersion": self.authority.version, "mode":self.mode});
        input
    }

    pub(crate) async fn request(
        self,
        input: &Value,
        permissions: &mut SessionPermissions,
        client: &crate::runtime::InteractionClient,
        cancellation: &CancellationToken,
    ) -> Result<Value> {
        use crate::runtime::{InteractionKind, InteractionResponse, PermissionDecision};
        let mut grants = permissions.resources.clone();
        grants.check(permissions)?;
        grants.authority = Some(self.authority.clone());
        let mut turn = AdditionalPermissions::default();
        let mut session = AdditionalPermissions::default();
        let mut denied = AdditionalPermissions::default();
        let mut approval = self.approval_input(input);
        for item in self.items {
            // Repeated requests must not accumulate directory handles or
            // shorten an existing session grant to the remaining turn.
            if grants.session.iter().any(|grant| grant.same_scope(&item)) {
                item.add_to(&mut session);
                continue;
            }
            let mut extra = AdditionalPermissions::default();
            item.add_to(&mut extra);
            approval["additionalPermissions"] = extra.value();
            let kind = InteractionKind::Permission {
                tool_name: REQUEST_PERMISSIONS.into(),
                input: approval.clone(),
                reason: Some(
                    "Allow this resource for default sandboxed commands in this turn or session?"
                        .into(),
                ),
                prefix_rule: None,
                requested_by: None,
                owner_only: true,
                once_only: false,
            };
            let response = tokio::select! {
                biased;
                _ = permissions.approval_lifetime.cancelled() => bail!("grant_expired: session permissions changed"),
                _ = cancellation.cancelled() => bail!("Operation aborted"),
                result = client.request(kind) => result?,
            };
            match response {
                InteractionResponse::Permission(PermissionDecision::AllowTurn) => {
                    item.add_to(&mut turn);
                    if !grants.turn.iter().any(|grant| grant.same_scope(&item)) {
                        grants.turn.push(item);
                    }
                }
                InteractionResponse::Permission(PermissionDecision::AllowResourcesSession) => {
                    item.add_to(&mut session);
                    grants.turn.retain(|grant| !grant.same_scope(&item));
                    grants.session.push(item);
                }
                InteractionResponse::Permission(PermissionDecision::Deny) => {
                    item.add_to(&mut denied)
                }
                _ => bail!("approval_denied: expected a sandbox resource decision"),
            }
        }
        // Commit only after the approved subset and previous grants have
        // passed the same backend admission checks as an inline command.
        let snapshot = permissions.clone();
        let grants = tokio::task::spawn_blocking(move || {
            if grants.active() {
                grants.check(&snapshot)?;
                Self::prepare(
                    grants.additional(),
                    &self.authority.workspace_root,
                    &snapshot,
                )?;
                grants.check(&snapshot)?;
            }
            anyhow::Ok(grants)
        })
        .await??;
        ensure!(
            !permissions.approval_lifetime.is_cancelled() && !cancellation.is_cancelled(),
            "grant_expired: request cancelled"
        );
        permissions.resources = grants;
        Ok(json!({"turn":turn.value(),"session":session.value(),"denied":denied.value()}))
    }
}

/// Constructed only by the approval gate. The handle never crosses the tool
/// protocol or enters the reusable session approval cache.
#[derive(Debug)]
pub struct ScopedGrant {
    pub(crate) scope: PreparedResources,
    command: String,
    lifetime: CancellationToken,
    turn: Option<CancellationToken>,
    used: AtomicBool,
}

impl ScopedGrant {
    pub(crate) fn prepare(
        command: String,
        additional: AdditionalPermissions,
        root: &Path,
        permissions: &SessionPermissions,
    ) -> Result<Self> {
        Ok(Self {
            scope: PreparedResources::prepare(additional, root, permissions)?,
            command,
            lifetime: permissions.approval_lifetime.clone(),
            turn: None,
            used: AtomicBool::new(false),
        })
    }

    pub(crate) fn for_default(
        command: String,
        root: &Path,
        permissions: &SessionPermissions,
    ) -> Result<Self> {
        let grants = &permissions.resources;
        let turn = (!grants.turn.is_empty() && !grants.turn_lifetime.is_cancelled())
            .then(|| grants.turn_lifetime.clone());
        grants.check(permissions)?;
        let approved = grants.additional();
        let mut grant = Self::prepare(command, approved.clone(), root, permissions)?;
        // Admission normalizes paths again. Do not follow a newly introduced
        // alias or replace the handles the owner actually approved.
        ensure!(
            grant.scope.resources.read_roots == approved.read_roots
                && grant.scope.resources.write_roots == approved.write_roots,
            "grant_expired: approved directory alias changed"
        );
        grant.scope.items = grants.active_resources().cloned().collect();
        grant.turn = turn;
        grant.verify()?;
        Ok(grant)
    }

    /// The directories and hosts this grant adds to the command.
    pub(crate) fn approved(&self) -> AdditionalPermissions {
        AdditionalPermissions {
            read_roots: self.scope.resources.read_roots.clone(),
            write_roots: self.scope.resources.write_roots.clone(),
            domains: self.scope.requested_domains.clone(),
        }
    }

    pub(super) fn expired(&self) -> bool {
        self.lifetime.is_cancelled()
            || self
                .turn
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled)
    }

    pub(super) fn consume(
        &self,
        authority: &SandboxAuthority,
        mode: SandboxMode,
        command: &str,
        cwd: &ToolPath,
    ) -> Result<()> {
        ensure!(
            std::ptr::eq(authority, &*self.scope.authority)
                && self.command == command
                && mode == self.scope.mode
                && dunce::canonicalize(cwd.as_str())? == authority.workspace_root
                && !self.expired()
                && !self.used.swap(true, Ordering::AcqRel),
            "grant_expired: scoped authorization is stale or already consumed"
        );
        self.verify()
    }

    pub(super) fn verify(&self) -> Result<()> {
        self.scope.authority.verify()?;
        self.verify_items()
    }

    /// Verifies the grant as [`Self::verify`] does, and pins the workspace
    /// and every approved directory until the command has started.
    pub(super) fn pin(&self) -> Result<LaunchPins> {
        let mut pins = self.scope.authority.pin()?;
        ensure!(
            !self.expired(),
            "grant_expired: session permissions changed"
        );
        for item in &self.scope.items {
            pins.0.extend(item.confirm(true)?);
        }
        Ok(pins)
    }

    fn verify_items(&self) -> Result<()> {
        ensure!(
            !self.expired(),
            "grant_expired: session permissions changed"
        );
        for item in &self.scope.items {
            item.verify()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A session holds its approved directories without keeping the user
    /// from moving them, and the next check finds the move. A pinned
    /// directory cannot be renamed on Windows, so nothing can take its path
    /// between the last check and the launch.
    #[test]
    fn a_held_directory_can_move_but_a_pinned_one_cannot_on_windows() {
        let root = tempfile::tempdir().unwrap();
        let approved = dunce::canonicalize(root.path()).unwrap().join("approved");
        std::fs::create_dir(&approved).unwrap();
        let held = Directory::open(&approved).unwrap();
        let moved = approved.with_file_name("moved");

        let pin = held.pin().unwrap();
        let renamed = std::fs::rename(&approved, &moved);
        assert_eq!(renamed.is_err(), cfg!(windows), "{renamed:?}");
        drop(pin);
        if cfg!(windows) {
            std::fs::rename(&approved, &moved).unwrap();
        }

        std::fs::create_dir(&approved).unwrap();
        let error = held.check().unwrap_err();
        assert!(
            format!("{error:#}").contains("identity changed"),
            "{error:#}"
        );
    }
}
