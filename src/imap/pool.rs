// SPDX-License-Identifier: AGPL-3.0-only
//! A pool of live IMAP connections.
//!
//! Mail clients are slow not because of slow email parsing but because
//! they open a connection anew for every action: TCP, the TLS handshake,
//! LOGIN, SELECT, and only then one short command. Half a second goes to
//! greetings, milliseconds to the work.
//!
//! Here the connection stays open between actions. If it died, we bring it up
//! again silently: the server may close an idle session, and the user
//! has no need to know.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use futures::StreamExt;
use tokio::sync::{Mutex, OwnedMutexGuard};

use super::{ImapConfig, ImapConnection};

/// How long a connection lives idle. Holding it longer makes no sense: the server
/// drops idle sessions anyway, usually after 10–30 minutes.
const IDLE_TIMEOUT: Duration = Duration::from_secs(240);

/// How many emails we name in one command. The ids go as a comma-separated
/// list, and servers do not accept a command line of any length: Dovecot's
/// limit is 64 KB, others have as little as 8 KB.
const BATCH: usize = 500;

/// One mailbox's connection.
#[derive(Default)]
pub struct Session {
    conn: Option<ImapConnection>,
    /// Which folder is selected now. SELECT is an expensive command, and repeating it
    /// for the same folder is pointless.
    selected: Option<String>,
    last_used: Option<Instant>,
}

impl Session {
    /// Opens a folder, reusing the already selected one.
    pub async fn select(&mut self, config: &ImapConfig, path: &str) -> Result<()> {
        self.run(config, |conn, selected| {
            let path = path.to_string();
            Box::pin(async move {
                if selected.as_deref() == Some(path.as_str()) {
                    return Ok(());
                }
                conn.select(&path).await?;
                *selected = Some(path);
                Ok(())
            })
        })
        .await
    }

    /// Fetches a raw email.
    pub async fn fetch_raw(
        &mut self,
        config: &ImapConfig,
        path: &str,
        uid: u32,
    ) -> Result<Option<Vec<u8>>> {
        self.select(config, path).await?;
        self.run(config, |conn, _| Box::pin(async move { conn.fetch_raw(uid).await }))
            .await
    }

    /// Changes email flags. `add = false` removes the flag.
    pub async fn set_flags(
        &mut self,
        config: &ImapConfig,
        path: &str,
        uids: &[u32],
        flags: &str,
        add: bool,
    ) -> Result<()> {
        if uids.is_empty() {
            return Ok(());
        }
        self.select(config, path).await?;

        let command = format!("{}FLAGS.SILENT ({flags})", if add { "+" } else { "-" });

        // In portions: "mark all read" in a big folder is thousands of ids, and
        // the length of one command is limited on servers.
        for part in uids.chunks(BATCH) {
            let set = join_uids(part);
            self.run(config, |conn, _| {
                let set = set.clone();
                let command = command.clone();
                Box::pin(async move {
                    let mut stream = conn
                        .session_mut()
                        .uid_store(&set, &command)
                        .await
                        .context("cannot change email flags")?;
                    while stream.next().await.is_some() {}
                    Ok(())
                })
            })
            .await?;
        }
        Ok(())
    }

    /// Moves emails to another folder and returns pairs of "old UID,
    /// new UID" if the server reported them (see `ImapConnection::move_messages`).
    pub async fn move_to(
        &mut self,
        config: &ImapConfig,
        from: &str,
        uids: &[u32],
        to: &str,
    ) -> Result<Vec<(u32, u32)>> {
        if uids.is_empty() {
            return Ok(Vec::new());
        }
        // We open the folder anew even if it is already selected: this is also
        // a check that the connection is alive, with a retry and reconnection.
        // The move itself must not be repeated, so a dead connection must
        // be discovered before it.
        self.select_state(config, from).await?;

        let set = join_uids(uids);
        let to = to.to_string();

        // No retry: a move is not a command that can be blindly sent
        // a second time. If the connection broke after the server
        // performed it, a retry will hit "no such emails", and that is more honest
        // than guessing.
        self.run_once(config, |conn, _| {
            let set = set.clone();
            let to = to.clone();
            Box::pin(async move { conn.move_messages(&set, &to).await })
        })
        .await
    }

    /// Searches a folder for emails with an IMAP query.
    ///
    /// Needed to find the previous copy of a draft: our own header
    /// is enough, and the UIDPLUS extension (which would return the id right at
    /// append) is not on every server.
    pub async fn search(&mut self, config: &ImapConfig, path: &str, query: &str) -> Result<Vec<u32>> {
        self.select(config, path).await?;
        let query = query.to_string();

        self.run(config, |conn, _| {
            let query = query.clone();
            Box::pin(async move {
                let found = conn
                    .session_mut()
                    .uid_search(&query)
                    .await
                    .context("the search on the server failed")?;
                Ok(found.into_iter().collect::<Vec<u32>>())
            })
        })
        .await
    }

    /// Deletes emails from the server for good.
    ///
    /// In two steps, as the protocol requires: first mark them deleted,
    /// then expunge. There is no way back after this, neither for us nor for the server,
    /// so it is called only on the person's explicit command.
    pub async fn purge(&mut self, config: &ImapConfig, path: &str, uids: &[u32]) -> Result<()> {
        if uids.is_empty() {
            return Ok(());
        }
        self.select(config, path).await?;

        // In portions, for the same reason as flags: the trash is emptied whole.
        for part in uids.chunks(BATCH) {
            let set = join_uids(part);
            self.run(config, |conn, _| {
                let set = set.clone();
                Box::pin(async move {
                    let mut stream = conn
                        .session_mut()
                        .uid_store(&set, "+FLAGS.SILENT (\\Deleted)")
                        .await
                        .context("cannot mark emails deleted")?;
                    while stream.next().await.is_some() {}
                    drop(stream);

                    // The response stream is not Unpin: pin it before reading.
                    let expunged = conn
                        .session_mut()
                        .uid_expunge(&set)
                        .await
                        .context("cannot expunge deleted emails")?;
                    let mut expunged = Box::pin(expunged);
                    while expunged.next().await.is_some() {}
                    Ok(())
                })
            })
            .await?;
        }
        Ok(())
    }

    /// Puts a draft into a folder with the "draft" flag.
    ///
    /// The flag is mandatory: without it mail programs show the draft
    /// as an ordinary email and offer to reply to it.
    pub async fn append_draft(&mut self, config: &ImapConfig, path: &str, raw: &[u8]) -> Result<()> {
        let raw = raw.to_vec();
        let path = path.to_string();
        self.run(config, |conn, _| {
            let raw = raw.clone();
            let path = path.clone();
            Box::pin(async move { conn.append_flagged(&path, &raw, "(\\Draft)").await })
        })
        .await
    }

    /// Puts a finished email into a folder.
    pub async fn append(&mut self, config: &ImapConfig, path: &str, raw: &[u8]) -> Result<()> {
        let raw = raw.to_vec();
        let path = path.to_string();
        self.run(config, |conn, _| {
            let raw = raw.clone();
            let path = path.clone();
            Box::pin(async move { conn.append(&path, &raw).await })
        })
        .await
    }

    /// Puts an email with its previous flags and arrival time, when
    /// moving mail and uploading an archive.
    pub async fn append_as(
        &mut self,
        config: &ImapConfig,
        path: &str,
        raw: &[u8],
        flags: &str,
        arrived: Option<i64>,
    ) -> Result<()> {
        let raw = raw.to_vec();
        let path = path.to_string();
        let flags = flags.to_string();
        self.run(config, |conn, _| {
            let raw = raw.clone();
            let path = path.clone();
            let flags = flags.clone();
            Box::pin(async move { conn.append_as(&path, &raw, &flags, arrived).await })
        })
        .await
    }

    /// The mailbox's folder list.
    pub async fn list_folders(&mut self, config: &ImapConfig) -> Result<Vec<super::FolderInfo>> {
        self.run(config, |conn, _| Box::pin(async move { conn.list_folders().await }))
            .await
    }

    /// Opens a folder and returns its state.
    ///
    /// It differs from `select` in that the state must always be fresh, so
    /// a cached selection does not fit here: emails come and go.
    pub async fn select_state(
        &mut self,
        config: &ImapConfig,
        path: &str,
    ) -> Result<super::MailboxState> {
        let path = path.to_string();
        self.run(config, |conn, selected| {
            let path = path.clone();
            Box::pin(async move {
                let state = conn.select(&path).await?;
                *selected = Some(path);
                Ok(state)
            })
        })
        .await
    }

    /// Syncs a folder with the server: removes what disappeared, catches up flags and
    /// returns the ids of emails we do not have.
    ///
    /// The retry is written by hand here, not through `run`: sync needs a reference
    /// to the database, and a closure with such a reference does not fit the requirement
    /// "lives exactly as long as the connection".
    pub async fn scan_folder(
        &mut self,
        config: &ImapConfig,
        store: &crate::store::Store,
        folder_path: &str,
        folder_of: &(dyn Fn(&super::MailboxState) -> Result<i64> + Send + Sync),
    ) -> Result<(i64, super::sync::Scan)> {
        let mut last_error = None;

        for attempt in 0..2 {
            if self.conn.is_none() || self.is_stale() || attempt > 0 {
                self.reconnect(config).await?;
            }

            // Sync selects the folder itself. We reset the remembered selection before
            // it: should it fail midway, the selection would be unreliable.
            self.selected = None;

            let Some(conn) = self.conn.as_mut() else {
                anyhow::bail!("the connection did not come up");
            };

            match super::sync::scan_folder(conn, store, folder_path, folder_of).await {
                Ok(scan) => {
                    self.selected = Some(folder_path.to_string());
                    self.last_used = Some(Instant::now());
                    return Ok(scan);
                }
                Err(e) => {
                    tracing::debug!("sync of {folder_path} failed: {e:#}");
                    self.conn = None;
                    last_error = Some(e);
                }
            }
        }

        Err(last_error.unwrap_or_else(|| anyhow::anyhow!("the folder was not synced")))
    }

    /// Fetches a folder's emails by id, one portion.
    #[allow(clippy::too_many_arguments)]
    pub async fn fetch_messages(
        &mut self,
        config: &ImapConfig,
        store: &crate::store::Store,
        data_dir: &std::path::Path,
        account_id: i64,
        folder_path: &str,
        folder_id: i64,
        uids: &[u32],
    ) -> Result<super::sync::SyncReport> {
        let mut last_error = None;

        for attempt in 0..2 {
            // We open the folder ourselves: between portions someone else may have used
            // the connection and selected their own.
            if let Err(e) = self.select(config, folder_path).await {
                last_error = Some(e);
                continue;
            }

            let Some(conn) = self.conn.as_mut() else {
                anyhow::bail!("the connection did not come up");
            };

            match super::sync::fetch_messages(conn, store, data_dir, account_id, folder_id, uids).await {
                Ok(report) => {
                    self.last_used = Some(Instant::now());
                    return Ok(report);
                }
                Err(e) => {
                    tracing::debug!(
                        "fetch from {folder_path} failed (attempt {}): {e:#}",
                        attempt + 1
                    );
                    self.conn = None;
                    self.selected = None;
                    last_error = Some(e);
                }
            }
        }

        Err(last_error.unwrap_or_else(|| anyhow::anyhow!("the emails were not fetched")))
    }

    /// Creates a folder and subscribes to it.
    pub async fn delete_folder(&mut self, config: &ImapConfig, path: &str) -> Result<()> {
        let path = path.to_string();
        self.run(config, |conn, _| {
            let path = path.clone();
            Box::pin(async move { conn.delete_folder(&path).await })
        })
        .await
    }

    pub async fn quota(&mut self, config: &ImapConfig, mailbox: &str) -> Result<Option<(u64, u64)>> {
        let mailbox = mailbox.to_string();
        self.run(config, |conn, _| {
            let mailbox = mailbox.clone();
            Box::pin(async move { conn.quota(&mailbox).await })
        })
        .await
    }

    /// Renames a folder on the server.
    ///
    /// No retry: a second attempt after a successful first would hit
    /// "no such folder" and look like a refusal, although everything is done.
    pub async fn rename_folder(&mut self, config: &ImapConfig, from: &str, to: &str) -> Result<()> {
        let from = from.to_string();
        let to = to.to_string();
        self.run_once(config, |conn, selected| {
            let from = from.clone();
            let to = to.clone();
            Box::pin(async move {
                // The selected folder may have been this very one: under the old name
                // it no longer exists.
                *selected = None;
                conn.rename_folder(&from, &to).await
            })
        })
        .await
    }

    pub async fn create_folder(&mut self, config: &ImapConfig, path: &str) -> Result<()> {
        let path = path.to_string();
        self.run(config, |conn, _| {
            let path = path.clone();
            Box::pin(async move {
                conn.create_folder(&path).await?;
                conn.subscribe(&path).await.ok();
                Ok(())
            })
        })
        .await
    }

    /// Runs a command on a live connection, bringing it up when needed.
    ///
    /// One retry is mandatory: the connection may have died while it
    /// lay idle, and that is learned only from the error of the very first command.
    async fn run<T, F>(&mut self, config: &ImapConfig, mut action: F) -> Result<T>
    where
        F: for<'a> FnMut(
            &'a mut ImapConnection,
            &'a mut Option<String>,
        ) -> futures::future::BoxFuture<'a, Result<T>>,
    {
        let mut last_error = None;

        for attempt in 0..2 {
            if self.conn.is_none() || self.is_stale() || attempt > 0 {
                self.reconnect(config).await?;
            }

            let Some(conn) = self.conn.as_mut() else {
                anyhow::bail!("the connection did not come up");
            };

            match action(conn, &mut self.selected).await {
                Ok(value) => {
                    self.last_used = Some(Instant::now());
                    return Ok(value);
                }
                Err(e) => {
                    tracing::debug!("IMAP command failed (attempt {}): {e:#}", attempt + 1);
                    // We consider the connection spoiled: continuing over it
                    // is dangerous, an unread answer may be left there.
                    self.conn = None;
                    self.selected = None;
                    last_error = Some(e);
                }
            }
        }

        Err(last_error.unwrap_or_else(|| anyhow::anyhow!("the IMAP command failed")))
    }

    /// The same as `run`, but without a second attempt, for commands that
    /// cannot be repeated blindly. The connection is still brought up
    /// if it is missing or has gone stale.
    async fn run_once<T, F>(&mut self, config: &ImapConfig, mut action: F) -> Result<T>
    where
        F: for<'a> FnMut(
            &'a mut ImapConnection,
            &'a mut Option<String>,
        ) -> futures::future::BoxFuture<'a, Result<T>>,
    {
        if self.conn.is_none() || self.is_stale() {
            self.reconnect(config).await?;
        }

        let Some(conn) = self.conn.as_mut() else {
            anyhow::bail!("the connection did not come up");
        };

        match action(conn, &mut self.selected).await {
            Ok(value) => {
                self.last_used = Some(Instant::now());
                Ok(value)
            }
            Err(e) => {
                // What is left in the connection after a failure is unknown.
                self.conn = None;
                self.selected = None;
                Err(e)
            }
        }
    }

    fn is_stale(&self) -> bool {
        self.last_used
            .map(|at| at.elapsed() > IDLE_TIMEOUT)
            .unwrap_or(true)
    }

    async fn reconnect(&mut self, config: &ImapConfig) -> Result<()> {
        self.conn = Some(ImapConnection::connect(config).await?);
        self.selected = None;
        self.last_used = Some(Instant::now());
        Ok(())
    }
}

/// The connections of all mailboxes.
#[derive(Clone, Default)]
pub struct ImapPool {
    /// A mutex per mailbox, not on the whole pool: work with one mailbox must not
    /// stop work with the others.
    sessions: Arc<Mutex<HashMap<i64, Arc<Mutex<Session>>>>>,
}

impl ImapPool {
    pub fn new() -> Self {
        Self::default()
    }

    /// Takes a mailbox's connection. Waits if it is being used right now:
    /// IMAP is a sequential protocol, two commands at once over one session
    /// would mix up the answers.
    pub async fn acquire(&self, account_id: i64) -> OwnedMutexGuard<Session> {
        let entry = {
            let mut map = self.sessions.lock().await;
            Arc::clone(map.entry(account_id).or_default())
        };
        entry.lock_owned().await
    }

    /// Forgets a mailbox's connection: the next action brings up a new one.
    ///
    /// Needed when a mailbox's password was changed: the open connection signed in with
    /// the old one and would keep living until the server drops it.
    pub async fn forget(&self, account_id: i64) {
        let entry = self.sessions.lock().await.get(&account_id).cloned();
        if let Some(entry) = entry {
            let mut session = entry.lock().await;
            session.conn = None;
            session.selected = None;
        }
    }
}

/// A UID set in a form IMAP understands: `12,15,18`.
fn join_uids(uids: &[u32]) -> String {
    uids.iter()
        .map(|uid| uid.to_string())
        .collect::<Vec<_>>()
        .join(",")
}
