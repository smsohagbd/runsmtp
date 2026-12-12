use aes_gcm::{
    aead::{rand_core::RngCore, Aead, OsRng},
    Aes256Gcm, KeyInit, Nonce,
};
use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use std::path::{Path, PathBuf};

pub fn parse_key(raw: &str) -> Result<[u8; 32]> {
    let raw = raw.trim();
    let raw = raw.strip_prefix("base64:").unwrap_or(raw);
    if raw.is_empty() {
        bail!("encryption key is empty");
    }
    let bytes = match B64.decode(raw) {
        Ok(bytes) => bytes,
        Err(_) => hex::decode(raw).context("encryption key must be base64 or hex")?,
    };
    if bytes.len() != 32 {
        bail!(
            "encryption key must be 32 bytes (got {}); regenerate with `resend-relay gen-key`",
            bytes.len()
        );
    }
    let mut key = [0u8; 32];
    key.copy_from_slice(&bytes);
    Ok(key)
}

pub fn load_or_create_key(explicit: &str, key_file: &Path) -> Result<[u8; 32]> {
    if !explicit.trim().is_empty() {
        return parse_key(explicit);
    }

    if key_file.exists() {
        let raw = std::fs::read_to_string(key_file)
            .with_context(|| format!("reading {}", key_file.display()))?;
        return parse_key(&raw);
    }

    let mut key = [0u8; 32];
    OsRng.fill_bytes(&mut key);
    if let Some(parent) = key_file.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
    }
    std::fs::write(key_file, B64.encode(key))
        .with_context(|| format!("writing {}", key_file.display()))?;
    restrict_permissions(key_file);
    Ok(key)
}

#[cfg(unix)]
fn restrict_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn restrict_permissions(_path: &Path) {}

pub fn default_key_file() -> PathBuf {
    PathBuf::from("relay.key")
}

pub fn encrypt(key: &[u8; 32], plaintext: &str) -> Result<String> {
    let cipher = Aes256Gcm::new_from_slice(key).context("initializing cipher")?;
    let mut nonce_bytes = [0u8; 12];
    OsRng.fill_bytes(&mut nonce_bytes);
    let ciphertext = cipher
        .encrypt(Nonce::from_slice(&nonce_bytes), plaintext.as_bytes())
        .map_err(|_| anyhow::anyhow!("encrypting secret"))?;
    let mut payload = nonce_bytes.to_vec();
    payload.extend(ciphertext);
    Ok(format!("v1:{}", B64.encode(payload)))
}

pub fn decrypt(key: &[u8; 32], encoded: &str) -> Result<String> {
    if encoded.is_empty() {
        return Ok(String::new());
    }
    let raw = encoded.strip_prefix("v1:").unwrap_or(encoded);
    let payload = B64.decode(raw).context("decoding encrypted secret")?;
    if payload.len() < 13 {
        bail!("encrypted secret is malformed");
    }
    let (nonce_bytes, ciphertext) = payload.split_at(12);
    let cipher = Aes256Gcm::new_from_slice(key).context("initializing cipher")?;
    let plaintext = cipher
        .decrypt(Nonce::from_slice(nonce_bytes), ciphertext)
        .map_err(|_| anyhow::anyhow!("decrypting secret failed (wrong encryption key?)"))?;
    String::from_utf8(plaintext).context("decrypted secret is not valid utf-8")
}
