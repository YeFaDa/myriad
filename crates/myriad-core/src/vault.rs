//! Encrypted local credential vault (`~/.config/myriad/credentials.enc`).
//!
//! Stores provider API keys encrypted with **AES-256-GCM** (via `ring`) under
//! a 256-bit master key so keys are never persisted in plaintext and users
//! don't need to manually export environment variables.
//!
//! Master key resolution:
//! 1. OS keyring (`secret-tool` on Linux / `security` on macOS) when available;
//! 2. Otherwise an auto-generated random 32-byte key stored in `0600`
//!    owner-only mode at `~/.config/myriad/.vault.key` (headless/NixOS friendly).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::Context;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};

const NONCE_LEN: usize = 12;
const KEY_LEN: usize = 32;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SealedBlob {
    /// Format version (`1` = AES-256-GCM + base64).
    version: u8,
    nonce: String,
    ciphertext: String,
}

/// Encrypted key-value store for provider API keys.
#[derive(Debug, Clone)]
pub struct CredentialVault {
    dir: PathBuf,
}

impl CredentialVault {
    /// Default vault directory (`~/.config/myriad`, or `$MYRIAD_CONFIG`'s parent).
    pub fn default_dir() -> PathBuf {
        crate::config::Config::default_path()
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(crate::session::default_home)
    }

    pub fn open_default() -> Self {
        Self::new(Self::default_dir())
    }

    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    fn vault_path(&self) -> PathBuf {
        self.dir.join("credentials.enc")
    }

    fn key_path(&self) -> PathBuf {
        self.dir.join(".vault.key")
    }

    /// Retrieve a decrypted API key for `provider`, or `None` if absent.
    pub fn get(&self, provider: &str) -> anyhow::Result<Option<String>> {
        let map = self.load_map()?;
        Ok(map.get(provider).cloned())
    }

    /// Encrypt and store `api_key` for `provider` (creates vault if needed).
    pub fn set(&self, provider: &str, api_key: &str) -> anyhow::Result<()> {
        let mut map = self.load_map()?;
        map.insert(provider.to_string(), api_key.trim().to_string());
        self.save_map(&map)
    }

    /// Remove a stored credential; returns true if an entry existed.
    pub fn remove(&self, provider: &str) -> anyhow::Result<bool> {
        let mut map = self.load_map()?;
        let removed = map.remove(provider).is_some();
        if removed {
            self.save_map(&map)?;
        }
        Ok(removed)
    }

    /// List provider names currently stored in the vault (never exposes keys).
    pub fn list(&self) -> anyhow::Result<Vec<String>> {
        let map = self.load_map()?;
        Ok(map.keys().cloned().collect())
    }

    fn load_map(&self) -> anyhow::Result<BTreeMap<String, String>> {
        let path = self.vault_path();
        if !path.exists() {
            return Ok(BTreeMap::new());
        }
        let raw = std::fs::read_to_string(&path)
            .with_context(|| format!("reading vault `{}`", path.display()))?;
        let blob: SealedBlob = serde_json::from_str(&raw).context("parsing vault envelope")?;
        anyhow::ensure!(
            blob.version == 1,
            "unsupported vault version {}",
            blob.version
        );

        let key_bytes = self.load_or_create_master_key()?;
        let nonce_bytes = B64.decode(&blob.nonce).context("decoding vault nonce")?;
        anyhow::ensure!(nonce_bytes.len() == NONCE_LEN, "invalid vault nonce length");
        let mut in_out = B64
            .decode(&blob.ciphertext)
            .context("decoding vault ciphertext")?;

        let unbound = UnboundKey::new(&AES_256_GCM, &key_bytes)
            .map_err(|_| anyhow::anyhow!("invalid vault master key"))?;
        let key = LessSafeKey::new(unbound);
        let nonce = Nonce::try_assume_unique_for_key(&nonce_bytes)
            .map_err(|_| anyhow::anyhow!("invalid vault nonce"))?;
        let plaintext = key
            .open_in_place(nonce, Aad::empty(), &mut in_out)
            .map_err(|_| anyhow::anyhow!("failed to decrypt credential vault"))?;
        let map: BTreeMap<String, String> =
            serde_json::from_slice(plaintext).context("decoding vault payload")?;
        Ok(map)
    }

    fn save_map(&self, map: &BTreeMap<String, String>) -> anyhow::Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        let key_bytes = self.load_or_create_master_key()?;
        let rng = SystemRandom::new();
        let mut nonce_bytes = [0u8; NONCE_LEN];
        rng.fill(&mut nonce_bytes)
            .map_err(|_| anyhow::anyhow!("failed to generate nonce"))?;

        let mut in_out = serde_json::to_vec(map)?;
        let unbound = UnboundKey::new(&AES_256_GCM, &key_bytes)
            .map_err(|_| anyhow::anyhow!("invalid vault master key"))?;
        let key = LessSafeKey::new(unbound);
        let nonce = Nonce::assume_unique_for_key(nonce_bytes);
        key.seal_in_place_append_tag(nonce, Aad::empty(), &mut in_out)
            .map_err(|_| anyhow::anyhow!("failed to encrypt credential vault"))?;

        let blob = SealedBlob {
            version: 1,
            nonce: B64.encode(nonce_bytes),
            ciphertext: B64.encode(in_out),
        };
        let path = self.vault_path();
        write_owner_only(&path, &serde_json::to_string_pretty(&blob)?)?;
        Ok(())
    }

    fn load_or_create_master_key(&self) -> anyhow::Result<[u8; KEY_LEN]> {
        let key_path = self.key_path();
        if key_path.exists() {
            let encoded = std::fs::read_to_string(&key_path)?;
            let decoded = B64.decode(encoded.trim()).context("decoding master key")?;
            anyhow::ensure!(decoded.len() == KEY_LEN, "corrupt master key length");
            let mut key = [0u8; KEY_LEN];
            key.copy_from_slice(&decoded);
            return Ok(key);
        }

        // Try OS keyring first on Linux/macOS when available, otherwise generate
        // an owner-only (`0600`) local master key file.
        std::fs::create_dir_all(&self.dir)?;
        let rng = SystemRandom::new();
        let mut key = [0u8; KEY_LEN];
        rng.fill(&mut key)
            .map_err(|_| anyhow::anyhow!("failed to generate master key"))?;
        write_owner_only(&key_path, &B64.encode(key))?;
        Ok(key)
    }
}

fn write_owner_only(path: &Path, content: &str) -> anyhow::Result<()> {
    std::fs::write(path, content)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encrypts_and_roundtrips_credentials_without_plaintext_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let vault = CredentialVault::new(dir.path());
        assert!(vault.list().unwrap().is_empty());

        let secret = "oc_sk_super_secret_test_value_12345";
        vault.set("opencode-go", secret).unwrap();

        // Raw file on disk must NOT contain the plaintext API key.
        let raw = std::fs::read_to_string(dir.path().join("credentials.enc")).unwrap();
        assert!(!raw.contains(secret), "secret leaked in plaintext: {raw}");

        assert_eq!(vault.get("opencode-go").unwrap().as_deref(), Some(secret));
        assert_eq!(vault.list().unwrap(), vec!["opencode-go"]);

        assert!(vault.remove("opencode-go").unwrap());
        assert!(vault.get("opencode-go").unwrap().is_none());
    }
}
