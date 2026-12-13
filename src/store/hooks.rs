// SPDX-License-Identifier: AGPL-3.0-only
//! Webhooks and their queue; site requests that must not run twice.
//!
//! A webhook is an address at which the client itself tells another program about
//! events. A message first goes into the queue (which is also the log), and leaves
//! in a separate pass: the address may be down, and whoever produced the event
//! (the email send queue, mail parsing) must not wait for it.

use anyhow::Result;
use rusqlite::{OptionalExtension, params};

use super::Store;
use crate::crypto::MasterKey;

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// Event kinds a webhook subscribes to. The event `email.bounced`
/// is of kind `email`.
pub const KINDS: &[&str] = &["email", "subscriber", "mail", "outreach"];

/// The start of a signing secret: the secret is recognised by it in logs and in leak
/// searches, like a site key by `mr_`.
pub const SECRET_PREFIX: &str = "whsec_";

/// How many webhooks one person may have: more is no longer a setting but
/// broadcasting events to the world.
pub const MAX_HOOKS: i64 = 20;

/// How many failed attempts in a row we tolerate before turning the webhook off
/// ourselves: an address that does not answer for days only piles up a queue.
pub const PAUSE_AFTER: i64 = 25;

/// A webhook as it is seen on screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Webhook {
    pub id: i64,
    pub user_id: i64,
    pub name: String,
    pub url: String,
    pub events: Vec<String>,
    pub active: bool,
    pub paused_why: String,
    pub failures: i64,
    pub created_at: i64,
}

/// A message to a webhook, in the queue or already in the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Call {
    pub id: i64,
    pub webhook_id: i64,
    pub uid: String,
    pub event: String,
    pub body: String,
    pub created_at: i64,
    pub next_at: Option<i64>,
    pub attempts: i64,
    pub status: i64,
    pub error: String,
    pub delivered_at: Option<i64>,
}

/// A message whose time to leave has come, together with where to send it and what to sign it with.
#[derive(Debug, Clone)]
pub struct Due {
    pub call: Call,
    pub url: String,
    pub secret: Vec<u8>,
}

/// An email in two lines: what goes to the webhook about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Brief {
    pub mailbox: String,
    pub from_addr: String,
    pub from_name: String,
    pub subject: String,
    pub preview: String,
    pub received_at: i64,
    pub has_attachments: bool,
    pub kind: String,
    /// The role of the folder the email lies in; empty means a person's folder.
    pub role: String,
}

/// How a site request with a repeat key started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Begun {
    /// There was no such request yet: we execute it.
    Fresh,
    /// Already executed: the previous answer.
    Replay(u16, String),
    /// The first identical one is still running.
    Busy,
    /// The same key, a different request.
    Mismatch,
}

const HOOK_COLUMNS: &str = "id, user_id, name, url, events, active, paused_why, failures, created_at";
const CALL_COLUMNS: &str = "c.id, c.webhook_id, c.uid, c.event, c.body, c.created_at, c.next_at, c.attempts, c.status, c.error, c.delivered_at";

fn hook_of(row: &rusqlite::Row<'_>) -> rusqlite::Result<Webhook> {
    Ok(Webhook {
        id: row.get(0)?,
        user_id: row.get(1)?,
        name: row.get(2)?,
        url: row.get(3)?,
        events: row.get::<_, String>(4)?.split_whitespace().map(str::to_string).collect(),
        active: row.get::<_, i64>(5)? != 0,
        paused_why: row.get(6)?,
        failures: row.get(7)?,
        created_at: row.get(8)?,
    })
}

fn call_of(row: &rusqlite::Row<'_>) -> rusqlite::Result<Call> {
    Ok(Call {
        id: row.get(0)?,
        webhook_id: row.get(1)?,
        uid: row.get(2)?,
        event: row.get(3)?,
        body: row.get(4)?,
        created_at: row.get(5)?,
        next_at: row.get(6)?,
        attempts: row.get(7)?,
        status: row.get(8)?,
        error: row.get(9)?,
        delivered_at: row.get(10)?,
    })
}

/// Event kinds from the form: only known ones, without repeats, in their own order.
pub fn clean_kinds(given: &[String]) -> Vec<String> {
    KINDS.iter().filter(|kind| given.iter().any(|g| g.trim() == **kind)).map(|kind| kind.to_string()).collect()
}

/// The event kind: `email.bounced` → `email`.
pub fn kind_of(event: &str) -> &str {
    event.split('.').next().unwrap_or(event)
}

fn new_secret() -> Result<String> {
    let mut raw = [0u8; 24];
    getrandom::fill(&mut raw).map_err(|e| anyhow::anyhow!("no randomness: {e}"))?;
    Ok(format!("{SECRET_PREFIX}{}", hex::encode(raw)))
}

impl Store {
    // ── Webhooks ────────────────────────────────────────────────────────

    /// Creates a webhook. Returns its id and signing secret: the secret
    /// is shown to the person once.
    pub fn create_webhook(&self, key: &MasterKey, user_id: i64, name: &str, url: &str, kinds: &[String]) -> Result<(i64, String)> {
        let url = url.trim();
        anyhow::ensure!(!url.is_empty() && url.len() <= 2000, crate::i18n::told("told_hook_url"));
        let kinds = clean_kinds(kinds);
        anyhow::ensure!(!kinds.is_empty(), crate::i18n::told("told_hook_events"));
        let secret = new_secret()?;
        let sealed = key.seal_str(&secret)?;
        let name: String = name.trim().chars().take(80).collect();
        self.with_conn(|conn| {
            let have: i64 = conn.query_row("SELECT count(*) FROM webhooks WHERE user_id = ?1", params![user_id], |row| row.get(0))?;
            anyhow::ensure!(have < MAX_HOOKS, crate::i18n::told("told_hook_many"));
            conn.execute(
                "INSERT INTO webhooks (user_id, name, url, secret, events, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![user_id, name, url, sealed, kinds.join(" "), now()],
            )?;
            Ok((conn.last_insert_rowid(), secret))
        })
    }

    /// A person's webhooks, in the order they appeared.
    pub fn webhooks_of(&self, user_id: i64) -> Result<Vec<Webhook>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!("SELECT {HOOK_COLUMNS} FROM webhooks WHERE user_id = ?1 ORDER BY id"))?;
            let rows = stmt.query_map(params![user_id], hook_of)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// Removes a webhook together with its log.
    pub fn drop_webhook(&self, user_id: i64, id: i64) -> Result<bool> {
        self.with_conn(|conn| Ok(conn.execute("DELETE FROM webhooks WHERE id = ?1 AND user_id = ?2", params![id, user_id])? > 0))
    }

    /// Turns a webhook on and off. One turned on again starts from a clean
    /// slate: the failure count and the stop reason are erased. To a turned-off one
    /// undelivered messages are no longer sent: a week later nobody needs them.
    pub fn set_webhook_active(&self, user_id: i64, id: i64, active: bool) -> Result<bool> {
        self.with_conn(|conn| {
            let changed = conn.execute(
                "UPDATE webhooks SET active = ?3, paused_why = '', failures = 0 WHERE id = ?1 AND user_id = ?2",
                params![id, user_id, active as i64],
            )? > 0;
            if changed && !active {
                drop_queue(conn, id, "turned off")?;
            }
            Ok(changed)
        })
    }

    /// Changes the signing secret. The previous one stops working at once.
    pub fn rotate_webhook(&self, key: &MasterKey, user_id: i64, id: i64) -> Result<Option<String>> {
        let secret = new_secret()?;
        let sealed = key.seal_str(&secret)?;
        self.with_conn(|conn| {
            let changed = conn.execute("UPDATE webhooks SET secret = ?3 WHERE id = ?1 AND user_id = ?2", params![id, user_id, sealed])?;
            Ok((changed > 0).then_some(secret))
        })
    }

    // ── Queue ───────────────────────────────────────────────────────────

    /// Puts a message for every enabled webhook of the person that is subscribed
    /// to this kind of event. `id` is a webhook id if the message is
    /// only for it (a test). Returns how many got it.
    pub fn queue_hook(&self, user_id: i64, only: Option<i64>, event: &str, data: &serde_json::Value) -> Result<usize> {
        let kind = kind_of(event).to_string();
        self.with_conn(|conn| {
            let hooks: Vec<(i64, String)> = {
                let mut stmt = conn.prepare("SELECT id, events FROM webhooks WHERE user_id = ?1 AND active = 1 AND (?2 IS NULL OR id = ?2)")?;
                let rows = stmt.query_map(params![user_id, only], |row| Ok((row.get(0)?, row.get(1)?)))?;
                rows.collect::<rusqlite::Result<Vec<_>>>()?
            };
            let at = now();
            let mut put = 0usize;
            for (hook, kinds) in hooks {
                // A test goes to the named webhook, whatever it is subscribed to.
                if only.is_none() && !kinds.split_whitespace().any(|k| k == kind) {
                    continue;
                }
                let uid = super::outreach::new_token()?;
                let body = serde_json::json!({ "id": uid, "event": event, "created_at": at, "data": data }).to_string();
                conn.execute(
                    "INSERT INTO webhook_calls (webhook_id, uid, event, body, created_at, next_at) VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
                    params![hook, uid, event, body, at],
                )?;
                put += 1;
            }
            Ok(put)
        })
    }

    /// Whether the person has a webhook for this kind of event: so as not to build
    /// a message there is nobody to send to.
    pub fn hooks_want(&self, user_id: i64, kind: &str) -> bool {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare("SELECT events FROM webhooks WHERE user_id = ?1 AND active = 1")?;
            let rows = stmt.query_map(params![user_id], |row| row.get::<_, String>(0))?;
            for kinds in rows {
                if kinds?.split_whitespace().any(|k| k == kind) {
                    return Ok(true);
                }
            }
            Ok(false)
        })
        .unwrap_or(false)
    }

    /// Messages whose time to leave has come. We take a little from each webhook:
    /// an address that is down must not take up the whole pass.
    pub fn due_calls(&self, at: i64, per_hook: i64, limit: i64) -> Result<Vec<Due>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {CALL_COLUMNS}, w.url, w.secret FROM webhook_calls c
                 JOIN webhooks w ON w.id = c.webhook_id AND w.active = 1
                 WHERE c.next_at IS NOT NULL AND c.next_at <= ?1
                 ORDER BY c.next_at, c.id LIMIT ?2"
            ))?;
            let rows = stmt.query_map(params![at, limit * 4], |row| Ok(Due { call: call_of(row)?, url: row.get(11)?, secret: row.get(12)? }))?;
            let mut taken: std::collections::HashMap<i64, i64> = std::collections::HashMap::new();
            let mut due = Vec::new();
            for row in rows {
                let row = row?;
                let count = taken.entry(row.call.webhook_id).or_insert(0);
                if *count < per_hook && (due.len() as i64) < limit {
                    *count += 1;
                    due.push(row);
                }
            }
            Ok(due)
        })
    }

    /// The message was accepted by the address.
    pub fn call_delivered(&self, call_id: i64, status: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE webhook_calls SET next_at = NULL, delivered_at = ?2, attempts = attempts + 1, status = ?3, error = '' WHERE id = ?1",
                params![call_id, now(), status],
            )?;
            conn.execute("UPDATE webhooks SET failures = 0 WHERE id = (SELECT webhook_id FROM webhook_calls WHERE id = ?1)", params![call_id])?;
            Ok(())
        })
    }

    /// The attempt failed. `retry_at` is when to try again; `None` means
    /// the attempts are over. Returns the webhook if after this failure it
    /// is turned off: the address has not answered for too long.
    pub fn call_failed(&self, call_id: i64, status: i64, error: &str, retry_at: Option<i64>) -> Result<Option<Webhook>> {
        let error: String = error.chars().take(300).collect();
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE webhook_calls SET next_at = ?2, attempts = attempts + 1, status = ?3, error = ?4 WHERE id = ?1",
                params![call_id, retry_at, status, error],
            )?;
            let hook: Option<i64> = conn.query_row("SELECT webhook_id FROM webhook_calls WHERE id = ?1", params![call_id], |row| row.get(0)).optional()?;
            let Some(hook) = hook else { return Ok(None) };
            conn.execute("UPDATE webhooks SET failures = failures + 1 WHERE id = ?1", params![hook])?;
            let paused = conn.execute(
                "UPDATE webhooks SET active = 0, paused_why = 'failing' WHERE id = ?1 AND active = 1 AND failures >= ?2",
                params![hook, PAUSE_AFTER],
            )? > 0;
            if !paused {
                return Ok(None);
            }
            drop_queue(conn, hook, "webhook turned off: the address does not answer")?;
            Ok(conn.query_row(&format!("SELECT {HOOK_COLUMNS} FROM webhooks WHERE id = ?1"), params![hook], hook_of).optional()?)
        })
    }

    /// A webhook's log, newest on top.
    pub fn calls_of(&self, webhook_id: i64, limit: i64) -> Result<Vec<Call>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!("SELECT {CALL_COLUMNS} FROM webhook_calls c WHERE c.webhook_id = ?1 ORDER BY c.id DESC LIMIT ?2"))?;
            let rows = stmt.query_map(params![webhook_id, limit], call_of)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// The log is needed while people figure out from it what did not arrive: two weeks.
    pub fn forget_old_calls(&self, before: i64) -> Result<usize> {
        self.with_conn(|conn| Ok(conn.execute("DELETE FROM webhook_calls WHERE created_at < ?1 AND next_at IS NULL", params![before])?))
    }

    /// A brief about an email, for the "email arrived" event.
    pub fn hook_brief(&self, message_id: i64) -> Result<Option<Brief>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT a.email, m.from_addr, m.from_name, m.subject, m.preview, m.received_at, m.has_attachments,
                            m.kind, coalesce(f.role, '')
                     FROM messages m JOIN accounts a ON a.id = m.account_id JOIN folders f ON f.id = m.folder_id
                     WHERE m.id = ?1",
                    params![message_id],
                    |row| {
                        Ok(Brief {
                            mailbox: row.get(0)?,
                            from_addr: row.get(1)?,
                            from_name: row.get(2)?,
                            subject: row.get(3)?,
                            preview: row.get(4)?,
                            received_at: row.get(5)?,
                            has_attachments: row.get::<_, i64>(6)? != 0,
                            kind: row.get(7)?,
                            role: row.get(8)?,
                        })
                    },
                )
                .optional()?)
        })
    }

    // ── Service emails ──────────────────────────────────────────────────

    /// Whether to remove from "Inbox" service emails the client handled
    /// itself. By default, yes; the person says "no" in the settings.
    pub fn tidies_service(&self, user_id: i64) -> bool {
        self.user_setting(user_id, "tidy_service").ok().flatten().as_deref() != Some("0")
    }

    pub fn set_tidy_service(&self, user_id: i64, on: bool) -> Result<()> {
        self.set_user_setting(user_id, "tidy_service", (!on).then_some("0"))
    }

    /// Which of the named emails to remove: those still in "Inbox", in
    /// mailboxes whose owner does not object. The id, the mailbox, the server id and
    /// the folder path.
    pub fn tidy_targets(&self, ids: &[i64]) -> Result<Vec<(i64, i64, u32, String)>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        self.with_conn(|conn| {
            let marks = vec!["?"; ids.len()].join(",");
            let mut stmt = conn.prepare(&format!(
                "SELECT m.id, m.account_id, m.uid, f.path
                 FROM messages m JOIN folders f ON f.id = m.folder_id JOIN accounts a ON a.id = m.account_id
                 WHERE m.id IN ({marks}) AND f.role = 'inbox'
                   AND NOT EXISTS (SELECT 1 FROM settings s WHERE s.user_id = a.user_id AND s.key = 'tidy_service' AND s.value = '0')
                 ORDER BY m.account_id, f.path, m.uid"
            ))?;
            let rows = stmt.query_map(rusqlite::params_from_iter(ids.iter()), |row| {
                Ok((row.get(0)?, row.get(1)?, row.get::<_, i64>(2)? as u32, row.get(3)?))
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    // ── Site requests with a repeat key ─────────────────────────────────

    /// A site request with `Idempotency-Key` starts: was there already such a request.
    pub fn api_request_begin(&self, key_id: i64, idem: &str, digest: &str) -> Result<Begun> {
        self.with_conn(|conn| {
            let found: Option<(String, i64, String)> = conn
                .query_row(
                    "SELECT digest, status, response FROM api_requests WHERE key_id = ?1 AND idem = ?2",
                    params![key_id, idem],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()?;
            Ok(match found {
                None => {
                    conn.execute(
                        "INSERT INTO api_requests (key_id, idem, digest, created_at) VALUES (?1, ?2, ?3, ?4)",
                        params![key_id, idem, digest, now()],
                    )?;
                    Begun::Fresh
                }
                Some((was, _, _)) if was != digest => Begun::Mismatch,
                Some((_, 0, _)) => Begun::Busy,
                Some((_, status, response)) => Begun::Replay(status as u16, response),
            })
        })
    }

    /// The request is done: the answer is remembered for a day. `None` means the request
    /// ended in a refusal, and it may be repeated with the same key: it did not do
    /// the work.
    pub fn api_request_end(&self, key_id: i64, idem: &str, outcome: Option<(u16, &str)>) -> Result<()> {
        self.with_conn(|conn| {
            match outcome {
                Some((status, response)) => conn.execute(
                    "UPDATE api_requests SET status = ?3, response = ?4 WHERE key_id = ?1 AND idem = ?2",
                    params![key_id, idem, status, response],
                )?,
                None => conn.execute("DELETE FROM api_requests WHERE key_id = ?1 AND idem = ?2", params![key_id, idem])?,
            };
            Ok(())
        })
    }

    /// Request answers are remembered for a day; along with them, requests that never
    /// finished (the client crashed midway): an hour, and the key is free.
    pub fn forget_old_api_requests(&self, at: i64) -> Result<usize> {
        self.with_conn(|conn| {
            Ok(conn.execute(
                "DELETE FROM api_requests WHERE created_at < ?1 OR (status = 0 AND created_at < ?2)",
                params![at - 86400, at - 3600],
            )?)
        })
    }
}

/// Removes from the queue everything not yet delivered to the webhook.
fn drop_queue(conn: &rusqlite::Connection, webhook_id: i64, why: &str) -> rusqlite::Result<usize> {
    conn.execute(
        "UPDATE webhook_calls SET next_at = NULL, error = ?2 WHERE webhook_id = ?1 AND next_at IS NOT NULL",
        params![webhook_id, why],
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::models::Role;

    fn stand() -> (Store, MasterKey, i64, i64) {
        let store = Store::open_in_memory().unwrap();
        let derek = store.create_user("derek", "long-enough-pass", Role::Admin).unwrap();
        let olga = store.create_user("olga", "long-enough-pass", Role::User).unwrap();
        (store, MasterKey::for_tests(), derek, olga)
    }

    fn kinds(list: &[&str]) -> Vec<String> {
        list.iter().map(|k| k.to_string()).collect()
    }

    #[test]
    fn a_webhook_is_created_with_a_secret_and_only_for_known_events() {
        let (store, key, derek, olga) = stand();
        assert!(store.create_webhook(&key, derek, "CRM", "  ", &kinds(&["email"])).is_err(), "without an address");
        assert!(store.create_webhook(&key, derek, "CRM", "https://crm.example/hook", &kinds(&["zzz"])).is_err(), "without events");

        let (id, secret) = store.create_webhook(&key, derek, " CRM ", " https://crm.example/hook ", &kinds(&["mail", "zzz", "email", "email"])).unwrap();
        assert!(secret.starts_with(SECRET_PREFIX) && secret.len() == SECRET_PREFIX.len() + 48);
        let mine = store.webhooks_of(derek).unwrap();
        assert_eq!(mine.len(), 1);
        assert_eq!((mine[0].name.as_str(), mine[0].url.as_str(), mine[0].active), ("CRM", "https://crm.example/hook", true));
        assert_eq!(mine[0].events, vec!["email", "mail"], "in their own order and without garbage");
        assert!(store.webhooks_of(olga).unwrap().is_empty());

        // The secret lies sealed and changes; someone else cannot change it.
        let sealed: Vec<u8> = store.with_conn(|conn| Ok(conn.query_row("SELECT secret FROM webhooks WHERE id = ?1", [id], |row| row.get(0))?)).unwrap();
        assert!(!String::from_utf8_lossy(&sealed).contains(&secret));
        assert_eq!(key.open_str(&sealed).unwrap(), secret);
        assert!(store.rotate_webhook(&key, olga, id).unwrap().is_none());
        let fresh = store.rotate_webhook(&key, derek, id).unwrap().unwrap();
        assert_ne!(fresh, secret);

        // Someone else cannot turn it off or remove it.
        assert!(!store.set_webhook_active(olga, id, false).unwrap() && !store.drop_webhook(olga, id).unwrap());
        assert!(store.drop_webhook(derek, id).unwrap());
        assert!(store.webhooks_of(derek).unwrap().is_empty());
    }

    #[test]
    fn a_message_goes_in_signed_leaves_in_turn_and_is_dropped_after_attempts() {
        let (store, key, derek, olga) = stand();
        let (mail_hook, _) = store.create_webhook(&key, derek, "mail", "https://a.example/h", &kinds(&["mail"])).unwrap();
        let (all_hook, _) = store.create_webhook(&key, derek, "everything", "https://b.example/h", &kinds(&["mail", "email"])).unwrap();
        store.create_webhook(&key, olga, "foreign", "https://c.example/h", &kinds(&["email"])).unwrap();
        assert!(store.hooks_want(derek, "email") && store.hooks_want(derek, "mail") && !store.hooks_want(derek, "subscriber"));

        let data = serde_json::json!({ "to": "client@site.test" });
        assert_eq!(store.queue_hook(derek, None, "email.bounced", &data).unwrap(), 1, "only to the one subscribed to site emails");
        assert_eq!(store.queue_hook(derek, None, "mail.received", &data).unwrap(), 2);
        assert_eq!(store.queue_hook(derek, None, "subscriber.joined", &data).unwrap(), 0);
        // A test goes to the named webhook, whatever it is subscribed to.
        assert_eq!(store.queue_hook(derek, Some(mail_hook), "ping", &data).unwrap(), 1);
        assert_eq!(store.queue_hook(olga, Some(mail_hook), "ping", &data).unwrap(), 0, "a test cannot be sent to someone else's webhook");

        let at = now();
        let due = store.due_calls(at, 10, 50).unwrap();
        assert_eq!(due.len(), 4);
        let first = &due[0];
        let body: serde_json::Value = serde_json::from_str(&first.call.body).unwrap();
        assert_eq!((body["event"].as_str(), body["id"].as_str(), body["data"]["to"].as_str()),
                   (Some("email.bounced"), Some(first.call.uid.as_str()), Some("client@site.test")));
        assert_eq!(first.url, "https://b.example/h");
        // From one webhook per pass: no more than the given number.
        assert_eq!(store.due_calls(at, 1, 50).unwrap().len(), 2);

        // Delivered: it left the queue and stayed in the log.
        store.call_delivered(first.call.id, 200).unwrap();
        assert_eq!(store.due_calls(at, 10, 50).unwrap().len(), 3);
        let log = store.calls_of(all_hook, 10).unwrap();
        assert_eq!(log.iter().filter(|c| c.delivered_at.is_some()).count(), 1);

        // Failed: it waits for its hour; attempts over: dropped.
        let second = &due[1];
        assert!(store.call_failed(second.call.id, 500, "HTTP 500", Some(at + 60)).unwrap().is_none());
        assert_eq!(store.due_calls(at, 10, 50).unwrap().len(), 2);
        assert_eq!(store.due_calls(at + 61, 10, 50).unwrap().len(), 3);
        assert!(store.call_failed(second.call.id, 0, "no answer", None).unwrap().is_none());
        let given_up = store.calls_of(second.call.webhook_id, 10).unwrap().into_iter().find(|c| c.id == second.call.id).unwrap();
        assert_eq!((given_up.next_at, given_up.attempts, given_up.delivered_at, given_up.error.as_str()), (None, 2, None, "no answer"));
        assert_eq!(store.webhooks_of(derek).unwrap().iter().find(|h| h.id == second.call.webhook_id).unwrap().failures, 2);

        // Nothing is put for a turned-off one and nothing undelivered is sent; turned on again, a clean slate.
        assert!(store.set_webhook_active(derek, all_hook, false).unwrap());
        assert_eq!(store.queue_hook(derek, None, "email.sent", &data).unwrap(), 0);
        assert!(store.due_calls(at + 61, 10, 50).unwrap().iter().all(|d| d.call.webhook_id == mail_hook));
        assert!(store.set_webhook_active(derek, all_hook, true).unwrap());
        assert_eq!(store.webhooks_of(derek).unwrap().iter().find(|h| h.id == all_hook).unwrap().failures, 0);

        // Old entries leave the log, waiting ones do not.
        assert_eq!(store.forget_old_calls(at - 10).unwrap(), 0);
        let before = store.calls_of(all_hook, 50).unwrap().len() + store.calls_of(mail_hook, 50).unwrap().len();
        let gone = store.forget_old_calls(at + 10).unwrap();
        assert!(gone >= 2 && gone < before, "{gone} of {before} left: the waiting ones stayed");
    }

    #[test]
    fn an_address_that_does_not_answer_turns_off_by_itself() {
        let (store, key, derek, _) = stand();
        let (hook, _) = store.create_webhook(&key, derek, "", "https://dead.example/h", &kinds(&["email"])).unwrap();
        let data = serde_json::json!({});
        let mut paused = None;
        for n in 0..PAUSE_AFTER {
            store.queue_hook(derek, None, "email.sent", &data).unwrap();
            let call = store.due_calls(now(), 50, 50).unwrap().pop().unwrap();
            paused = store.call_failed(call.call.id, 0, "no answer", None).unwrap();
            assert_eq!(paused.is_some(), n + 1 == PAUSE_AFTER, "on attempt {}", n + 1);
        }
        let hook_now = paused.unwrap();
        assert_eq!((hook_now.id, hook_now.active, hook_now.paused_why.as_str()), (hook, false, "failing"));
        // The queue is withdrawn, nothing new is put.
        store.queue_hook(derek, None, "email.sent", &data).unwrap();
        assert!(store.due_calls(now() + 100_000, 50, 50).unwrap().is_empty());
        // A success resets the failure count.
        store.set_webhook_active(derek, hook, true).unwrap();
        store.queue_hook(derek, None, "email.sent", &data).unwrap();
        let call = store.due_calls(now(), 50, 50).unwrap().pop().unwrap();
        store.call_failed(call.call.id, 500, "HTTP 500", Some(now())).unwrap();
        store.call_delivered(call.call.id, 204).unwrap();
        assert_eq!(store.webhooks_of(derek).unwrap()[0].failures, 0);
    }

    #[test]
    fn a_repeated_site_request_returns_the_previous_answer() {
        let (store, _, _, _) = stand();
        assert_eq!(store.api_request_begin(7, "order-1042", "aaa").unwrap(), Begun::Fresh);
        // The first is still running: the second identical one will not wait.
        assert_eq!(store.api_request_begin(7, "order-1042", "aaa").unwrap(), Begun::Busy);
        store.api_request_end(7, "order-1042", Some((202, "{\"ok\":true}"))).unwrap();
        assert_eq!(store.api_request_begin(7, "order-1042", "aaa").unwrap(), Begun::Replay(202, "{\"ok\":true}".into()));
        // The same key with a different request is a site error, not a repeat.
        assert_eq!(store.api_request_begin(7, "order-1042", "bbb").unwrap(), Begun::Mismatch);
        // Another site key has its own count.
        assert_eq!(store.api_request_begin(8, "order-1042", "bbb").unwrap(), Begun::Fresh);
        // A refusal is not remembered: fix the request and repeat with the same key.
        store.api_request_end(8, "order-1042", None).unwrap();
        assert_eq!(store.api_request_begin(8, "order-1042", "ccc").unwrap(), Begun::Fresh);

        // After a day the answer is forgotten; an interrupted request frees the key after an hour.
        let at = now();
        assert_eq!(store.forget_old_api_requests(at + 1800).unwrap(), 0);
        assert_eq!(store.forget_old_api_requests(at + 3700).unwrap(), 1, "interrupted");
        assert_eq!(store.forget_old_api_requests(at + 86500).unwrap(), 1, "executed");
        assert_eq!(store.api_request_begin(7, "order-1042", "bbb").unwrap(), Begun::Fresh);
    }
}
