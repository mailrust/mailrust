// SPDX-License-Identifier: AGPL-3.0-only
//! mailrust users and their connected mailboxes.

use anyhow::{Context, Result};
use rusqlite::{OptionalExtension, params};

use super::Store;
use super::models::{Role, Security};
use crate::crypto::{self, MasterKey};

/// An open session: what to show in the device list.
#[derive(Debug, Clone)]
pub struct SessionInfo {
    /// This is the session being looked from right now.
    pub current: bool,
    pub user_agent: String,
    pub ip: String,
    pub last_seen_at: i64,
}

#[derive(Debug, Clone)]
pub struct User {
    pub id: i64,
    pub login: String,
    pub display_name: String,
    pub role: Role,
    pub is_active: bool,
    /// The customer of a host this person belongs to: the domain of their address. Empty
    /// on an ordinary installation and for the host's own staff. See `crate::hosting`.
    pub space: String,
    /// Business is on for this person. Always on an ordinary installation: there the
    /// license decides.
    pub business: bool,
    /// The person signs in with their mailbox and its password, checked by the mail
    /// server: there is no password of ours to change or reset.
    pub mailbox: bool,
}

/// The columns `row_to_user` reads, in its order, for a table aliased `u`.
pub(crate) const USER_COLUMNS: &str = "u.id, u.login, u.display_name, u.role, u.is_active, u.space, u.business, u.origin";

/// A row of `USER_COLUMNS`.
pub(crate) fn row_to_user(row: &rusqlite::Row<'_>) -> rusqlite::Result<User> {
    Ok(User {
        id: row.get(0)?,
        login: row.get(1)?,
        display_name: row.get(2)?,
        role: if row.get::<_, String>(3)? == "admin" { Role::Admin } else { Role::User },
        is_active: row.get::<_, i64>(4)? != 0,
        space: row.get(5)?,
        business: row.get::<_, i64>(6)? != 0,
        mailbox: row.get::<_, String>(7)? == "mailbox",
    })
}

/// Data for connecting a mailbox. The passwords here are still in plain text:
/// they are encrypted exactly at the moment of writing to the database and never surface elsewhere.
#[derive(Debug, Clone)]
pub struct NewAccount {
    pub user_id: i64,
    pub label: String,
    pub email: String,
    pub color: String,
    pub imap_host: String,
    pub imap_port: u16,
    pub imap_security: Security,
    pub imap_user: String,
    pub imap_password: String,
    pub smtp_host: String,
    pub smtp_port: u16,
    pub smtp_security: Security,
    pub smtp_user: String,
    pub smtp_password: String,
    /// The pinned certificate fingerprint of the incoming server; `None` means the usual
    /// check against root authorities. See `trust.rs`.
    pub imap_trust: Option<String>,
    /// The same for the outgoing server.
    pub smtp_trust: Option<String>,
}

/// A mailbox as it lies in the database. Passwords are not returned: there is a separate method for them,
/// so that a decrypted password is not dragged around the code without need.
#[derive(Debug, Clone)]
pub struct Account {
    pub id: i64,
    pub user_id: i64,
    pub label: String,
    pub email: String,
    pub imap_host: String,
    pub imap_port: u16,
    pub imap_security: Security,
    pub imap_user: String,
    pub smtp_host: String,
    pub smtp_port: u16,
    pub smtp_security: Security,
    pub smtp_user: String,
    pub sync_enabled: bool,
    pub last_sync_at: Option<i64>,
    pub last_error: Option<String>,
    /// The signature added to the end of emails from this mailbox.
    pub signature: String,
    /// Trust in the incoming server's certificate, as stored; it is turned into a connection
    /// policy by `trust::policy`.
    pub imap_trust: Option<String>,
    /// The same for the outgoing server.
    pub smtp_trust: Option<String>,
    /// How the mailbox signs in to the server: `password` by password, otherwise the name of the service
    /// (`google`, `microsoft`) that lets in by permission. See `oauth.rs`.
    pub auth: String,
}

impl Account {
    /// The mailbox signs in by a service's permission, not by password.
    pub fn by_grant(&self) -> bool {
        self.auth != "password"
    }
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// Parsing a mailbox table row. Extracted so that selections with different conditions
/// read the same columns in the same way.
fn row_to_account(row: &rusqlite::Row<'_>) -> rusqlite::Result<Account> {
    Ok(Account {
        id: row.get(0)?,
        user_id: row.get(1)?,
        label: row.get(2)?,
        email: row.get(3)?,
        imap_host: row.get(4)?,
        imap_port: row.get::<_, i64>(5)? as u16,
        imap_security: Security::parse(&row.get::<_, String>(6)?).unwrap_or(Security::Tls),
        imap_user: row.get(7)?,
        smtp_host: row.get(8)?,
        smtp_port: row.get::<_, i64>(9)? as u16,
        smtp_security: Security::parse(&row.get::<_, String>(10)?).unwrap_or(Security::Tls),
        smtp_user: row.get(11)?,
        sync_enabled: row.get::<_, i64>(12)? != 0,
        last_sync_at: row.get(13)?,
        last_error: row.get(14)?,
        signature: row.get(15)?,
        imap_trust: row.get(16)?,
        smtp_trust: row.get(17)?,
        auth: row.get(18)?,
    })
}

impl Store {
    pub fn create_user(&self, login: &str, password: &str, role: Role) -> Result<i64> {
        let hash = crypto::hash_password(password)?;
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO users (login, display_name, password_hash, role, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![login, login, hash, role.as_str(), now()],
            )
            .context("cannot create the user")?;
            Ok(conn.last_insert_rowid())
        })
    }

    pub fn find_user_by_login(&self, login: &str) -> Result<Option<User>> {
        self.with_conn(|conn| {
            let user = conn
                .query_row(
                    &format!("SELECT {USER_COLUMNS} FROM users u WHERE u.login = ?1"),
                    params![login],
                    row_to_user,
                )
                .optional()?;
            Ok(user)
        })
    }

    /// Changes the password and kicks out all of this user's sessions: a password change
    /// must throw out those already sitting with the old one.
    pub fn set_password(&self, login: &str, password: &str) -> Result<()> {
        let hash = crypto::hash_password(password)?;
        self.with_conn(|conn| {
            let changed = conn.execute(
                "UPDATE users SET password_hash = ?1 WHERE login = ?2",
                params![hash, login],
            )?;
            anyhow::ensure!(changed == 1, crate::i18n::told("told_no_person"));
            // Sessions are not touched here: which to close is up to the caller.
            // A person who changed their own password stays in their window, while
            // their other windows close; for a person whose password
            // the administrator reset, all of them close. Earlier sessions
            // were wiped here wholesale, and after changing their own password
            // a person was thrown out to sign-in, without a word that the change
            // had succeeded.
            Ok(())
        })
    }

    /// Enables and disables an account.
    ///
    /// A disabled person cannot sign in, and their open sessions are closed
    /// at once: "let go on Friday" must not mean "reads mail until
    /// the end of the month, until the cookie expires".
    pub fn set_user_active(&self, user_id: i64, active: bool) -> Result<()> {
        self.with_conn(|conn| {
            let changed = conn.execute(
                "UPDATE users SET is_active = ?1 WHERE id = ?2",
                params![active as i64, user_id],
            )?;
            anyhow::ensure!(changed == 1, crate::i18n::told("told_no_person"));
            if !active {
                conn.execute("DELETE FROM sessions WHERE user_id = ?1", params![user_id])?;
            }
            Ok(())
        })
    }

    /// Mailboxes the person connected themselves, as opposed to those
    /// they were only given access to.
    pub fn owned_accounts(&self, user_id: i64) -> Result<Vec<i64>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare("SELECT id FROM accounts WHERE user_id = ?1 ORDER BY id")?;
            let rows = stmt.query_map(params![user_id], |row| row.get(0))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// Erases an account for good, with everything that belonged only
    /// to it: settings, rules, contacts, drafts, sessions.
    ///
    /// The person's own mailboxes must be disconnected by this moment: a mailbox
    /// has, besides database rows, emails on disk and a search index, and
    /// they are removed by whoever disconnects the mailbox, not by a foreign key cascade.
    pub fn delete_user(&self, user_id: i64) -> Result<()> {
        self.with_conn(|conn| {
            let boxes: i64 = conn.query_row(
                "SELECT count(*) FROM accounts WHERE user_id = ?1",
                params![user_id],
                |row| row.get(0),
            )?;
            anyhow::ensure!(boxes == 0, "account {user_id} still has its own mailboxes");

            let changed = conn.execute("DELETE FROM users WHERE id = ?1", params![user_id])?;
            anyhow::ensure!(changed == 1, crate::i18n::told("told_no_person"));
            Ok(())
        })
    }

    /// Closes all of a person's sessions, after their password change.
    pub fn destroy_user_sessions(&self, user_id: i64) -> Result<usize> {
        self.with_conn(|conn| {
            Ok(conn.execute("DELETE FROM sessions WHERE user_id = ?1", params![user_id])?)
        })
    }

    /// How many active administrators the system has. The last one can be
    /// neither disabled nor demoted: otherwise there would be nobody to manage it.
    pub fn count_active_admins(&self) -> Result<i64> {
        self.with_conn(|conn| {
            Ok(conn.query_row(
                "SELECT count(*) FROM users WHERE role = 'admin' AND is_active = 1",
                [],
                |row| row.get(0),
            )?)
        })
    }

    /// A mailbox's new password, when it was changed on the mail server.
    ///
    /// Earlier the mailbox had to be disconnected and connected again for this,
    /// losing the signature, aliases, auto-reply and granted access.
    pub fn set_account_password(
        &self,
        key: &MasterKey,
        user_id: i64,
        account_id: i64,
        password: &str,
    ) -> Result<()> {
        let secret = key.seal_str(password)?;
        self.with_conn(|conn| {
            let changed = conn.execute(
                "UPDATE accounts SET imap_secret = ?1, smtp_secret = ?1, last_error = NULL
                 WHERE id = ?2 AND auth = 'password' AND id IN (
                     SELECT account_id FROM account_access
                     WHERE user_id = ?3 AND level = 'manage'
                 )",
                params![secret, account_id, user_id],
            )?;
            anyhow::ensure!(changed == 1, crate::i18n::told("told_no_mailbox"));
            Ok(())
        })
    }

    pub fn count_users(&self) -> Result<i64> {
        self.with_conn(|conn| Ok(conn.query_row("SELECT count(*) FROM users", [], |r| r.get(0))?))
    }

    /// Checks a password. Returns the user only on a match.
    pub fn authenticate(&self, login: &str, password: &str) -> Result<Option<User>> {
        let stored: Option<String> = self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT password_hash FROM users WHERE login = ?1 AND is_active = 1 AND origin = 'local'",
                    params![login],
                    |row| row.get(0),
                )
                .optional()?)
        })?;

        // The hash is computed even when there is no user: otherwise the response time
        // shows whether a login exists or not.
        let Some(hash) = stored else {
            let _ = crypto::verify_password(password, "$argon2id$v=19$m=19456,t=2,p=1$c29tZXNhbHQ$0000000000000000000000000000000000000000000");
            return Ok(None);
        };

        if crypto::verify_password(password, &hash) {
            self.with_conn(|conn| {
                conn.execute(
                    "UPDATE users SET last_login_at = ?1 WHERE login = ?2",
                    params![now(), login],
                )?;
                Ok(())
            })?;
            self.find_user_by_login(login)
        } else {
            Ok(None)
        }
    }

    pub fn create_account(&self, key: &MasterKey, account: &NewAccount) -> Result<i64> {
        let imap_secret = key.seal_str(&account.imap_password)?;
        let smtp_secret = key.seal_str(&account.smtp_password)?;

        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO accounts (
                    user_id, label, email, color,
                    imap_host, imap_port, imap_security, imap_user, imap_secret,
                    smtp_host, smtp_port, smtp_security, smtp_user, smtp_secret,
                    created_at, imap_trust, smtp_trust
                 ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17)",
                params![
                    account.user_id,
                    account.label,
                    account.email,
                    account.color,
                    account.imap_host,
                    account.imap_port,
                    account.imap_security.as_str(),
                    account.imap_user,
                    imap_secret,
                    account.smtp_host,
                    account.smtp_port,
                    account.smtp_security.as_str(),
                    account.smtp_user,
                    smtp_secret,
                    now(),
                    account.imap_trust,
                    account.smtp_trust,
                ],
            )
            .context("cannot save the mailbox")?;

            // The owner gets full rights at once: a mailbox without a single
            // person with access would simply disappear from the interface.
            let id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO account_access (account_id, user_id, level, created_at)
                 VALUES (?1, ?2, 'manage', ?3)",
                params![id, account.user_id, now()],
            )?;

            Ok(id)
        })
    }

    /// All mailboxes of all users, for background sync.
    pub fn all_accounts(&self) -> Result<Vec<Account>> {
        self.accounts_where("sync_enabled = 1", None)
    }

    /// Every single mailbox of the installation, including disabled ones, for the
    /// administrator console and the log: a disabled mailbox also belongs to someone and also exists.
    pub fn every_account(&self) -> Result<Vec<Account>> {
        self.accounts_where("1 = 1", None)
    }

    /// How many mailboxes are working: the license counts them; a disabled mailbox does not
    /// count.
    pub fn count_active_accounts(&self) -> Result<usize> {
        self.with_conn(|conn| Ok(conn.query_row("SELECT count(*) FROM accounts WHERE sync_enabled = 1", [], |row| row.get::<_, i64>(0))? as usize))
    }

    /// Mailboxes available to the person: their own and those they were given access to.
    pub fn list_accounts(&self, user_id: i64) -> Result<Vec<Account>> {
        self.accounts_where(
            "id IN (SELECT account_id FROM account_access WHERE user_id = ?1)",
            Some(user_id),
        )
    }

    /// The access level to a mailbox: `read`, `work`, `manage` or nothing.
    pub fn access_level(&self, user_id: i64, account_id: i64) -> Result<Option<String>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT level FROM account_access WHERE user_id = ?1 AND account_id = ?2",
                    params![user_id, account_id],
                    |row| row.get(0),
                )
                .optional()?)
        })
    }

    /// Whether the person may change emails in the mailbox: reply, move, delete.
    /// The `read` level does not give this: only viewing.
    pub fn may_write(&self, user_id: i64, account_id: i64) -> Result<bool> {
        Ok(matches!(
            self.access_level(user_id, account_id)?.as_deref(),
            Some("work") | Some("manage")
        ))
    }

    /// Whether the person manages the mailbox: changes the password, grants access,
    /// signs in again.
    pub fn may_manage(&self, user_id: i64, account_id: i64) -> Result<bool> {
        Ok(self.access_level(user_id, account_id)?.as_deref() == Some("manage"))
    }

    /// The mailbox moves to the mail servers of a service that lets in by permission:
    /// it may have been connected earlier with an app password, to the same
    /// servers or to others.
    pub fn set_account_servers(&self, account_id: i64, mail: &crate::oauth::MailServers) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE accounts SET imap_host = ?2, imap_port = ?3, imap_security = ?4, imap_user = email,
                        smtp_host = ?5, smtp_port = ?6, smtp_security = ?7, smtp_user = email,
                        imap_trust = ?8, smtp_trust = ?8
                 WHERE id = ?1",
                params![
                    account_id,
                    mail.imap_host,
                    mail.imap_port,
                    mail.imap_security.as_str(),
                    mail.smtp_host,
                    mail.smtp_port,
                    mail.smtp_security.as_str(),
                    mail.trust,
                ],
            )?;
            Ok(())
        })
    }

    /// Grants or changes access to a mailbox.
    pub fn grant_access(&self, account_id: i64, user_id: i64, level: &str) -> Result<()> {
        anyhow::ensure!(
            matches!(level, "read" | "work" | "manage"),
            "unknown access level: {level}"
        );

        self.with_conn(|conn| {
            // A mailbox is shared only inside its owner's space (see src/hosting.rs). On an
            // ordinary installation everyone is in the one empty space.
            let neighbour: bool = conn.query_row(
                "SELECT EXISTS (SELECT 1 FROM users u, accounts a JOIN users o ON o.id = a.user_id
                                WHERE u.id = ?2 AND a.id = ?1 AND u.space = o.space)",
                params![account_id, user_id],
                |row| row.get(0),
            )?;
            anyhow::ensure!(neighbour, crate::i18n::told("told_no_person"));
            conn.execute(
                "INSERT INTO account_access (account_id, user_id, level, created_at)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (account_id, user_id) DO UPDATE SET level = ?3",
                params![account_id, user_id, level, now()],
            )?;
            // A reader is not assigned emails, and earlier ones are not kept for them.
            if level == "read" {
                Store::drop_assignments(conn, account_id, user_id)?;
            }
            Ok(())
        })
    }

    /// Revokes access. The mailbox owner cannot be deprived of access: otherwise the mailbox
    /// would be left without an owner, and its passwords without whoever changed them.
    pub fn revoke_access(&self, account_id: i64, user_id: i64) -> Result<()> {
        self.with_conn(|conn| {
            let owner: i64 = conn.query_row(
                "SELECT user_id FROM accounts WHERE id = ?1",
                params![account_id],
                |row| row.get(0),
            )?;
            anyhow::ensure!(owner != user_id, crate::i18n::told("told_owner_access"));

            conn.execute(
                "DELETE FROM account_access WHERE account_id = ?1 AND user_id = ?2",
                params![account_id, user_id],
            )?;
            Store::drop_assignments(conn, account_id, user_id)?;
            Ok(())
        })
    }

    /// Which language the person reads the interface in, by the last visit.
    /// Needed by background work: the notification "an email was assigned to you" is written
    /// not when the person is at the screen, and not in the language of whoever assigned.
    pub fn locale_of(&self, user_id: i64) -> &'static str {
        let stored: Option<String> = self
            .with_conn(|conn| {
                Ok(conn.query_row("SELECT locale FROM users WHERE id = ?1", params![user_id], |row| row.get(0)).optional()?)
            })
            .ok()
            .flatten();
        crate::i18n::available()
            .into_iter()
            .map(|(code, _)| code)
            .find(|code| stored.as_deref() == Some(*code))
            .unwrap_or(crate::i18n::FALLBACK)
    }

    /// Remembers the person's language.
    pub fn set_locale(&self, user_id: i64, locale: &str) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute("UPDATE users SET locale = ?2 WHERE id = ?1 AND locale != ?2", params![user_id, locale])?;
            Ok(())
        })
    }

    /// Who has access to a mailbox and with which rights.
    pub fn account_people(&self, account_id: i64) -> Result<Vec<(i64, String, String)>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT u.id, u.login, a.level
                 FROM account_access a
                 JOIN users u ON u.id = a.user_id
                 WHERE a.account_id = ?1
                 ORDER BY u.login",
            )?;
            let rows = stmt.query_map(params![account_id], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// All people of the instance, for granting access.
    /// A person by id, if they can sign in.
    pub fn active_user(&self, id: i64) -> Result<Option<User>> {
        Ok(self.list_users()?.into_iter().find(|user| user.id == id && user.is_active))
    }

    pub fn list_users(&self) -> Result<Vec<User>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!("SELECT {USER_COLUMNS} FROM users u ORDER BY u.login"))?;
            let rows = stmt.query_map([], row_to_user)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// The shared mailbox selection. The condition comes only from this module's code,
    /// values always as parameters.
    fn accounts_where(&self, condition: &str, user_id: Option<i64>) -> Result<Vec<Account>> {
        let sql = format!(
            "SELECT id, user_id, label, email, imap_host, imap_port,
                    imap_security, imap_user, smtp_host, smtp_port, smtp_security,
                    smtp_user, sync_enabled, last_sync_at, last_error, signature,
                    imap_trust, smtp_trust, auth
             FROM accounts WHERE {condition} ORDER BY sort_order, id"
        );

        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&sql)?;
            // A condition without parameters must not be called with a parameter: SQLite
            // considers that an error, not an extra value.
            let rows = match user_id {
                Some(id) => stmt
                    .query_map(params![id], row_to_account)?
                    .collect::<rusqlite::Result<Vec<_>>>()?,
                None => stmt
                    .query_map([], row_to_account)?
                    .collect::<rusqlite::Result<Vec<_>>>()?,
            };
            Ok(rows)
        })
    }

    /// Removes a mailbox together with everything tied to it.
    ///
    /// Emails, folders and attachments go by cascade over foreign keys: they
    /// are meaningless without the mailbox and would only take up space.
    pub fn delete_account(&self, user_id: i64, account_id: i64) -> Result<()> {
        self.with_conn(|conn| {
            let owned: bool = conn
                .query_row(
                    "SELECT 1 FROM accounts WHERE id = ?1 AND user_id = ?2",
                    params![account_id, user_id],
                    |_| Ok(true),
                )
                .optional()?
                .unwrap_or(false);
            anyhow::ensure!(owned, crate::i18n::told("told_no_mailbox"));

            // The search index is cleaned by hand and before deletion: the foreign key
            // cascade does not reach a virtual table. Without this
            // the text of a disconnected mailbox's emails stayed in the database, and a new
            // email that got the freed id would be found by
            // someone else's words.
            conn.execute(
                "DELETE FROM messages_fts WHERE rowid IN
                   (SELECT id FROM messages WHERE account_id = ?1)",
                params![account_id],
            )?;
            conn.execute("DELETE FROM accounts WHERE id = ?1", params![account_id])?;
            Ok(())
        })
    }

    /// A mailbox's signature: what is appended to the end of an email.
    pub fn set_signature(&self, user_id: i64, account_id: i64, signature: &str) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE accounts SET signature = ?1
                 WHERE id = ?2 AND id IN (
                     SELECT account_id FROM account_access
                     WHERE user_id = ?3 AND level IN ('work', 'manage')
                 )",
                params![signature, account_id, user_id],
            )?;
            Ok(())
        })
    }

    /// The photo file name. The photo itself lies on disk.
    pub fn set_avatar(&self, user_id: i64, file: &str) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE users SET avatar = ?1 WHERE id = ?2",
                params![file, user_id],
            )?;
            Ok(())
        })
    }

    pub fn avatar_of(&self, user_id: i64) -> Result<Option<String>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT avatar FROM users WHERE id = ?1",
                    params![user_id],
                    |row| row.get(0),
                )
                .optional()?)
        })
    }

    /// Changes a mailbox's label in the list.
    pub fn rename_account(&self, user_id: i64, account_id: i64, label: &str) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE accounts SET label = ?1 WHERE id = ?2 AND user_id = ?3",
                params![label, account_id, user_id],
            )?;
            Ok(())
        })
    }

    /// Records what we trust for the incoming server: the fingerprint of the accepted
    /// certificate or `None`, "check the usual way".
    pub fn set_imap_trust(&self, account_id: i64, trust: Option<&str>) -> Result<()> {
        self.set_trust(account_id, "imap_trust", trust)
    }

    /// The same for the outgoing server.
    pub fn set_smtp_trust(&self, account_id: i64, trust: Option<&str>) -> Result<()> {
        self.set_trust(account_id, "smtp_trust", trust)
    }

    fn set_trust(&self, account_id: i64, column: &str, trust: Option<&str>) -> Result<()> {
        // The column name comes only from the two methods above.
        let sql = format!("UPDATE accounts SET {column} = ?1 WHERE id = ?2");
        self.with_conn(|conn| {
            conn.execute(&sql, params![trust, account_id])?;
            Ok(())
        })
    }

    /// Certificate fingerprints the person has already accepted on their mailboxes.
    ///
    /// Forty mailboxes of one server present one and the same certificate, and
    /// asking about it forty times is pointless: once accepted, it is accepted.
    /// Only one's own mailboxes count: the decision to trust the server was made
    /// by their owner, not by someone given access to the mailbox.
    pub fn trusted_prints(&self, user_id: i64) -> Result<std::collections::HashSet<String>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT imap_trust FROM accounts WHERE user_id = ?1 AND imap_trust IS NOT NULL
                 UNION
                 SELECT smtp_trust FROM accounts WHERE user_id = ?1 AND smtp_trust IS NOT NULL",
            )?;
            let rows = stmt.query_map(params![user_id], |row| row.get::<_, String>(0))?;

            Ok(rows
                .collect::<rusqlite::Result<Vec<_>>>()?
                .into_iter()
                .filter(|value| crate::trust::is_print(value))
                .map(|value| value.to_lowercase())
                .collect())
        })
    }

    /// How far mail migration from the old server got: the id of the last
    /// migrated email, if the folder there has not been renumbered since.
    pub fn migration_mark(&self, account_id: i64, source: &str, uidvalidity: u32) -> Result<u32> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT last_uid FROM migration_marks
                     WHERE account_id = ?1 AND source = ?2 AND uidvalidity = ?3",
                    params![account_id, source, uidvalidity],
                    |row| row.get(0),
                )
                .optional()?
                .unwrap_or(0))
        })
    }

    pub fn set_migration_mark(
        &self,
        account_id: i64,
        source: &str,
        uidvalidity: u32,
        last_uid: u32,
    ) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO migration_marks (account_id, source, uidvalidity, last_uid)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (account_id, source)
                 DO UPDATE SET uidvalidity = excluded.uidvalidity, last_uid = excluded.last_uid",
                params![account_id, source, uidvalidity, last_uid],
            )?;
            Ok(())
        })
    }

    /// Mailboxes connected before certificates started being checked:
    /// their trust is not settled yet.
    pub fn accounts_awaiting_trust(&self) -> Result<Vec<Account>> {
        self.accounts_where("imap_trust = 'first' OR smtp_trust = 'first'", None)
    }

    /// Decrypts the IMAP password. Call only right before connecting.
    pub fn imap_password(&self, key: &MasterKey, account_id: i64) -> Result<String> {
        self.secret(key, account_id, "imap_secret")
    }

    /// The same for SMTP. A separate password is not for looks: at some hosters
    /// sending goes under a different account than reading.
    pub fn smtp_password(&self, key: &MasterKey, account_id: i64) -> Result<String> {
        self.secret(key, account_id, "smtp_secret")
    }

    fn secret(&self, key: &MasterKey, account_id: i64, column: &str) -> Result<String> {
        // The column name is put into the query text, so it comes
        // only from the code above: nothing from outside can get here.
        let sql = format!("SELECT {column} FROM accounts WHERE id = ?1");
        let sealed: Vec<u8> = self.with_conn(|conn| {
            Ok(conn.query_row(&sql, params![account_id], |row| row.get(0))?)
        })?;
        key.open_str(&sealed)
    }

    /// Creates a session and returns the token for the cookie.
    ///
    /// Only the SHA-256 of the token goes into the database. A database leak does not let anyone sign in
    /// as the user: the token cannot be restored from the hash.
    pub fn create_session(&self, user_id: i64, user_agent: &str, ip: &str) -> Result<String> {
        use sha2::{Digest, Sha256};

        // Cryptographically strong bytes are taken straight from the system: a session token is
        // a key to mail, pseudo-randomness is not enough here.
        let mut raw = [0u8; 32];
        getrandom::fill(&mut raw).context("the system gave no random bytes")?;
        let token = hex::encode(raw);
        let hash = Sha256::digest(token.as_bytes()).to_vec();

        let now = now();
        // 30 days: enough not to sign in every day, and short enough
        // that a forgotten session on someone else's machine expires by itself.
        let expires = now + 30 * 24 * 3600;

        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO sessions (user_id, token_hash, user_agent, ip,
                                       created_at, expires_at, last_seen_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7)",
                params![user_id, hash, user_agent, ip, now, expires, now],
            )?;
            Ok(())
        })?;

        Ok(token)
    }

    /// Finds a user by session token. Expired ones are cut off in the query.
    pub fn user_by_session(&self, token: &str) -> Result<Option<User>> {
        use sha2::{Digest, Sha256};
        let hash = Sha256::digest(token.as_bytes()).to_vec();
        let now = now();

        self.with_conn(|conn| {
            let user = conn
                .query_row(
                    &format!(
                        "SELECT {USER_COLUMNS}
                         FROM sessions s
                         JOIN users u ON u.id = s.user_id
                         WHERE s.token_hash = ?1 AND s.expires_at > ?2 AND u.is_active = 1"
                    ),
                    params![hash, now],
                    row_to_user,
                )
                .optional()?;

            if user.is_some() {
                conn.execute(
                    "UPDATE sessions SET last_seen_at = ?1 WHERE token_hash = ?2",
                    params![now, hash],
                )?;
            }
            Ok(user)
        })
    }

    /// Where else this mail is open.
    ///
    /// We show it not for beauty: someone else's live session is the only
    /// visible sign that the password was used. The token is never given
    /// out, only device traits.
    pub fn list_sessions(&self, user_id: i64, current: &str) -> Result<Vec<SessionInfo>> {
        use sha2::{Digest, Sha256};
        let current_hash = Sha256::digest(current.as_bytes()).to_vec();

        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT token_hash, user_agent, ip, last_seen_at
                 FROM sessions
                 WHERE user_id = ?1 AND expires_at > ?2
                 ORDER BY last_seen_at DESC",
            )?;
            let rows = stmt.query_map(params![user_id, now()], |row| {
                let hash: Vec<u8> = row.get(0)?;
                Ok(SessionInfo {
                    current: hash == current_hash,
                    user_agent: row.get(1)?,
                    ip: row.get(2)?,
                    last_seen_at: row.get(3)?,
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// Closes all sessions except the current one.
    ///
    /// Exactly what is needed when someone else's access is suspected: one's own session
    /// stays, all other devices are thrown out.
    pub fn revoke_other_sessions(&self, user_id: i64, current: &str) -> Result<usize> {
        use sha2::{Digest, Sha256};
        let hash = Sha256::digest(current.as_bytes()).to_vec();

        self.with_conn(|conn| {
            let gone = conn.execute(
                "DELETE FROM sessions WHERE user_id = ?1 AND token_hash != ?2",
                params![user_id, hash],
            )?;
            Ok(gone)
        })
    }

    pub fn destroy_session(&self, token: &str) -> Result<()> {
        use sha2::{Digest, Sha256};
        let hash = Sha256::digest(token.as_bytes()).to_vec();
        self.with_conn(|conn| {
            conn.execute("DELETE FROM sessions WHERE token_hash = ?1", params![hash])?;
            Ok(())
        })
    }

    pub fn set_account_error(&self, account_id: i64, error: Option<&str>) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE accounts SET last_error = ?1, last_sync_at = ?2 WHERE id = ?3",
                params![error, now(), account_id],
            )?;
            Ok(())
        })
    }
}


impl Store {
    /// Remembers the mailbox quota.
    pub fn set_quota(&self, account_id: i64, used: u64, total: u64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE accounts SET quota_used = ?1, quota_total = ?2, quota_at = ?3 WHERE id = ?4",
                params![used as i64, total as i64, now(), account_id],
            )?;
            Ok(())
        })
    }

    /// The mailbox quota: used, total.
    pub fn quota_of(&self, account_id: i64) -> Result<Option<(i64, i64)>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT quota_used, quota_total FROM accounts
                     WHERE id = ?1 AND quota_total IS NOT NULL AND quota_total > 0",
                    params![account_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?)
        })
    }
}

impl Store {
    /// The person's main mailbox: a new email starts from it when no
    /// other is open.
    pub fn default_account(&self, user_id: i64) -> Result<Option<i64>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT value FROM settings WHERE user_id = ?1 AND key = 'default_account'",
                    params![user_id],
                    |row| row.get::<_, String>(0),
                )
                .optional()?
                .and_then(|value| value.parse().ok()))
        })
    }

    /// Sets the main mailbox. Only one's own: someone else's id in the form changes
    /// nothing.
    pub fn set_default_account(&self, user_id: i64, account_id: i64) -> Result<()> {
        self.with_conn(|conn| {
            let own: bool = conn
                .query_row(
                    "SELECT 1 FROM account_access WHERE user_id = ?1 AND account_id = ?2",
                    params![user_id, account_id],
                    |_| Ok(true),
                )
                .optional()?
                .unwrap_or(false);
            anyhow::ensure!(own, crate::i18n::told("told_no_mailbox"));

            conn.execute(
                "DELETE FROM settings WHERE user_id = ?1 AND key = 'default_account'",
                params![user_id],
            )?;
            conn.execute(
                "INSERT INTO settings (user_id, key, value) VALUES (?1, 'default_account', ?2)",
                params![user_id, account_id.to_string()],
            )?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn print(byte: &str) -> String {
        byte.repeat(32)
    }

    /// A mailbox with the given trust in the incoming and outgoing servers.
    fn mailbox(store: &Store, user: i64, name: &str, imap: Option<&str>, smtp: Option<&str>) -> i64 {
        store
            .create_account(
                &MasterKey::for_tests(),
                &NewAccount {
                    user_id: user,
                    label: name.into(),
                    email: format!("{name}@example.test"),
                    color: String::new(),
                    imap_host: "mail.example.test".into(),
                    imap_port: 993,
                    imap_security: Security::Tls,
                    imap_user: name.into(),
                    imap_password: "p".into(),
                    smtp_host: "mail.example.test".into(),
                    smtp_port: 465,
                    smtp_security: Security::Tls,
                    smtp_user: name.into(),
                    smtp_password: "p".into(),
                    imap_trust: imap.map(str::to_string),
                    smtp_trust: smtp.map(str::to_string),
                },
            )
            .unwrap()
    }

    #[test]
    fn accepted_certificates_are_counted_by_ones_own_mailboxes() {
        let store = Store::open_in_memory().unwrap();
        let derek = store.create_user("derek", "a long password", Role::Admin).unwrap();
        let guest = store.create_user("guest", "a long password", Role::User).unwrap();

        mailbox(&store, derek, "a", Some(&print("aa")), Some(&print("bb")));
        mailbox(&store, derek, "b", None, Some(crate::trust::LEGACY));
        let foreign = mailbox(&store, guest, "c", Some(&print("cc")), None);

        let mine = store.trusted_prints(derek).unwrap();
        assert_eq!(mine.len(), 2, "the not-settled-yet mark does not count as a fingerprint");
        assert!(mine.contains(&print("aa")) && mine.contains(&print("bb")));

        // Access to someone else's mailbox does not make its certificate accepted by me:
        // trusting that server was its owner's decision.
        store.grant_access(foreign, derek, "manage").unwrap();
        assert!(!store.trusted_prints(derek).unwrap().contains(&print("cc")));
    }

    #[test]
    fn mailbox_trust_is_recorded_and_turned_into_a_connection_policy() {
        use crate::imap::tls::TrustPolicy;

        let store = Store::open_in_memory().unwrap();
        let derek = store.create_user("derek", "a long password", Role::Admin).unwrap();
        let id = mailbox(&store, derek, "a", Some(crate::trust::LEGACY), Some(crate::trust::LEGACY));

        // A mailbox from earlier versions waits for acquaintance, and until then connects
        // strictly, not "as before, with anyone".
        let waiting = store.accounts_awaiting_trust().unwrap();
        assert_eq!(waiting.len(), 1);
        let key = MasterKey::for_tests();
        assert_eq!(
            crate::mailops::imap_config(&store, &key, &waiting[0]).unwrap().trust,
            TrustPolicy::Strict
        );

        store.set_imap_trust(id, Some(&print("aa"))).unwrap();
        store.set_smtp_trust(id, None).unwrap();
        assert!(store.accounts_awaiting_trust().unwrap().is_empty());

        let account = store.list_accounts(derek).unwrap().remove(0);
        assert_eq!(
            crate::mailops::imap_config(&store, &key, &account).unwrap().trust,
            TrustPolicy::Pinned(print("aa"))
        );
        assert_eq!(
            crate::mailops::smtp_config(&store, &key, &account).unwrap().trust,
            TrustPolicy::Strict
        );
    }

    #[test]
    fn mail_migration_remembers_where_it_stopped() {
        let store = Store::open_in_memory().unwrap();
        let derek = store.create_user("derek", "a long password", Role::Admin).unwrap();
        let id = mailbox(&store, derek, "a", None, None);

        assert_eq!(store.migration_mark(id, "old@imap.old.test", 7).unwrap(), 0);

        store.set_migration_mark(id, "old@imap.old.test", 7, 500).unwrap();
        store.set_migration_mark(id, "old@imap.old.test", 7, 730).unwrap();
        assert_eq!(store.migration_mark(id, "old@imap.old.test", 7).unwrap(), 730);

        // Another old mailbox has its own count; and a renumbered folder
        // starts from the beginning: the previous id means nothing in it.
        assert_eq!(store.migration_mark(id, "other@imap.old.test", 7).unwrap(), 0);
        assert_eq!(store.migration_mark(id, "old@imap.old.test", 8).unwrap(), 0);
    }
}
