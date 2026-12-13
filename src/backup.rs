// SPDX-License-Identifier: AGPL-3.0-only
//! Database backups.
//!
//! One file holds everything that cannot be restored from anywhere: mailbox
//! passwords, secret PGP keys, the second factor, snippets, campaigns,
//! the calendar. Emails survive a loss, they are on the mail server, but
//! nobody can restore the keys: without them encrypted mail becomes
//! unreadable forever.
//!
//! The copy is taken by the database itself, not by copying the file: the database
//! writes to two files at once, and a copy taken in the middle of a write turns out
//! broken exactly when it is needed.
//!
//! Every copy is opened and checked right away. A copy nobody ever
//! opened is not a copy but an assumption.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// How many copies we keep.
///
/// Seven is a week: enough time to notice something broke and
/// go back to the day when it was still fine. Keeping more makes no sense:
/// week-old damaged data has spread into fresh copies
/// anyway.
const KEEP: usize = 7;

/// How often a copy is taken.
const EVERY: i64 = 24 * 3600;

pub fn dir(data_dir: &Path) -> PathBuf {
    data_dir.join("backups")
}

/// Whether it is time for the next copy.
pub fn due(data_dir: &Path) -> bool {
    let Ok(list) = list(data_dir) else {
        return true;
    };

    match list.first() {
        Some((_, made_at, _)) => chrono::Utc::now().timestamp() - made_at >= EVERY,
        None => true,
    }
}

/// Takes a copy and checks it.
///
/// Returns the path and size. A broken copy is deleted at once: a file
/// that cannot be opened is worse than no file: it creates confidence
/// that a copy exists.
pub fn make(db_path: &Path, data_dir: &Path) -> Result<(PathBuf, u64)> {
    let dir = dir(data_dir);
    std::fs::create_dir_all(&dir).context("could not create the backups folder")?;

    let stamp = chrono::Local::now().format("%Y-%m-%d-%H%M");
    let path = dir.join(format!("mailrust-{stamp}.db"));

    if path.exists() {
        std::fs::remove_file(&path).ok();
    }

    {
        let conn = rusqlite::Connection::open(db_path).context("could not open the database")?;
        // `VACUUM INTO` takes a consistent snapshot right from the running
        // database: copying the file by hand would catch it in the middle of a write.
        conn.execute("VACUUM INTO ?1", [path.to_string_lossy()])
            .context("could not take a database copy")?;
    }

    let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);

    if let Err(e) = verify(&path) {
        std::fs::remove_file(&path).ok();
        return Err(e.context("the copy failed its check and was deleted"));
    }

    sweep(data_dir);

    tracing::info!("database backup: {} ({} bytes)", path.display(), size);
    Ok((path, size))
}

/// Opens a copy and looks inside.
///
/// We check not only page integrity but that the data is there:
/// a formally intact but empty database is a loss too.
fn verify(path: &Path) -> Result<()> {
    let conn = rusqlite::Connection::open(path).context("the copy does not open")?;

    let check: String = conn
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .context("the copy cannot be checked")?;
    anyhow::ensure!(check == "ok", "the copy is damaged: {check}");

    let users: i64 = conn
        .query_row("SELECT count(*) FROM users", [], |row| row.get(0))
        .context("the copy has no users table")?;
    anyhow::ensure!(users > 0, crate::i18n::told("told_backup_empty"));

    Ok(())
}

/// Copies: path, time, size. Newest first.
pub fn list(data_dir: &Path) -> Result<Vec<(PathBuf, i64, u64)>> {
    let dir = dir(data_dir);
    if !dir.exists() {
        return Ok(Vec::new());
    }

    let mut out = Vec::new();

    for entry in std::fs::read_dir(&dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("db") {
            continue;
        }

        let meta = entry.metadata()?;
        let made_at = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);

        out.push((path, made_at, meta.len()));
    }

    out.sort_by(|a, b| b.1.cmp(&a.1));
    Ok(out)
}

/// Removes extra copies, keeping the latest.
fn sweep(data_dir: &Path) {
    let Ok(list) = list(data_dir) else { return };

    for (path, _, _) in list.into_iter().skip(KEEP) {
        if std::fs::remove_file(&path).is_ok() {
            tracing::debug!("old backup removed: {}", path.display());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_db(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("mailrust-test-{name}.db"));
        std::fs::remove_file(&path).ok();

        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute("CREATE TABLE users (id INTEGER PRIMARY KEY, login TEXT)", [])
            .unwrap();
        conn.execute("INSERT INTO users (login) VALUES ('derek')", [])
            .unwrap();
        path
    }

    #[test]
    fn a_copy_is_taken_checked_and_holds_data() {
        let db = temp_db("backup");
        let data_dir = std::env::temp_dir().join("mailrust-test-data");
        std::fs::remove_dir_all(&data_dir).ok();

        let (path, size) = make(&db, &data_dir).unwrap();
        assert!(path.exists());
        assert!(size > 0);

        // A copy is a working database, not a set of bytes: open it and read.
        let conn = rusqlite::Connection::open(&path).unwrap();
        let login: String = conn
            .query_row("SELECT login FROM users LIMIT 1", [], |row| row.get(0))
            .unwrap();
        assert_eq!(login, "derek");

        assert_eq!(list(&data_dir).unwrap().len(), 1);
    }

    #[test]
    fn a_broken_copy_fails_the_check() {
        let broken = std::env::temp_dir().join("mailrust-test-broken.db");
        std::fs::write(&broken, "this is not a database".as_bytes()).unwrap();

        assert!(verify(&broken).is_err());
    }

    #[test]
    fn an_empty_copy_is_rejected() {
        let empty = std::env::temp_dir().join("mailrust-test-empty.db");
        std::fs::remove_file(&empty).ok();

        let conn = rusqlite::Connection::open(&empty).unwrap();
        conn.execute("CREATE TABLE users (id INTEGER PRIMARY KEY)", [])
            .unwrap();
        drop(conn);

        // Formally intact but without data is a loss too.
        assert!(verify(&empty).is_err());
    }
}
