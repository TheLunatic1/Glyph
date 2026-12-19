use crate::crypto::{
    decrypt_glyph_export, decrypt_sync_snapshot, encrypt_glyph_export, encrypt_sync_snapshot,
    write_restricted_file, VaultCrypto, VaultKeySource,
};
use crate::models::{
    effective_auth_method, AppLockAttempt, AppLockConfig, AuthMethod, CommandSnippet,
    ConnectionConfig, ExportItem, HighlightRule, HostGroup, HostKeyStatus, IdentityEntry,
    IdentityInput, IdentitySummary, ImportReport, ImportedServerNotes, KnownHostEntry,
    SavedTunnelRule, SecretEntry, SecretSummary, ServerConfigInput, ServerEntry, ServerSummary,
    SnippetPackage, SshKeyAlgorithm, SshKeyEntry, SshKeySummary, SyncBackend, SyncConfig,
    SyncMergeStats,
};
use crate::ssh::looks_like_private_key_text;
use anyhow::{anyhow, Context, Result};
use argon2::{
    password_hash::{phc::PasswordHash, PasswordHasher, PasswordVerifier},
    Argon2,
};
use chrono::Utc;
use directories::ProjectDirs;
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use ssh_key::{
    getrandom::SysRng, rand_core::UnwrapErr, Algorithm, EcdsaCurve, HashAlg, LineEnding, PrivateKey,
};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use uuid::Uuid;
use zeroize::Zeroizing;

const VAULT_FILE_NAME: &str = "glyph_vault_v3.json";
const VAULT_BACKUP_FILE_NAME: &str = "glyph_vault_v3.json.bak";
const VAULT_LOCK_FILE_NAME: &str = "glyph_vault_v3.lock";

/// Version of the vault file layout this build reads and writes. Files written
/// before the field existed count as version 0. Bump it for any change an older
/// build could not read back safely: a vault with a higher number is refused, so
/// an old binary can never overwrite data it does not understand.
pub const VAULT_SCHEMA_VERSION: u32 = 1;

const KEY_CHECK_PLAINTEXT: &str = "glyph-vault-key-check-v1";

/// Minimum length, in characters, of a new app-lock passcode.
pub const APP_LOCK_MIN_PASSCODE_CHARS: usize = 8;
const APP_LOCK_FREE_ATTEMPTS: u32 = 5;
const APP_LOCK_BASE_DELAY_SECS: u64 = 30;
const APP_LOCK_MAX_DELAY_SECS: u64 = 15 * 60;

/// How long a write waits for another Glyph process to release the vault.
const VAULT_LOCK_TIMEOUT: Duration = Duration::from_secs(20);

/// Why the vault file could not be opened. Returned inside the `anyhow::Error`
/// from the `open_*` constructors; use `err.downcast_ref::<VaultOpenError>()`.
#[derive(Debug)]
pub enum VaultOpenError {
    /// The file exists but is not a readable vault. It was left in place.
    Corrupt {
        vault_file: PathBuf,
        /// Timestamped copy of the unreadable file, when one could be written.
        preserved_copy: Option<PathBuf>,
        /// The rolling backup of the last good vault, when one exists.
        backup_file: Option<PathBuf>,
        detail: String,
    },
    /// The file was written by a newer Glyph than this one.
    NewerSchema {
        vault_file: PathBuf,
        found: u32,
        supported: u32,
    },
}

/// A freshly generated SSH key pair that has not been stored in the vault yet.
/// The private key is held in memory that is wiped on drop.
pub struct GeneratedSshKey {
    name: String,
    algorithm: String,
    fingerprint_sha256: String,
    public_key_openssh: String,
    private_key_pem: Zeroizing<String>,
    has_passphrase: bool,
}

impl std::fmt::Display for VaultOpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Corrupt {
                vault_file,
                preserved_copy,
                backup_file,
                detail,
            } => {
                write!(
                    f,
                    "The Glyph vault file {} is damaged or unreadable ({detail}). \
                     Nothing was changed and the file was left in place.",
                    vault_file.display()
                )?;
                if let Some(copy) = preserved_copy {
                    write!(f, " A copy was saved as {}.", copy.display())?;
                }
                match backup_file {
                    Some(bak) => write!(
                        f,
                        " To recover, close Glyph and replace the vault file with the last good \
                         backup {}.",
                        bak.display()
                    ),
                    None => write!(
                        f,
                        " No automatic backup exists yet; restore the file from your own backup, \
                         or move it away to start with an empty vault."
                    ),
                }
            }
            Self::NewerSchema {
                vault_file,
                found,
                supported,
            } => write!(
                f,
                "The Glyph vault file {} was written by a newer version of Glyph (vault format \
                 {found}; this version understands up to {supported}). Update Glyph on this \
                 machine. Nothing was changed.",
                vault_file.display()
            ),
        }
    }
}

impl std::error::Error for VaultOpenError {}

/// Per-record sync bookkeeping: when the record last changed and a digest of its
/// content, so a change is noticed whichever code path made it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct RecordMeta {
    updated_ms: i64,
    hash: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct VaultState {
    #[serde(default)]
    schema_version: u32,
    /// A constant encrypted with the vault key, used to tell a wrong key from a right one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    key_check: Option<String>,
    #[serde(default)]
    servers: Vec<ServerEntry>,
    #[serde(default)]
    secrets: HashMap<String, Vec<SecretEntry>>,
    #[serde(default)]
    commands: HashMap<String, Vec<CommandSnippet>>,
    #[serde(default)]
    ssh_keys: Vec<SshKeyEntry>,
    #[serde(default)]
    known_hosts: Vec<KnownHostEntry>,
    #[serde(default)]
    groups: Vec<HostGroup>,
    #[serde(default)]
    identities: Vec<IdentityEntry>,
    #[serde(default)]
    snippet_packages: Vec<SnippetPackage>,
    #[serde(default)]
    highlight_rules: Vec<HighlightRule>,
    #[serde(default)]
    app_lock: AppLockConfig,
    #[serde(default)]
    sync_config: SyncConfig,
    /// Last-modified time per synced record, keyed `kind:id`.
    #[serde(default)]
    sync_meta: BTreeMap<String, RecordMeta>,
    /// Deletion time per deleted synced record, keyed `kind:id`.
    #[serde(default)]
    sync_tombstones: BTreeMap<String, i64>,
}

impl VaultState {
    /// Values encrypted with this vault's key, used to recognise the right key.
    /// Empty when the vault holds nothing encrypted.
    ///
    /// The key check is written with the key in use (and replaced on a key reset),
    /// so when there is one it alone decides. A vault without one was last written
    /// by a version that did not record it and may hold values under an older lost
    /// key as well; for it the oldest and the newest values of each list are tried,
    /// since records added later sit at the end and use the current key.
    fn sample_ciphertexts(&self) -> Vec<&str> {
        let is_v3 = |v: &&str| v.starts_with("v3:");
        if let Some(check) = self.key_check.as_deref().filter(is_v3) {
            return vec![check];
        }
        fn both_ends<'a>(values: impl Iterator<Item = Option<&'a str>>) -> Vec<&'a str> {
            const PER_END: usize = 4;
            let values: Vec<&str> = values.flatten().filter(|v| v.starts_with("v3:")).collect();
            let n = values.len();
            values
                .into_iter()
                .enumerate()
                .filter(|(i, _)| *i < PER_END || i + PER_END >= n)
                .map(|(_, v)| v)
                .collect()
        }
        let mut samples = both_ends(
            self.servers
                .iter()
                .flat_map(|s| [s.password.as_deref(), s.passphrase.as_deref()]),
        );
        samples.extend(both_ends(
            self.identities
                .iter()
                .flat_map(|i| [i.password.as_deref(), i.passphrase.as_deref()]),
        ));
        samples.extend(both_ends(
            self.ssh_keys
                .iter()
                .map(|k| Some(k.encrypted_private_key.as_str())),
        ));
        samples.extend(both_ends(
            self.secrets.values().flatten().map(|s| s.value.as_deref()),
        ));
        samples.extend(
            self.sync_config
                .encrypted_webdav_password
                .as_deref()
                .filter(is_v3),
        );
        samples
    }
}

fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

fn hash_json<T: Serialize>(value: &T) -> String {
    let json = serde_json::to_vec(value).unwrap_or_default();
    sha256_bytes(&json)[..16]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The detected OS is refreshed on every connect, on every device. It is left out
/// of the digest so that it does not count as an edit and beat a real change made
/// on another device.
fn server_hash(server: &ServerEntry) -> String {
    if server.os.is_none() {
        return hash_json(server);
    }
    let mut copy = server.clone();
    copy.os = None;
    hash_json(&copy)
}

fn secret_hash(server_id: &str, secret: &SecretEntry) -> String {
    hash_json(&(server_id, secret))
}

fn sync_key(kind: &str, id: &str) -> String {
    format!("{kind}:{id}")
}

/// `(key, content digest)` of every record that takes part in sync.
fn synced_records(state: &VaultState) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for s in &state.servers {
        out.push((sync_key("server", &s.id), server_hash(s)));
    }
    for g in &state.groups {
        out.push((sync_key("group", &g.id), hash_json(g)));
    }
    for i in &state.identities {
        out.push((sync_key("identity", &i.id), hash_json(i)));
    }
    for k in &state.ssh_keys {
        out.push((sync_key("key", &k.id), hash_json(k)));
    }
    for p in &state.snippet_packages {
        out.push((sync_key("package", &p.id), hash_json(p)));
    }
    for r in &state.highlight_rules {
        out.push((sync_key("rule", &r.id), hash_json(r)));
    }
    for (server_id, list) in &state.secrets {
        for s in list {
            out.push((sync_key("secret", &s.id), secret_hash(server_id, s)));
        }
    }
    out
}

/// Gives records that have no bookkeeping yet (a vault from before sync tracking,
/// or the built-in defaults) a neutral timestamp of 0, so they never override a
/// record that was really edited somewhere.
fn baseline_sync_meta(state: &mut VaultState) {
    for (key, hash) in synced_records(state) {
        if state.sync_meta.contains_key(&key) {
            continue;
        }
        // A record that exists again after it was deleted is newer than the deletion.
        let updated_ms = state
            .sync_tombstones
            .remove(&key)
            .map_or(0, |deleted_ms| deleted_ms.saturating_add(1));
        state.sync_meta.insert(key, RecordMeta { updated_ms, hash });
    }
}

/// Stamps every record whose content changed since the last save, and turns
/// records that disappeared into deletion tombstones. Called on every save, so
/// no mutation can forget to record itself.
fn track_sync_meta(state: &mut VaultState, now: i64) {
    let records = synced_records(state);
    let live: HashSet<&str> = records.iter().map(|(k, _)| k.as_str()).collect();
    let gone: Vec<String> = state
        .sync_meta
        .keys()
        .filter(|k| !live.contains(k.as_str()))
        .cloned()
        .collect();
    for key in gone {
        let last = state.sync_meta.remove(&key).map_or(0, |m| m.updated_ms);
        let deleted_ms = now.max(last.saturating_add(1));
        state.sync_tombstones.insert(key, deleted_ms);
    }
    for (key, hash) in records {
        match state.sync_meta.get_mut(&key) {
            Some(meta) if meta.hash == hash => {}
            // max(): a local edit must outrank the version it was based on, even
            // when that version came from a device whose clock runs ahead.
            Some(meta) => {
                meta.updated_ms = now.max(meta.updated_ms.saturating_add(1));
                meta.hash = hash;
            }
            None => {
                let floor = state
                    .sync_tombstones
                    .remove(&key)
                    .map_or(0, |deleted_ms| deleted_ms.saturating_add(1));
                state.sync_meta.insert(
                    key,
                    RecordMeta {
                        updated_ms: now.max(floor),
                        hash,
                    },
                );
            }
        }
    }
}

fn corrupt_copy_path(vault_file: &Path) -> PathBuf {
    let stamp = Utc::now().format("%Y%m%d-%H%M%S");
    let mut name = vault_file
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(format!(".corrupt-{stamp}"));
    vault_file.with_file_name(name)
}

/// Keeps the unreadable bytes under a timestamped name. Returns an existing copy
/// when the same bytes were already preserved, so repeated launches do not pile up
/// identical files.
fn preserve_corrupt_copy(vault_file: &Path, raw: &[u8]) -> Option<PathBuf> {
    let dir = vault_file.parent()?;
    let prefix = format!("{}.corrupt-", vault_file.file_name()?.to_string_lossy());
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            if entry.file_name().to_string_lossy().starts_with(&prefix)
                && fs::read(entry.path()).is_ok_and(|existing| existing == raw)
            {
                return Some(entry.path());
            }
        }
    }
    let copy = corrupt_copy_path(vault_file);
    match write_restricted_file(&copy, raw) {
        Ok(()) => Some(copy),
        Err(e) => {
            log::error!(
                "Could not preserve damaged vault as {}: {e}",
                copy.display()
            );
            None
        }
    }
}

enum ParseFailure {
    NewerSchema(u32),
    Unreadable(String),
}

fn parse_vault_bytes(raw: &[u8]) -> std::result::Result<VaultState, ParseFailure> {
    use ParseFailure::Unreadable;
    let text = std::str::from_utf8(raw).map_err(|e| Unreadable(format!("not valid UTF-8: {e}")))?;
    if text.trim().is_empty() {
        return Err(Unreadable("the file is empty".to_string()));
    }
    let value: serde_json::Value =
        serde_json::from_str(text).map_err(|e| Unreadable(format!("invalid JSON: {e}")))?;
    if !value.is_object() {
        return Err(Unreadable(
            "the file does not contain a vault object".to_string(),
        ));
    }
    // Checked before the full parse: a newer layout may not fit this build's types.
    if let Some(found) = value.get("schema_version").and_then(|v| v.as_u64()) {
        if found > u64::from(VAULT_SCHEMA_VERSION) {
            return Err(ParseFailure::NewerSchema(
                u32::try_from(found).unwrap_or(u32::MAX),
            ));
        }
    }
    serde_json::from_value(value).map_err(|e| Unreadable(format!("unexpected content: {e}")))
}

fn decode_vault_file(vault_file: &Path, raw: &[u8]) -> Result<VaultState> {
    match parse_vault_bytes(raw) {
        Ok(state) => Ok(state),
        Err(ParseFailure::NewerSchema(found)) => Err(VaultOpenError::NewerSchema {
            vault_file: vault_file.to_path_buf(),
            found,
            supported: VAULT_SCHEMA_VERSION,
        }
        .into()),
        Err(ParseFailure::Unreadable(detail)) => {
            let preserved_copy = preserve_corrupt_copy(vault_file, raw);
            let backup = vault_file.with_file_name(VAULT_BACKUP_FILE_NAME);
            Err(VaultOpenError::Corrupt {
                vault_file: vault_file.to_path_buf(),
                preserved_copy,
                backup_file: backup.is_file().then_some(backup),
                detail,
            }
            .into())
        }
    }
}

/// Reads the vault file. A missing file is an empty vault; a file that cannot be
/// parsed is an error, never an empty vault.
fn load_vault_file(vault_file: &Path) -> Result<(VaultState, Option<[u8; 32]>)> {
    let raw = match fs::read(vault_file) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok((VaultState::default(), None));
        }
        Err(e) => {
            return Err(
                anyhow::Error::new(e).context(format!("Failed to read {}", vault_file.display()))
            );
        }
    };
    let state = decode_vault_file(vault_file, &raw)?;
    Ok((state, Some(sha256_bytes(&raw))))
}

fn apply_load_defaults(state: &mut VaultState) {
    if state.snippet_packages.is_empty() {
        state.snippet_packages = default_snippet_packages();
    }
    if state.highlight_rules.is_empty() {
        state.highlight_rules = default_highlight_rules();
    }
    baseline_sync_meta(state);
}

/// Cross-process advisory lock on `glyph_vault_v3.lock`, held for the duration of
/// one read-modify-write of the vault file. Released when dropped.
struct VaultFileLock(fs::File);

impl Drop for VaultFileLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

fn acquire_vault_lock(lock_file: &Path) -> Result<Option<VaultFileLock>> {
    let file = match fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(lock_file)
    {
        Ok(f) => f,
        Err(e) => {
            // The write that follows will report an unwritable directory itself.
            log::warn!("Could not open vault lock {}: {e}", lock_file.display());
            return Ok(None);
        }
    };
    let deadline = Instant::now() + VAULT_LOCK_TIMEOUT;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(Some(VaultFileLock(file))),
            Err(fs::TryLockError::WouldBlock) => {
                if Instant::now() >= deadline {
                    return Err(anyhow!(
                        "The Glyph vault is in use by another Glyph process and did not become \
                         free within {} seconds. Nothing was changed; try again.",
                        VAULT_LOCK_TIMEOUT.as_secs()
                    ));
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            Err(fs::TryLockError::Error(e)) => {
                // Some filesystems (certain network mounts) have no file locks.
                log::warn!("Vault file locking is unavailable here: {e}");
                return Ok(None);
            }
        }
    }
}

/// Keeps the vault locked for one mutating call. Nested calls (a mutator that
/// calls another mutator) share the outer lock.
#[must_use]
struct WriteGuard {
    held: Arc<AtomicBool>,
    lock: Option<VaultFileLock>,
    outermost: bool,
}

impl Drop for WriteGuard {
    fn drop(&mut self) {
        if self.outermost {
            self.held.store(false, Ordering::SeqCst);
            self.lock.take();
        }
    }
}

/// Plaintext of the desktop sync snapshot (encrypted before it leaves the machine).
///
/// Not included on purpose: known hosts, because letting a remote copy replace a
/// trusted host key would defeat trust-on-first-use, and per-server command
/// snippets, whose use counters change on every run and would make devices
/// overwrite each other constantly.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FullSyncSnapshot {
    version: u32,
    exported_at: String,
    #[serde(default)]
    servers: Vec<ServerEntry>,
    #[serde(default)]
    groups: Vec<HostGroup>,
    #[serde(default)]
    identities: Vec<IdentityEntry>,
    #[serde(default)]
    ssh_keys: Vec<ExportedSshKey>,
    #[serde(default)]
    snippet_packages: Vec<SnippetPackage>,
    #[serde(default)]
    highlight_rules: Vec<HighlightRule>,
    /// Per-server secrets with plaintext values, keyed by server id (snapshot v4+).
    #[serde(default)]
    secrets: BTreeMap<String, Vec<SecretEntry>>,
    /// Last-modified Unix milliseconds per record, keyed `kind:id` (snapshot v4+).
    /// Absent in older snapshots, where every record counts as timestamp 0.
    #[serde(default)]
    modified: BTreeMap<String, i64>,
    /// Deletion Unix milliseconds per deleted record, keyed `kind:id` (snapshot v4+).
    #[serde(default)]
    tombstones: BTreeMap<String, i64>,
}

const SYNC_SNAPSHOT_VERSION: u32 = 4;

enum Incoming {
    Skip,
    Add,
    Replace,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExportedSshKey {
    id: String,
    name: String,
    algorithm: String,
    fingerprint_sha256: String,
    public_key_openssh: String,
    private_key_pem: String,
    has_passphrase: bool,
    created_at: String,
}

/// See `VaultManager::resolve_login`.
struct ResolvedLogin {
    username: String,
    password: Option<String>,
    passphrase: Option<String>,
    ssh_key_id: Option<String>,
    key_path: Option<String>,
    auth_method: AuthMethod,
    port: u16,
    proxy_jump_id: Option<String>,
    skipped_key: Option<String>,
}

pub struct VaultManager {
    data_dir: PathBuf,
    vault_file: PathBuf,
    lock_file: PathBuf,
    crypto: VaultCrypto,
    state: VaultState,
    /// SHA-256 of the vault file as this instance last read or wrote it; `None`
    /// while the file does not exist. Used to notice another process's changes.
    disk_digest: Option<[u8; 32]>,
    write_held: Arc<AtomicBool>,
}

impl VaultManager {
    /// The per-user directory that holds the vault file and its key file.
    pub fn default_data_dir() -> Result<PathBuf> {
        let proj = ProjectDirs::from("com", "glyph", "Glyph")
            .ok_or_else(|| anyhow!("Unable to determine OS application data directory"))?;
        Ok(proj.data_local_dir().to_path_buf())
    }

    /// Opens the user's vault. Fails, without changing anything on disk, when the
    /// vault file is unreadable or newer than this build (see [`VaultOpenError`]),
    /// or when the key that encrypted it cannot be found.
    pub fn open_default() -> Result<Self> {
        let allow_new_key =
            std::env::var(crate::crypto::VAULT_ALLOW_NEW_KEY_ENV).as_deref() == Ok("1");
        Self::open_default_with(allow_new_key)
    }

    /// Like [`Self::open_default`], but when the key that encrypted the vault cannot
    /// be found, creates a new one instead of failing. Hosts and settings are kept;
    /// saved passwords, passphrases, secrets and vault SSH keys stay unreadable and
    /// have to be entered again. Only call this after the user chose to do so.
    pub fn open_default_with_new_key() -> Result<Self> {
        Self::open_default_with(true)
    }

    fn open_default_with(allow_new_key: bool) -> Result<Self> {
        let data_dir = Self::default_data_dir()?;
        fs::create_dir_all(&data_dir)?;
        Self::open_with(data_dir.clone(), allow_new_key, |samples, may_create| {
            VaultCrypto::init(&data_dir, samples, may_create)
        })
    }

    pub fn open_for_test(data_dir: PathBuf, raw_key: [u8; 32]) -> Result<Self> {
        fs::create_dir_all(&data_dir)?;
        Self::open_with(data_dir, false, |samples, _| {
            let crypto = VaultCrypto::from_raw_key(raw_key, true);
            if !crypto.decrypts_any(samples) {
                return Err(anyhow!(
                    "The supplied key does not decrypt this vault; it was encrypted with a different key"
                ));
            }
            Ok(crypto)
        })
    }

    /// `make_crypto(samples, may_create)` finds the key for `samples`; it may only
    /// generate a new one when `may_create` is true.
    fn open_with(
        data_dir: PathBuf,
        allow_new_key: bool,
        make_crypto: impl Fn(&[&str], bool) -> Result<VaultCrypto>,
    ) -> Result<Self> {
        let vault_file = data_dir.join(VAULT_FILE_NAME);
        let lock_file = data_dir.join(VAULT_LOCK_FILE_NAME);
        // An existing key is looked up before the vault lock is taken: the OS
        // keychain can show a prompt, and holding the lock meanwhile would stall
        // every other Glyph process's writes. Nothing is created in this step.
        let unlocked = load_vault_file(&vault_file)
            .ok()
            .and_then(|(state, digest)| {
                let samples = state.sample_ciphertexts();
                (!samples.is_empty()).then(|| (make_crypto(&samples, false), digest))
            });
        // Held while a key is created, so two processes starting together on a new
        // vault cannot each create one. The file is read again under the lock and
        // the key found above is checked against it.
        let lock = acquire_vault_lock(&lock_file)?;
        let (mut state, disk_digest) = load_vault_file(&vault_file)?;
        let samples = state.sample_ciphertexts();
        let crypto = match unlocked {
            Some((Ok(found), _)) if !found.is_newly_created() && found.decrypts_any(&samples) => {
                found
            }
            // The file is unchanged and no new key may be made: the answer is the same.
            Some((Err(e), digest)) if digest == disk_digest && !allow_new_key => return Err(e),
            _ => make_crypto(&samples, allow_new_key)?,
        };
        // A new key for a vault that already held encrypted data is an explicit key
        // reset: any stored check value belongs to the old key and must be replaced.
        let replace_key_check = crypto.is_newly_created() && !samples.is_empty();
        if replace_key_check {
            state.key_check = None;
        }
        apply_load_defaults(&mut state);
        drop(lock);

        let mut vault = Self {
            data_dir,
            vault_file,
            lock_file,
            crypto,
            state,
            disk_digest,
            write_held: Arc::new(AtomicBool::new(false)),
        };
        if replace_key_check {
            // Recorded straight away so the next start recognises the new key.
            let _guard = vault.begin_write()?;
            vault.save()?;
        }
        Ok(vault)
    }

    /// Replaces the vault file in `data_dir` with the rolling backup of the last
    /// good vault. The current file is kept under a timestamped name first.
    /// Returns the path of that kept copy, if there was a file to keep.
    pub fn restore_backup(data_dir: &Path) -> Result<Option<PathBuf>> {
        let vault_file = data_dir.join(VAULT_FILE_NAME);
        let backup = data_dir.join(VAULT_BACKUP_FILE_NAME);
        let _lock = acquire_vault_lock(&data_dir.join(VAULT_LOCK_FILE_NAME))?;
        let good = fs::read(&backup)
            .with_context(|| format!("No vault backup found at {}", backup.display()))?;
        if parse_vault_bytes(&good).is_err() {
            return Err(anyhow!(
                "The vault backup {} is not readable either; it was not restored",
                backup.display()
            ));
        }
        let kept = match fs::read(&vault_file) {
            Ok(current) => {
                let mut name = vault_file
                    .file_name()
                    .map(|n| n.to_os_string())
                    .unwrap_or_default();
                name.push(format!(".replaced-{}", Utc::now().format("%Y%m%d-%H%M%S")));
                let kept = vault_file.with_file_name(name);
                write_restricted_file(&kept, &current)?;
                Some(kept)
            }
            Err(_) => None,
        };
        write_restricted_file(&vault_file, &good)?;
        Ok(kept)
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn vault_file(&self) -> &Path {
        &self.vault_file
    }

    pub fn is_encryption_available(&self) -> bool {
        self.crypto.keyring_available
    }

    /// Where the vault key is stored on this machine.
    pub fn key_source(&self) -> VaultKeySource {
        self.crypto.key_source()
    }

    /// Picks up changes another Glyph process (desktop, CLI or TUI) wrote to the
    /// vault file since this instance last read it. Returns true when the
    /// in-memory vault was replaced. Mutating calls do this themselves; call it
    /// before showing data that should be current.
    pub fn refresh(&mut self) -> Result<bool> {
        self.reload_if_changed()
    }

    fn reload_if_changed(&mut self) -> Result<bool> {
        let raw = match fs::read(&self.vault_file) {
            Ok(raw) => raw,
            // Deleted underneath us: keep what is in memory; the next save recreates it.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => {
                return Err(anyhow::Error::new(e)
                    .context(format!("Failed to read {}", self.vault_file.display())));
            }
        };
        let digest = sha256_bytes(&raw);
        if self.disk_digest == Some(digest) {
            return Ok(false);
        }
        let mut state = decode_vault_file(&self.vault_file, &raw)?;
        if state.key_check != self.state.key_check
            && !self.crypto.decrypts(state.key_check.as_deref())
        {
            return Err(anyhow!(
                "The vault file {} was rewritten by a Glyph process that uses a different \
                 encryption key. Nothing was changed.",
                self.vault_file.display()
            ));
        }
        apply_load_defaults(&mut state);
        self.state = state;
        self.disk_digest = Some(digest);
        Ok(true)
    }

    /// Starts one read-modify-write of the vault: takes the cross-process lock and
    /// reloads the file if another process changed it, so the mutation that
    /// follows is applied to current data and cannot overwrite someone else's.
    /// Every method that calls `save()` holds the returned guard while it runs.
    fn begin_write(&mut self) -> Result<WriteGuard> {
        if self.write_held.load(Ordering::SeqCst) {
            return Ok(WriteGuard {
                held: Arc::clone(&self.write_held),
                lock: None,
                outermost: false,
            });
        }
        let lock = acquire_vault_lock(&self.lock_file)?;
        self.write_held.store(true, Ordering::SeqCst);
        let guard = WriteGuard {
            held: Arc::clone(&self.write_held),
            lock,
            outermost: true,
        };
        self.reload_if_changed()?;
        Ok(guard)
    }

    fn save(&mut self) -> Result<()> {
        debug_assert!(
            self.write_held.load(Ordering::SeqCst),
            "save() must run inside begin_write()"
        );
        self.state.schema_version = VAULT_SCHEMA_VERSION;
        if self.state.key_check.is_none() {
            self.state.key_check = Some(self.crypto.encrypt_str(KEY_CHECK_PLAINTEXT)?);
        }
        track_sync_meta(&mut self.state, now_ms());
        let json = serde_json::to_string_pretty(&self.state)?;
        self.write_rolling_backup();
        write_restricted_file(&self.vault_file, json.as_bytes())?;
        self.disk_digest = Some(sha256_bytes(json.as_bytes()));
        Ok(())
    }

    /// Copies the vault file that is about to be replaced to `.bak`. Only a file
    /// this instance has itself read or written (and therefore parsed) is copied,
    /// so the backup always holds a good vault.
    fn write_rolling_backup(&self) {
        let Ok(current) = fs::read(&self.vault_file) else {
            return;
        };
        if self.disk_digest != Some(sha256_bytes(&current)) {
            return;
        }
        let backup = self.data_dir.join(VAULT_BACKUP_FILE_NAME);
        if let Err(e) = write_restricted_file(&backup, &current) {
            log::warn!("Could not update vault backup {}: {e}", backup.display());
        }
    }

    fn encrypt_opt(&self, plain: Option<String>) -> Result<Option<String>> {
        match plain.filter(|p| !p.is_empty()) {
            Some(p) => Ok(Some(self.crypto.encrypt_str(&p)?)),
            None => Ok(None),
        }
    }

    fn decrypt_opt(&self, enc: Option<&String>) -> Result<Option<String>> {
        match enc {
            Some(e) if !e.is_empty() => Ok(Some(self.crypto.decrypt_str(e)?)),
            _ => Ok(None),
        }
    }

    // ── Servers ───────────────────────────────────────────────────────────────

    pub fn list_servers(&self) -> Vec<ServerSummary> {
        self.state.servers.iter().map(ServerSummary::from).collect()
    }

    pub fn get_server(&self, id: &str) -> Option<ServerSummary> {
        self.state
            .servers
            .iter()
            .find(|s| s.id == id)
            .map(ServerSummary::from)
    }

    pub fn add_server(&mut self, input: ServerConfigInput) -> Result<String> {
        let _guard = self.begin_write()?;
        let entry = self.new_server_entry(input)?;
        let id = entry.id.clone();
        self.state.servers.push(entry);
        self.save()?;
        Ok(id)
    }

    fn new_server_entry(&self, input: ServerConfigInput) -> Result<ServerEntry> {
        let name = if input.name.trim().is_empty() {
            input.host.trim().to_string()
        } else {
            input.name.trim().to_string()
        };
        let password = self.encrypt_opt(input.password)?;
        let passphrase = self.encrypt_opt(input.passphrase)?;

        let username = input.username.trim().to_string();
        let has_identity = input.identity_id.is_some() || input.group_id.is_some();
        let resolved_user = if username.is_empty() && !has_identity {
            "root".to_string()
        } else {
            username
        };

        Ok(ServerEntry {
            id: Uuid::new_v4().to_string(),
            name,
            host: input.host.trim().to_string(),
            username: resolved_user,
            port: input.port,
            os: None,
            zerotier: input.zerotier.trim().to_string(),
            private_key_path: input.private_key_path.trim().to_string(),
            password,
            auth_method: input.auth_method,
            ssh_key_id: input.ssh_key_id,
            passphrase,
            proxy_jump_id: input.proxy_jump_id,
            tags: input.tags,
            group_id: input.group_id,
            identity_id: input.identity_id,
            forward_agent: input.forward_agent,
            keepalive_secs: input.keepalive_secs,
            startup_command: input.startup_command.trim().to_string(),
            env_vars: input.env_vars,
            port_knock: input.port_knock,
            saved_tunnels: input.saved_tunnels,
            auto_log: input.auto_log,
        })
    }

    pub fn edit_server(&mut self, id: &str, input: ServerConfigInput) -> Result<()> {
        let _guard = self.begin_write()?;
        let Some(existing) = self.state.servers.iter().find(|s| s.id == id).cloned() else {
            return Err(anyhow!("Server not found"));
        };

        let password = match input.password.filter(|p| !p.is_empty()) {
            Some(plain) => Some(self.crypto.encrypt_str(&plain)?),
            None => existing.password,
        };
        let passphrase = match input.passphrase.filter(|p| !p.is_empty()) {
            Some(plain) => Some(self.crypto.encrypt_str(&plain)?),
            None => existing.passphrase,
        };
        let saved_tunnels = if input.saved_tunnels.is_empty() {
            existing.saved_tunnels
        } else {
            input.saved_tunnels
        };

        let username = input.username.trim().to_string();
        let has_identity = input.identity_id.is_some() || input.group_id.is_some();
        let resolved_user = if username.is_empty() && !has_identity {
            "root".to_string()
        } else {
            username
        };

        let updated = ServerEntry {
            id: existing.id,
            name: if input.name.trim().is_empty() {
                input.host.trim().to_string()
            } else {
                input.name.trim().to_string()
            },
            host: input.host.trim().to_string(),
            username: resolved_user,
            port: input.port,
            os: existing.os,
            zerotier: input.zerotier.trim().to_string(),
            private_key_path: input.private_key_path.trim().to_string(),
            password,
            auth_method: input.auth_method,
            ssh_key_id: input.ssh_key_id,
            passphrase,
            proxy_jump_id: input.proxy_jump_id,
            tags: input.tags,
            group_id: input.group_id,
            identity_id: input.identity_id,
            forward_agent: input.forward_agent,
            keepalive_secs: input.keepalive_secs,
            startup_command: input.startup_command.trim().to_string(),
            env_vars: input.env_vars,
            port_knock: input.port_knock,
            saved_tunnels,
            auto_log: input.auto_log,
        };

        if let Some(slot) = self.state.servers.iter_mut().find(|s| s.id == id) {
            *slot = updated;
        }
        self.save()
    }

    pub fn update_server_os(&mut self, id: &str, os: Option<String>) -> Result<()> {
        let _guard = self.begin_write()?;
        if let Some(s) = self.state.servers.iter_mut().find(|s| s.id == id) {
            // Called on every connect; skip the write when nothing changed.
            if s.os != os {
                s.os = os;
                self.save()?;
            }
        }
        Ok(())
    }

    pub fn set_server_vault_key(&mut self, server_id: &str, key_id: &str) -> Result<()> {
        let _guard = self.begin_write()?;
        if let Some(s) = self.state.servers.iter_mut().find(|s| s.id == server_id) {
            s.auth_method = AuthMethod::VaultKey;
            s.ssh_key_id = Some(key_id.to_string());
            self.save()?;
        }
        Ok(())
    }

    pub fn delete_server(&mut self, id: &str) -> Result<()> {
        let _guard = self.begin_write()?;
        self.remove_server_record(id);
        self.save()
    }

    /// Removes a server and everything that only exists because of it, and clears
    /// references to it so that no other record points at a missing jump host.
    fn remove_server_record(&mut self, id: &str) -> bool {
        let before = self.state.servers.len();
        self.state.servers.retain(|s| s.id != id);
        self.state.secrets.remove(id);
        self.state.commands.remove(id);
        for s in &mut self.state.servers {
            if s.proxy_jump_id.as_deref() == Some(id) {
                s.proxy_jump_id = None;
            }
        }
        for g in &mut self.state.groups {
            if g.proxy_jump_id.as_deref() == Some(id) {
                g.proxy_jump_id = None;
            }
        }
        self.state.servers.len() != before
    }

    pub fn add_saved_tunnel(&mut self, server_id: &str, rule: SavedTunnelRule) -> Result<()> {
        let _guard = self.begin_write()?;
        let srv = self
            .state
            .servers
            .iter_mut()
            .find(|s| s.id == server_id)
            .ok_or_else(|| anyhow!("Server not found"))?;
        srv.saved_tunnels.push(rule);
        self.save()
    }

    pub fn toggle_saved_tunnel_autostart(&mut self, server_id: &str, rule_id: &str) -> Result<()> {
        let _guard = self.begin_write()?;
        let srv = self
            .state
            .servers
            .iter_mut()
            .find(|s| s.id == server_id)
            .ok_or_else(|| anyhow!("Server not found"))?;
        if let Some(r) = srv.saved_tunnels.iter_mut().find(|r| r.id == rule_id) {
            r.auto_start = !r.auto_start;
            self.save()?;
        }
        Ok(())
    }

    pub fn delete_saved_tunnel(&mut self, server_id: &str, rule_id: &str) -> Result<()> {
        let _guard = self.begin_write()?;
        let srv = self
            .state
            .servers
            .iter_mut()
            .find(|s| s.id == server_id)
            .ok_or_else(|| anyhow!("Server not found"))?;
        srv.saved_tunnels.retain(|r| r.id != rule_id);
        self.save()
    }

    pub fn get_connection_config(&self, id: &str) -> Result<ConnectionConfig> {
        self.build_connection_config(id, 0)
    }

    /// The port a saved server is reached on, by the same rules as
    /// `build_connection_config`: a stored port of 0 takes the nearest group's default
    /// port, then 22.
    pub fn effective_port(&self, server: &ServerSummary) -> u16 {
        if server.port != 0 {
            return server.port;
        }
        self.ancestor_groups(server.group_id.as_deref())
            .iter()
            .filter_map(|g| g.default_port)
            .find(|&p| p > 0)
            .unwrap_or(22)
    }

    /// The username a saved server logs in with, by the same rules as
    /// `build_connection_config`: a blank username is taken from the server's identity,
    /// then from its groups' identities (nearest first), then "root".
    pub fn effective_username(&self, server: &ServerSummary) -> String {
        let own = server.username.trim();
        if !own.is_empty() {
            return own.to_string();
        }
        let groups = self.ancestor_groups(server.group_id.as_deref());
        server
            .identity_id
            .as_deref()
            .into_iter()
            .chain(groups.iter().filter_map(|g| g.identity_id.as_deref()))
            .filter_map(|id| self.state.identities.iter().find(|i| i.id == id))
            .map(|i| i.username.trim())
            .find(|u| !u.is_empty())
            .unwrap_or("root")
            .to_string()
    }

    /// `list_servers` with each summary's port, username and sign-in method replaced by the
    /// values the server really connects with (see `effective_port`, `effective_username`
    /// and `effective_auth_method`). For display and matching only: do not write these
    /// summaries back to the vault.
    pub fn list_servers_effective(&self) -> Vec<ServerSummary> {
        let identities = self.list_identities();
        self.list_servers()
            .into_iter()
            .map(|mut s| {
                s.auth_method = effective_auth_method(&s, &self.state.groups, &identities, |id| {
                    self.has_ssh_key(id)
                });
                s.port = self.effective_port(&s);
                s.username = self.effective_username(&s);
                s
            })
            .collect()
    }

    fn has_ssh_key(&self, id: &str) -> bool {
        self.state.ssh_keys.iter().any(|k| k.id == id)
    }

    /// What a server signs in with once its identity and its groups have filled in what it
    /// leaves empty.
    fn resolve_login(&self, server: &ServerEntry) -> Result<ResolvedLogin> {
        let ancestors = self.ancestor_groups(server.group_id.as_deref());

        let mut username = server.username.trim().to_string();
        let mut password = self.decrypt_opt(server.password.as_ref())?;
        let mut passphrase = self.decrypt_opt(server.passphrase.as_ref())?;
        let mut ssh_key_id = server.ssh_key_id.clone();
        let mut skipped_key = None;
        let mut key_path = (!server.private_key_path.trim().is_empty())
            .then(|| server.private_key_path.trim().to_string());
        let mut auth_method = server.auth_method;
        let mut port = server.port;
        let mut proxy_jump_id = server.proxy_jump_id.clone();

        // A link to a key that is not in this vault (left behind when the method was
        // changed, or carried over by an import) only matters if the server is set to
        // use that key. Otherwise it is as if no key was attached.
        let needs_vault_key = auth_method == AuthMethod::VaultKey
            || (auth_method == AuthMethod::KeyFile && key_path.is_none());
        if !needs_vault_key && ssh_key_id.as_deref().is_some_and(|k| !self.has_ssh_key(k)) {
            ssh_key_id = None;
            skipped_key = Some("The SSH key attached to it is not in this vault.".to_string());
        }

        // Determine candidate identities: server's own identity first, then ancestor group identities
        let mut identity_chain: Vec<&IdentityEntry> = Vec::new();
        if let Some(id_ref) = &server.identity_id {
            if let Some(ident) = self.state.identities.iter().find(|i| &i.id == id_ref) {
                identity_chain.push(ident);
            }
        }
        for grp in &ancestors {
            if port == 0 {
                if let Some(gp) = grp.default_port {
                    if gp > 0 {
                        port = gp;
                    }
                }
            }
            if proxy_jump_id.is_none() {
                proxy_jump_id = grp.proxy_jump_id.clone();
            }
            if let Some(id_ref) = &grp.identity_id {
                if let Some(ident) = self.state.identities.iter().find(|i| &i.id == id_ref) {
                    identity_chain.push(ident);
                }
            }
        }

        for ident in identity_chain {
            if username.is_empty() && !ident.username.trim().is_empty() {
                username = ident.username.trim().to_string();
            }
            if password.is_none() {
                password = self.decrypt_opt(ident.password.as_ref())?;
            }
            if passphrase.is_none() {
                passphrase = self.decrypt_opt(ident.passphrase.as_ref())?;
            }
            if ssh_key_id.is_none() && key_path.is_none() {
                let ident_path = ident.private_key_path.trim();
                let prefers_path =
                    ident.auth_method == AuthMethod::KeyFile && !ident_path.is_empty();
                match &ident.ssh_key_id {
                    Some(kid)
                        if !prefers_path
                            && (ident.auth_method == AuthMethod::VaultKey
                                || self.has_ssh_key(kid)) =>
                    {
                        ssh_key_id = Some(kid.clone());
                    }
                    _ if !ident_path.is_empty() => key_path = Some(ident_path.to_string()),
                    _ => {}
                }
                if auth_method == AuthMethod::Password && ident.auth_method != AuthMethod::Password
                {
                    auth_method = ident.auth_method;
                }
            }
        }

        if username.is_empty() {
            username = "root".to_string();
        }
        if port == 0 {
            port = 22;
        }

        Ok(ResolvedLogin {
            username,
            password,
            passphrase,
            ssh_key_id,
            key_path,
            auth_method,
            port,
            proxy_jump_id,
            skipped_key,
        })
    }

    fn build_connection_config(&self, id: &str, depth: u8) -> Result<ConnectionConfig> {
        if depth > 4 {
            return Err(anyhow!("ProxyJump chain exceeds maximum depth of 4"));
        }
        let server = self
            .state
            .servers
            .iter()
            .find(|s| s.id == id)
            .ok_or_else(|| anyhow!("Server not found in Vault"))?;

        let login = self.resolve_login(server)?;
        let mut skipped_key = login.skipped_key;

        // A reference can point at nothing after restoring a `.glyph` server backup on
        // another machine (it carries servers only). Say which server and what to do.
        let uses_key = matches!(
            login.auth_method,
            AuthMethod::VaultKey | AuthMethod::KeyFile
        );
        let has_password = login.password.as_deref().is_some_and(|p| !p.is_empty());
        let private_key_pem = match &login.ssh_key_id {
            Some(kid) if !self.has_ssh_key(kid) => {
                return Err(anyhow!(
                    "SSH key not found in Vault: \"{}\" uses a Vault SSH key that is not in \
                     this vault. Edit the server and choose another key or sign-in method.",
                    server.name
                ));
            }
            Some(kid) => match self.get_decrypted_ssh_key(kid) {
                Ok(pem) => Some(pem),
                Err(e) if uses_key => return Err(e),
                Err(e) => {
                    skipped_key = Some(format!("The SSH key attached to it is unreadable: {e}"));
                    None
                }
            },
            None if uses_key && login.key_path.is_none() && !has_password => {
                return Err(anyhow!(
                    "No SSH key: \"{}\" is set to sign in with an SSH key, but no key is \
                     attached to it. Edit the server and add the key, or enter a password.",
                    server.name
                ));
            }
            None => None,
        };
        let proxy_jump = match &login.proxy_jump_id {
            Some(jump_id) if jump_id != id => {
                if !self.state.servers.iter().any(|s| &s.id == jump_id) {
                    return Err(anyhow!(
                        "Jump host not found in Vault: the jump host configured for \"{}\" is not \
                         in this vault. Edit the server and choose a jump host again.",
                        server.name
                    ));
                }
                Some(Box::new(self.build_connection_config(jump_id, depth + 1)?))
            }
            _ => None,
        };

        Ok(ConnectionConfig {
            host: server.host.clone(),
            port: login.port,
            username: login.username,
            password: login.password,
            private_key_path: login.key_path,
            private_key_pem,
            passphrase: login.passphrase,
            auth_method: login.auth_method,
            zerotier: server.zerotier.clone(),
            proxy_jump,
            forward_agent: server.forward_agent,
            keepalive_secs: server.keepalive_secs,
            env_vars: server.env_vars.clone(),
            port_knock: server.port_knock.clone(),
            skipped_key,
        })
    }

    // ── Host Groups (Nested + Inheritance) ────────────────────────────────────

    pub fn list_groups(&self) -> &[HostGroup] {
        &self.state.groups
    }

    pub fn ancestor_groups(&self, start_group_id: Option<&str>) -> Vec<&HostGroup> {
        let mut chain = Vec::new();
        let mut seen = HashSet::new();
        let mut cur = start_group_id;
        while let Some(gid) = cur {
            if !seen.insert(gid) {
                break;
            }
            let Some(grp) = self.state.groups.iter().find(|g| g.id == gid) else {
                break;
            };
            chain.push(grp);
            cur = grp.parent_id.as_deref();
        }
        chain
    }

    pub fn is_server_in_group_subtree(
        &self,
        server: &ServerSummary,
        target_group_id: &str,
    ) -> bool {
        self.ancestor_groups(server.group_id.as_deref())
            .into_iter()
            .any(|g| g.id == target_group_id)
    }

    pub fn add_group(&mut self, mut group: HostGroup) -> Result<String> {
        if group.name.trim().is_empty() {
            return Err(anyhow!("Group name is required"));
        }
        let _guard = self.begin_write()?;
        group.id = Uuid::new_v4().to_string();
        group.name = group.name.trim().to_string();
        if group.parent_id.as_deref() == Some(group.id.as_str()) {
            group.parent_id = None;
        }
        let id = group.id.clone();
        self.state.groups.push(group);
        self.save()?;
        Ok(id)
    }

    pub fn edit_group(&mut self, id: &str, updated: HostGroup) -> Result<()> {
        if updated.name.trim().is_empty() {
            return Err(anyhow!("Group name is required"));
        }
        if updated.parent_id.as_deref() == Some(id) {
            return Err(anyhow!("A group cannot be its own parent"));
        }
        let _guard = self.begin_write()?;
        if let Some(pid) = &updated.parent_id {
            if self
                .ancestor_groups(Some(pid.as_str()))
                .into_iter()
                .any(|g| g.id == id)
            {
                return Err(anyhow!("Cycle detected in group hierarchy"));
            }
        }
        let slot = self
            .state
            .groups
            .iter_mut()
            .find(|g| g.id == id)
            .ok_or_else(|| anyhow!("Group not found"))?;
        slot.name = updated.name.trim().to_string();
        slot.parent_id = updated.parent_id;
        slot.identity_id = updated.identity_id;
        slot.proxy_jump_id = updated.proxy_jump_id;
        slot.default_port = updated.default_port;
        slot.tags = updated.tags;
        self.save()
    }

    pub fn delete_group(&mut self, id: &str) -> Result<()> {
        let _guard = self.begin_write()?;
        self.remove_group_record(id);
        self.save()
    }

    fn remove_group_record(&mut self, id: &str) -> bool {
        let before = self.state.groups.len();
        let parent_of_deleted = self
            .state
            .groups
            .iter()
            .find(|g| g.id == id)
            .and_then(|g| g.parent_id.clone());
        self.state.groups.retain(|g| g.id != id);
        for g in &mut self.state.groups {
            if g.parent_id.as_deref() == Some(id) {
                g.parent_id = parent_of_deleted.clone();
            }
        }
        for s in &mut self.state.servers {
            if s.group_id.as_deref() == Some(id) {
                s.group_id = None;
            }
        }
        self.state.groups.len() != before
    }

    // ── Reusable Identities ───────────────────────────────────────────────────

    pub fn list_identities(&self) -> Vec<IdentitySummary> {
        self.state
            .identities
            .iter()
            .map(IdentitySummary::from)
            .collect()
    }

    pub fn add_identity(&mut self, input: IdentityInput) -> Result<String> {
        if input.name.trim().is_empty() {
            return Err(anyhow!("Identity name is required"));
        }
        let _guard = self.begin_write()?;
        let id = Uuid::new_v4().to_string();
        let entry = IdentityEntry {
            id: id.clone(),
            name: input.name.trim().to_string(),
            username: input.username.trim().to_string(),
            auth_method: input.auth_method,
            password: self.encrypt_opt(input.password)?,
            ssh_key_id: input.ssh_key_id,
            private_key_path: input.private_key_path.trim().to_string(),
            passphrase: self.encrypt_opt(input.passphrase)?,
        };
        self.state.identities.push(entry);
        self.save()?;
        Ok(id)
    }

    pub fn edit_identity(&mut self, id: &str, input: IdentityInput) -> Result<()> {
        let _guard = self.begin_write()?;
        let Some(existing) = self.state.identities.iter().find(|i| i.id == id).cloned() else {
            return Err(anyhow!("Identity not found"));
        };
        if input.name.trim().is_empty() {
            return Err(anyhow!("Identity name is required"));
        }
        let password = match input.password.filter(|p| !p.is_empty()) {
            Some(plain) => Some(self.crypto.encrypt_str(&plain)?),
            None => existing.password,
        };
        let passphrase = match input.passphrase.filter(|p| !p.is_empty()) {
            Some(plain) => Some(self.crypto.encrypt_str(&plain)?),
            None => existing.passphrase,
        };
        if let Some(slot) = self.state.identities.iter_mut().find(|i| i.id == id) {
            slot.name = input.name.trim().to_string();
            slot.username = input.username.trim().to_string();
            slot.auth_method = input.auth_method;
            slot.password = password;
            slot.ssh_key_id = input.ssh_key_id;
            slot.private_key_path = input.private_key_path.trim().to_string();
            slot.passphrase = passphrase;
        }
        self.save()
    }

    pub fn delete_identity(&mut self, id: &str) -> Result<()> {
        let _guard = self.begin_write()?;
        self.remove_identity_record(id);
        self.save()
    }

    fn remove_identity_record(&mut self, id: &str) -> bool {
        let before = self.state.identities.len();
        self.state.identities.retain(|i| i.id != id);
        for s in &mut self.state.servers {
            if s.identity_id.as_deref() == Some(id) {
                s.identity_id = None;
            }
        }
        for g in &mut self.state.groups {
            if g.identity_id.as_deref() == Some(id) {
                g.identity_id = None;
            }
        }
        self.state.identities.len() != before
    }

    // ── .glyph Server Export / Import (v2 & Mobile compatible container) ─────

    /// What `export_servers_encrypted` would write for every server, without secrets. See
    /// [`crate::models::describe_export`].
    pub fn export_contents(&self) -> Result<Vec<ExportItem>> {
        let display_name = |s: &ServerEntry| {
            if s.name.is_empty() {
                s.host.clone()
            } else {
                s.name.clone()
            }
        };
        self.state
            .servers
            .iter()
            .map(|s| {
                let login = self.resolve_login(s)?;
                Ok(ExportItem {
                    server_id: s.id.clone(),
                    name: display_name(s),
                    has_password: login.password.is_some_and(|p| !p.is_empty()),
                    key_left_out: login.ssh_key_id.is_some() || login.key_path.is_some(),
                    jump_host: login.proxy_jump_id.filter(|j| j != &s.id).and_then(|j| {
                        let jump = self.state.servers.iter().find(|s| s.id == j)?;
                        Some((j, display_name(jump)))
                    }),
                })
            })
            .collect()
    }

    /// Encrypts the chosen servers (all if `None` or empty) into a `.glyph` file. Each entry
    /// carries the login, port and jump host the server really uses, including what it
    /// takes from its identity and groups, because those are not in the file. Private keys
    /// are never written.
    pub fn export_servers_encrypted(
        &self,
        master_password: &str,
        server_ids: Option<&[String]>,
    ) -> Result<String> {
        let mut export_list: Vec<ServerEntry> = Vec::new();
        for s in &self.state.servers {
            if let Some(ids) = server_ids {
                if !ids.is_empty() && !ids.contains(&s.id) {
                    continue;
                }
            }
            let mut copy = s.clone();
            let login = self.resolve_login(s)?;
            copy.username = login.username;
            copy.port = login.port;
            copy.password = login.password;
            copy.passphrase = login.passphrase;
            copy.auth_method = login.auth_method;
            copy.ssh_key_id = login.ssh_key_id;
            copy.proxy_jump_id = login.proxy_jump_id;
            copy.private_key_path = login.key_path.unwrap_or_default();
            // Imported profiles can hold the key itself in the path field.
            if looks_like_private_key_text(&copy.private_key_path) {
                copy.private_key_path.clear();
                let has_password = copy.password.as_deref().is_some_and(|p| !p.is_empty());
                if copy.auth_method == AuthMethod::Password && !has_password {
                    // The key was the login; the importing side has to see that it is gone.
                    copy.auth_method = AuthMethod::KeyFile;
                }
            }
            // The .glyph format has no `bindAddress`; keep the export exactly as
            // older versions wrote it (an imported -R rule binds to loopback).
            for rule in &mut copy.saved_tunnels {
                rule.bind_address.clear();
            }
            export_list.push(copy);
        }
        let json = serde_json::to_string(&export_list)?;
        encrypt_glyph_export(&json, master_password)
    }

    pub fn decode_import_servers(
        &self,
        encrypted_content: &str,
        master_password: &str,
    ) -> Result<Vec<ServerEntry>> {
        let decrypted = Zeroizing::new(decrypt_glyph_export(encrypted_content, master_password)?);
        let invalid = || anyhow!("Invalid servers list format inside backup file");
        // Parsed exactly as before first; anything that parses this way is unchanged.
        if let Ok(list) = serde_json::from_str::<Vec<ServerEntry>>(&decrypted) {
            return Ok(list);
        }
        // The one tolerated difference: entries carrying both `privateKey` and
        // `privateKeyPath`. Any other repeated key is still rejected, as before.
        let NoDuplicateKeys(mut value) =
            serde_json::from_str::<NoDuplicateKeys>(&decrypted).map_err(|_| invalid())?;
        let mut merged = false;
        if let Some(entries) = value.as_array_mut() {
            for entry in entries {
                merged |= merge_private_key_aliases(entry);
            }
        }
        if !merged {
            return Err(invalid());
        }
        let list: Vec<ServerEntry> = serde_json::from_value(value).map_err(|_| invalid())?;
        Ok(list)
    }

    /// Adds servers read from a `.glyph` file. Links to keys, identities, groups and jump
    /// hosts that exist only in the exporting vault are removed, jump hosts in the same
    /// list are linked to their new entries, and the report says what each server lacks.
    pub fn import_servers(&mut self, list: Vec<ServerEntry>) -> Result<ImportReport> {
        let _guard = self.begin_write()?;
        let mut entries: Vec<ServerEntry> = Vec::with_capacity(list.len());
        let mut new_ids: HashMap<String, String> = HashMap::new();
        let mut jumps: Vec<Option<String>> = Vec::with_capacity(list.len());
        let mut notes: Vec<Vec<String>> = Vec::with_capacity(list.len());

        for mut s in list {
            notes.push(self.drop_foreign_links(&mut s));
            let old_id = s.id;
            jumps.push(s.proxy_jump_id.filter(|j| !j.is_empty() && *j != old_id));
            let entry = self.new_server_entry(ServerConfigInput {
                id: None,
                name: s.name,
                host: s.host,
                username: s.username,
                port: s.port,
                password: s.password,
                zerotier: s.zerotier,
                private_key_path: s.private_key_path,
                auth_method: s.auth_method,
                ssh_key_id: s.ssh_key_id,
                passphrase: s.passphrase,
                proxy_jump_id: None,
                tags: s.tags,
                group_id: s.group_id,
                identity_id: s.identity_id,
                forward_agent: s.forward_agent,
                keepalive_secs: s.keepalive_secs,
                startup_command: s.startup_command,
                env_vars: s.env_vars,
                port_knock: s.port_knock,
                saved_tunnels: s.saved_tunnels,
                auto_log: s.auto_log,
            })?;
            if !old_id.is_empty() {
                new_ids.entry(old_id).or_insert_with(|| entry.id.clone());
            }
            entries.push(entry);
        }

        for ((entry, jump), notes) in entries.iter_mut().zip(jumps).zip(&mut notes) {
            let Some(jump) = jump else { continue };
            entry.proxy_jump_id = new_ids.get(&jump).cloned().or_else(|| {
                let known = self.state.servers.iter().any(|s| s.id == jump);
                known.then_some(jump)
            });
            if entry.proxy_jump_id.is_none() {
                notes.push(
                    "This server used a jump host that was not imported with it. Choose a jump \
                     host, or it will connect directly."
                        .to_string(),
                );
            }
        }

        let report = ImportReport {
            added: entries.len(),
            missing: entries
                .iter()
                .zip(notes)
                .filter(|(_, notes)| !notes.is_empty())
                .map(|(e, notes)| ImportedServerNotes {
                    server_id: e.id.clone(),
                    name: e.name.clone(),
                    notes,
                })
                .collect(),
        };
        self.state.servers.extend(entries);
        self.save()?;
        Ok(report)
    }

    /// Removes links to keys, identities and groups that are not in this vault and returns
    /// what the server is missing because of it.
    fn drop_foreign_links(&self, s: &mut ServerEntry) -> Vec<String> {
        let mut notes = Vec::new();
        let has_password = s.password.as_deref().is_some_and(|p| !p.is_empty());

        let mut lost_identity = false;
        if let Some(id) = &s.identity_id {
            if !self.state.identities.iter().any(|i| &i.id == id) {
                s.identity_id = None;
                lost_identity = true;
            }
        }
        if let Some(id) = &s.group_id {
            if !self.state.groups.iter().any(|g| &g.id == id) {
                s.group_id = None;
                if s.port == 0 {
                    s.port = 22;
                }
            }
        }

        let mut lost_key = false;
        if let Some(id) = &s.ssh_key_id {
            if !self.has_ssh_key(id) {
                s.ssh_key_id = None;
                lost_key = true;
            }
        }
        let path = s.private_key_path.trim();
        let missing_file =
            !path.is_empty() && !looks_like_private_key_text(path) && !Path::new(path).exists();
        let has_key = s.ssh_key_id.is_some() || (!path.is_empty() && !missing_file);
        let wants_key = matches!(s.auth_method, AuthMethod::VaultKey | AuthMethod::KeyFile);
        // An identity that is in this vault can still supply the login.
        let inherits = s.identity_id.is_some() || s.group_id.is_some();

        if missing_file && s.auth_method == AuthMethod::KeyFile {
            notes.push(format!(
                "This server uses the SSH key file \"{path}\", which is not on this computer. \
                 Add the key, or choose Password and enter a password."
            ));
        } else if !has_key && (lost_key || missing_file || (wants_key && !inherits)) {
            let what = if missing_file {
                format!("the SSH key file \"{path}\", which is not on this computer")
            } else {
                "an SSH key that is not in the file".to_string()
            };
            notes.push(if has_password {
                format!("This server had {what}. It will sign in with its saved password.")
            } else {
                format!("This server used {what}. Add the key or enter a password.")
            });
        } else if !has_key && !has_password && !inherits && s.auth_method == AuthMethod::Password {
            notes.push(
                "The file has no password or key for this server. Add one if it needs it."
                    .to_string(),
            );
        }
        if lost_identity && s.username.trim().is_empty() {
            notes.push(
                "Its username came from a saved identity that is not in this vault. Enter the \
                 username; until then \"root\" is used."
                    .to_string(),
            );
        }
        notes
    }

    // ── SSH Key Vault ─────────────────────────────────────────────────────────

    pub fn list_ssh_keys(&self) -> Vec<SshKeySummary> {
        self.state
            .ssh_keys
            .iter()
            .map(SshKeySummary::from)
            .collect()
    }

    pub fn generate_ssh_key(
        &mut self,
        name: &str,
        algo: SshKeyAlgorithm,
        passphrase: Option<&str>,
    ) -> Result<SshKeySummary> {
        let key = Self::generate_ssh_key_material(name, algo, passphrase)?;
        self.store_generated_ssh_key(key)
    }

    /// The slow half of [`VaultManager::generate_ssh_key`]: creates the key pair
    /// without touching the vault, so a caller that shares the vault behind a lock
    /// can run it (an RSA-4096 key takes seconds) without holding that lock.
    pub fn generate_ssh_key_material(
        name: &str,
        algo: SshKeyAlgorithm,
        passphrase: Option<&str>,
    ) -> Result<GeneratedSshKey> {
        let mut rng = UnwrapErr(SysRng);
        let ssh_alg = match algo {
            SshKeyAlgorithm::Ed25519 => Algorithm::Ed25519,
            SshKeyAlgorithm::Rsa4096 => Algorithm::Rsa { hash: None },
            SshKeyAlgorithm::EcdsaP256 => Algorithm::Ecdsa {
                curve: EcdsaCurve::NistP256,
            },
        };
        let mut private = PrivateKey::random(&mut rng, ssh_alg)
            .map_err(|e| anyhow!("SSH key generation failed: {e}"))?;
        private.set_comment(name);

        let public_key_openssh = private
            .public_key()
            .to_openssh()
            .map_err(|e| anyhow!("Public key encoding failed: {e}"))?;
        let fingerprint_sha256 = private
            .public_key()
            .fingerprint(HashAlg::Sha256)
            .to_string();

        let (pem_str, has_passphrase) = match passphrase.filter(|p| !p.is_empty()) {
            Some(pass) => {
                let enc = private
                    .encrypt(&mut SysRng, pass)
                    .map_err(|e| anyhow!("Private key encryption failed: {e}"))?;
                (
                    Zeroizing::new(
                        enc.to_openssh(LineEnding::LF)
                            .map_err(|e| anyhow!("PEM encode failed: {e}"))?
                            .to_string(),
                    ),
                    true,
                )
            }
            None => (
                Zeroizing::new(
                    private
                        .to_openssh(LineEnding::LF)
                        .map_err(|e| anyhow!("PEM encode failed: {e}"))?
                        .to_string(),
                ),
                false,
            ),
        };

        Ok(GeneratedSshKey {
            name: name.trim().to_string(),
            algorithm: algo.to_string(),
            fingerprint_sha256,
            public_key_openssh,
            private_key_pem: pem_str,
            has_passphrase,
        })
    }

    /// Encrypts and saves a key made by [`VaultManager::generate_ssh_key_material`].
    pub fn store_generated_ssh_key(&mut self, key: GeneratedSshKey) -> Result<SshKeySummary> {
        let _guard = self.begin_write()?;
        let encrypted_private_key = self.crypto.encrypt_str(&key.private_key_pem)?;
        let entry = SshKeyEntry {
            id: Uuid::new_v4().to_string(),
            name: key.name,
            algorithm: key.algorithm,
            fingerprint_sha256: key.fingerprint_sha256,
            public_key_openssh: key.public_key_openssh,
            encrypted_private_key,
            has_passphrase: key.has_passphrase,
            created_at: Utc::now().to_rfc3339(),
        };
        let summary = SshKeySummary::from(&entry);
        self.state.ssh_keys.push(entry);
        self.save()?;
        Ok(summary)
    }

    pub fn import_ssh_key(
        &mut self,
        name: &str,
        private_key_pem: &str,
        passphrase: Option<&str>,
    ) -> Result<SshKeySummary> {
        // Accepts OpenSSH, classic PEM (PKCS#1 / EC), PKCS#8 and PuTTY keys; the text is
        // stored as given and decoded the same way when connecting.
        let has_passphrase = crate::ssh::private_key_is_encrypted(private_key_pem);
        if has_passphrase && passphrase.filter(|p| !p.is_empty()).is_none() {
            return Err(anyhow!("This SSH key is encrypted — passphrase required"));
        }
        let parsed = crate::ssh::decode_private_key(private_key_pem, passphrase)?;

        let public_key_openssh = parsed
            .public_key()
            .to_openssh()
            .map_err(|e| anyhow!("Public key encoding failed: {e}"))?;
        let fingerprint_sha256 = parsed.public_key().fingerprint(HashAlg::Sha256).to_string();
        let algorithm = parsed.algorithm().to_string();

        let _guard = self.begin_write()?;
        let encrypted_private_key = self.crypto.encrypt_str(private_key_pem.trim())?;
        let entry = SshKeyEntry {
            id: Uuid::new_v4().to_string(),
            name: name.trim().to_string(),
            algorithm,
            fingerprint_sha256,
            public_key_openssh,
            encrypted_private_key,
            has_passphrase,
            created_at: Utc::now().to_rfc3339(),
        };
        let summary = SshKeySummary::from(&entry);
        self.state.ssh_keys.push(entry);
        self.save()?;
        Ok(summary)
    }

    pub fn delete_ssh_key(&mut self, id: &str) -> Result<()> {
        let _guard = self.begin_write()?;
        self.remove_ssh_key_record(id);
        self.save()
    }

    fn remove_ssh_key_record(&mut self, id: &str) -> bool {
        let before = self.state.ssh_keys.len();
        self.state.ssh_keys.retain(|k| k.id != id);
        for s in &mut self.state.servers {
            if s.ssh_key_id.as_deref() == Some(id) {
                s.ssh_key_id = None;
                if s.auth_method == AuthMethod::VaultKey {
                    s.auth_method = AuthMethod::Password;
                }
            }
        }
        for i in &mut self.state.identities {
            if i.ssh_key_id.as_deref() == Some(id) {
                i.ssh_key_id = None;
                if i.auth_method == AuthMethod::VaultKey {
                    i.auth_method = AuthMethod::Password;
                }
            }
        }
        self.state.ssh_keys.len() != before
    }

    pub fn get_decrypted_ssh_key(&self, id: &str) -> Result<String> {
        let entry = self
            .state
            .ssh_keys
            .iter()
            .find(|k| k.id == id)
            .ok_or_else(|| anyhow!("SSH key not found in Vault"))?;
        self.crypto.decrypt_str(&entry.encrypted_private_key)
    }

    pub fn get_ssh_key_public(&self, id: &str) -> Option<String> {
        self.state
            .ssh_keys
            .iter()
            .find(|k| k.id == id)
            .map(|k| k.public_key_openssh.clone())
    }

    // ── Known Hosts (TOFU) ────────────────────────────────────────────────────

    pub fn verify_host_key(
        &self,
        host: &str,
        port: u16,
        fingerprint_sha256: &str,
    ) -> HostKeyStatus {
        let key = format!("{host}:{port}");
        match self.state.known_hosts.iter().find(|h| h.host_port == key) {
            None => HostKeyStatus::Unknown,
            Some(entry) if entry.fingerprint_sha256 == fingerprint_sha256 => HostKeyStatus::Trusted,
            Some(entry) => HostKeyStatus::Mismatch {
                expected: entry.fingerprint_sha256.clone(),
                actual: fingerprint_sha256.to_string(),
            },
        }
    }

    pub fn trust_host_key(
        &mut self,
        host: &str,
        port: u16,
        algorithm: &str,
        fingerprint_sha256: &str,
    ) -> Result<()> {
        let _guard = self.begin_write()?;
        let key = format!("{host}:{port}");
        self.state.known_hosts.retain(|h| h.host_port != key);
        self.state.known_hosts.push(KnownHostEntry {
            host_port: key,
            algorithm: algorithm.to_string(),
            fingerprint_sha256: fingerprint_sha256.to_string(),
            added_at: Utc::now().to_rfc3339(),
        });
        self.save()
    }

    pub fn known_hosts_map(&self) -> HashMap<String, String> {
        self.state
            .known_hosts
            .iter()
            .map(|h| (h.host_port.clone(), h.fingerprint_sha256.clone()))
            .collect()
    }

    pub fn list_known_hosts(&self) -> &[KnownHostEntry] {
        &self.state.known_hosts
    }

    pub fn remove_known_host(&mut self, host_port: &str) -> Result<()> {
        let _guard = self.begin_write()?;
        let before = self.state.known_hosts.len();
        self.state.known_hosts.retain(|h| h.host_port != host_port);
        if self.state.known_hosts.len() != before {
            self.save()?;
        }
        Ok(())
    }

    // ── Secrets Vault ─────────────────────────────────────────────────────────

    pub fn list_secrets(&self, server_id: &str) -> Vec<SecretSummary> {
        self.state
            .secrets
            .get(server_id)
            .map(|items| {
                items
                    .iter()
                    .map(|s| SecretSummary {
                        id: s.id.clone(),
                        name: s.name.clone(),
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn add_secret(&mut self, server_id: &str, name: &str, value: &str) -> Result<String> {
        let _guard = self.begin_write()?;
        let enc = self.crypto.encrypt_str(value)?;
        let id = Uuid::new_v4().to_string();
        self.state
            .secrets
            .entry(server_id.to_string())
            .or_default()
            .push(SecretEntry {
                id: id.clone(),
                name: name.to_string(),
                value: Some(enc),
            });
        self.save()?;
        Ok(id)
    }

    pub fn delete_secret(&mut self, secret_id: &str) -> Result<()> {
        let _guard = self.begin_write()?;
        if self.remove_secret_record(secret_id) {
            self.save()?;
        }
        Ok(())
    }

    fn remove_secret_record(&mut self, secret_id: &str) -> bool {
        let mut changed = false;
        for items in self.state.secrets.values_mut() {
            let before = items.len();
            items.retain(|s| s.id != secret_id);
            if items.len() != before {
                changed = true;
            }
        }
        changed
    }

    pub fn get_secret_value(&self, secret_id: &str) -> Result<Option<String>> {
        for items in self.state.secrets.values() {
            if let Some(secret) = items.iter().find(|s| s.id == secret_id) {
                if let Some(enc) = &secret.value {
                    return Ok(Some(self.crypto.decrypt_str(enc)?));
                }
            }
        }
        Ok(None)
    }

    pub fn export_secrets_encrypted(
        &self,
        server_id: &str,
        master_password: &str,
    ) -> Result<String> {
        let mut list = Vec::new();
        if let Some(items) = self.state.secrets.get(server_id) {
            for s in items {
                let plain = self.decrypt_opt(s.value.as_ref())?;
                list.push(SecretEntry {
                    id: s.id.clone(),
                    name: s.name.clone(),
                    value: plain,
                });
            }
        }
        let json = serde_json::to_string(&list)?;
        encrypt_glyph_export(&json, master_password)
    }

    pub fn import_secrets_encrypted(
        &mut self,
        server_id: &str,
        encrypted_content: &str,
        master_password: &str,
    ) -> Result<usize> {
        let decrypted = Zeroizing::new(decrypt_glyph_export(encrypted_content, master_password)?);
        let list: Vec<SecretEntry> = serde_json::from_str(&decrypted)?;
        let _guard = self.begin_write()?;
        let mut count = 0;
        for s in list {
            if let Some(val) = s.value {
                self.add_secret(server_id, &s.name, &val)?;
                count += 1;
            }
        }
        Ok(count)
    }

    // ── Per-Server Command Snippets & Global Snippet Packages ─────────────────

    pub fn list_commands(&self, server_id: &str) -> Vec<CommandSnippet> {
        if let Some(list) = self.state.commands.get(server_id) {
            let mut sorted = list.clone();
            sorted.sort_by_key(|a| std::cmp::Reverse(a.uses));
            return sorted;
        }
        default_commands()
    }

    pub fn add_command(&mut self, server_id: &str, name: &str, cmd: &str) -> Result<u64> {
        let _guard = self.begin_write()?;
        let list = self
            .state
            .commands
            .entry(server_id.to_string())
            .or_insert_with(default_commands);
        let id = next_snippet_id(list);
        list.push(CommandSnippet {
            id,
            name: name.to_string(),
            cmd: cmd.to_string(),
            uses: 0,
        });
        self.save()?;
        Ok(id)
    }

    pub fn remove_command(&mut self, server_id: &str, id: u64) -> Result<()> {
        let _guard = self.begin_write()?;
        let list = self
            .state
            .commands
            .entry(server_id.to_string())
            .or_insert_with(default_commands);
        list.retain(|c| c.id != id);
        self.save()
    }

    pub fn increment_command_use(&mut self, server_id: &str, id: u64) -> Result<()> {
        let _guard = self.begin_write()?;
        let list = self
            .state
            .commands
            .entry(server_id.to_string())
            .or_insert_with(default_commands);
        if let Some(c) = list.iter_mut().find(|c| c.id == id) {
            c.uses += 1;
            self.save()?;
        }
        Ok(())
    }

    pub fn list_snippet_packages(&self) -> &[SnippetPackage] {
        &self.state.snippet_packages
    }

    pub fn add_snippet_package(&mut self, name: &str, description: &str) -> Result<String> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err(anyhow!("Package name is required"));
        }
        let _guard = self.begin_write()?;
        let id = Uuid::new_v4().to_string();
        self.state.snippet_packages.push(SnippetPackage {
            id: id.clone(),
            name: trimmed.to_string(),
            description: description.trim().to_string(),
            snippets: Vec::new(),
        });
        self.save()?;
        Ok(id)
    }

    pub fn delete_snippet_package(&mut self, package_id: &str) -> Result<()> {
        let _guard = self.begin_write()?;
        self.state.snippet_packages.retain(|p| p.id != package_id);
        self.save()
    }

    pub fn add_package_snippet(&mut self, package_id: &str, name: &str, cmd: &str) -> Result<u64> {
        let _guard = self.begin_write()?;
        let pkg = self
            .state
            .snippet_packages
            .iter_mut()
            .find(|p| p.id == package_id)
            .ok_or_else(|| anyhow!("Snippet package not found"))?;
        let id = next_snippet_id(&pkg.snippets);
        pkg.snippets.push(CommandSnippet {
            id,
            name: name.trim().to_string(),
            cmd: cmd.to_string(),
            uses: 0,
        });
        self.save()?;
        Ok(id)
    }

    pub fn remove_package_snippet(&mut self, package_id: &str, snippet_id: u64) -> Result<()> {
        let _guard = self.begin_write()?;
        if let Some(pkg) = self
            .state
            .snippet_packages
            .iter_mut()
            .find(|p| p.id == package_id)
        {
            pkg.snippets.retain(|s| s.id != snippet_id);
            self.save()?;
        }
        Ok(())
    }

    // ── Terminal Highlight Rules ──────────────────────────────────────────────

    pub fn list_highlight_rules(&self) -> &[HighlightRule] {
        &self.state.highlight_rules
    }

    pub fn save_highlight_rules(&mut self, rules: Vec<HighlightRule>) -> Result<()> {
        let _guard = self.begin_write()?;
        self.state.highlight_rules = rules;
        self.save()
    }

    // ── Optional App Lock (passcode screen) & Idle Lock ───────────────────────
    //
    // The app lock is a gate in front of the user interface. The passcode is not
    // an encryption key: the vault key lives in the OS keychain and is loaded
    // before any passcode is asked for, and the lock settings sit in the vault
    // file next to the data. It keeps a passer-by out of an unlocked session; it
    // does not protect the vault file from someone who can read or edit it.

    pub fn app_lock_config(&self) -> &AppLockConfig {
        &self.state.app_lock
    }

    pub fn set_app_lock_passcode(&mut self, passcode: &str, idle_timeout_mins: u32) -> Result<()> {
        if passcode.chars().count() < APP_LOCK_MIN_PASSCODE_CHARS {
            return Err(anyhow!(
                "App lock passcode must be at least {APP_LOCK_MIN_PASSCODE_CHARS} characters"
            ));
        }
        let hash = Argon2::default()
            .hash_password(passcode.as_bytes())
            .map_err(|e| anyhow!("Passcode hashing failed: {e}"))?
            .to_string();
        let _guard = self.begin_write()?;
        self.state.app_lock = AppLockConfig {
            enabled: true,
            password_hash: Some(hash),
            idle_timeout_mins,
            failed_attempts: 0,
            retry_not_before_ms: None,
        };
        self.save()
    }

    pub fn set_app_lock_timeout(&mut self, idle_timeout_mins: u32) -> Result<()> {
        let _guard = self.begin_write()?;
        self.state.app_lock.idle_timeout_mins = idle_timeout_mins;
        self.save()
    }

    pub fn disable_app_lock(&mut self) -> Result<()> {
        let _guard = self.begin_write()?;
        self.state.app_lock = AppLockConfig::default();
        self.save()
    }

    /// Checks a passcode against the stored hash without counting the attempt.
    /// Interactive unlock screens should call [`Self::try_unlock_app_lock`], which
    /// slows down repeated wrong guesses.
    pub fn verify_app_lock_passcode(&self, passcode: &str) -> bool {
        let Some(raw_hash) = self.state.app_lock.password_hash.as_deref() else {
            return !self.state.app_lock.enabled;
        };
        let Ok(parsed) = PasswordHash::new(raw_hash) else {
            return false;
        };
        Argon2::default()
            .verify_password(passcode.as_bytes(), &parsed)
            .is_ok()
    }

    /// Seconds until the app lock accepts another passcode attempt; 0 when it does now.
    pub fn app_lock_retry_after_secs(&self) -> u64 {
        self.app_lock_retry_after_at(now_ms())
    }

    fn app_lock_retry_after_at(&self, now: i64) -> u64 {
        let Some(not_before) = self.state.app_lock.retry_not_before_ms else {
            return 0;
        };
        let remaining_ms = not_before.saturating_sub(now);
        if remaining_ms <= 0 {
            return 0;
        }
        // Capped so that a system clock moved backwards cannot show a wait longer
        // than the longest delay; `try_unlock_app_lock_at` shortens the stored value
        // to match, so the lock-out does not last longer than this either.
        (remaining_ms as u64)
            .div_ceil(1000)
            .min(APP_LOCK_MAX_DELAY_SECS)
    }

    /// One app-lock unlock attempt with throttling. The first
    /// 5 wrong passcodes are free; after that each further miss doubles a waiting
    /// period (30 s, 60 s, ... up to 15 minutes) during which attempts are refused
    /// without being checked. The counter is stored in the vault, so restarting
    /// the app does not reset it; a correct passcode does.
    pub fn try_unlock_app_lock(&mut self, passcode: &str) -> Result<AppLockAttempt> {
        self.try_unlock_app_lock_at(passcode, now_ms())
    }

    fn try_unlock_app_lock_at(&mut self, passcode: &str, now: i64) -> Result<AppLockAttempt> {
        let _guard = self.begin_write()?;
        // A stored wait that ends further ahead than the longest delay can only come
        // from a clock that was moved backwards. It is shortened to the longest delay
        // from now, so the lock-out cannot outlast what the screen shows.
        let max_wait_ms = (APP_LOCK_MAX_DELAY_SECS as i64).saturating_mul(1000);
        if let Some(not_before) = self.state.app_lock.retry_not_before_ms {
            if not_before.saturating_sub(now) > max_wait_ms {
                self.state.app_lock.retry_not_before_ms = Some(now.saturating_add(max_wait_ms));
                self.save()?;
            }
        }
        let retry_after_secs = self.app_lock_retry_after_at(now);
        if retry_after_secs > 0 {
            return Ok(AppLockAttempt::Throttled { retry_after_secs });
        }
        if self.verify_app_lock_passcode(passcode) {
            let lock = &mut self.state.app_lock;
            if lock.failed_attempts != 0 || lock.retry_not_before_ms.is_some() {
                lock.failed_attempts = 0;
                lock.retry_not_before_ms = None;
                self.save()?;
            }
            return Ok(AppLockAttempt::Unlocked);
        }
        let lock = &mut self.state.app_lock;
        lock.failed_attempts = lock.failed_attempts.saturating_add(1);
        let retry_after_secs = app_lock_delay_secs(lock.failed_attempts);
        lock.retry_not_before_ms = (retry_after_secs > 0)
            .then(|| now.saturating_add((retry_after_secs as i64).saturating_mul(1000)));
        self.save()?;
        Ok(AppLockAttempt::Wrong { retry_after_secs })
    }

    // ── End-to-end encrypted sync ─────────────────────────────────────────────

    pub fn sync_config(&self) -> &SyncConfig {
        &self.state.sync_config
    }

    pub fn save_sync_config(
        &mut self,
        backend: SyncBackend,
        folder_path: String,
        webdav_url: String,
        webdav_username: String,
        webdav_password: Option<String>,
    ) -> Result<()> {
        let _guard = self.begin_write()?;
        let encrypted_webdav_password = match webdav_password.filter(|p| !p.is_empty()) {
            Some(plain) => Some(self.crypto.encrypt_str(&plain)?),
            None => self.state.sync_config.encrypted_webdav_password.clone(),
        };
        self.state.sync_config = SyncConfig {
            backend,
            folder_path: folder_path.trim().to_string(),
            webdav_url: webdav_url.trim().to_string(),
            webdav_username: webdav_username.trim().to_string(),
            encrypted_webdav_password,
            last_sync_at: self.state.sync_config.last_sync_at.clone(),
            allow_insecure_http: self.state.sync_config.allow_insecure_http,
        };
        self.save()
    }

    /// Opts in to (or out of) syncing with a plain `http://` WebDAV endpoint.
    pub fn set_sync_allow_insecure_http(&mut self, allow: bool) -> Result<()> {
        let _guard = self.begin_write()?;
        self.state.sync_config.allow_insecure_http = allow;
        self.save()
    }

    pub fn decrypt_webdav_password(&self) -> Result<Option<String>> {
        self.decrypt_opt(self.state.sync_config.encrypted_webdav_password.as_ref())
    }

    pub fn mark_synced_at(&mut self, iso_ts: String) -> Result<()> {
        let _guard = self.begin_write()?;
        self.state.sync_config.last_sync_at = Some(iso_ts);
        self.save()
    }

    pub fn export_full_sync_snapshot(&self, passphrase: &str) -> Result<String> {
        let mut servers = Vec::with_capacity(self.state.servers.len());
        for s in &self.state.servers {
            let mut copy = s.clone();
            copy.password = self.decrypt_opt(s.password.as_ref())?;
            copy.passphrase = self.decrypt_opt(s.passphrase.as_ref())?;
            servers.push(copy);
        }
        let mut identities = Vec::with_capacity(self.state.identities.len());
        for ident in &self.state.identities {
            let mut copy = ident.clone();
            copy.password = self.decrypt_opt(ident.password.as_ref())?;
            copy.passphrase = self.decrypt_opt(ident.passphrase.as_ref())?;
            identities.push(copy);
        }
        let mut ssh_keys = Vec::with_capacity(self.state.ssh_keys.len());
        for k in &self.state.ssh_keys {
            let pem = self.crypto.decrypt_str(&k.encrypted_private_key)?;
            ssh_keys.push(ExportedSshKey {
                id: k.id.clone(),
                name: k.name.clone(),
                algorithm: k.algorithm.clone(),
                fingerprint_sha256: k.fingerprint_sha256.clone(),
                public_key_openssh: k.public_key_openssh.clone(),
                private_key_pem: pem,
                has_passphrase: k.has_passphrase,
                created_at: k.created_at.clone(),
            });
        }

        let mut secrets = BTreeMap::new();
        for (server_id, items) in &self.state.secrets {
            if items.is_empty() || !self.state.servers.iter().any(|s| &s.id == server_id) {
                continue;
            }
            let mut plain_items = Vec::with_capacity(items.len());
            for s in items {
                plain_items.push(SecretEntry {
                    id: s.id.clone(),
                    name: s.name.clone(),
                    value: self.decrypt_opt(s.value.as_ref())?,
                });
            }
            secrets.insert(server_id.clone(), plain_items);
        }

        let modified = synced_records(&self.state)
            .into_iter()
            .map(|(key, _)| {
                let updated_ms = self.state.sync_meta.get(&key).map_or(0, |m| m.updated_ms);
                (key, updated_ms)
            })
            .collect();

        let snap = FullSyncSnapshot {
            version: SYNC_SNAPSHOT_VERSION,
            exported_at: Utc::now().to_rfc3339(),
            servers,
            groups: self.state.groups.clone(),
            identities,
            ssh_keys,
            snippet_packages: self.state.snippet_packages.clone(),
            highlight_rules: self.state.highlight_rules.clone(),
            secrets,
            modified,
            tombstones: self.state.sync_tombstones.clone(),
        };
        let json = Zeroizing::new(serde_json::to_string(&snap)?);
        encrypt_sync_snapshot(&json, passphrase)
    }

    fn synced_record_exists(&self, kind: &str, id: &str) -> bool {
        let st = &self.state;
        match kind {
            "server" => st.servers.iter().any(|r| r.id == id),
            "group" => st.groups.iter().any(|r| r.id == id),
            "identity" => st.identities.iter().any(|r| r.id == id),
            "key" => st.ssh_keys.iter().any(|r| r.id == id),
            "package" => st.snippet_packages.iter().any(|r| r.id == id),
            "rule" => st.highlight_rules.iter().any(|r| r.id == id),
            "secret" => st.secrets.values().flatten().any(|r| r.id == id),
            _ => false,
        }
    }

    fn remove_synced_record(&mut self, kind: &str, id: &str) -> bool {
        match kind {
            "server" => self.remove_server_record(id),
            "group" => self.remove_group_record(id),
            "identity" => self.remove_identity_record(id),
            "key" => self.remove_ssh_key_record(id),
            "package" => {
                let before = self.state.snippet_packages.len();
                self.state.snippet_packages.retain(|p| p.id != id);
                self.state.snippet_packages.len() != before
            }
            "rule" => {
                let before = self.state.highlight_rules.len();
                self.state.highlight_rules.retain(|r| r.id != id);
                self.state.highlight_rules.len() != before
            }
            "secret" => self.remove_secret_record(id),
            _ => false,
        }
    }

    fn local_modified_ms(&self, key: &str) -> i64 {
        self.state.sync_meta.get(key).map_or(0, |m| m.updated_ms)
    }

    /// Last-writer-wins decision for one record arriving from a snapshot.
    fn incoming_action(&self, key: &str, exists_locally: bool, remote_ms: i64) -> Incoming {
        if exists_locally {
            // Ties keep the local copy, which is also what happens for every record
            // of a snapshot written before timestamps existed (all zero).
            return if remote_ms > self.local_modified_ms(key) {
                Incoming::Replace
            } else {
                Incoming::Skip
            };
        }
        match self.state.sync_tombstones.get(key) {
            // Deleted here at or after the remote version was written: stays deleted.
            Some(deleted_ms) if *deleted_ms >= remote_ms => Incoming::Skip,
            _ => Incoming::Add,
        }
    }

    /// Records that the local copy of `key` now equals the remote version.
    fn adopt_remote_meta(&mut self, key: String, remote_ms: i64, hash: String) {
        self.state.sync_tombstones.remove(&key);
        self.state.sync_meta.insert(
            key,
            RecordMeta {
                updated_ms: remote_ms,
                hash,
            },
        );
    }

    /// Merges a snapshot from the sync location into this vault, record by record,
    /// last writer wins:
    ///
    /// * a record that exists on both sides is replaced when the remote copy was
    ///   modified later, so edits propagate;
    /// * a record deleted on another device is deleted here unless it was edited
    ///   here after that deletion, and a record deleted here is not brought back
    ///   by an older remote copy;
    /// * a record that only exists remotely is added.
    ///
    /// "Later" is judged by each device's own clock, per whole record: two devices
    /// editing different fields of the same server between syncs keep only the
    /// later edit, and a device whose clock is badly wrong can win or lose unfairly.
    ///
    /// Snapshots written before per-record timestamps existed carry none, which
    /// reads as timestamp 0 for every record: nothing local is overwritten, missing
    /// records are added, and local deletions still hold. Known hosts and per-server
    /// command snippets are deliberately not synced (see `FullSyncSnapshot`).
    pub fn merge_sync_snapshot(
        &mut self,
        encrypted_blob: &str,
        passphrase: &str,
    ) -> Result<SyncMergeStats> {
        let plain = Zeroizing::new(decrypt_sync_snapshot(encrypted_blob, passphrase)?);
        let snap: FullSyncSnapshot = serde_json::from_str(&plain)
            .context("Sync snapshot payload is malformed or incompatible")?;
        let _guard = self.begin_write()?;
        let mut stats = SyncMergeStats::default();
        let remote_ms = |key: &str| snap.modified.get(key).copied().unwrap_or(0);

        for (key, deleted_ms) in &snap.tombstones {
            let Some((kind, id)) = key.split_once(':') else {
                continue;
            };
            if self.synced_record_exists(kind, id) {
                if *deleted_ms < self.local_modified_ms(key) {
                    // Edited here after it was deleted elsewhere: the edit wins.
                    continue;
                }
                self.remove_synced_record(kind, id);
                self.state.sync_meta.remove(key);
                stats.records_deleted += 1;
            }
            let entry = self
                .state
                .sync_tombstones
                .entry(key.clone())
                .or_insert(*deleted_ms);
            *entry = (*entry).max(*deleted_ms);
        }

        for g in snap.groups {
            let key = sync_key("group", &g.id);
            let ts = remote_ms(&key);
            let exists = self.state.groups.iter().any(|eg| eg.id == g.id);
            let action = self.incoming_action(&key, exists, ts);
            if matches!(action, Incoming::Skip) {
                continue;
            }
            let hash = hash_json(&g);
            let id = g.id.clone();
            upsert(&mut self.state.groups, g, |eg| eg.id == id);
            self.adopt_remote_meta(key, ts, hash);
            count_incoming(&action, &mut stats.groups_added, &mut stats.records_updated);
        }
        for k in snap.ssh_keys {
            let key = sync_key("key", &k.id);
            let ts = remote_ms(&key);
            let exists = self.state.ssh_keys.iter().any(|ek| ek.id == k.id);
            let action = self.incoming_action(&key, exists, ts);
            // The same key pair stored under another id is not imported twice.
            let duplicate = matches!(action, Incoming::Add)
                && self
                    .state
                    .ssh_keys
                    .iter()
                    .any(|ek| ek.fingerprint_sha256 == k.fingerprint_sha256);
            if matches!(action, Incoming::Skip) || duplicate {
                continue;
            }
            let entry = SshKeyEntry {
                encrypted_private_key: self.crypto.encrypt_str(&k.private_key_pem)?,
                id: k.id,
                name: k.name,
                algorithm: k.algorithm,
                fingerprint_sha256: k.fingerprint_sha256,
                public_key_openssh: k.public_key_openssh,
                has_passphrase: k.has_passphrase,
                created_at: k.created_at,
            };
            let hash = hash_json(&entry);
            let id = entry.id.clone();
            upsert(&mut self.state.ssh_keys, entry, |ek| ek.id == id);
            self.adopt_remote_meta(key, ts, hash);
            count_incoming(&action, &mut stats.keys_added, &mut stats.records_updated);
        }
        for mut ident in snap.identities {
            let key = sync_key("identity", &ident.id);
            let ts = remote_ms(&key);
            let exists = self.state.identities.iter().any(|ei| ei.id == ident.id);
            let action = self.incoming_action(&key, exists, ts);
            if matches!(action, Incoming::Skip) {
                continue;
            }
            ident.password = self.encrypt_opt(ident.password)?;
            ident.passphrase = self.encrypt_opt(ident.passphrase)?;
            let hash = hash_json(&ident);
            let id = ident.id.clone();
            upsert(&mut self.state.identities, ident, |ei| ei.id == id);
            self.adopt_remote_meta(key, ts, hash);
            count_incoming(
                &action,
                &mut stats.identities_added,
                &mut stats.records_updated,
            );
        }
        for pkg in snap.snippet_packages {
            let key = sync_key("package", &pkg.id);
            let ts = remote_ms(&key);
            let exists = self.state.snippet_packages.iter().any(|ep| ep.id == pkg.id);
            let action = self.incoming_action(&key, exists, ts);
            let duplicate = matches!(action, Incoming::Add)
                && self
                    .state
                    .snippet_packages
                    .iter()
                    .any(|ep| ep.name.eq_ignore_ascii_case(&pkg.name));
            if matches!(action, Incoming::Skip) || duplicate {
                continue;
            }
            let hash = hash_json(&pkg);
            let id = pkg.id.clone();
            upsert(&mut self.state.snippet_packages, pkg, |ep| ep.id == id);
            self.adopt_remote_meta(key, ts, hash);
            count_incoming(
                &action,
                &mut stats.packages_added,
                &mut stats.records_updated,
            );
        }
        for mut srv in snap.servers {
            let key = sync_key("server", &srv.id);
            let ts = remote_ms(&key);
            let local_os = self
                .state
                .servers
                .iter()
                .find(|es| es.id == srv.id)
                .map(|es| es.os.clone());
            let action = self.incoming_action(&key, local_os.is_some(), ts);
            // The same host and user saved independently on two devices stays one entry.
            let duplicate = matches!(action, Incoming::Add)
                && self.state.servers.iter().any(|es| {
                    es.host == srv.host && es.port == srv.port && es.username == srv.username
                });
            if matches!(action, Incoming::Skip) || duplicate {
                continue;
            }
            srv.password = self.encrypt_opt(srv.password)?;
            srv.passphrase = self.encrypt_opt(srv.passphrase)?;
            if srv.os.is_none() {
                srv.os = local_os.flatten();
            }
            let hash = server_hash(&srv);
            let id = srv.id.clone();
            upsert(&mut self.state.servers, srv, |es| es.id == id);
            self.adopt_remote_meta(key, ts, hash);
            count_incoming(
                &action,
                &mut stats.servers_added,
                &mut stats.records_updated,
            );
        }
        for rule in snap.highlight_rules {
            let key = sync_key("rule", &rule.id);
            let ts = remote_ms(&key);
            let exists = self.state.highlight_rules.iter().any(|r| r.id == rule.id);
            let action = self.incoming_action(&key, exists, ts);
            if matches!(action, Incoming::Skip) {
                continue;
            }
            let hash = hash_json(&rule);
            let id = rule.id.clone();
            upsert(&mut self.state.highlight_rules, rule, |r| r.id == id);
            self.adopt_remote_meta(key, ts, hash);
            if matches!(action, Incoming::Replace) {
                stats.records_updated += 1;
            }
        }
        for (server_id, items) in snap.secrets {
            // Secrets belong to a server; skip those whose server is not here.
            if !self.state.servers.iter().any(|s| s.id == server_id) {
                continue;
            }
            for s in items {
                let key = sync_key("secret", &s.id);
                let ts = remote_ms(&key);
                let exists = self.synced_record_exists("secret", &s.id);
                let action = self.incoming_action(&key, exists, ts);
                if matches!(action, Incoming::Skip) {
                    continue;
                }
                let entry = SecretEntry {
                    value: self.encrypt_opt(s.value)?,
                    id: s.id,
                    name: s.name,
                };
                let hash = secret_hash(&server_id, &entry);
                self.remove_secret_record(&entry.id);
                self.state
                    .secrets
                    .entry(server_id.clone())
                    .or_default()
                    .push(entry);
                self.adopt_remote_meta(key, ts, hash);
                count_incoming(
                    &action,
                    &mut stats.secrets_added,
                    &mut stats.records_updated,
                );
            }
        }

        self.save()?;
        Ok(stats)
    }
}

fn upsert<T>(list: &mut Vec<T>, item: T, same: impl Fn(&T) -> bool) {
    match list.iter_mut().find(|existing| same(existing)) {
        Some(slot) => *slot = item,
        None => list.push(item),
    }
}

fn count_incoming(action: &Incoming, added: &mut usize, updated: &mut usize) {
    match action {
        Incoming::Add => *added += 1,
        Incoming::Replace => *updated += 1,
        Incoming::Skip => {}
    }
}

fn app_lock_delay_secs(failed_attempts: u32) -> u64 {
    if failed_attempts < APP_LOCK_FREE_ATTEMPTS {
        return 0;
    }
    let doublings = (failed_attempts - APP_LOCK_FREE_ATTEMPTS).min(16);
    (APP_LOCK_BASE_DELAY_SECS << doublings).min(APP_LOCK_MAX_DELAY_SECS)
}

/// Mobile exports of a server that came from the desktop carry the key location
/// under both `privateKeyPath` (kept from the desktop) and `privateKey` (written by
/// the mobile editor). Both names map to the same field here, which serde rejects
/// as a duplicate, so they are folded into one before parsing. The mobile editor's
/// value is the one the user last saw, so it wins when it is not empty. An entry
/// without both names is left exactly as it is. Returns true when it changed one.
fn merge_private_key_aliases(entry: &mut serde_json::Value) -> bool {
    const NAMES: [&str; 2] = ["privateKey", "privateKeyPath"];
    let Some(obj) = entry.as_object_mut() else {
        return false;
    };
    if !NAMES.iter().all(|n| obj.contains_key(*n)) {
        return false;
    }
    let chosen = NAMES
        .iter()
        .filter_map(|n| obj.get(*n).and_then(|v| v.as_str()))
        .find(|v| !v.trim().is_empty())
        .unwrap_or_default()
        .to_string();
    for name in NAMES {
        obj.remove(name);
    }
    obj.insert(
        "privateKeyPath".to_string(),
        serde_json::Value::String(chosen),
    );
    true
}

/// JSON parsed into a [`serde_json::Value`] that, unlike `Value` itself, rejects an
/// object with the same key twice (as the derived `ServerEntry` parser does), so the
/// `.glyph` import fallback does not silently pick one of two values.
struct NoDuplicateKeys(serde_json::Value);

impl<'de> Deserialize<'de> for NoDuplicateKeys {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        d.deserialize_any(NoDuplicateKeysVisitor)
            .map(NoDuplicateKeys)
    }
}

struct NoDuplicateKeysVisitor;

impl<'de> serde::de::Visitor<'de> for NoDuplicateKeysVisitor {
    type Value = serde_json::Value;

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("any JSON value")
    }

    fn visit_bool<E>(self, v: bool) -> std::result::Result<Self::Value, E> {
        Ok(v.into())
    }

    fn visit_i64<E>(self, v: i64) -> std::result::Result<Self::Value, E> {
        Ok(v.into())
    }

    fn visit_u64<E>(self, v: u64) -> std::result::Result<Self::Value, E> {
        Ok(v.into())
    }

    fn visit_f64<E>(self, v: f64) -> std::result::Result<Self::Value, E> {
        Ok(serde_json::Number::from_f64(v).map_or(serde_json::Value::Null, Into::into))
    }

    fn visit_str<E>(self, v: &str) -> std::result::Result<Self::Value, E> {
        Ok(v.into())
    }

    fn visit_string<E>(self, v: String) -> std::result::Result<Self::Value, E> {
        Ok(v.into())
    }

    fn visit_unit<E>(self) -> std::result::Result<Self::Value, E> {
        Ok(serde_json::Value::Null)
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(
        self,
        mut seq: A,
    ) -> std::result::Result<Self::Value, A::Error> {
        let mut items = Vec::new();
        while let Some(NoDuplicateKeys(item)) = seq.next_element()? {
            items.push(item);
        }
        Ok(serde_json::Value::Array(items))
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(
        self,
        mut map: A,
    ) -> std::result::Result<Self::Value, A::Error> {
        let mut obj = serde_json::Map::new();
        while let Some(key) = map.next_key::<String>()? {
            let NoDuplicateKeys(value) = map.next_value()?;
            if obj.contains_key(&key) {
                return Err(serde::de::Error::custom(format!("duplicate field `{key}`")));
            }
            obj.insert(key, value);
        }
        Ok(serde_json::Value::Object(obj))
    }
}

/// Extracts unique `{{var_name}}` placeholders in left-to-right appearance order.
pub fn extract_template_vars(cmd: &str) -> Vec<String> {
    let re = Regex::new(r"\{\{\s*([a-zA-Z0-9_.\-]+)\s*\}\}").expect("valid regex");
    let mut vars = Vec::new();
    let mut seen = HashSet::new();
    for cap in re.captures_iter(cmd) {
        if let Some(m) = cap.get(1) {
            let name = m.as_str().to_string();
            if seen.insert(name.clone()) {
                vars.push(name);
            }
        }
    }
    vars
}

/// Replaces `{{var}}` placeholders in `cmd` with the provided map values.
pub fn render_template_cmd(cmd: &str, values: &HashMap<String, String>) -> String {
    let re = Regex::new(r"\{\{\s*([a-zA-Z0-9_.\-]+)\s*\}\}").expect("valid regex");
    re.replace_all(cmd, |caps: &regex::Captures<'_>| {
        let key = caps.get(1).map(|m| m.as_str()).unwrap_or("");
        values.get(key).cloned().unwrap_or_default()
    })
    .into_owned()
}

fn default_commands() -> Vec<CommandSnippet> {
    vec![
        CommandSnippet {
            id: 1,
            name: "Update System".to_string(),
            cmd: "sudo apt update && sudo apt upgrade -y".to_string(),
            uses: 0,
        },
        CommandSnippet {
            id: 2,
            name: "Check Logs".to_string(),
            cmd: "tail -f /var/log/syslog".to_string(),
            uses: 0,
        },
        CommandSnippet {
            id: 3,
            name: "List Ports".to_string(),
            cmd: "ss -tulpn".to_string(),
            uses: 0,
        },
    ]
}

fn default_snippet_packages() -> Vec<SnippetPackage> {
    vec![
        SnippetPackage {
            id: "pkg-sysops".to_string(),
            name: "System Ops".to_string(),
            description: "Essential Linux admin diagnostics and systemd commands".to_string(),
            snippets: vec![
                CommandSnippet {
                    id: 101,
                    name: "Restart Service".to_string(),
                    cmd: "sudo systemctl restart {{service}} && systemctl status {{service}} --no-pager".to_string(),
                    uses: 0,
                },
                CommandSnippet {
                    id: 102,
                    name: "Tail Journal Logs".to_string(),
                    cmd: "sudo journalctl -u {{service}} -n {{lines}} --no-pager".to_string(),
                    uses: 0,
                },
                CommandSnippet {
                    id: 103,
                    name: "Disk & Memory Snapshot".to_string(),
                    cmd: "df -h && echo --- && free -h".to_string(),
                    uses: 0,
                },
            ],
        },
        SnippetPackage {
            id: "pkg-docker-net".to_string(),
            name: "Docker & Network".to_string(),
            description: "Containers, sockets, and certificate inspection".to_string(),
            snippets: vec![
                CommandSnippet {
                    id: 201,
                    name: "Docker Container Logs".to_string(),
                    cmd: "docker logs --tail {{lines}} {{container}}".to_string(),
                    uses: 0,
                },
                CommandSnippet {
                    id: 202,
                    name: "Listening Sockets".to_string(),
                    cmd: "ss -tulpn".to_string(),
                    uses: 0,
                },
                CommandSnippet {
                    id: 203,
                    name: "Check TLS Expiry".to_string(),
                    cmd: "echo | openssl s_client -servername {{domain}} -connect {{domain}}:443 2>/dev/null | openssl x509 -noout -dates".to_string(),
                    uses: 0,
                },
            ],
        },
    ]
}

fn default_highlight_rules() -> Vec<HighlightRule> {
    vec![
        HighlightRule {
            id: "hl-error".to_string(),
            name: "Errors & Fatal".to_string(),
            pattern: r"(?i)\b(ERROR|FATAL|CRITICAL|PANIC|FAILED|EXCEPTION)\b".to_string(),
            color_hex: "#f87171".to_string(),
            enabled: true,
        },
        HighlightRule {
            id: "hl-warn".to_string(),
            name: "Warnings".to_string(),
            pattern: r"(?i)\b(WARN|WARNING|DEPRECATED|TIMEOUT|RETRY)\b".to_string(),
            color_hex: "#facc15".to_string(),
            enabled: true,
        },
        HighlightRule {
            id: "hl-ok".to_string(),
            name: "Success / OK".to_string(),
            pattern: r"(?i)\b(OK|SUCCESS|READY|CONNECTED|ACTIVE|RUNNING|PASS)\b".to_string(),
            color_hex: "#4ade80".to_string(),
            enabled: true,
        },
        HighlightRule {
            id: "hl-ip".to_string(),
            name: "IPv4 Addresses".to_string(),
            pattern: r"\b(?:\d{1,3}\.){3}\d{1,3}(?::\d{1,5})?\b".to_string(),
            color_hex: "#22d3ee".to_string(),
            enabled: true,
        },
        HighlightRule {
            id: "hl-url".to_string(),
            name: "URLs".to_string(),
            pattern: r"https?://[^\s\x22'<>]+".to_string(),
            color_hex: "#60a5fa".to_string(),
            enabled: true,
        },
    ]
}

fn next_snippet_id(list: &[CommandSnippet]) -> u64 {
    let now_ms = Utc::now().timestamp_millis().max(1) as u64;
    let max_existing = list.iter().map(|c| c.id).max().unwrap_or(0);
    now_ms.max(max_existing.saturating_add(1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::run_e2ee_sync;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("glyph_test_{}_{}", name, Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn ssh_key_keygen_and_import_roundtrip() {
        let dir = temp_dir("ssh_keys");
        let mut vault = VaultManager::open_for_test(dir.clone(), [7u8; 32]).unwrap();

        let summary = vault
            .generate_ssh_key("prod-ed25519", SshKeyAlgorithm::Ed25519, Some("pass123"))
            .unwrap();
        assert!(summary.public_key_openssh.starts_with("ssh-ed25519 "));
        assert!(summary.fingerprint_sha256.starts_with("SHA256:"));
        assert!(summary.has_passphrase);

        let pem = vault.get_decrypted_ssh_key(&summary.id).unwrap();
        assert!(pem.contains("BEGIN OPENSSH PRIVATE KEY"));

        let imported = vault
            .import_ssh_key("imported-copy", &pem, Some("pass123"))
            .unwrap();
        assert_eq!(imported.fingerprint_sha256, summary.fingerprint_sha256);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn server_export_import_roundtrip() {
        let dir = temp_dir("export_import");
        let mut vault = VaultManager::open_for_test(dir.clone(), [9u8; 32]).unwrap();
        let id = vault
            .add_server(ServerConfigInput {
                name: "Home".into(),
                host: "10.55.200.1".into(),
                username: "toha".into(),
                port: 22,
                password: Some("secret-pw".into()),
                ..Default::default()
            })
            .unwrap();

        let blob = vault
            .export_servers_encrypted("backup-pass", Some(&[id]))
            .unwrap();
        let decoded = vault.decode_import_servers(&blob, "backup-pass").unwrap();
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0].name, "Home");
        assert_eq!(decoded[0].password.as_deref(), Some("secret-pw"));

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn known_hosts_tofu_lifecycle() {
        let dir = temp_dir("known_hosts");
        let mut vault = VaultManager::open_for_test(dir.clone(), [3u8; 32]).unwrap();
        assert_eq!(
            vault.verify_host_key("10.0.0.2", 22, "SHA256:abc"),
            HostKeyStatus::Unknown
        );
        vault
            .trust_host_key("10.0.0.2", 22, "ssh-ed25519", "SHA256:abc")
            .unwrap();
        assert_eq!(
            vault.verify_host_key("10.0.0.2", 22, "SHA256:abc"),
            HostKeyStatus::Trusted
        );
        assert_eq!(
            vault.verify_host_key("10.0.0.2", 22, "SHA256:evil"),
            HostKeyStatus::Mismatch {
                expected: "SHA256:abc".into(),
                actual: "SHA256:evil".into(),
            }
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn group_inheritance_and_identity_rotation_propagate() {
        let dir = temp_dir("groups_identities");
        let mut vault = VaultManager::open_for_test(dir.clone(), [11u8; 32]).unwrap();

        let ident_id = vault
            .add_identity(IdentityInput {
                name: "Prod Ops".into(),
                username: "opsadmin".into(),
                auth_method: AuthMethod::Password,
                password: Some("initial-secret".into()),
                ..Default::default()
            })
            .unwrap();

        let root_gid = vault
            .add_group(HostGroup {
                id: String::new(),
                name: "Cloud".into(),
                parent_id: None,
                identity_id: Some(ident_id.clone()),
                proxy_jump_id: None,
                default_port: Some(2222),
                tags: vec!["cloud".into()],
            })
            .unwrap();

        let child_gid = vault
            .add_group(HostGroup {
                id: String::new(),
                name: "Prod".into(),
                parent_id: Some(root_gid),
                identity_id: None,
                proxy_jump_id: None,
                default_port: None,
                tags: vec![],
            })
            .unwrap();

        let srv_id = vault
            .add_server(ServerConfigInput {
                name: "API-01".into(),
                host: "10.0.10.1".into(),
                username: String::new(), // Inherited from Cloud group's Identity
                port: 0,                 // Inherited from Cloud group's default_port
                group_id: Some(child_gid),
                ..Default::default()
            })
            .unwrap();

        let cfg = vault.get_connection_config(&srv_id).unwrap();
        assert_eq!(cfg.username, "opsadmin");
        assert_eq!(cfg.port, 2222);
        assert_eq!(cfg.password.as_deref(), Some("initial-secret"));

        // Lists show what the server connects with, not the stored 0 and blank user.
        let summary = vault.get_server(&srv_id).unwrap();
        assert_eq!(summary.port, 0);
        assert_eq!(vault.effective_port(&summary), 2222);
        assert_eq!(vault.effective_username(&summary), "opsadmin");
        let shown = vault.list_servers_effective();
        let shown = shown.iter().find(|s| s.id == srv_id).unwrap();
        assert_eq!((shown.username.as_str(), shown.port), ("opsadmin", 2222));

        // Rotating the shared Identity must immediately propagate to linked servers
        vault
            .edit_identity(
                &ident_id,
                IdentityInput {
                    name: "Prod Ops".into(),
                    username: "opsadmin".into(),
                    auth_method: AuthMethod::Password,
                    password: Some("rotated-secret-2026".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        let cfg2 = vault.get_connection_config(&srv_id).unwrap();
        assert_eq!(cfg2.password.as_deref(), Some("rotated-secret-2026"));

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn snippet_template_variables_and_app_lock_work() {
        let vars = extract_template_vars("docker logs --tail {{lines}} {{container}} {{lines}}");
        assert_eq!(vars, vec!["lines", "container"]);

        let mut map = HashMap::new();
        map.insert("lines".into(), "200".into());
        map.insert("container".into(), "nginx".into());
        let rendered = render_template_cmd("docker logs --tail {{lines}} {{container}}", &map);
        assert_eq!(rendered, "docker logs --tail 200 nginx");

        let dir = temp_dir("app_lock");
        let mut vault = VaultManager::open_for_test(dir.clone(), [12u8; 32]).unwrap();
        assert!(!vault.app_lock_config().enabled);
        vault.set_app_lock_passcode("glyph-pass-42", 15).unwrap();
        assert!(vault.app_lock_config().enabled);
        assert!(vault.verify_app_lock_passcode("glyph-pass-42"));
        assert!(!vault.verify_app_lock_passcode("wrong-pass"));
        vault.disable_app_lock().unwrap();
        assert!(!vault.app_lock_config().enabled);

        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn e2ee_folder_sync_merges_two_vaults_losslessly() {
        let dir_a = temp_dir("sync_a");
        let dir_b = temp_dir("sync_b");
        let sync_dir = temp_dir("sync_folder");

        let mut vault_a = VaultManager::open_for_test(dir_a.clone(), [21u8; 32]).unwrap();
        vault_a
            .add_server(ServerConfigInput {
                name: "Alpha".into(),
                host: "10.0.0.10".into(),
                username: "ubuntu".into(),
                password: Some("alpha-pw".into()),
                ..Default::default()
            })
            .unwrap();
        vault_a
            .save_sync_config(
                SyncBackend::LocalFolder,
                sync_dir.display().to_string(),
                String::new(),
                String::new(),
                None,
            )
            .unwrap();

        let out_a = run_e2ee_sync(&mut vault_a, "shared-sync-secret", None)
            .await
            .unwrap();
        assert_eq!(out_a.stats.servers_added, 0);

        let mut vault_b = VaultManager::open_for_test(dir_b.clone(), [22u8; 32]).unwrap();
        vault_b
            .add_server(ServerConfigInput {
                name: "Beta".into(),
                host: "10.0.0.20".into(),
                username: "root".into(),
                password: Some("beta-pw".into()),
                ..Default::default()
            })
            .unwrap();
        vault_b
            .save_sync_config(
                SyncBackend::LocalFolder,
                sync_dir.display().to_string(),
                String::new(),
                String::new(),
                None,
            )
            .unwrap();

        let out_b = run_e2ee_sync(&mut vault_b, "shared-sync-secret", None)
            .await
            .unwrap();
        assert_eq!(out_b.stats.servers_added, 1);
        assert_eq!(vault_b.list_servers().len(), 2);

        let out_a2 = run_e2ee_sync(&mut vault_a, "shared-sync-secret", None)
            .await
            .unwrap();
        assert_eq!(out_a2.stats.servers_added, 1);
        assert_eq!(vault_a.list_servers().len(), 2);

        let _ = fs::remove_dir_all(dir_a);
        let _ = fs::remove_dir_all(dir_b);
        let _ = fs::remove_dir_all(sync_dir);
    }

    // ── Vault file safety ─────────────────────────────────────────────────────

    fn plain_server(name: &str, host: &str) -> ServerConfigInput {
        ServerConfigInput {
            name: name.into(),
            host: host.into(),
            username: "ops".into(),
            ..Default::default()
        }
    }

    fn dir_file_names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn open_error(dir: &Path, key: [u8; 32]) -> anyhow::Error {
        match VaultManager::open_for_test(dir.to_path_buf(), key) {
            Ok(_) => panic!("opening this vault must fail"),
            Err(e) => e,
        }
    }

    #[test]
    fn unreadable_vault_file_is_an_error_and_is_never_overwritten() {
        for garbage in [
            &br#"{"servers":[{"id":"a","name":"Prod","host":"10.0.0.1","usern"#[..],
            &b""[..],
            &b"   \n"[..],
            &b"[1,2,3]"[..],
            &[0xff, 0xfe, 0x00, 0x01][..],
        ] {
            let dir = temp_dir("corrupt");
            let vault_file = dir.join(VAULT_FILE_NAME);
            fs::write(&vault_file, garbage).unwrap();

            let err = open_error(&dir, [1u8; 32]);
            let Some(VaultOpenError::Corrupt {
                preserved_copy,
                backup_file,
                ..
            }) = err.downcast_ref::<VaultOpenError>()
            else {
                panic!("expected VaultOpenError::Corrupt, got: {err}");
            };
            assert!(backup_file.is_none());
            let copy = preserved_copy.as_ref().expect("a copy must be preserved");
            assert!(copy
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("glyph_vault_v3.json.corrupt-"));
            assert_eq!(fs::read(copy).unwrap(), garbage);
            assert!(err.to_string().contains("left in place"), "{err}");

            // The original is untouched, and a second launch does not pile up copies.
            assert_eq!(fs::read(&vault_file).unwrap(), garbage);
            let _ = open_error(&dir, [1u8; 32]);
            let copies = dir_file_names(&dir)
                .into_iter()
                .filter(|n| n.contains(".corrupt-"))
                .count();
            assert_eq!(copies, 1);
            let _ = fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn unknown_enum_value_fails_loudly_instead_of_emptying_the_vault() {
        let dir = temp_dir("unknown_variant");
        let vault_file = dir.join(VAULT_FILE_NAME);
        let content = r#"{"servers":[{"id":"a","name":"Prod","host":"10.0.0.1","username":"root","authMethod":"hardware_token"}]}"#;
        fs::write(&vault_file, content).unwrap();
        let err = open_error(&dir, [1u8; 32]);
        assert!(matches!(
            err.downcast_ref::<VaultOpenError>(),
            Some(VaultOpenError::Corrupt { .. })
        ));
        assert_eq!(fs::read_to_string(&vault_file).unwrap(), content);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn vault_from_a_newer_schema_is_refused_and_left_alone() {
        let dir = temp_dir("newer_schema");
        let vault_file = dir.join(VAULT_FILE_NAME);
        let content = format!(
            r#"{{"schema_version":{},"servers":[],"future_field":{{"x":1}}}}"#,
            VAULT_SCHEMA_VERSION + 1
        );
        fs::write(&vault_file, &content).unwrap();

        let err = open_error(&dir, [1u8; 32]);
        match err.downcast_ref::<VaultOpenError>() {
            Some(VaultOpenError::NewerSchema {
                found, supported, ..
            }) => {
                assert_eq!(*found, VAULT_SCHEMA_VERSION + 1);
                assert_eq!(*supported, VAULT_SCHEMA_VERSION);
            }
            other => panic!("expected NewerSchema, got {other:?}"),
        }
        assert!(err.to_string().contains("newer version of Glyph"));
        assert_eq!(fs::read_to_string(&vault_file).unwrap(), content);
        assert_eq!(
            dir_file_names(&dir),
            vec![VAULT_FILE_NAME, VAULT_LOCK_FILE_NAME]
        );

        // A running instance must not overwrite it either.
        let dir2 = temp_dir("newer_schema_running");
        let mut vault = VaultManager::open_for_test(dir2.clone(), [1u8; 32]).unwrap();
        vault.add_server(plain_server("One", "10.0.0.1")).unwrap();
        fs::write(dir2.join(VAULT_FILE_NAME), &content).unwrap();
        assert!(vault.add_server(plain_server("Two", "10.0.0.2")).is_err());
        assert_eq!(
            fs::read_to_string(dir2.join(VAULT_FILE_NAME)).unwrap(),
            content
        );
        let _ = fs::remove_dir_all(dir);
        let _ = fs::remove_dir_all(dir2);
    }

    #[test]
    fn vault_written_before_schema_versions_still_opens_and_gets_stamped() {
        let dir = temp_dir("legacy_vault");
        let vault_file = dir.join(VAULT_FILE_NAME);
        // The shape Glyph 3.0.3 wrote: no schema_version, key_check or sync bookkeeping.
        fs::write(
            &vault_file,
            r#"{
  "servers": [{"id":"s1","name":"Old","host":"10.1.1.1","username":"root","port":22,
               "os":null,"zerotier":"","privateKeyPath":"","authMethod":"password",
               "sshKeyId":null,"proxyJumpId":null,"tags":["legacy"]}],
  "secrets": {}, "commands": {}, "ssh_keys": [],
  "known_hosts": [{"hostPort":"10.1.1.1:22","algorithm":"ssh-ed25519",
                   "fingerprintSha256":"SHA256:abc","addedAt":"2026-01-01T00:00:00Z"}],
  "groups": [], "identities": [], "snippet_packages": [], "highlight_rules": [],
  "app_lock": {"enabled":false,"idleTimeoutMins":0},
  "sync_config": {"backend":"none","folderPath":"","webdavUrl":"","webdavUsername":"","lastSyncAt":null}
}"#,
        )
        .unwrap();

        let mut vault = VaultManager::open_for_test(dir.clone(), [2u8; 32]).unwrap();
        assert_eq!(vault.list_servers().len(), 1);
        assert_eq!(vault.list_servers()[0].tags, vec!["legacy"]);
        assert_eq!(
            vault.verify_host_key("10.1.1.1", 22, "SHA256:abc"),
            HostKeyStatus::Trusted
        );
        assert!(!vault.sync_config().allow_insecure_http);

        vault.add_server(plain_server("New", "10.1.1.2")).unwrap();
        let saved: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&vault_file).unwrap()).unwrap();
        assert_eq!(saved["schema_version"], VAULT_SCHEMA_VERSION);
        assert!(saved["key_check"].as_str().unwrap().starts_with("v3:"));
        assert_eq!(saved["servers"].as_array().unwrap().len(), 2);

        let reopened = VaultManager::open_for_test(dir.clone(), [2u8; 32]).unwrap();
        assert_eq!(reopened.list_servers().len(), 2);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn saves_are_atomic_and_keep_a_rolling_backup_that_can_be_restored() {
        let dir = temp_dir("backup");
        let vault_file = dir.join(VAULT_FILE_NAME);
        let backup_file = dir.join(VAULT_BACKUP_FILE_NAME);
        let mut vault = VaultManager::open_for_test(dir.clone(), [4u8; 32]).unwrap();

        vault.add_server(plain_server("One", "10.0.0.1")).unwrap();
        assert!(
            !backup_file.exists(),
            "nothing to back up before the first save"
        );
        let after_first = fs::read(&vault_file).unwrap();

        vault.add_server(plain_server("Two", "10.0.0.2")).unwrap();
        assert_eq!(fs::read(&backup_file).unwrap(), after_first);
        // No temporary files are left behind.
        assert_eq!(
            dir_file_names(&dir),
            vec![
                VAULT_FILE_NAME,
                VAULT_BACKUP_FILE_NAME,
                VAULT_LOCK_FILE_NAME
            ]
        );
        drop(vault);

        // Simulate a damaged file: opening reports the backup, restoring brings it back.
        fs::write(&vault_file, &after_first[..after_first.len() / 2]).unwrap();
        let err = open_error(&dir, [4u8; 32]);
        match err.downcast_ref::<VaultOpenError>() {
            Some(VaultOpenError::Corrupt { backup_file: b, .. }) => {
                assert_eq!(b.as_deref(), Some(backup_file.as_path()));
            }
            other => panic!("expected Corrupt, got {other:?}"),
        }
        assert!(err.to_string().contains("glyph_vault_v3.json.bak"));

        let kept = VaultManager::restore_backup(&dir).unwrap().unwrap();
        assert!(kept.exists());
        let restored = VaultManager::open_for_test(dir.clone(), [4u8; 32]).unwrap();
        let names: Vec<String> = restored
            .list_servers()
            .into_iter()
            .map(|s| s.name)
            .collect();
        assert_eq!(names, vec!["One"]);

        // A damaged backup is never restored over the vault.
        fs::write(&backup_file, b"{ nope").unwrap();
        assert!(VaultManager::restore_backup(&dir).is_err());
        assert_eq!(fs::read(&vault_file).unwrap(), after_first);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn opening_with_the_wrong_key_is_detected() {
        let dir = temp_dir("wrong_key");
        let mut vault = VaultManager::open_for_test(dir.clone(), [5u8; 32]).unwrap();
        vault.add_server(plain_server("One", "10.0.0.1")).unwrap();
        drop(vault);

        let before = fs::read(dir.join(VAULT_FILE_NAME)).unwrap();
        let err = open_error(&dir, [6u8; 32]);
        assert!(err.to_string().contains("different key"), "{err}");
        assert_eq!(fs::read(dir.join(VAULT_FILE_NAME)).unwrap(), before);
        assert!(VaultManager::open_for_test(dir.clone(), [5u8; 32]).is_ok());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn explicit_key_reset_keeps_hosts_and_is_recognised_on_the_next_start() {
        let dir = temp_dir("key_reset_vault");
        let mut vault = VaultManager::open_for_test(dir.clone(), [20u8; 32]).unwrap();
        let id = vault
            .add_server(ServerConfigInput {
                password: Some("old-pw".into()),
                ..plain_server("Kept", "10.0.0.1")
            })
            .unwrap();
        drop(vault);

        // The old key is gone and the user chose to continue with a new one.
        let reset = VaultManager::open_with(dir.clone(), true, |samples, may_create| {
            assert!(!samples.is_empty());
            if !may_create {
                return Err(anyhow!("no key decrypts this vault"));
            }
            Ok(VaultCrypto::newly_created_for_test([21u8; 32]))
        })
        .unwrap();
        assert_eq!(server_names(&reset), vec!["Kept"]);
        let err = reset.get_connection_config(&id).unwrap_err().to_string();
        assert!(err.contains("different vault key"), "{err}");
        drop(reset);

        // The key check decides: the old key, should it come back (say in the OS
        // keychain), still decrypts the old password but is no longer chosen.
        let err = open_error(&dir, [20u8; 32]);
        assert!(err.to_string().contains("different key"), "{err}");

        // The next start recognises the new key and can store credentials again.
        let mut vault = VaultManager::open_for_test(dir.clone(), [21u8; 32]).unwrap();
        vault
            .edit_server(
                &id,
                ServerConfigInput {
                    password: Some("new-pw".into()),
                    ..plain_server("Kept", "10.0.0.1")
                },
            )
            .unwrap();
        assert_eq!(
            vault
                .get_connection_config(&id)
                .unwrap()
                .password
                .as_deref(),
            Some("new-pw")
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn vault_split_across_two_keys_by_an_earlier_version_opens_with_the_current_key() {
        let dir = temp_dir("split_keys");
        // An earlier version without a key check made a new key when the keychain
        // entry was lost: older records use the lost key, newer ones the current key.
        let lost = VaultCrypto::from_raw_key([23u8; 32], true);
        let current = VaultCrypto::from_raw_key([24u8; 32], true);
        let old_ct = lost.encrypt_str("old-pw").unwrap();
        let new_ct = current.encrypt_str("new-pw").unwrap();
        let mut servers: Vec<serde_json::Value> = (0..20)
            .map(|i| {
                serde_json::json!({"id": format!("old{i}"), "name": format!("Old {i}"),
                    "host": "10.0.0.1", "username": "u", "password": old_ct})
            })
            .collect();
        servers.push(
            serde_json::json!({"id": "new", "name": "New", "host": "10.0.0.2",
            "username": "u", "password": new_ct}),
        );
        fs::write(
            dir.join(VAULT_FILE_NAME),
            serde_json::json!({ "servers": servers }).to_string(),
        )
        .unwrap();

        let vault = VaultManager::open_for_test(dir.clone(), [24u8; 32]).unwrap();
        assert_eq!(
            vault
                .get_connection_config("new")
                .unwrap()
                .password
                .as_deref(),
            Some("new-pw")
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn existing_key_is_looked_up_without_holding_the_vault_lock() {
        let dir = temp_dir("unlocked_lookup");
        let mut vault = VaultManager::open_for_test(dir.clone(), [22u8; 32]).unwrap();
        vault
            .add_server(ServerConfigInput {
                password: Some("pw".into()),
                ..plain_server("One", "10.0.0.1")
            })
            .unwrap();
        drop(vault);

        let lock_file = dir.join(VAULT_LOCK_FILE_NAME);
        let calls = std::cell::Cell::new(0);
        let vault = VaultManager::open_with(dir.clone(), false, |samples, may_create| {
            calls.set(calls.get() + 1);
            assert!(!may_create);
            // The OS keychain may prompt here; other processes must be able to write.
            let probe = fs::OpenOptions::new().write(true).open(&lock_file).unwrap();
            assert!(
                probe.try_lock().is_ok(),
                "vault lock held during key lookup"
            );
            let crypto = VaultCrypto::from_raw_key([22u8; 32], true);
            assert!(crypto.decrypts_any(samples));
            Ok(crypto)
        })
        .unwrap();
        assert_eq!(calls.get(), 1);
        assert_eq!(server_names(&vault), vec!["One"]);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn two_processes_on_one_vault_do_not_lose_each_others_updates() {
        let dir = temp_dir("two_managers");
        // Stand-ins for the desktop app and a CLI command started while it runs.
        let mut desktop = VaultManager::open_for_test(dir.clone(), [8u8; 32]).unwrap();
        let mut cli = VaultManager::open_for_test(dir.clone(), [8u8; 32]).unwrap();

        let from_desktop = desktop
            .add_server(plain_server("Desktop", "10.0.0.1"))
            .unwrap();
        let from_cli = cli.add_server(plain_server("Cli", "10.0.0.2")).unwrap();

        // The desktop saves on every connect; that save used to write its stale copy.
        desktop
            .trust_host_key("10.0.0.1", 22, "ssh-ed25519", "SHA256:abc")
            .unwrap();
        desktop
            .update_server_os(&from_desktop, Some("ubuntu".into()))
            .unwrap();
        assert!(desktop.get_server(&from_cli).is_some());

        cli.delete_server(&from_desktop).unwrap();
        // The next desktop write is applied on top of the CLI's deletion.
        desktop
            .add_group(HostGroup {
                id: String::new(),
                name: "Edge".into(),
                parent_id: None,
                identity_id: None,
                proxy_jump_id: None,
                default_port: None,
                tags: vec![],
            })
            .unwrap();

        let fresh = VaultManager::open_for_test(dir.clone(), [8u8; 32]).unwrap();
        let names: Vec<String> = fresh.list_servers().into_iter().map(|s| s.name).collect();
        assert_eq!(names, vec!["Cli"]);
        assert_eq!(fresh.list_groups().len(), 1);
        assert_eq!(fresh.list_known_hosts().len(), 1);

        // `refresh` lets a long-running instance show another process's changes.
        assert!(cli.refresh().unwrap());
        assert_eq!(cli.list_groups().len(), 1);
        assert!(!cli.refresh().unwrap());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn concurrent_writers_are_serialised_by_the_vault_lock() {
        let dir = temp_dir("concurrent");
        // Create the file (and its key check) before the writers race.
        VaultManager::open_for_test(dir.clone(), [10u8; 32])
            .unwrap()
            .add_server(plain_server("seed", "10.9.0.0"))
            .unwrap();

        let workers: Vec<_> = (0..3)
            .map(|w| {
                let dir = dir.clone();
                std::thread::spawn(move || {
                    let mut vault = VaultManager::open_for_test(dir, [10u8; 32]).unwrap();
                    for i in 0..8 {
                        vault
                            .add_server(plain_server(
                                &format!("w{w}-{i}"),
                                &format!("10.{w}.0.{i}"),
                            ))
                            .unwrap();
                    }
                })
            })
            .collect();
        for worker in workers {
            worker.join().unwrap();
        }

        let vault = VaultManager::open_for_test(dir.clone(), [10u8; 32]).unwrap();
        assert_eq!(vault.list_servers().len(), 1 + 3 * 8);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn deleting_a_server_clears_jump_host_references_to_it() {
        let dir = temp_dir("jump_refs");
        let mut vault = VaultManager::open_for_test(dir.clone(), [13u8; 32]).unwrap();
        let bastion = vault
            .add_server(plain_server("Bastion", "10.0.0.1"))
            .unwrap();
        let inner = vault
            .add_server(ServerConfigInput {
                proxy_jump_id: Some(bastion.clone()),
                ..plain_server("Inner", "10.0.0.2")
            })
            .unwrap();
        let group = vault
            .add_group(HostGroup {
                id: String::new(),
                name: "Behind bastion".into(),
                parent_id: None,
                identity_id: None,
                proxy_jump_id: Some(bastion.clone()),
                default_port: None,
                tags: vec![],
            })
            .unwrap();
        assert!(vault
            .get_connection_config(&inner)
            .unwrap()
            .proxy_jump
            .is_some());

        vault.delete_server(&bastion).unwrap();
        assert_eq!(vault.get_server(&inner).unwrap().proxy_jump_id, None);
        assert_eq!(
            vault
                .list_groups()
                .iter()
                .find(|g| g.id == group)
                .unwrap()
                .proxy_jump_id,
            None
        );
        // Connects directly now instead of failing with "Server not found in Vault".
        assert!(vault
            .get_connection_config(&inner)
            .unwrap()
            .proxy_jump
            .is_none());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn dangling_key_and_jump_references_give_actionable_errors() {
        let dir = temp_dir("dangling");
        let mut vault = VaultManager::open_for_test(dir.clone(), [14u8; 32]).unwrap();
        // What 3.0.4 and earlier stored when a `.glyph` file came from another machine.
        // Importing removes such links now, but vaults that already have them stay as is.
        vault
            .add_server(ServerConfigInput {
                auth_method: AuthMethod::VaultKey,
                ssh_key_id: Some("key-from-old-machine".into()),
                ..plain_server("KeyHost", "10.0.0.5")
            })
            .unwrap();
        vault
            .add_server(ServerConfigInput {
                proxy_jump_id: Some("server-from-old-machine".into()),
                ..plain_server("JumpHost", "10.0.0.6")
            })
            .unwrap();
        let servers = vault.list_servers();
        let id_of = |name: &str| servers.iter().find(|s| s.name == name).unwrap().id.clone();

        let key_err = vault
            .get_connection_config(&id_of("KeyHost"))
            .unwrap_err()
            .to_string();
        assert!(
            key_err.contains("KeyHost") && key_err.contains("SSH key"),
            "{key_err}"
        );
        let jump_err = vault
            .get_connection_config(&id_of("JumpHost"))
            .unwrap_err()
            .to_string();
        assert!(
            jump_err.contains("JumpHost") && jump_err.contains("jump host"),
            "{jump_err}"
        );
        let _ = fs::remove_dir_all(dir);
    }

    // ── App lock ──────────────────────────────────────────────────────────────

    #[test]
    fn app_lock_enforces_minimum_length_but_keeps_existing_short_passcodes_working() {
        let dir = temp_dir("app_lock_len");
        let mut vault = VaultManager::open_for_test(dir.clone(), [16u8; 32]).unwrap();
        let err = vault
            .set_app_lock_passcode("1234567", 5)
            .unwrap_err()
            .to_string();
        assert!(err.contains("at least 8 characters"), "{err}");
        assert!(!vault.app_lock_config().enabled);
        vault.set_app_lock_passcode("12345678", 5).unwrap();
        assert!(vault.app_lock_config().enabled);
        drop(vault);
        let _ = fs::remove_dir_all(dir);

        // A 4-character passcode set by an earlier version must still unlock.
        let dir = temp_dir("app_lock_legacy");
        let hash = Argon2::default()
            .hash_password(b"1234")
            .unwrap()
            .to_string();
        fs::write(
            dir.join(VAULT_FILE_NAME),
            serde_json::json!({
                "app_lock": {"enabled": true, "passwordHash": hash, "idleTimeoutMins": 10}
            })
            .to_string(),
        )
        .unwrap();
        let mut vault = VaultManager::open_for_test(dir.clone(), [16u8; 32]).unwrap();
        assert_eq!(vault.app_lock_config().idle_timeout_mins, 10);
        assert!(vault.verify_app_lock_passcode("1234"));
        assert_eq!(
            vault.try_unlock_app_lock("1234").unwrap(),
            AppLockAttempt::Unlocked
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn app_lock_throttles_repeated_wrong_passcodes_across_restarts() {
        assert_eq!(app_lock_delay_secs(4), 0);
        assert_eq!(app_lock_delay_secs(5), 30);
        assert_eq!(app_lock_delay_secs(6), 60);
        assert_eq!(app_lock_delay_secs(9), 480);
        assert_eq!(app_lock_delay_secs(10), 900);
        assert_eq!(app_lock_delay_secs(u32::MAX), 900);

        let dir = temp_dir("app_lock_throttle");
        let mut vault = VaultManager::open_for_test(dir.clone(), [17u8; 32]).unwrap();
        vault.set_app_lock_passcode("correct-horse", 0).unwrap();

        let t0 = 1_800_000_000_000i64;
        for _ in 0..4 {
            assert_eq!(
                vault.try_unlock_app_lock_at("nope", t0).unwrap(),
                AppLockAttempt::Wrong {
                    retry_after_secs: 0
                }
            );
        }
        assert_eq!(
            vault.try_unlock_app_lock_at("nope", t0).unwrap(),
            AppLockAttempt::Wrong {
                retry_after_secs: 30
            }
        );
        // During the delay even the right passcode is not checked.
        assert_eq!(
            vault
                .try_unlock_app_lock_at("correct-horse", t0 + 1_000)
                .unwrap(),
            AppLockAttempt::Throttled {
                retry_after_secs: 29
            }
        );
        drop(vault);

        // Restarting the app does not reset the counter.
        let mut vault = VaultManager::open_for_test(dir.clone(), [17u8; 32]).unwrap();
        assert_eq!(vault.app_lock_config().failed_attempts, 5);
        assert_eq!(vault.app_lock_retry_after_at(t0 + 10_000), 20);
        assert_eq!(
            vault.try_unlock_app_lock_at("nope", t0 + 31_000).unwrap(),
            AppLockAttempt::Wrong {
                retry_after_secs: 60
            }
        );
        // A clock moved far back cannot stretch the wait past the maximum.
        assert_eq!(vault.app_lock_retry_after_at(0), APP_LOCK_MAX_DELAY_SECS);
        drop(vault);

        // Not just the displayed value: after the clock was moved back far, the
        // right passcode is accepted once the longest delay has passed.
        let mut vault = VaultManager::open_for_test(dir.clone(), [17u8; 32]).unwrap();
        let max_ms = APP_LOCK_MAX_DELAY_SECS as i64 * 1000;
        let rolled_back = t0 + 31_000 + 60_000 - 10 * max_ms;
        assert_eq!(
            vault
                .try_unlock_app_lock_at("correct-horse", rolled_back)
                .unwrap(),
            AppLockAttempt::Throttled {
                retry_after_secs: APP_LOCK_MAX_DELAY_SECS
            }
        );
        drop(vault);
        // The shortened wait is stored, so a restart does not bring the long one back.
        let mut vault = VaultManager::open_for_test(dir.clone(), [17u8; 32]).unwrap();
        assert_eq!(
            vault
                .try_unlock_app_lock_at("correct-horse", rolled_back + max_ms)
                .unwrap(),
            AppLockAttempt::Unlocked
        );

        assert_eq!(
            vault
                .try_unlock_app_lock_at("correct-horse", t0 + 200_000)
                .unwrap(),
            AppLockAttempt::Unlocked
        );
        assert_eq!(vault.app_lock_config().failed_attempts, 0);
        assert_eq!(vault.app_lock_retry_after_at(t0 + 200_000), 0);
        let _ = fs::remove_dir_all(dir);
    }

    // ── .glyph import/export compatibility ────────────────────────────────────

    #[test]
    fn glyph_server_export_payload_shape_is_unchanged() {
        let dir = temp_dir("export_shape");
        let mut vault = VaultManager::open_for_test(dir.clone(), [18u8; 32]).unwrap();
        vault
            .add_server(ServerConfigInput {
                password: Some("pw".into()),
                ..plain_server("Home", "10.55.200.1")
            })
            .unwrap();
        let blob = vault.export_servers_encrypted("backup-pass", None).unwrap();
        // Headerless base64, exactly as Glyph Mobile and Glyph v2 read it.
        assert!(!blob.contains(':'));
        let json: serde_json::Value =
            serde_json::from_str(&decrypt_glyph_export(&blob, "backup-pass").unwrap()).unwrap();
        let entry = json.as_array().unwrap()[0].as_object().unwrap();
        let mut keys: Vec<&str> = entry.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec![
                "authMethod",
                "autoLog",
                "envVars",
                "forwardAgent",
                "groupId",
                "host",
                "id",
                "identityId",
                "keepaliveSecs",
                "name",
                "os",
                "password",
                "port",
                "portKnock",
                "privateKeyPath",
                "proxyJumpId",
                "savedTunnels",
                "sshKeyId",
                "startupCommand",
                "tags",
                "username",
                "zerotier",
            ]
        );
        assert_eq!(entry["password"], "pw");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn glyph_export_never_writes_tunnel_bind_address() {
        let dir = temp_dir("export_bind_address");
        let mut vault = VaultManager::open_for_test(dir.clone(), [18u8; 32]).unwrap();
        let id = vault
            .add_server(plain_server("Fwd", "10.55.200.2"))
            .unwrap();
        vault
            .add_saved_tunnel(
                &id,
                SavedTunnelRule {
                    id: "r1".into(),
                    name: "public -R".into(),
                    direction: crate::models::TunnelDirection::Remote,
                    local_port: 8080,
                    remote_host: "127.0.0.1".into(),
                    remote_port: 9000,
                    protocol: "tcp".into(),
                    auto_start: false,
                    bind_address: "0.0.0.0".into(),
                },
            )
            .unwrap();
        let blob = vault.export_servers_encrypted("backup-pass", None).unwrap();
        let plain = decrypt_glyph_export(&blob, "backup-pass").unwrap();
        assert!(!plain.contains("bindAddress"), "{plain}");
        let json: serde_json::Value = serde_json::from_str(&plain).unwrap();
        let rule = json[0]["savedTunnels"][0].as_object().unwrap();
        let mut keys: Vec<&str> = rule.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec![
                "autoStart",
                "direction",
                "id",
                "localPort",
                "name",
                "protocol",
                "remoteHost",
                "remotePort",
            ]
        );
        // The vault itself keeps the address.
        let stored = vault.state.servers.iter().find(|s| s.id == id).unwrap();
        assert_eq!(stored.saved_tunnels[0].bind_address, "0.0.0.0");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn import_accepts_mobile_backup_with_both_private_key_fields() {
        use crate::crypto::{GLYPH_KAT_FILE, GLYPH_KAT_PASSPHRASE};
        let dir = temp_dir("import_mobile");
        let mut vault = VaultManager::open_for_test(dir.clone(), [19u8; 32]).unwrap();

        // Fixed mobile-shaped file: `privateKeyPath` from the desktop plus an empty
        // `privateKey` added by the mobile editor. This used to reject the whole file.
        let decoded = vault
            .decode_import_servers(GLYPH_KAT_FILE, GLYPH_KAT_PASSPHRASE)
            .unwrap();
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0].name, "Edge");
        assert_eq!(decoded[0].port, 2222);
        assert_eq!(decoded[0].private_key_path, "/home/ops/.ssh/id_ed25519");
        assert_eq!(decoded[0].password.as_deref(), Some("pw-123"));
        assert_eq!(vault.import_servers(decoded).unwrap().added, 1);

        // A value typed into the mobile editor is the newer one and wins.
        let edited = encrypt_glyph_export(
            r#"[{"id":"1","name":"A","host":"h","username":"u","privateKeyPath":"/old","privateKey":"/new"},
                {"id":"2","name":"B","host":"h2","username":"u","privateKey":"/only-mobile"},
                {"id":"3","name":"C","host":"h3","username":"u","privateKeyPath":"/only-desktop"}]"#,
            "pw",
        )
        .unwrap();
        let decoded = vault.decode_import_servers(&edited, "pw").unwrap();
        let paths: Vec<&str> = decoded
            .iter()
            .map(|s| s.private_key_path.as_str())
            .collect();
        assert_eq!(paths, vec!["/new", "/only-mobile", "/only-desktop"]);

        // Other repeated keys are still rejected, as before, even next to the
        // tolerated pair, and so is the pair `private_key_path` + `privateKey`.
        for json in [
            r#"[{"id":"1","name":"A","host":"h","host":"x","username":"u"}]"#,
            r#"[{"id":"1","name":"A","host":"h","host":"x","username":"u","privateKeyPath":"/a","privateKey":"/b"}]"#,
            r#"[{"id":"1","name":"A","host":"h","username":"u","private_key_path":"/a","privateKey":"/b"}]"#,
        ] {
            let blob = encrypt_glyph_export(json, "pw").unwrap();
            let err = vault
                .decode_import_servers(&blob, "pw")
                .unwrap_err()
                .to_string();
            assert_eq!(
                err, "Invalid servers list format inside backup file",
                "{json}"
            );
        }

        // Anything that is not a list of servers is still rejected with the same message.
        let not_servers = encrypt_glyph_export(r#"{"version":3}"#, "pw").unwrap();
        let err = vault
            .decode_import_servers(&not_servers, "pw")
            .unwrap_err()
            .to_string();
        assert_eq!(err, "Invalid servers list format inside backup file");
        let _ = fs::remove_dir_all(dir);
    }

    // ── Sync: edits, deletions, old snapshots ─────────────────────────────────

    const SYNC_PASS: &str = "shared-sync-secret";

    fn sync_vault(name: &str, key: u8, sync_dir: &Path) -> (VaultManager, PathBuf) {
        let dir = temp_dir(name);
        let mut vault = VaultManager::open_for_test(dir.clone(), [key; 32]).unwrap();
        vault
            .save_sync_config(
                SyncBackend::LocalFolder,
                sync_dir.display().to_string(),
                String::new(),
                String::new(),
                None,
            )
            .unwrap();
        (vault, dir)
    }

    async fn sync(vault: &mut VaultManager) -> SyncMergeStats {
        run_e2ee_sync(vault, SYNC_PASS, None).await.unwrap().stats
    }

    fn server_names(vault: &VaultManager) -> Vec<String> {
        let mut names: Vec<String> = vault.list_servers().into_iter().map(|s| s.name).collect();
        names.sort();
        names
    }

    fn pause() {
        // Last-writer-wins compares wall-clock milliseconds; keep test edits apart.
        std::thread::sleep(Duration::from_millis(5));
    }

    #[tokio::test]
    async fn sync_propagates_edits_in_both_directions() {
        let sync_dir = temp_dir("sync_edit_folder");
        let (mut a, dir_a) = sync_vault("sync_edit_a", 31, &sync_dir);
        let (mut b, dir_b) = sync_vault("sync_edit_b", 32, &sync_dir);

        let id = a
            .add_server(ServerConfigInput {
                password: Some("first-pw".into()),
                ..plain_server("Web", "10.0.0.10")
            })
            .unwrap();
        sync(&mut a).await;
        assert_eq!(sync(&mut b).await.servers_added, 1);
        assert_eq!(
            b.get_connection_config(&id).unwrap().password.as_deref(),
            Some("first-pw")
        );

        // Rotate the password and rename on A; B must receive both.
        pause();
        a.edit_server(
            &id,
            ServerConfigInput {
                password: Some("rotated-pw".into()),
                ..plain_server("Web (renamed)", "10.0.0.10")
            },
        )
        .unwrap();
        sync(&mut a).await;
        let stats = sync(&mut b).await;
        assert_eq!(stats.servers_added, 0);
        assert_eq!(stats.records_updated, 1);
        assert_eq!(server_names(&b), vec!["Web (renamed)"]);
        assert_eq!(
            b.get_connection_config(&id).unwrap().password.as_deref(),
            Some("rotated-pw")
        );

        // And back: an edit on B reaches A.
        pause();
        b.edit_server(&id, plain_server("Web (from B)", "10.0.0.11"))
            .unwrap();
        sync(&mut b).await;
        assert_eq!(sync(&mut a).await.records_updated, 1);
        assert_eq!(server_names(&a), vec!["Web (from B)"]);
        assert_eq!(a.get_server(&id).unwrap().host, "10.0.0.11");
        // The password was not re-entered on B, so it is still the rotated one.
        assert_eq!(
            a.get_connection_config(&id).unwrap().password.as_deref(),
            Some("rotated-pw")
        );

        // Once both sides agree, syncing again changes nothing.
        let quiet = sync(&mut b).await;
        assert_eq!(
            (
                quiet.records_updated,
                quiet.records_deleted,
                quiet.servers_added
            ),
            (0, 0, 0)
        );

        for d in [dir_a, dir_b, sync_dir] {
            let _ = fs::remove_dir_all(d);
        }
    }

    #[tokio::test]
    async fn sync_propagates_deletions_and_does_not_resurrect_them() {
        let sync_dir = temp_dir("sync_del_folder");
        let (mut a, dir_a) = sync_vault("sync_del_a", 33, &sync_dir);
        let (mut b, dir_b) = sync_vault("sync_del_b", 34, &sync_dir);

        let keep = a.add_server(plain_server("Keep", "10.0.0.1")).unwrap();
        let gone = a.add_server(plain_server("Gone", "10.0.0.2")).unwrap();
        let key = a
            .generate_ssh_key("leaked", SshKeyAlgorithm::Ed25519, None)
            .unwrap();
        a.add_secret(&gone, "TOKEN", "t0p").unwrap();
        sync(&mut a).await;
        let first = sync(&mut b).await;
        assert_eq!(
            (first.servers_added, first.keys_added, first.secrets_added),
            (2, 1, 1)
        );

        pause();
        a.delete_server(&gone).unwrap();
        a.delete_ssh_key(&key.id).unwrap();
        // The same device syncing again used to re-import what it had just deleted.
        let again = sync(&mut a).await;
        assert_eq!((again.servers_added, again.keys_added), (0, 0));
        assert_eq!(server_names(&a), vec!["Keep"]);
        assert!(a.list_ssh_keys().is_empty());

        let stats = sync(&mut b).await;
        assert!(stats.records_deleted >= 2, "{stats:?}");
        assert_eq!(server_names(&b), vec!["Keep"]);
        assert!(b.list_ssh_keys().is_empty());
        assert!(b.list_secrets(&gone).is_empty());

        // B uploading afterwards must not bring them back on A.
        sync(&mut a).await;
        assert_eq!(server_names(&a), vec!["Keep"]);
        assert!(a.get_server(&keep).is_some());

        for d in [dir_a, dir_b, sync_dir] {
            let _ = fs::remove_dir_all(d);
        }
    }

    #[tokio::test]
    async fn sync_keeps_a_record_edited_after_it_was_deleted_elsewhere() {
        let sync_dir = temp_dir("sync_conflict_folder");
        let (mut a, dir_a) = sync_vault("sync_conflict_a", 35, &sync_dir);
        let (mut b, dir_b) = sync_vault("sync_conflict_b", 36, &sync_dir);

        let id = a.add_server(plain_server("Shared", "10.0.0.1")).unwrap();
        sync(&mut a).await;
        sync(&mut b).await;

        pause();
        a.delete_server(&id).unwrap();
        sync(&mut a).await;
        pause();
        // B has not synced yet and edits the server after A deleted it.
        b.edit_server(&id, plain_server("Shared (still needed)", "10.0.0.1"))
            .unwrap();
        let stats = sync(&mut b).await;
        assert_eq!(stats.records_deleted, 0);
        assert_eq!(server_names(&b), vec!["Shared (still needed)"]);

        // The later edit wins everywhere.
        assert_eq!(sync(&mut a).await.servers_added, 1);
        assert_eq!(server_names(&a), vec!["Shared (still needed)"]);

        for d in [dir_a, dir_b, sync_dir] {
            let _ = fs::remove_dir_all(d);
        }
    }

    #[tokio::test]
    async fn sync_carries_secrets_and_their_edits() {
        let sync_dir = temp_dir("sync_secret_folder");
        let (mut a, dir_a) = sync_vault("sync_secret_a", 37, &sync_dir);
        let (mut b, dir_b) = sync_vault("sync_secret_b", 38, &sync_dir);

        let srv = a.add_server(plain_server("Api", "10.0.0.1")).unwrap();
        let secret = a.add_secret(&srv, "API_TOKEN", "value-1").unwrap();
        sync(&mut a).await;
        assert_eq!(sync(&mut b).await.secrets_added, 1);
        assert_eq!(b.list_secrets(&srv).len(), 1);
        assert_eq!(
            b.get_secret_value(&secret).unwrap().as_deref(),
            Some("value-1")
        );

        pause();
        b.delete_secret(&secret).unwrap();
        sync(&mut b).await;
        assert_eq!(sync(&mut a).await.records_deleted, 1);
        assert!(a.list_secrets(&srv).is_empty());

        for d in [dir_a, dir_b, sync_dir] {
            let _ = fs::remove_dir_all(d);
        }
    }

    #[test]
    fn snapshot_from_before_timestamps_merges_without_overwriting_or_resurrecting() {
        let dir = temp_dir("sync_legacy");
        let mut vault = VaultManager::open_for_test(dir.clone(), [39u8; 32]).unwrap();
        let local = vault
            .add_server(plain_server("Local name", "10.0.0.1"))
            .unwrap();
        let deleted = vault
            .add_server(plain_server("Deleted here", "10.0.0.2"))
            .unwrap();
        vault.delete_server(&deleted).unwrap();

        // What Glyph 3.0.3 uploaded: headerless container, no `modified`/`tombstones`.
        let legacy_json = serde_json::json!({
            "version": 3,
            "exportedAt": "2026-01-01T00:00:00Z",
            "servers": [
                {"id": local, "name": "Remote name", "host": "10.0.0.1", "username": "ops", "port": 22},
                {"id": deleted, "name": "Deleted here", "host": "10.0.0.2", "username": "ops", "port": 22},
                {"id": "remote-only", "name": "Remote only", "host": "10.0.0.3",
                 "username": "ops", "port": 22, "password": "legacy-pw"}
            ],
            "groups": [], "identities": [], "sshKeys": [],
            "snippetPackages": [], "highlightRules": []
        });
        let legacy_blob = encrypt_glyph_export(&legacy_json.to_string(), SYNC_PASS).unwrap();

        let stats = vault.merge_sync_snapshot(&legacy_blob, SYNC_PASS).unwrap();
        assert_eq!(stats.servers_added, 1);
        assert_eq!((stats.records_updated, stats.records_deleted), (0, 0));
        assert_eq!(server_names(&vault), vec!["Local name", "Remote only"]);
        assert_eq!(
            vault
                .get_connection_config("remote-only")
                .unwrap()
                .password
                .as_deref(),
            Some("legacy-pw")
        );

        // Merging the same old snapshot again is a no-op.
        let again = vault.merge_sync_snapshot(&legacy_blob, SYNC_PASS).unwrap();
        assert_eq!((again.servers_added, again.records_updated), (0, 0));

        // What this version uploads is the versioned container, with bookkeeping.
        let blob = vault.export_full_sync_snapshot(SYNC_PASS).unwrap();
        assert!(blob.starts_with("GLYPHSYNC2:"));
        assert!(decrypt_glyph_export(&blob, SYNC_PASS).is_err());
        let snap: serde_json::Value =
            serde_json::from_str(&decrypt_sync_snapshot(&blob, SYNC_PASS).unwrap()).unwrap();
        assert_eq!(snap["version"], SYNC_SNAPSHOT_VERSION);
        assert!(
            snap["modified"][format!("server:{local}")]
                .as_i64()
                .unwrap()
                > 0
        );
        assert!(
            snap["tombstones"][format!("server:{deleted}")]
                .as_i64()
                .unwrap()
                > 0
        );
        assert!(vault
            .merge_sync_snapshot(&blob, "wrong-passphrase")
            .is_err());
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn first_sync_to_an_empty_location_requires_a_real_passphrase() {
        let sync_dir = temp_dir("sync_pass_folder");
        let (mut a, dir_a) = sync_vault("sync_pass_a", 40, &sync_dir);
        a.add_server(plain_server("One", "10.0.0.1")).unwrap();
        let err = run_e2ee_sync(&mut a, "short", None)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("at least 8 characters"), "{err}");
        assert!(!sync_dir.join("glyph_sync_v3.glyph").exists());
        for d in [dir_a, sync_dir] {
            let _ = fs::remove_dir_all(d);
        }
    }

    #[test]
    fn connection_config_debug_output_hides_secrets() {
        let cfg = ConnectionConfig {
            host: "10.0.0.1".into(),
            password: Some("hunter2".into()),
            private_key_pem: Some("-----BEGIN OPENSSH PRIVATE KEY-----".into()),
            passphrase: Some("key-pass".into()),
            env_vars: vec![("API_TOKEN".into(), "tok-123".into())],
            ..Default::default()
        };
        let shown = format!("{cfg:?}");
        for secret in ["hunter2", "BEGIN OPENSSH", "key-pass", "tok-123"] {
            assert!(!shown.contains(secret), "{shown}");
        }
        assert!(shown.contains("10.0.0.1") && shown.contains("API_TOKEN"));
    }

    #[test]
    fn commands_and_secrets_roundtrip() {
        let dir = temp_dir("commands_secrets");
        let mut vault = VaultManager::open_for_test(dir.clone(), [15u8; 32]).unwrap();
        let srv_id = vault
            .add_server(ServerConfigInput {
                name: "OracleProd".into(),
                host: "10.20.30.40".into(),
                username: "opc".into(),
                password: Some("pw".into()),
                ..Default::default()
            })
            .unwrap();

        // Commands: server starts with default seeded commands; adding two yields base + 2
        let base = vault.list_commands(&srv_id).len();
        let c1 = vault.add_command(&srv_id, "Check Disk", "df -h").unwrap();
        let c2 = vault
            .add_command(&srv_id, "Restart Nginx", "sudo systemctl reload nginx")
            .unwrap();
        assert_ne!(c1, c2);
        vault.increment_command_use(&srv_id, c2).unwrap();
        vault.increment_command_use(&srv_id, c2).unwrap();
        let cmds = vault.list_commands(&srv_id);
        assert_eq!(cmds.len(), base + 2);
        assert_eq!(cmds[0].id, c2);
        assert_eq!(cmds[0].uses, 2);
        vault.remove_command(&srv_id, c1).unwrap();
        assert_eq!(vault.list_commands(&srv_id).len(), base + 1);

        // Secrets: add encrypted, list, decrypt, export/import .glyph bundle, delete
        let sec_id = vault
            .add_secret(&srv_id, "API_TOKEN", "super-secret-value-999")
            .unwrap();
        let listed = vault.list_secrets(&srv_id);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "API_TOKEN");
        assert_eq!(
            vault.get_secret_value(&sec_id).unwrap().as_deref(),
            Some("super-secret-value-999")
        );

        let bundle = vault
            .export_secrets_encrypted(&srv_id, "bundle-pw-123")
            .unwrap();
        vault.delete_secret(&sec_id).unwrap();
        assert!(vault.list_secrets(&srv_id).is_empty());

        let imported = vault
            .import_secrets_encrypted(&srv_id, &bundle, "bundle-pw-123")
            .unwrap();
        assert_eq!(imported, 1);
        let listed_after = vault.list_secrets(&srv_id);
        assert_eq!(listed_after.len(), 1);
        assert_eq!(
            vault
                .get_secret_value(&listed_after[0].id)
                .unwrap()
                .as_deref(),
            Some("super-secret-value-999")
        );

        let _ = fs::remove_dir_all(dir);
    }
}
