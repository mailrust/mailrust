// SPDX-License-Identifier: AGPL-3.0-only
//! Storage: SQLite + migrations.
//!
//! The layer's rule: only domain methods are exposed
//! (`list_messages`, `upsert_message`, ...). Nobody outside `store`
//! knows about rusqlite or writes SQL: otherwise the schema could not be changed.

pub mod agents;
pub mod analytics;
pub mod apikeys;
pub mod assist;
pub mod attempts;
pub mod audit;
pub mod booking;
pub mod calendar;
pub mod contacts;
pub mod delivery;
pub mod directory;
pub mod drafts;
pub mod files;
pub mod folders;
pub mod grants;
pub mod hooks;
pub mod hosting;
pub mod followups;
pub mod labels;
pub mod licenses;
pub mod links;
pub mod mailing;
pub mod oauth;
pub mod messages;
pub mod models;
pub mod outbox;
pub mod passkeys;
pub mod push;
pub mod pgp;
pub mod outreach;
pub mod warmup;
pub mod rules;
pub mod searches;
pub mod shares;
pub mod today;
pub mod vacation;
pub mod snippets;
pub mod sso;
pub mod subs;
pub mod tasks;
pub mod team;
pub mod reactions;
pub mod threads;
pub mod totp;
pub mod users;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use rusqlite::Connection;

/// The current schema version. Raised by one with every new migration.
const SCHEMA_VERSION: i64 = 70;

/// The schema number this build knows, for the administrator console.
pub fn schema_version() -> i64 {
    SCHEMA_VERSION
}

/// How many "before schema migration" copies we keep. One's own, taken by hand
/// (`mailrust-before-…`), are never touched.
const PREMIGRATE_KEEP: usize = 3;

/// A database copy before migrating to a new schema, in `backups` next to it,
/// verified. If it was not taken (no space?), the database is not migrated: migrating
/// without a copy is worse than not starting.
fn premigrate_copy(conn: &Connection, path: &Path, from: i64) -> Result<PathBuf> {
    let dir = path.parent().unwrap_or(Path::new(".")).join("backups");
    std::fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let copy = dir.join(format!("premigrate-schema{from}-to{SCHEMA_VERSION}-{stamp}.sqlite"));
    conn.execute("VACUUM INTO ?1", [copy.to_string_lossy()])
        .with_context(|| format!("cannot take a database copy before migrating to schema {SCHEMA_VERSION}: {}", copy.display()))?;
    let check = Connection::open_with_flags(&copy, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let verdict: String = check.query_row("PRAGMA quick_check", [], |row| row.get(0))?;
    anyhow::ensure!(verdict == "ok", "the database copy before migration failed the check: {verdict}");
    tracing::info!("backup taken before migrating the database to schema {SCHEMA_VERSION}: {}", copy.display());

    let mut ours: Vec<PathBuf> = std::fs::read_dir(&dir)?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("premigrate-") && n.ends_with(".sqlite")))
        .collect();
    // The name ends with a timestamp: the order follows from the name.
    ours.sort_by_key(|p| p.file_name().and_then(|n| n.to_str()).map(|n| n.rsplit('-').take(2).collect::<Vec<_>>().join("")).unwrap_or_default());
    ours.reverse();
    for old in ours.into_iter().skip(PREMIGRATE_KEEP) {
        std::fs::remove_file(&old).ok();
    }
    Ok(copy)
}

/// Migrations are applied in order, starting with the one above `user_version`.
/// Index 0 is version 1, index 1 is version 2, and so on.
const MIGRATIONS: &[&str] = &[
    include_str!("schema.sql"),
    include_str!("schema_002_drafts.sql"),
    include_str!("schema_003_access.sql"),
    include_str!("schema_004_identity.sql"),
    include_str!("schema_005_workflow.sql"),
    include_str!("schema_006_today.sql"),
    include_str!("schema_007_bodies.sql"),
    include_str!("schema_008_draft_sync.sql"),
    include_str!("schema_009_identity.sql"),
    include_str!("schema_010_outreach.sql"),
    include_str!("schema_011_warmup.sql"),
    include_str!("schema_012_totp.sql"),
    include_str!("schema_013_snippets.sql"),
    include_str!("schema_014_followups.sql"),
    include_str!("schema_015_files.sql"),
    include_str!("schema_016_pgp.sql"),
    include_str!("schema_017_calendar.sql"),
    include_str!("schema_018_recurring.sql"),
    include_str!("schema_019_searches.sql"),
    include_str!("schema_020_push.sql"),
    include_str!("schema_021_quota.sql"),
    include_str!("schema_022_shares.sql"),
    include_str!("schema_023_attempts.sql"),
    include_str!("schema_024_groups.sql"),
    include_str!("schema_025_notes.sql"),
    include_str!("schema_026_rule_conditions.sql"),
    include_str!("schema_027_fts_orphans.sql"),
    include_str!("schema_028_event_attendees.sql"),
    include_str!("schema_029_server_trust.sql"),
    include_str!("schema_030_draft_extras.sql"),
    include_str!("schema_031_hidden_contacts.sql"),
    include_str!("schema_032_kinds.sql"),
    include_str!("schema_033_assistant.sql"),
    include_str!("schema_034_gmail_more.sql"),
    include_str!("schema_035_outreach_whole.sql"),
    include_str!("schema_036_own_meetings.sql"),
    include_str!("schema_037_delivery.sql"),
    include_str!("schema_038_mailings.sql"),
    include_str!("schema_039_series_api.sql"),
    include_str!("schema_040_series_brakes.sql"),
    include_str!("schema_041_oauth.sql"),
    include_str!("schema_042_teamwork.sql"),
    include_str!("schema_043_thread_sew.sql"),
    include_str!("schema_044_hooks.sql"),
    include_str!("schema_045_audit.sql"),
    include_str!("schema_046_directory.sql"),
    include_str!("schema_047_link_domains.sql"),
    include_str!("schema_048_file_checks.sql"),
    include_str!("schema_049_tasks.sql"),
    include_str!("schema_050_passkeys.sql"),
    include_str!("schema_051_calendar_feed.sql"),
    include_str!("schema_052_sso.sql"),
    include_str!("schema_053_stats.sql"),
    include_str!("schema_054_assist_usage.sql"),
    include_str!("schema_055_goals.sql"),
    include_str!("schema_056_companies.sql"),
    include_str!("schema_057_branches.sql"),
    include_str!("schema_058_manual_steps.sql"),
    include_str!("schema_059_booking.sql"),
    include_str!("schema_060_local_time.sql"),
    include_str!("schema_061_api_leads.sql"),
    include_str!("schema_062_campaign_team.sql"),
    include_str!("schema_063_agents.sql"),
    include_str!("schema_064_agent_grants.sql"),
    include_str!("schema_065_issued_licenses.sql"),
    include_str!("schema_066_customer_links.sql"),
    include_str!("schema_067_big_mailbox_indexes.sql"),
    include_str!("schema_068_polar.sql"),
    include_str!("schema_069_campaign_starts.sql"),
    include_str!("schema_070_hosting.sql"),
];

#[derive(Clone)]
pub struct Store {
    /// One connection under a mutex. SQLite in WAL holds many readers and
    /// one writer, but rusqlite is synchronous: all calls go
    /// through `spawn_blocking` so as not to block the async runtime.
    conn: Arc<Mutex<Connection>>,
    /// A second connection, read-only and only for long reports.
    /// A year's analytics over a big mailbox takes a second, and on
    /// the main connection nobody could open an email or page the list
    /// during all that time. In WAL a reader does not disturb the writer: the report
    /// goes over its own connection. It is opened on first need.
    reader: Arc<Mutex<Option<Connection>>>,
    path: PathBuf,
    /// Remembered list numbers: query → (`list_version` mark, number).
    /// See `remembered_count`.
    counts: Arc<Mutex<std::collections::HashMap<String, (i64, i64)>>>,
}

/// The slow query log: with `MAILRUST_SLOW_SQL_MS=100` every query
/// longer than a hundred milliseconds goes into the log with its text and time. Without
/// the variable nothing is measured. That is how one finds what is slow on a big mailbox.
fn watch(conn: &mut Connection) {
    if slow_limit().is_some() {
        if let Err(e) = conn.trace_v2(rusqlite::trace::TraceEventCodes::SQLITE_TRACE_PROFILE, Some(note_slow)) {
            tracing::warn!("slow query log is off: {e}");
        }
    }
}

fn slow_limit() -> Option<std::time::Duration> {
    static LIMIT: std::sync::LazyLock<Option<std::time::Duration>> = std::sync::LazyLock::new(|| {
        std::env::var("MAILRUST_SLOW_SQL_MS").ok().and_then(|v| v.trim().parse().ok()).map(std::time::Duration::from_millis)
    });
    *LIMIT
}

fn note_slow(event: rusqlite::trace::TraceEvent<'_>) {
    let rusqlite::trace::TraceEvent::Profile(statement, took) = event else { return };
    if slow_limit().is_some_and(|limit| took >= limit) {
        let short: String = statement.sql().split_whitespace().collect::<Vec<_>>().join(" ").chars().take(600).collect();
        tracing::warn!("slow SQL, {} ms: {short}", took.as_millis());
    }
}

impl Store {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("cannot create the database folder: {}", dir.display()))?;
        }

        let mut conn = Connection::open(&path)
            .with_context(|| format!("cannot open the database: {}", path.display()))?;
        watch(&mut conn);

        Self::tune(&conn)?;
        Self::add_functions(&conn)?;
        // Before migrating to a new schema, a copy: a new version migrates
        // the database itself on first start, and if the migration turns out wrong,
        // there will be something to go back to. A new database (schema 0) needs no copy.
        let current: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if current > 0 && current < SCHEMA_VERSION {
            premigrate_copy(&conn, &path, current)?;
        }
        Self::migrate(&conn)?;
        Self::refresh_stats(&conn);

        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            reader: Arc::default(),
            path,
            counts: Arc::default(),
        })
    }

    /// A database entirely in memory, for tests.
    #[cfg(test)]
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        Self::tune(&conn)?;
        Self::add_functions(&conn)?;
        Self::migrate(&conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            reader: Arc::default(),
            path: PathBuf::from(":memory:"),
            counts: Arc::default(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether a one-off job with this name is already done.
    ///
    /// After a client update it is sometimes necessary to go over old
    /// emails once: finish collecting the address book, recheck authenticity. Doing
    /// it on every start means reading the whole mailbox in vain every time.
    pub fn done(&self, job: &str) -> Result<bool> {
        self.with_conn(|conn| {
            let found: Option<i64> = rusqlite::OptionalExtension::optional(conn.query_row(
                "SELECT 1 FROM settings WHERE user_id IS NULL AND key = ?1",
                [format!("done:{job}")],
                |row| row.get(0),
            ))?;
            Ok(found.is_some())
        })
    }

    /// Marks a one-off job done.
    pub fn mark_done(&self, job: &str) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO settings (user_id, key, value) VALUES (NULL, ?1, ?2)
                 ON CONFLICT DO NOTHING",
                rusqlite::params![format!("done:{job}"), chrono::Utc::now().timestamp().to_string()],
            )?;
            Ok(())
        })
    }

    /// Access to the connection for modules inside `store`.
    pub(crate) fn with_conn<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let guard = self.conn.lock().map_err(|_| {
            anyhow::anyhow!("the database mutex is poisoned: a previous thread panicked")
        })?;
        f(&guard)
    }

    /// A number for a query (`SELECT count…`): from memory if nothing changed in the mail
    /// since last time, otherwise anew. What changed is known by the
    /// `list_version` mark: database triggers (schema 67) shift it on any
    /// change lists depend on. The key is the query text and its
    /// values: another person, folder or tab means another number.
    pub(crate) fn remembered_count(&self, conn: &Connection, sql: &str, params: &[&dyn rusqlite::ToSql]) -> Result<i64> {
        let version: i64 = conn.query_row("SELECT v FROM list_version", [], |row| row.get(0))?;
        let mut key = String::from(sql);
        for param in params {
            key.push('\u{1f}');
            key.push_str(&format!("{:?}", param.to_sql()?));
        }
        if let Ok(counts) = self.counts.lock()
            && let Some((seen, value)) = counts.get(&key)
            && *seen == version
        {
            return Ok(*value);
        }
        let value: i64 = conn.query_row(sql, params, |row| row.get(0))?;
        if let Ok(mut counts) = self.counts.lock() {
            // A person has few places and tabs; when it overgrows, forget it at once.
            if counts.len() > 512 {
                counts.clear();
            }
            counts.insert(key, (version, value));
        }
        Ok(value)
    }

    /// Read access for long reports, over a separate connection.
    ///
    /// Writing through it is impossible: it is opened read-only, and an attempt
    /// ends with a database refusal, not with corrupted data.
    pub(crate) fn with_reader<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        // An in-memory database is separate for each connection: a second one would see it empty.
        if self.path.as_os_str() == ":memory:" {
            return self.with_conn(f);
        }
        let mut guard = self.reader.lock().map_err(|_| anyhow::anyhow!("the database reader mutex is poisoned: a previous thread panicked"))?;
        if guard.is_none() {
            let mut conn = Connection::open(&self.path).with_context(|| format!("cannot open the database for reading: {}", self.path.display()))?;
            watch(&mut conn);
            conn.pragma_update(None, "query_only", "ON")?;
            conn.pragma_update(None, "temp_store", "MEMORY")?;
            // A report reads a lot and in sequence: it needs a cache, but half the main one.
            conn.pragma_update(None, "cache_size", -32768)?;
            conn.busy_timeout(std::time::Duration::from_secs(10))?;
            Self::add_functions(&conn)?;
            *guard = Some(conn);
        }
        match guard.as_ref() {
            Some(conn) => f(conn),
            None => anyhow::bail!("the read connection did not open"),
        }
    }

    /// Statistics for index selection (`PRAGMA optimize`): only what changed
    /// noticeably is recomputed, and no longer than a few hundred
    /// rows per index. Without it, on a big mailbox SQLite does not know that
    /// there are hundreds of unread and hundreds of thousands of emails, and walks all emails.
    /// A failure does not hinder work, only speed.
    fn refresh_stats(conn: &Connection) {
        if let Err(e) = conn.execute_batch("PRAGMA analysis_limit = 400; PRAGMA optimize = 0x10002;") {
            tracing::warn!("database statistics not refreshed: {e}");
        }
    }

    /// The same for a running installation, once a day, together with the database copy.
    pub fn optimize(&self) -> Result<()> {
        self.with_conn(|conn| {
            Self::refresh_stats(conn);
            Ok(())
        })
    }

    fn tune(conn: &Connection) -> Result<()> {
        // WAL: readers do not block the writer. For mail this is critical:
        // background sync writes while you page through the list.
        conn.pragma_update(None, "journal_mode", "WAL")?;
        // NORMAL instead of FULL: writes an order of magnitude faster, and the risk is losing
        // the last transactions only on power loss. The index
        // is rebuilt from IMAP, so the cost of the loss is zero.
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.pragma_update(None, "temp_store", "MEMORY")?;
        // A 64 MB page cache (the value in kilobytes with a minus sign).
        conn.pragma_update(None, "cache_size", -65536)?;
        conn.busy_timeout(std::time::Duration::from_secs(10))?;
        Ok(())
    }

    /// Our own lowercasing: `lower_u`.
    ///
    /// SQLite's built-in `lower()` only works with ASCII: "Ärger" it
    /// leaves as is, and a search for "ärg" finds nothing. For
    /// mail in languages beyond English this is not a detail but a broken sender search.
    /// Rust does it correctly, so we hand the work to it.
    fn add_functions(conn: &Connection) -> Result<()> {
        use rusqlite::functions::FunctionFlags;

        conn.create_scalar_function(
            "lower_u",
            1,
            // The result depends only on the argument, so SQLite may
            // cache it and call the function less often.
            FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
            |ctx| {
                let value: String = ctx.get(0).unwrap_or_default();
                Ok(value.to_lowercase())
            },
        )
        .context("cannot add lower_u to SQLite")?;

        Ok(())
    }

    fn migrate(conn: &Connection) -> Result<()> {
        let current: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;

        if current > SCHEMA_VERSION {
            anyhow::bail!(
                "the database was created by a newer mailrust version (schema {current}, \
                 this build only knows {SCHEMA_VERSION}). Update the binary."
            );
        }
        if current == SCHEMA_VERSION {
            return Ok(());
        }

        for (idx, sql) in MIGRATIONS.iter().enumerate() {
            let version = idx as i64 + 1;
            if version <= current {
                continue;
            }
            tracing::info!("applying migration to version {version}");

            // The whole migration is one transaction together with the version mark.
            // Without that, a migration failing midway leaves the database
            // half-done: some columns added, the version unchanged, and
            // the next start fails on "column already exists".
            conn.execute_batch(&format!(
                "BEGIN;\n{sql}\nPRAGMA user_version = {version};\nCOMMIT;"
            ))
            .with_context(|| format!("migration {version} failed"))?;
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The SQL of a migration without comments and with whitespace collapsed: a comment
    /// may be reworded, the statements may not.
    fn statements(sql: &str) -> String {
        let mut out = String::new();
        let mut rest = sql;
        while !rest.is_empty() {
            if let Some(after) = rest.strip_prefix("--") {
                rest = after.find('\n').map_or("", |at| &after[at..]);
            } else if let Some(after) = rest.strip_prefix("/*") {
                rest = after.find("*/").map_or("", |at| &after[at + 2..]);
            } else {
                let ch = rest.chars().next().unwrap();
                out.push(ch);
                rest = &rest[ch.len_utf8()..];
            }
        }
        out.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    fn fingerprint(sql: &str) -> String {
        use sha2::Digest;
        sha2::Sha256::digest(statements(sql).as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
    }

    /// A migration that went out in a release is never changed: installations that ran it
    /// would differ from fresh ones, and the next migration could fail on them. The
    /// fingerprints of released migrations are in `released.txt`; a release adds its own.
    #[test]
    fn released_migrations_are_never_changed() {
        let lock = include_str!("released.txt");
        let mut count = 0;
        for line in lock.lines().filter(|line| !line.starts_with('#') && !line.trim().is_empty()) {
            let (number, print) = line.split_once(' ').unwrap();
            let number: usize = number.parse().unwrap();
            count += 1;
            assert_eq!(number, count, "released.txt: numbers go one by one");
            assert_eq!(fingerprint(MIGRATIONS[number - 1]), print.trim(), "migration {number} went out in a release and was changed: write a new migration instead");
        }
        assert!(count as i64 <= SCHEMA_VERSION);
    }

    /// The lines for `released.txt` up to a schema: `RELEASE_SCHEMA=69 cargo test print_release_lock -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn print_release_lock() {
        let upto: usize = std::env::var("RELEASE_SCHEMA").ok().and_then(|v| v.parse().ok()).unwrap_or(MIGRATIONS.len());
        for (idx, sql) in MIGRATIONS.iter().enumerate().take(upto) {
            println!("LOCK {} {}", idx + 1, fingerprint(sql));
        }
    }

    #[test]
    fn a_verified_copy_is_taken_before_a_schema_migration_and_extras_are_removed() {
        let dir = std::env::temp_dir().join(format!("mailrust-premigrate-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("backups")).unwrap();
        // One's own copy taken by hand: nobody will touch it.
        std::fs::write(dir.join("backups/mailrust-before-schema61-20261013.sqlite"), b"").unwrap();
        let path = dir.join("mailrust.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("CREATE TABLE t (x); INSERT INTO t VALUES (42);").unwrap();
        let mut made = Vec::new();
        for _ in 0..5 {
            made.push(premigrate_copy(&conn, &path, 7).unwrap());
            std::thread::sleep(std::time::Duration::from_millis(1100));
        }
        let copy = Connection::open(made.last().unwrap()).unwrap();
        assert_eq!(copy.query_row("SELECT x FROM t", [], |row| row.get::<_, i64>(0)).unwrap(), 42);
        let mut left: Vec<String> = std::fs::read_dir(dir.join("backups")).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        left.sort();
        assert_eq!(left.len(), PREMIGRATE_KEEP + 1, "{left:?}");
        assert!(left.contains(&"mailrust-before-schema61-20261013.sqlite".to_string()));
        for kept in &made[2..] {
            assert!(kept.exists(), "a fresh copy was removed: {}", kept.display());
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn reports_read_the_database_over_their_own_connection() {
        let dir = std::env::temp_dir().join(format!("mailrust-reader-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(dir.join("mailrust.db")).unwrap();
        let count = |conn: &Connection| Ok(conn.query_row("SELECT count(*) FROM settings WHERE key = 'reader:test'", [], |row| row.get::<_, i64>(0))?);
        assert_eq!(store.with_reader(count).unwrap(), 0);

        // What the main connection wrote, the reader sees at once…
        store.with_conn(|conn| Ok(conn.execute("INSERT INTO settings (user_id, key, value) VALUES (NULL, 'reader:test', '1')", [])?)).unwrap();
        assert_eq!(store.with_reader(count).unwrap(), 1);
        // …but it cannot write anything itself.
        assert!(store.with_reader(|conn| Ok(conn.execute("DELETE FROM settings WHERE key = 'reader:test'", [])?)).is_err());
        assert_eq!(store.with_conn(count).unwrap(), 1);
        // While a report is being computed, the main connection is free.
        store
            .with_reader(|_| {
                store.with_conn(|conn| Ok(conn.execute("UPDATE settings SET value = '2' WHERE key = 'reader:test'", [])?))?;
                Ok(())
            })
            .unwrap();
        // The reader has our own functions too.
        assert_eq!(store.with_reader(|conn| Ok(conn.query_row("SELECT lower_u('ÄRGER')", [], |row| row.get::<_, String>(0))?)).unwrap(), "ärger");

        // An in-memory database has no second connection: reads go over the main one.
        let memory = Store::open_in_memory().unwrap();
        memory.with_conn(|conn| Ok(conn.execute("INSERT INTO settings (user_id, key, value) VALUES (NULL, 'reader:test', '1')", [])?)).unwrap();
        assert_eq!(memory.with_reader(count).unwrap(), 1);
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A database up to version `upto`, as it stood for a person before the update.
    fn old_base(upto: usize) -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        Store::tune(&conn).unwrap();
        Store::add_functions(&conn).unwrap();
        for (idx, sql) in MIGRATIONS.iter().enumerate().take(upto) {
            conn.execute_batch(&format!("BEGIN;\n{sql}\nPRAGMA user_version = {};\nCOMMIT;", idx + 1)).unwrap();
        }
        conn
    }

    /// Campaigns created before goals and funnels move over as they were: links
    /// ones with the "links" goal, correspondence without a goal and without stages; and
    /// those with whom the conversation is already over get the day it ended.
    #[test]
    fn campaigns_without_goals_move_to_funnels() {
        let conn = old_base(54);
        conn.execute_batch(
            "INSERT INTO users (id, login, password_hash, role, created_at) VALUES (1, 'derek', 'x', 'admin', 1);
             INSERT INTO campaigns (id, user_id, name, kind, created_at) VALUES (5, 1, 'Links', 'links', 1), (6, 1, 'Partners', 'plain', 1);
             INSERT INTO prospects (id, campaign_id, domain, email, status, why, created_at) VALUES
                (10, 5, 'blog.test', 'a@blog.test', 'placed', '', 50),
                (11, 6, 'firm.test', 'b@firm.test', 'lost', 'declined', 60),
                (12, 6, 'shop.test', 'c@shop.test', 'replied', '', 70),
                (13, 6, 'mute.test', 'd@mute.test', 'lost', 'silent', 80);
             INSERT INTO prospect_events (prospect_id, kind, detail, created_at) VALUES
                (10, 'replied', '', 100), (10, 'placed', '', 300), (11, 'manual', 'lost', 200), (12, 'replied', '', 400);",
        )
        .unwrap();
        Store::migrate(&conn).unwrap();

        let campaigns: Vec<(i64, String, String, String)> = conn
            .prepare("SELECT id, goal, stages, currency FROM campaigns ORDER BY id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(campaigns, vec![(5, "links".into(), "[]".into(), String::new()), (6, String::new(), "[]".into(), String::new())]);

        let prospects: Vec<(i64, i64, i64, Option<i64>)> = conn
            .prepare("SELECT id, stage, value, closed_at FROM prospects ORDER BY id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        // Over: by the last log entry; without a log, by the day it was created.
        // Someone with whom the conversation goes on gets no end day.
        assert_eq!(prospects, vec![(10, 0, 0, Some(300)), (11, 0, 0, Some(200)), (12, 0, 0, None), (13, 0, 0, Some(80))]);
    }

    /// Earlier recipients get a company by the address domain, except
    /// public mail services; the rule for earlier campaigns is "each as
    /// separate", and chain emails go to everyone, as they did.
    #[test]
    fn earlier_recipients_get_a_company_and_campaigns_stay_as_they_were() {
        let conn = old_base(55);
        conn.execute_batch(
            "INSERT INTO users (id, login, password_hash, role, created_at) VALUES (1, 'derek', 'x', 'admin', 1);
             INSERT INTO campaigns (id, user_id, name, kind, created_at) VALUES (5, 1, 'Links', 'links', 1), (6, 1, 'Partners', 'plain', 1);
             INSERT INTO campaign_steps (campaign_id, position, subject, body, created_at) VALUES (6, 1, 'Subject', 'Text', 1), (6, 2, '', 'A reminder', 1);
             INSERT INTO prospects (id, campaign_id, domain, email, status, created_at) VALUES
                (10, 5, 'blog.test', '', 'new', 50),
                (11, 6, 'firm.test', 'Boss@Firm.test', 'ready', 60),
                (12, 6, 'firm.test', 'buyer@firm.test', 'ready', 70),
                (13, 6, 'gmail.com', 'ivan@gmail.com', 'ready', 80),
                (14, 6, 'mail.ru', 'petr@mail.ru', 'ready', 90);",
        )
        .unwrap();
        Store::migrate(&conn).unwrap();

        let companies: Vec<(i64, String)> = conn
            .prepare("SELECT id, company FROM prospects ORDER BY id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        // A site without an address has the site itself as the company; public mail has none.
        assert_eq!(companies, vec![(10, "blog.test".into()), (11, "firm.test".into()), (12, "firm.test".into()), (13, String::new()), (14, String::new())]);
        let rules: Vec<String> = conn.prepare("SELECT company_rule FROM campaigns ORDER BY id").unwrap().query_map([], |row| row.get(0)).unwrap().collect::<rusqlite::Result<_>>().unwrap();
        assert_eq!(rules, vec![String::new(), String::new()]);
        let conditions: i64 = conn.query_row("SELECT count(*) FROM campaign_steps WHERE send_if != ''", [], |row| row.get(0)).unwrap();
        assert_eq!(conditions, 0);
    }

    /// Earlier chains stay made entirely of emails, earlier tasks stand on their
    /// own: neither calls nor recipients appear for them.
    #[test]
    fn earlier_steps_stay_emails_and_tasks_without_a_recipient() {
        let conn = old_base(57);
        conn.execute_batch(
            "INSERT INTO users (id, login, password_hash, role, created_at) VALUES (1, 'derek', 'x', 'admin', 1);
             INSERT INTO campaigns (id, user_id, name, kind, created_at) VALUES (6, 1, 'Partners', 'plain', 1);
             INSERT INTO campaign_steps (campaign_id, position, subject, body, created_at) VALUES (6, 1, 'Subject', 'Text', 1), (6, 2, '', 'A reminder', 1);
             INSERT INTO prospects (id, campaign_id, domain, email, status, created_at) VALUES (11, 6, 'firm.test', 'boss@firm.test', 'ready', 60);
             INSERT INTO tasks (id, user_id, title, created_at) VALUES (3, 1, 'Call the bank', 5);",
        )
        .unwrap();
        Store::migrate(&conn).unwrap();

        let manual: i64 = conn.query_row("SELECT count(*) FROM campaign_steps WHERE kind != ''", [], |row| row.get(0)).unwrap();
        let linked: i64 = conn.query_row("SELECT count(*) FROM tasks WHERE prospect_id IS NOT NULL", [], |row| row.get(0)).unwrap();
        assert_eq!((manual, linked), (0, 0));
        // The task's link to the recipient survives their deletion: the task stays, without a recipient.
        conn.execute_batch("UPDATE tasks SET prospect_id = 11 WHERE id = 3; DELETE FROM prospects WHERE id = 11;").unwrap();
        let left: Option<i64> = conn.query_row("SELECT prospect_id FROM tasks WHERE id = 3", [], |row| row.get(0)).unwrap();
        assert_eq!(left, None);
    }

    /// A campaign created before each email got its own
    /// record moves over without loss: the report does not reset, the log reads
    /// in any language, and one domain can now have several recipients.
    #[test]
    fn an_earlier_version_of_outreach_moves_over_without_loss() {
        let conn = old_base(34);
        conn.execute_batch(
            "INSERT INTO users (id, login, password_hash, role, created_at) VALUES (1, 'derek', 'x', 'admin', 1);
             INSERT INTO campaigns (id, user_id, name, target_url, created_at) VALUES (5, 1, 'Links', 'https://fornax.org', 1);
             INSERT INTO prospects (id, campaign_id, domain, email, status, step_done, thread_ref, created_at)
                 VALUES (10, 5, 'blog.ru', 'a@blog.ru', 'replied', 2, 'first@fornax.org', 50),
                        (11, 5, 'dead.ru', '', 'lost', 0, '', 60),
                        (12, 5, 'mute.ru', 'm@mute.ru', 'lost', 3, 'm1@fornax.org', 70);
             INSERT INTO prospect_events (prospect_id, kind, detail, created_at)
                 VALUES (10, 'sent', 'шаг 1 с derek@fornax.org', 100),
                        (10, 'sent', 'шаг 2 с derek@fornax.org', 200),
                        (10, 'replied', 'ответ: Re: Вопрос', 300),
                        (11, 'not-found', 'адрес на сайте не нашёлся', 110),
                        (12, 'placed', 'ссылка найдена, rel: nofollow', 120);",
        )
        .unwrap();

        Store::migrate(&conn).unwrap();
        let version: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0)).unwrap();
        assert_eq!(version, SCHEMA_VERSION);

        // Every earlier email got its own record, with the step, the owner
        // and a token for unsubscribing; the first kept its id.
        let sends: Vec<(i64, i64, i64, String, String, i64)> = conn
            .prepare("SELECT prospect_id, step, user_id, to_addr, message_id, length(token) FROM campaign_sends ORDER BY step")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            sends,
            vec![
                (10, 1, 1, "a@blog.ru".to_string(), "first@fornax.org".to_string(), 32),
                (10, 2, 1, "a@blog.ru".to_string(), String::new(), 32),
            ]
        );

        // The log kept the data, and the words went to the dictionary.
        let events: Vec<(String, String)> = conn
            .prepare("SELECT kind, detail FROM prospect_events ORDER BY created_at")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let events: Vec<(&str, &str)> = events.iter().map(|(kind, detail)| (kind.as_str(), detail.as_str())).collect();
        assert_eq!(
            events,
            vec![
                ("sent", "1 · derek@fornax.org"),
                ("not_found", ""),
                ("placed", "nofollow"),
                ("sent", "2 · derek@fornax.org"),
                ("replied", ""),
            ]
        );

        // Earlier "misses" got a reason, conversations under way got
        // a checked-address mark.
        let state = |id: i64| -> (String, bool) {
            conn.query_row("SELECT why, checked_at IS NOT NULL FROM prospects WHERE id = ?1", [id], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .unwrap()
        };
        assert_eq!(state(10), (String::new(), true));
        assert_eq!(state(11), ("not_found".to_string(), false));
        assert_eq!(state(12), ("silent".to_string(), true));

        // The campaign stayed "links", and the assistant does nothing without asking.
        let (kind, ai_opener, ai_sort, unsubscribe): (String, i64, i64, i64) = conn
            .query_row("SELECT kind, ai_opener, ai_sort, unsubscribe FROM campaigns WHERE id = 5", [], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })
            .unwrap();
        assert_eq!((kind.as_str(), ai_opener, ai_sort, unsubscribe), ("links", 0, 0, 1));

        // A second recipient on the same domain no longer stops the database.
        conn.execute(
            "INSERT INTO prospects (campaign_id, domain, email, status, created_at) VALUES (5, 'blog.ru', 'b@blog.ru', 'ready', 1)",
            [],
        )
        .unwrap();
    }

    /// One's own meeting that invitation parsing managed to tie to its own
    /// copy in "Sent" is "without an email" again, and is removable again.
    #[test]
    fn ones_own_meeting_is_untied_from_its_own_copy() {
        let conn = old_base(35);
        conn.execute_batch(
            "INSERT INTO users (id, login, password_hash, role, created_at) VALUES (1, 'derek', 'x', 'admin', 1), (2, 'helper', 'x', 'user', 1);
             INSERT INTO accounts (id, user_id, label, email, imap_host, imap_port, imap_user, imap_secret,
                                   smtp_host, smtp_port, smtp_user, smtp_secret, created_at)
                 VALUES (1, 1, 'd', 'derek@fornax.test', 'h', 993, 'u', x'00', 'h', 465, 'u', x'00', 1);
             INSERT INTO folders (id, account_id, path, display_name, role) VALUES (1, 1, 'Sent', 'Sent', 'sent'), (2, 1, 'INBOX', 'INBOX', 'inbox');
             INSERT INTO messages (id, account_id, folder_id, uid, message_id, received_at, indexed_at)
                 VALUES (10, 1, 1, 1, 'own@fornax.test', 1, 1), (11, 1, 2, 1, 'theirs@partner.test', 1, 1);
             INSERT INTO outbox (user_id, account_id, subject, recipients, raw, message_id, send_at, created_at, status)
                 VALUES (1, 1, 's', '[]', x'', 'own@fornax.test', 1, 1, 'sent');
             INSERT INTO events (id, user_id, message_id, uid, starts_at, created_at)
                 VALUES (1, 1, 10, 'a@mailrust', 5, 1),   -- one's own, tied to its own copy
                        (2, 2, 10, 'a@mailrust', 5, 1),   -- for the assistant it really is from an email
                        (3, 1, 11, 'b@partner', 5, 1);    -- someone else's invitation
            ",
        )
        .unwrap();

        Store::migrate(&conn).unwrap();
        let linked = |id: i64| -> Option<i64> {
            conn.query_row("SELECT message_id FROM events WHERE id = ?1", [id], |row| row.get(0)).unwrap()
        };
        assert_eq!(linked(1), None);
        assert_eq!(linked(2), Some(10));
        assert_eq!(linked(3), Some(11));
    }
}
