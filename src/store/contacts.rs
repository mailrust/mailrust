// SPDX-License-Identifier: AGPL-3.0-only
//! Contacts.
//!
//! They create themselves, from correspondence: an address the person has written to or
//! received from gets into the list without a single click. An address
//! book that has to be filled in by hand stays empty for everyone.
//!
//! The order of suggestions rests on what is confirmed: how many times
//! we wrote to this address and how many times it wrote to us. Those who are written to
//! get written to again; those who just sent a newsletter do not.

use anyhow::Result;
use rusqlite::params;

use super::Store;

#[derive(Debug, Clone, Default)]
pub struct Contact {
    pub email: String,
    pub name: String,
    pub company: String,
    pub notes: String,
}

/// A person in the address book, with everything known about them.
#[derive(Debug, Clone)]
pub struct Person {
    pub id: i64,
    pub email: String,
    pub name: String,
    pub company: String,
    pub notes: String,
    /// Collected from correspondence, not edited by hand.
    pub auto: bool,
    /// How many times we wrote to them and how many times they wrote to us.
    pub sent: i64,
    pub received: i64,
    pub last_seen_at: Option<i64>,
}

/// Whom to show in the book.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Show {
    #[default]
    All,
    /// Those the person wrote to themselves. The rest sent them something,
    /// for the most part newsletters and robots.
    Written,
    /// Recorded by hand or brought in as a vCard.
    Own,
}

impl Show {
    pub fn parse(raw: &str) -> Self {
        match raw {
            "written" => Self::Written,
            "own" => Self::Own,
            _ => Self::All,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Written => "written",
            Self::Own => "own",
        }
    }
}

/// In which order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Order {
    #[default]
    Name,
    /// Those with more frequent correspondence first.
    Often,
    /// Those with the most recent correspondence first.
    Recent,
}

impl Order {
    pub fn parse(raw: &str) -> Self {
        match raw {
            "often" => Self::Often,
            "recent" => Self::Recent,
            _ => Self::Name,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Name => "name",
            Self::Often => "often",
            Self::Recent => "recent",
        }
    }
}

/// What the address book shows: search words, filter and order. One
/// condition both for the list and for the number above it, as with emails.
#[derive(Debug, Clone, Default)]
pub struct BookQuery {
    pub words: String,
    pub show: Show,
    pub order: Order,
}

impl BookQuery {
    fn parts(&self, user_id: i64) -> (String, Vec<Box<dyn rusqlite::ToSql>>) {
        let mut conds = String::from("user_id = ? AND hidden = 0 ");
        let mut params: Vec<Box<dyn rusqlite::ToSql>> = vec![Box::new(user_id)];

        let words = self.words.trim();
        if !words.is_empty() {
            // We search everything the person sees in the row: the name, the address, the
            // workplace. Wildcard characters from the query are ordinary letters: "50%"
            // searches for "50%", not for everything.
            conds.push_str(
                "AND (lower_u(email) LIKE ?2 ESCAPE '\\' OR lower_u(display_name) LIKE ?2 ESCAPE '\\' \
                 OR lower_u(company) LIKE ?2 ESCAPE '\\') ",
            );
            params.push(Box::new(like_needle(words)));
        }

        match self.show {
            Show::All => {}
            Show::Written => conds.push_str("AND sent_count > 0 "),
            Show::Own => conds.push_str("AND is_auto = 0 "),
        }

        (conds, params)
    }

    fn order_by(&self) -> &'static str {
        match self.order {
            // Without a name a person stands by their address: where they will
            // be looked for by eye.
            Order::Name => "lower_u(CASE WHEN display_name != '' THEN display_name ELSE email END), email",
            Order::Often => "sent_count DESC, recv_count DESC, coalesce(last_seen_at, 0) DESC, email",
            Order::Recent => "coalesce(last_seen_at, created_at) DESC, email",
        }
    }
}

/// Query words in a form `LIKE` understands: anywhere in the string and without
/// special meaning for `%` and `_`.
fn like_needle(words: &str) -> String {
    let mut out = String::with_capacity(words.len() + 2);
    out.push('%');
    for c in words.to_lowercase().chars() {
        if matches!(c, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('%');
    out
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

impl Store {
    /// Remembers an address from an incoming email.
    ///
    /// We write through the mailbox owner: the email comes into the mailbox, while contacts
    /// belong to the person, and this is the only link between them.
    pub fn remember_incoming(&self, account_id: i64, email: &str, name: &str) -> Result<()> {
        self.touch_contact_by_account(account_id, email, name, false)
    }

    /// The same for an address we wrote to. Sending is a stronger signal than
    /// receiving: many send us emails, we write to a few.
    pub fn remember_outgoing(&self, user_id: i64, email: &str, name: &str) -> Result<()> {
        self.touch_contact(user_id, email, name, true)
    }

    fn touch_contact_by_account(
        &self,
        account_id: i64,
        email: &str,
        name: &str,
        outgoing: bool,
    ) -> Result<()> {
        let user_id: Option<i64> = self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT user_id FROM accounts WHERE id = ?1",
                    params![account_id],
                    |row| row.get(0),
                )
                .ok())
        })?;

        match user_id {
            Some(id) => self.touch_contact(id, email, name, outgoing),
            None => Ok(()),
        }
    }

    fn touch_contact(&self, user_id: i64, email: &str, name: &str, outgoing: bool) -> Result<()> {
        let email = email.trim().to_lowercase();
        if !looks_like_address(&email) {
            return Ok(());
        }
        let name = name.trim();

        self.with_conn(|conn| {
            // The name is updated only if there is one: emails from one address
            // come both with a name and without, and an empty one must not overwrite a live one.
            // And only while the person has not named the contact themselves: a name typed
            // by hand would otherwise be rewritten back by the very next email.
            //
            // An address removed from the book comes back only when it is
            // written to: someone else's email says nothing about the person's wish.
            conn.execute(
                "INSERT INTO contacts (user_id, email, display_name, is_auto,
                                       sent_count, recv_count, last_seen_at, created_at)
                 VALUES (?1, ?2, ?3, 1, ?4, ?5, ?6, ?6)
                 ON CONFLICT (user_id, email) DO UPDATE SET
                     display_name = CASE WHEN is_auto = 1 AND ?3 != '' THEN ?3 ELSE display_name END,
                     sent_count   = sent_count + ?4,
                     recv_count   = recv_count + ?5,
                     hidden       = CASE WHEN ?4 = 1 THEN 0 ELSE hidden END,
                     last_seen_at = ?6",
                params![
                    user_id,
                    email,
                    name,
                    outgoing as i64,
                    !outgoing as i64,
                    now(),
                ],
            )?;
            Ok(())
        })
    }

    /// Suggestions for the address field.
    ///
    /// We search both by address and by name: a person remembers "Olga from accounting",
    /// not `o.petrova@`. Sorting is by whom we write to more often.
    /// People's names by their addresses, to label recipient chips in the editor.
    /// An address without a name in the book does not get into the answer.
    pub fn contact_names(&self, user_id: i64, emails: &[String]) -> Result<Vec<(String, String)>> {
        // An email to a hundred addresses does not need labelling with names, and neither does
        // a query with a hundred substitutions.
        let emails: Vec<String> = emails.iter().take(60).map(|e| e.trim().to_lowercase()).collect();
        if emails.is_empty() {
            return Ok(Vec::new());
        }
        let marks = vec!["?"; emails.len()].join(",");

        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT lower_u(email), display_name
                 FROM contacts
                 WHERE user_id = ? AND trim(display_name) != '' AND lower_u(email) IN ({marks})"
            ))?;
            let mut values: Vec<rusqlite::types::Value> = vec![user_id.into()];
            values.extend(emails.iter().cloned().map(Into::into));
            let rows = stmt.query_map(rusqlite::params_from_iter(values), |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    pub fn suggest_contacts(&self, user_id: i64, query: &str, limit: i64) -> Result<Vec<Contact>> {
        let needle = format!("%{}%", query.trim().to_lowercase());

        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT email, display_name
                 FROM contacts
                 WHERE user_id = ?1 AND hidden = 0
                   AND (lower_u(email) LIKE ?2 OR lower_u(display_name) LIKE ?2)
                 ORDER BY sent_count DESC, recv_count DESC, last_seen_at DESC
                 LIMIT ?3",
            )?;
            let rows = stmt.query_map(params![user_id, needle, limit], |row| {
                Ok(Contact {
                    email: row.get(0)?,
                    name: row.get(1)?,
                    ..Contact::default()
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// Finishes collecting the address book from already indexed mail.
    ///
    /// Without this the book fills only from new emails, and a person whose
    /// mail is already downloaded sees empty suggestions, while all
    /// their correspondence lies right there. The pass runs at startup and, repeated, spoils
    /// nothing: addresses are folded by one key, the counters are taken
    /// anew from the emails, not added to the previous ones.
    pub fn backfill_contacts(&self) -> Result<usize> {
        let now = now();

        self.with_conn(|conn| {
            let changed = conn.execute(
                "INSERT INTO contacts (user_id, email, display_name, is_auto,
                                       sent_count, recv_count, last_seen_at, created_at)
                 SELECT a.user_id,
                        lower(m.from_addr),
                        -- We take the last non-empty name: signatures change, and
                        -- the fresh version is closer to the truth.
                        coalesce(nullif(max(m.from_name), ''), ''),
                        1,
                        0,
                        count(*),
                        max(m.received_at),
                        ?1
                 FROM messages m
                 JOIN accounts a ON a.id = m.account_id
                 WHERE m.from_addr LIKE '%_@_%.__%'
                   AND m.from_addr NOT LIKE '% %'
                 GROUP BY a.user_id, lower(m.from_addr)
                 ON CONFLICT (user_id, email) DO UPDATE SET
                     recv_count   = max(recv_count, excluded.recv_count),
                     display_name = CASE WHEN display_name = '' THEN excluded.display_name
                                         ELSE display_name END,
                     last_seen_at = max(coalesce(last_seen_at, 0), excluded.last_seen_at)",
                params![now],
            )?;
            Ok(changed)
        })
    }

    pub fn count_contacts(&self, user_id: i64) -> Result<i64> {
        self.with_conn(|conn| {
            Ok(conn.query_row(
                "SELECT count(*) FROM contacts WHERE user_id = ?1 AND hidden = 0",
                params![user_id],
                |row| row.get(0),
            )?)
        })
    }

    /// A page of the address book.
    pub fn list_people(&self, user_id: i64, q: &BookQuery, limit: i64, offset: i64) -> Result<Vec<Person>> {
        let (conds, mut params) = q.parts(user_id);
        let sql = format!(
            "SELECT id, email, display_name, company, notes, is_auto, sent_count, recv_count, last_seen_at
             FROM contacts WHERE {conds} ORDER BY {} LIMIT ? OFFSET ?",
            q.order_by()
        );
        params.push(Box::new(limit));
        params.push(Box::new(offset));

        self.with_conn(|conn| {
            let refs: Vec<&dyn rusqlite::ToSql> = params.iter().map(|p| p.as_ref()).collect();
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(refs.as_slice(), person_row)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// How many people there are in such a selection in total.
    pub fn count_people(&self, user_id: i64, q: &BookQuery) -> Result<i64> {
        let (conds, params) = q.parts(user_id);
        let sql = format!("SELECT count(*) FROM contacts WHERE {conds}");

        self.with_conn(|conn| {
            let refs: Vec<&dyn rusqlite::ToSql> = params.iter().map(|p| p.as_ref()).collect();
            Ok(conn.query_row(&sql, refs.as_slice(), |row| row.get(0))?)
        })
    }

    /// Records a person in the book or edits a record.
    ///
    /// A record the person touched stops being "collected": its
    /// name is no longer rewritten by how the next email is signed.
    pub fn save_person(
        &self,
        user_id: i64,
        id: Option<i64>,
        email: &str,
        name: &str,
        company: &str,
        notes: &str,
    ) -> Result<i64> {
        let email = email.trim().to_lowercase();
        anyhow::ensure!(looks_like_address(&email), crate::i18n::told("told_address"));
        let (name, company, notes) = (name.trim(), company.trim(), notes.trim());

        self.with_conn(|conn| {
            // The address may be taken by another record: both when a new
            // person is created and when the address of an existing one changes.
            let taken: Option<(i64, bool)> = rusqlite::OptionalExtension::optional(conn.query_row(
                "SELECT id, hidden FROM contacts WHERE user_id = ?1 AND email = ?2",
                params![user_id, email],
                |row| Ok((row.get(0)?, row.get(1)?)),
            ))?;

            match (id, taken) {
                // Editing the record; the address is either the old one or a free one.
                (Some(id), other) if other.is_none_or(|(found, _)| found == id) => {
                    let changed = conn.execute(
                        "UPDATE contacts SET email = ?1, display_name = ?2, company = ?3, notes = ?4,
                                             is_auto = 0, hidden = 0
                         WHERE id = ?5 AND user_id = ?6",
                        params![email, name, company, notes, id, user_id],
                    )?;
                    anyhow::ensure!(changed == 1, crate::i18n::told("told_no_contact"));
                    Ok(id)
                }

                // The address is changed to one under which another person is recorded.
                (Some(_), Some(_)) => anyhow::bail!(crate::i18n::told("told_contact_exists")),

                // A new person, while the address is already known from correspondence or was
                // removed from the book: it is the same record, just one's own now.
                (None, Some((found, hidden))) => {
                    // A visible record with this address is no reason to silently
                    // rewrite it: the person thinks they are creating a new one.
                    anyhow::ensure!(
                        hidden || self_is_auto(conn, found)?,
                        crate::i18n::told("told_contact_exists")
                    );
                    conn.execute(
                        "UPDATE contacts SET display_name = CASE WHEN ?1 != '' THEN ?1 ELSE display_name END,
                                             company = ?2, notes = ?3, is_auto = 0, hidden = 0
                         WHERE id = ?4",
                        params![name, company, notes, found],
                    )?;
                    Ok(found)
                }

                (None, None) => {
                    conn.execute(
                        "INSERT INTO contacts (user_id, email, display_name, company, notes, is_auto, created_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, 0, ?6)",
                        params![user_id, email, name, company, notes, now()],
                    )?;
                    Ok(conn.last_insert_rowid())
                }

                (Some(_), None) => unreachable!("a free address is handled by the first branch"),
            }
        })
    }

    /// Removes people from the book. Returns the removed ones: the record id and whether
    /// it was collected from correspondence: that is enough to bring everything back
    /// as it was (`restore_people`).
    ///
    /// The record is not erased but hidden; see migration 031: an erased address
    /// would come back with the next email from it.
    pub fn hide_people(&self, user_id: i64, ids: &[i64]) -> Result<Vec<(i64, bool)>> {
        self.with_conn(|conn| {
            // In one go: there can be a hundred ticked, and a book removed
            // halfway is worse than an untouched one.
            let tx = conn.unchecked_transaction()?;
            let mut gone = Vec::new();
            for id in ids {
                let auto: Option<bool> = rusqlite::OptionalExtension::optional(tx.query_row(
                    "SELECT is_auto FROM contacts WHERE id = ?1 AND user_id = ?2 AND hidden = 0",
                    params![id, user_id],
                    |row| row.get(0),
                ))?;
                let Some(auto) = auto else { continue };

                tx.execute(
                    "UPDATE contacts SET hidden = 1, is_auto = 1 WHERE id = ?1 AND user_id = ?2",
                    params![id, user_id],
                )?;
                gone.push((*id, auto));
            }
            tx.commit()?;
            Ok(gone)
        })
    }

    /// Brings removed people back into the book: the undo of `hide_people`. Returns
    /// how many were brought back.
    ///
    /// Only those still removed: the person may have written to this
    /// address or recorded it by hand again, and such a record already lives
    /// its own life: the previous mark would spoil it.
    pub fn restore_people(&self, user_id: i64, people: &[(i64, bool)]) -> Result<usize> {
        self.with_conn(|conn| {
            let tx = conn.unchecked_transaction()?;
            let mut back = 0;
            for (id, auto) in people {
                back += tx.execute(
                    "UPDATE contacts SET hidden = 0, is_auto = ?3 WHERE id = ?1 AND user_id = ?2 AND hidden = 1",
                    params![id, user_id, auto],
                )?;
            }
            tx.commit()?;
            Ok(back)
        })
    }
}

fn self_is_auto(conn: &rusqlite::Connection, id: i64) -> Result<bool> {
    Ok(conn.query_row("SELECT is_auto FROM contacts WHERE id = ?1", params![id], |row| row.get(0))?)
}

fn person_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Person> {
    Ok(Person {
        id: row.get(0)?,
        email: row.get(1)?,
        name: row.get(2)?,
        company: row.get(3)?,
        notes: row.get(4)?,
        auto: row.get(5)?,
        sent: row.get(6)?,
        received: row.get(7)?,
        last_seen_at: row.get(8)?,
    })
}

/// A rough address check.
///
/// A full check by the standard is harmful here: it lets through what should not be in
/// an address book and rejects live addresses. We only need
/// not to litter the list with garbage like `noreply` without a domain.
pub(crate) fn looks_like_address(value: &str) -> bool {
    let Some((user, domain)) = value.split_once('@') else {
        return false;
    };
    !user.is_empty() && domain.contains('.') && !domain.starts_with('.') && !value.contains(' ')
}

/// A contact group.
#[derive(Debug, Clone)]
pub struct Group {
    pub id: i64,
    pub name: String,
    pub emails: Vec<String>,
}

impl Store {
    /// All contacts, for the vCard export.
    pub fn all_contacts(&self, user_id: i64) -> Result<Vec<Contact>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT email, display_name, company, notes FROM contacts
                 WHERE user_id = ?1 AND hidden = 0 ORDER BY lower_u(display_name), email",
            )?;
            let rows = stmt.query_map(params![user_id], |row| {
                Ok(Contact {
                    email: row.get(0)?,
                    name: row.get(1)?,
                    company: row.get(2)?,
                    notes: row.get(3)?,
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// Puts a contact from someone else's vCard.
    ///
    /// The name from the vCard overrides the one collected from correspondence: the person
    /// who filled in the vCard knows better than our guess from an email header.
    ///
    /// The workplace and the note are taken only if the vCard has them:
    /// an empty field of someone else's file must not erase what was typed here.
    pub fn put_contact(&self, user_id: i64, card: &Contact) -> Result<()> {
        let email = card.email.trim().to_lowercase();
        anyhow::ensure!(email.contains('@'), crate::i18n::told("told_address"));

        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO contacts (user_id, email, display_name, company, notes, is_auto, created_at)
                 VALUES (?1,?2,?3,?4,?5,0,?6)
                 ON CONFLICT (user_id, email) DO UPDATE SET
                     display_name = CASE WHEN excluded.display_name != ''
                                         THEN excluded.display_name
                                         ELSE contacts.display_name END,
                     company = CASE WHEN excluded.company != '' THEN excluded.company ELSE contacts.company END,
                     notes   = CASE WHEN excluded.notes != '' THEN excluded.notes ELSE contacts.notes END,
                     is_auto = 0,
                     hidden  = 0",
                params![user_id, email, card.name.trim(), card.company.trim(), card.notes.trim(), now()],
            )?;
            Ok(())
        })
    }

    pub fn list_groups(&self, user_id: i64) -> Result<Vec<Group>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, name FROM contact_groups WHERE user_id = ?1
                 ORDER BY lower_u(name)",
            )?;
            let heads: Vec<(i64, String)> = stmt
                .query_map(params![user_id], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;

            let mut out = Vec::with_capacity(heads.len());
            for (id, name) in heads {
                let mut stmt = conn.prepare(
                    "SELECT email FROM contact_group_members WHERE group_id = ?1 ORDER BY email",
                )?;
                let emails: Vec<String> = stmt
                    .query_map(params![id], |row| row.get(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                out.push(Group { id, name, emails });
            }

            Ok(out)
        })
    }

    /// Creates a group and fills it with addresses.
    pub fn put_group(&self, user_id: i64, name: &str, emails: &[String]) -> Result<()> {
        let name = name.trim();
        anyhow::ensure!(!name.is_empty(), crate::i18n::told("told_group_name"));

        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO contact_groups (user_id, name, created_at) VALUES (?1,?2,?3)
                 ON CONFLICT (user_id, name) DO NOTHING",
                params![user_id, name, now()],
            )?;

            let id: i64 = conn.query_row(
                "SELECT id FROM contact_groups WHERE user_id = ?1 AND name = ?2",
                params![user_id, name],
                |row| row.get(0),
            )?;

            // The members are set whole: editing the list one address at a time
            // is a separate conversation, and here the person types it all.
            conn.execute(
                "DELETE FROM contact_group_members WHERE group_id = ?1",
                params![id],
            )?;

            for email in emails {
                let email = email.trim().to_lowercase();
                if !email.contains('@') {
                    continue;
                }
                conn.execute(
                    "INSERT OR IGNORE INTO contact_group_members (group_id, email) VALUES (?1,?2)",
                    params![id, email],
                )?;
            }

            Ok(())
        })
    }

    /// Deletes a group and returns what it was, so that the deletion
    /// can be undone. If this person has no such group: `None`.
    pub fn delete_group(&self, user_id: i64, id: i64) -> Result<Option<Group>> {
        self.with_conn(|conn| {
            let name: Option<String> = rusqlite::OptionalExtension::optional(conn.query_row(
                "SELECT name FROM contact_groups WHERE id = ?1 AND user_id = ?2",
                params![id, user_id],
                |row| row.get(0),
            ))?;
            let Some(name) = name else { return Ok(None) };

            let mut stmt = conn.prepare("SELECT email FROM contact_group_members WHERE group_id = ?1 ORDER BY email")?;
            let emails: Vec<String> =
                stmt.query_map(params![id], |row| row.get(0))?.collect::<rusqlite::Result<Vec<_>>>()?;

            // We erase the members ourselves, not by cascade: that works only while
            // foreign keys are on for the connection, and orphaned rows
            // would go to the next group with the same id.
            let tx = conn.unchecked_transaction()?;
            tx.execute("DELETE FROM contact_group_members WHERE group_id = ?1", params![id])?;
            tx.execute("DELETE FROM contact_groups WHERE id = ?1 AND user_id = ?2", params![id, user_id])?;
            tx.commit()?;

            Ok(Some(Group { id, name, emails }))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::models::Role;

    fn stand() -> (Store, i64) {
        let store = Store::open_in_memory().unwrap();
        let user = store.create_user("test", "long-enough-pass", Role::Admin).unwrap();
        (store, user)
    }

    fn names(store: &Store, user: i64, q: &BookQuery) -> Vec<String> {
        store
            .list_people(user, q, 100, 0)
            .unwrap()
            .into_iter()
            .map(|p| if p.name.is_empty() { p.email } else { p.name })
            .collect()
    }

    #[test]
    fn a_typed_name_is_not_rewritten_by_an_email() {
        let (store, user) = stand();
        store.touch_contact(user, "olga@partner.test", "Olga V.", false).unwrap();

        // While the record is collected from correspondence, the name follows the signature.
        store.touch_contact(user, "olga@partner.test", "Olga Vershinina", false).unwrap();
        assert_eq!(names(&store, user, &BookQuery::default()), vec!["Olga Vershinina"]);

        // The person named her themselves: from then on emails do not touch the name.
        let id = store.list_people(user, &BookQuery::default(), 10, 0).unwrap()[0].id;
        store.save_person(user, Some(id), "olga@partner.test", "Olya (accounting)", "", "").unwrap();
        store.touch_contact(user, "olga@partner.test", "Olga Vershinina", false).unwrap();
        assert_eq!(names(&store, user, &BookQuery::default()), vec!["Olya (accounting)"]);

        // The counters go on as usual meanwhile.
        let person = &store.list_people(user, &BookQuery::default(), 10, 0).unwrap()[0];
        assert_eq!((person.sent, person.received, person.auto), (0, 3, false));
    }

    #[test]
    fn a_removed_one_comes_back_only_by_the_persons_will() {
        let (store, user) = stand();
        store.touch_contact(user, "news@shop.test", "Shop", false).unwrap();
        let id = store.list_people(user, &BookQuery::default(), 10, 0).unwrap()[0].id;

        assert_eq!(store.hide_people(user, &[id]).unwrap(), vec![(id, true)]);
        assert_eq!(store.count_contacts(user).unwrap(), 0);
        assert!(store.suggest_contacts(user, "shop", 8).unwrap().is_empty());
        assert!(store.all_contacts(user).unwrap().is_empty());

        // The newsletter came again: it does not come back into the book.
        store.touch_contact(user, "news@shop.test", "Shop", false).unwrap();
        assert_eq!(store.count_contacts(user).unwrap(), 0);
        // There is nothing to remove a second time.
        assert!(store.hide_people(user, &[id]).unwrap().is_empty());

        // We wrote to this address ourselves: it is in the book again.
        store.touch_contact(user, "news@shop.test", "", true).unwrap();
        assert_eq!(store.count_contacts(user).unwrap(), 1);

        // And a removed one can be recorded by hand too: it is the same record.
        store.hide_people(user, &[id]).unwrap();
        let again = store.save_person(user, None, "News@Shop.test", "Shop", "", "").unwrap();
        assert_eq!(again, id);
        assert_eq!(names(&store, user, &BookQuery::default()), vec!["Shop"]);
    }

    #[test]
    fn one_address_one_record() {
        let (store, user) = stand();
        let olga = store.save_person(user, None, "olga@partner.test", "Olga", "Partner", "").unwrap();
        let max = store.save_person(user, None, "max@partner.test", "Maxim", "", "").unwrap();

        // The same address is not created as a second record…
        assert!(store.save_person(user, None, "OLGA@partner.test", "Double", "", "").is_err());
        // …and someone else's address cannot be taken.
        assert!(store.save_person(user, Some(max), "olga@partner.test", "Maxim", "", "").is_err());
        // One's own address on editing is no obstacle.
        assert_eq!(store.save_person(user, Some(olga), "olga@partner.test", "Olga V.", "", "").unwrap(), olga);
        // And changing it to a free one is allowed.
        assert_eq!(store.save_person(user, Some(max), "maxim@partner.test", "Maxim", "", "").unwrap(), max);

        // An address known only from correspondence is recorded without argument:
        // it is not a second record but the same one, now one's own.
        store.touch_contact(user, "ira@partner.test", "Ira", false).unwrap();
        store.save_person(user, None, "ira@partner.test", "Irina", "", "note").unwrap();
        let own = BookQuery { show: Show::Own, ..Default::default() };
        assert_eq!(names(&store, user, &own), vec!["Irina", "Maxim", "Olga V."]);

        assert!(store.save_person(user, None, "not an address", "Somebody", "", "").is_err());
        // Someone else's record cannot be edited: the id exists, but the person is the wrong one.
        let stranger = store.create_user("guest", "long-enough-pass", Role::User).unwrap();
        assert!(store.save_person(stranger, Some(olga), "olga2@partner.test", "Hack", "", "").is_err());
        assert!(store.hide_people(stranger, &[olga]).unwrap().is_empty());
    }

    #[test]
    fn a_removed_one_can_be_brought_back_as_it_was() {
        let (store, user) = stand();
        // One is named by hand, the other collected from correspondence.
        let own = store.save_person(user, None, "olga@partner.test", "Olya (accounting)", "Partner", "note").unwrap();
        store.touch_contact(user, "news@shop.test", "Shop", false).unwrap();
        let auto = store
            .list_people(user, &BookQuery::default(), 10, 0)
            .unwrap()
            .into_iter()
            .find(|p| p.email == "news@shop.test")
            .unwrap()
            .id;

        // A nonexistent id in the list does not get in the way.
        let gone = store.hide_people(user, &[own, auto, 9999]).unwrap();
        assert_eq!(gone, vec![(own, false), (auto, true)]);
        assert_eq!(store.count_contacts(user).unwrap(), 0);

        // Another person cannot bring them back.
        let stranger = store.create_user("guest", "long-enough-pass", Role::User).unwrap();
        assert_eq!(store.restore_people(stranger, &gone).unwrap(), 0);
        assert_eq!(store.count_contacts(user).unwrap(), 0);

        assert_eq!(store.restore_people(user, &gone).unwrap(), 2);
        let people = store.list_people(user, &BookQuery::default(), 10, 0).unwrap();
        let olga = people.iter().find(|p| p.id == own).unwrap();
        // What was typed by hand came back typed: the name, workplace and note
        // are in place, and the next email will not rewrite the name.
        assert_eq!((olga.name.as_str(), olga.company.as_str(), olga.notes.as_str()), ("Olya (accounting)", "Partner", "note"));
        assert!(!olga.auto);
        store.touch_contact(user, "olga@partner.test", "Olga Vershinina", false).unwrap();
        assert_eq!(names(&store, user, &BookQuery { show: Show::Own, ..Default::default() }), vec!["Olya (accounting)"]);
        // The collected one stayed collected.
        assert!(people.iter().find(|p| p.id == auto).unwrap().auto);

        // There is nobody to bring back a second time.
        assert_eq!(store.restore_people(user, &gone).unwrap(), 0);

        // Removed, then recorded by hand again: undo does not touch such a record:
        // it is no longer "removed".
        let gone = store.hide_people(user, &[auto]).unwrap();
        store.save_person(user, None, "news@shop.test", "Shop", "", "").unwrap();
        assert_eq!(store.restore_people(user, &gone).unwrap(), 0);
        assert!(!store.list_people(user, &BookQuery::default(), 10, 0).unwrap().iter().find(|p| p.id == auto).unwrap().auto);
    }

    #[test]
    fn a_deleted_group_returns_its_members() {
        let (store, user) = stand();
        store.put_group(user, "Accounting", &["olga@partner.test".into(), "Max@partner.test".into()]).unwrap();
        let id = store.list_groups(user).unwrap()[0].id;

        // Someone else's group cannot be deleted and its members cannot be learned.
        let stranger = store.create_user("guest", "long-enough-pass", Role::User).unwrap();
        assert!(store.delete_group(stranger, id).unwrap().is_none());
        assert_eq!(store.list_groups(user).unwrap().len(), 1);

        let gone = store.delete_group(user, id).unwrap().expect("one's own group is deleted");
        assert_eq!(gone.name, "Accounting");
        assert_eq!(gone.emails, vec!["max@partner.test", "olga@partner.test"]);
        assert!(store.list_groups(user).unwrap().is_empty());
        assert!(store.delete_group(user, id).unwrap().is_none());

        // By name and members it is created anew: that is the undo.
        store.put_group(user, &gone.name, &gone.emails).unwrap();
        let back = &store.list_groups(user).unwrap()[0];
        assert_eq!((back.name.as_str(), back.emails.len()), ("Accounting", 2));
    }

    #[test]
    fn book_filter_search_and_order() {
        let (store, user) = stand();
        store.touch_contact(user, "zoya@a.test", "Zoe", false).unwrap();
        store.touch_contact(user, "anna@a.test", "anna", true).unwrap();
        store.touch_contact(user, "anna@a.test", "anna", true).unwrap();
        store.touch_contact(user, "robot@a.test", "", false).unwrap();
        store.save_person(user, None, "boris@b.test", "Boris", "Warehouse 50%", "").unwrap();

        // By name, case-insensitive; a nameless one by address.
        assert_eq!(names(&store, user, &BookQuery::default()), vec!["anna", "Boris", "robot@a.test", "Zoe"]);

        let written = BookQuery { show: Show::Written, ..Default::default() };
        assert_eq!(names(&store, user, &written), vec!["anna"]);
        assert_eq!(store.count_people(user, &written).unwrap(), 1);

        let often = BookQuery { order: Order::Often, ..Default::default() };
        assert_eq!(names(&store, user, &often)[0], "anna");

        let find = |words: &str| names(&store, user, &BookQuery { words: words.into(), ..Default::default() });
        assert_eq!(find("ANN"), vec!["anna"]);
        assert_eq!(find("b.test"), vec!["Boris"]);
        assert_eq!(find("warehouse"), vec!["Boris"]);
        // Wildcard characters are ordinary letters.
        assert_eq!(find("50%"), vec!["Boris"]);
        assert!(find("%").len() == 1, "a percent searches for a percent, not for everything");
        assert!(find("_").is_empty());
    }

    #[test]
    fn recipient_names_are_taken_from_the_book_regardless_of_case() {
        let (store, user) = stand();
        store.remember_outgoing(user, "Olga@Partner.test", "Olga Vershinina").unwrap();
        store.remember_outgoing(user, "tom@becker.test", "").unwrap();

        let names = store
            .contact_names(user, &["olga@partner.test".into(), "TOM@becker.test".into(), "nobody@x.test".into()])
            .unwrap();
        // Only those with a name: an address without a name has nothing to be labelled with.
        assert_eq!(names, vec![("olga@partner.test".to_string(), "Olga Vershinina".to_string())]);
        assert!(store.contact_names(user, &[]).unwrap().is_empty());

        // Someone else's book does not give out its names.
        let other = store.create_user("guest", "long-enough-pass", crate::store::models::Role::User).unwrap();
        assert!(store.contact_names(other, &["olga@partner.test".into()]).unwrap().is_empty());
    }
}
