// SPDX-License-Identifier: AGPL-3.0-only
//! One-command update: `mailrust update`.
//!
//! A new version lives on mailrust.com: the program file compressed with gzip, and
//! the release manifest (`latest.json`) with its signature (`latest.json.sig`). The signature
//! is made with our private key, the public one is baked in here: an update cannot be
//! substituted without the key, neither by taking over the site nor the channel.
//!
//! Order: manifest → signature → is the version newer than the current one? → file → size and
//! fingerprint → the new file checks itself (`version`) → takes the place of the
//! old one, the old one stays next to it (`.previous`) → the service restarts
//! → did it come up. If not, the old file goes back and the service restarts again.
//! The database is moved to the new schema by the new version at startup, after taking
//! a copy first (see `store::Store::open`).

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sha2::Digest;

/// Where the latest release manifest is.
const MANIFEST_URL: &str = "https://mailrust.com/download/latest.json";

/// The release signing public key (Ed25519). The private one lives only on
/// the build server.
const PUBLIC_KEY: &str = "48ce9fed4e626fb09b5e496c713d4e87a401e7cacb58767e8ee1c54da5ee1b6c";

/// The release manifest.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Manifest {
    pub version: String,
    #[serde(default)]
    pub date: String,
    pub files: Vec<Asset>,
    #[serde(default)]
    pub notes: String,
    /// What changed, from the release's section of the changelog (from 0.10.0 on).
    #[serde(default)]
    pub changes: Vec<Change>,
    /// The release fixes a security problem: the administrator is told louder.
    #[serde(default)]
    pub security: bool,
}

/// One line of what changed: `new`, `fixed` or `security`, and the words.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Change {
    pub kind: String,
    pub text: String,
}

/// A release file for one kind of machine.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Asset {
    pub target: String,
    pub url: String,
    pub sha256: String,
    pub size: u64,
}

/// Which machine this binary is built for.
pub fn target() -> &'static str {
    if cfg!(target_arch = "x86_64") {
        "linux-x86_64"
    } else if cfg!(target_arch = "aarch64") {
        "linux-aarch64"
    } else {
        "unknown"
    }
}

/// The version as numbers: "1.2.10" is (1, 2, 10). Anything unknown is zeros.
fn numbers(version: &str) -> (u64, u64, u64) {
    let mut parts = version.trim().trim_start_matches('v').split(['.', '-', '+']).map(|part| part.parse::<u64>().unwrap_or(0));
    (parts.next().unwrap_or(0), parts.next().unwrap_or(0), parts.next().unwrap_or(0))
}

/// Whether `candidate` is newer than `current`.
pub fn newer(candidate: &str, current: &str) -> bool {
    numbers(candidate) > numbers(current)
}

/// Is the manifest signed with our key? `signature` is the base64 from `.sig`.
pub fn verify(manifest: &[u8], signature: &str) -> Result<()> {
    use base64::Engine;
    let key = hex::decode(PUBLIC_KEY).context("the release public key is damaged")?;
    let signature = base64::engine::general_purpose::STANDARD
        .decode(signature.trim())
        .map_err(|_| anyhow::anyhow!("the release signature is unreadable"))?;
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, key)
        .verify(manifest, &signature)
        .map_err(|_| anyhow::anyhow!("the release signature does not match — this update is not ours, refusing to install it"))
}

fn client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .user_agent(concat!("mailrust/", env!("CARGO_PKG_VERSION"), " (update)"))
        .connect_timeout(Duration::from_secs(20))
        .build()?)
}

/// The latest release manifest, already checked by its signature.
pub async fn latest() -> Result<Manifest> {
    let url = std::env::var("MAILRUST_UPDATE_URL").ok().filter(|u| !u.trim().is_empty()).unwrap_or_else(|| MANIFEST_URL.to_string());
    let client = client()?;
    let body = client.get(&url).timeout(Duration::from_secs(60)).send().await?.error_for_status()?.bytes().await?;
    let signature = client.get(format!("{url}.sig")).timeout(Duration::from_secs(60)).send().await?.error_for_status()?.text().await?;
    verify(&body, &signature)?;
    serde_json::from_slice(&body).context("the release manifest is unreadable")
}

/// Where the last manifest seen and the time of the last look are kept.
const SEEN: &str = "update_seen";
const LOOKED: &str = "update_looked_at";
/// How often the installation looks for a new release: once a day is enough to hear
/// about a security fix the same day, and is nothing for mailrust.com.
const EVERY: i64 = 24 * 3600;

/// Whether this installation looks for new releases. `MAILRUST_UPDATE_CHECK=0` turns
/// it off, for servers that may not reach the internet.
fn looking() -> bool {
    !cfg!(test) && std::env::var("MAILRUST_UPDATE_CHECK").map(|v| v.trim() != "0").unwrap_or(true)
}

/// Looks for a new release once a day and remembers its manifest (checked by its
/// signature, as for an update). Nothing is downloaded or installed: the administrator
/// is told, and updates with `mailrust update`.
pub async fn look(store: &crate::store::Store) -> Result<()> {
    if !looking() {
        return Ok(());
    }
    let now = chrono::Utc::now().timestamp();
    let last = store.global_setting(LOOKED)?.and_then(|v| v.parse::<i64>().ok()).unwrap_or(0);
    if now - last < EVERY {
        return Ok(());
    }
    // The time goes first: a release server that does not answer is asked again
    // tomorrow, not on every pass.
    store.set_global_setting(LOOKED, Some(&now.to_string()))?;
    let manifest = latest().await?;
    store.set_global_setting(SEEN, Some(&serde_json::to_string(&manifest)?))?;
    Ok(())
}

/// The release the administrator should install: the one seen last, if it is newer
/// than this program.
pub fn waiting(store: &crate::store::Store) -> Option<Manifest> {
    let manifest: Manifest = serde_json::from_str(&store.global_setting(SEEN).ok()??).ok()?;
    newer(&manifest.version, env!("CARGO_PKG_VERSION")).then_some(manifest)
}

/// The version that ran last time, and the release each person has not been told about yet.
const RUNNING: &str = "running_version";
const NEWS: &str = "news_version";

/// Called once at start. When the program is newer than the one that ran before, every
/// active person gets a one-time "updated to X" note in the app. A fresh installation and
/// a rollback tell nobody anything.
pub fn note_start(store: &crate::store::Store) -> Result<()> {
    let current = env!("CARGO_PKG_VERSION");
    let before = store.global_setting(RUNNING)?;
    if before.as_deref() == Some(current) {
        return Ok(());
    }
    // An installation older than this note has no version stored: if it already has
    // people, it is an update, not a fresh start.
    let updated = match before.as_deref() {
        Some(old) => newer(current, old),
        None => store.count_users()? > 0,
    };
    if updated {
        for user in store.list_users()?.into_iter().filter(|u| u.is_active) {
            store.set_user_setting(user.id, NEWS, Some(current))?;
        }
    }
    store.set_global_setting(RUNNING, Some(current))
}

/// The version to tell this person about. It stays until the page confirms the note was
/// shown (`news_seen`): the first load of a page is not always the one the person sees,
/// a new browser reloads at once to send its time zone.
pub fn news_for(store: &crate::store::Store, user_id: i64) -> Option<String> {
    let pending = store.user_setting(user_id, NEWS).ok()??;
    if pending == env!("CARGO_PKG_VERSION") {
        return Some(pending);
    }
    // A note about a version that no longer runs (a rollback since) is dropped.
    news_seen(store, user_id);
    None
}

/// The person has seen the note: it is not shown again.
pub fn news_seen(store: &crate::store::Store, user_id: i64) {
    if let Err(e) = store.set_user_setting(user_id, NEWS, None) {
        tracing::warn!("update note of user {user_id} not cleared: {e:#}");
    }
}

/// `mailrust update [--check]`.
pub async fn run(check_only: bool) -> Result<()> {
    let current = env!("CARGO_PKG_VERSION");
    let manifest = latest().await?;
    if !newer(&manifest.version, current) {
        println!("already up to date: {current}");
        return Ok(());
    }
    println!(
        "new version available: {}{} (installed: {current}){}",
        manifest.version,
        if manifest.date.is_empty() { String::new() } else { format!(" of {}", manifest.date) },
        if manifest.notes.is_empty() { String::new() } else { format!(" — what's new: {}", manifest.notes) }
    );
    if check_only {
        return Ok(());
    }
    let asset = manifest
        .files
        .iter()
        .find(|asset| asset.target == target())
        .ok_or_else(|| anyhow::anyhow!("release {} has no file for this machine ({})", manifest.version, target()))?;

    let exe = std::env::current_exe().context("cannot find where the program is installed")?;
    let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
    let fresh = sibling(&exe, "new");
    download(asset, &fresh).await?;

    // The new file first names its own version: a broken one will not take the place.
    let said = std::process::Command::new(&fresh).arg("version").output().context("the new version does not start")?;
    let said = String::from_utf8_lossy(&said.stdout);
    if !said.contains(&manifest.version) {
        std::fs::remove_file(&fresh).ok();
        anyhow::bail!("the new version reports something else: \"{}\"", said.trim());
    }

    let previous = sibling(&exe, "previous");
    std::fs::rename(&exe, &previous).with_context(|| format!("cannot move the current version to {}", previous.display()))?;
    if let Err(e) = std::fs::rename(&fresh, &exe) {
        std::fs::rename(&previous, &exe).ok();
        return Err(e).with_context(|| format!("cannot put the new version in place: {}", exe.display()));
    }
    println!("new version installed: {}; the previous one is kept as {}", exe.display(), previous.display());

    let unit = std::env::var("MAILRUST_SERVICE").ok().filter(|u| !u.trim().is_empty()).unwrap_or_else(|| "mailrust".into());
    if !service_exists(&unit) {
        println!("there is no {unit} service — restart the program yourself");
        return Ok(());
    }
    if restart_and_wait(&unit) {
        println!("the {unit} service restarted and is running {}", manifest.version);
        return Ok(());
    }

    // Did not come up: the old file goes back.
    std::fs::rename(&exe, &fresh).ok();
    std::fs::rename(&previous, &exe).with_context(|| "cannot put the previous version back")?;
    let back = restart_and_wait(&unit);
    anyhow::bail!(
        "the new version {} did not start — put back the previous one ({current}){}. Log: journalctl -u {unit} -n 100. \
         If the database was already moved to the new schema, the previous version will not open it: \
         a copy made before the move is in the backups folder next to the database.",
        manifest.version,
        if back { ", it is running" } else { ", but it did not start either" }
    )
}

/// A file next to the program: `mailrust.new`, `mailrust.previous`.
fn sibling(exe: &Path, suffix: &str) -> PathBuf {
    let mut name = exe.file_name().map(|n| n.to_os_string()).unwrap_or_default();
    name.push(format!(".{suffix}"));
    exe.with_file_name(name)
}

/// Downloads a release file, checks size and fingerprint and unpacks it
/// next to the program.
async fn download(asset: &Asset, to: &Path) -> Result<()> {
    let mut response = client()?.get(&asset.url).timeout(Duration::from_secs(600)).send().await?.error_for_status()?;
    let mut packed = Vec::with_capacity(asset.size as usize);
    while let Some(chunk) = response.chunk().await? {
        packed.extend_from_slice(&chunk);
        anyhow::ensure!(packed.len() as u64 <= asset.size, "the release file is larger than announced");
    }
    anyhow::ensure!(packed.len() as u64 == asset.size, "the release file did not download completely ({} of {})", packed.len(), asset.size);
    let digest = hex::encode(sha2::Sha256::digest(&packed));
    anyhow::ensure!(digest.eq_ignore_ascii_case(asset.sha256.trim()), "the release file checksum does not match");

    let mut binary = Vec::new();
    std::io::Read::read_to_end(&mut flate2::read::GzDecoder::new(&packed[..]), &mut binary).context("the release file does not unpack")?;
    std::fs::write(to, &binary).with_context(|| format!("cannot write {}", to.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(to, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

fn service_exists(unit: &str) -> bool {
    std::process::Command::new("systemctl")
        .args(["cat", unit])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// Restarts the service and checks whether it is alive a few seconds later:
/// one that fell at once and is restarted by systemd in a loop is not "alive".
fn restart_and_wait(unit: &str) -> bool {
    let restarted = std::process::Command::new("systemctl").args(["restart", unit]).status().is_ok_and(|s| s.success());
    if !restarted {
        return false;
    }
    let active = || {
        std::process::Command::new("systemctl").args(["is-active", "--quiet", unit]).status().is_ok_and(|s| s.success())
    };
    let restarts = || -> Option<u64> {
        let out = std::process::Command::new("systemctl").args(["show", unit, "-p", "NRestarts", "--value"]).output().ok()?;
        String::from_utf8_lossy(&out.stdout).trim().parse().ok()
    };
    let before = restarts();
    std::thread::sleep(Duration::from_secs(8));
    active() && restarts() == before
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Both directions of the manifest must keep working: an installation of 0.9.0 reads
    /// the new manifest (unknown fields are skipped), and this one reads the 0.9.0 one.
    /// A fresh installation is quiet; an update tells each active person once; the same
    /// version starting again tells nobody.
    #[test]
    fn people_hear_about_an_update_once() {
        use crate::store::models::Role;
        let store = crate::store::Store::open_in_memory().unwrap();
        note_start(&store).unwrap();
        let derek = store.create_user("derek", "long-enough-pass", Role::Admin).unwrap();
        assert_eq!(news_for(&store, derek), None);

        store.set_global_setting(RUNNING, Some("0.0.1")).unwrap();
        note_start(&store).unwrap();
        assert_eq!(news_for(&store, derek).as_deref(), Some(env!("CARGO_PKG_VERSION")));
        // Until the page says it was shown, it stays.
        assert_eq!(news_for(&store, derek).as_deref(), Some(env!("CARGO_PKG_VERSION")));
        news_seen(&store, derek);
        assert_eq!(news_for(&store, derek), None);

        note_start(&store).unwrap();
        assert_eq!(news_for(&store, derek), None);

        // A rollback: the program is older than the one that ran.
        store.set_global_setting(RUNNING, Some("999.0.0")).unwrap();
        note_start(&store).unwrap();
        assert_eq!(news_for(&store, derek), None);

        // A note left about another version is dropped, not shown.
        store.set_user_setting(derek, NEWS, Some("0.0.1")).unwrap();
        assert_eq!(news_for(&store, derek), None);
        assert_eq!(store.user_setting(derek, NEWS).unwrap(), None);
    }

    #[test]
    fn old_and_new_manifests_both_read() {
        let old = r#"{"version":"0.9.0","date":"2026-10-17","commit":"7119efd","schema":64,
            "files":[{"target":"linux-x86_64","url":"https://mailrust.com/download/0.9.0/m.gz","sha256":"00","size":1}],
            "notes":"https://mailrust.com/changelog"}"#;
        let manifest: Manifest = serde_json::from_str(old).unwrap();
        assert!(manifest.changes.is_empty() && !manifest.security);

        let new = r#"{"version":"0.10.0","date":"2026-12-20","files":[],"notes":"",
            "changes":[{"kind":"new","text":"Open source"},{"kind":"security","text":"A fix"}],"security":true}"#;
        let manifest: Manifest = serde_json::from_str(new).unwrap();
        assert_eq!(manifest.changes.len(), 2);
        assert!(manifest.security && newer(&manifest.version, "0.9.0") && !newer("0.9.0", &manifest.version));
    }

    #[test]
    fn versions_compare_as_numbers() {
        assert!(newer("1.0.10", "1.0.9") && newer("1.1.0", "1.0.99") && newer("2.0.0", "1.9.9") && newer("v1.2.0", "1.1.0"));
        assert!(!newer("1.0.0", "1.0.0") && !newer("0.9.9", "1.0.0") && !newer("garbage", "0.1.0"));
    }

    #[test]
    fn a_signature_by_another_key_does_not_pass() {
        let body = br#"{"version":"9.9.9","files":[]}"#;
        assert!(verify(body, "AAAA").is_err());
        assert!(verify(body, &"A".repeat(88)).is_err(), "64 zero bytes are not our signature");
        assert!(verify(body, "not base64").is_err());
    }

    #[test]
    fn files_next_to_the_program() {
        assert_eq!(sibling(Path::new("/usr/local/bin/mailrust"), "new"), PathBuf::from("/usr/local/bin/mailrust.new"));
        assert_eq!(sibling(Path::new("/usr/local/bin/mailrust"), "previous"), PathBuf::from("/usr/local/bin/mailrust.previous"));
    }
}
