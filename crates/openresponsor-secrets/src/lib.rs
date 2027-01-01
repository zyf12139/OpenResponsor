use std::fs;
use std::path::{Path, PathBuf};

use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use openresponsor_core::MasterKeySource;
use rand::rngs::OsRng;
use rand::RngCore;
use sha2::{Digest, Sha256};
use thiserror::Error;
use zeroize::Zeroize;

pub const MASTER_KEY_ENV: &str = "OPENRESPONSOR_MASTER_KEY";
pub const MASTER_KEY_FILE: &str = "master.key";
#[cfg(any(target_os = "windows", target_os = "macos"))]
const KEYCHAIN_SERVICE: &str = "openresponsor";
#[cfg(any(target_os = "windows", target_os = "macos"))]
const KEYCHAIN_USER: &str = "master-key";
const BLOB_VERSION: u8 = 1;
const AAD: &[u8] = b"openresponsor:credential:v1";

#[derive(Debug, Error)]
pub enum SecretError {
    #[error("failed to access key file {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid master key: {0}")]
    InvalidKey(String),
    #[error("failed to encrypt secret: {0}")]
    Encryption(String),
    #[error("failed to decrypt secret: {0}")]
    Decryption(String),
    #[error("master key is not initialized: {0}")]
    MissingMasterKey(String),
    #[error("keychain error: {0}")]
    Keychain(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyLocation {
    Env,
    Keychain,
    File(PathBuf),
}

impl KeyLocation {
    pub fn describe(&self) -> String {
        match self {
            Self::Env => format!("environment variable {MASTER_KEY_ENV}"),
            Self::Keychain => "OS keychain".to_string(),
            Self::File(path) => format!("file {}", path.display()),
        }
    }
}

/// Holds the symmetric key used to encrypt provider credentials at rest.
#[derive(Clone)]
pub struct Vault {
    key: [u8; 32],
}

impl std::fmt::Debug for Vault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Vault(<redacted>)")
    }
}

impl Drop for Vault {
    fn drop(&mut self) {
        self.key.zeroize();
    }
}

impl Vault {
    pub fn new(key: [u8; 32]) -> Self {
        Self { key }
    }

    pub fn generate() -> Self {
        Self {
            key: random_key_bytes(),
        }
    }

    pub fn from_base64(encoded: &str) -> Result<Self, SecretError> {
        Ok(Self {
            key: decode_key(encoded)?,
        })
    }

    pub fn encrypt(&self, plaintext: &str) -> Result<Vec<u8>, SecretError> {
        let cipher = ChaCha20Poly1305::new(Key::from_slice(&self.key));
        let mut nonce_bytes = [0u8; 12];
        OsRng.fill_bytes(&mut nonce_bytes);
        let nonce = Nonce::from_slice(&nonce_bytes);
        let ciphertext = cipher
            .encrypt(
                nonce,
                Payload {
                    msg: plaintext.as_bytes(),
                    aad: AAD,
                },
            )
            .map_err(|e| SecretError::Encryption(e.to_string()))?;
        let mut blob = Vec::with_capacity(1 + nonce_bytes.len() + ciphertext.len());
        blob.push(BLOB_VERSION);
        blob.extend_from_slice(&nonce_bytes);
        blob.extend_from_slice(&ciphertext);
        Ok(blob)
    }

    pub fn decrypt(&self, blob: &[u8]) -> Result<String, SecretError> {
        if blob.len() < 1 + 12 + 16 {
            return Err(SecretError::Decryption("blob is too short".to_string()));
        }
        if blob[0] != BLOB_VERSION {
            return Err(SecretError::Decryption(format!(
                "unsupported blob version {}",
                blob[0]
            )));
        }
        let nonce = Nonce::from_slice(&blob[1..13]);
        let ciphertext = &blob[13..];
        let cipher = ChaCha20Poly1305::new(Key::from_slice(&self.key));
        let plaintext = cipher
            .decrypt(
                nonce,
                Payload {
                    msg: ciphertext,
                    aad: AAD,
                },
            )
            .map_err(|e| SecretError::Decryption(e.to_string()))?;
        String::from_utf8(plaintext)
            .map_err(|e| SecretError::Decryption(format!("plaintext is not utf-8: {e}")))
    }
}

pub fn encode_key(key: &[u8; 32]) -> String {
    URL_SAFE_NO_PAD.encode(key)
}

pub fn decode_key(encoded: &str) -> Result<[u8; 32], SecretError> {
    let trimmed = encoded.trim();
    let bytes = URL_SAFE_NO_PAD
        .decode(trimmed)
        .or_else(|_| STANDARD.decode(trimmed))
        .map_err(|e| SecretError::InvalidKey(format!("base64 decode failed: {e}")))?;
    if bytes.len() != 32 {
        return Err(SecretError::InvalidKey(format!(
            "expected 32 bytes, got {}",
            bytes.len()
        )));
    }
    let mut key = [0u8; 32];
    key.copy_from_slice(&bytes);
    Ok(key)
}

fn random_key_bytes() -> [u8; 32] {
    let mut key = [0u8; 32];
    OsRng.fill_bytes(&mut key);
    key
}

pub fn master_key_file_path(data_dir: &Path) -> PathBuf {
    data_dir.join(MASTER_KEY_FILE)
}

fn load_env_key() -> Result<Option<[u8; 32]>, SecretError> {
    match std::env::var(MASTER_KEY_ENV) {
        Ok(value) if !value.trim().is_empty() => decode_key(&value).map(Some),
        _ => Ok(None),
    }
}

fn read_key_file(data_dir: &Path) -> Result<Option<[u8; 32]>, SecretError> {
    let path = master_key_file_path(data_dir);
    if !path.exists() {
        return Ok(None);
    }
    let text = fs::read_to_string(&path).map_err(|source| SecretError::Io {
        path: path.clone(),
        source,
    })?;
    decode_key(&text).map(Some)
}

fn write_key_file(data_dir: &Path, key: &[u8; 32]) -> Result<PathBuf, SecretError> {
    fs::create_dir_all(data_dir).map_err(|source| SecretError::Io {
        path: data_dir.to_path_buf(),
        source,
    })?;
    let path = master_key_file_path(data_dir);
    let encoded = encode_key(key);

    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(&path)
            .map_err(|source| SecretError::Io {
                path: path.clone(),
                source,
            })?;
        file.write_all(encoded.as_bytes())
            .map_err(|source| SecretError::Io {
                path: path.clone(),
                source,
            })?;
    }
    #[cfg(not(unix))]
    {
        fs::write(&path, encoded).map_err(|source| SecretError::Io {
            path: path.clone(),
            source,
        })?;
    }

    Ok(path)
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
fn keychain_get() -> Result<Option<String>, SecretError> {
    let entry = keyring::Entry::new(KEYCHAIN_SERVICE, KEYCHAIN_USER)
        .map_err(|e| SecretError::Keychain(e.to_string()))?;
    match entry.get_password() {
        Ok(value) => Ok(Some(value)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(e) => Err(SecretError::Keychain(e.to_string())),
    }
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn keychain_get() -> Result<Option<String>, SecretError> {
    Err(SecretError::Keychain(
        "OS keychain is not supported on this build; use master_key_source = \"file\" or \"env\""
            .to_string(),
    ))
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
fn keychain_set(value: &str) -> Result<(), SecretError> {
    let entry = keyring::Entry::new(KEYCHAIN_SERVICE, KEYCHAIN_USER)
        .map_err(|e| SecretError::Keychain(e.to_string()))?;
    entry
        .set_password(value)
        .map_err(|e| SecretError::Keychain(e.to_string()))
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn keychain_set(_value: &str) -> Result<(), SecretError> {
    Err(SecretError::Keychain(
        "OS keychain is not supported on this build; use master_key_source = \"file\" or \"env\""
            .to_string(),
    ))
}

/// Load an existing master key without creating one.
pub fn load_existing_master_key(
    source: MasterKeySource,
    data_dir: &Path,
) -> Result<Option<([u8; 32], KeyLocation)>, SecretError> {
    match source {
        MasterKeySource::Env => Ok(load_env_key()?.map(|key| (key, KeyLocation::Env))),
        MasterKeySource::File => {
            let key = read_key_file(data_dir)?;
            Ok(key.map(|key| (key, KeyLocation::File(master_key_file_path(data_dir)))))
        }
        MasterKeySource::Keychain => {
            let Some(encoded) = keychain_get()? else {
                return Ok(None);
            };
            let key = decode_key(&encoded)?;
            Ok(Some((key, KeyLocation::Keychain)))
        }
        MasterKeySource::Auto => {
            if let Some(key) = load_env_key()? {
                return Ok(Some((key, KeyLocation::Env)));
            }
            if let Ok(Some(encoded)) = keychain_get() {
                if let Ok(key) = decode_key(&encoded) {
                    return Ok(Some((key, KeyLocation::Keychain)));
                }
            }
            let key = read_key_file(data_dir)?;
            Ok(key.map(|key| (key, KeyLocation::File(master_key_file_path(data_dir)))))
        }
    }
}

/// Load an existing master key or create a new one for the requested source.
pub fn load_or_create_master_key(
    source: MasterKeySource,
    data_dir: &Path,
) -> Result<([u8; 32], KeyLocation), SecretError> {
    if let Some(existing) = load_existing_master_key(source, data_dir)? {
        return Ok(existing);
    }
    match source {
        MasterKeySource::Env => Err(SecretError::MissingMasterKey(format!(
            "set {MASTER_KEY_ENV} to a base64-encoded 32-byte key"
        ))),
        MasterKeySource::File => {
            let key = random_key_bytes();
            let path = write_key_file(data_dir, &key)?;
            Ok((key, KeyLocation::File(path)))
        }
        MasterKeySource::Keychain => {
            let key = random_key_bytes();
            keychain_set(&encode_key(&key))?;
            Ok((key, KeyLocation::Keychain))
        }
        MasterKeySource::Auto => {
            let key = random_key_bytes();
            if keychain_set(&encode_key(&key)).is_ok() {
                return Ok((key, KeyLocation::Keychain));
            }
            let path = write_key_file(data_dir, &key)?;
            Ok((key, KeyLocation::File(path)))
        }
    }
}

pub fn load_vault(
    source: MasterKeySource,
    data_dir: &Path,
) -> Result<Option<(Vault, KeyLocation)>, SecretError> {
    Ok(load_existing_master_key(source, data_dir)?
        .map(|(key, location)| (Vault::new(key), location)))
}

/// Generate a random high-entropy secret with a recognizable prefix.
pub struct GeneratedSecret {
    pub plaintext: String,
    pub prefix: String,
    pub hash: String,
}

pub fn generate_secret(prefix: &str) -> GeneratedSecret {
    let mut bytes = [0u8; 24];
    OsRng.fill_bytes(&mut bytes);
    let encoded = URL_SAFE_NO_PAD.encode(bytes);
    let plaintext = format!("{prefix}{encoded}");
    let short_prefix: String = plaintext.chars().take(prefix.len() + 6).collect();
    let hash = hash_secret(&plaintext);
    GeneratedSecret {
        plaintext,
        prefix: short_prefix,
        hash,
    }
}

pub fn generate_api_key() -> GeneratedSecret {
    generate_secret("or_live_")
}

pub fn generate_admin_token() -> GeneratedSecret {
    generate_secret("or_admin_")
}

/// Hash a client/admin secret for storage. API keys are high-entropy random values.
pub fn hash_secret(secret: &str) -> String {
    hex::encode(Sha256::digest(secret.as_bytes()))
}

/// Compare two already-hashed secrets without returning early on content mismatch.
pub fn constant_time_eq(left: &str, right: &str) -> bool {
    let left = left.as_bytes();
    let right = right.as_bytes();
    let mut difference = u8::from(left.len() != right.len());
    let length = left.len().max(right.len());
    for index in 0..length {
        let left_byte = left.get(index).copied().unwrap_or(0);
        let right_byte = right.get(index).copied().unwrap_or(0);
        difference |= left_byte ^ right_byte;
    }
    difference == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encrypt_decrypt_roundtrip() {
        let vault = Vault::generate();
        let blob = vault.encrypt("sk-super-secret").expect("encrypt");
        assert_ne!(blob, b"sk-super-secret");
        let plaintext = vault.decrypt(&blob).expect("decrypt");
        assert_eq!(plaintext, "sk-super-secret");
    }

    #[test]
    fn ciphertext_is_randomized() {
        let vault = Vault::generate();
        let a = vault.encrypt("same input").expect("encrypt");
        let b = vault.encrypt("same input").expect("encrypt");
        assert_ne!(a, b);
    }

    #[test]
    fn tampered_ciphertext_is_rejected() {
        let vault = Vault::generate();
        let mut blob = vault.encrypt("secret").expect("encrypt");
        let last = blob.len() - 1;
        blob[last] ^= 0x01;
        assert!(vault.decrypt(&blob).is_err());
    }

    #[test]
    fn wrong_key_is_rejected() {
        let vault = Vault::generate();
        let other = Vault::generate();
        let blob = vault.encrypt("secret").expect("encrypt");
        assert!(other.decrypt(&blob).is_err());
    }

    #[test]
    fn key_base64_roundtrip_and_length_check() {
        let key = random_key_bytes();
        let encoded = encode_key(&key);
        let decoded = decode_key(&encoded).expect("decode");
        assert_eq!(key, decoded);
        assert!(decode_key("not-a-32-byte-key").is_err());
    }

    #[test]
    fn file_key_is_created_and_reloaded() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (key, location) =
            load_or_create_master_key(MasterKeySource::File, dir.path()).expect("create");
        assert!(matches!(location, KeyLocation::File(_)));
        let (loaded, _) =
            load_or_create_master_key(MasterKeySource::File, dir.path()).expect("reload");
        assert_eq!(key, loaded);
    }

    #[test]
    fn generated_secret_has_prefix_and_matches_hash() {
        let generated = generate_api_key();
        assert!(generated.plaintext.starts_with("or_live_"));
        assert!(generated.plaintext.len() > 30);
        assert!(generated.prefix.len() < generated.plaintext.len());
        assert_eq!(generated.hash, hash_secret(&generated.plaintext));
        assert_ne!(generate_api_key().plaintext, generated.plaintext);
    }

    #[test]
    fn constant_time_eq_checks_content_and_length() {
        assert!(constant_time_eq("abcd", "abcd"));
        assert!(!constant_time_eq("abcd", "abce"));
        assert!(!constant_time_eq("abcd", "abc"));
    }
}
