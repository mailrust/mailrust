// SPDX-License-Identifier: AGPL-3.0-only
//! The shared directory: addresses everyone knows.
//!
//! Two parts. Recorded by hand (`shared_contacts`): a supplier, a bank,
//! accounting: what was learned once and nobody wants to learn again for each
//! person. And one's own: the installation's people with the addresses of the mailboxes they
//! reply in: they are not in the table, they come from the mailboxes themselves.
//!
//! Anyone can add to the directory; edit and remove: whoever
//! added it, and the administrator: someone else's record is not silently rewritten. A record by hand
//! does not override the name of one's own person at all: otherwise anyone could
//! rename a colleague for everyone else.

use anyhow::Result;
use rusqlite::{OptionalExtension, params};

use super::Store;
use super::contacts::Contact;

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// How many hand-made records the directory keeps. It is a book of shared addresses, not
/// a dump of everyone ever written to: past the limit people stop
/// reading it, and its suggestions start getting in the way.
pub const DIRECTORY_MAX: i64 = 2000;

/// An installation setting: whether to show one's own people in the directory.
const STAFF_SHOWN: &str = "directory_staff";

/// Where a directory record comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// The address of a mailbox where one person replies: it is that person.
    Staff,
    /// A mailbox where several people reply: info@, sales@.
    Mailbox,
    /// Recorded by hand and unrelated to the installation's mailboxes.
    Shared,
}

/// A directory record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// The hand-made record id; zero means nothing was written by hand about this address.
    pub id: i64,
    pub email: String,
    pub name: String,
    pub company: String,
    pub notes: String,
    pub kind: Kind,
    /// Whose mailbox this is if one person replies in it; otherwise zero.
    pub person: i64,
    /// Who recorded it by hand, for the right to edit; zero means nobody or that
    /// person no longer exists.
    pub added_by: i64,
    /// What their name is: to show whom to go to with a correction.
    pub added_name: String,
    /// The space the record belongs to (see `crate::hosting`): empty on an ordinary
    /// installation.
    pub space: String,
}

impl Entry {
    /// Whether the person may edit the record: the author and the administrator.
    pub fn editable_by(&self, user_id: i64, admin: bool) -> bool {
        self.id != 0 && (admin || (self.added_by != 0 && self.added_by == user_id))
    }

    /// Whether the record fits the search words: each word must be found in
    /// the name, the address or the workplace.
    fn matches(&self, words: &[String]) -> bool {
        if words.is_empty() {
            return true;
        }
        let hay = format!("{}\n{}\n{}", self.name, self.email, self.company).to_lowercase();
        words.iter().all(|word| hay.contains(word.as_str()))
    }

    /// What the record is ordered by in the list: by name, without a name by address.
    fn rank(&self) -> (String, String) {
        let lead = if self.name.is_empty() { &self.email } else { &self.name };
        (lead.to_lowercase(), self.email.clone())
    }
}

impl Store {
    /// Whether to show the installation's people and their mailbox addresses in the directory.
    /// By default, yes: in one office that is the main content of the
    /// directory. The administrator turns it off.
    pub fn directory_staff(&self) -> bool {
        self.global_setting(STAFF_SHOWN).ok().flatten().as_deref() != Some("0")
    }

    /// "Show" means there is no setting at all: that way a new installation and one where
    /// the switch was never touched are indistinguishable.
    pub fn set_directory_staff(&self, on: bool) -> Result<()> {
        self.set_global_setting(STAFF_SHOWN, if on { None } else { Some("0") })
    }

    /// The directory: one's own people (if shown) and hand-made records, by
    /// name. `words` are search words over the name, address and workplace.
    ///
    /// Filtering and ordering happen here, not in the query: a record about one's own person
    /// is assembled from two tables, and the search must run over the assembled one. The book
    /// is small by construction (`DIRECTORY_MAX`), going through it takes a fraction of
    /// a millisecond.
    ///
    /// The directory is one per space (see `crate::hosting`): a host's customer sees
    /// their own people and records, never another customer's.
    pub fn directory(&self, space: &str, words: &str) -> Result<Vec<Entry>> {
        let staff = self.directory_staff();
        let words: Vec<String> = words.split_whitespace().map(str::to_lowercase).collect();

        let mut entries = self.with_conn(|conn| {
            let mut entries: Vec<Entry> = Vec::new();

            if staff {
                // Whoever replies in a mailbox stands behind its address. Someone
                // who only reads is not an email's addressee.
                let mut stmt = conn.prepare(
                    "SELECT a.email, p.id,
                            CASE WHEN trim(p.display_name) != '' THEN trim(p.display_name) ELSE p.login END
                     FROM accounts a
                     JOIN account_access x ON x.account_id = a.id AND x.level IN ('work', 'manage')
                     JOIN users p ON p.id = x.user_id AND p.is_active = 1
                     WHERE a.sync_enabled = 1 AND p.space = ?1
                     ORDER BY a.id, p.id",
                )?;
                let rows = stmt
                    .query_map(params![space], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?, row.get::<_, String>(2)?)))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                for (email, person, name) in rows {
                    let email = email.trim().to_lowercase();
                    match entries.iter_mut().find(|entry| entry.email == email) {
                        // The same person connected the address twice: still one person.
                        Some(known) if known.person == person => {}
                        // Several people reply in the mailbox (or one address
                        // was connected by them separately): it is a shared mailbox, and it cannot
                        // have one person's name.
                        Some(known) => {
                            known.kind = Kind::Mailbox;
                            known.person = 0;
                            known.name.clear();
                        }
                        None => entries.push(Entry {
                            id: 0,
                            email,
                            name,
                            company: String::new(),
                            notes: String::new(),
                            kind: Kind::Staff,
                            person,
                            added_by: 0,
                            added_name: String::new(),
                            space: space.to_string(),
                        }),
                    }
                }
            }

            let mut stmt = conn.prepare(
                "SELECT s.id, s.email, s.display_name, s.company, s.notes, s.added_by,
                        COALESCE(CASE WHEN trim(u.display_name) != '' THEN trim(u.display_name) ELSE u.login END, '')
                 FROM shared_contacts s
                 LEFT JOIN users u ON u.id = s.added_by
                 WHERE s.space = ?2
                 ORDER BY s.id
                 LIMIT ?1",
            )?;
            let rows = stmt
                .query_map(params![DIRECTORY_MAX, space], |row| {
                    Ok(Entry {
                        id: row.get(0)?,
                        email: row.get::<_, String>(1)?.to_lowercase(),
                        name: row.get(2)?,
                        company: row.get(3)?,
                        notes: row.get(4)?,
                        kind: Kind::Shared,
                        person: 0,
                        added_by: row.get::<_, Option<i64>>(5)?.unwrap_or(0),
                        added_name: row.get(6)?,
                        space: space.to_string(),
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            for written in rows {
                match entries.iter_mut().find(|entry| entry.email == written.email) {
                    // A hand-made record about one's own mailbox's address supplements it:
                    // the workplace, a note. The person's name stays their
                    // own; it is the record that gives a shared mailbox its name.
                    Some(own) => {
                        own.id = written.id;
                        own.company = written.company;
                        own.notes = written.notes;
                        own.added_by = written.added_by;
                        own.added_name = written.added_name;
                        if own.kind == Kind::Mailbox {
                            own.name = written.name;
                        }
                    }
                    None => entries.push(written),
                }
            }
            Ok(entries)
        })?;

        entries.retain(|entry| entry.matches(&words));
        entries.sort_by_cached_key(Entry::rank);
        Ok(entries)
    }

    /// Records an address in the directory or edits a record. Editing is allowed for
    /// whoever recorded it and the administrator.
    #[allow(clippy::too_many_arguments)]
    pub fn save_shared(&self, user_id: i64, admin: bool, id: Option<i64>, email: &str, name: &str, company: &str, notes: &str) -> Result<i64> {
        let email = email.trim().to_lowercase();
        anyhow::ensure!(super::contacts::looks_like_address(&email), crate::i18n::told("told_address"));
        let cut = |text: &str, max: usize| -> String { text.trim().chars().take(max).collect() };
        let (name, company, notes) = (cut(name, 200), cut(company, 200), cut(notes, 2000));
        let space = self.space_of(user_id)?.unwrap_or_default();

        self.with_conn(|conn| {
            let taken: Option<i64> =
                conn.query_row("SELECT id FROM shared_contacts WHERE email = ?1 AND space = ?2", params![email, space], |row| row.get(0)).optional()?;
            match id {
                Some(id) => {
                    anyhow::ensure!(taken.is_none_or(|found| found == id), crate::i18n::told("told_shared_exists"));
                    let changed = conn.execute(
                        "UPDATE shared_contacts SET email = ?1, display_name = ?2, company = ?3, notes = ?4, updated_at = ?5
                         WHERE id = ?6 AND (?7 OR added_by = ?8) AND space = ?9",
                        params![email, name, company, notes, now(), id, admin, user_id, space],
                    )?;
                    anyhow::ensure!(changed == 1, crate::i18n::told("told_shared_rights"));
                    Ok(id)
                }
                None => {
                    anyhow::ensure!(taken.is_none(), crate::i18n::told("told_shared_exists"));
                    let have: i64 = conn.query_row("SELECT count(*) FROM shared_contacts WHERE space = ?1", params![space], |row| row.get(0))?;
                    anyhow::ensure!(have < DIRECTORY_MAX, crate::i18n::told("told_shared_full"));
                    conn.execute(
                        "INSERT INTO shared_contacts (email, display_name, company, notes, added_by, created_at, updated_at, space)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6, ?7)",
                        params![email, name, company, notes, user_id, now(), space],
                    )?;
                    Ok(conn.last_insert_rowid())
                }
            }
        })
    }

    /// A directory record by id, as it lies in the table.
    pub fn shared_by_id(&self, id: i64) -> Result<Option<Entry>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT id, email, display_name, company, notes, added_by, space FROM shared_contacts WHERE id = ?1",
                    params![id],
                    |row| {
                        Ok(Entry {
                            id: row.get(0)?,
                            email: row.get(1)?,
                            name: row.get(2)?,
                            company: row.get(3)?,
                            notes: row.get(4)?,
                            kind: Kind::Shared,
                            person: 0,
                            added_by: row.get::<_, Option<i64>>(5)?.unwrap_or(0),
                            added_name: String::new(),
                            space: row.get(6)?,
                        })
                    },
                )
                .optional()?)
        })
    }

    /// Removes a record from the directory: whoever recorded it, or the administrator.
    /// Returns the removed one: it can be recorded again with it ("undo").
    pub fn drop_shared(&self, user_id: i64, admin: bool, id: i64) -> Result<Option<Entry>> {
        let Some(found) = self.shared_by_id(id)? else {
            return Ok(None);
        };
        // Another space's record is not there for this person at all.
        if Some(&found.space) != self.space_of(user_id)?.as_ref() {
            return Ok(None);
        }
        anyhow::ensure!(found.editable_by(user_id, admin), crate::i18n::told("told_shared_rights"));
        self.with_conn(|conn| Ok(conn.execute("DELETE FROM shared_contacts WHERE id = ?1", params![id])?))?;
        Ok(Some(found))
    }

    /// Brings back a removed record, with the same author. The address may have been
    /// recorded anew in the meantime: then the new record stays as it is.
    pub fn restore_shared(&self, entry: &Entry) -> Result<()> {
        self.with_conn(|conn| {
            // The author may have been deleted in the meantime: the record
            // comes back ownerless instead of failing on the foreign key.
            conn.execute(
                "INSERT OR IGNORE INTO shared_contacts (email, display_name, company, notes, added_by, created_at, updated_at, space)
                 VALUES (?1, ?2, ?3, ?4, (SELECT id FROM users WHERE id = ?5), ?6, ?6, ?7)",
                params![entry.email, entry.name, entry.company, entry.notes, entry.added_by, now(), entry.space],
            )?;
            Ok(())
        })
    }

    /// Address field suggestions from the directory, in addition to one's own book.
    /// A person's own addresses are not suggested to them: people rarely write to themselves,
    /// and those addresses would always take a place in the short suggestion list.
    pub fn suggest_shared(&self, user_id: i64, query: &str, limit: usize) -> Result<Vec<Entry>> {
        let space = self.space_of(user_id)?.unwrap_or_default();
        Ok(self.directory(&space, query)?.into_iter().filter(|entry| entry.person != user_id).take(limit).collect())
    }

    /// Names by address from the directory, to label recipient chips where
    /// one's own book does not know the name. The addresses in the answer are lowercase.
    pub fn shared_names(&self, space: &str, emails: &[String]) -> Result<Vec<(String, String)>> {
        if emails.is_empty() {
            return Ok(Vec::new());
        }
        let wanted: Vec<String> = emails.iter().take(60).map(|email| email.trim().to_lowercase()).collect();
        Ok(self
            .directory(space, "")?
            .into_iter()
            .filter(|entry| !entry.name.is_empty() && wanted.contains(&entry.email))
            .map(|entry| (entry.email, entry.name))
            .collect())
    }

    /// The directory as vCards, in the same form as one's own book.
    pub fn directory_cards(&self, space: &str) -> Result<Vec<Contact>> {
        Ok(self
            .directory(space, "")?
            .into_iter()
            .map(|entry| Contact { email: entry.email, name: entry.name, company: entry.company, notes: entry.notes })
            .collect())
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
                    label: "my private tag".into(),
                    email: email.into(),
                    color: "#000000".into(),
                    imap_host: "127.0.0.1".into(),
                    imap_port: 993,
                    imap_security: Security::Tls,
                    imap_user: email.into(),
                    imap_password: "p".into(),
                    smtp_host: "127.0.0.1".into(),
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

    fn stand() -> (Store, i64, i64) {
        let store = Store::open_in_memory().unwrap();
        let derek = store.create_user("derek", "long-enough-pass", Role::Admin).unwrap();
        let olga = store.create_user("olga", "long-enough-pass", Role::User).unwrap();
        store.with_conn(|conn| Ok(conn.execute("UPDATE users SET display_name = 'Olga Vershinina' WHERE id = ?1", [olga])?)).unwrap();
        (store, derek, olga)
    }

    fn brief(entries: &[Entry]) -> Vec<(&str, &str, &'static str)> {
        let kind = |entry: &Entry| match entry.kind {
            Kind::Staff => "staff",
            Kind::Mailbox => "mailbox",
            Kind::Shared => "shared",
        };
        entries.iter().map(|e| (e.email.as_str(), e.name.as_str(), kind(e))).collect()
    }

    fn found(store: &Store, words: &str) -> Vec<String> {
        store.directory("", words).unwrap().into_iter().map(|e| e.email).collect()
    }

    #[test]
    fn the_directory_knows_its_own_people_by_mailboxes() {
        let (store, derek, olga) = stand();
        mailbox(&store, derek, "Derek@Fornax.test");
        mailbox(&store, olga, "olga@fornax.test");
        let info = mailbox(&store, derek, "info@fornax.test");

        // One person's mailbox is that person, under their own name; the mailbox label
        // written for oneself does not go outside.
        let all = store.directory("", "").unwrap();
        assert_eq!(brief(&all), vec![("derek@fornax.test", "derek", "staff"), ("info@fornax.test", "derek", "staff"), ("olga@fornax.test", "Olga Vershinina", "staff")]);
        assert_eq!((all[0].person, all[2].person, all[0].id), (derek, olga, 0));

        // A reader does not become an addressee; a second person replying makes the mailbox shared.
        store.grant_access(info, olga, "read").unwrap();
        assert_eq!(store.directory("", "info@").unwrap()[0].kind, Kind::Staff);
        store.grant_access(info, olga, "work").unwrap();
        let shared = store.directory("", "info@").unwrap();
        assert_eq!((brief(&shared), shared[0].person), (vec![("info@fornax.test", "", "mailbox")], 0));

        // Search is by name and address, words in any order, case does not matter.
        assert_eq!(found(&store, "vershin"), vec!["olga@fornax.test"]);
        assert_eq!(found(&store, "VERSHININA olga"), vec!["olga@fornax.test"]);
        assert_eq!(found(&store, "fornax.test").len(), 3);
        assert!(found(&store, "%").is_empty() && found(&store, "private").is_empty());

        // A disabled person leaves the directory, and the mailbox where they were
        // the second becomes a one-person mailbox again.
        store.with_conn(|conn| Ok(conn.execute("UPDATE users SET is_active = 0 WHERE id = ?1", [olga])?)).unwrap();
        assert_eq!(brief(&store.directory("", "").unwrap()), vec![("derek@fornax.test", "derek", "staff"), ("info@fornax.test", "derek", "staff")]);
        store.with_conn(|conn| Ok(conn.execute("UPDATE users SET is_active = 1 WHERE id = ?1", [olga])?)).unwrap();

        // Nobody reads a mailbox with sync turned off: its address is not suggested.
        store.with_conn(|conn| Ok(conn.execute("UPDATE accounts SET sync_enabled = 0 WHERE email = 'olga@fornax.test'", [])?)).unwrap();
        assert!(found(&store, "olga").is_empty());

        // One address connected by two people separately is a shared mailbox too.
        mailbox(&store, olga, "DEREK@fornax.test");
        assert_eq!(brief(&store.directory("", "derek@").unwrap()), vec![("derek@fornax.test", "", "mailbox")]);

        // The administrator may not show one's own people at all.
        store.set_directory_staff(false).unwrap();
        assert!(!store.directory_staff() && store.directory("", "").unwrap().is_empty());
        store.set_directory_staff(true).unwrap();
        assert!(store.directory_staff() && store.directory("", "").unwrap().len() == 2);
    }

    #[test]
    fn hand_made_records_stand_next_to_own_people_and_supplement_them() {
        let (store, derek, olga) = stand();
        mailbox(&store, derek, "derek@fornax.test");
        let info = mailbox(&store, derek, "info@fornax.test");
        store.grant_access(info, olga, "work").unwrap();

        let bank = store.save_shared(olga, false, None, " Bank@Partner.test ", "Payments desk", "Northwind Bank", "call before 17:00").unwrap();
        let all = store.directory("", "").unwrap();
        assert_eq!(brief(&all), vec![("derek@fornax.test", "derek", "staff"), ("info@fornax.test", "", "mailbox"), ("bank@partner.test", "Payments desk", "shared")]);
        let entry = all.iter().find(|e| e.id == bank).unwrap();
        assert_eq!((entry.added_by, entry.added_name.as_str(), entry.company.as_str(), entry.notes.as_str()), (olga, "Olga Vershinina", "Northwind Bank", "call before 17:00"));
        assert_eq!(found(&store, "NORTHWIND"), vec!["bank@partner.test"]);

        // A hand-made record gives a shared mailbox a name; a person gets only a note:
        // renaming a colleague for everyone else is not allowed.
        store.save_shared(olga, false, None, "info@fornax.test", "Reception", "", "we reply on weekdays").unwrap();
        store.save_shared(olga, false, None, "derek@fornax.test", "Stranger nickname", "Fornax", "invoices go to him").unwrap();
        let all = store.directory("", "").unwrap();
        assert_eq!(brief(&all), vec![("derek@fornax.test", "derek", "staff"), ("bank@partner.test", "Payments desk", "shared"), ("info@fornax.test", "Reception", "mailbox")]);
        assert_eq!((all[0].company.as_str(), all[0].notes.as_str(), all[0].person), ("Fornax", "invoices go to him", derek));
        assert!(all.iter().all(|e| e.id != 0));
        // Search sees the assembled record: both the person's own name and their workplace.
        assert_eq!(found(&store, "derek fornax"), vec!["derek@fornax.test"]);
        assert!(found(&store, "nickname").is_empty());

        // One's own people are no longer shown: hand-made records stay as recorded.
        store.set_directory_staff(false).unwrap();
        assert_eq!(brief(&store.directory("", "").unwrap()), vec![("bank@partner.test", "Payments desk", "shared"), ("info@fornax.test", "Reception", "shared"), ("derek@fornax.test", "Stranger nickname", "shared")]);
    }

    #[test]
    fn a_record_is_edited_by_its_author_and_the_administrator() {
        let (store, derek, olga) = stand();
        let peter = store.create_user("peter", "long-enough-pass", Role::User).unwrap();
        assert!(store.save_shared(olga, false, None, "not an address", "X", "", "").is_err());
        let id = store.save_shared(olga, false, None, "supplier@parts.test", "Supplier", "", "").unwrap();
        // The same address cannot be recorded a second time: neither as a new record nor by editing another.
        assert!(store.save_shared(peter, false, None, "SUPPLIER@parts.test", "Duplicate", "", "").is_err());
        let other = store.save_shared(peter, false, None, "bank@partner.test", "Bank", "", "").unwrap();
        assert!(store.save_shared(peter, false, Some(other), "supplier@parts.test", "Bank", "", "").is_err());

        // Someone else's record cannot be edited or removed; one's own can.
        assert!(store.save_shared(peter, false, Some(id), "supplier@parts.test", "Foreign hand", "", "").is_err());
        assert!(store.drop_shared(peter, false, id).is_err());
        assert!(store.drop_shared(peter, false, 999).unwrap().is_none());
        store.save_shared(olga, false, Some(id), "supplier@parts.test", "Parts supplier", "Parts Ltd", "").unwrap();
        // The administrator edits any, and the author does not change.
        store.save_shared(derek, true, Some(id), "sales@parts.test", "Parts supplier", "Parts Ltd", "").unwrap();
        let now = store.directory("", "parts").unwrap();
        assert_eq!((now.len(), now[0].email.as_str(), now[0].added_by), (1, "sales@parts.test", olga));
        assert!(now[0].editable_by(olga, false) && now[0].editable_by(derek, true) && !now[0].editable_by(peter, false));

        // What was removed comes back the same; an address taken in the meantime is not overwritten.
        let gone = store.drop_shared(olga, false, id).unwrap().unwrap();
        assert!(store.directory("", "parts").unwrap().is_empty());
        store.restore_shared(&gone).unwrap();
        store.restore_shared(&gone).unwrap();
        let back = store.directory("", "parts").unwrap();
        assert_eq!((back.len(), back[0].email.as_str(), back[0].name.as_str(), back[0].added_by), (1, "sales@parts.test", "Parts supplier", olga));

        // The person was deleted: the record stays ownerless, and the administrator edits it.
        let orphan = back[0].clone();
        store.delete_user(olga).unwrap();
        let left = store.directory("", "parts").unwrap();
        assert_eq!((left[0].added_by, left[0].added_name.as_str()), (0, ""));
        assert!(!left[0].editable_by(olga, false) && !left[0].editable_by(0, false));
        assert!(store.drop_shared(peter, false, orphan.id).is_err());
        let gone = store.drop_shared(derek, true, orphan.id).unwrap().unwrap();
        // A deleted person's record can be brought back: it comes back ownerless.
        let mut stale = gone.clone();
        stale.added_by = olga;
        store.restore_shared(&stale).unwrap();
        assert_eq!(store.directory("", "parts").unwrap()[0].added_by, 0);
    }

    #[test]
    fn the_directory_suggests_addresses_and_labels_names() {
        let (store, derek, olga) = stand();
        mailbox(&store, derek, "derek@fornax.test");
        mailbox(&store, olga, "olga@fornax.test");
        store.save_shared(derek, true, None, "bank@partner.test", "Partner Bank", "Northwind Bank", "").unwrap();
        store.save_shared(derek, true, None, "noname@partner.test", "", "", "").unwrap();

        let hints = |user: i64, words: &str| store.suggest_shared(user, words, 8).unwrap().into_iter().map(|e| e.email).collect::<Vec<_>>();
        // Without a name a record stands by its address, and here that address
        // comes first, as in one's own book.
        assert_eq!(hints(derek, "partner"), vec!["noname@partner.test", "bank@partner.test"]);
        assert_eq!(store.suggest_shared(derek, "partner", 1).unwrap().len(), 1);
        // A colleague is suggested, oneself is not.
        assert_eq!(hints(derek, "fornax"), vec!["olga@fornax.test"]);
        assert_eq!(hints(olga, "fornax"), vec!["derek@fornax.test"]);

        let mut names = store.shared_names("", &["BANK@partner.test".into(), "noname@partner.test".into(), "derek@fornax.test".into(), "x@y.test".into()]).unwrap();
        names.sort();
        assert_eq!(names, vec![("bank@partner.test".to_string(), "Partner Bank".to_string()), ("derek@fornax.test".to_string(), "derek".to_string())]);
        assert!(store.shared_names("", &[]).unwrap().is_empty());

        assert_eq!(store.directory_cards("").unwrap().len(), 4);
    }

    #[test]
    fn a_host_customer_has_a_directory_of_their_own() {
        let store = Store::open_in_memory().unwrap();
        let anna = store.create_mailbox_user("anna@firma.de", false).unwrap();
        let bob = store.create_mailbox_user("bob@firma.de", false).unwrap();
        let eve = store.create_mailbox_user("eve@other.de", false).unwrap();
        mailbox(&store, anna, "anna@firma.de");
        mailbox(&store, bob, "bob@firma.de");
        mailbox(&store, eve, "eve@other.de");

        // The same supplier, written down by two customers: two records, each sees one.
        let mine = store.save_shared(anna, false, None, "sales@supplier.test", "Supplier", "", "").unwrap();
        store.save_shared(eve, false, None, "sales@supplier.test", "Their supplier", "", "").unwrap();

        let emails = |space: &str| store.directory(space, "").unwrap().into_iter().map(|e| e.email).collect::<Vec<_>>();
        assert_eq!(emails("firma.de"), vec!["anna@firma.de", "bob@firma.de", "sales@supplier.test"]);
        assert_eq!(emails("other.de"), vec!["eve@other.de", "sales@supplier.test"]);
        assert_eq!(store.directory("other.de", "").unwrap().iter().find(|e| e.id != 0).unwrap().name, "Their supplier");

        // Suggestions stay inside too.
        assert!(store.suggest_shared(eve, "firma", 8).unwrap().is_empty());
        // Nobody from another space edits or removes the record, not even by its number.
        assert!(store.save_shared(eve, false, Some(mine), "sales@supplier.test", "Mine now", "", "").is_err());
        assert!(store.drop_shared(eve, true, mine).unwrap().is_none());
        assert!(store.shared_by_id(mine).unwrap().is_some());
        // Removed and brought back: it returns to its own space.
        let gone = store.drop_shared(anna, false, mine).unwrap().unwrap();
        store.restore_shared(&gone).unwrap();
        assert_eq!(emails("firma.de").len(), 3);
        assert_eq!(emails("other.de").len(), 2);
    }
}
