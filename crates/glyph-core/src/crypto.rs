use aes_gcm::{
    aead::{Aead, KeyInit, Payload},
    Aes256Gcm, Nonce,
};
use anyhow::{anyhow, Context, Result};
use argon2::Argon2;
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use rand::{rngs::SysRng, TryRng};
use scrypt::{scrypt, Params as ScryptParams};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use zeroize::Zeroizing;

const SALT_LEN: usize = 16;
const IV_LEN: usize = 12;
const TAG_LEN: usize = 16;
const KEY_LEN: usize = 32;

const V3_VAULT_PREFIX: &str = "v3:";
const KEYRING_SERVICE: &str = "com.glyph.app";
const KEYRING_USER: &str = "vault_master_key_v3";

const KEY_FILE_NAME: &str = ".vault_key.bin";
const KEY_FILE_PLAIN_PREFIX: &str = "glyph-key-v2:plain:";
const KEY_FILE_PASSPHRASE_PREFIX: &str = "glyph-key-v2:argon2id:";

/// When set, the fallback key file (used only when the OS keychain is unavailable)
/// is encrypted with a key derived from this passphrase instead of being stored
/// in the clear.
pub const VAULT_PASSPHRASE_ENV: &str = "GLYPH_VAULT_PASSPHRASE";

/// Set to `1` to let Glyph create a new vault key although the vault holds data
/// encrypted with a key that can no longer be found. That data stays unreadable.
pub const VAULT_ALLOW_NEW_KEY_ENV: &str = "GLYPH_VAULT_ALLOW_NEW_KEY";

/// Versioned container used by the desktop sync snapshot (not by `.glyph` exports).
const SYNC_V2_PREFIX: &str = "GLYPHSYNC2:";
const SYNC_SCRYPT_LOG_N: u8 = 17;
const SYNC_SCRYPT_R: u8 = 8;
const SYNC_SCRYPT_P: u8 = 1;

fn random_bytes(buf: &mut [u8]) -> Result<()> {
    SysRng
        .try_fill_bytes(buf)
        .map_err(|e| anyhow!("OS RNG failure: {e}"))
}

fn aes_cipher(key: &[u8; KEY_LEN]) -> Result<Aes256Gcm> {
    Aes256Gcm::new_from_slice(key).map_err(|_| anyhow!("Invalid AES-256 key length"))
}

/// Encrypts a UTF-8 payload using Node.js `cryptoUtil.js`-compatible format:
/// `base64(salt[16] || iv[12] || tag[16] || ciphertext)`
/// KDF: scrypt(N=16384 [log_n=14], r=8, p=1, dkLen=32) + AES-256-GCM.
pub fn encrypt_glyph_export(plaintext: &str, password: &str) -> Result<String> {
    if password.is_empty() {
        return Err(anyhow!("Master password cannot be empty"));
    }

    let mut salt = [0u8; SALT_LEN];
    let mut iv = [0u8; IV_LEN];
    random_bytes(&mut salt)?;
    random_bytes(&mut iv)?;

    let mut derived = Zeroizing::new([0u8; KEY_LEN]);
    let params = ScryptParams::new(14, 8, 1).map_err(|e| anyhow!("Invalid scrypt params: {e}"))?;
    scrypt(password.as_bytes(), &salt, &params, derived.as_mut())
        .map_err(|e| anyhow!("Scrypt key derivation failed: {e}"))?;

    let cipher = aes_cipher(&derived)?;
    let nonce = Nonce::from(iv);

    let out = cipher
        .encrypt(&nonce, plaintext.as_bytes())
        .map_err(|e| anyhow!("AES-256-GCM encryption failed: {e}"))?;
    if out.len() < TAG_LEN {
        return Err(anyhow!("Unexpected ciphertext length"));
    }
    // aes-gcm appends tag at the end; Node cryptoUtil.js expects tag before ciphertext.
    let split_at = out.len() - TAG_LEN;
    let (ciphertext, tag) = out.split_at(split_at);

    let mut combined = Vec::with_capacity(SALT_LEN + IV_LEN + TAG_LEN + ciphertext.len());
    combined.extend_from_slice(&salt);
    combined.extend_from_slice(&iv);
    combined.extend_from_slice(tag);
    combined.extend_from_slice(ciphertext);

    Ok(B64.encode(combined))
}

/// Decrypts a `.glyph` payload created by Glyph Desktop (v2 Node or v3 Rust) or Glyph Mobile.
pub fn decrypt_glyph_export(encrypted_b64: &str, password: &str) -> Result<String> {
    let data = B64
        .decode(encrypted_b64.trim())
        .map_err(|_| anyhow!("Failed to decrypt data. Incorrect password or corrupted file."))?;

    if data.len() < SALT_LEN + IV_LEN + TAG_LEN {
        return Err(anyhow!("Invalid file format"));
    }

    let salt = &data[..SALT_LEN];
    let iv: [u8; IV_LEN] = data[SALT_LEN..SALT_LEN + IV_LEN]
        .try_into()
        .map_err(|_| anyhow!("Invalid IV slice"))?;
    let tag = &data[SALT_LEN + IV_LEN..SALT_LEN + IV_LEN + TAG_LEN];
    let ciphertext = &data[SALT_LEN + IV_LEN + TAG_LEN..];

    let mut derived = Zeroizing::new([0u8; KEY_LEN]);
    let params = ScryptParams::new(14, 8, 1).map_err(|e| anyhow!("Invalid scrypt params: {e}"))?;
    scrypt(password.as_bytes(), salt, &params, derived.as_mut())
        .map_err(|e| anyhow!("Scrypt key derivation failed: {e}"))?;

    let cipher = aes_cipher(&derived)?;
    let nonce = Nonce::from(iv);

    // Reassemble ciphertext || tag for aes-gcm crate.
    let mut payload = Vec::with_capacity(ciphertext.len() + TAG_LEN);
    payload.extend_from_slice(ciphertext);
    payload.extend_from_slice(tag);

    let plaintext = cipher
        .decrypt(&nonce, payload.as_slice())
        .map_err(|_| anyhow!("Failed to decrypt data. Incorrect password or corrupted file."))?;

    String::from_utf8(plaintext).context("Decrypted payload is not valid UTF-8")
}

fn sync_aad(log_n: u8, r: u8, p: u8) -> Vec<u8> {
    let mut aad = SYNC_V2_PREFIX.as_bytes().to_vec();
    aad.extend_from_slice(&[log_n, r, p]);
    aad
}

/// Encrypts the desktop sync snapshot in the versioned container
/// `GLYPHSYNC2:` + `base64(log_n || r || p || salt[16] || iv[12] || ciphertext || tag[16])`.
/// The scrypt parameters travel in the header and are authenticated as AES-GCM
/// associated data, so the cost can be raised later without breaking old snapshots.
pub fn encrypt_sync_snapshot(plaintext: &str, passphrase: &str) -> Result<String> {
    // Unit tests run unoptimised, where N=2^17 costs seconds per call. The reader
    // takes the cost from the header, so tests exercise the same code path.
    let log_n = if cfg!(test) { 14 } else { SYNC_SCRYPT_LOG_N };
    encrypt_sync_snapshot_with_cost(plaintext, passphrase, log_n)
}

fn encrypt_sync_snapshot_with_cost(plaintext: &str, passphrase: &str, log_n: u8) -> Result<String> {
    if passphrase.is_empty() {
        return Err(anyhow!("Sync passphrase cannot be empty"));
    }
    let mut salt = [0u8; SALT_LEN];
    let mut iv = [0u8; IV_LEN];
    random_bytes(&mut salt)?;
    random_bytes(&mut iv)?;

    let mut derived = Zeroizing::new([0u8; KEY_LEN]);
    let params = ScryptParams::new(log_n, SYNC_SCRYPT_R as u32, SYNC_SCRYPT_P as u32)
        .map_err(|e| anyhow!("Invalid scrypt params: {e}"))?;
    scrypt(passphrase.as_bytes(), &salt, &params, derived.as_mut())
        .map_err(|e| anyhow!("Scrypt key derivation failed: {e}"))?;

    let aad = sync_aad(log_n, SYNC_SCRYPT_R, SYNC_SCRYPT_P);
    let ct = aes_cipher(&derived)?
        .encrypt(
            &Nonce::from(iv),
            Payload {
                msg: plaintext.as_bytes(),
                aad: &aad,
            },
        )
        .map_err(|e| anyhow!("AES-256-GCM encryption failed: {e}"))?;

    let mut body = Vec::with_capacity(3 + SALT_LEN + IV_LEN + ct.len());
    body.extend_from_slice(&[log_n, SYNC_SCRYPT_R, SYNC_SCRYPT_P]);
    body.extend_from_slice(&salt);
    body.extend_from_slice(&iv);
    body.extend_from_slice(&ct);
    Ok(format!("{SYNC_V2_PREFIX}{}", B64.encode(body)))
}

/// Decrypts a sync snapshot. Accepts the versioned `GLYPHSYNC2:` container and the
/// headerless legacy format (identical to a `.glyph` export) written by Glyph <= 3.0.3.
pub fn decrypt_sync_snapshot(blob: &str, passphrase: &str) -> Result<String> {
    let trimmed = blob.trim();
    let Some(b64) = trimmed.strip_prefix(SYNC_V2_PREFIX) else {
        return decrypt_glyph_export(trimmed, passphrase);
    };
    let bad_pass =
        || anyhow!("Failed to decrypt sync snapshot. Incorrect passphrase or corrupted file.");
    let body = B64
        .decode(b64.trim())
        .map_err(|_| anyhow!("Sync snapshot is not valid base64"))?;
    if body.len() < 3 + SALT_LEN + IV_LEN + TAG_LEN {
        return Err(anyhow!("Sync snapshot is truncated"));
    }
    let (log_n, r, p) = (body[0], body[1], body[2]);
    // Bounds keep a hostile file from requesting gigabytes of memory.
    if !(14..=20).contains(&log_n) || !(1..=16).contains(&r) || !(1..=4).contains(&p) {
        return Err(anyhow!(
            "Sync snapshot uses unsupported key-derivation parameters (written by a newer Glyph?)"
        ));
    }
    let salt = &body[3..3 + SALT_LEN];
    let iv: [u8; IV_LEN] = body[3 + SALT_LEN..3 + SALT_LEN + IV_LEN]
        .try_into()
        .map_err(|_| anyhow!("Invalid IV slice"))?;
    let ct = &body[3 + SALT_LEN + IV_LEN..];

    let mut derived = Zeroizing::new([0u8; KEY_LEN]);
    let params = ScryptParams::new(log_n, r as u32, p as u32)
        .map_err(|e| anyhow!("Invalid scrypt params: {e}"))?;
    scrypt(passphrase.as_bytes(), salt, &params, derived.as_mut())
        .map_err(|e| anyhow!("Scrypt key derivation failed: {e}"))?;

    let aad = sync_aad(log_n, r, p);
    let pt = aes_cipher(&derived)?
        .decrypt(&Nonce::from(iv), Payload { msg: ct, aad: &aad })
        .map_err(|_| bad_pass())?;
    String::from_utf8(pt).context("Decrypted sync snapshot is not valid UTF-8")
}

/// Where the vault master key was loaded from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VaultKeySource {
    /// Windows Credential Manager, macOS Keychain or Secret Service.
    OsKeychain,
    /// `.vault_key.bin` in the data directory, protected only by file permissions.
    KeyFile,
    /// `.vault_key.bin` encrypted with a key derived from `GLYPH_VAULT_PASSPHRASE`.
    PassphraseKeyFile,
    /// A caller-supplied key (tests).
    Provided,
}

/// Manages local at-rest encryption for saved passwords, secrets, and SSH keys.
#[derive(Clone)]
pub struct VaultCrypto {
    master_key: Zeroizing<[u8; KEY_LEN]>,
    pub keyring_available: bool,
    source: VaultKeySource,
    newly_created: bool,
}

enum KeyStoreRead {
    Found(Zeroizing<String>),
    NoEntry,
    Unavailable(String),
}

/// The OS credential store, abstracted so key selection can be tested without one.
trait KeyStore {
    fn read(&self) -> KeyStoreRead;
    fn write(&self, b64_key: &str) -> bool;
}

struct OsKeyStore;

impl KeyStore for OsKeyStore {
    fn read(&self) -> KeyStoreRead {
        let entry = match keyring::Entry::new(KEYRING_SERVICE, KEYRING_USER) {
            Ok(e) => e,
            Err(e) => return KeyStoreRead::Unavailable(e.to_string()),
        };
        match entry.get_password() {
            Ok(b64) => KeyStoreRead::Found(Zeroizing::new(b64)),
            Err(keyring::Error::NoEntry) => KeyStoreRead::NoEntry,
            Err(e) => KeyStoreRead::Unavailable(e.to_string()),
        }
    }

    fn write(&self, b64_key: &str) -> bool {
        let Ok(entry) = keyring::Entry::new(KEYRING_SERVICE, KEYRING_USER) else {
            return false;
        };
        if entry.set_password(b64_key).is_err() {
            return false;
        }
        // Read back because some stub backends accept writes silently.
        matches!(entry.get_password(), Ok(stored) if stored.trim() == b64_key)
    }
}

fn decode_key_b64(b64: &str) -> Option<Zeroizing<[u8; KEY_LEN]>> {
    let bytes = Zeroizing::new(B64.decode(b64.trim()).ok()?);
    if bytes.len() != KEY_LEN {
        return None;
    }
    let mut key = Zeroizing::new([0u8; KEY_LEN]);
    key.copy_from_slice(&bytes);
    Some(key)
}

impl VaultCrypto {
    /// Loads the vault master key from the OS keychain, or from the fallback key file
    /// in `data_dir` when the keychain is unavailable (for example headless Linux).
    ///
    /// `existing_ciphertexts` are values this vault already encrypted (a few are
    /// enough). When there are any, only a key that decrypts one of them is accepted
    /// and a new key is not generated: a second key would silently leave the vault
    /// split across two keys. A key is created for a vault that holds no encrypted
    /// data yet, or when the caller passes `allow_new_key` because the user decided
    /// to give up the old key (everything encrypted with it stays unreadable).
    pub fn init(
        data_dir: &Path,
        existing_ciphertexts: &[&str],
        allow_new_key: bool,
    ) -> Result<Self> {
        let passphrase = std::env::var(VAULT_PASSPHRASE_ENV)
            .ok()
            .filter(|p| !p.is_empty())
            .map(Zeroizing::new);
        Self::init_with(
            data_dir,
            existing_ciphertexts,
            allow_new_key,
            &OsKeyStore,
            passphrase.as_ref().map(|p| p.as_str()),
        )
    }

    fn init_with(
        data_dir: &Path,
        existing_ciphertexts: &[&str],
        allow_new_key: bool,
        store: &dyn KeyStore,
        passphrase: Option<&str>,
    ) -> Result<Self> {
        let key_file = data_dir.join(KEY_FILE_NAME);
        let mut problems: Vec<String> = Vec::new();
        let mut keychain_is_empty = false;

        match store.read() {
            KeyStoreRead::Found(b64) => match decode_key_b64(&b64) {
                Some(key) => {
                    let candidate = Self {
                        master_key: key,
                        keyring_available: true,
                        source: VaultKeySource::OsKeychain,
                        newly_created: false,
                    };
                    if candidate.decrypts_any(existing_ciphertexts) {
                        return Ok(candidate);
                    }
                    problems.push("the key in the OS keychain does not decrypt this vault".into());
                }
                None => problems.push("the OS keychain entry is not a valid vault key".into()),
            },
            KeyStoreRead::NoEntry => {
                keychain_is_empty = true;
                problems.push("the OS keychain has no Glyph vault key".into());
            }
            KeyStoreRead::Unavailable(e) => {
                problems.push(format!("the OS keychain is unavailable ({e})"));
            }
        }

        let mut key_file_exists = false;
        match read_key_file(&key_file, data_dir, passphrase)? {
            Some((key, stored_as)) => {
                key_file_exists = true;
                let source = if passphrase.is_some() {
                    VaultKeySource::PassphraseKeyFile
                } else {
                    VaultKeySource::KeyFile
                };
                let candidate = Self {
                    master_key: key,
                    keyring_available: false,
                    source,
                    newly_created: false,
                };
                if candidate.decrypts_any(existing_ciphertexts) {
                    upgrade_key_file(&key_file, &candidate.master_key, stored_as, passphrase);
                    return Ok(candidate);
                }
                problems.push(format!(
                    "the key file {} does not decrypt this vault",
                    key_file.display()
                ));
            }
            None => problems.push(format!("there is no key file at {}", key_file.display())),
        }

        if !existing_ciphertexts.is_empty() && !allow_new_key {
            return Err(anyhow!(
                "Glyph cannot find the encryption key for the vault in {dir}: {why}. \
                 The vault already contains encrypted credentials, so no new key was created and \
                 nothing was changed. Start Glyph from a normal desktop login session where the OS \
                 keychain is unlocked, or restore the keychain entry \"{KEYRING_SERVICE}\" / \
                 \"{KEYRING_USER}\" or the file {KEY_FILE_NAME} from a backup of this machine. \
                 If the key is gone for good, start Glyph once with {VAULT_ALLOW_NEW_KEY_ENV}=1: \
                 hosts and settings are kept, but saved passwords, passphrases, secrets and vault \
                 SSH keys can no longer be decrypted and have to be entered again.",
                dir = data_dir.display(),
                why = problems.join("; "),
            ));
        }

        // Either nothing is encrypted yet, so a new key cannot strand any data, or
        // the user explicitly gave up the old key.
        let mut key = Zeroizing::new([0u8; KEY_LEN]);
        random_bytes(key.as_mut())?;
        // A keychain entry that already exists is never overwritten, even on a reset:
        // it may still be the key of data the samples did not cover.
        if keychain_is_empty {
            let b64 = Zeroizing::new(B64.encode(*key));
            if store.write(&b64) {
                return Ok(Self {
                    master_key: key,
                    keyring_available: true,
                    source: VaultKeySource::OsKeychain,
                    newly_created: true,
                });
            }
        }

        fs::create_dir_all(data_dir)?;
        if key_file_exists {
            // Only reachable on an explicit reset; keep the key being given up.
            let mut name = key_file
                .file_name()
                .map(|n| n.to_os_string())
                .unwrap_or_default();
            name.push(format!(".replaced-{}", std::process::id()));
            write_restricted_file(&key_file.with_file_name(name), &fs::read(&key_file)?)?;
        }
        write_restricted_file(&key_file, encode_key_file(&key, passphrase)?.as_bytes())?;
        Ok(Self {
            master_key: key,
            keyring_available: false,
            source: if passphrase.is_some() {
                VaultKeySource::PassphraseKeyFile
            } else {
                VaultKeySource::KeyFile
            },
            newly_created: true,
        })
    }

    /// Constructor with a caller-supplied key, for isolated unit tests.
    pub fn from_raw_key(raw: [u8; KEY_LEN], keyring_available: bool) -> Self {
        Self {
            master_key: Zeroizing::new(raw),
            keyring_available,
            source: VaultKeySource::Provided,
            newly_created: false,
        }
    }

    /// A key as `init` returns it after generating one, for tests of the reset path.
    #[cfg(test)]
    pub(crate) fn newly_created_for_test(raw: [u8; KEY_LEN]) -> Self {
        Self {
            newly_created: true,
            ..Self::from_raw_key(raw, true)
        }
    }

    pub fn key_source(&self) -> VaultKeySource {
        self.source
    }

    /// True when the key was generated by this call to `init` rather than loaded.
    pub fn is_newly_created(&self) -> bool {
        self.newly_created
    }

    /// True when this key decrypts `ciphertext` (or there is nothing to check against).
    pub fn decrypts(&self, ciphertext: Option<&str>) -> bool {
        match ciphertext {
            Some(ct) => self.decrypt_str(ct).is_ok(),
            None => true,
        }
    }

    /// True when this key decrypts at least one of `ciphertexts`, or there are none.
    /// One match is enough: a vault that an earlier version already split across
    /// two keys must still open with whichever of its keys is available.
    pub fn decrypts_any(&self, ciphertexts: &[&str]) -> bool {
        ciphertexts.is_empty() || ciphertexts.iter().any(|ct| self.decrypt_str(ct).is_ok())
    }

    pub fn encrypt_str(&self, plaintext: &str) -> Result<String> {
        let mut salt = [0u8; SALT_LEN];
        let mut iv = [0u8; IV_LEN];
        random_bytes(&mut salt)?;
        random_bytes(&mut iv)?;

        let mut subkey = Zeroizing::new([0u8; KEY_LEN]);
        Argon2::default()
            .hash_password_into(&*self.master_key, &salt, subkey.as_mut())
            .map_err(|e| anyhow!("Argon2id subkey derivation failed: {e}"))?;

        let cipher = aes_cipher(&subkey)?;
        let nonce = Nonce::from(iv);
        let ct = cipher
            .encrypt(&nonce, plaintext.as_bytes())
            .map_err(|e| anyhow!("Vault encryption failed: {e}"))?;

        let mut blob = Vec::with_capacity(SALT_LEN + IV_LEN + ct.len());
        blob.extend_from_slice(&salt);
        blob.extend_from_slice(&iv);
        blob.extend_from_slice(&ct);

        Ok(format!("{V3_VAULT_PREFIX}{}", B64.encode(blob)))
    }

    pub fn decrypt_str(&self, encoded: &str) -> Result<String> {
        let b64 = encoded
            .strip_prefix(V3_VAULT_PREFIX)
            .ok_or_else(|| anyhow!("Unsupported vault cipher prefix"))?;
        let blob = B64.decode(b64.trim()).context("Invalid vault base64")?;
        if blob.len() < SALT_LEN + IV_LEN + TAG_LEN {
            return Err(anyhow!("Truncated vault ciphertext"));
        }

        let salt = &blob[..SALT_LEN];
        let iv: [u8; IV_LEN] = blob[SALT_LEN..SALT_LEN + IV_LEN]
            .try_into()
            .map_err(|_| anyhow!("Invalid vault IV"))?;
        let ct = &blob[SALT_LEN + IV_LEN..];

        let mut subkey = Zeroizing::new([0u8; KEY_LEN]);
        Argon2::default()
            .hash_password_into(&*self.master_key, salt, subkey.as_mut())
            .map_err(|e| anyhow!("Argon2id subkey derivation failed: {e}"))?;

        let cipher = aes_cipher(&subkey)?;
        let nonce = Nonce::from(iv);

        let pt = cipher.decrypt(&nonce, ct).map_err(|_| {
            anyhow!(
                "Vault decryption failed: this value was encrypted with a different vault key, \
                 or it is corrupted"
            )
        })?;
        String::from_utf8(pt).context("Decrypted vault value is not valid UTF-8")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyFileFormat {
    /// Glyph <= 3.0.3: AES-GCM under a key derived from user name, host name and path.
    LegacyMachineWrapped,
    Plain,
    Passphrase,
}

/// Wrapping key of the legacy (Glyph <= 3.0.3) key file. Every input is public or
/// guessable, so this never added secrecy beyond the file's permissions; it is kept
/// only to read existing key files.
fn derive_machine_wrapping_key(data_dir: &Path) -> Result<Zeroizing<[u8; KEY_LEN]>> {
    let mut hasher = Sha256::new();
    hasher.update(b"glyph-v3-local-wrap:");
    hasher.update(data_dir.to_string_lossy().as_bytes());
    if let Ok(user) = std::env::var("USERNAME").or_else(|_| std::env::var("USER")) {
        hasher.update(user.as_bytes());
    }
    if let Ok(host) = std::env::var("COMPUTERNAME").or_else(|_| std::env::var("HOSTNAME")) {
        hasher.update(host.as_bytes());
    }
    let seed = hasher.finalize();

    let mut derived = Zeroizing::new([0u8; KEY_LEN]);
    Argon2::default()
        .hash_password_into(&seed, b"glyph-wrap-salt1", derived.as_mut())
        .map_err(|e| anyhow!("Wrapping KDF failed: {e}"))?;
    Ok(derived)
}

fn derive_passphrase_wrapping_key(
    passphrase: &str,
    salt: &[u8],
) -> Result<Zeroizing<[u8; KEY_LEN]>> {
    let mut derived = Zeroizing::new([0u8; KEY_LEN]);
    Argon2::default()
        .hash_password_into(passphrase.as_bytes(), salt, derived.as_mut())
        .map_err(|e| anyhow!("Key-file passphrase KDF failed: {e}"))?;
    Ok(derived)
}

/// Serialises the fallback key file. Without a passphrase the key is stored in the
/// clear and is protected only by the file's permissions (0600 on Unix, the user
/// profile ACL on Windows), the same baseline as an unencrypted `~/.ssh` key.
fn encode_key_file(key: &[u8; KEY_LEN], passphrase: Option<&str>) -> Result<Zeroizing<String>> {
    match passphrase {
        None => Ok(Zeroizing::new(format!(
            "{KEY_FILE_PLAIN_PREFIX}{}\n",
            B64.encode(key)
        ))),
        Some(pass) => {
            let mut salt = [0u8; SALT_LEN];
            random_bytes(&mut salt)?;
            let wrapping = derive_passphrase_wrapping_key(pass, &salt)?;
            let wrapped = wrap_with_key(&wrapping, key)?;
            Ok(Zeroizing::new(format!(
                "{KEY_FILE_PASSPHRASE_PREFIX}{}:{}\n",
                B64.encode(salt),
                B64.encode(wrapped)
            )))
        }
    }
}

fn read_key_file(
    key_file: &Path,
    data_dir: &Path,
    passphrase: Option<&str>,
) -> Result<Option<(Zeroizing<[u8; KEY_LEN]>, KeyFileFormat)>> {
    if !key_file.exists() {
        return Ok(None);
    }
    let raw = Zeroizing::new(
        fs::read(key_file)
            .with_context(|| format!("Failed to read vault key file {}", key_file.display()))?,
    );
    let to_key = |bytes: &[u8]| -> Result<Zeroizing<[u8; KEY_LEN]>> {
        if bytes.len() != KEY_LEN {
            return Err(anyhow!(
                "Vault key file {} holds a key of the wrong length",
                key_file.display()
            ));
        }
        let mut key = Zeroizing::new([0u8; KEY_LEN]);
        key.copy_from_slice(bytes);
        Ok(key)
    };

    if let Ok(text) = std::str::from_utf8(&raw) {
        let text = text.trim();
        if let Some(b64) = text.strip_prefix(KEY_FILE_PLAIN_PREFIX) {
            let bytes = Zeroizing::new(
                B64.decode(b64.trim())
                    .map_err(|_| anyhow!("Vault key file {} is corrupted", key_file.display()))?,
            );
            return Ok(Some((to_key(&bytes)?, KeyFileFormat::Plain)));
        }
        if let Some(rest) = text.strip_prefix(KEY_FILE_PASSPHRASE_PREFIX) {
            let pass = passphrase.ok_or_else(|| {
                anyhow!(
                    "The vault key file {} is protected by a passphrase. Set the {VAULT_PASSPHRASE_ENV} \
                     environment variable to that passphrase and start Glyph again.",
                    key_file.display()
                )
            })?;
            let corrupted = || anyhow!("Vault key file {} is corrupted", key_file.display());
            let (salt_b64, wrapped_b64) = rest.split_once(':').ok_or_else(corrupted)?;
            let salt = B64.decode(salt_b64.trim()).map_err(|_| corrupted())?;
            let wrapped = B64.decode(wrapped_b64.trim()).map_err(|_| corrupted())?;
            let wrapping = derive_passphrase_wrapping_key(pass, &salt)?;
            let key = unwrap_with_key(&wrapping, &wrapped).map_err(|_| {
                anyhow!(
                    "{VAULT_PASSPHRASE_ENV} does not match the passphrase that protects {}",
                    key_file.display()
                )
            })?;
            return Ok(Some((to_key(&key)?, KeyFileFormat::Passphrase)));
        }
    }

    let wrapping_key = derive_machine_wrapping_key(data_dir)?;
    let unwrapped = unwrap_with_key(&wrapping_key, &raw).map_err(|_| {
        anyhow!(
            "Failed to unwrap the vault key file {file}. Key files written by Glyph 3.0.3 and \
             earlier are tied to the user name, the host name and the data directory path ({dir}); \
             one of them has changed since the file was created. The file is intact: start Glyph \
             once with the original USER/USERNAME and HOSTNAME/COMPUTERNAME values and the original \
             path, and it will be converted to a format that does not depend on them.",
            file = key_file.display(),
            dir = data_dir.display(),
        )
    })?;
    Ok(Some((
        to_key(&unwrapped)?,
        KeyFileFormat::LegacyMachineWrapped,
    )))
}

/// Rewrites the key file in the current format once it has been read successfully:
/// legacy files stop depending on environment variables, and a newly supplied
/// passphrase takes effect. Best effort; the key in memory is already usable.
fn upgrade_key_file(
    key_file: &Path,
    key: &[u8; KEY_LEN],
    stored_as: KeyFileFormat,
    passphrase: Option<&str>,
) {
    let wanted = if passphrase.is_some() {
        KeyFileFormat::Passphrase
    } else {
        KeyFileFormat::Plain
    };
    if stored_as == wanted {
        return;
    }
    let result = (|| -> Result<()> {
        if stored_as == KeyFileFormat::LegacyMachineWrapped {
            // Lets a user who downgrades Glyph put the old file back.
            let legacy_copy = legacy_key_backup_path(key_file);
            if !legacy_copy.exists() {
                write_restricted_file(&legacy_copy, &fs::read(key_file)?)?;
            }
        }
        write_restricted_file(key_file, encode_key_file(key, passphrase)?.as_bytes())
    })();
    if let Err(e) = result {
        log::warn!(
            "Could not rewrite vault key file {}: {e}",
            key_file.display()
        );
    }
}

fn legacy_key_backup_path(key_file: &Path) -> PathBuf {
    let mut name = key_file
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(".v1.bak");
    key_file.with_file_name(name)
}

fn wrap_with_key(key_bytes: &[u8; KEY_LEN], plaintext: &[u8]) -> Result<Vec<u8>> {
    let mut iv = [0u8; IV_LEN];
    random_bytes(&mut iv)?;
    let cipher = aes_cipher(key_bytes)?;
    let ct = cipher
        .encrypt(&Nonce::from(iv), plaintext)
        .map_err(|e| anyhow!("Key wrap failed: {e}"))?;
    let mut out = Vec::with_capacity(IV_LEN + ct.len());
    out.extend_from_slice(&iv);
    out.extend_from_slice(&ct);
    Ok(out)
}

fn unwrap_with_key(key_bytes: &[u8; KEY_LEN], blob: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
    if blob.len() < IV_LEN + TAG_LEN {
        return Err(anyhow!("Corrupted wrapped key"));
    }
    let iv: [u8; IV_LEN] = blob[..IV_LEN].try_into()?;
    let ct = &blob[IV_LEN..];
    let cipher = aes_cipher(key_bytes)?;
    let pt = cipher
        .decrypt(&Nonce::from(iv), ct)
        .map_err(|_| anyhow!("Key unwrap failed"))?;
    Ok(Zeroizing::new(pt))
}

/// Replaces `path` with `bytes` atomically: the data is written to a temporary file
/// in the same directory, flushed to disk, and renamed over the target, so a crash
/// leaves either the old file or the new one and never a truncated mix. On Unix the
/// file is created with mode 0600, and because every write replaces the file, an
/// existing file with wider permissions is tightened too.
///
/// When `path` is a symbolic link, the file it points to is replaced and the link
/// is kept, as a plain write would do.
pub fn write_restricted_file(path: &Path, bytes: &[u8]) -> Result<()> {
    write_file_atomically(path, bytes, true)
}

/// Like [`write_restricted_file`], but for files that are not secret by themselves
/// (the encrypted sync snapshot): a new file gets the default permissions and an
/// existing file keeps its own, so a shared folder stays readable as before.
pub fn write_shared_file(path: &Path, bytes: &[u8]) -> Result<()> {
    write_file_atomically(path, bytes, false)
}

/// The file a write to `path` should replace: the target of a symbolic link, so
/// that the link itself (for example into a synced folder) is not replaced.
fn resolve_write_target(path: &Path) -> PathBuf {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            fs::canonicalize(path).unwrap_or_else(|_| match fs::read_link(path) {
                // A link to a file that does not exist yet.
                Ok(target) if target.is_absolute() => target,
                Ok(target) => path.parent().unwrap_or(Path::new(".")).join(target),
                Err(_) => path.to_path_buf(),
            })
        }
        _ => path.to_path_buf(),
    }
}

fn write_file_atomically(path: &Path, bytes: &[u8], restricted: bool) -> Result<()> {
    let target = resolve_write_target(path);
    let path = target.as_path();
    let dir = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let file_name = path
        .file_name()
        .ok_or_else(|| anyhow!("Invalid file path {}", path.display()))?
        .to_string_lossy();
    let mut nonce = [0u8; 6];
    random_bytes(&mut nonce)?;
    let suffix: String = nonce.iter().map(|b| format!("{b:02x}")).collect();
    let tmp = dir.join(format!(".{file_name}.{}-{suffix}.tmp", std::process::id()));

    let written = (|| -> Result<()> {
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        if restricted {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts
            .open(&tmp)
            .with_context(|| format!("Failed to create {}", tmp.display()))?;
        #[cfg(unix)]
        if !restricted {
            if let Ok(existing) = fs::metadata(path) {
                f.set_permissions(existing.permissions())?;
            }
        }
        #[cfg(not(unix))]
        let _ = restricted;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        rename_replacing(&tmp, path)
            .with_context(|| format!("Failed to replace {}", path.display()))
    })();
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
        return written;
    }

    // Persist the rename itself. Directories cannot be opened for syncing on Windows.
    #[cfg(unix)]
    if let Ok(d) = fs::File::open(dir) {
        let _ = d.sync_all();
    }
    Ok(())
}

fn rename_replacing(from: &Path, to: &Path) -> std::io::Result<()> {
    // On Windows the replace fails with "access denied" while another process (a
    // virus scanner, a backup tool, a second Glyph reading the file) briefly holds
    // the target open, so retry for a moment before giving up.
    let attempts = if cfg!(windows) { 40 } else { 1 };
    let mut last = None;
    for attempt in 0..attempts {
        match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(e) if cfg!(windows) && e.kind() == std::io::ErrorKind::PermissionDenied => {
                last = Some(e);
                std::thread::sleep(std::time::Duration::from_millis(5 + 5 * attempt as u64));
            }
            Err(e) => return Err(e),
        }
    }
    Err(last.unwrap_or_else(|| std::io::Error::other("rename failed")))
}

/// Fixed `.glyph` vector produced with Node's scrypt (N=16384, r=8, p=1) and
/// AES-256-GCM from a known salt and IV, so the container layout is checked on
/// every run without needing Node. The payload has the shape Glyph Mobile exports.
#[cfg(test)]
pub(crate) const GLYPH_KAT_PASSPHRASE: &str = "glyph-kat-passphrase";
#[cfg(test)]
pub(crate) const GLYPH_KAT_FILE: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaG4/xzkJWXReXycGjIKMepehH7GecUu1k3hIv89X+PiR1+8sMfqf/+51EiWNMzcavsdmryf0RTlZdtlPi5ymTpsZsKxEDprDIJN5Ng3H2Gj/JsQn2UQj0tyr68KaIqFHRsF+B5uMfFWCfkP3LkbYEOTo2qWsl6USqxPdaKB5jfHxjnHQlPfmQVP5MuIbq4oWm7nrlB/IJqJJkqZ48fEmuTwT9cavxfGtSWFBvLhLKjZ23s+FgUWmJ4uau2W32ohc=";
#[cfg(test)]
pub(crate) const GLYPH_KAT_PLAINTEXT: &str = r#"[{"id":"srv-1","name":"Edge","host":"192.0.2.10","username":"ops","port":2222,"password":"pw-123","zerotier":"","privateKeyPath":"/home/ops/.ssh/id_ed25519","privateKey":""}]"#;

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn temp_dir(name: &str) -> PathBuf {
        let mut nonce = [0u8; 8];
        random_bytes(&mut nonce).unwrap();
        let suffix: String = nonce.iter().map(|b| format!("{b:02x}")).collect();
        let dir = std::env::temp_dir().join(format!("glyph_crypto_test_{name}_{suffix}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// In-memory stand-in for the OS credential store.
    struct FakeStore {
        value: RefCell<Option<String>>,
        available: bool,
    }

    impl FakeStore {
        fn empty() -> Self {
            Self {
                value: RefCell::new(None),
                available: true,
            }
        }
        fn unavailable() -> Self {
            Self {
                value: RefCell::new(None),
                available: false,
            }
        }
        fn holding(key: &[u8; KEY_LEN]) -> Self {
            Self {
                value: RefCell::new(Some(B64.encode(key))),
                available: true,
            }
        }
    }

    impl KeyStore for FakeStore {
        fn read(&self) -> KeyStoreRead {
            if !self.available {
                return KeyStoreRead::Unavailable("no session bus".into());
            }
            match self.value.borrow().as_ref() {
                Some(v) => KeyStoreRead::Found(Zeroizing::new(v.clone())),
                None => KeyStoreRead::NoEntry,
            }
        }
        fn write(&self, b64_key: &str) -> bool {
            if !self.available {
                return false;
            }
            *self.value.borrow_mut() = Some(b64_key.to_string());
            true
        }
    }

    /// Key lookup as a normal start does it: no key reset allowed.
    fn init_for(
        dir: &Path,
        existing: Option<&String>,
        store: &dyn KeyStore,
        passphrase: Option<&str>,
    ) -> Result<VaultCrypto> {
        let samples: Vec<&str> = existing.map(String::as_str).into_iter().collect();
        VaultCrypto::init_with(dir, &samples, false, store, passphrase)
    }

    #[test]
    fn explicit_key_reset_creates_a_new_key_without_destroying_the_old_one() {
        let dir = temp_dir("key_reset");
        let old = init_for(&dir, None, &FakeStore::unavailable(), None).unwrap();
        let old_file = fs::read(dir.join(KEY_FILE_NAME)).unwrap();
        let ct = old.encrypt_str("secret").unwrap();

        // The keychain holds an unrelated key and the key file is replaced by one
        // that does not match: a normal start refuses, a reset is allowed.
        fs::write(
            dir.join(KEY_FILE_NAME),
            encode_key_file(&[3u8; KEY_LEN], None).unwrap().as_bytes(),
        )
        .unwrap();
        let unrelated = FakeStore::holding(&[9u8; KEY_LEN]);
        assert!(init_for(&dir, Some(&ct), &unrelated, None).is_err());

        let fresh = VaultCrypto::init_with(&dir, &[ct.as_str()], true, &unrelated, None).unwrap();
        assert!(fresh.is_newly_created());
        assert!(!fresh.decrypts(Some(&ct)));
        // The existing keychain entry is left alone and the old key file is kept.
        assert_eq!(
            unrelated.value.borrow().as_deref(),
            Some(B64.encode([9u8; KEY_LEN]).as_str())
        );
        let kept: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".replaced-"))
            .collect();
        assert_eq!(kept.len(), 1);
        assert_ne!(fs::read(dir.join(KEY_FILE_NAME)).unwrap(), old_file);

        // The next start finds the new key through what it encrypted.
        let new_ct = fresh.encrypt_str("after reset").unwrap();
        let reopened = init_for(&dir, Some(&new_ct), &unrelated, None).unwrap();
        assert!(!reopened.is_newly_created());
        assert_eq!(reopened.decrypt_str(&new_ct).unwrap(), "after reset");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn glyph_export_roundtrip() {
        let payload = r#"[{"id":"1","name":"Prod","host":"10.0.0.1","username":"root","port":22,"password":"secret!"}]"#;
        let encrypted = encrypt_glyph_export(payload, "correct-horse-battery").unwrap();
        let decrypted = decrypt_glyph_export(&encrypted, "correct-horse-battery").unwrap();
        assert_eq!(decrypted, payload);

        // Wrong password must fail cleanly
        assert!(decrypt_glyph_export(&encrypted, "wrong-password").is_err());
    }

    #[test]
    fn glyph_export_known_answer_vector_decrypts() {
        let plain = decrypt_glyph_export(GLYPH_KAT_FILE, GLYPH_KAT_PASSPHRASE).unwrap();
        assert_eq!(plain, GLYPH_KAT_PLAINTEXT);

        // The layout is salt[16] || iv[12] || tag[16] || ciphertext, standard base64.
        let raw = B64.decode(GLYPH_KAT_FILE).unwrap();
        assert_eq!(&raw[..16], &(0u8..16).collect::<Vec<_>>()[..]);
        assert_eq!(&raw[16..28], &(16u8..28).collect::<Vec<_>>()[..]);
        assert_eq!(raw.len(), 16 + 12 + 16 + GLYPH_KAT_PLAINTEXT.len());
    }

    #[test]
    fn glyph_export_rejects_tampering_and_garbage() {
        let encrypted = encrypt_glyph_export("payload", "pw").unwrap();
        let mut raw = B64.decode(&encrypted).unwrap();
        let last = raw.len() - 1;
        raw[last] ^= 0x01;
        assert!(decrypt_glyph_export(&B64.encode(&raw), "pw").is_err());

        assert!(decrypt_glyph_export("not base64 !!!", "pw").is_err());
        assert!(decrypt_glyph_export("AAAA", "pw").is_err());
        assert!(encrypt_glyph_export("payload", "").is_err());
    }

    #[test]
    fn vault_crypto_roundtrip() {
        let vc = VaultCrypto::from_raw_key([42u8; KEY_LEN], true);
        let enc = vc.encrypt_str("super-secret-token").unwrap();
        assert!(enc.starts_with(V3_VAULT_PREFIX));
        let dec = vc.decrypt_str(&enc).unwrap();
        assert_eq!(dec, "super-secret-token");
    }

    #[test]
    fn vault_crypto_rejects_bit_flips_wrong_key_and_bad_input() {
        let vc = VaultCrypto::from_raw_key([42u8; KEY_LEN], true);
        let enc = vc.encrypt_str("super-secret-token").unwrap();

        let mut raw = B64
            .decode(enc.strip_prefix(V3_VAULT_PREFIX).unwrap())
            .unwrap();
        let last = raw.len() - 1;
        raw[last] ^= 0x80;
        let tampered = format!("{V3_VAULT_PREFIX}{}", B64.encode(&raw));
        assert!(vc.decrypt_str(&tampered).is_err());

        let other = VaultCrypto::from_raw_key([43u8; KEY_LEN], true);
        assert!(other.decrypt_str(&enc).is_err());
        assert!(!other.decrypts(Some(&enc)));
        assert!(vc.decrypts(Some(&enc)));
        // One readable value is enough to recognise a key of a split vault.
        let other_enc = other.encrypt_str("x").unwrap();
        assert!(vc.decrypts_any(&[other_enc.as_str(), enc.as_str()]));
        assert!(!vc.decrypts_any(&[other_enc.as_str()]));
        assert!(vc.decrypts_any(&[]));

        assert!(vc.decrypt_str("v9:AAAA").is_err());
        assert!(vc.decrypt_str("v3:AAAA").is_err());
        assert!(vc.decrypt_str("v3:***").is_err());
    }

    #[test]
    fn sync_container_roundtrips_and_still_reads_legacy_snapshots() {
        let payload = r#"{"version":4,"servers":[]}"#;
        let blob = encrypt_sync_snapshot(payload, "sync-passphrase").unwrap();
        assert!(blob.starts_with(SYNC_V2_PREFIX));
        assert_eq!(
            decrypt_sync_snapshot(&blob, "sync-passphrase").unwrap(),
            payload
        );
        assert!(decrypt_sync_snapshot(&blob, "wrong").is_err());

        // Snapshots written by Glyph <= 3.0.3 are headerless `.glyph` blobs.
        let legacy = encrypt_glyph_export(payload, "sync-passphrase").unwrap();
        assert_eq!(
            decrypt_sync_snapshot(&legacy, "sync-passphrase").unwrap(),
            payload
        );
    }

    #[test]
    fn sync_container_uses_strong_cost_and_authenticates_its_header() {
        let blob = encrypt_sync_snapshot_with_cost("payload", "sync-passphrase", SYNC_SCRYPT_LOG_N)
            .unwrap();
        let body = B64
            .decode(blob.strip_prefix(SYNC_V2_PREFIX).unwrap())
            .unwrap();
        assert_eq!(body[0], 17);
        assert_eq!(
            decrypt_sync_snapshot(&blob, "sync-passphrase").unwrap(),
            "payload"
        );

        // Lowering the cost in the header must not yield a readable snapshot.
        let mut downgraded = body.clone();
        downgraded[0] = 14;
        let forged = format!("{SYNC_V2_PREFIX}{}", B64.encode(&downgraded));
        assert!(decrypt_sync_snapshot(&forged, "sync-passphrase").is_err());

        // Out-of-range parameters are refused before any key derivation runs.
        let mut huge = body;
        huge[0] = 31;
        let hostile = format!("{SYNC_V2_PREFIX}{}", B64.encode(&huge));
        assert!(decrypt_sync_snapshot(&hostile, "sync-passphrase").is_err());
    }

    #[test]
    fn atomic_write_replaces_content_and_leaves_no_temp_files() {
        let dir = temp_dir("atomic");
        let target = dir.join("data.json");
        write_restricted_file(&target, b"first").unwrap();
        write_restricted_file(&target, b"second, longer content").unwrap();
        write_restricted_file(&target, b"3").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"3");

        let names: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["data.json".to_string()]);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();
            write_restricted_file(&target, b"tightened").unwrap();
            let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let _ = fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn atomic_write_keeps_symlinks_and_shared_file_modes() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("atomic_link");
        let real_dir = dir.join("synced");
        fs::create_dir_all(&real_dir).unwrap();
        let real = real_dir.join("vault.json");
        fs::write(&real, b"old").unwrap();
        let link = dir.join("vault.json");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        write_restricted_file(&link, b"new").unwrap();
        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read(&real).unwrap(), b"new");

        // A link to a file that does not exist yet creates that file.
        let dangling = dir.join("key.bin");
        std::os::unix::fs::symlink("synced/key.bin", &dangling).unwrap();
        write_restricted_file(&dangling, b"key").unwrap();
        assert!(fs::symlink_metadata(&dangling)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read(real_dir.join("key.bin")).unwrap(), b"key");

        // The sync snapshot keeps the permissions it already had.
        let shared = dir.join("snapshot.glyph");
        fs::write(&shared, b"v1").unwrap();
        fs::set_permissions(&shared, fs::Permissions::from_mode(0o644)).unwrap();
        write_shared_file(&shared, b"v2").unwrap();
        assert_eq!(fs::read(&shared).unwrap(), b"v2");
        let mode = fs::metadata(&shared).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn new_vault_creates_key_in_keychain_and_reuses_it() {
        let dir = temp_dir("keychain_new");
        let store = FakeStore::empty();
        let first = init_for(&dir, None, &store, None).unwrap();
        assert!(first.keyring_available);
        assert_eq!(first.key_source(), VaultKeySource::OsKeychain);
        assert!(!dir.join(KEY_FILE_NAME).exists());

        let ct = first.encrypt_str("secret").unwrap();
        let second = init_for(&dir, Some(&ct), &store, None).unwrap();
        assert_eq!(second.decrypt_str(&ct).unwrap(), "secret");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn keychain_failure_never_mints_a_second_key_for_a_vault_with_data() {
        let dir = temp_dir("keychain_lost");
        let desktop = init_for(&dir, None, &FakeStore::empty(), None).unwrap();
        let ct = desktop.encrypt_str("prod-password").unwrap();

        // Same data directory from a session with no keychain (for example over SSH).
        let err = init_for(&dir, Some(&ct), &FakeStore::unavailable(), None)
            .err()
            .expect("must not fall back to a new key");
        let msg = err.to_string();
        assert!(msg.contains("OS keychain is unavailable"), "{msg}");
        assert!(msg.contains("no new key was created"), "{msg}");
        assert!(!dir.join(KEY_FILE_NAME).exists());

        // A keychain that was cleared must not get a fresh key either.
        let cleared = FakeStore::empty();
        assert!(init_for(&dir, Some(&ct), &cleared, None).is_err());
        assert!(cleared.value.borrow().is_none());

        // A keychain holding some other key is reported, not used.
        let wrong = FakeStore::holding(&[9u8; KEY_LEN]);
        let msg = init_for(&dir, Some(&ct), &wrong, None)
            .err()
            .unwrap()
            .to_string();
        assert!(msg.contains("does not decrypt this vault"), "{msg}");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn fallback_key_file_roundtrips_and_wins_over_an_unrelated_keychain_key() {
        let dir = temp_dir("keyfile");
        let headless = init_for(&dir, None, &FakeStore::unavailable(), None).unwrap();
        assert!(!headless.keyring_available);
        assert_eq!(headless.key_source(), VaultKeySource::KeyFile);
        let stored = fs::read_to_string(dir.join(KEY_FILE_NAME)).unwrap();
        assert!(stored.starts_with(KEY_FILE_PLAIN_PREFIX));
        let ct = headless.encrypt_str("secret").unwrap();

        let reopened = init_for(&dir, Some(&ct), &FakeStore::unavailable(), None).unwrap();
        assert_eq!(reopened.decrypt_str(&ct).unwrap(), "secret");

        // The desktop session later finds an empty keychain: it must use the key
        // file that the vault was encrypted with, not create a keychain key.
        let empty = FakeStore::empty();
        let desktop = init_for(&dir, Some(&ct), &empty, None).unwrap();
        assert_eq!(desktop.decrypt_str(&ct).unwrap(), "secret");
        assert!(empty.value.borrow().is_none());

        // An already split install: the keychain holds an unrelated key.
        let other = FakeStore::holding(&[5u8; KEY_LEN]);
        let healed = init_for(&dir, Some(&ct), &other, None).unwrap();
        assert_eq!(healed.decrypt_str(&ct).unwrap(), "secret");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn legacy_machine_wrapped_key_file_is_read_and_converted() {
        let dir = temp_dir("keyfile_legacy");
        let key = [0x5au8; KEY_LEN];
        let wrapping = derive_machine_wrapping_key(&dir).unwrap();
        let legacy_bytes = wrap_with_key(&wrapping, &key).unwrap();
        fs::write(dir.join(KEY_FILE_NAME), &legacy_bytes).unwrap();
        let ct = VaultCrypto::from_raw_key(key, false)
            .encrypt_str("old")
            .unwrap();

        let opened = init_for(&dir, Some(&ct), &FakeStore::unavailable(), None).unwrap();
        assert_eq!(opened.decrypt_str(&ct).unwrap(), "old");

        // Converted to the environment-independent format, old bytes kept beside it.
        let stored = fs::read_to_string(dir.join(KEY_FILE_NAME)).unwrap();
        assert!(stored.starts_with(KEY_FILE_PLAIN_PREFIX));
        assert_eq!(
            fs::read(legacy_key_backup_path(&dir.join(KEY_FILE_NAME))).unwrap(),
            legacy_bytes
        );
        let (reread, format) = read_key_file(&dir.join(KEY_FILE_NAME), &dir, None)
            .unwrap()
            .unwrap();
        assert_eq!(*reread, key);
        assert_eq!(format, KeyFileFormat::Plain);

        // A legacy file wrapped for another machine fails with an explanation and is
        // left in place instead of being replaced by a new key.
        let foreign = wrap_with_key(&[1u8; KEY_LEN], &key).unwrap();
        fs::write(dir.join(KEY_FILE_NAME), &foreign).unwrap();
        let msg = init_for(&dir, None, &FakeStore::unavailable(), None)
            .err()
            .unwrap()
            .to_string();
        assert!(msg.contains("HOSTNAME"), "{msg}");
        assert_eq!(fs::read(dir.join(KEY_FILE_NAME)).unwrap(), foreign);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn passphrase_protected_key_file_needs_the_passphrase() {
        let dir = temp_dir("keyfile_pass");
        let store = FakeStore::unavailable();
        let created = init_for(&dir, None, &store, Some("hunter2-long")).unwrap();
        assert_eq!(created.key_source(), VaultKeySource::PassphraseKeyFile);
        let stored = fs::read_to_string(dir.join(KEY_FILE_NAME)).unwrap();
        assert!(stored.starts_with(KEY_FILE_PASSPHRASE_PREFIX));
        assert!(!stored.contains(&B64.encode(*created.master_key)));
        let ct = created.encrypt_str("secret").unwrap();

        let reopened = init_for(&dir, Some(&ct), &store, Some("hunter2-long")).unwrap();
        assert_eq!(reopened.decrypt_str(&ct).unwrap(), "secret");

        let missing = init_for(&dir, Some(&ct), &store, None)
            .err()
            .unwrap()
            .to_string();
        assert!(missing.contains(VAULT_PASSPHRASE_ENV), "{missing}");
        assert!(init_for(&dir, Some(&ct), &store, Some("wrong")).is_err());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn node_crypto_util_cross_compatibility() {
        use std::process::Command;
        // Skipping is fine on a developer machine without Node, but CI must run it.
        let in_ci = std::env::var_os("CI").is_some();
        let node_ok = Command::new("node")
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if !node_ok {
            assert!(!in_ci, "node is required for the .glyph interop test in CI");
            return;
        }

        let payload = r#"[{"id":"abc","name":"Home","host":"192.168.1.50","username":"toha","port":22,"password":"p@ssw0rd!"}]"#;
        let pass = "glyph-master-2026";

        // 1. Encrypt in Rust -> Decrypt with exact Node cryptoUtil.js algorithm
        let rust_enc = encrypt_glyph_export(payload, pass).unwrap();
        let node_script = r#"
const crypto = require('crypto');
const [enc, pass] = [process.argv[1], process.argv[2]];
const data = Buffer.from(enc, 'base64');
const salt = data.subarray(0, 16);
const iv = data.subarray(16, 28);
const tag = data.subarray(28, 44);
const ct = data.subarray(44);
const key = crypto.scryptSync(pass, salt, 32);
const d = crypto.createDecipheriv('aes-256-gcm', key, iv);
d.setAuthTag(tag);
const pt = Buffer.concat([d.update(ct), d.final()]).toString('utf8');
process.stdout.write(pt);
"#;
        let out = Command::new("node")
            .args(["-e", node_script, &rust_enc, pass])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "node decrypt failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8(out.stdout).unwrap(), payload);

        // 2. Encrypt in Node -> Decrypt in Rust
        let node_enc_script = r#"
const crypto = require('crypto');
const [plain, pass] = [process.argv[1], process.argv[2]];
const salt = crypto.randomBytes(16);
const iv = crypto.randomBytes(12);
const key = crypto.scryptSync(pass, salt, 32);
const c = crypto.createCipheriv('aes-256-gcm', key, iv);
const enc = Buffer.concat([c.update(plain, 'utf8'), c.final()]);
const tag = c.getAuthTag();
process.stdout.write(Buffer.concat([salt, iv, tag, enc]).toString('base64'));
"#;
        let out2 = Command::new("node")
            .args(["-e", node_enc_script, payload, pass])
            .output()
            .unwrap();
        assert!(out2.status.success());
        let node_b64 = String::from_utf8(out2.stdout).unwrap();
        let rust_dec = decrypt_glyph_export(&node_b64, pass).unwrap();
        assert_eq!(rust_dec, payload);
    }
}
