//! Envelope encryption for Vanora's stored credentials (`auth.json`, `im.json`,
//! and `paired_hosts` in `state.sqlite`).
//!
//! Sensitive values are encrypted in-place with `AES-256-GCM` and domain-separated
//! associated data (`vanora-enc:v1:<base64url>`), while non-secret metadata stays
//! readable so status checks, expiry display, and logout/forget flows never require
//! unlocking a keyring.
//!
//! The 32-byte master key is resolved in priority order:
//! 1. `VANORA_CREDENTIALS_KEY` environment variable (HKDF-SHA256 derived).
//! 2. `systemd-creds` file `$CREDENTIALS_DIRECTORY/vanora-credentials-key`.
//! 3. An unlocked OS credential store (Linux `org.freedesktop.secrets`, macOS
//!    Keychain, or Windows DPAPI-wrapped `<vault_dir>/vault.key`).
//! 4. When none is available, writes silently fall back to user-only `0600` files.

use std::{
    collections::HashMap,
    env, fs,
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex, PoisonError},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, ensure};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use fs2::FileExt;
use ring::{
    aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey},
    hkdf,
    rand::{SecureRandom, SystemRandom},
};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::runtime::privacy::canonicalize_best_effort;

/// Prefix marking a field encrypted by the local secret vault.
pub(crate) const ENCRYPTED_PREFIX: &str = "vanora-enc:v1:";

const KEY_LEN: usize = 32;
const MIN_EXPLICIT_KEY_BYTES: usize = 16;
const NEGATIVE_CACHE_TTL: Duration = Duration::from_secs(30);
const KEYCHAIN_SERVICE: &str = "dev.vanora.credentials";
const SYSTEMD_CREDENTIAL_NAME: &str = "vanora-credentials-key";
const UNLOCK_ERROR_MESSAGE: &str = "encrypted credential could not be unlocked; unlock the system keyring or set VANORA_CREDENTIALS_KEY";

const HKDF_SALT: &[u8] = b"vanora:credentials-key:salt:v1";
const HKDF_INFO: &[u8] = b"vanora:secret-vault:aes-256-gcm:v1";

struct HkdfLen32;

impl hkdf::KeyType for HkdfLen32 {
    fn len(&self) -> usize {
        KEY_LEN
    }
}

enum CachedOsKey {
    Ready(Zeroizing<[u8; KEY_LEN]>),
    Unavailable(Instant),
}

enum OsLookup {
    Found(Zeroizing<[u8; KEY_LEN]>),
    NotFound,
    Unavailable,
}

static OS_KEY_CACHE: LazyLock<Mutex<HashMap<PathBuf, CachedOsKey>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[cfg(test)]
static TEST_VAULT_KEYS: LazyLock<Mutex<HashMap<PathBuf, Option<[u8; KEY_LEN]>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Scoped test-only override binding one temporary vault directory to an
/// in-memory master key without touching the host OS keyring or global env vars.
#[cfg(test)]
pub(crate) struct TestVaultGuard {
    dir: PathBuf,
    previous: Option<Option<[u8; KEY_LEN]>>,
}

#[cfg(test)]
impl Drop for TestVaultGuard {
    fn drop(&mut self) {
        let mut keys = TEST_VAULT_KEYS
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match self.previous {
            Some(previous) => {
                keys.insert(self.dir.clone(), previous);
            }
            None => {
                keys.remove(&self.dir);
            }
        }
    }
}

#[cfg(test)]
pub(crate) fn set_test_vault_key(vault_dir: &Path, key: Option<[u8; KEY_LEN]>) -> TestVaultGuard {
    let dir = normalize_vault_dir(vault_dir);
    let mut keys = TEST_VAULT_KEYS
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let previous = keys.insert(dir.clone(), key);
    TestVaultGuard { dir, previous }
}

/// Whether `value` carries the Vanora envelope encryption prefix.
pub(crate) fn is_encrypted(value: &str) -> bool {
    value.starts_with(ENCRYPTED_PREFIX)
}

/// Encrypt a non-empty string field when a vault master key is available.
///
/// Empty strings, values already carrying [`ENCRYPTED_PREFIX`], and environments
/// without an available master key return the original string unchanged.
pub(crate) fn encrypt_string_if_available(
    vault_dir: &Path,
    aad: &str,
    value: &str,
) -> Result<String> {
    if value.is_empty() || is_encrypted(value) {
        return Ok(value.to_owned());
    }
    let Some(key) = master_key_for_write(vault_dir)? else {
        return Ok(value.to_owned());
    };
    encrypt_bytes_with_key(&key, aad, value.as_bytes())
}

/// Decrypt a string field when it carries [`ENCRYPTED_PREFIX`].
///
/// Plaintext strings return immediately without probing any key store.
pub(crate) fn decrypt_string_if_encrypted(
    vault_dir: &Path,
    aad: &str,
    value: &str,
) -> Result<String> {
    if !is_encrypted(value) {
        return Ok(value.to_owned());
    }
    let key = master_key_for_read(vault_dir)?.ok_or_else(|| anyhow!(UNLOCK_ERROR_MESSAGE))?;
    let bytes = decrypt_bytes_with_key(&key, aad, value)?;
    String::from_utf8(bytes.to_vec()).context("decrypted credential is not valid UTF-8")
}

/// Encrypt raw secret bytes when a vault master key is available.
///
/// Returns `Ok(None)` when no master key is available so callers can keep their
/// existing plaintext representation.
pub(crate) fn encrypt_bytes_if_available(
    vault_dir: &Path,
    aad: &str,
    bytes: &[u8],
) -> Result<Option<String>> {
    let Some(key) = master_key_for_write(vault_dir)? else {
        return Ok(None);
    };
    Ok(Some(encrypt_bytes_with_key(&key, aad, bytes)?))
}

/// Decrypt an encrypted raw-byte secret carrying [`ENCRYPTED_PREFIX`].
pub(crate) fn decrypt_bytes(
    vault_dir: &Path,
    aad: &str,
    value: &str,
) -> Result<Zeroizing<Vec<u8>>> {
    let key = master_key_for_read(vault_dir)?.ok_or_else(|| anyhow!(UNLOCK_ERROR_MESSAGE))?;
    decrypt_bytes_with_key(&key, aad, value)
}

fn encrypt_bytes_with_key(key: &[u8; KEY_LEN], aad: &str, plaintext: &[u8]) -> Result<String> {
    let unbound =
        UnboundKey::new(&AES_256_GCM, key).map_err(|_| anyhow!("initialize AES-256-GCM key"))?;
    let sealing_key = LessSafeKey::new(unbound);
    let mut nonce_bytes = [0u8; NONCE_LEN];
    SystemRandom::new()
        .fill(&mut nonce_bytes)
        .map_err(|_| anyhow!("generate random AEAD nonce"))?;
    let mut in_out = Zeroizing::new(Vec::with_capacity(plaintext.len() + AES_256_GCM.tag_len()));
    in_out.extend_from_slice(plaintext);
    sealing_key
        .seal_in_place_append_tag(
            Nonce::assume_unique_for_key(nonce_bytes),
            Aad::from(aad.as_bytes()),
            &mut *in_out,
        )
        .map_err(|_| anyhow!("encrypt credential field"))?;
    let mut payload = Vec::with_capacity(NONCE_LEN + in_out.len());
    payload.extend_from_slice(&nonce_bytes);
    payload.extend_from_slice(&in_out);
    Ok(format!(
        "{ENCRYPTED_PREFIX}{}",
        URL_SAFE_NO_PAD.encode(payload)
    ))
}

fn decrypt_bytes_with_key(
    key: &[u8; KEY_LEN],
    aad: &str,
    value: &str,
) -> Result<Zeroizing<Vec<u8>>> {
    let encoded = value
        .strip_prefix(ENCRYPTED_PREFIX)
        .context("value is not a Vanora encrypted credential")?;
    let mut payload = Zeroizing::new(
        URL_SAFE_NO_PAD
            .decode(encoded)
            .context("decode encrypted credential payload")?,
    );
    ensure!(
        payload.len() >= NONCE_LEN + AES_256_GCM.tag_len(),
        "encrypted credential payload is truncated"
    );
    let nonce_bytes: [u8; NONCE_LEN] = payload[..NONCE_LEN]
        .try_into()
        .context("extract AEAD nonce")?;
    let unbound =
        UnboundKey::new(&AES_256_GCM, key).map_err(|_| anyhow!("initialize AES-256-GCM key"))?;
    let opening_key = LessSafeKey::new(unbound);
    let plaintext_len = opening_key
        .open_in_place(
            Nonce::assume_unique_for_key(nonce_bytes),
            Aad::from(aad.as_bytes()),
            &mut payload[NONCE_LEN..],
        )
        .map_err(|_| anyhow!("authenticate and decrypt credential field"))?
        .len();
    let mut plaintext = Zeroizing::new(Vec::with_capacity(plaintext_len));
    plaintext.extend_from_slice(&payload[NONCE_LEN..NONCE_LEN + plaintext_len]);
    Ok(plaintext)
}

fn normalize_vault_dir(vault_dir: &Path) -> PathBuf {
    canonicalize_best_effort(vault_dir).unwrap_or_else(|| vault_dir.to_path_buf())
}

fn derive_explicit_key(secret: &[u8]) -> Result<Zeroizing<[u8; KEY_LEN]>> {
    let salt = hkdf::Salt::new(hkdf::HKDF_SHA256, HKDF_SALT);
    let prk = salt.extract(secret);
    let info: [&[u8]; 1] = [HKDF_INFO];
    let okm = prk
        .expand(&info, HkdfLen32)
        .map_err(|_| anyhow!("expand explicit credential master key"))?;
    let mut key = Zeroizing::new([0u8; KEY_LEN]);
    okm.fill(&mut *key)
        .map_err(|_| anyhow!("fill explicit credential master key"))?;
    Ok(key)
}

fn derive_key_from_env_value(raw: &str) -> Result<Option<Zeroizing<[u8; KEY_LEN]>>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    ensure!(
        trimmed.len() >= MIN_EXPLICIT_KEY_BYTES,
        "VANORA_CREDENTIALS_KEY must be at least {MIN_EXPLICIT_KEY_BYTES} bytes"
    );
    derive_explicit_key(trimmed.as_bytes()).map(Some)
}

fn read_systemd_credential_file(
    credentials_dir: &Path,
) -> Result<Option<Zeroizing<[u8; KEY_LEN]>>> {
    let path = credentials_dir.join(SYSTEMD_CREDENTIAL_NAME);
    let raw = match fs::read(&path) {
        Ok(bytes) => Zeroizing::new(bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("read systemd credential {}", path.display()));
        }
    };
    let mut end = raw.len();
    while end > 0 && matches!(raw[end - 1], b'\n' | b'\r') {
        end -= 1;
    }
    let slice = &raw[..end];
    ensure!(
        slice.len() >= MIN_EXPLICIT_KEY_BYTES,
        "systemd credential {SYSTEMD_CREDENTIAL_NAME} must be at least {MIN_EXPLICIT_KEY_BYTES} bytes"
    );
    derive_explicit_key(slice).map(Some)
}

fn explicit_master_key() -> Result<Option<Zeroizing<[u8; KEY_LEN]>>> {
    if let Ok(raw) = env::var("VANORA_CREDENTIALS_KEY")
        && let Some(key) = derive_key_from_env_value(&raw)?
    {
        return Ok(Some(key));
    }
    if let Some(dir) = env::var_os("CREDENTIALS_DIRECTORY").filter(|dir| !dir.is_empty())
        && let Some(key) = read_systemd_credential_file(Path::new(&dir))?
    {
        return Ok(Some(key));
    }
    Ok(None)
}

fn store_mode_forces_file(store_mode: Option<&str>) -> bool {
    store_mode.is_some_and(|mode| {
        let trimmed = mode.trim();
        trimmed.eq_ignore_ascii_case("file") || trimmed.eq_ignore_ascii_case("plain")
    })
}

fn store_mode_forces_keychain(store_mode: Option<&str>) -> bool {
    store_mode.is_some_and(|mode| mode.trim().eq_ignore_ascii_case("keychain"))
}

fn master_key_for_read(vault_dir: &Path) -> Result<Option<Zeroizing<[u8; KEY_LEN]>>> {
    let canonical_dir = normalize_vault_dir(vault_dir);
    #[cfg(test)]
    if let Some(override_key) = TEST_VAULT_KEYS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&canonical_dir)
        .copied()
    {
        return Ok(override_key.map(Zeroizing::new));
    }
    if let Some(key) = explicit_master_key()? {
        return Ok(Some(key));
    }
    let store_mode = env::var("VANORA_CREDENTIAL_STORE").ok();
    if store_mode_forces_file(store_mode.as_deref()) {
        return Ok(None);
    }
    if !os_store_eligible(&canonical_dir, store_mode.as_deref()) {
        return Ok(None);
    }
    if let Some(cached) = cached_os_key(&canonical_dir) {
        return Ok(cached);
    }
    let account = keychain_account(&canonical_dir);
    match os_read_master_key(&canonical_dir, &account) {
        OsLookup::Found(key) => {
            cache_ready_key(&canonical_dir, &key);
            Ok(Some(key))
        }
        // Do not create a mismatched key on read and do not mark the backend
        // unavailable so a subsequent write can create the first key cleanly.
        OsLookup::NotFound => Ok(None),
        OsLookup::Unavailable => {
            cache_unavailable(&canonical_dir);
            Ok(None)
        }
    }
}

fn master_key_for_write(vault_dir: &Path) -> Result<Option<Zeroizing<[u8; KEY_LEN]>>> {
    let canonical_dir = normalize_vault_dir(vault_dir);
    #[cfg(test)]
    if let Some(override_key) = TEST_VAULT_KEYS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&canonical_dir)
        .copied()
    {
        return Ok(override_key.map(Zeroizing::new));
    }
    let store_mode = env::var("VANORA_CREDENTIAL_STORE").ok();
    if store_mode_forces_file(store_mode.as_deref()) {
        return Ok(None);
    }
    if let Some(key) = explicit_master_key()? {
        return Ok(Some(key));
    }
    if !os_store_eligible(&canonical_dir, store_mode.as_deref()) {
        return Ok(None);
    }
    if let Some(cached) = cached_os_key(&canonical_dir) {
        return Ok(cached);
    }

    // Serialize initial master-key creation across concurrent Vanora processes
    // so two processes never race and overwrite each other's keychain entry.
    let _lock = match acquire_vault_lock(&canonical_dir) {
        Ok(lock) => lock,
        Err(_) => return Ok(None),
    };
    if let Some(cached) = cached_os_key(&canonical_dir) {
        return Ok(cached);
    }
    let account = keychain_account(&canonical_dir);
    match os_read_master_key(&canonical_dir, &account) {
        OsLookup::Found(key) => {
            cache_ready_key(&canonical_dir, &key);
            Ok(Some(key))
        }
        OsLookup::Unavailable => {
            cache_unavailable(&canonical_dir);
            Ok(None)
        }
        OsLookup::NotFound => {
            let mut key = Zeroizing::new([0u8; KEY_LEN]);
            SystemRandom::new()
                .fill(&mut *key)
                .map_err(|_| anyhow!("generate random vault master key"))?;
            if os_write_master_key(&canonical_dir, &account, &key) {
                cache_ready_key(&canonical_dir, &key);
                Ok(Some(key))
            } else {
                cache_unavailable(&canonical_dir);
                Ok(None)
            }
        }
    }
}

fn cached_os_key(canonical_dir: &Path) -> Option<Option<Zeroizing<[u8; KEY_LEN]>>> {
    let mut cache = OS_KEY_CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    match cache.get(canonical_dir) {
        Some(CachedOsKey::Ready(key)) => Some(Some(Zeroizing::new(**key))),
        Some(CachedOsKey::Unavailable(checked_at)) if checked_at.elapsed() < NEGATIVE_CACHE_TTL => {
            Some(None)
        }
        Some(CachedOsKey::Unavailable(_)) => {
            cache.remove(canonical_dir);
            None
        }
        None => None,
    }
}

fn cache_ready_key(canonical_dir: &Path, key: &[u8; KEY_LEN]) {
    let mut cache = OS_KEY_CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    cache.insert(
        canonical_dir.to_path_buf(),
        CachedOsKey::Ready(Zeroizing::new(*key)),
    );
}

fn cache_unavailable(canonical_dir: &Path) {
    let mut cache = OS_KEY_CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    cache.insert(
        canonical_dir.to_path_buf(),
        CachedOsKey::Unavailable(Instant::now()),
    );
}

struct VaultLockFile(fs::File);

impl Drop for VaultLockFile {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

fn acquire_vault_lock(vault_dir: &Path) -> Result<VaultLockFile> {
    create_private_dir(vault_dir)?;
    let lock_path = vault_dir.join(".vault.lock");
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options
        .open(&lock_path)
        .with_context(|| format!("open vault lock {}", lock_path.display()))?;
    file.lock_exclusive()
        .with_context(|| format!("lock {}", lock_path.display()))?;
    Ok(VaultLockFile(file))
}

fn create_private_dir(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder
            .create(path)
            .with_context(|| format!("create vault directory {}", path.display()))?;
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(path)
            .with_context(|| format!("create vault directory {}", path.display()))?;
    }
    Ok(())
}

fn os_store_eligible(canonical_vault_dir: &Path, store_mode: Option<&str>) -> bool {
    if cfg!(test) {
        return false;
    }
    let Ok(active_agent_dir) = crate::runtime::resolve_agent_dir() else {
        return false;
    };
    if normalize_vault_dir(&active_agent_dir) != canonical_vault_dir {
        return false;
    }
    if store_mode_forces_keychain(store_mode) {
        return true;
    }
    // Automatic OS keyring binding applies only to the user's primary ~/.vanora
    // directory, keeping explicit --agent-dir overrides and temporary test
    // directories from creating orphaned entries in the host OS keychain.
    if crate::runtime::explicit_agent_dir().is_some() {
        return false;
    }
    let temp_root = normalize_vault_dir(&env::temp_dir());
    if canonical_vault_dir.starts_with(&temp_root) {
        return false;
    }
    #[cfg(unix)]
    {
        let Some(env_home) = env::var_os("HOME").filter(|value| !value.is_empty()) else {
            return false;
        };
        let Some(real_home) = real_user_home() else {
            return false;
        };
        normalize_vault_dir(Path::new(&env_home)) == normalize_vault_dir(&real_home)
    }
    #[cfg(windows)]
    {
        env::var_os("LOCALAPPDATA").is_some_and(|value| !value.is_empty())
            || env::var_os("APPDATA").is_some_and(|value| !value.is_empty())
    }
    #[cfg(not(any(unix, windows)))]
    {
        false
    }
}

#[cfg(unix)]
fn real_user_home() -> Option<PathBuf> {
    use std::{ffi::CStr, os::unix::ffi::OsStrExt};

    let uid = unsafe { libc::geteuid() };
    let mut buffer_len = 1024usize;
    loop {
        let mut pwd = std::mem::MaybeUninit::<libc::passwd>::zeroed();
        let mut buffer = vec![0u8; buffer_len];
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        let rc = unsafe {
            libc::getpwuid_r(
                uid,
                pwd.as_mut_ptr(),
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                &mut result,
            )
        };
        if rc == libc::ERANGE && buffer_len < 65_536 {
            buffer_len *= 2;
            continue;
        }
        if rc != 0 || result.is_null() {
            return None;
        }
        let pwd = unsafe { pwd.assume_init() };
        if pwd.pw_dir.is_null() {
            return None;
        }
        let dir = unsafe { CStr::from_ptr(pwd.pw_dir) };
        return Some(PathBuf::from(std::ffi::OsStr::from_bytes(dir.to_bytes())));
    }
}

fn keychain_account(canonical_vault_dir: &Path) -> String {
    if crate::runtime::explicit_agent_dir().is_none() {
        return "master-key-v1".to_owned();
    }
    let digest = Sha256::digest(canonical_vault_dir.to_string_lossy().as_bytes());
    let mut suffix = String::with_capacity(16);
    for byte in &digest[..8] {
        use std::fmt::Write as _;
        let _ = write!(&mut suffix, "{byte:02x}");
    }
    format!("master-key-v1-{suffix}")
}

#[cfg(any(target_os = "linux", target_os = "macos", test))]
fn encode_key_for_keychain(key: &[u8; KEY_LEN]) -> Zeroizing<String> {
    Zeroizing::new(URL_SAFE_NO_PAD.encode(key))
}

#[cfg(any(target_os = "linux", target_os = "macos", test))]
fn decode_key_from_keychain(raw: &[u8]) -> Option<Zeroizing<[u8; KEY_LEN]>> {
    let text = std::str::from_utf8(raw).ok()?.trim();
    let decoded = Zeroizing::new(URL_SAFE_NO_PAD.decode(text).ok()?);
    let key: [u8; KEY_LEN] = decoded.as_slice().try_into().ok()?;
    Some(Zeroizing::new(key))
}

#[cfg(target_os = "linux")]
fn os_read_master_key(_canonical_dir: &Path, account: &str) -> OsLookup {
    linux_keyring::read_master_key(account)
}

#[cfg(target_os = "linux")]
fn os_write_master_key(_canonical_dir: &Path, account: &str, key: &[u8; KEY_LEN]) -> bool {
    linux_keyring::write_master_key(account, key)
}

#[cfg(target_os = "macos")]
fn os_read_master_key(_canonical_dir: &Path, account: &str) -> OsLookup {
    macos_keychain::read_master_key(account)
}

#[cfg(target_os = "macos")]
fn os_write_master_key(_canonical_dir: &Path, account: &str, key: &[u8; KEY_LEN]) -> bool {
    macos_keychain::write_master_key(account, key)
}

#[cfg(windows)]
fn os_read_master_key(canonical_dir: &Path, _account: &str) -> OsLookup {
    windows_dpapi::read_master_key(canonical_dir)
}

#[cfg(windows)]
fn os_write_master_key(canonical_dir: &Path, _account: &str, key: &[u8; KEY_LEN]) -> bool {
    windows_dpapi::write_master_key(canonical_dir, key)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn os_read_master_key(_canonical_dir: &Path, _account: &str) -> OsLookup {
    OsLookup::Unavailable
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn os_write_master_key(_canonical_dir: &Path, _account: &str, _key: &[u8; KEY_LEN]) -> bool {
    false
}

#[cfg(target_os = "linux")]
mod linux_keyring {
    use std::{collections::HashMap, env, path::Path, time::Duration};

    use tokio::time::timeout;
    use zbus::{
        Connection, Proxy,
        zvariant::{OwnedObjectPath, OwnedValue, Str, Value},
    };
    use zeroize::Zeroizing;

    use super::{
        KEY_LEN, KEYCHAIN_SERVICE, OsLookup, decode_key_from_keychain, encode_key_for_keychain,
    };

    const SECRET_SERVICE_DEST: &str = "org.freedesktop.secrets";
    const SECRET_SERVICE_PATH: &str = "/org/freedesktop/secrets";
    const SECRET_SERVICE_IFACE: &str = "org.freedesktop.Secret.Service";
    const SECRET_COLLECTION_IFACE: &str = "org.freedesktop.Secret.Collection";
    const SECRET_SESSION_IFACE: &str = "org.freedesktop.Secret.Session";
    const SECRET_SCHEMA: &str = "dev.vanora.Credentials";
    const ITEM_LABEL: &str = "Vanora Credentials Master Key";
    const DBUS_TIMEOUT: Duration = Duration::from_millis(1500);

    fn session_bus_likely_present() -> bool {
        if env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some_and(|value| !value.is_empty()) {
            return true;
        }
        env::var_os("XDG_RUNTIME_DIR")
            .filter(|dir| !dir.is_empty())
            .is_some_and(|dir| Path::new(&dir).join("bus").exists())
    }

    /// Run a short bounded D-Bus call on an isolated helper thread so sync
    /// callers work inside single-threaded or multi-threaded Tokio runtimes and
    /// tear down the D-Bus connection immediately after reading/writing the key.
    fn run_dbus<T, F, Fut>(task: F) -> Option<T>
    where
        T: Send + 'static,
        F: FnOnce() -> Fut + Send + 'static,
        Fut: std::future::Future<Output = T>,
    {
        if !session_bus_likely_present() {
            return None;
        }
        let handle = std::thread::Builder::new()
            .name("vanora-keyring".into())
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_io()
                    .enable_time()
                    .build()
                    .ok()?;
                runtime.block_on(async move { timeout(DBUS_TIMEOUT, task()).await.ok() })
            });
        handle.ok()?.join().ok()?
    }

    async fn build_proxy<P>(
        connection: &Connection,
        path: P,
        interface: &'static str,
    ) -> Option<Proxy<'static>>
    where
        P: TryInto<zbus::zvariant::ObjectPath<'static>>,
        P::Error: Into<zbus::Error>,
    {
        zbus::proxy::Builder::new(connection)
            .destination(SECRET_SERVICE_DEST)
            .ok()?
            .path(path)
            .ok()?
            .interface(interface)
            .ok()?
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await
            .ok()
    }

    async fn close_session(connection: &Connection, session_path: &OwnedObjectPath) {
        if let Some(session) =
            build_proxy(connection, session_path.clone(), SECRET_SESSION_IFACE).await
        {
            let _ = session.call::<_, _, ()>("Close", &()).await;
        }
    }

    async fn open_unlocked_default_collection(
        connection: &Connection,
    ) -> Option<(Proxy<'static>, Proxy<'static>, OwnedObjectPath)> {
        let service = build_proxy(connection, SECRET_SERVICE_PATH, SECRET_SERVICE_IFACE).await?;
        let collection_path: OwnedObjectPath =
            service.call("ReadAlias", &("default",)).await.ok()?;
        if collection_path.as_str() == "/" {
            return None;
        }
        let collection = build_proxy(connection, collection_path, SECRET_COLLECTION_IFACE).await?;
        // Never invoke org.freedesktop.Secret.Prompt on a locked collection:
        // headless SSH or background daemons would hang waiting on a GUI prompt.
        let locked: bool = collection.get_property("Locked").await.ok()?;
        if locked {
            return None;
        }
        let (_output, session_path): (OwnedValue, OwnedObjectPath) = service
            .call("OpenSession", &("plain", Value::from("")))
            .await
            .ok()?;
        Some((service, collection, session_path))
    }

    fn item_attributes(account: &str) -> HashMap<String, String> {
        HashMap::from([
            ("xdg:schema".to_owned(), SECRET_SCHEMA.to_owned()),
            ("service".to_owned(), KEYCHAIN_SERVICE.to_owned()),
            ("account".to_owned(), account.to_owned()),
        ])
    }

    pub(super) fn read_master_key(account: &str) -> OsLookup {
        let account = account.to_owned();
        run_dbus(move || async move {
            let Ok(connection) = Connection::session().await else {
                return OsLookup::Unavailable;
            };
            let Some((service, collection, session_path)) =
                open_unlocked_default_collection(&connection).await
            else {
                return OsLookup::Unavailable;
            };
            let attrs = item_attributes(&account);
            let result = match collection
                .call::<_, _, Vec<OwnedObjectPath>>("SearchItems", &(attrs,))
                .await
            {
                Ok(items) if items.is_empty() => OsLookup::NotFound,
                Ok(items) => {
                    type SecretTuple = (OwnedObjectPath, Vec<u8>, Vec<u8>, String);
                    let target = items[0].clone();
                    match service
                        .call::<_, _, HashMap<OwnedObjectPath, SecretTuple>>(
                            "GetSecrets",
                            &(vec![target.clone()], &session_path),
                        )
                        .await
                    {
                        Ok(mut secrets) => match secrets.remove(&target) {
                            Some((_, _, raw_secret, _)) => {
                                let raw_secret = Zeroizing::new(raw_secret);
                                match decode_key_from_keychain(&raw_secret) {
                                    Some(key) => OsLookup::Found(key),
                                    None => OsLookup::Unavailable,
                                }
                            }
                            None => OsLookup::Unavailable,
                        },
                        Err(_) => OsLookup::Unavailable,
                    }
                }
                Err(_) => OsLookup::Unavailable,
            };
            close_session(&connection, &session_path).await;
            result
        })
        .unwrap_or(OsLookup::Unavailable)
    }

    pub(super) fn write_master_key(account: &str, key: &[u8; KEY_LEN]) -> bool {
        let account = account.to_owned();
        let encoded = encode_key_for_keychain(key);
        run_dbus(move || async move {
            let Ok(connection) = Connection::session().await else {
                return false;
            };
            let Some((_service, collection, session_path)) =
                open_unlocked_default_collection(&connection).await
            else {
                return false;
            };
            let attrs = item_attributes(&account);
            let Ok(attrs_value) = OwnedValue::try_from(Value::new(attrs)) else {
                close_session(&connection, &session_path).await;
                return false;
            };
            let mut properties: HashMap<&str, OwnedValue> = HashMap::new();
            properties.insert(
                "org.freedesktop.Secret.Item.Label",
                OwnedValue::from(Str::from(ITEM_LABEL)),
            );
            properties.insert("org.freedesktop.Secret.Item.Attributes", attrs_value);
            let secret_bytes = Zeroizing::new(encoded.as_bytes().to_vec());
            let secret = (
                &session_path,
                Vec::<u8>::new(),
                secret_bytes.as_slice(),
                "text/plain; charset=utf8",
            );
            let stored = match collection
                .call::<_, _, (OwnedObjectPath, OwnedObjectPath)>(
                    "CreateItem",
                    &(properties, secret, true),
                )
                .await
            {
                Ok((item_path, prompt_path)) => {
                    item_path.as_str() != "/" && prompt_path.as_str() == "/"
                }
                Err(_) => false,
            };
            close_session(&connection, &session_path).await;
            stored
        })
        .unwrap_or(false)
    }
}

#[cfg(target_os = "macos")]
mod macos_keychain {
    use security_framework::passwords::{PasswordOptions, generic_password, set_generic_password};
    use zeroize::Zeroizing;

    use super::{
        KEY_LEN, KEYCHAIN_SERVICE, OsLookup, decode_key_from_keychain, encode_key_for_keychain,
    };

    const ERR_SEC_ITEM_NOT_FOUND: i32 = -25300;

    pub(super) fn read_master_key(account: &str) -> OsLookup {
        match generic_password(PasswordOptions::new_generic_password(
            KEYCHAIN_SERVICE,
            account,
        )) {
            Ok(bytes) => {
                let bytes = Zeroizing::new(bytes);
                match decode_key_from_keychain(&bytes) {
                    Some(key) => OsLookup::Found(key),
                    None => OsLookup::Unavailable,
                }
            }
            Err(error) if error.code() == ERR_SEC_ITEM_NOT_FOUND => OsLookup::NotFound,
            // Locked keychains over SSH return errSecInteractionNotAllowed (-25308);
            // fall back cleanly instead of blocking headless runs.
            Err(_) => OsLookup::Unavailable,
        }
    }

    pub(super) fn write_master_key(account: &str, key: &[u8; KEY_LEN]) -> bool {
        let encoded = encode_key_for_keychain(key);
        set_generic_password(KEYCHAIN_SERVICE, account, encoded.as_bytes()).is_ok()
    }
}

#[cfg(windows)]
mod windows_dpapi {
    use std::{
        fs,
        io::Write as _,
        path::{Path, PathBuf},
        ptr::{null, null_mut},
    };

    use anyhow::{Context, Result, ensure};
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use serde_json::{Value, json};
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::Cryptography::{
            CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
        },
    };
    use zeroize::Zeroizing;

    use super::{KEY_LEN, OsLookup};

    const VAULT_KEY_FILE: &str = "vault.key";
    const DPAPI_ENTROPY: &[u8] = b"vanora:vault:master-key:v1";

    fn key_path(canonical_dir: &Path) -> PathBuf {
        canonical_dir.join(VAULT_KEY_FILE)
    }

    pub(super) fn read_master_key(canonical_dir: &Path) -> OsLookup {
        let path = key_path(canonical_dir);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return OsLookup::NotFound;
            }
            Err(_) => return OsLookup::Unavailable,
        };
        let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
            return OsLookup::Unavailable;
        };
        let Some(encoded) = value.get("dpapi").and_then(Value::as_str) else {
            return OsLookup::Unavailable;
        };
        let Ok(protected) = STANDARD.decode(encoded) else {
            return OsLookup::Unavailable;
        };
        let Ok(unprotected) = dpapi_crypt(&protected, false) else {
            return OsLookup::Unavailable;
        };
        match unprotected.as_slice().try_into() {
            Ok(key) => OsLookup::Found(Zeroizing::new(key)),
            Err(_) => OsLookup::Unavailable,
        }
    }

    pub(super) fn write_master_key(canonical_dir: &Path, key: &[u8; KEY_LEN]) -> bool {
        let Ok(protected) = dpapi_crypt(key, true) else {
            return false;
        };
        let payload = json!({
            "version": 1,
            "dpapi": STANDARD.encode(&*protected),
        });
        let Ok(mut serialized) = serde_json::to_vec_pretty(&payload) else {
            return false;
        };
        serialized.push(b'\n');
        let Ok(mut temp) = tempfile::NamedTempFile::new_in(canonical_dir) else {
            return false;
        };
        if temp
            .write_all(&serialized)
            .and_then(|()| temp.as_file().sync_all())
            .is_err()
        {
            return false;
        }
        crate::file_replace::persist(temp, &key_path(canonical_dir)).is_ok()
    }

    fn dpapi_crypt(bytes: &[u8], protect: bool) -> Result<Zeroizing<Vec<u8>>> {
        fn blob(bytes: &[u8]) -> Result<CRYPT_INTEGER_BLOB> {
            Ok(CRYPT_INTEGER_BLOB {
                cbData: bytes.len().try_into()?,
                pbData: bytes.as_ptr().cast_mut(),
            })
        }
        let input = blob(bytes)?;
        let entropy = blob(DPAPI_ENTROPY)?;
        let mut output = CRYPT_INTEGER_BLOB::default();
        let ok = unsafe {
            if protect {
                CryptProtectData(
                    &input,
                    null(),
                    &entropy,
                    null(),
                    null(),
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut output,
                )
            } else {
                CryptUnprotectData(
                    &input,
                    null_mut(),
                    &entropy,
                    null(),
                    null(),
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut output,
                )
            }
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error())
                .context("DPAPI vault master key operation");
        }
        ensure!(!output.pbData.is_null(), "empty DPAPI response");
        let result = unsafe {
            let buffer = std::slice::from_raw_parts_mut(output.pbData, output.cbData as usize);
            let copied = Zeroizing::new(buffer.to_vec());
            buffer.fill(0);
            LocalFree(output.pbData.cast());
            copied
        };
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY_A: [u8; KEY_LEN] = [0x11; KEY_LEN];
    const KEY_B: [u8; KEY_LEN] = [0x22; KEY_LEN];

    #[test]
    fn aead_round_trips_strings_and_bytes_and_rejects_tampering() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let _guard = set_test_vault_key(directory.path(), Some(KEY_A));

        let encrypted =
            encrypt_string_if_available(directory.path(), "vanora:test:v1:field", "sk-secret-123")?;
        assert!(is_encrypted(&encrypted));
        assert!(!encrypted.contains("sk-secret-123"));
        assert_eq!(
            decrypt_string_if_encrypted(directory.path(), "vanora:test:v1:field", &encrypted)?,
            "sk-secret-123"
        );
        // Encrypting an already-encrypted token is idempotent and empty strings stay empty.
        assert_eq!(
            encrypt_string_if_available(directory.path(), "vanora:test:v1:field", &encrypted)?,
            encrypted
        );
        assert_eq!(
            encrypt_string_if_available(directory.path(), "vanora:test:v1:field", "")?,
            ""
        );

        // Domain-separated AAD rejects cross-field swaps.
        assert!(
            decrypt_string_if_encrypted(directory.path(), "vanora:test:v1:other", &encrypted)
                .is_err()
        );
        // Truncated or corrupted payloads are rejected.
        assert!(
            decrypt_string_if_encrypted(
                directory.path(),
                "vanora:test:v1:field",
                "vanora-enc:v1:AAAA"
            )
            .is_err()
        );

        // Raw byte round-trip (used for Relay device_seed).
        let seed = [0xABu8; 32];
        let encrypted_seed =
            encrypt_bytes_if_available(directory.path(), "vanora:test:v1:seed", &seed)?
                .expect("test key produces ciphertext");
        assert!(is_encrypted(&encrypted_seed));
        assert_eq!(
            decrypt_bytes(directory.path(), "vanora:test:v1:seed", &encrypted_seed)?.as_slice(),
            &seed
        );

        // Switching to a wrong key fails authentication; removing the key reports unlock failure.
        let _wrong = set_test_vault_key(directory.path(), Some(KEY_B));
        assert!(
            decrypt_string_if_encrypted(directory.path(), "vanora:test:v1:field", &encrypted)
                .is_err()
        );
        let _locked = set_test_vault_key(directory.path(), None);
        let error =
            decrypt_string_if_encrypted(directory.path(), "vanora:test:v1:field", &encrypted)
                .expect_err("missing key must fail decryption");
        assert!(error.to_string().contains("VANORA_CREDENTIALS_KEY"));
        // Plaintext reads still succeed when locked.
        assert_eq!(
            decrypt_string_if_encrypted(directory.path(), "vanora:test:v1:field", "plain-value")?,
            "plain-value"
        );
        Ok(())
    }

    #[test]
    fn explicit_key_and_systemd_credentials_derive_consistent_keys_and_reject_short_secrets()
    -> Result<()> {
        let secret = "0123456789abcdef-production-vault-key";
        let from_env = derive_key_from_env_value(&format!("  {secret}\n"))?.expect("env key");
        assert!(derive_key_from_env_value("   ")?.is_none());
        assert!(derive_key_from_env_value("too-short").is_err());

        let directory = tempfile::tempdir()?;
        assert!(read_systemd_credential_file(directory.path())?.is_none());
        let cred_path = directory.path().join(SYSTEMD_CREDENTIAL_NAME);
        fs::write(&cred_path, format!("{secret}\r\n"))?;
        let from_systemd = read_systemd_credential_file(directory.path())?.expect("systemd key");
        assert_eq!(*from_env, *from_systemd);

        fs::write(&cred_path, "short\n")?;
        assert!(read_systemd_credential_file(directory.path()).is_err());
        Ok(())
    }

    #[test]
    fn keychain_encoding_round_trips_32_byte_keys_and_rejects_malformed_values() {
        let encoded = encode_key_for_keychain(&KEY_A);
        assert_eq!(encoded.len(), 43);
        assert_eq!(
            decode_key_from_keychain(encoded.as_bytes()).as_deref(),
            Some(&KEY_A)
        );
        assert!(decode_key_from_keychain(b"not-a-valid-32-byte-key").is_none());
        assert!(decode_key_from_keychain(&[0xff; 32]).is_none());
    }

    #[cfg(windows)]
    #[test]
    fn windows_dpapi_vault_key_round_trips_inside_vault_dir() {
        let directory = tempfile::tempdir().unwrap();
        assert!(matches!(
            windows_dpapi::read_master_key(directory.path()),
            OsLookup::NotFound
        ));
        assert!(windows_dpapi::write_master_key(directory.path(), &KEY_A));
        let on_disk = fs::read_to_string(directory.path().join("vault.key")).unwrap();
        assert!(!on_disk.contains(&URL_SAFE_NO_PAD.encode(KEY_A)));
        match windows_dpapi::read_master_key(directory.path()) {
            OsLookup::Found(recovered) => assert_eq!(*recovered, KEY_A),
            _ => panic!("expected DPAPI vault key to decrypt"),
        }
    }
}
