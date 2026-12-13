// SPDX-License-Identifier: AGPL-3.0-only
//! Meetings: the same as in invitations, but as a grid.

use anyhow::Result;
use rusqlite::params;

use super::Store;

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

#[derive(Debug, Clone)]
pub struct Event {
    pub id: i64,
    pub message_id: Option<i64>,
    pub uid: String,
    pub summary: String,
    pub location: String,
    pub organizer: String,
    pub starts_at: i64,
    pub ends_at: Option<i64>,
    pub answer: String,
    pub cancelled: bool,
    /// The recurrence rule; empty means a single meeting.
    pub rrule: String,
}

/// A subscription to a person's calendar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Feed {
    pub created_at: i64,
    /// When the address was last fetched.
    pub fetched_at: Option<i64>,
}

/// The start of the secret in a subscription address: it is recognised by it in someone else's log
/// and not confused with a site key.
pub const FEED_PREFIX: &str = "mrcal_";

/// How many meetings we serve in one subscription. A phone calendar cannot
/// digest more, and a person never has that many anyway.
const FEED_MAX: i64 = 5000;

impl Store {
    // ── Subscription ────────────────────────────────────────────────────

    /// Whether the person has a subscription and whether it is used.
    pub fn calendar_feed(&self, user_id: i64) -> Result<Option<Feed>> {
        use rusqlite::OptionalExtension;
        self.with_conn(|conn| {
            Ok(conn
                .query_row("SELECT created_at, fetched_at FROM calendar_feeds WHERE user_id = ?1", params![user_id], |row| {
                    Ok(Feed { created_at: row.get(0)?, fetched_at: row.get(1)? })
                })
                .optional()?)
        })
    }

    /// Creates the subscription anew and returns its address secret, the only
    /// time: the database keeps a fingerprint. The previous address stops working
    /// from this minute.
    pub fn make_calendar_feed(&self, user_id: i64) -> Result<String> {
        let secret = format!("{FEED_PREFIX}{}", super::outreach::new_token()?);
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO calendar_feeds (user_id, digest, created_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT (user_id) DO UPDATE SET digest = excluded.digest, created_at = excluded.created_at, fetched_at = NULL",
                params![user_id, super::apikeys::digest(&secret), now()],
            )?;
            Ok(())
        })?;
        Ok(secret)
    }

    /// Turns the subscription off. Returns whether it existed.
    pub fn drop_calendar_feed(&self, user_id: i64) -> Result<bool> {
        self.with_conn(|conn| Ok(conn.execute("DELETE FROM calendar_feeds WHERE user_id = ?1", params![user_id])? == 1))
    }

    /// Whose address this is, and a mark that it was fetched. For a disabled
    /// person the subscription does not answer: they cannot sign in either.
    pub fn calendar_feed_owner(&self, secret: &str) -> Result<Option<(i64, String)>> {
        use rusqlite::OptionalExtension;
        if !secret.starts_with(FEED_PREFIX) || secret.len() > 80 {
            return Ok(None);
        }
        self.with_conn(|conn| {
            let found: Option<(i64, String)> = conn
                .query_row(
                    "SELECT u.id, u.login FROM calendar_feeds f JOIN users u ON u.id = f.user_id
                     WHERE f.digest = ?1 AND u.is_active = 1",
                    params![super::apikeys::digest(secret)],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            if let Some((user_id, _)) = &found {
                conn.execute("UPDATE calendar_feeds SET fetched_at = ?1 WHERE user_id = ?2", params![now(), user_id])?;
            }
            Ok(found)
        })
    }

    /// Meetings for the subscription: everything that started no earlier than `since`, and everything
    /// that recurs. Meetings the person declined do not go: they have nothing to do
    /// in their calendar.
    pub fn events_for_feed(&self, user_id: i64, since: i64) -> Result<Vec<crate::ics::FeedEvent>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT uid, summary, location, organizer, starts_at, ends_at, answer, cancelled, rrule, sequence
                 FROM events
                 WHERE user_id = ?1 AND answer != 'no' AND (rrule != '' OR starts_at >= ?2)
                 ORDER BY starts_at, id
                 LIMIT ?3",
            )?;
            let rows = stmt.query_map(params![user_id, since, FEED_MAX], |row| {
                Ok(crate::ics::FeedEvent {
                    uid: row.get(0)?,
                    summary: row.get(1)?,
                    location: row.get(2)?,
                    organizer: row.get(3)?,
                    starts_at: row.get(4)?,
                    ends_at: row.get(5)?,
                    tentative: row.get::<_, String>(6)? == "maybe",
                    cancelled: row.get::<_, i64>(7)? != 0,
                    rrule: row.get(8)?,
                    sequence: row.get(9)?,
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    // ── Meetings ────────────────────────────────────────────────────────

    /// Records a meeting from an invitation.
    ///
    /// A reschedule comes as a new email with the same `uid` and a bigger `sequence`:
    /// such an invitation replaces the previous one. A smaller `sequence` is ignored:
    /// it is a late copy of an old email, and it would move the meeting back.
    ///
    /// The email is optional: a person schedules their own meeting themselves, and there is no email
    /// behind it: nothing to refer to there.
    ///
    /// Cancelling a meeting the person does not have creates nothing: there is nothing
    /// to cancel. Earlier it landed in the calendar as a crossed-out line, about a
    /// meeting the person is hearing of for the first time.
    pub fn upsert_event(
        &self,
        user_id: i64,
        message_id: Option<i64>,
        invite: &crate::ics::Invite,
    ) -> Result<()> {
        let Some(starts_at) = invite.starts_at else {
            return Ok(());
        };
        if invite.uid.trim().is_empty() {
            return Ok(());
        }

        self.with_conn(|conn| {
            if invite.cancelled() {
                use rusqlite::OptionalExtension;
                let known: Option<i64> = conn
                    .query_row(
                        "SELECT 1 FROM events WHERE user_id = ?1 AND uid = ?2",
                        params![user_id, invite.uid.trim()],
                        |row| row.get(0),
                    )
                    .optional()?;
                if known.is_none() {
                    return Ok(());
                }
            }

            conn.execute(
                "INSERT INTO events
                     (user_id, message_id, uid, summary, location, organizer,
                      starts_at, ends_at, cancelled, sequence, created_at, rrule)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)
                 ON CONFLICT (user_id, uid) DO UPDATE SET
                     message_id = excluded.message_id,
                     summary    = excluded.summary,
                     location   = excluded.location,
                     organizer  = excluded.organizer,
                     starts_at  = excluded.starts_at,
                     ends_at    = excluded.ends_at,
                     cancelled  = excluded.cancelled,
                     sequence   = excluded.sequence,
                     rrule      = excluded.rrule
                 WHERE excluded.sequence >= events.sequence",
                params![
                    user_id,
                    message_id,
                    invite.uid.trim(),
                    invite.summary,
                    invite.location,
                    invite.organizer,
                    starts_at,
                    invite.ends_at,
                    invite.cancelled() as i64,
                    invite.sequence,
                    now(),
                    invite.rrule
                ],
            )?;
            Ok(())
        })
    }

    /// Meetings that may fall into the span.
    ///
    /// Single ones are picked by start time, recurring ones all that
    /// started before the end of the span: "every Tuesday" was set up once
    /// and would not fall into this week by its start date, yet it must run in it.
    /// The display spreads them over days.
    pub fn events_between(&self, user_id: i64, from: i64, to: i64) -> Result<Vec<Event>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, message_id, uid, summary, location, organizer,
                        starts_at, ends_at, answer, cancelled, rrule
                 FROM events
                 WHERE user_id = ?1
                   AND ((rrule = \'\' AND starts_at >= ?2 AND starts_at < ?3)
                        OR (rrule != \'\' AND starts_at < ?3))
                 ORDER BY starts_at",
            )?;
            let rows = stmt.query_map(params![user_id, from, to], |row| {
                Ok(Event {
                    id: row.get(0)?,
                    message_id: row.get(1)?,
                    uid: row.get(2)?,
                    summary: row.get(3)?,
                    location: row.get(4)?,
                    organizer: row.get(5)?,
                    starts_at: row.get(6)?,
                    ends_at: row.get(7)?,
                    answer: row.get(8)?,
                    cancelled: row.get::<_, i64>(9)? != 0,
                    rrule: row.get(10)?,
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// A person's meeting id by its UID.
    pub fn event_id_by_uid(&self, user_id: i64, uid: &str) -> Result<Option<i64>> {
        use rusqlite::OptionalExtension;
        self.with_conn(|conn| Ok(conn.query_row("SELECT id FROM events WHERE user_id = ?1 AND uid = ?2", params![user_id, uid], |row| row.get(0)).optional()?))
    }

    /// Remembers whom one's own meeting invited: the cancellation will go to them later.
    pub fn set_event_attendees(&self, user_id: i64, uid: &str, attendees: &[String]) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE events SET attendees = ?1 WHERE user_id = ?2 AND uid = ?3",
                params![attendees.join(","), user_id, uid],
            )?;
            Ok(())
        })
    }

    /// One's own meeting is one the person called: one of their mailboxes stands
    /// as its organizer. Returns it together with the attendees and the revision
    /// number.
    ///
    /// One's own meeting cannot be recognised by "there is no email behind it": as soon as
    /// one's own second mailbox is invited, the invitation arrives as an email, and
    /// the meeting turns out to be "with an email".
    pub fn own_event(&self, user_id: i64, id: i64) -> Result<Option<(Event, Vec<String>, i64)>> {
        self.with_conn(|conn| {
            use rusqlite::OptionalExtension;

            Ok(conn
                .query_row(
                    "SELECT id, message_id, uid, summary, location, organizer,
                            starts_at, ends_at, answer, cancelled, rrule, attendees, sequence
                     FROM events
                     WHERE user_id = ?1 AND id = ?2
                       AND lower(organizer) IN (
                             SELECT lower(a.email) FROM accounts a
                             JOIN account_access acc ON acc.account_id = a.id
                             WHERE acc.user_id = ?1
                         )",
                    params![user_id, id],
                    |row| {
                        let attendees: String = row.get(11)?;
                        Ok((
                            Event {
                                id: row.get(0)?,
                                message_id: row.get(1)?,
                                uid: row.get(2)?,
                                summary: row.get(3)?,
                                location: row.get(4)?,
                                organizer: row.get(5)?,
                                starts_at: row.get(6)?,
                                ends_at: row.get(7)?,
                                answer: row.get(8)?,
                                cancelled: row.get::<_, i64>(9)? != 0,
                                rrule: row.get(10)?,
                            },
                            attendees
                                .split(',')
                                .map(str::trim)
                                .filter(|a| !a.is_empty())
                                .map(str::to_string)
                                .collect(),
                            row.get(12)?,
                        ))
                    },
                )
                .optional()?)
        })
    }

    /// Marks one's own meeting cancelled. Does not delete it: a cancelled meeting is
    /// more useful in the grid than an empty space.
    pub fn cancel_event(&self, user_id: i64, id: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE events SET cancelled = 1, sequence = sequence + 1
                 WHERE user_id = ?1 AND id = ?2
                   AND lower(organizer) IN (
                             SELECT lower(a.email) FROM accounts a
                             JOIN account_access acc ON acc.account_id = a.id
                             WHERE acc.user_id = ?1
                         )",
                params![user_id, id],
            )?;
            Ok(())
        })
    }

    /// Removes one's own meeting from the calendar for good.
    ///
    /// Only one without an email behind it: a meeting from an email would come back
    /// at the next invitation parsing.
    pub fn delete_event(&self, user_id: i64, id: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "DELETE FROM events WHERE user_id = ?1 AND id = ?2 AND message_id IS NULL",
                params![user_id, id],
            )?;
            Ok(())
        })
    }

    /// Our answer to an invitation: it is also the meeting's state.
    pub fn set_event_answer(&self, user_id: i64, uid: &str, answer: &str) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE events SET answer = ?1 WHERE user_id = ?2 AND uid = ?3",
                params![answer, user_id, uid],
            )?;
            Ok(())
        })
    }

    /// Emails with invitations not yet parsed into the calendar: the email id,
    /// those whose mailbox is open to them, and the path to the body.
    ///
    /// A parsed email is marked (`mark_invite_read`) and does not come here
    /// again, whatever came out of parsing.
    ///
    /// One's own invitation (a copy in "Sent" of an email the person
    /// sent from here) is not parsed for them: they scheduled the meeting themselves, they
    /// already have it, and if they removed it, there is no reason to bring it back. For
    /// them such an email drops out of the list; for everyone else the mailbox is open to,
    /// the meeting from it lands as usual.
    pub fn messages_with_invites(&self, limit: i64) -> Result<Vec<(i64, Vec<i64>, String)>> {
        self.with_conn(|conn| {
            let letters: Vec<(i64, i64, String, Option<i64>)> = {
                let mut stmt = conn.prepare(
                    "SELECT m.id, m.account_id, m.body_path,
                            (SELECT o.user_id FROM outbox o
                              WHERE f.role = 'sent' AND m.message_id IS NOT NULL AND m.message_id != ''
                                AND o.message_id = m.message_id
                              ORDER BY o.id DESC LIMIT 1)
                     FROM messages m
                     JOIN folders f ON f.id = m.folder_id
                     WHERE m.has_calendar = 1 AND m.body_path IS NOT NULL
                       AND m.invite_read_at IS NULL
                     ORDER BY m.received_at
                     LIMIT ?1",
                )?;
                let rows = stmt.query_map(params![limit], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                })?;
                rows.collect::<rusqlite::Result<_>>()?
            };

            let mut out = Vec::with_capacity(letters.len());
            for (id, account_id, path, sender) in letters {
                let mut stmt = conn.prepare("SELECT user_id FROM account_access WHERE account_id = ?1")?;
                let users = stmt
                    .query_map(params![account_id], |row| row.get(0))?
                    .collect::<rusqlite::Result<Vec<i64>>>()?
                    .into_iter()
                    .filter(|user| Some(*user) != sender)
                    .collect();
                out.push((id, users, path));
            }
            Ok(out)
        })
    }

    pub fn mark_invite_read(&self, message_id: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE messages SET invite_read_at = ?1 WHERE id = ?2",
                params![now(), message_id],
            )?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::messages::NewMessage;
    use crate::store::models::{FolderRole, Role, Security};
    use crate::store::users::NewAccount;

    fn invite(uid: &str, method: &str) -> crate::ics::Invite {
        crate::ics::Invite {
            summary: "Call".into(),
            organizer: "derek@fornax.test".into(),
            starts_at: Some(2_000_000_000),
            ends_at: Some(2_000_003_600),
            method: method.into(),
            uid: uid.into(),
            ..Default::default()
        }
    }

    fn count(store: &Store, user: i64) -> i64 {
        store
            .with_conn(|conn| Ok(conn.query_row("SELECT count(*) FROM events WHERE user_id = ?1", [user], |row| row.get(0))?))
            .unwrap()
    }

    /// Cancelling a meeting the person does not have puts nothing in the calendar;
    /// cancelling a known one cancels it.
    #[test]
    fn cancelling_an_unknown_meeting_creates_nothing() {
        let store = Store::open_in_memory().unwrap();
        let user = store.create_user("derek", "long-enough-pass", Role::Admin).unwrap();

        store.upsert_event(user, None, &invite("gone@mailrust", "CANCEL")).unwrap();
        assert_eq!(count(&store, user), 0);

        store.upsert_event(user, None, &invite("known@mailrust", "REQUEST")).unwrap();
        store.upsert_event(user, None, &invite("known@mailrust", "CANCEL")).unwrap();
        let cancelled: i64 = store
            .with_conn(|conn| Ok(conn.query_row("SELECT cancelled FROM events WHERE uid = 'known@mailrust'", [], |row| row.get(0))?))
            .unwrap();
        assert_eq!((count(&store, user), cancelled), (1, 1));
    }

    /// The subscription: the address is shown once, the database has a fingerprint; a new address
    /// cancels the previous one; for a disabled person the subscription does not answer.
    #[test]
    fn the_subscription_lets_in_by_secret_and_only_while_the_person_is_enabled() {
        let store = Store::open_in_memory().unwrap();
        let derek = store.create_user("derek", "long-enough-pass", Role::Admin).unwrap();
        let olga = store.create_user("olga", "long-enough-pass", Role::User).unwrap();
        assert_eq!(store.calendar_feed(derek).unwrap(), None);
        assert!(!store.drop_calendar_feed(derek).unwrap());

        let first = store.make_calendar_feed(derek).unwrap();
        assert!(first.starts_with(FEED_PREFIX) && first.len() == FEED_PREFIX.len() + 32, "{first}");
        let dump: String = store.with_conn(|conn| Ok(conn.query_row("SELECT digest FROM calendar_feeds", [], |row| row.get(0))?)).unwrap();
        assert!(!dump.contains(&first[FEED_PREFIX.len()..]), "the database holds a fingerprint, not the secret itself");
        assert_eq!(store.calendar_feed(derek).unwrap().unwrap().fetched_at, None);

        assert_eq!(store.calendar_feed_owner(&first).unwrap(), Some((derek, "derek".to_string())));
        assert!(store.calendar_feed(derek).unwrap().unwrap().fetched_at.is_some(), "the fetch by address is marked");
        for wrong in ["", "mrcal_", "mrcal_00000000000000000000000000000000", &first[FEED_PREFIX.len()..], &format!("{first}0")] {
            assert_eq!(store.calendar_feed_owner(wrong).unwrap(), None, "{wrong}");
        }

        // A new address cancels the previous one and starts the count over.
        let second = store.make_calendar_feed(derek).unwrap();
        assert!(second != first && store.calendar_feed_owner(&first).unwrap().is_none());
        assert_eq!(store.calendar_feed(derek).unwrap().unwrap().fetched_at, None);
        assert_eq!(store.calendar_feed_owner(&second).unwrap().map(|(id, _)| id), Some(derek));
        // Each has their own.
        let hers = store.make_calendar_feed(olga).unwrap();
        assert_eq!(store.calendar_feed_owner(&hers).unwrap().map(|(id, _)| id), Some(olga));

        // For a disabled person the subscription does not answer; enabled again, it answers again.
        store.set_user_active(olga, false).unwrap();
        assert_eq!(store.calendar_feed_owner(&hers).unwrap(), None);
        store.set_user_active(olga, true).unwrap();
        assert!(store.calendar_feed_owner(&hers).unwrap().is_some());

        assert!(store.drop_calendar_feed(derek).unwrap());
        assert!(store.calendar_feed_owner(&second).unwrap().is_none() && store.calendar_feed(derek).unwrap().is_none());
        // The person was deleted: their address is gone.
        store.delete_user(olga).unwrap();
        assert!(store.calendar_feed_owner(&hers).unwrap().is_none());
    }

    /// The subscription gets meetings from recently on and all recurring ones, without those
    /// the person declined and without other people's.
    #[test]
    fn the_subscription_gets_own_meetings_except_declined_and_old_ones() {
        let store = Store::open_in_memory().unwrap();
        let derek = store.create_user("derek", "long-enough-pass", Role::Admin).unwrap();
        let olga = store.create_user("olga", "long-enough-pass", Role::User).unwrap();
        let at = |uid: &str, starts: i64, rrule: &str| crate::ics::Invite {
            starts_at: Some(starts),
            ends_at: Some(starts + 3600),
            rrule: rrule.into(),
            sequence: 3,
            ..invite(uid, "REQUEST")
        };
        store.upsert_event(derek, None, &at("old", 1_000, "")).unwrap();
        store.upsert_event(derek, None, &at("weekly", 2_000, "FREQ=WEEKLY;BYDAY=TU")).unwrap();
        store.upsert_event(derek, None, &at("soon", 900_000, "")).unwrap();
        store.upsert_event(derek, None, &at("maybe", 910_000, "")).unwrap();
        store.upsert_event(derek, None, &at("refused", 920_000, "")).unwrap();
        store.upsert_event(derek, None, &at("off", 930_000, "")).unwrap();
        store.upsert_event(derek, None, &crate::ics::Invite { method: "CANCEL".into(), sequence: 4, ..at("off", 930_000, "") }).unwrap();
        store.upsert_event(olga, None, &at("hers", 940_000, "")).unwrap();
        store.set_event_answer(derek, "maybe", "maybe").unwrap();
        store.set_event_answer(derek, "refused", "no").unwrap();

        let feed = store.events_for_feed(derek, 500_000).unwrap();
        assert_eq!(feed.iter().map(|e| e.uid.as_str()).collect::<Vec<_>>(), vec!["weekly", "soon", "maybe", "off"]);
        let by = |uid: &str| feed.iter().find(|e| e.uid == uid).unwrap();
        assert_eq!((by("weekly").rrule.as_str(), by("weekly").sequence, by("soon").ends_at), ("FREQ=WEEKLY;BYDAY=TU", 3, Some(903_600)));
        assert!(by("maybe").tentative && !by("soon").tentative && by("off").cancelled && !by("soon").cancelled);
        assert_eq!(store.events_for_feed(olga, 0).unwrap().len(), 1);
    }

    /// One's own invitation from "Sent" is not parsed for the sender: otherwise
    /// their own meeting got tied to the email and stopped being removable, and
    /// a removed one came back. For someone the same mailbox is open to, the meeting from
    /// the email lands as usual.
    #[test]
    fn an_own_invitation_from_sent_is_not_parsed_for_the_sender() {
        let store = Store::open_in_memory().unwrap();
        let key = crate::crypto::MasterKey::for_tests();
        let derek = store.create_user("derek", "long-enough-pass", Role::Admin).unwrap();
        let helper = store.create_user("helper", "long-enough-pass", Role::User).unwrap();
        let account = store
            .create_account(
                &key,
                &NewAccount {
                    user_id: derek,
                    label: "Derek".into(),
                    email: "derek@fornax.test".into(),
                    color: "#000000".into(),
                    imap_host: "127.0.0.1".into(),
                    imap_port: 993,
                    imap_security: Security::Tls,
                    imap_user: "derek@fornax.test".into(),
                    imap_password: "p".into(),
                    smtp_host: "127.0.0.1".into(),
                    smtp_port: 465,
                    smtp_security: Security::Tls,
                    smtp_user: "derek@fornax.test".into(),
                    smtp_password: "p".into(),
                    imap_trust: None,
                    smtp_trust: None,
                },
            )
            .unwrap();
        store.grant_access(account, helper, "read").unwrap();
        let sent = store.upsert_folder(account, "Sent", "Sent", "/", Some(FolderRole::Sent), true, Some(1)).unwrap().0;
        let inbox = store.upsert_folder(account, "INBOX", "INBOX", "/", Some(FolderRole::Inbox), true, Some(1)).unwrap().0;

        let letter = |folder: i64, uid: u32, id: &str| {
            let message = store
                .upsert_message(&NewMessage {
                    account_id: account,
                    folder_id: folder,
                    uid,
                    message_id: Some(id.into()),
                    subject: "Invitation".into(),
                    has_calendar: true,
                    received_at: 100 + i64::from(uid),
                    ..NewMessage::default()
                })
                .unwrap();
            store.set_body_path(message, "/nowhere.eml").unwrap();
            message
        };

        // An email sent from here: it stands in the queue
        // as sent; its copy lies in "Sent".
        store
            .enqueue_mail(&crate::store::outbox::NewQueued {
                user_id: derek,
                account_id: account,
                subject: "Invitation".into(),
                recipients: vec!["guest@outside.test".into()],
                raw: Vec::new(),
                message_id: "own-invite@fornax.test".into(),
                send_at: 0,
            })
            .unwrap();
        let echo = letter(sent, 1, "own-invite@fornax.test");
        // An email sent from a phone: it was never in the queue.
        let phone = letter(sent, 2, "from-phone@fornax.test");
        // And someone else's invitation in the inbox.
        let incoming = letter(inbox, 3, "theirs@partner.test");

        let found = store.messages_with_invites(10).unwrap();
        let users = |id: i64| found.iter().find(|(message, _, _)| *message == id).map(|(_, users, _)| users.clone()).unwrap();
        assert_eq!(users(echo), vec![helper], "the sender's own echo is not parsed for them");
        let mut both = users(phone);
        both.sort();
        assert_eq!(both, vec![derek, helper], "an email from a phone goes to everyone the mailbox is open to");
        assert_eq!(users(incoming).len(), 2);
    }
}
