// SPDX-License-Identifier: AGPL-3.0-only
//! Tasks: what to do, by which day and on which email.

use anyhow::Result;
use rusqlite::{OptionalExtension, params};

use super::Store;

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// How many open tasks we keep per person. A to-do list that does not
/// fit in the head stops being read long before this number; the limit
/// is against a script that creates them without count.
pub const OPEN_MAX: i64 = 1000;

/// The longest task: one line of a to-do, not an email.
const TITLE_MAX: usize = 300;
const NOTES_MAX: usize = 4000;

/// A task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Task {
    pub id: i64,
    pub title: String,
    pub notes: String,
    pub due_at: Option<i64>,
    pub done_at: Option<i64>,
    /// The mailbox and email id (Message-ID) the task came from. Empty means the task
    /// stands on its own.
    pub account_id: Option<i64>,
    pub anchor: String,
    /// The email's subject and sender as of the day it was recorded.
    pub subject: String,
    pub sender: String,
    pub created_at: i64,
    /// The email in the client, if it still exists and is open to the person: the task
    /// leads back by it.
    pub message_id: Option<i64>,
    /// The campaign recipient for whom the chain created the task: "call",
    /// "time to follow up". Once done, the chain moves on.
    pub prospect_id: Option<i64>,
    /// Their campaign and address: the task leads to them by these. None means the recipient
    /// or the campaign no longer exists.
    pub campaign_id: Option<i64>,
    pub prospect_email: String,
}

impl Task {
    pub fn done(&self) -> bool {
        self.done_at.is_some()
    }
}

/// Where a task came from: the mailbox, the email id, its subject and sender.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Source {
    pub account_id: i64,
    pub anchor: String,
    pub subject: String,
    pub sender: String,
}

/// A task with the email it leads to. The email is looked up by id in its
/// mailbox, and only among what is open to the person: access to the mailbox may have been
/// taken away after the task was recorded. Of several copies of the email (inbox
/// and archive, trash) we take the one not in the trash.
const TASK: &str = "t.id, t.title, t.notes, t.due_at, t.done_at, t.account_id, t.anchor, t.subject, t.sender, t.created_at,
    (SELECT m.id FROM messages m
       JOIN folders f ON f.id = m.folder_id
       JOIN account_access x ON x.account_id = m.account_id AND x.user_id = t.user_id
      WHERE t.anchor != '' AND m.account_id = t.account_id AND m.message_id = t.anchor
      ORDER BY f.role IS NOT NULL AND f.role IN ('trash', 'junk'), m.id
      LIMIT 1),
    t.prospect_id,
    (SELECT p.campaign_id FROM prospects p JOIN campaigns c ON c.id = p.campaign_id AND c.user_id = t.user_id WHERE p.id = t.prospect_id),
    (SELECT p.email FROM prospects p JOIN campaigns c ON c.id = p.campaign_id AND c.user_id = t.user_id WHERE p.id = t.prospect_id)";

fn read(row: &rusqlite::Row) -> rusqlite::Result<Task> {
    Ok(Task {
        id: row.get(0)?,
        title: row.get(1)?,
        notes: row.get(2)?,
        due_at: row.get(3)?,
        done_at: row.get(4)?,
        account_id: row.get(5)?,
        anchor: row.get(6)?,
        subject: row.get(7)?,
        sender: row.get(8)?,
        created_at: row.get(9)?,
        message_id: row.get(10)?,
        prospect_id: row.get(11)?,
        campaign_id: row.get(12)?,
        prospect_email: row.get::<_, Option<String>>(13)?.unwrap_or_default(),
    })
}

fn cut(text: &str, max: usize) -> String {
    text.trim().chars().take(max).collect()
}

impl Store {
    /// Records a task. `source` is the email it came from; a task
    /// created on its own has none.
    pub fn add_task(&self, user_id: i64, title: &str, due_at: Option<i64>, source: Option<&Source>) -> Result<i64> {
        // One line: a line break in the title is already a note.
        let title = cut(&title.split_whitespace().collect::<Vec<_>>().join(" "), TITLE_MAX);
        anyhow::ensure!(!title.is_empty(), crate::i18n::told("told_task_empty"));
        self.with_conn(|conn| {
            let open: i64 = conn.query_row("SELECT count(*) FROM tasks WHERE user_id = ?1 AND done_at IS NULL", params![user_id], |row| row.get(0))?;
            anyhow::ensure!(open < OPEN_MAX, crate::i18n::told("told_task_many"));
            let empty = Source::default();
            let from = source.unwrap_or(&empty);
            conn.execute(
                "INSERT INTO tasks (user_id, title, due_at, account_id, anchor, subject, sender, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![user_id, title, due_at, source.map(|s| s.account_id), from.anchor, cut(&from.subject, TITLE_MAX), cut(&from.sender, 200), now()],
            )?;
            Ok(conn.last_insert_rowid())
        })
    }

    /// A task from a campaign: a chain step the person does. Its `subject` and
    /// `sender` are the campaign and the recipient: the task line says who it is
    /// about in the same words as a task from an email. While the previous task for
    /// the recipient is open, a second one is not created: `None`. The same
    /// when the person is at the task limit: the campaign does not stall because of it,
    /// the recipient is visible in it as waiting even without a task.
    pub fn add_prospect_task(
        &self,
        user_id: i64,
        prospect_id: i64,
        title: &str,
        notes: &str,
        due_at: Option<i64>,
        campaign: &str,
        who: &str,
    ) -> Result<Option<i64>> {
        let title = cut(&title.split_whitespace().collect::<Vec<_>>().join(" "), TITLE_MAX);
        anyhow::ensure!(!title.is_empty(), crate::i18n::told("told_task_empty"));
        self.with_conn(|conn| {
            let (open, same): (i64, i64) = conn.query_row(
                "SELECT count(*), coalesce(sum(prospect_id = ?2), 0) FROM tasks WHERE user_id = ?1 AND done_at IS NULL",
                params![user_id, prospect_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            if same > 0 || open >= OPEN_MAX {
                return Ok(None);
            }
            conn.execute(
                "INSERT INTO tasks (user_id, title, notes, due_at, subject, sender, prospect_id, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![user_id, title, cut(notes, NOTES_MAX), due_at, cut(campaign, TITLE_MAX), cut(who, 200), prospect_id, now()],
            )?;
            Ok(Some(conn.last_insert_rowid()))
        })
    }

    /// The step for the recipient was done or skipped in the campaign itself: their open
    /// tasks are closed (`done`) or removed: there is nothing to do on them.
    pub fn close_prospect_tasks(&self, prospect_id: i64, done: bool) -> Result<usize> {
        self.with_conn(|conn| {
            Ok(if done {
                conn.execute("UPDATE tasks SET done_at = ?1 WHERE prospect_id = ?2 AND done_at IS NULL", params![now(), prospect_id])?
            } else {
                conn.execute("DELETE FROM tasks WHERE prospect_id = ?1 AND done_at IS NULL", params![prospect_id])?
            })
        })
    }

    /// Removes open campaign tasks that have nothing left to do:
    /// the recipient replied, unsubscribed, was put on hold or the person decided otherwise.
    /// They stopped waiting for the person, and the task about them would become untrue.
    pub fn sweep_prospect_tasks(&self) -> Result<usize> {
        self.with_conn(|conn| {
            Ok(conn.execute(
                "DELETE FROM tasks
                 WHERE done_at IS NULL AND prospect_id IS NOT NULL
                   AND prospect_id NOT IN (SELECT id FROM prospects WHERE status = 'hold' AND why IN ('task', 'later_due'))",
                [],
            )?)
        })
    }

    /// Where a task for this email would come from, if the email is open to the person.
    pub fn task_source(&self, user_id: i64, message_id: i64) -> Result<Option<Source>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT m.account_id, COALESCE(m.message_id, ''), m.subject,
                            CASE WHEN trim(m.from_name) != '' THEN trim(m.from_name) ELSE m.from_addr END
                     FROM messages m
                     JOIN account_access x ON x.account_id = m.account_id AND x.user_id = ?1
                     WHERE m.id = ?2",
                    params![user_id, message_id],
                    |row| Ok(Source { account_id: row.get(0)?, anchor: row.get(1)?, subject: row.get(2)?, sender: row.get(3)? }),
                )
                .optional()?)
        })
    }

    /// A person's tasks. Open ones by due date (without a due date at the end), with
    /// equal due dates in the order recorded; closed ones with the most recently done
    /// first.
    pub fn tasks(&self, user_id: i64, done: bool, limit: i64) -> Result<Vec<Task>> {
        self.with_conn(|conn| {
            let order = if done { "t.done_at DESC, t.id DESC" } else { "t.due_at IS NULL, t.due_at, t.id" };
            let state = if done { "IS NOT NULL" } else { "IS NULL" };
            let mut stmt = conn.prepare(&format!("SELECT {TASK} FROM tasks t WHERE t.user_id = ?1 AND t.done_at {state} ORDER BY {order} LIMIT ?2"))?;
            let rows = stmt.query_map(params![user_id, limit], read)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    pub fn task(&self, user_id: i64, id: i64) -> Result<Option<Task>> {
        self.with_conn(|conn| Ok(conn.query_row(&format!("SELECT {TASK} FROM tasks t WHERE t.user_id = ?1 AND t.id = ?2"), params![user_id, id], read).optional()?))
    }

    /// A person's tasks for the emails of a conversation, both open and done:
    /// the email shows both what is still ahead on it and what is already done.
    pub fn tasks_of_talk(&self, user_id: i64, account_id: i64, anchors: &[String]) -> Result<Vec<Task>> {
        if anchors.is_empty() {
            return Ok(Vec::new());
        }
        self.with_conn(|conn| {
            let marks = vec!["?"; anchors.len()].join(",");
            let mut stmt = conn.prepare(&format!(
                "SELECT {TASK} FROM tasks t
                 WHERE t.user_id = ? AND t.account_id = ? AND t.anchor IN ({marks})
                 ORDER BY t.done_at IS NOT NULL, t.due_at IS NULL, t.due_at, t.id"
            ))?;
            let mut values: Vec<rusqlite::types::Value> = vec![user_id.into(), account_id.into()];
            values.extend(anchors.iter().map(|anchor| rusqlite::types::Value::from(anchor.clone())));
            let rows = stmt.query_map(rusqlite::params_from_iter(values), read)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// How many tasks are in progress, and how many of them are overdue at this
    /// moment.
    pub fn task_counts(&self, user_id: i64, moment: i64) -> (i64, i64) {
        self.with_conn(|conn| {
            Ok(conn.query_row(
                "SELECT count(*), coalesce(sum(due_at IS NOT NULL AND due_at < ?2), 0) FROM tasks WHERE user_id = ?1 AND done_at IS NULL",
                params![user_id, moment],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?)
        })
        .unwrap_or((0, 0))
    }

    /// Edits a task: the words, the note and the due date.
    pub fn edit_task(&self, user_id: i64, id: i64, title: &str, notes: &str, due_at: Option<i64>) -> Result<()> {
        let title = cut(&title.split_whitespace().collect::<Vec<_>>().join(" "), TITLE_MAX);
        anyhow::ensure!(!title.is_empty(), crate::i18n::told("told_task_empty"));
        self.with_conn(|conn| {
            let changed = conn.execute(
                "UPDATE tasks SET title = ?1, notes = ?2, due_at = ?3 WHERE id = ?4 AND user_id = ?5",
                params![title, cut(notes, NOTES_MAX), due_at, id, user_id],
            )?;
            anyhow::ensure!(changed == 1, crate::i18n::told("told_no_task"));
            Ok(())
        })
    }

    /// Marks a task done or returns it to work. `false` means the person
    /// has no such task.
    pub fn set_task_done(&self, user_id: i64, id: i64, done: bool) -> Result<bool> {
        self.with_conn(|conn| {
            Ok(conn.execute(
                "UPDATE tasks SET done_at = CASE WHEN ?1 THEN coalesce(done_at, ?2) ELSE NULL END WHERE id = ?3 AND user_id = ?4",
                params![done, now(), id, user_id],
            )? == 1)
        })
    }

    /// Removes a task. Returns the removed one: it can be brought back with it.
    pub fn drop_task(&self, user_id: i64, id: i64) -> Result<Option<Task>> {
        let found = self.task(user_id, id)?;
        if found.is_some() {
            self.with_conn(|conn| Ok(conn.execute("DELETE FROM tasks WHERE id = ?1 AND user_id = ?2", params![id, user_id])?))?;
        }
        Ok(found)
    }

    /// Brings back a removed task, as it was.
    pub fn restore_task(&self, user_id: i64, task: &Task) -> Result<i64> {
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO tasks (user_id, title, notes, due_at, done_at, account_id, anchor, subject, sender, created_at, prospect_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, (SELECT id FROM accounts WHERE id = ?6), ?7, ?8, ?9, ?10, (SELECT id FROM prospects WHERE id = ?11))",
                params![
                    user_id,
                    task.title,
                    task.notes,
                    task.due_at,
                    task.done_at,
                    task.account_id,
                    task.anchor,
                    task.subject,
                    task.sender,
                    task.created_at,
                    task.prospect_id
                ],
            )?;
            Ok(conn.last_insert_rowid())
        })
    }

    /// Removes done tasks at once. Returns how many were removed.
    pub fn clear_done_tasks(&self, user_id: i64) -> Result<Vec<Task>> {
        let done = self.tasks(user_id, true, OPEN_MAX * 10)?;
        self.with_conn(|conn| Ok(conn.execute("DELETE FROM tasks WHERE user_id = ?1 AND done_at IS NOT NULL", params![user_id])?))?;
        Ok(done)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::messages::NewMessage;
    use crate::store::models::{FolderRole, Role, Security};
    use crate::store::users::NewAccount;

    struct Stand {
        store: Store,
        derek: i64,
        olga: i64,
        account: i64,
        inbox: i64,
        trash: i64,
    }

    fn stand() -> Stand {
        let store = Store::open_in_memory().unwrap();
        let derek = store.create_user("derek", "long-enough-pass", Role::Admin).unwrap();
        let olga = store.create_user("olga", "long-enough-pass", Role::User).unwrap();
        let account = store
            .create_account(
                &crate::crypto::MasterKey::for_tests(),
                &NewAccount {
                    user_id: derek,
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
        let folder = |path: &str, role: FolderRole| store.upsert_folder(account, path, path, "/", Some(role), true, Some(1)).unwrap().0;
        let (inbox, trash) = (folder("INBOX", FolderRole::Inbox), folder("Trash", FolderRole::Trash));
        Stand { store, derek, olga, account, inbox, trash }
    }

    impl Stand {
        fn letter(&self, folder: i64, uid: u32, number: &str, subject: &str) -> i64 {
            self.store
                .upsert_message(&NewMessage {
                    account_id: self.account,
                    folder_id: folder,
                    uid,
                    subject: subject.into(),
                    from_addr: "tom@becker.test".into(),
                    from_name: "Tom Becker".into(),
                    received_at: 1_700_000_000 + i64::from(uid),
                    message_id: Some(number.to_string()),
                    ..NewMessage::default()
                })
                .unwrap()
        }

        fn titles(&self, user: i64, done: bool) -> Vec<String> {
            self.store.tasks(user, done, 100).unwrap().into_iter().map(|task| task.title).collect()
        }
    }

    #[test]
    fn a_task_from_an_email_leads_back_to_it() {
        let s = stand();
        let letter = s.letter(s.inbox, 1, "<a@x.test>", "September invoice");
        let source = s.store.task_source(s.derek, letter).unwrap().unwrap();
        assert_eq!(source, Source { account_id: s.account, anchor: "<a@x.test>".into(), subject: "September invoice".into(), sender: "Tom Becker".into() });
        // Someone else's email will not become a task source.
        assert!(s.store.task_source(s.olga, letter).unwrap().is_none());

        let id = s.store.add_task(s.derek, "  Pay\ninvoice  ", Some(1_800_000_000), Some(&source)).unwrap();
        let task = s.store.task(s.derek, id).unwrap().unwrap();
        assert_eq!((task.title.as_str(), task.due_at, task.message_id, task.subject.as_str(), task.sender.as_str()), ("Pay invoice", Some(1_800_000_000), Some(letter), "September invoice", "Tom Becker"));
        assert!(!task.done());
        assert!(s.store.task(s.olga, id).unwrap().is_none(), "someone else's task is not visible");

        // The email was moved: the same id, another record: the task leads to the new one.
        s.store.with_conn(|conn| Ok(conn.execute("DELETE FROM messages WHERE id = ?1", [letter])?)).unwrap();
        assert_eq!(s.store.task(s.derek, id).unwrap().unwrap().message_id, None);
        let moved = s.letter(s.inbox, 7, "<a@x.test>", "September invoice");
        assert_eq!(s.store.task(s.derek, id).unwrap().unwrap().message_id, Some(moved));
        // A copy in the trash does not override the live one; with only the trash copy, it leads there.
        let binned = s.letter(s.trash, 3, "<a@x.test>", "September invoice");
        assert_eq!(s.store.task(s.derek, id).unwrap().unwrap().message_id, Some(moved));
        s.store.with_conn(|conn| Ok(conn.execute("DELETE FROM messages WHERE id = ?1", [moved])?)).unwrap();
        assert_eq!(s.store.task(s.derek, id).unwrap().unwrap().message_id, Some(binned));

        // A conversation has its tasks; another person has none.
        let of_talk = |user: i64, anchors: &[&str]| s.store.tasks_of_talk(user, s.account, &anchors.iter().map(|a| a.to_string()).collect::<Vec<_>>()).unwrap().len();
        assert_eq!((of_talk(s.derek, &["<a@x.test>", "<b@x.test>"]), of_talk(s.derek, &["<b@x.test>"]), of_talk(s.derek, &[]), of_talk(s.olga, &["<a@x.test>"])), (1, 0, 0, 0));

        // Access to the mailbox was taken away: the task stays but no longer leads to the email.
        s.store.grant_access(s.account, s.olga, "work").unwrap();
        let hers = s.store.add_task(s.olga, "Ask about the invoice", None, s.store.task_source(s.olga, binned).unwrap().as_ref()).unwrap();
        assert_eq!(s.store.task(s.olga, hers).unwrap().unwrap().message_id, Some(binned));
        s.store.revoke_access(s.account, s.olga).unwrap();
        let left = s.store.task(s.olga, hers).unwrap().unwrap();
        assert_eq!((left.message_id, left.subject.as_str()), (None, "September invoice"));
    }

    #[test]
    fn tasks_stand_by_due_date_and_get_closed() {
        let s = stand();
        let later = s.store.add_task(s.derek, "Later", Some(2_000), None).unwrap();
        let free = s.store.add_task(s.derek, "No due date", None, None).unwrap();
        let soon = s.store.add_task(s.derek, "Soon", Some(1_000), None).unwrap();
        s.store.add_task(s.olga, "Not mine", Some(500), None).unwrap();
        assert_eq!(s.titles(s.derek, false), vec!["Soon", "Later", "No due date"]);
        assert_eq!(s.store.task_counts(s.derek, 1_500), (3, 1), "three in progress, one overdue");
        assert_eq!(s.store.task_counts(s.derek, 100), (3, 0));

        // Done: it leaves the work list; brought back: it stands in its place, and
        // the "done" time does not shift with a repeated mark.
        assert!(s.store.set_task_done(s.derek, soon, true).unwrap());
        let done_at = s.store.task(s.derek, soon).unwrap().unwrap().done_at;
        assert!(done_at.is_some() && s.store.set_task_done(s.derek, soon, true).unwrap());
        assert_eq!(s.store.task(s.derek, soon).unwrap().unwrap().done_at, done_at);
        assert_eq!((s.titles(s.derek, false), s.titles(s.derek, true)), (vec!["Later".to_string(), "No due date".to_string()], vec!["Soon".to_string()]));
        assert_eq!(s.store.task_counts(s.derek, 1_500), (2, 0));
        assert!(s.store.set_task_done(s.derek, soon, false).unwrap());
        assert_eq!(s.titles(s.derek, false), vec!["Soon", "Later", "No due date"]);
        // Someone else's task cannot be closed or edited.
        assert!(!s.store.set_task_done(s.olga, soon, true).unwrap());
        assert!(s.store.edit_task(s.olga, soon, "Foreign hand", "", None).is_err());

        // Editing: words, note, due date; empty words are not accepted.
        s.store.edit_task(s.derek, free, " Now  with a due date ", "by Friday", Some(1_500)).unwrap();
        let edited = s.store.task(s.derek, free).unwrap().unwrap();
        assert_eq!((edited.title.as_str(), edited.notes.as_str(), edited.due_at), ("Now with a due date", "by Friday", Some(1_500)));
        assert!(s.store.edit_task(s.derek, free, "   ", "", None).is_err() && s.store.add_task(s.derek, " \n ", None, None).is_err());
        assert_eq!(s.titles(s.derek, false), vec!["Soon", "Now with a due date", "Later"]);

        // Remove and bring back: the same as it was.
        let gone = s.store.drop_task(s.derek, later).unwrap().unwrap();
        assert!(s.store.drop_task(s.derek, later).unwrap().is_none() && s.store.drop_task(s.olga, soon).unwrap().is_none());
        assert_eq!(s.titles(s.derek, false), vec!["Soon", "Now with a due date"]);
        let back = s.store.restore_task(s.derek, &gone).unwrap();
        let again = s.store.task(s.derek, back).unwrap().unwrap();
        assert_eq!((again.title.as_str(), again.due_at, again.created_at), ("Later", Some(2_000), gone.created_at));

        // Done tasks are removed at once; open ones stay.
        s.store.set_task_done(s.derek, soon, true).unwrap();
        s.store.set_task_done(s.derek, free, true).unwrap();
        assert_eq!(s.store.clear_done_tasks(s.derek).unwrap().len(), 2);
        assert_eq!((s.titles(s.derek, false), s.titles(s.derek, true).len()), (vec!["Later".to_string()], 0));
        // The person was deleted: their tasks are gone.
        s.store.delete_user(s.olga).unwrap();
        assert_eq!(s.store.with_conn(|conn| Ok(conn.query_row("SELECT count(*) FROM tasks", [], |row| row.get::<_, i64>(0))?)).unwrap(), 1);
    }
}
