//! Release update checks and verified self-update for Vanora installations.
//!
//! Queries GitHub Releases for newer versions, caches background check results
//! for 24 hours under `<agent-dir>/cache/update-check.json`, verifies downloaded
//! release archives against `SHA256SUMS`, extracts the target binary in pure
//! Rust, and atomically replaces the installed executable.

use std::{
    env,
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use flate2::{
    Crc,
    read::{DeflateDecoder, GzDecoder},
};
use futures_util::StreamExt;
use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use url::Url;
use uuid::Uuid;

use crate::runtime::settings::{read_settings_value_at, set_settings_value_at};

/// Default GitHub repository serving Vanora releases.
pub const DEFAULT_GITHUB_REPO: &str = "VANORA-Team/vanora";
/// Default GitHub REST API base URL.
pub const DEFAULT_GITHUB_API_URL: &str = "https://api.github.com";
/// Environment variable overriding the GitHub REST API base URL (used in tests and mirrors).
pub const UPDATE_API_URL_ENV: &str = "VANORA_UPDATE_API_URL";
/// Environment variable overriding the `owner/repo` release source.
pub const UPDATE_REPO_ENV: &str = "VANORA_UPDATE_REPO";
/// Environment variable disabling automatic update checks when set to a truthy value.
pub const NO_UPDATE_CHECK_ENV: &str = "VANORA_NO_UPDATE_CHECK";
/// Environment variable explicitly enabling or disabling automatic update checks.
pub const UPDATE_CHECK_ENV: &str = "VANORA_UPDATE_CHECK";
/// Settings key in `settings.json` controlling automatic background update checks.
pub const CHECK_FOR_UPDATES_SETTING: &str = "checkForUpdates";
/// Cache TTL for background startup update checks (24 hours).
pub const UPDATE_CACHE_TTL_SECS: u64 = 24 * 60 * 60;

const CHECKSUMS_ASSET_NAME: &str = "SHA256SUMS";
const MAX_METADATA_BYTES: usize = 2 * 1024 * 1024;
const MAX_CHECKSUMS_BYTES: usize = 64 * 1024;
const MAX_UPDATE_ARCHIVE_BYTES: u64 = 256 * 1024 * 1024;
const MAX_EXTRACTED_BINARY_BYTES: u64 = 256 * 1024 * 1024;
const API_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const BACKGROUND_CHECK_TIMEOUT: Duration = Duration::from_secs(10);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(300);

/// Archive or installer packaging format for a release asset.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ArchiveKind {
    TarGz,
    Zip,
    MacosPkg,
}

/// Resolved release target for the current platform and installation layout.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InstallTarget {
    /// Rust target triple (for example `x86_64-unknown-linux-gnu`).
    pub triple: &'static str,
    /// Release asset filename in GitHub Releases and `SHA256SUMS`.
    pub asset_name: String,
    /// Packaging format of [`Self::asset_name`].
    pub archive_kind: ArchiveKind,
    /// Executable filename expected inside the archive (empty for `.pkg`).
    pub binary_name: &'static str,
}

/// Compact notice delivered to interactive UIs when a newer release exists.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateNotice {
    pub current_version: String,
    pub latest_version: String,
    pub latest_tag: String,
    pub release_url: String,
    pub prerelease: bool,
}

/// Options controlling a release update check.
#[derive(Clone, Debug)]
pub struct CheckOptions {
    /// Override the compiled package version (defaults to `env!("CARGO_PKG_VERSION")`).
    pub current_version: String,
    /// Explicit `--pre` flag requesting pre-releases even from a stable build.
    pub explicit_prerelease: bool,
    /// Specific release version or tag (`0.1.0-rc.2` or `v0.1.0-rc.2`).
    pub requested_version: Option<String>,
    /// GitHub API base URL (defaults to `VANORA_UPDATE_API_URL` or `https://api.github.com`).
    pub api_url: String,
    /// GitHub repository `owner/repo` (defaults to `VANORA_UPDATE_REPO` or `VANORA-Team/vanora`).
    pub repo: String,
    /// Optional Vanora user config directory used to persist `cache/update-check.json`.
    pub user_config_dir: Option<PathBuf>,
    /// HTTP timeout for metadata queries.
    pub timeout: Duration,
    /// Optional target override (defaults to the running executable's platform target).
    pub target: Option<InstallTarget>,
}

impl CheckOptions {
    /// Build check options using environment defaults and the compiled Vanora version.
    pub fn from_env(user_config_dir: Option<PathBuf>, explicit_prerelease: bool) -> Self {
        Self {
            current_version: env!("CARGO_PKG_VERSION").to_owned(),
            explicit_prerelease,
            requested_version: None,
            api_url: configured_api_url(),
            repo: configured_repo(),
            user_config_dir,
            timeout: API_REQUEST_TIMEOUT,
            target: current_executable_path()
                .ok()
                .and_then(|path| detect_target_for_exe(&path)),
        }
    }
}

/// Outcome of checking GitHub Releases for updates.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateCheckOutcome {
    pub current_version: String,
    pub include_prerelease: bool,
    pub latest_version: Option<String>,
    pub latest_tag: Option<String>,
    pub release_url: Option<String>,
    pub prerelease: bool,
    pub update_available: bool,
    pub asset_name: Option<String>,
    pub asset_available: bool,
    pub from_cache: bool,
}

impl UpdateCheckOutcome {
    /// Convert an available update into a compact UI notice.
    pub fn into_notice(self) -> Option<UpdateNotice> {
        if !self.update_available {
            return None;
        }
        Some(UpdateNotice {
            current_version: self.current_version,
            latest_version: self.latest_version?,
            latest_tag: self.latest_tag?,
            release_url: self.release_url?,
            prerelease: self.prerelease,
        })
    }
}

/// Options controlling a self-update installation.
#[derive(Clone, Debug)]
pub struct SelfUpdateOptions {
    pub check: CheckOptions,
    /// Reinstall even when the target version equals the current version.
    pub force: bool,
    /// Whether macOS `.pkg` installations may run `/usr/sbin/installer` (or `sudo`).
    pub allow_interactive_privileged_install: bool,
}

impl SelfUpdateOptions {
    /// Build self-update options from environment defaults.
    pub fn from_env(
        user_config_dir: Option<PathBuf>,
        explicit_prerelease: bool,
        requested_version: Option<String>,
        force: bool,
        allow_interactive_privileged_install: bool,
    ) -> Self {
        let mut check = CheckOptions::from_env(user_config_dir, explicit_prerelease);
        check.requested_version = requested_version;
        Self {
            check,
            force,
            allow_interactive_privileged_install,
        }
    }
}

/// Installation state returned by [`perform_self_update`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SelfUpdateStatus {
    /// Already running the latest (or requested) version.
    UpToDate,
    /// Replaced the installed executable (or installed the macOS `.pkg`) successfully.
    Updated,
    /// Verified a macOS `.pkg` installer on disk; privileged installation must be run manually.
    StagedPkg,
}

/// Outcome of a self-update run.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SelfUpdateOutcome {
    pub status: SelfUpdateStatus,
    pub current_version: String,
    pub target_version: String,
    pub target_tag: String,
    pub release_url: String,
    pub asset_name: String,
    pub sha256: Option<String>,
    pub executable_path: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub staged_pkg_path: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub install_command: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct CachedUpdateCheck {
    checked_at_unix_secs: u64,
    current_version: String,
    include_prerelease: bool,
    latest_version: Option<String>,
    latest_tag: Option<String>,
    release_url: Option<String>,
    prerelease: bool,
    asset_name: Option<String>,
    asset_available: bool,
}

#[derive(Clone, Debug, Deserialize)]
struct GithubRelease {
    tag_name: String,
    html_url: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<GithubAsset>,
}

#[derive(Clone, Debug, Deserialize)]
struct GithubAsset {
    name: String,
    browser_download_url: String,
}

/// Resolve whether automatic update checks should include pre-releases.
///
/// Running a pre-release build (such as `0.1.0-rc.1`) automatically follows
/// subsequent release candidates and the final release. Stable builds stay on
/// stable releases unless `explicit_prerelease` is requested.
pub fn should_include_prerelease(explicit_prerelease: bool, current: &Version) -> bool {
    explicit_prerelease || !current.pre.is_empty()
}

/// Resolve the configured GitHub API base URL.
pub fn configured_api_url() -> String {
    env::var(UPDATE_API_URL_ENV)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| DEFAULT_GITHUB_API_URL.to_owned())
}

/// Resolve the configured `owner/repo` release source.
pub fn configured_repo() -> String {
    env::var(UPDATE_REPO_ENV)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| DEFAULT_GITHUB_REPO.to_owned())
}

/// Resolve whether automatic startup update checks are enabled for `user_config_dir`.
///
/// `VANORA_NO_UPDATE_CHECK` and `VANORA_UPDATE_CHECK` override `checkForUpdates`
/// in `<user_config_dir>/settings.json`, which defaults to `true`.
pub fn is_update_check_enabled(user_config_dir: &Path) -> bool {
    let no_check = env::var(NO_UPDATE_CHECK_ENV).ok();
    let explicit = env::var(UPDATE_CHECK_ENV).ok();
    let stored = read_update_check_setting(user_config_dir).ok().flatten();
    resolve_update_check_enabled(stored, no_check.as_deref(), explicit.as_deref())
}

/// Read `checkForUpdates` from `<user_config_dir>/settings.json`.
pub fn read_update_check_setting(user_config_dir: &Path) -> Result<Option<bool>> {
    let settings = read_settings_value_at(&user_config_dir.join("settings.json"))?;
    Ok(settings
        .get(CHECK_FOR_UPDATES_SETTING)
        .and_then(serde_json::Value::as_bool))
}

/// Persist `checkForUpdates` in `<user_config_dir>/settings.json`.
pub fn set_update_check_enabled(user_config_dir: &Path, enabled: Option<bool>) -> Result<()> {
    set_settings_value_at(
        &user_config_dir.join("settings.json"),
        CHECK_FOR_UPDATES_SETTING,
        enabled.map(serde_json::Value::Bool),
    )
}

fn resolve_update_check_enabled(
    stored: Option<bool>,
    no_update_check_env: Option<&str>,
    update_check_env: Option<&str>,
) -> bool {
    if no_update_check_env.and_then(parse_bool_flag) == Some(true) {
        return false;
    }
    if let Some(flag) = update_check_env.and_then(parse_bool_flag) {
        return flag;
    }
    stored.unwrap_or(true)
}

fn parse_bool_flag(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// Remove a leftover `.old` executable left behind by a previous Windows self-update.
pub fn cleanup_previous_executable() {
    #[cfg(windows)]
    {
        if let Ok(exe) = current_executable_path() {
            let old = windows_old_executable_path(&exe);
            let _ = fs::remove_file(old);
        }
    }
}

/// Resolve the canonical on-disk path of the running `vanora` executable.
pub fn current_executable_path() -> Result<PathBuf> {
    let exe = env::current_exe().context("resolve current vanora executable path")?;
    canonicalize_executable_path(&exe)
}

fn canonicalize_executable_path(exe: &Path) -> Result<PathBuf> {
    if let Ok(canonical) = dunce::canonicalize(exe) {
        return Ok(canonical);
    }
    // On Linux, `/proc/self/exe` gains a ` (deleted)` suffix once replaced in place.
    #[cfg(target_os = "linux")]
    if let Some(raw) = exe.to_str()
        && let Some(stripped) = raw.strip_suffix(" (deleted)")
    {
        let candidate = Path::new(stripped);
        if let Ok(canonical) = dunce::canonicalize(candidate) {
            return Ok(canonical);
        }
    }
    Ok(exe.to_path_buf())
}

/// Detect whether `exe_path` resides inside a macOS `.app` bundle (`*.app/Contents/MacOS/*`).
pub fn is_macos_app_bundle_exe(exe_path: &Path) -> bool {
    let Some(macos_dir) = exe_path.parent() else {
        return false;
    };
    if macos_dir.file_name().and_then(|name| name.to_str()) != Some("MacOS") {
        return false;
    }
    let Some(contents_dir) = macos_dir.parent() else {
        return false;
    };
    if contents_dir.file_name().and_then(|name| name.to_str()) != Some("Contents") {
        return false;
    }
    let Some(app_dir) = contents_dir.parent() else {
        return false;
    };
    app_dir
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.ends_with(".app"))
}

/// Determine the release asset target for `exe_path` on the compiled platform.
pub fn detect_target_for_exe(exe_path: &Path) -> Option<InstallTarget> {
    detect_target_for_platform(
        env::consts::OS,
        env::consts::ARCH,
        cfg!(target_endian = "little"),
        is_macos_app_bundle_exe(exe_path),
    )
}

fn detect_target_for_platform(
    os: &str,
    arch: &str,
    little_endian: bool,
    macos_app_bundle: bool,
) -> Option<InstallTarget> {
    match (os, arch) {
        ("android", "aarch64") => Some(InstallTarget {
            triple: "aarch64-linux-android",
            asset_name: "vanora-aarch64-linux-android.tar.gz".to_owned(),
            archive_kind: ArchiveKind::TarGz,
            binary_name: "vanora",
        }),
        ("android", "x86_64") => Some(InstallTarget {
            triple: "x86_64-linux-android",
            asset_name: "vanora-x86_64-linux-android.tar.gz".to_owned(),
            archive_kind: ArchiveKind::TarGz,
            binary_name: "vanora",
        }),
        ("linux", "x86_64") => Some(InstallTarget {
            triple: "x86_64-unknown-linux-gnu",
            asset_name: "vanora-x86_64-unknown-linux-gnu.tar.gz".to_owned(),
            archive_kind: ArchiveKind::TarGz,
            binary_name: "vanora",
        }),
        ("linux", "aarch64") => Some(InstallTarget {
            triple: "aarch64-unknown-linux-gnu",
            asset_name: "vanora-aarch64-unknown-linux-gnu.tar.gz".to_owned(),
            archive_kind: ArchiveKind::TarGz,
            binary_name: "vanora",
        }),
        ("linux", "loongarch64") => Some(InstallTarget {
            triple: "loongarch64-unknown-linux-gnu",
            asset_name: "vanora-loongarch64-unknown-linux-gnu.tar.gz".to_owned(),
            archive_kind: ArchiveKind::TarGz,
            binary_name: "vanora",
        }),
        ("linux", "powerpc64") if little_endian => Some(InstallTarget {
            triple: "powerpc64le-unknown-linux-gnu",
            asset_name: "vanora-powerpc64le-unknown-linux-gnu.tar.gz".to_owned(),
            archive_kind: ArchiveKind::TarGz,
            binary_name: "vanora",
        }),
        ("linux", "riscv64") => Some(InstallTarget {
            triple: "riscv64gc-unknown-linux-gnu",
            asset_name: "vanora-riscv64gc-unknown-linux-gnu.tar.gz".to_owned(),
            archive_kind: ArchiveKind::TarGz,
            binary_name: "vanora",
        }),
        ("macos", "aarch64") => Some(macos_target("aarch64-apple-darwin", macos_app_bundle)),
        ("macos", "x86_64") => Some(macos_target("x86_64-apple-darwin", macos_app_bundle)),
        ("windows", "x86_64") => Some(InstallTarget {
            triple: "x86_64-pc-windows-msvc",
            asset_name: "vanora-x86_64-pc-windows-msvc.zip".to_owned(),
            archive_kind: ArchiveKind::Zip,
            binary_name: "vanora.exe",
        }),
        ("windows", "aarch64") => Some(InstallTarget {
            triple: "aarch64-pc-windows-msvc",
            asset_name: "vanora-aarch64-pc-windows-msvc.zip".to_owned(),
            archive_kind: ArchiveKind::Zip,
            binary_name: "vanora.exe",
        }),
        _ => None,
    }
}

fn macos_target(triple: &'static str, app_bundle: bool) -> InstallTarget {
    if app_bundle {
        InstallTarget {
            triple,
            asset_name: format!("vanora-{triple}.pkg"),
            archive_kind: ArchiveKind::MacosPkg,
            binary_name: "",
        }
    } else {
        InstallTarget {
            triple,
            asset_name: format!("vanora-{triple}.tar.gz"),
            archive_kind: ArchiveKind::TarGz,
            binary_name: "vanora",
        }
    }
}

/// Return a cached background update check if fresh (< 24h), otherwise fetch and cache.
pub async fn cached_or_fetch_update_check(
    user_config_dir: &Path,
    explicit_prerelease: bool,
) -> Result<UpdateCheckOutcome> {
    let mut options =
        CheckOptions::from_env(Some(user_config_dir.to_path_buf()), explicit_prerelease);
    options.timeout = BACKGROUND_CHECK_TIMEOUT;
    cached_or_fetch_update_check_with(&options, now_unix_secs()).await
}

async fn cached_or_fetch_update_check_with(
    options: &CheckOptions,
    now_secs: u64,
) -> Result<UpdateCheckOutcome> {
    let current = parse_version(&options.current_version)?;
    let include_prerelease = should_include_prerelease(options.explicit_prerelease, &current);
    if let Some(dir) = &options.user_config_dir
        && let Some(cached) = read_fresh_cache(dir, &current, include_prerelease, now_secs)
    {
        return Ok(cached);
    }
    check_for_updates_at(options, now_secs).await
}

/// Query GitHub Releases directly for a newer (or specifically requested) version.
pub async fn check_for_updates(options: &CheckOptions) -> Result<UpdateCheckOutcome> {
    check_for_updates_at(options, now_unix_secs()).await
}

async fn check_for_updates_at(options: &CheckOptions, now_secs: u64) -> Result<UpdateCheckOutcome> {
    let current = parse_version(&options.current_version)?;
    let include_prerelease = should_include_prerelease(options.explicit_prerelease, &current);
    let client = build_http_client(options.timeout)?;
    let selected = resolve_release(&client, options, &current, include_prerelease).await?;

    let asset_name = options
        .target
        .as_ref()
        .map(|target| target.asset_name.clone());
    let outcome = match selected {
        Some((version, release)) => {
            let asset_available = asset_name
                .as_deref()
                .is_some_and(|name| find_asset(&release, name).is_some())
                && find_asset(&release, CHECKSUMS_ASSET_NAME).is_some();
            let update_available = version > current;
            UpdateCheckOutcome {
                current_version: current.to_string(),
                include_prerelease,
                latest_version: Some(version.to_string()),
                latest_tag: Some(release.tag_name),
                release_url: Some(release.html_url),
                prerelease: release.prerelease || !version.pre.is_empty(),
                update_available,
                asset_name,
                asset_available,
                from_cache: false,
            }
        }
        None => UpdateCheckOutcome {
            current_version: current.to_string(),
            include_prerelease,
            latest_version: None,
            latest_tag: None,
            release_url: None,
            prerelease: false,
            update_available: false,
            asset_name,
            asset_available: false,
            from_cache: false,
        },
    };

    if options.requested_version.is_none()
        && let Some(dir) = &options.user_config_dir
    {
        let _ = write_cache(dir, &outcome, now_secs);
    }
    Ok(outcome)
}

/// Download, verify against `SHA256SUMS`, and install an update for the running executable.
pub async fn perform_self_update(options: &SelfUpdateOptions) -> Result<SelfUpdateOutcome> {
    let exe_path = current_executable_path()?;
    perform_self_update_at(options, &exe_path).await
}

/// Perform self-update targeting an explicit executable path (used by tests and CLI/TUI).
pub async fn perform_self_update_at(
    options: &SelfUpdateOptions,
    exe_path: &Path,
) -> Result<SelfUpdateOutcome> {
    let current = parse_version(&options.check.current_version)?;
    let include_prerelease = should_include_prerelease(options.check.explicit_prerelease, &current);
    let target = options
        .check
        .target
        .clone()
        .or_else(|| detect_target_for_exe(exe_path))
        .ok_or_else(|| {
            anyhow!(
                "self-update has no official release asset for {}/{}",
                env::consts::OS,
                env::consts::ARCH
            )
        })?;

    let metadata_client = build_http_client(options.check.timeout)?;
    let (target_version, release) = resolve_release(
        &metadata_client,
        &options.check,
        &current,
        include_prerelease,
    )
    .await?
    .ok_or_else(|| anyhow!("no matching Vanora release found in {}", options.check.repo))?;

    let should_install = if options.check.requested_version.is_some() {
        options.force || target_version != current
    } else {
        options.force || target_version > current
    };

    if !should_install {
        if options.check.requested_version.is_none()
            && let Some(dir) = &options.check.user_config_dir
        {
            let outcome = UpdateCheckOutcome {
                current_version: current.to_string(),
                include_prerelease,
                latest_version: Some(target_version.to_string()),
                latest_tag: Some(release.tag_name.clone()),
                release_url: Some(release.html_url.clone()),
                prerelease: release.prerelease || !target_version.pre.is_empty(),
                update_available: false,
                asset_name: Some(target.asset_name.clone()),
                asset_available: find_asset(&release, &target.asset_name).is_some()
                    && find_asset(&release, CHECKSUMS_ASSET_NAME).is_some(),
                from_cache: false,
            };
            let _ = write_cache(dir, &outcome, now_unix_secs());
        }
        return Ok(SelfUpdateOutcome {
            status: SelfUpdateStatus::UpToDate,
            current_version: current.to_string(),
            target_version: target_version.to_string(),
            target_tag: release.tag_name,
            release_url: release.html_url,
            asset_name: target.asset_name,
            sha256: None,
            executable_path: exe_path.to_path_buf(),
            staged_pkg_path: None,
            install_command: None,
        });
    }

    if target.archive_kind != ArchiveKind::MacosPkg {
        probe_executable_dir_writable(exe_path)?;
    }

    let checksums_asset = find_asset(&release, CHECKSUMS_ASSET_NAME).ok_or_else(|| {
        anyhow!(
            "release {} is missing {CHECKSUMS_ASSET_NAME}; refusing unverified update",
            release.tag_name
        )
    })?;
    let archive_asset = find_asset(&release, &target.asset_name).ok_or_else(|| {
        anyhow!(
            "release {} does not include asset {}",
            release.tag_name,
            target.asset_name
        )
    })?;

    validate_remote_url(&checksums_asset.browser_download_url)?;
    validate_remote_url(&archive_asset.browser_download_url)?;

    let download_client = build_http_client(DOWNLOAD_TIMEOUT)?;
    let checksums_bytes = fetch_bounded_bytes(
        &download_client,
        &checksums_asset.browser_download_url,
        MAX_CHECKSUMS_BYTES as u64,
    )
    .await
    .with_context(|| format!("download {CHECKSUMS_ASSET_NAME} for {}", release.tag_name))?;
    let checksums_text = String::from_utf8(checksums_bytes)
        .with_context(|| format!("decode {CHECKSUMS_ASSET_NAME} as UTF-8"))?;
    let expected_sha256 =
        parse_sha256sums(&checksums_text, &target.asset_name).ok_or_else(|| {
            anyhow!(
                "{CHECKSUMS_ASSET_NAME} for {} does not list {}",
                release.tag_name,
                target.asset_name
            )
        })?;

    let (archive_bytes, actual_sha256) = fetch_and_hash_bytes(
        &download_client,
        &archive_asset.browser_download_url,
        MAX_UPDATE_ARCHIVE_BYTES,
    )
    .await
    .with_context(|| format!("download {} for {}", target.asset_name, release.tag_name))?;

    ensure!(
        actual_sha256 == expected_sha256,
        "SHA-256 mismatch for {}: expected {expected_sha256}, got {actual_sha256}",
        target.asset_name
    );

    match target.archive_kind {
        ArchiveKind::TarGz => {
            let binary = extract_binary_from_tar_gz(&archive_bytes, target.binary_name)
                .with_context(|| {
                    format!("extract {} from {}", target.binary_name, target.asset_name)
                })?;
            replace_executable_file(exe_path, &binary)?;
        }
        ArchiveKind::Zip => {
            let binary =
                extract_binary_from_zip(&archive_bytes, target.binary_name).with_context(|| {
                    format!("extract {} from {}", target.binary_name, target.asset_name)
                })?;
            replace_executable_file(exe_path, &binary)?;
        }
        ArchiveKind::MacosPkg => {
            let pkg_path = stage_macos_pkg(
                options.check.user_config_dir.as_deref(),
                &release.tag_name,
                &target.asset_name,
                &archive_bytes,
            )?;
            let install_cmd = format!(
                "sudo /usr/sbin/installer -pkg {} -target /",
                shell_words::quote(&pkg_path.display().to_string())
            );
            if options.allow_interactive_privileged_install {
                run_macos_pkg_installer(&pkg_path)?;
                let _ = fs::remove_file(&pkg_path);
            } else {
                return Ok(SelfUpdateOutcome {
                    status: SelfUpdateStatus::StagedPkg,
                    current_version: current.to_string(),
                    target_version: target_version.to_string(),
                    target_tag: release.tag_name,
                    release_url: release.html_url,
                    asset_name: target.asset_name,
                    sha256: Some(actual_sha256),
                    executable_path: exe_path.to_path_buf(),
                    staged_pkg_path: Some(pkg_path),
                    install_command: Some(install_cmd),
                });
            }
        }
    }

    if let Some(dir) = &options.check.user_config_dir {
        let refreshed = UpdateCheckOutcome {
            current_version: target_version.to_string(),
            include_prerelease: should_include_prerelease(
                options.check.explicit_prerelease,
                &target_version,
            ),
            latest_version: Some(target_version.to_string()),
            latest_tag: Some(release.tag_name.clone()),
            release_url: Some(release.html_url.clone()),
            prerelease: release.prerelease || !target_version.pre.is_empty(),
            update_available: false,
            asset_name: Some(target.asset_name.clone()),
            asset_available: true,
            from_cache: false,
        };
        let _ = write_cache(dir, &refreshed, now_unix_secs());
    }

    Ok(SelfUpdateOutcome {
        status: SelfUpdateStatus::Updated,
        current_version: current.to_string(),
        target_version: target_version.to_string(),
        target_tag: release.tag_name,
        release_url: release.html_url,
        asset_name: target.asset_name,
        sha256: Some(actual_sha256),
        executable_path: exe_path.to_path_buf(),
        staged_pkg_path: None,
        install_command: None,
    })
}

fn cache_path(user_config_dir: &Path) -> PathBuf {
    user_config_dir.join("cache").join("update-check.json")
}

fn read_fresh_cache(
    user_config_dir: &Path,
    current: &Version,
    include_prerelease: bool,
    now_secs: u64,
) -> Option<UpdateCheckOutcome> {
    let raw = fs::read_to_string(cache_path(user_config_dir)).ok()?;
    let cached: CachedUpdateCheck = serde_json::from_str(&raw).ok()?;
    if cached.current_version != current.to_string()
        || cached.include_prerelease != include_prerelease
    {
        return None;
    }
    if now_secs.saturating_sub(cached.checked_at_unix_secs) >= UPDATE_CACHE_TTL_SECS {
        return None;
    }
    let update_available = cached
        .latest_version
        .as_deref()
        .and_then(|version| Version::parse(version).ok())
        .is_some_and(|latest| latest > *current);
    Some(UpdateCheckOutcome {
        current_version: cached.current_version,
        include_prerelease: cached.include_prerelease,
        latest_version: cached.latest_version,
        latest_tag: cached.latest_tag,
        release_url: cached.release_url,
        prerelease: cached.prerelease,
        update_available,
        asset_name: cached.asset_name,
        asset_available: cached.asset_available,
        from_cache: true,
    })
}

fn write_cache(user_config_dir: &Path, outcome: &UpdateCheckOutcome, now_secs: u64) -> Result<()> {
    let path = cache_path(user_config_dir);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let payload = CachedUpdateCheck {
        checked_at_unix_secs: now_secs,
        current_version: outcome.current_version.clone(),
        include_prerelease: outcome.include_prerelease,
        latest_version: outcome.latest_version.clone(),
        latest_tag: outcome.latest_tag.clone(),
        release_url: outcome.release_url.clone(),
        prerelease: outcome.prerelease,
        asset_name: outcome.asset_name.clone(),
        asset_available: outcome.asset_available,
    };
    let serialized = serde_json::to_vec_pretty(&payload)?;
    let tmp = path.with_extension(format!("json.{}.tmp", Uuid::new_v4().simple()));
    fs::write(&tmp, serialized)?;
    if let Err(error) = fs::rename(&tmp, &path) {
        let _ = fs::remove_file(&tmp);
        return Err(error.into());
    }
    Ok(())
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

fn parse_version(raw: &str) -> Result<Version> {
    let trimmed = raw.trim().strip_prefix('v').unwrap_or(raw.trim());
    Version::parse(trimmed).with_context(|| format!("invalid semantic version {raw:?}"))
}

fn normalize_tag_input(raw: &str) -> Result<(Version, String)> {
    let version = parse_version(raw)?;
    Ok((version.clone(), format!("v{version}")))
}

fn validate_repo(repo: &str) -> Result<(&str, &str)> {
    let (owner, name) = repo
        .split_once('/')
        .ok_or_else(|| anyhow!("invalid GitHub repository {repo:?}; expected owner/repo"))?;
    let valid_part = |part: &str| {
        !part.is_empty()
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    ensure!(
        valid_part(owner) && valid_part(name),
        "invalid GitHub repository {repo:?}; expected owner/repo"
    );
    Ok((owner, name))
}

fn validate_remote_url(raw: &str) -> Result<Url> {
    let parsed = Url::parse(raw).with_context(|| format!("invalid URL {raw:?}"))?;
    match parsed.scheme() {
        "https" => Ok(parsed),
        "http" if is_loopback_host(parsed.host_str()) => Ok(parsed),
        _ => bail!("update URLs must use https:// (got {raw})"),
    }
}

fn is_loopback_host(host: Option<&str>) -> bool {
    matches!(host, Some("127.0.0.1" | "localhost" | "::1" | "[::1]"))
}

fn build_http_client(timeout: Duration) -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(concat!("vanora/", env!("CARGO_PKG_VERSION")))
        .timeout(timeout)
        .build()
        .context("build update HTTP client")
}

async fn resolve_release(
    client: &reqwest::Client,
    options: &CheckOptions,
    _current: &Version,
    include_prerelease: bool,
) -> Result<Option<(Version, GithubRelease)>> {
    let base = validate_remote_url(&options.api_url)?;
    let base = base.as_str().trim_end_matches('/');
    let (owner, name) = validate_repo(&options.repo)?;

    if let Some(requested) = &options.requested_version {
        let (version, tag) = normalize_tag_input(requested)?;
        let url = format!("{base}/repos/{owner}/{name}/releases/tags/{tag}");
        let response = client
            .get(&url)
            .header(reqwest::header::ACCEPT, "application/vnd.github+json")
            .send()
            .await
            .with_context(|| format!("fetch release {tag} from {url}"))?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            bail!("release {tag} was not found in {owner}/{name}");
        }
        let response = response
            .error_for_status()
            .with_context(|| format!("query release {tag} from {url}"))?;
        let bytes = read_response_bounded(response, MAX_METADATA_BYTES as u64, &url).await?;
        let release: GithubRelease = serde_json::from_slice(&bytes)
            .with_context(|| format!("parse release JSON from {url}"))?;
        ensure!(!release.draft, "release {tag} is still a draft");
        return Ok(Some((version, release)));
    }

    let url = format!("{base}/repos/{owner}/{name}/releases?per_page=30");
    let response = client
        .get(&url)
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .send()
        .await
        .with_context(|| format!("query releases from {url}"))?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    let response = response
        .error_for_status()
        .with_context(|| format!("query releases from {url}"))?;
    let bytes = read_response_bounded(response, MAX_METADATA_BYTES as u64, &url).await?;
    let releases: Vec<GithubRelease> = serde_json::from_slice(&bytes)
        .with_context(|| format!("parse releases JSON from {url}"))?;

    let mut best: Option<(Version, GithubRelease)> = None;
    for release in releases {
        if release.draft {
            continue;
        }
        let Ok(version) = parse_version(&release.tag_name) else {
            continue;
        };
        let is_pre = release.prerelease || !version.pre.is_empty();
        if is_pre && !include_prerelease {
            continue;
        }
        if best
            .as_ref()
            .is_none_or(|(best_ver, _)| version > *best_ver)
        {
            best = Some((version, release));
        }
    }
    Ok(best)
}

fn find_asset<'a>(release: &'a GithubRelease, name: &str) -> Option<&'a GithubAsset> {
    release.assets.iter().find(|asset| asset.name == name)
}

async fn fetch_bounded_bytes(client: &reqwest::Client, url: &str, limit: u64) -> Result<Vec<u8>> {
    let response = client
        .get(url)
        .send()
        .await
        .with_context(|| format!("request {url}"))?
        .error_for_status()
        .with_context(|| format!("download {url}"))?;
    read_response_bounded(response, limit, url).await
}

async fn fetch_and_hash_bytes(
    client: &reqwest::Client,
    url: &str,
    limit: u64,
) -> Result<(Vec<u8>, String)> {
    let response = client
        .get(url)
        .send()
        .await
        .with_context(|| format!("request {url}"))?
        .error_for_status()
        .with_context(|| format!("download {url}"))?;
    if let Some(length) = response.content_length() {
        ensure!(
            length <= limit,
            "download from {url} exceeds size limit ({length} > {limit} bytes)"
        );
    }
    let mut stream = response.bytes_stream();
    let mut bytes = Vec::new();
    let mut hasher = Sha256::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.with_context(|| format!("read response body from {url}"))?;
        let next_len = bytes.len() as u64 + chunk.len() as u64;
        ensure!(
            next_len <= limit,
            "download from {url} exceeds size limit ({limit} bytes)"
        );
        hasher.update(&chunk);
        bytes.extend_from_slice(&chunk);
    }
    Ok((bytes, hex_encode(&hasher.finalize())))
}

async fn read_response_bounded(
    response: reqwest::Response,
    limit: u64,
    url: &str,
) -> Result<Vec<u8>> {
    if let Some(length) = response.content_length() {
        ensure!(
            length <= limit,
            "response from {url} exceeds size limit ({length} > {limit} bytes)"
        );
    }
    let mut stream = response.bytes_stream();
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.with_context(|| format!("read response body from {url}"))?;
        let next_len = bytes.len() as u64 + chunk.len() as u64;
        ensure!(
            next_len <= limit,
            "response from {url} exceeds size limit ({limit} bytes)"
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Parse a GNU/BSD `SHA256SUMS` file and return the lowercase 64-hex digest for `asset_name`.
pub fn parse_sha256sums(contents: &str, asset_name: &str) -> Option<String> {
    for line in contents.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.splitn(2, char::is_whitespace);
        let hash = parts.next()?.trim();
        let file = parts.next()?.trim();
        let file = file.strip_prefix('*').unwrap_or(file);
        let file = file.strip_prefix("./").unwrap_or(file);
        if file == asset_name && hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

fn normalize_archive_entry_name(raw: &str) -> &str {
    raw.trim_start_matches("./").trim_start_matches('/')
}

fn matches_archive_binary(entry_name: &str, binary_name: &str) -> bool {
    let normalized = normalize_archive_entry_name(entry_name);
    if normalized == binary_name {
        return true;
    }
    // Also accept a single wrapping top-level directory (`<pkg>/vanora.exe`).
    normalized
        .rsplit_once('/')
        .is_some_and(|(dir, file)| !dir.is_empty() && !dir.contains('/') && file == binary_name)
}

/// Extract a single named binary from a `.tar.gz` release archive in pure Rust.
pub fn extract_binary_from_tar_gz(archive_bytes: &[u8], binary_name: &str) -> Result<Vec<u8>> {
    let mut decoder = GzDecoder::new(archive_bytes);
    let mut header = [0u8; 512];
    let mut pending_long_name: Option<String> = None;

    loop {
        if !read_exact_or_eof(&mut decoder, &mut header)? {
            break;
        }
        if header.iter().all(|&b| b == 0) {
            break;
        }
        verify_tar_checksum(&header)?;

        let size = parse_tar_size(&header[124..136])?;
        let typeflag = header[156];
        let padded_size = size
            .checked_add(511)
            .map(|n| (n / 512) * 512)
            .ok_or_else(|| anyhow!("tar entry size overflow"))?;
        let pad_bytes = padded_size - size;

        // GNU long filename extension (`L`) applies to the immediately following entry.
        if typeflag == b'L' {
            ensure!(size <= 64 * 1024, "tar long name entry exceeds limit");
            let mut raw_name = vec![0u8; size as usize];
            decoder.read_exact(&mut raw_name)?;
            skip_exact(&mut decoder, pad_bytes)?;
            let name = String::from_utf8_lossy(&raw_name)
                .trim_end_matches('\0')
                .to_owned();
            pending_long_name = Some(name);
            continue;
        }

        // Skip PAX extended headers (`x`/`g`) cleanly without confusing entry order.
        if typeflag == b'x' || typeflag == b'g' {
            skip_exact(&mut decoder, padded_size)?;
            continue;
        }

        let name = if let Some(long_name) = pending_long_name.take() {
            long_name
        } else {
            parse_tar_name(&header)
        };

        let is_regular = typeflag == 0 || typeflag == b'0';
        if is_regular && matches_archive_binary(&name, binary_name) {
            ensure!(size > 0, "tar entry {name:?} is empty");
            ensure!(
                size <= MAX_EXTRACTED_BINARY_BYTES,
                "tar entry {name:?} exceeds binary size limit ({size} bytes)"
            );
            let mut content = vec![0u8; size as usize];
            decoder
                .read_exact(&mut content)
                .with_context(|| format!("read {name:?} from tar archive"))?;
            return Ok(content);
        }

        skip_exact(&mut decoder, padded_size)?;
    }

    bail!("archive does not contain expected executable {binary_name:?}")
}

fn read_exact_or_eof(reader: &mut impl Read, buf: &mut [u8]) -> Result<bool> {
    let mut offset = 0;
    while offset < buf.len() {
        let n = reader.read(&mut buf[offset..])?;
        if n == 0 {
            if offset == 0 {
                return Ok(false);
            }
            bail!("unexpected EOF inside tar archive");
        }
        offset += n;
    }
    Ok(true)
}

fn skip_exact(reader: &mut impl Read, mut remaining: u64) -> Result<()> {
    let mut sink = [0u8; 8192];
    while remaining > 0 {
        let to_read = (remaining as usize).min(sink.len());
        let n = reader.read(&mut sink[..to_read])?;
        ensure!(n > 0, "unexpected EOF while skipping tar entry data");
        remaining -= n as u64;
    }
    Ok(())
}

fn verify_tar_checksum(header: &[u8; 512]) -> Result<()> {
    let expected = parse_tar_octal(&header[148..156])?;
    let mut actual: u64 = 0;
    for (index, &byte) in header.iter().enumerate() {
        actual += if (148..156).contains(&index) {
            u64::from(b' ')
        } else {
            u64::from(byte)
        };
    }
    ensure!(
        actual == expected,
        "invalid tar header checksum (expected {expected}, got {actual})"
    );
    Ok(())
}

fn parse_tar_size(field: &[u8]) -> Result<u64> {
    if field.first().is_some_and(|b| b & 0x80 != 0) {
        let mut value = u64::from(field[0] & 0x7f);
        for &byte in &field[1..] {
            value = (value << 8) | u64::from(byte);
        }
        return Ok(value);
    }
    parse_tar_octal(field)
}

fn parse_tar_octal(field: &[u8]) -> Result<u64> {
    let text = std::str::from_utf8(field)
        .context("tar octal field is not UTF-8")?
        .trim_matches(|c: char| c == '\0' || c.is_ascii_whitespace());
    if text.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(text, 8).with_context(|| format!("invalid tar octal field {text:?}"))
}

fn parse_tar_name(header: &[u8; 512]) -> String {
    let read_cstr = |slice: &[u8]| {
        let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
        String::from_utf8_lossy(&slice[..end]).into_owned()
    };
    let name = read_cstr(&header[0..100]);
    let prefix = read_cstr(&header[345..500]);
    if prefix.is_empty() {
        name
    } else {
        format!("{prefix}/{name}")
    }
}

/// Extract a single named binary from a `.zip` release archive in pure Rust.
pub fn extract_binary_from_zip(archive_bytes: &[u8], binary_name: &str) -> Result<Vec<u8>> {
    const EOCD_SIG: u32 = 0x0605_4b50;
    const CD_SIG: u32 = 0x0201_4b50;
    const LOCAL_SIG: u32 = 0x0403_4b50;

    ensure!(archive_bytes.len() >= 22, "zip archive is truncated");
    let search_start = archive_bytes.len().saturating_sub(22 + 65_535);
    let mut eocd_pos = None;
    for pos in (search_start..=archive_bytes.len() - 22).rev() {
        if read_u32_le(archive_bytes, pos)? == EOCD_SIG {
            let comment_len = usize::from(read_u16_le(archive_bytes, pos + 20)?);
            if pos + 22 + comment_len == archive_bytes.len() {
                eocd_pos = Some(pos);
                break;
            }
        }
    }
    let eocd_pos =
        eocd_pos.ok_or_else(|| anyhow!("zip end-of-central-directory record not found"))?;
    let entry_count = usize::from(read_u16_le(archive_bytes, eocd_pos + 10)?);
    let cd_size = read_u32_le(archive_bytes, eocd_pos + 12)? as usize;
    let cd_offset = read_u32_le(archive_bytes, eocd_pos + 16)? as usize;
    ensure!(
        cd_offset
            .checked_add(cd_size)
            .is_some_and(|end| end <= eocd_pos),
        "zip central directory bounds are invalid"
    );

    let mut cursor = cd_offset;
    for _ in 0..entry_count {
        ensure!(
            cursor + 46 <= cd_offset + cd_size,
            "truncated zip central directory"
        );
        ensure!(
            read_u32_le(archive_bytes, cursor)? == CD_SIG,
            "invalid zip central directory signature"
        );
        let method = read_u16_le(archive_bytes, cursor + 10)?;
        let expected_crc = read_u32_le(archive_bytes, cursor + 16)?;
        let compressed_size = read_u32_le(archive_bytes, cursor + 20)? as usize;
        let uncompressed_size = u64::from(read_u32_le(archive_bytes, cursor + 24)?);
        let name_len = usize::from(read_u16_le(archive_bytes, cursor + 28)?);
        let extra_len = usize::from(read_u16_le(archive_bytes, cursor + 30)?);
        let comment_len = usize::from(read_u16_le(archive_bytes, cursor + 32)?);
        let local_offset = read_u32_le(archive_bytes, cursor + 42)? as usize;

        let name_start = cursor + 46;
        let name_end = name_start + name_len;
        ensure!(name_end <= cd_offset + cd_size, "truncated zip entry name");
        let name = String::from_utf8_lossy(&archive_bytes[name_start..name_end]).replace('\\', "/");
        cursor = name_end + extra_len + comment_len;

        if !matches_archive_binary(&name, binary_name) {
            continue;
        }
        ensure!(uncompressed_size > 0, "zip entry {name:?} is empty");
        ensure!(
            uncompressed_size <= MAX_EXTRACTED_BINARY_BYTES,
            "zip entry {name:?} exceeds binary size limit ({uncompressed_size} bytes)"
        );
        ensure!(
            local_offset + 30 <= archive_bytes.len(),
            "truncated zip local header"
        );
        ensure!(
            read_u32_le(archive_bytes, local_offset)? == LOCAL_SIG,
            "invalid zip local file header signature"
        );
        let local_name_len = usize::from(read_u16_le(archive_bytes, local_offset + 26)?);
        let local_extra_len = usize::from(read_u16_le(archive_bytes, local_offset + 28)?);
        let data_start = local_offset + 30 + local_name_len + local_extra_len;
        let data_end = data_start
            .checked_add(compressed_size)
            .ok_or_else(|| anyhow!("zip entry data bounds overflow"))?;
        ensure!(
            data_end <= archive_bytes.len(),
            "truncated zip entry payload"
        );
        let compressed = &archive_bytes[data_start..data_end];

        let decoded = match method {
            0 => compressed.to_vec(),
            8 => {
                let mut out = Vec::with_capacity(uncompressed_size.min(64 * 1024 * 1024) as usize);
                let mut inflater =
                    DeflateDecoder::new(compressed).take(MAX_EXTRACTED_BINARY_BYTES + 1);
                inflater
                    .read_to_end(&mut out)
                    .with_context(|| format!("inflate zip entry {name:?}"))?;
                out
            }
            other => bail!("unsupported zip compression method {other} for {name:?}"),
        };

        ensure!(
            decoded.len() as u64 == uncompressed_size,
            "zip entry {name:?} length mismatch (expected {uncompressed_size}, got {})",
            decoded.len()
        );
        let mut crc = Crc::new();
        crc.update(&decoded);
        ensure!(
            crc.sum() == expected_crc,
            "zip entry {name:?} CRC-32 mismatch"
        );
        return Ok(decoded);
    }

    bail!("archive does not contain expected executable {binary_name:?}")
}

fn read_u16_le(bytes: &[u8], offset: usize) -> Result<u16> {
    let slice = bytes
        .get(offset..offset + 2)
        .ok_or_else(|| anyhow!("unexpected EOF reading u16 from zip"))?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32_le(bytes: &[u8], offset: usize) -> Result<u32> {
    let slice = bytes
        .get(offset..offset + 4)
        .ok_or_else(|| anyhow!("unexpected EOF reading u32 from zip"))?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn probe_executable_dir_writable(exe_path: &Path) -> Result<()> {
    let parent = exe_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| {
            anyhow!(
                "cannot determine install directory for {}",
                exe_path.display()
            )
        })?;
    let probe = parent.join(format!(
        ".vanora-update-probe-{}.tmp",
        Uuid::new_v4().simple()
    ));
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(_) => {
            let _ = fs::remove_file(&probe);
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            bail!(
                "cannot update {}: {} is not writable (permission denied; re-run with elevated privileges or reinstall in a user-writable directory)",
                exe_path.display(),
                parent.display()
            );
        }
        Err(error) => Err(error).with_context(|| {
            format!(
                "check write access to install directory {}",
                parent.display()
            )
        }),
    }
}

/// Atomically replace `exe_path` with `binary_bytes`.
pub fn replace_executable_file(exe_path: &Path, binary_bytes: &[u8]) -> Result<()> {
    let parent = exe_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| {
            anyhow!(
                "cannot determine install directory for {}",
                exe_path.display()
            )
        })?;
    let suffix = if cfg!(windows) { "new.exe" } else { "tmp" };
    let temp_path = parent.join(format!(
        ".vanora-update-{}.{suffix}",
        Uuid::new_v4().simple()
    ));

    let write_result = (|| -> Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
            .with_context(|| format!("create temporary file {}", temp_path.display()))?;
        file.write_all(binary_bytes)
            .with_context(|| format!("write updated executable to {}", temp_path.display()))?;
        file.sync_all()
            .with_context(|| format!("flush updated executable {}", temp_path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(exe_path)
                .map(|meta| meta.permissions().mode() | 0o100)
                .unwrap_or(0o755);
            fs::set_permissions(&temp_path, fs::Permissions::from_mode(mode)).with_context(
                || format!("set executable permissions on {}", temp_path.display()),
            )?;
        }
        Ok(())
    })();

    if let Err(error) = write_result {
        let _ = fs::remove_file(&temp_path);
        return Err(error);
    }

    #[cfg(not(windows))]
    {
        if let Err(error) = fs::rename(&temp_path, exe_path) {
            let _ = fs::remove_file(&temp_path);
            return Err(error)
                .with_context(|| format!("replace executable {}", exe_path.display()));
        }
        Ok(())
    }

    #[cfg(windows)]
    {
        let old_path = windows_old_executable_path(exe_path);
        let _ = fs::remove_file(&old_path);
        if exe_path.exists() {
            if let Err(error) = fs::rename(exe_path, &old_path) {
                let _ = fs::remove_file(&temp_path);
                return Err(error).with_context(|| {
                    format!(
                        "move running executable {} aside to {}",
                        exe_path.display(),
                        old_path.display()
                    )
                });
            }
            if let Err(error) = fs::rename(&temp_path, exe_path) {
                let _ = fs::rename(&old_path, exe_path);
                let _ = fs::remove_file(&temp_path);
                return Err(error)
                    .with_context(|| format!("install updated executable {}", exe_path.display()));
            }
            let _ = fs::remove_file(&old_path);
        } else if let Err(error) = fs::rename(&temp_path, exe_path) {
            let _ = fs::remove_file(&temp_path);
            return Err(error)
                .with_context(|| format!("install updated executable {}", exe_path.display()));
        }
        Ok(())
    }
}

#[cfg(any(windows, test))]
fn windows_old_executable_path(exe_path: &Path) -> PathBuf {
    let mut name = exe_path.as_os_str().to_os_string();
    name.push(".old");
    PathBuf::from(name)
}

fn stage_macos_pkg(
    user_config_dir: Option<&Path>,
    tag: &str,
    asset_name: &str,
    bytes: &[u8],
) -> Result<PathBuf> {
    let dir = match user_config_dir {
        Some(base) => base.join("cache").join("updates"),
        None => env::temp_dir().join("vanora-updates"),
    };
    fs::create_dir_all(&dir)
        .with_context(|| format!("create update staging directory {}", dir.display()))?;
    let safe_tag = tag.replace(['/', '\\'], "_");
    let pkg_path = dir.join(format!("{safe_tag}-{asset_name}"));
    let tmp_path = dir.join(format!(".{asset_name}.{}.tmp", Uuid::new_v4().simple()));
    let mut file = File::create(&tmp_path)
        .with_context(|| format!("stage macOS installer at {}", tmp_path.display()))?;
    file.write_all(bytes)?;
    file.sync_all()?;
    fs::rename(&tmp_path, &pkg_path)
        .with_context(|| format!("finalize staged installer {}", pkg_path.display()))?;
    Ok(pkg_path)
}

fn run_macos_pkg_installer(pkg_path: &Path) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        let is_root = unsafe { libc::geteuid() == 0 };
        let status = if is_root {
            std::process::Command::new("/usr/sbin/installer")
                .args(["-pkg"])
                .arg(pkg_path)
                .args(["-target", "/"])
                .status()
                .context("run /usr/sbin/installer")?
        } else {
            std::process::Command::new("sudo")
                .args(["/usr/sbin/installer", "-pkg"])
                .arg(pkg_path)
                .args(["-target", "/"])
                .status()
                .context("run sudo /usr/sbin/installer")?
        };
        ensure!(
            status.success(),
            "macOS installer exited with status {status}"
        );
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = pkg_path;
        bail!("macOS .pkg installer can only run on macOS")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, routing::get};
    use flate2::{Compression, write::DeflateEncoder, write::GzEncoder};
    use serde_json::json;

    fn build_tar_gz(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut tar = Vec::new();
        for (name, content) in entries {
            let mut header = [0u8; 512];
            let name_bytes = name.as_bytes();
            header[..name_bytes.len()].copy_from_slice(name_bytes);
            header[100..108].copy_from_slice(b"0000755\0");
            header[108..116].copy_from_slice(b"0000000\0");
            header[116..124].copy_from_slice(b"0000000\0");
            let size_octal = format!("{:011o}\0", content.len());
            header[124..136].copy_from_slice(size_octal.as_bytes());
            header[136..148].copy_from_slice(b"00000000000\0");
            header[148..156].fill(b' ');
            header[156] = b'0';
            header[257..263].copy_from_slice(b"ustar\0");
            header[263..265].copy_from_slice(b"00");
            let checksum: u32 = header.iter().map(|&b| u32::from(b)).sum();
            let checksum_octal = format!("{checksum:06o}\0 ");
            header[148..156].copy_from_slice(checksum_octal.as_bytes());
            tar.extend_from_slice(&header);
            tar.extend_from_slice(content);
            let rem = content.len() % 512;
            if rem != 0 {
                tar.resize(tar.len() + (512 - rem), 0);
            }
        }
        tar.resize(tar.len() + 1024, 0);
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(&tar).unwrap();
        encoder.finish().unwrap()
    }

    fn build_zip(entries: &[(&str, &[u8], bool)]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut central = Vec::new();
        for (name, content, deflate) in entries {
            let local_offset = out.len() as u32;
            let mut crc = Crc::new();
            crc.update(content);
            let crc32 = crc.sum();
            let (method, payload) = if *deflate {
                let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
                encoder.write_all(content).unwrap();
                (8u16, encoder.finish().unwrap())
            } else {
                (0u16, content.to_vec())
            };
            let name_bytes = name.as_bytes();
            // Local file header
            out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&method.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&crc32.to_le_bytes());
            out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            out.extend_from_slice(&(content.len() as u32).to_le_bytes());
            out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(&payload);

            // Central directory header
            central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&method.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&crc32.to_le_bytes());
            central.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            central.extend_from_slice(&(content.len() as u32).to_le_bytes());
            central.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u32.to_le_bytes());
            central.extend_from_slice(&local_offset.to_le_bytes());
            central.extend_from_slice(name_bytes);
        }
        let cd_offset = out.len() as u32;
        let cd_size = central.len() as u32;
        out.extend_from_slice(&central);
        // End of central directory
        out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        hex_encode(&Sha256::digest(bytes))
    }

    #[test]
    fn smart_channel_follows_prereleases_only_from_prerelease_or_explicit_flag() {
        let rc = Version::parse("0.1.0-rc.1").unwrap();
        let stable = Version::parse("0.1.0").unwrap();
        assert!(should_include_prerelease(false, &rc));
        assert!(!should_include_prerelease(false, &stable));
        assert!(should_include_prerelease(true, &stable));
    }

    #[test]
    fn platform_detection_covers_all_release_targets_and_macos_layouts() {
        let ppc = detect_target_for_platform("linux", "powerpc64", true, false).unwrap();
        assert_eq!(
            ppc.asset_name,
            "vanora-powerpc64le-unknown-linux-gnu.tar.gz"
        );
        assert!(detect_target_for_platform("linux", "powerpc64", false, false).is_none());

        let mac_pkg = detect_target_for_platform("macos", "aarch64", true, true).unwrap();
        assert_eq!(mac_pkg.archive_kind, ArchiveKind::MacosPkg);
        assert_eq!(mac_pkg.asset_name, "vanora-aarch64-apple-darwin.pkg");

        let mac_cli = detect_target_for_platform("macos", "aarch64", true, false).unwrap();
        assert_eq!(mac_cli.archive_kind, ArchiveKind::TarGz);
        assert_eq!(mac_cli.asset_name, "vanora-aarch64-apple-darwin.tar.gz");

        assert!(is_macos_app_bundle_exe(Path::new(
            "/Applications/Vanora.app/Contents/MacOS/vanora"
        )));
        assert!(!is_macos_app_bundle_exe(Path::new("/usr/local/bin/vanora")));

        let win = detect_target_for_platform("windows", "x86_64", true, false).unwrap();
        assert_eq!(win.archive_kind, ArchiveKind::Zip);
        assert_eq!(win.asset_name, "vanora-x86_64-pc-windows-msvc.zip");
        assert_eq!(win.binary_name, "vanora.exe");
        assert_eq!(
            windows_old_executable_path(Path::new("C:/bin/vanora.exe")),
            PathBuf::from("C:/bin/vanora.exe.old")
        );
    }

    #[test]
    fn extracts_binary_from_tar_gz_and_zip_archives() {
        let payload = b"#!/bin/sh\necho updated\n";
        let tar_gz = build_tar_gz(&[("LICENSE", b"gpl"), ("./vanora", payload)]);
        assert_eq!(
            extract_binary_from_tar_gz(&tar_gz, "vanora").unwrap(),
            payload
        );

        let zip_deflated = build_zip(&[
            ("LICENSE", b"gpl", false),
            ("vanora-dist/vanora.exe", payload, true),
        ]);
        assert_eq!(
            extract_binary_from_zip(&zip_deflated, "vanora.exe").unwrap(),
            payload
        );

        let mut corrupted = build_zip(&[("vanora-dist/vanora.exe", payload, false)]);
        let payload_offset = corrupted
            .windows(payload.len())
            .position(|window| window == payload)
            .unwrap();
        corrupted[payload_offset] ^= 0xff;
        let err = extract_binary_from_zip(&corrupted, "vanora.exe").unwrap_err();
        assert!(format!("{err:#}").contains("CRC-32 mismatch"), "{err:#}");
    }

    #[test]
    fn parses_sha256sums_and_rejects_remote_http_urls() {
        let hash = "a".repeat(64);
        let sums = format!(
            "# comment\n{hash}  vanora-x86_64-unknown-linux-gnu.tar.gz\n{} *vanora-x86_64-pc-windows-msvc.zip\n",
            "B".repeat(64)
        );
        assert_eq!(
            parse_sha256sums(&sums, "vanora-x86_64-unknown-linux-gnu.tar.gz").as_deref(),
            Some(hash.as_str())
        );
        assert_eq!(
            parse_sha256sums(&sums, "vanora-x86_64-pc-windows-msvc.zip").as_deref(),
            Some("b".repeat(64).as_str())
        );
        assert!(parse_sha256sums(&sums, "missing.tar.gz").is_none());

        assert!(validate_remote_url("https://api.github.com").is_ok());
        assert!(validate_remote_url("http://127.0.0.1:8080/test").is_ok());
        assert!(validate_remote_url("http://example.com/vanora.tar.gz").is_err());
    }

    #[test]
    fn update_check_setting_and_env_precedence() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read_update_check_setting(dir.path()).unwrap(), None);
        assert!(resolve_update_check_enabled(None, None, None));
        assert!(!resolve_update_check_enabled(
            Some(true),
            Some("1"),
            Some("1")
        ));
        assert!(!resolve_update_check_enabled(
            Some(true),
            None,
            Some("false")
        ));
        assert!(resolve_update_check_enabled(Some(false), None, Some("on")));

        set_update_check_enabled(dir.path(), Some(false)).unwrap();
        assert_eq!(read_update_check_setting(dir.path()).unwrap(), Some(false));
        set_update_check_enabled(dir.path(), Some(true)).unwrap();
        assert_eq!(read_update_check_setting(dir.path()).unwrap(), Some(true));
    }

    #[tokio::test]
    async fn end_to_end_check_cache_and_verified_self_update() {
        let new_binary = b"ELF-new-vanora-binary-v0.1.0-rc.2".to_vec();
        let archive = build_tar_gz(&[("LICENSE", b"gpl"), ("vanora", &new_binary)]);
        let archive_sha = sha256_hex(&archive);
        let asset_name = "vanora-x86_64-unknown-linux-gnu.tar.gz";

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");

        let sums = format!("{archive_sha}  {asset_name}\n");
        let releases_json = json!([
            {
                "tag_name": "v0.1.0-rc.2",
                "html_url": format!("{base}/releases/tag/v0.1.0-rc.2"),
                "draft": false,
                "prerelease": true,
                "assets": [
                    { "name": asset_name, "browser_download_url": format!("{base}/dl/{asset_name}") },
                    { "name": "SHA256SUMS", "browser_download_url": format!("{base}/dl/SHA256SUMS") }
                ]
            },
            {
                "tag_name": "v0.2.0-rc.1",
                "html_url": format!("{base}/releases/tag/v0.2.0-rc.1"),
                "draft": true,
                "prerelease": true,
                "assets": []
            }
        ]);
        let bad_sums_release = json!({
            "tag_name": "v0.1.0-rc.3",
            "html_url": format!("{base}/releases/tag/v0.1.0-rc.3"),
            "draft": false,
            "prerelease": true,
            "assets": [
                { "name": asset_name, "browser_download_url": format!("{base}/dl/{asset_name}") },
                { "name": "SHA256SUMS", "browser_download_url": format!("{base}/dl/BADSUMS") }
            ]
        });

        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_clone = std::sync::Arc::clone(&hits);
        let archive_clone = archive.clone();
        let app = Router::new()
            .route(
                "/repos/VANORA-Team/vanora/releases",
                get(move || {
                    let releases = releases_json.clone();
                    let hits = std::sync::Arc::clone(&hits_clone);
                    async move {
                        hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        axum::Json(releases)
                    }
                }),
            )
            .route(
                "/repos/VANORA-Team/vanora/releases/tags/v0.1.0-rc.3",
                get(move || {
                    let rel = bad_sums_release.clone();
                    async move { axum::Json(rel) }
                }),
            )
            .route(
                &format!("/dl/{asset_name}"),
                get(move || {
                    let bytes = archive_clone.clone();
                    async move { bytes }
                }),
            )
            .route(
                "/dl/SHA256SUMS",
                get(move || {
                    let text = sums.clone();
                    async move { text }
                }),
            )
            .route(
                "/dl/BADSUMS",
                get(move || {
                    let text = format!("{}  {asset_name}\n", "0".repeat(64));
                    async move { text }
                }),
            );

        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let temp = tempfile::tempdir().unwrap();
        let config_dir = temp.path().join("config");
        let exe_path = temp.path().join("bin").join("vanora");
        fs::create_dir_all(exe_path.parent().unwrap()).unwrap();
        fs::write(&exe_path, b"old-binary").unwrap();

        let target = InstallTarget {
            triple: "x86_64-unknown-linux-gnu",
            asset_name: asset_name.to_owned(),
            archive_kind: ArchiveKind::TarGz,
            binary_name: "vanora",
        };

        // Stable build ignores pre-releases by default.
        let stable_opts = CheckOptions {
            current_version: "0.1.0".to_owned(),
            explicit_prerelease: false,
            requested_version: None,
            api_url: base.clone(),
            repo: DEFAULT_GITHUB_REPO.to_owned(),
            user_config_dir: Some(config_dir.clone()),
            timeout: API_REQUEST_TIMEOUT,
            target: Some(target.clone()),
        };
        let stable_check = check_for_updates_at(&stable_opts, 1_000).await.unwrap();
        assert!(!stable_check.update_available);
        assert_eq!(stable_check.latest_version, None);

        // RC build sees v0.1.0-rc.2 and caches it for 24 hours.
        let rc_opts = CheckOptions {
            current_version: "0.1.0-rc.1".to_owned(),
            ..stable_opts.clone()
        };
        let first = cached_or_fetch_update_check_with(&rc_opts, 2_000)
            .await
            .unwrap();
        assert!(first.update_available);
        assert!(!first.from_cache);
        assert_eq!(first.latest_version.as_deref(), Some("0.1.0-rc.2"));
        let hits_after_first = hits.load(std::sync::atomic::Ordering::SeqCst);

        let cached = cached_or_fetch_update_check_with(&rc_opts, 2_000 + 3600)
            .await
            .unwrap();
        assert!(cached.from_cache);
        assert_eq!(cached.latest_version.as_deref(), Some("0.1.0-rc.2"));
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            hits_after_first
        );

        // Cache expires after 24 hours.
        let expired = cached_or_fetch_update_check_with(&rc_opts, 2_000 + UPDATE_CACHE_TTL_SECS)
            .await
            .unwrap();
        assert!(!expired.from_cache);
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            hits_after_first + 1
        );

        // Tampered SHA256SUMS is rejected without modifying the executable.
        let bad_opts = SelfUpdateOptions {
            check: CheckOptions {
                requested_version: Some("v0.1.0-rc.3".to_owned()),
                ..rc_opts.clone()
            },
            force: false,
            allow_interactive_privileged_install: false,
        };
        let err = perform_self_update_at(&bad_opts, &exe_path)
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("SHA-256 mismatch"), "{err:#}");
        assert_eq!(fs::read(&exe_path).unwrap(), b"old-binary");

        // Verified update replaces the executable atomically.
        let update_opts = SelfUpdateOptions {
            check: rc_opts,
            force: false,
            allow_interactive_privileged_install: false,
        };
        let outcome = perform_self_update_at(&update_opts, &exe_path)
            .await
            .unwrap();
        assert_eq!(outcome.status, SelfUpdateStatus::Updated);
        assert_eq!(outcome.target_version, "0.1.0-rc.2");
        assert_eq!(outcome.sha256.as_deref(), Some(archive_sha.as_str()));
        assert_eq!(fs::read(&exe_path).unwrap(), new_binary);

        server.abort();
    }
}
