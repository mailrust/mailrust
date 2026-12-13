// SPDX-License-Identifier: AGPL-3.0-only
//! Attachments: installation settings and antivirus verdicts.

use anyhow::Result;
use rusqlite::params;

use super::Store;

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// How long a "clean" verdict is trusted. Virus databases are updated, and a file
/// the antivirus did not know a week ago it may know today.
pub const CLEAN_FOR: i64 = 7 * 86400;

/// Installation setting: the antivirus address (clamd).
const CLAMD: &str = "clamd";

/// Installation setting: do not allow downloading programs from emails.
const BLOCK: &str = "files_block";

/// An antivirus verdict on an email file, as remembered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub index: usize,
    /// `clean`, `infected` or `big`.
    pub verdict: String,
    /// The name of what was found, for `infected`.
    pub name: String,
}

impl Store {
    /// The antivirus address as the administrator saved it. Empty means not connected.
    pub fn clamd(&self) -> String {
        self.global_setting(CLAMD).ok().flatten().unwrap_or_default().trim().to_string()
    }

    pub fn set_clamd(&self, address: &str) -> Result<()> {
        let address = address.trim();
        self.set_global_setting(CLAMD, (!address.is_empty()).then_some(address))
    }

    /// Whether downloading executable things from emails is forbidden.
    pub fn files_blocked(&self) -> bool {
        self.global_setting(BLOCK).ok().flatten().as_deref() == Some("1")
    }

    pub fn set_files_blocked(&self, on: bool) -> Result<()> {
        self.set_global_setting(BLOCK, on.then_some("1"))
    }

    /// Verdicts that can still be trusted: "infected" always, the others
    /// while fresh.
    pub fn file_checks(&self, message_id: i64) -> Result<Vec<Check>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT idx, verdict, name FROM file_checks
                 WHERE message_id = ?1 AND (verdict = 'infected' OR checked_at >= ?2)
                 ORDER BY idx",
            )?;
            let rows = stmt.query_map(params![message_id, now() - CLEAN_FOR], |row| {
                Ok(Check { index: row.get::<_, i64>(0)? as usize, verdict: row.get(1)?, name: row.get(2)? })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// Remembers a verdict. The email may already be gone: then there is nothing to remember.
    pub fn note_file_check(&self, message_id: i64, index: usize, verdict: &str, name: &str) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO file_checks (message_id, idx, verdict, name, checked_at)
                 SELECT ?1, ?2, ?3, ?4, ?5 WHERE EXISTS (SELECT 1 FROM messages WHERE id = ?1)
                 ON CONFLICT (message_id, idx) DO UPDATE SET verdict = ?3, name = ?4, checked_at = ?5",
                params![message_id, index as i64, verdict, name, now()],
            )?;
            Ok(())
        })
    }

    /// Forgets verdicts when the antivirus was replaced or turned off: the new one
    /// does not own someone else's verdicts.
    pub fn forget_file_checks(&self) -> Result<usize> {
        self.with_conn(|conn| Ok(conn.execute("DELETE FROM file_checks", [])?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::messages::NewMessage;
    use crate::store::models::{FolderRole, Role, Security};
    use crate::store::users::NewAccount;

    /// An email in the mailbox, so verdicts have something to belong to.
    fn letter(store: &Store) -> i64 {
        let user = store.create_user("derek", "long-enough-pass", Role::Admin).unwrap();
        let account = store
            .create_account(
                &crate::crypto::MasterKey::for_tests(),
                &NewAccount {
                    user_id: user,
                    label: "derek".into(),
                    email: "derek@fornax.test".into(),
                    color: "#000000".into(),
                    imap_host: "127.0.0.1".into(),
                    imap_port: 993,
                    imap_security: Security::Tls,
                    imap_user: "derek".into(),
                    imap_password: "p".into(),
                    smtp_host: "127.0.0.1".into(),
                    smtp_port: 465,
                    smtp_security: Security::Tls,
                    smtp_user: "derek".into(),
                    smtp_password: "p".into(),
                    imap_trust: None,
                    smtp_trust: None,
                },
            )
            .unwrap();
        let inbox = store.upsert_folder(account, "INBOX", "INBOX", "/", Some(FolderRole::Inbox), true, Some(1)).unwrap().0;
        store
            .upsert_message(&NewMessage {
                account_id: account,
                folder_id: inbox,
                uid: 1,
                subject: "Invoice".into(),
                from_addr: "tom@becker.test".into(),
                received_at: 1_700_000_000,
                message_id: Some("<a@x.test>".into()),
                ..NewMessage::default()
            })
            .unwrap()
    }

    #[test]
    fn attachment_settings_forbid_nothing_by_default() {
        let store = Store::open_in_memory().unwrap();
        assert_eq!((store.clamd(), store.files_blocked()), (String::new(), false));
        store.set_clamd(" 127.0.0.1:3310 ").unwrap();
        store.set_files_blocked(true).unwrap();
        assert_eq!((store.clamd().as_str(), store.files_blocked()), ("127.0.0.1:3310", true));
        store.set_clamd("").unwrap();
        store.set_files_blocked(false).unwrap();
        assert_eq!((store.clamd(), store.files_blocked()), (String::new(), false));
    }

    #[test]
    fn a_verdict_is_kept_while_fresh_and_an_infected_one_forever() {
        let store = Store::open_in_memory().unwrap();
        let letter = letter(&store);

        assert!(store.file_checks(letter).unwrap().is_empty());
        store.note_file_check(letter, 0, "clean", "").unwrap();
        store.note_file_check(letter, 2, "infected", "Eicar-Signature").unwrap();
        store.note_file_check(letter, 1, "big", "").unwrap();
        let brief = |checks: Vec<Check>| checks.into_iter().map(|c| (c.index, c.verdict, c.name)).collect::<Vec<_>>();
        assert_eq!(brief(store.file_checks(letter).unwrap()), vec![(0, "clean".into(), String::new()), (1, "big".into(), String::new()), (2, "infected".into(), "Eicar-Signature".into())]);

        // A recheck overwrites the earlier verdict.
        store.note_file_check(letter, 0, "infected", "Late.Find").unwrap();
        assert_eq!(store.file_checks(letter).unwrap()[0].name, "Late.Find");
        store.note_file_check(letter, 0, "clean", "").unwrap();

        // A clean verdict ages, an infected one does not.
        store.with_conn(|conn| Ok(conn.execute("UPDATE file_checks SET checked_at = checked_at - ?1", [CLEAN_FOR + 60])?)).unwrap();
        assert_eq!(brief(store.file_checks(letter).unwrap()), vec![(2, "infected".into(), "Eicar-Signature".into())]);

        // A missing email gets no verdict; an erased email takes its verdicts with it.
        store.note_file_check(999, 0, "clean", "").unwrap();
        assert!(store.file_checks(999).unwrap().is_empty());
        store.with_conn(|conn| Ok(conn.execute("DELETE FROM messages WHERE id = ?1", [letter])?)).unwrap();
        assert_eq!(store.with_conn(|conn| Ok(conn.query_row("SELECT count(*) FROM file_checks", [], |row| row.get::<_, i64>(0))?)).unwrap(), 0);

        store.note_file_check(letter, 0, "clean", "").unwrap();
        assert_eq!(store.forget_file_checks().unwrap(), 0);
    }
}
