// SPDX-License-Identifier: LicenseRef-mailrust-EE
//! Agents: AI programs a person gave access to their mail over MCP
//! (see `crate::mcp`).
//!
//! An agent acts on the person's behalf, and never wider than their rights: what
//! the person cannot do (someone else's mailbox, someone else's campaign), the agent cannot either.
//! And within the person's rights the agent gets exactly what it needs (`Rights`):
//! which mailboxes, what in each section (view, change, send),
//! how many emails a day, and whether its emails wait for the person's confirmation.

use anyhow::Result;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

use super::Store;

/// The start of an agent key: shows what kind of key it is if it surfaces somewhere.
pub const KEY_PREFIX: &str = "mra_";

/// How many agents one person may have.
pub const AGENTS_MAX: usize = 50;

/// How many emails a day by default.
pub const DAILY_SENDS: i64 = 50;
pub const DAILY_SENDS_MAX: i64 = 5000;

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// Mail: each level includes the previous ones.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MailLevel {
    #[default]
    None,
    /// Search and read emails.
    Read,
    /// And sort them: archive, trash, flags, labels, read.
    Organize,
    /// And write drafts.
    Draft,
    /// And send (with or without the person's confirmation; see `approve`).
    Send,
}

/// Contacts, calendar, tasks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Plain {
    #[default]
    None,
    Read,
    Write,
}

/// Outreach.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OutreachLevel {
    #[default]
    None,
    /// View campaigns, recipients, numbers.
    Read,
    /// And manage recipients: add them, set state and stage.
    Work,
    /// And manage campaigns: chain emails, start, pause.
    Manage,
}

/// Mailings.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MailingsLevel {
    #[default]
    None,
    /// View lists, subscribers, issues and their numbers.
    Read,
    /// And manage subscribers: subscribe, unsubscribe.
    Subscribers,
    /// And prepare issues; sending an issue always needs confirmation.
    Issues,
}

fn yes() -> bool {
    true
}

fn daily() -> i64 {
    DAILY_SENDS
}

/// What the agent may do.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rights {
    #[serde(default)]
    pub mail: MailLevel,
    #[serde(default)]
    pub contacts: Plain,
    #[serde(default)]
    pub calendar: Plain,
    #[serde(default)]
    pub tasks: Plain,
    #[serde(default)]
    pub outreach: OutreachLevel,
    #[serde(default)]
    pub mailings: MailingsLevel,
    #[serde(default)]
    pub analytics: bool,
    #[serde(default)]
    pub delivery: bool,
    /// The mailboxes the agent has access to; empty means all of the person's mailboxes.
    #[serde(default)]
    pub boxes: Vec<i64>,
    /// The agent's emails wait for the person's confirmation.
    #[serde(default = "yes")]
    pub approve: bool,
    /// How many emails a day the agent may send.
    #[serde(default = "daily")]
    pub daily_sends: i64,
}

impl Default for Rights {
    /// A new agent only reads mail by default: everything else is given explicitly.
    fn default() -> Self {
        Rights {
            mail: MailLevel::Read,
            contacts: Plain::None,
            calendar: Plain::None,
            tasks: Plain::None,
            outreach: OutreachLevel::None,
            mailings: MailingsLevel::None,
            analytics: false,
            delivery: false,
            boxes: Vec::new(),
            approve: true,
            daily_sends: DAILY_SENDS,
        }
    }
}

impl Rights {
    /// Whether the agent has access to a mailbox, within what the person sees.
    pub fn box_allowed(&self, account_id: i64) -> bool {
        self.boxes.is_empty() || self.boxes.contains(&account_id)
    }

    /// Brings it to what is allowed: the email limit within reasonable bounds.
    pub fn tidy(mut self) -> Self {
        self.daily_sends = self.daily_sends.clamp(0, DAILY_SENDS_MAX);
        self.boxes.sort_unstable();
        self.boxes.dedup();
        self
    }
}

/// An agent.
#[derive(Debug, Clone)]
pub struct Agent {
    pub id: i64,
    pub user_id: i64,
    pub name: String,
    pub kind: String,
    pub key_hint: String,
    pub client_id: String,
    pub rights: Rights,
    pub created_at: i64,
    pub last_used_at: Option<i64>,
    pub expires_at: Option<i64>,
    pub revoked_at: Option<i64>,
}

impl Agent {
    /// Whether it works now: not revoked and not expired.
    pub fn live(&self, at: i64) -> bool {
        self.revoked_at.is_none() && self.expires_at.is_none_or(|end| end > at)
    }
}

pub(super) const AGENT: &str = "id, user_id, name, kind, key_hint, client_id, rights, created_at, last_used_at, expires_at, revoked_at";

pub(super) fn row_to_agent(row: &rusqlite::Row<'_>) -> rusqlite::Result<Agent> {
    let rights: String = row.get(6)?;
    Ok(Agent {
        id: row.get(0)?,
        user_id: row.get(1)?,
        name: row.get(2)?,
        kind: row.get(3)?,
        key_hint: row.get(4)?,
        client_id: row.get(5)?,
        // Corrupted rights are not "everything allowed" but the default: read only.
        rights: serde_json::from_str(&rights).unwrap_or_default(),
        created_at: row.get(7)?,
        last_used_at: row.get(8)?,
        expires_at: row.get(9)?,
        revoked_at: row.get(10)?,
    })
}

/// An email (or an issue) prepared by an agent.
#[derive(Debug, Clone)]
pub struct AgentSend {
    pub id: i64,
    pub agent_name: String,
    pub kind: String,
    pub account_id: Option<i64>,
    pub summary: String,
    pub payload: String,
    pub created_at: i64,
    pub decided_at: Option<i64>,
    pub decision: Option<String>,
    pub result: String,
}

const SEND: &str = "s.id, a.name, s.kind, s.account_id, s.summary, s.payload, s.created_at, s.decided_at, s.decision, s.result";

fn row_to_send(row: &rusqlite::Row<'_>) -> rusqlite::Result<AgentSend> {
    Ok(AgentSend {
        id: row.get(0)?,
        agent_name: row.get(1)?,
        kind: row.get(2)?,
        account_id: row.get(3)?,
        summary: row.get(4)?,
        payload: row.get(5)?,
        created_at: row.get(6)?,
        decided_at: row.get(7)?,
        decision: row.get(8)?,
        result: row.get(9)?,
    })
}

impl Store {
    /// Creates an agent with a key. Returns the id and the key itself, the only
    /// time: the database keeps only a fingerprint.
    pub fn create_agent(&self, user_id: i64, name: &str, rights: &Rights, expires_at: Option<i64>) -> Result<(i64, String)> {
        let name = name.trim();
        anyhow::ensure!(!name.is_empty(), crate::i18n::told("told_agent_name"));
        anyhow::ensure!(self.agents_of(user_id)?.iter().filter(|a| a.revoked_at.is_none()).count() < AGENTS_MAX, crate::i18n::told("told_agents_full"));
        let secret = format!("{KEY_PREFIX}{}{}", super::outreach::new_token()?, super::outreach::new_token()?);
        let hint: String = secret.chars().take(KEY_PREFIX.len() + 6).collect();
        let rights = serde_json::to_string(&rights.clone().tidy())?;
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO agents (user_id, name, kind, key_hash, key_hint, rights, created_at, expires_at)
                 VALUES (?1, ?2, 'key', ?3, ?4, ?5, ?6, ?7)",
                params![user_id, name.chars().take(80).collect::<String>(), super::apikeys::digest(&secret), hint, rights, now(), expires_at],
            )?;
            Ok((conn.last_insert_rowid(), secret))
        })
    }

    /// An agent by key: alive, and whose person can sign in. A key that looks like
    /// someone else's does not get here: the fingerprint is computed only from our format.
    pub fn agent_by_key(&self, secret: &str) -> Result<Option<Agent>> {
        if !secret.starts_with(KEY_PREFIX) {
            return Ok(None);
        }
        let at = now();
        let found = self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    &format!(
                        "SELECT {AGENT} FROM agents
                         WHERE key_hash = ?1 AND revoked_at IS NULL AND (expires_at IS NULL OR expires_at > ?2)
                           AND user_id IN (SELECT id FROM users WHERE is_active = 1)"
                    ),
                    params![super::apikeys::digest(secret), at],
                    row_to_agent,
                )
                .optional()?)
        })?;
        Ok(found)
    }

    /// A person's agents: newest on top, revoked at the bottom.
    pub fn agents_of(&self, user_id: i64) -> Result<Vec<Agent>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {AGENT} FROM agents WHERE user_id = ?1 ORDER BY revoked_at IS NOT NULL, created_at DESC, id DESC"
            ))?;
            let rows = stmt.query_map(params![user_id], row_to_agent)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// All agents of the installation, for the administrator console.
    pub fn every_agent(&self) -> Result<Vec<Agent>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!("SELECT {AGENT} FROM agents ORDER BY revoked_at IS NOT NULL, last_used_at DESC, id DESC"))?;
            let rows = stmt.query_map([], row_to_agent)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// A person's agent by id.
    pub fn agent_of(&self, user_id: i64, id: i64) -> Result<Option<Agent>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(&format!("SELECT {AGENT} FROM agents WHERE id = ?1 AND user_id = ?2"), params![id, user_id], row_to_agent)
                .optional()?)
        })
    }

    /// Changes the agent's rights. The key and name stay.
    pub fn set_agent_rights(&self, user_id: i64, id: i64, rights: &Rights) -> Result<bool> {
        let rights = serde_json::to_string(&rights.clone().tidy())?;
        self.with_conn(|conn| {
            Ok(conn.execute("UPDATE agents SET rights = ?1 WHERE id = ?2 AND user_id = ?3 AND revoked_at IS NULL", params![rights, id, user_id])? > 0)
        })
    }

    /// Revokes an agent: the key stops working at once, emails waiting for
    /// confirmation are withdrawn. `user_id = None` means the administrator.
    pub fn revoke_agent(&self, user_id: Option<i64>, id: i64) -> Result<bool> {
        let at = now();
        self.with_conn(|conn| {
            let changed = match user_id {
                Some(user_id) => conn.execute("UPDATE agents SET revoked_at = ?1 WHERE id = ?2 AND user_id = ?3 AND revoked_at IS NULL", params![at, id, user_id])?,
                None => conn.execute("UPDATE agents SET revoked_at = ?1 WHERE id = ?2 AND revoked_at IS NULL", params![at, id])?,
            };
            if changed > 0 {
                conn.execute(
                    "UPDATE agent_sends SET decided_at = ?1, decision = 'rejected', result = 'revoked' WHERE agent_id = ?2 AND decided_at IS NULL",
                    params![at, id],
                )?;
            }
            Ok(changed > 0)
        })
    }

    /// Notes that the agent is alive.
    pub fn touch_agent(&self, id: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute("UPDATE agents SET last_used_at = ?1 WHERE id = ?2", params![now(), id])?;
            Ok(())
        })
    }

    // ── Agent emails ────────────────────────────────────────────────────

    /// Records an agent's email. `sent` means it left at once (the agent may send without
    /// confirmation); otherwise it waits for the person. The agent's day is counted by this
    /// same table, so the limit is checked here, under the same lock:
    /// two emails at once will not slip past it together. `None` means the limit is used up.
    pub fn add_agent_send(
        &self,
        agent: &Agent,
        kind: &str,
        account_id: Option<i64>,
        summary: &str,
        payload: &str,
        sent: bool,
    ) -> Result<Option<i64>> {
        let at = now();
        self.with_conn(|conn| {
            let today: i64 = conn.query_row(
                "SELECT count(*) FROM agent_sends WHERE agent_id = ?1 AND created_at > ?2 AND coalesce(decision, '') NOT IN ('rejected', 'failed')",
                params![agent.id, at - 86_400],
                |row| row.get(0),
            )?;
            if today >= agent.rights.daily_sends {
                return Ok(None);
            }
            conn.execute(
                "INSERT INTO agent_sends (agent_id, user_id, kind, account_id, summary, payload, created_at, decided_at, decision)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    agent.id,
                    agent.user_id,
                    kind,
                    account_id,
                    summary.chars().take(300).collect::<String>(),
                    payload,
                    at,
                    sent.then_some(at),
                    sent.then_some("sent")
                ],
            )?;
            Ok(Some(conn.last_insert_rowid()))
        })
    }

    /// Agent emails waiting for the person's confirmation.
    pub fn agent_sends_waiting(&self, user_id: i64) -> Result<Vec<AgentSend>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {SEND} FROM agent_sends s JOIN agents a ON a.id = s.agent_id
                 WHERE s.user_id = ?1 AND s.decided_at IS NULL ORDER BY s.created_at, s.id"
            ))?;
            let rows = stmt.query_map(params![user_id], row_to_send)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// How many emails are waiting, for the badge.
    pub fn agent_sends_waiting_count(&self, user_id: i64) -> Result<i64> {
        self.with_conn(|conn| {
            Ok(conn.query_row("SELECT count(*) FROM agent_sends WHERE user_id = ?1 AND decided_at IS NULL", params![user_id], |row| row.get(0))?)
        })
    }

    /// The latest emails of a person's agents, decided or not.
    pub fn agent_sends_recent(&self, user_id: i64, limit: i64) -> Result<Vec<AgentSend>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {SEND} FROM agent_sends s JOIN agents a ON a.id = s.agent_id
                 WHERE s.user_id = ?1 ORDER BY s.created_at DESC, s.id DESC LIMIT ?2"
            ))?;
            let rows = stmt.query_map(params![user_id, limit], row_to_send)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// One agent email, if it belongs to this person.
    pub fn agent_send(&self, user_id: i64, id: i64) -> Result<Option<AgentSend>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    &format!("SELECT {SEND} FROM agent_sends s JOIN agents a ON a.id = s.agent_id WHERE s.id = ?1 AND s.user_id = ?2"),
                    params![id, user_id],
                    row_to_send,
                )
                .optional()?)
        })
    }

    /// The person's decision about an agent email. It is decided once: `false` means already
    /// decided (two presses of "send" will not send twice).
    pub fn decide_agent_send(&self, user_id: i64, id: i64, decision: &str, result: &str) -> Result<bool> {
        self.with_conn(|conn| {
            Ok(conn.execute(
                "UPDATE agent_sends SET decided_at = ?1, decision = ?2, decided_by = ?3, result = ?4
                 WHERE id = ?5 AND user_id = ?3 AND decided_at IS NULL",
                params![now(), decision, user_id, result, id],
            )? > 0)
        })
    }

    /// The email did not leave (server refusal, address): decided, but not counted
    /// toward the agent's day.
    pub fn fail_agent_send(&self, id: i64, reason: &str) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE agent_sends SET decision = 'failed', decided_at = coalesce(decided_at, ?1), result = ?2 WHERE id = ?3",
                params![now(), reason.chars().take(400).collect::<String>(), id],
            )?;
            Ok(())
        })
    }

    /// Appends the result to an already decided email (the id in the send queue).
    pub fn note_agent_send(&self, id: i64, result: &str) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute("UPDATE agent_sends SET result = ?1 WHERE id = ?2", params![result, id])?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::models::Role;

    #[test]
    fn an_agent_key_works_until_revoked_or_expired() {
        let store = Store::open_in_memory().unwrap();
        let derek = store.create_user("derek", "long-enough-pass", Role::Admin).unwrap();
        let olga = store.create_user("olga", "long-enough-pass", Role::User).unwrap();
        let (id, key) = store.create_agent(derek, "Claude", &Rights::default(), None).unwrap();
        assert!(key.starts_with(KEY_PREFIX) && key.len() == KEY_PREFIX.len() + 64);
        let found = store.agent_by_key(&key).unwrap().unwrap();
        assert_eq!((found.id, found.user_id, found.name.as_str(), found.rights.mail), (id, derek, "Claude", MailLevel::Read));
        assert!(store.agent_by_key("mra_0000").unwrap().is_none() && store.agent_by_key(&key.replace("mra_", "mr_")).unwrap().is_none());
        // Another person will not revoke someone else's agent or change its rights.
        assert!(!store.revoke_agent(Some(olga), id).unwrap());
        assert!(!store.set_agent_rights(olga, id, &Rights { mail: MailLevel::Send, ..Rights::default() }).unwrap());
        assert!(store.revoke_agent(Some(derek), id).unwrap());
        assert!(store.agent_by_key(&key).unwrap().is_none(), "a revoked key does not work");
        // Expired: the same.
        let (_, old) = store.create_agent(derek, "Old", &Rights::default(), Some(now() - 10)).unwrap();
        assert!(store.agent_by_key(&old).unwrap().is_none());
        // The person was disabled: their agents do not work.
        let (_, olgas) = store.create_agent(olga, "Helper for Olga", &Rights::default(), None).unwrap();
        store.with_conn(|conn| Ok(conn.execute("UPDATE users SET is_active = 0 WHERE id = ?1", [olga])?)).unwrap();
        assert!(store.agent_by_key(&olgas).unwrap().is_none());
    }

    #[test]
    fn agent_emails_are_counted_per_day_and_decided_once() {
        let store = Store::open_in_memory().unwrap();
        let derek = store.create_user("derek", "long-enough-pass", Role::Admin).unwrap();
        let rights = Rights { mail: MailLevel::Send, daily_sends: 2, ..Rights::default() };
        let (id, _) = store.create_agent(derek, "Claude", &rights, None).unwrap();
        let agent = store.agent_of(derek, id).unwrap().unwrap();
        let first = store.add_agent_send(&agent, "mail", None, "olga@partner.test · Invoice", "{}", false).unwrap().unwrap();
        store.add_agent_send(&agent, "mail", None, "petr@shop.test · Hello", "{}", true).unwrap().unwrap();
        assert_eq!(store.add_agent_send(&agent, "mail", None, "x", "{}", false).unwrap(), None, "the daily limit");
        assert_eq!(store.agent_sends_waiting(derek).unwrap().iter().map(|s| s.id).collect::<Vec<_>>(), vec![first]);
        assert!(store.decide_agent_send(derek, first, "rejected", "").unwrap());
        assert!(!store.decide_agent_send(derek, first, "sent", "").unwrap(), "a second decision is not accepted");
        // A rejected one does not count toward the day: the slot for an email is free again.
        assert!(store.add_agent_send(&agent, "mail", None, "y", "{}", false).unwrap().is_some());
        // Revoking the agent withdraws its waiting emails.
        store.revoke_agent(Some(derek), id).unwrap();
        assert!(store.agent_sends_waiting(derek).unwrap().is_empty());
    }

    #[test]
    fn corrupted_rights_read_as_read_only() {
        let rights: Rights = serde_json::from_str("{\"mail\":\"send\",\"outreach\":\"something\"}").unwrap_or_default();
        assert_eq!(rights, Rights::default());
        let rights: Rights = serde_json::from_str("{\"mail\":\"organize\",\"boxes\":[3,1,3]}").unwrap();
        assert_eq!((rights.mail, rights.approve, rights.daily_sends), (MailLevel::Organize, true, DAILY_SENDS));
        assert_eq!(rights.tidy().boxes, vec![1, 3]);
    }
}
