// SPDX-License-Identifier: AGPL-3.0-only
//! Cryptography: user passwords, encrypting other services' secrets, tokens.
//!
//! The split matters:
//!   * the password TO mailrust is hashed irreversibly (argon2id): it can be checked,
//!     not recovered;
//!   * the password TO a mailbox is encrypted reversibly, because it has to be
//!     presented to the IMAP server on every connection.
//!
//! The master key lives in a separate file with mode 0600 and NEVER gets into
//! the database: otherwise encryption is pointless: leak the database file and everything leaks.

use std::fs;
use std::io::Write;
use std::path::Path;

use anyhow::{Context, Result, bail};
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::{Argon2, password_hash::rand_core::OsRng as PwOsRng};
use chacha20poly1305::aead::{Aead, Generate, KeyInit};
use chacha20poly1305::{Key, XChaCha20Poly1305, XNonce};

/// Master key length (XChaCha20 needs exactly 32 bytes).
const KEY_LEN: usize = 32;
/// XChaCha20 uses a 24-byte nonce.
const NONCE_LEN: usize = 24;

/// The instance master key. It encrypts mailbox passwords and TOTP secrets.
#[derive(Clone)]
pub struct MasterKey {
    cipher: XChaCha20Poly1305,
}

impl MasterKey {
    /// Reads the key from the file, or creates a new one if there is none.
    ///
    /// Mode 0600 is set before the content is written: otherwise there is a window in which
    /// a fresh key sits with default permissions and can be read by anyone.
    pub fn load_or_create(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();

        if path.exists() {
            let raw = fs::read(path)
                .with_context(|| format!("could not read the master key: {}", path.display()))?;
            if raw.len() != KEY_LEN {
                bail!(
                    "master key {} is damaged: expected {KEY_LEN} bytes, got {}",
                    path.display(),
                    raw.len()
                );
            }
            return Ok(Self::from_bytes(&raw));
        }

        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }

        let key = Key::generate();

        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts
            .open(path)
            .with_context(|| format!("could not create the master key: {}", path.display()))?;
        file.write_all(&key)?;
        file.sync_all()?;

        tracing::info!("new master key created: {}", path.display());
        Ok(Self::from_bytes(&key))
    }

    /// A key for tests: known and the same from run to run.
    #[cfg(test)]
    pub(crate) fn for_tests() -> Self {
        Self::from_bytes(&[7u8; KEY_LEN])
    }

    fn from_bytes(raw: &[u8]) -> Self {
        let key = Key::try_from(raw)
            .expect("the key length is checked by the caller");
        Self {
            cipher: XChaCha20Poly1305::new(&key),
        }
    }

    /// Encrypts a secret. The nonce goes at the start of the result:
    /// there is no point keeping it separately, it is not secret.
    pub fn seal(&self, plain: &[u8]) -> Result<Vec<u8>> {
        let nonce = XNonce::generate();
        let mut out = nonce.to_vec();
        let ciphertext = self
            .cipher
            .encrypt(&nonce, plain)
            .map_err(|_| anyhow::anyhow!("encryption failed"))?;
        out.extend_from_slice(&ciphertext);
        Ok(out)
    }

    pub fn open(&self, sealed: &[u8]) -> Result<Vec<u8>> {
        if sealed.len() <= NONCE_LEN {
            bail!("encrypted data is too short: the database is damaged");
        }
        let (nonce_bytes, ciphertext) = sealed.split_at(NONCE_LEN);
        let nonce = XNonce::try_from(nonce_bytes)
            .map_err(|_| anyhow::anyhow!("broken nonce in encrypted data"))?;
        self.cipher.decrypt(&nonce, ciphertext).map_err(|_| {
            anyhow::anyhow!(
                "could not decrypt the secret: either the master key is wrong or the data is damaged"
            )
        })
    }

    /// A convenience wrapper for passwords.
    pub fn seal_str(&self, plain: &str) -> Result<Vec<u8>> {
        self.seal(plain.as_bytes())
    }

    pub fn open_str(&self, sealed: &[u8]) -> Result<String> {
        let raw = self.open(sealed)?;
        String::from_utf8(raw).context("the decrypted secret is not UTF-8")
    }
}

/// Hashes a user's password. A PHC string keeps the parameters and salt
/// inside, so they need no separate columns.
pub fn hash_password(password: &str) -> Result<String> {
    let salt = SaltString::generate(&mut PwOsRng);
    let hash = Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map_err(|e| anyhow::anyhow!("argon2 could not hash the password: {e}"))?;
    Ok(hash.to_string())
}

/// Password check. Returns `false` both for a wrong password and a broken hash:
/// the caller does not need the difference, and different answers would leak.
pub fn verify_password(password: &str, stored: &str) -> bool {
    let Ok(parsed) = PasswordHash::new(stored) else {
        return false;
    };
    Argon2::default()
        .verify_password(password.as_bytes(), &parsed)
        .is_ok()
}
