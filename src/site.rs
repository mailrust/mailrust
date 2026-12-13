// SPDX-License-Identifier: AGPL-3.0-only
//! The installation's address and its first launch.
//!
//! The client is installed by its owner, and every installation has its own address. Unsubscribe
//! links, open counters and meeting booking pages lead to it, and access keys are
//! bound to it. A default address of "mailrust.com" would mean
//! that unsubscribing from another company's email comes to us, so the address is
//! an installation setting: it is named at first launch, changed by
//! the administrator, and the `MAILRUST_PUBLIC_URL` environment variable overrides
//! both (that is how the test stand and those who install without a browser set it).
//!
//! First launch. While the installation has no people, nobody can sign in, and
//! the first administrator is created by whoever holds the first-launch key.
//! It lies next to the database (`setup-token`) and is printed to the server log.
//! Without the key, the first-launch page would be opened by the first person to find the address
//! of a new installation, and that person would become its owner.

use std::path::{Path, PathBuf};
use std::sync::RwLock;

use anyhow::{Context, Result};

use crate::store::Store;

/// The setting's key in the database.
const KEY: &str = "public_url";

/// The address installations lived with before it became a setting.
/// It is written once as the address of an installation that already has people but no
/// address: earlier it was filled in automatically.
const LEGACY: &str = "https://mailrust.com";

/// The file with the first-launch key, next to the database.
const TOKEN_FILE: &str = "setup-token";

static BASE: RwLock<String> = RwLock::new(String::new());

/// Where the address comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// The environment variable: it cannot be changed from the interface.
    Env,
    /// The installation setting.
    Setting,
    /// No address yet: the installation has not been launched.
    None,
}

/// The address from the environment, if it is set and valid.
fn env_base() -> Option<String> {
    std::env::var("MAILRUST_PUBLIC_URL").ok().and_then(|url| clean(&url).ok())
}

/// Finds out the installation's address at startup.
pub fn init(store: &Store) -> Result<()> {
    let base = match env_base() {
        Some(url) => url,
        None => match store.global_setting(KEY)?.filter(|url| !url.is_empty()) {
            Some(url) => url,
            None if store.count_users()? > 0 => {
                store.set_global_setting(KEY, Some(LEGACY))?;
                tracing::info!("installation address saved as a setting: {LEGACY}");
                LEGACY.to_string()
            }
            None => String::new(),
        },
    };
    remember(base);
    Ok(())
}

fn remember(base: String) {
    match BASE.write() {
        Ok(mut held) => *held = base,
        Err(poisoned) => *poisoned.into_inner() = base,
    }
}

/// The address at which the installation is seen from outside, without a trailing slash.
///
/// Before the first launch there is no address, and no emails that need it either: there
/// is nobody to send them. In tests the address is the old one, `mailrust.com`: emails and
/// the links in them are checked with it.
pub fn base() -> String {
    let held = match BASE.read() {
        Ok(held) => held.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    };
    if held.is_empty() && cfg!(test) {
        return LEGACY.to_string();
    }
    held
}

/// Where the current address comes from.
pub fn source(store: &Store) -> Source {
    if env_base().is_some() {
        Source::Env
    } else if store.global_setting(KEY).ok().flatten().is_some_and(|url| !url.is_empty()) {
        Source::Setting
    } else {
        Source::None
    }
}

/// Changes the installation's address. Returns it in the form it was written.
/// The address from the environment wins: the setting is written but takes no effect
/// while the variable is set.
pub fn set(store: &Store, raw: &str) -> Result<String> {
    let url = save(store, raw)?;
    if env_base().is_none() {
        remember(url.clone());
    }
    Ok(url)
}

/// Writes the address to the setting without touching the address in memory.
fn save(store: &Store, raw: &str) -> Result<String> {
    let url = clean(raw)?;
    store.set_global_setting(KEY, Some(&url))?;
    Ok(url)
}

/// Brings the address to the form `https://name[:port]`: only the scheme, name and port.
/// A path is not allowed: the client answers from the site root, and the link
/// `https://example.com/mail/u/…` would lead past it.
pub fn clean(raw: &str) -> Result<String> {
    let raw = raw.trim().trim_end_matches('/');
    let (scheme, rest) = raw.split_once("://").ok_or_else(|| wrong())?;
    let scheme = scheme.to_ascii_lowercase();
    anyhow::ensure!(scheme == "https" || scheme == "http", wrong());
    anyhow::ensure!(!rest.is_empty() && !rest.contains(['/', '?', '#', '@', ' ', '\\']), wrong());
    let (host, port) = match rest.rsplit_once(':') {
        // IPv6 in brackets: the colons inside are not a port.
        Some((host, port)) if !port.contains(']') => (host, Some(port)),
        _ => (rest, None),
    };
    anyhow::ensure!(!host.is_empty(), wrong());
    anyhow::ensure!(
        host.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '[' | ']' | ':')),
        wrong()
    );
    if let Some(port) = port {
        anyhow::ensure!(port.parse::<u16>().is_ok_and(|port| port > 0), wrong());
    }
    Ok(format!("{scheme}://{}", rest.to_ascii_lowercase()))
}

fn wrong() -> anyhow::Error {
    anyhow::Error::new(crate::i18n::told("told_public_url_wrong"))
}

// ── First launch ────────────────────────────────────────────────────────

fn token_path(data_dir: &Path) -> PathBuf {
    data_dir.join(TOKEN_FILE)
}

/// The first-launch key: the existing one if there is one, otherwise a new one.
/// Only the server itself reads the file.
pub fn setup_token(data_dir: &Path) -> Result<String> {
    let path = token_path(data_dir);
    if let Ok(found) = std::fs::read_to_string(&path) {
        let found = found.trim().to_string();
        if found.len() == 32 && found.chars().all(|c| c.is_ascii_hexdigit()) {
            return Ok(found);
        }
    }
    let mut raw = [0u8; 16];
    getrandom::fill(&mut raw).map_err(|e| anyhow::anyhow!("no randomness: {e}"))?;
    let token = hex::encode(raw);
    write_private(&path, &token).with_context(|| format!("cannot write {}", path.display()))?;
    Ok(token)
}

#[cfg(unix)]
fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path)?;
    file.write_all(text.as_bytes())
}

#[cfg(not(unix))]
fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    std::fs::write(path, text)
}

/// Whether this is the key. The comparison takes the same time whether the first
/// character matches or all of them: the key cannot be guessed by response time.
pub fn token_ok(data_dir: &Path, given: &str) -> bool {
    let Ok(held) = std::fs::read_to_string(token_path(data_dir)) else {
        return false;
    };
    let (held, given) = (held.trim().as_bytes(), given.trim().as_bytes());
    if held.len() != 32 || held.len() != given.len() {
        return false;
    }
    held.iter().zip(given).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0
}

/// First launch is done: the key is no longer needed.
pub fn setup_done(data_dir: &Path) {
    let path = token_path(data_dir);
    if path.exists() {
        if let Err(e) = std::fs::remove_file(&path) {
            tracing::warn!("first-run token not removed: {e}");
        }
    }
}

/// The link to the first launch. With no address yet it is `fallback`: the one
/// the client listens on (`https://name` with its own HTTPS, otherwise
/// `http://address:port`: it will be opened by that from this same machine).
pub fn setup_link(data_dir: &Path, fallback: &str) -> Result<String> {
    let token = setup_token(data_dir)?;
    let base = base();
    let base = if base.is_empty() { fallback.trim_end_matches('/').to_string() } else { base };
    Ok(format!("{base}/setup?token={token}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_is_reduced_to_scheme_name_and_port() {
        assert_eq!(clean(" https://Mail.Example.COM/ ").unwrap(), "https://mail.example.com");
        assert_eq!(clean("http://127.0.0.1:8420").unwrap(), "http://127.0.0.1:8420");
        assert_eq!(clean("HTTPS://[2001:db8::1]:8443").unwrap(), "https://[2001:db8::1]:8443");
        for wrong in ["mail.example.com", "ftp://example.com", "https://", "https://example.com/mail", "https://example.com?x=1",
                      "https://user@example.com", "https://example.com:0", "https://example.com:99999", "https://exa mple.com",
                      "javascript://example.com", "https://bücher.example"] {
            assert!(clean(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn the_first_launch_key_stays_the_same_until_removed() {
        let dir = std::env::temp_dir().join(format!("mailrust-site-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let token = setup_token(&dir).unwrap();
        assert_eq!(token.len(), 32);
        assert_eq!(setup_token(&dir).unwrap(), token, "a second server start gives the same key");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join(TOKEN_FILE)).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "only the server reads the key");
        }
        assert!(token_ok(&dir, &token) && token_ok(&dir, &format!(" {token}\n")));
        assert!(!token_ok(&dir, "") && !token_ok(&dir, &token[..31]) && !token_ok(&dir, &"0".repeat(32)));
        setup_done(&dir);
        assert!(!token_ok(&dir, &token), "after the first launch the key opens nothing");
        let link = setup_link(&dir, "http://127.0.0.1:8420").unwrap();
        assert!(link.ends_with(&format!("/setup?token={}", setup_token(&dir).unwrap())) && link.starts_with("https://mailrust.com/setup"), "{link}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn an_old_installation_gets_the_old_address_a_new_one_waits_for_first_launch() {
        let store = Store::open_in_memory().unwrap();
        // No people: no address, and the setting does not appear.
        init(&store).unwrap();
        assert_eq!(store.global_setting(KEY).unwrap(), None);
        assert_eq!(source(&store), if env_base().is_some() { Source::Env } else { Source::None });
        // There are people but no address: an old installation, it gets the old address.
        store.create_user("admin", "long-enough-pass", crate::store::models::Role::Admin).unwrap();
        init(&store).unwrap();
        assert_eq!(store.global_setting(KEY).unwrap().as_deref(), Some(LEGACY));
        // The address in memory is shared by all tests: only the setting changes here.
        assert_eq!(save(&store, "https://Mail.Example.com/").unwrap(), "https://mail.example.com");
        assert_eq!(store.global_setting(KEY).unwrap().as_deref(), Some("https://mail.example.com"));
        assert!(save(&store, "mail.example.com").is_err());
        assert_eq!(store.global_setting(KEY).unwrap().as_deref(), Some("https://mail.example.com"), "a wrong address does not touch the setting");
    }
}
