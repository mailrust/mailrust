// SPDX-License-Identifier: LicenseRef-mailrust-EE
//! What hosting mode keeps: people who sign in with their mailbox, their spaces and
//! their Business switch. See `crate::hosting`.

use anyhow::Result;
use rusqlite::{OptionalExtension, params};

use super::Store;
use super::users::{USER_COLUMNS, User, row_to_user};
use crate::crypto;

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// A mailbox of a host's customer, as the hosting API shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hosted {
    pub user_id: i64,
    pub email: String,
    pub domain: String,
    pub business: bool,
    pub active: bool,
    pub created_at: i64,
    pub last_login_at: Option<i64>,
    /// The mailbox is connected: the person signed in at least once.
    pub connected: bool,
    /// When the host's mail server refused the saved password; `None` while it works.
    pub refused_at: Option<i64>,
    /// Emails a day this mailbox may send; `None` is the host's default.
    pub send_limit: Option<i64>,
}

/// What the background work needs to know about a customer's mailbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Watch {
    /// The server refused the saved password: do not knock with it.
    pub refused: bool,
    /// Someone uses it: signed in or opened mail lately, or it has Business (campaigns
    /// wait for replies). Only such a mailbox keeps a connection open.
    pub awake: bool,
}

/// A space (a customer of the host) in numbers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Space {
    pub domain: String,
    pub mailboxes: i64,
    pub business: i64,
    pub active: i64,
}

const HOSTED: &str = "SELECT u.id, u.login, u.space, u.business, u.is_active, u.created_at, u.last_login_at,
                             EXISTS (SELECT 1 FROM accounts a WHERE a.user_id = u.id), u.refused_at, u.send_limit
                      FROM users u";

fn row_to_hosted(row: &rusqlite::Row<'_>) -> rusqlite::Result<Hosted> {
    Ok(Hosted {
        user_id: row.get(0)?,
        email: row.get(1)?,
        domain: row.get(2)?,
        business: row.get::<_, i64>(3)? != 0,
        active: row.get::<_, i64>(4)? != 0,
        created_at: row.get(5)?,
        last_login_at: row.get(6)?,
        connected: row.get::<_, i64>(7)? != 0,
        refused_at: row.get(8)?,
        send_limit: row.get(9)?,
    })
}

impl Store {
    /// A person who signs in with their mailbox. They get a password of ours nobody
    /// knows (the column cannot be empty), and sign-in with a password of ours is closed
    /// to them anyway: see `authenticate`.
    pub fn create_mailbox_user(&self, address: &str, business: bool) -> Result<i64> {
        let address = address.trim().to_lowercase();
        let space = crate::hosting::domain_of(&address).ok_or_else(|| anyhow::Error::new(crate::i18n::told("told_address")))?;
        let hash = crypto::hash_password(&super::outreach::new_token()?)?;
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO users (login, display_name, password_hash, role, created_at, origin, space, business)
                 VALUES (?1, '', ?2, 'user', ?3, 'mailbox', ?4, ?5)",
                params![address, hash, now(), space, business as i64],
            )?;
            Ok(conn.last_insert_rowid())
        })
    }

    pub fn touch_login(&self, user_id: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute("UPDATE users SET last_login_at = ?1 WHERE id = ?2", params![now(), user_id])?;
            Ok(())
        })
    }

    /// The people this person may see: the whole installation for the host's staff and
    /// on an ordinary installation, their own space for a customer.
    pub fn people_for(&self, viewer: &User) -> Result<Vec<User>> {
        Ok(self.list_users()?.into_iter().filter(|other| crate::hosting::sees(viewer, other)).collect())
    }

    /// The space of a person by id; `None` if there is no such person.
    pub fn space_of(&self, user_id: i64) -> Result<Option<String>> {
        self.with_conn(|conn| Ok(conn.query_row("SELECT space FROM users WHERE id = ?1", params![user_id], |row| row.get(0)).optional()?))
    }

    /// The mailboxes of the host's customers, by address. `domain` narrows to one customer.
    pub fn hosted(&self, domain: Option<&str>) -> Result<Vec<Hosted>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "{HOSTED} WHERE u.origin = 'mailbox' AND (?1 IS NULL OR u.space = ?1) ORDER BY u.space, u.login"
            ))?;
            let rows = stmt.query_map(params![domain.map(|d| d.trim().to_lowercase())], row_to_hosted)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    pub fn hosted_by_address(&self, address: &str) -> Result<Option<Hosted>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    &format!("{HOSTED} WHERE u.origin = 'mailbox' AND u.login = ?1"),
                    params![address.trim().to_lowercase()],
                    row_to_hosted,
                )
                .optional()?)
        })
    }

    /// The customers in numbers: for the host's billing and its console.
    /// `active` counts those who signed in during the last 30 days.
    pub fn spaces(&self) -> Result<Vec<Space>> {
        let since = now() - 30 * 86_400;
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT space, count(*), sum(business AND is_active AND refused_at IS NULL),
                        sum(is_active AND coalesce(last_login_at, 0) >= ?1)
                 FROM users WHERE origin = 'mailbox' GROUP BY space ORDER BY space",
            )?;
            let rows = stmt.query_map(params![since], |row| {
                Ok(Space { domain: row.get(0)?, mailboxes: row.get(1)?, business: row.get(2)?, active: row.get(3)? })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    pub fn set_user_business(&self, user_id: i64, on: bool) -> Result<()> {
        self.with_conn(|conn| {
            let changed = conn.execute("UPDATE users SET business = ?1 WHERE id = ?2", params![on as i64, user_id])?;
            anyhow::ensure!(changed == 1, crate::i18n::told("told_no_person"));
            Ok(())
        })
    }

    /// Stops what Business was doing for a person: their running campaigns and issues
    /// pause, their email series stop, their mailboxes stop warming up. `why` is the
    /// reason they show: `business` (the host turned it off) or `mailbox` (the server no
    /// longer takes the mailbox password). Returns how many things stopped.
    pub fn pause_work_of(&self, user_id: i64, why: &str) -> Result<usize> {
        self.with_conn(|conn| {
            let mut stopped = conn.execute(
                "UPDATE campaigns SET status = 'paused', paused_why = ?2 WHERE user_id = ?1 AND status = 'running'",
                params![user_id, why],
            )?;
            stopped += conn.execute(
                "UPDATE issues SET status = 'paused', paused_why = ?2
                 WHERE status = 'sending' AND list_id IN (SELECT id FROM lists WHERE user_id = ?1)",
                params![user_id, why],
            )?;
            // A scheduled issue goes back to a draft: paused is only for one already sending.
            stopped += conn.execute(
                "UPDATE issues SET status = 'draft', send_at = NULL, paused_why = ?2
                 WHERE status = 'scheduled' AND list_id IN (SELECT id FROM lists WHERE user_id = ?1)",
                params![user_id, why],
            )?;
            stopped += conn.execute(
                "UPDATE lists SET series = 0, series_why = ?2 WHERE user_id = ?1 AND series = 1",
                params![user_id, why],
            )?;
            stopped += conn.execute(
                "UPDATE warmup SET enabled = 0 WHERE enabled = 1 AND account_id IN (SELECT id FROM accounts WHERE user_id = ?1)",
                params![user_id],
            )?;
            Ok(stopped)
        })
    }

    /// The state of every customer mailbox, by mailbox id; the host's own mailboxes are
    /// not in it. `since` is where "lately" starts.
    pub fn hosting_watch(&self, since: i64) -> Result<std::collections::HashMap<i64, Watch>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT a.id, u.refused_at IS NOT NULL,
                        u.business = 1 OR coalesce(u.last_login_at, 0) >= ?1
                        OR EXISTS (SELECT 1 FROM sessions s WHERE s.user_id = u.id AND s.last_seen_at >= ?1)
                 FROM accounts a JOIN users u ON u.id = a.user_id
                 WHERE u.origin = 'mailbox'",
            )?;
            let rows = stmt.query_map(params![since], |row| Ok((row.get::<_, i64>(0)?, Watch { refused: row.get(1)?, awake: row.get(2)? })))?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
    }

    /// The host's server refused the saved password of this person's mailbox. Their
    /// sessions close at once: whoever is signed in with an old password (say, the one
    /// who stole it) is out. Returns whether this is news: the first refusal.
    pub fn mark_refused(&self, user_id: i64) -> Result<bool> {
        let news = self.with_conn(|conn| {
            Ok(conn.execute(
                "UPDATE users SET refused_at = ?1 WHERE id = ?2 AND origin = 'mailbox' AND refused_at IS NULL",
                params![now(), user_id],
            )? == 1)
        })?;
        if news {
            self.destroy_user_sessions(user_id)?;
        }
        Ok(news)
    }

    /// The person signed in again: the server took the password, the mailbox works.
    pub fn clear_refused(&self, user_id: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute("UPDATE users SET refused_at = NULL WHERE id = ?1", params![user_id])?;
            Ok(())
        })
    }

    pub fn set_send_limit(&self, user_id: i64, limit: Option<i64>) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute("UPDATE users SET send_limit = ?1 WHERE id = ?2", params![limit, user_id])?;
            Ok(())
        })
    }

    /// Whether a mailbox belongs to a customer (`Some`), with the customer's own daily
    /// limit if the host set one. `None` for the host's own mailboxes: no limit.
    pub fn customer_limit(&self, account_id: i64) -> Result<Option<Option<i64>>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT u.send_limit FROM accounts a JOIN users u ON u.id = a.user_id
                     WHERE a.id = ?1 AND u.origin = 'mailbox'",
                    params![account_id],
                    |row| row.get::<_, Option<i64>>(0),
                )
                .optional()?)
        })
    }

    /// How many emails a mailbox sent on a day (`YYYY-MM-DD`, UTC).
    pub fn sent_on(&self, account_id: i64, day: &str) -> Result<i64> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row("SELECT sent FROM hosted_sends WHERE account_id = ?1 AND day = ?2", params![account_id, day], |row| row.get(0))
                .optional()?
                .unwrap_or(0))
        })
    }

    pub fn add_sent(&self, account_id: i64, day: &str, count: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO hosted_sends (account_id, day, sent) VALUES (?1, ?2, ?3)
                 ON CONFLICT (account_id, day) DO UPDATE SET sent = sent + excluded.sent",
                params![account_id, day, count],
            )?;
            // Yesterday is enough to know; older days only pile up.
            conn.execute("DELETE FROM hosted_sends WHERE day < ?1", params![crate::hosting::day_of(now() - 7 * 86_400)])?;
            Ok(())
        })
    }

    /// Customer mailboxes with Business that work now: what the host pays for.
    pub fn business_mailboxes(&self) -> Result<i64> {
        self.with_conn(|conn| {
            Ok(conn.query_row(
                "SELECT count(*) FROM users WHERE origin = 'mailbox' AND business = 1 AND is_active = 1 AND refused_at IS NULL",
                [],
                |row| row.get(0),
            )?)
        })
    }

    /// The mailboxes a license counts in hosting mode: the host's own and the
    /// customers' with Business. Free mail of the customers is not counted.
    pub fn licensed_mailboxes(&self) -> Result<usize> {
        self.with_conn(|conn| {
            Ok(conn.query_row(
                "SELECT count(*) FROM accounts a JOIN users u ON u.id = a.user_id
                 WHERE a.sync_enabled = 1
                   AND (u.origin != 'mailbox' OR (u.business = 1 AND u.is_active = 1 AND u.refused_at IS NULL))",
                [],
                |row| row.get::<_, i64>(0),
            )? as usize)
        })
    }

    /// Writes down today's number of Business mailboxes; a day keeps its highest.
    pub fn note_usage(&self, day: &str, business: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO hosting_usage (day, business) VALUES (?1, ?2)
                 ON CONFLICT (day) DO UPDATE SET business = max(business, excluded.business)",
                params![day, business],
            )?;
            Ok(())
        })
    }

    /// The highest day of a month (`YYYY-MM`): what the host is billed for.
    pub fn usage_peak(&self, month: &str) -> Result<i64> {
        self.with_conn(|conn| {
            Ok(conn.query_row(
                "SELECT coalesce(max(business), 0) FROM hosting_usage WHERE substr(day, 1, 7) = ?1",
                params![month],
                |row| row.get(0),
            )?)
        })
    }

    /// Points the mailboxes of a customer at a mail server: after the host moved the
    /// domain or set a server of its own for it. Returns the mailboxes that changed:
    /// the pool must drop their connections to the old one.
    pub fn point_space(&self, domain: &str, server: &crate::hosting::Server) -> Result<Vec<i64>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT a.id FROM accounts a JOIN users u ON u.id = a.user_id
                 WHERE u.origin = 'mailbox' AND u.space = ?1 AND a.auth = 'password'
                   AND (a.imap_host != ?2 OR a.imap_port != ?3 OR a.imap_security != ?4 OR coalesce(a.imap_trust, '') != ?5
                     OR a.smtp_host != ?6 OR a.smtp_port != ?7 OR a.smtp_security != ?8 OR coalesce(a.smtp_trust, '') != ?9)",
            )?;
            let values = params![
                domain,
                server.imap_host,
                server.imap_port,
                server.imap_security,
                server.imap_trust,
                server.smtp_host,
                server.smtp_port,
                server.smtp_security,
                server.smtp_trust
            ];
            let changed = stmt.query_map(values, |row| row.get::<_, i64>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
            for id in &changed {
                conn.execute(
                    "UPDATE accounts SET imap_host = ?1, imap_port = ?2, imap_security = ?3, imap_trust = nullif(?4, ''),
                                         smtp_host = ?5, smtp_port = ?6, smtp_security = ?7, smtp_trust = nullif(?8, '')
                     WHERE id = ?9",
                    params![
                        server.imap_host,
                        server.imap_port,
                        server.imap_security,
                        server.imap_trust,
                        server.smtp_host,
                        server.smtp_port,
                        server.smtp_security,
                        server.smtp_trust,
                        id
                    ],
                )?;
            }
            Ok(changed)
        })
    }

    /// The customers' domains, as they are in the database.
    pub fn space_names(&self) -> Result<Vec<String>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare("SELECT DISTINCT space FROM users WHERE origin = 'mailbox' AND space != '' ORDER BY space")?;
            let rows = stmt.query_map([], |row| row.get(0))?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
    }

    /// One person, with all columns, by id.
    pub fn user_by_id(&self, user_id: i64) -> Result<Option<User>> {
        self.with_conn(|conn| {
            Ok(conn.query_row(&format!("SELECT {USER_COLUMNS} FROM users u WHERE u.id = ?1"), params![user_id], row_to_user).optional()?)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::models::{Role, Security};
    use crate::store::users::NewAccount;

    fn mailbox(store: &Store, owner: i64, email: &str) -> i64 {
        store
            .create_account(
                &crate::crypto::MasterKey::for_tests(),
                &NewAccount {
                    user_id: owner,
                    label: email.into(),
                    email: email.into(),
                    color: String::new(),
                    imap_host: "mail.host.test".into(),
                    imap_port: 993,
                    imap_security: Security::Tls,
                    imap_user: email.into(),
                    imap_password: "p".into(),
                    smtp_host: "mail.host.test".into(),
                    smtp_port: 465,
                    smtp_security: Security::Tls,
                    smtp_user: email.into(),
                    smtp_password: "p".into(),
                    imap_trust: None,
                    smtp_trust: None,
                },
            )
            .unwrap()
    }

    #[test]
    fn a_refused_password_closes_sessions_and_stops_the_bill() {
        let store = Store::open_in_memory().unwrap();
        let anna = store.create_mailbox_user("anna@firma.de", true).unwrap();
        let box_id = mailbox(&store, anna, "anna@firma.de");
        store.create_session(anna, "agent", "1.2.3.4").unwrap();
        assert_eq!(store.business_mailboxes().unwrap(), 1);
        assert!(store.hosting_watch(0).unwrap()[&box_id] == Watch { refused: false, awake: true });

        assert!(store.mark_refused(anna).unwrap());
        // Only the first refusal is news: the work is paused once, not every minute.
        assert!(!store.mark_refused(anna).unwrap());
        assert!(store.hosting_watch(0).unwrap()[&box_id].refused);
        assert_eq!(store.destroy_user_sessions(anna).unwrap(), 0, "sessions were closed by the refusal");
        assert_eq!(store.business_mailboxes().unwrap(), 0);
        assert_eq!(store.spaces().unwrap()[0].business, 0);

        store.clear_refused(anna).unwrap();
        assert!(!store.hosting_watch(0).unwrap()[&box_id].refused);
        assert_eq!(store.business_mailboxes().unwrap(), 1);
    }

    #[test]
    fn a_resting_mailbox_is_not_awake() {
        let store = Store::open_in_memory().unwrap();
        let staff = store.create_user("admin", "a long password", Role::Admin).unwrap();
        let own = mailbox(&store, staff, "admin@host.test");
        let free = store.create_mailbox_user("bob@firma.de", false).unwrap();
        let free_box = mailbox(&store, free, "bob@firma.de");
        let paid = store.create_mailbox_user("eve@firma.de", true).unwrap();
        let paid_box = mailbox(&store, paid, "eve@firma.de");
        let later = chrono::Utc::now().timestamp() + 60;
        let watch = store.hosting_watch(later).unwrap();
        // The host's own mailboxes are not the hosting's business.
        assert!(!watch.contains_key(&own));
        assert!(!watch[&free_box].awake, "nobody came lately");
        assert!(watch[&paid_box].awake, "Business keeps it awake: campaigns wait for replies");
        store.create_session(free, "agent", "1.2.3.4").unwrap();
        assert!(store.hosting_watch(0).unwrap()[&free_box].awake);
    }

    #[test]
    fn a_customer_mailbox_counts_its_emails_per_day() {
        let store = Store::open_in_memory().unwrap();
        let staff = store.create_user("admin", "a long password", Role::Admin).unwrap();
        let own = mailbox(&store, staff, "admin@host.test");
        let anna = store.create_mailbox_user("anna@firma.de", false).unwrap();
        let box_id = mailbox(&store, anna, "anna@firma.de");
        assert_eq!(store.customer_limit(own).unwrap(), None, "the host's own mailbox has no limit");
        assert_eq!(store.customer_limit(box_id).unwrap(), Some(None));
        store.set_send_limit(anna, Some(3)).unwrap();
        assert_eq!(store.customer_limit(box_id).unwrap(), Some(Some(3)));
        store.add_sent(box_id, "2026-12-14", 2).unwrap();
        store.add_sent(box_id, "2026-12-14", 1).unwrap();
        assert_eq!(store.sent_on(box_id, "2026-12-14").unwrap(), 3);
        assert_eq!(store.sent_on(box_id, "2099-01-01").unwrap(), 0);
    }

    #[test]
    fn the_bill_is_the_highest_day_and_counts_only_business() {
        let store = Store::open_in_memory().unwrap();
        let staff = store.create_user("admin", "a long password", Role::Admin).unwrap();
        mailbox(&store, staff, "admin@host.test");
        let free = store.create_mailbox_user("bob@firma.de", false).unwrap();
        mailbox(&store, free, "bob@firma.de");
        let paid = store.create_mailbox_user("eve@firma.de", true).unwrap();
        mailbox(&store, paid, "eve@firma.de");
        // The host's own mailbox and the one with Business; free mail is not counted.
        assert_eq!(store.licensed_mailboxes().unwrap(), 2);
        assert_eq!(store.count_active_accounts().unwrap(), 3);

        store.note_usage("2026-12-01", 7).unwrap();
        store.note_usage("2026-12-02", 40).unwrap();
        store.note_usage("2026-12-02", 12).unwrap();
        store.note_usage("2026-12-31", 9).unwrap();
        store.note_usage("2027-01-01", 100).unwrap();
        assert_eq!(store.usage_peak("2026-12").unwrap(), 40, "a day keeps its highest, the month its highest day");
        assert_eq!(store.usage_peak("2026-11").unwrap(), 0);
    }

    #[test]
    fn a_domain_moves_to_its_own_server() {
        let store = Store::open_in_memory().unwrap();
        let anna = store.create_mailbox_user("anna@firma.de", false).unwrap();
        let anna_box = mailbox(&store, anna, "anna@firma.de");
        let eve = store.create_mailbox_user("eve@other.de", false).unwrap();
        mailbox(&store, eve, "eve@other.de");
        let server = crate::hosting::Server {
            domain: "firma.de".into(),
            imap_host: "mail2.host.test".into(),
            imap_port: 143,
            imap_security: "starttls".into(),
            imap_trust: String::new(),
            smtp_host: "smtp2.host.test".into(),
            smtp_port: 587,
            smtp_security: "starttls".into(),
            smtp_trust: String::new(),
        };
        assert_eq!(store.point_space("firma.de", &server).unwrap(), vec![anna_box]);
        // Pointing again changes nothing: the pool keeps its connections.
        assert!(store.point_space("firma.de", &server).unwrap().is_empty());
        let moved = store.all_accounts().unwrap().into_iter().find(|a| a.id == anna_box).unwrap();
        assert_eq!((moved.imap_host.as_str(), moved.imap_port, moved.smtp_host.as_str(), moved.smtp_port), ("mail2.host.test", 143, "smtp2.host.test", 587));
        let other = store.all_accounts().unwrap().into_iter().find(|a| a.email == "eve@other.de").unwrap();
        assert_eq!(other.imap_host, "mail.host.test", "another customer stays where it was");
        assert_eq!(store.space_names().unwrap(), vec!["firma.de", "other.de"]);
    }

    #[test]
    fn a_customer_sees_only_their_own_space() {
        let store = Store::open_in_memory().unwrap();
        let staff = store.create_user("admin", "a long password", Role::Admin).unwrap();
        let anna = store.create_mailbox_user("anna@firma.de", false).unwrap();
        let bob = store.create_mailbox_user("Bob@Firma.de", false).unwrap();
        let eve = store.create_mailbox_user("eve@other.de", true).unwrap();

        let user = |id| store.user_by_id(id).unwrap().unwrap();
        let seen = |id| store.people_for(&user(id)).unwrap().into_iter().map(|u| u.login).collect::<Vec<_>>();
        assert_eq!(seen(anna), vec!["anna@firma.de", "bob@firma.de"]);
        assert_eq!(seen(eve), vec!["eve@other.de"]);
        assert_eq!(seen(staff).len(), 4);
        assert_eq!(store.space_of(anna).unwrap(), store.space_of(bob).unwrap());
        assert_ne!(store.space_of(anna).unwrap(), store.space_of(eve).unwrap());

        assert!(user(anna).mailbox && !user(anna).business && user(anna).space == "firma.de");
        assert!(user(eve).business);
        assert!(!user(staff).mailbox && user(staff).business && user(staff).space.is_empty());
    }

    #[test]
    fn a_mailbox_person_has_no_password_of_ours() {
        let store = Store::open_in_memory().unwrap();
        store.create_mailbox_user("anna@firma.de", false).unwrap();
        // Even a password set by mistake does not open the door: the mailbox decides.
        store.set_password("anna@firma.de", "a long password").unwrap();
        assert!(store.authenticate("anna@firma.de", "a long password").unwrap().is_none());
    }

    #[test]
    fn spaces_are_counted_for_billing() {
        let store = Store::open_in_memory().unwrap();
        let anna = store.create_mailbox_user("anna@firma.de", true).unwrap();
        store.create_mailbox_user("bob@firma.de", false).unwrap();
        store.create_mailbox_user("eve@other.de", true).unwrap();
        store.touch_login(anna).unwrap();
        let spaces = store.spaces().unwrap();
        assert_eq!(spaces[0], Space { domain: "firma.de".into(), mailboxes: 2, business: 1, active: 1 });
        assert_eq!(spaces[1], Space { domain: "other.de".into(), mailboxes: 1, business: 1, active: 0 });
        assert_eq!(store.hosted(Some("firma.de")).unwrap().len(), 2);
        assert!(store.hosted_by_address("ANNA@firma.de").unwrap().is_some_and(|h| h.business && !h.connected));
    }
}
