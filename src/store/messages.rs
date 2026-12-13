// SPDX-License-Identifier: AGPL-3.0-only
//! Emails: writing to the index, list selection, full-text search.

use anyhow::{Context, Result};
use rusqlite::{OptionalExtension, params};

use super::Store;
use super::models::{Flags, FolderRole, MessageFull, MessageSummary};

/// A parsed email, ready to go into the index.
#[derive(Debug, Clone, Default)]
pub struct NewMessage {
    pub account_id: i64,
    pub folder_id: i64,
    pub uid: u32,
    pub message_id: Option<String>,
    pub in_reply_to: Option<String>,
    pub refs: Option<String>,
    pub subject: String,
    pub from_name: String,
    pub from_addr: String,
    pub reply_to_addr: String,
    pub to_addrs: Vec<String>,
    pub cc_addrs: Vec<String>,
    pub sent_at: Option<i64>,
    pub received_at: i64,
    pub size: i64,
    pub flags: u32,
    /// User IMAP flags: labels live under them.
    pub keywords: Vec<String>,
    pub has_attachments: bool,
    pub preview: String,
    pub spf_result: Option<String>,
    pub dkim_result: Option<String>,
    pub dmarc_result: Option<String>,
    pub list_unsubscribe: Option<String>,
    /// Text for the search index. Already cleaned of markup.
    pub search_body: String,
    /// Attachment names: we search by them too.
    pub attachment_names: Vec<String>,
    /// The email has a meeting invitation.
    pub has_calendar: bool,
    /// When the meeting from the invitation starts.
    pub event_at: Option<i64>,
    /// From a person, a newsletter or a notification; see `kind.rs`.
    pub kind: crate::kind::Kind,
    /// The email's files as a JSON string, for the chips in a list row.
    pub files: Option<String>,
    /// The icon, if the email is a reaction to another email.
    pub react: Option<String>,
}

/// Where the emails we show lie.
#[derive(Debug, Clone, Default, PartialEq)]
pub enum Scope {
    /// The inboxes of all mailboxes, without snoozed ones.
    #[default]
    Inbox,
    /// A folder by purpose (sent, archive, spam, trash) across all
    /// mailboxes at once.
    Role(FolderRole),
    /// One folder of one mailbox: one the person created themselves.
    Folder(i64),
    /// Flagged ones, wherever they lie.
    Flagged,
    /// Snoozed until a time.
    Snoozed,
    /// Conversations assigned to the person themselves and not dealt with yet:
    /// filed an email to the archive, and the job is done, it leaves the list; a new
    /// reply came, and the conversation returns.
    Assigned,
    /// Under a label. The value is its IMAP flag.
    Label(String),
    /// All mail except spam, trash and server copies of drafts:
    /// the default place for search.
    Everywhere,
    /// Absolutely all of it, with trash and spam: the `in:anywhere` search.
    Anywhere,
}

/// What we show in the list: the place, refinements and order.
///
/// Earlier each kind of list had its own selection, and next to it its own
/// count for pages: six selections, six counts, and each kind's condition
/// lived in two places. They drifted apart: a custom folder folded
/// a conversation into a row but counted emails one by one, and "next" led to
/// an empty page. Refinements ("unread", "with files", "one mailbox")
/// existed only in search, while search knew nothing about folders and searched everywhere,
/// including trash and spam.
///
/// Now there is one condition, and the list, the number and the search are built from it.
#[derive(Debug, Clone, Default)]
pub struct ListQuery {
    pub scope: Scope,
    /// Only this mailbox.
    pub account_id: Option<i64>,
    /// Only these mailboxes; empty means all the person sees. An agent is not given
    /// all of the person's mailboxes: the list narrows to its own.
    pub only_accounts: Vec<i64>,
    pub unread_only: bool,
    pub has_attachment: bool,
    /// Only emails of this kind: an inbox tab. The kind is taken with regard to
    /// where the person told to put the sender's emails.
    pub category: Option<crate::kind::Kind>,
    pub sort: Sort,
}

/// An email's kind as the person sees it: their word about the sender, and if
/// they said nothing, a guess from the email itself.
const KIND_JOIN: &str = "LEFT JOIN sender_kinds sk ON sk.user_id = ? AND sk.address = m.from_addr ";
const KIND_OF: &str = "coalesce(sk.kind, m.kind)";

impl ListQuery {
    /// Where we take from and under which conditions: joins, conditions and their values
    /// in order of appearance. The common part of the list, the count and the search.
    fn parts(&self, user_id: i64) -> (String, String, Vec<Box<dyn rusqlite::ToSql>>) {
        let mut joins = "JOIN account_access acc ON acc.account_id = m.account_id AND acc.user_id = ? \
                         JOIN folders f ON f.id = m.folder_id "
            .to_string();
        // A reaction email is a service one: it stands as an icon under the email it
        // answers, and it is not in lists or counters.
        let mut conds = String::from("AND m.reaction = 0 ");
        let mut params: Vec<Box<dyn rusqlite::ToSql>> = vec![Box::new(user_id)];

        // The value for the join goes before the condition values: in the query
        // it stands earlier.
        if self.category.is_some() {
            joins.push_str(KIND_JOIN);
            params.push(Box::new(user_id));
        }

        match &self.scope {
            Scope::Inbox => conds.push_str("AND f.role = 'inbox' AND m.snoozed_until IS NULL "),
            Scope::Role(role) => {
                conds.push_str("AND f.role = ? ");
                params.push(Box::new(role.as_str()));
            }
            Scope::Folder(id) => {
                conds.push_str("AND m.folder_id = ? ");
                params.push(Box::new(*id));
            }
            // A flagged email sent to the trash leaves "Flagged":
            // it is no longer looked for there.
            Scope::Flagged => conds.push_str(&format!(
                "AND (m.flags & {}) != 0 AND coalesce(f.role, '') NOT IN ('trash', 'junk') ",
                Flags::FLAGGED
            )),
            Scope::Snoozed => conds.push_str("AND m.snoozed_until IS NOT NULL "),
            // An assignment hangs on one email of a conversation, while we show it
            // whole: whoever took it is responsible for the conversation, not for one email.
            //
            // The list holds only what is still in progress. The archive means "done":
            // otherwise the list would grow forever, and the item's counter would not go down
            // however much one replies. One's own replies in "Sent" are not kept in progress:
            // nobody carries them to the archive.
            Scope::Assigned => {
                conds.push_str(
                    "AND m.thread_id IN (
                         SELECT am.thread_id FROM assignments a
                         JOIN messages am ON am.account_id = a.account_id AND am.message_id = a.anchor
                         WHERE a.user_id = ?)
                     AND coalesce(f.role, '') NOT IN ('trash', 'junk', 'drafts', 'archive', 'sent') ",
                );
                params.push(Box::new(user_id));
            }
            Scope::Label(keyword) => {
                // With spaces at the edges, otherwise `mrL1` would be found inside `mrL10`.
                conds.push_str("AND ' ' || m.keywords || ' ' LIKE '% ' || ? || ' %' ");
                params.push(Box::new(keyword.clone()));
            }
            Scope::Everywhere => {
                conds.push_str("AND coalesce(f.role, '') NOT IN ('trash', 'junk', 'drafts') ")
            }
            Scope::Anywhere => conds.push_str("AND coalesce(f.role, '') != 'drafts' "),
        }

        if let Some(account_id) = self.account_id {
            conds.push_str("AND m.account_id = ? ");
            params.push(Box::new(account_id));
        }
        if !self.only_accounts.is_empty() {
            let marks = vec!["?"; self.only_accounts.len()].join(", ");
            conds.push_str(&format!("AND m.account_id IN ({marks}) "));
            for account_id in &self.only_accounts {
                params.push(Box::new(*account_id));
            }
        }
        if self.unread_only {
            conds.push_str(&format!("AND (m.flags & {}) = 0 ", Flags::SEEN));
        }
        if self.has_attachment {
            conds.push_str("AND m.has_attachments = 1 ");
        }
        if let Some(kind) = self.category {
            conds.push_str(&format!("AND {KIND_OF} = ? "));
            params.push(Box::new(kind.as_str()));
        }

        (joins, conds, params)
    }

    /// A conversation is folded into one row where emails lie
    /// as a folder. In selections by attribute (a flag, a label, a time) each email
    /// stands by itself: the attribute hangs on the email, not on the conversation.
    pub fn folds_threads(&self) -> bool {
        matches!(self.scope, Scope::Inbox | Scope::Role(_) | Scope::Folder(_) | Scope::Assigned)
    }
}

/// Search conditions: words and email fields on top of the ordinary selection.
/// Empty fields simply do not take part.
#[derive(Debug, Clone, Default)]
pub struct SearchQuery {
    /// Words, "quoted phrases" and `OR` between them.
    pub words: String,
    /// Words that must not be in the email.
    pub exclude: Vec<String>,
    pub from: String,
    pub to: String,
    pub cc: String,
    pub subject: String,
    /// A word from an attachment name.
    pub filename: String,
    /// Bounds by receipt time: not earlier and earlier.
    pub since: Option<i64>,
    pub until: Option<i64>,
    /// Bounds by email size, in bytes.
    pub larger: Option<i64>,
    pub smaller: Option<i64>,
    /// Flagged only.
    pub flagged: bool,
    /// Read only (unread is a list refinement).
    pub read_only: bool,
    /// Only from conversations the person ignores.
    pub muted: bool,
    /// Where we search and with which refinements: the same condition as the list's.
    pub list: ListQuery,
}


/// An email in the amount sufficient for an action on it: where it lies on the server
/// and under which UID. There is neither a subject nor a body here: they are not needed for that.
#[derive(Debug, Clone)]
pub struct ActionTarget {
    pub id: i64,
    pub account_id: i64,
    pub folder_id: i64,
    pub uid: u32,
    pub folder_path: String,
}

/// How much of an email's text we put into the search index.
///
/// Without a limit one newsletter with gigantic HTML bloats the index more
/// than a thousand ordinary emails. 64 KB of text is about 30 pages; if
/// the needed word is not in the first thirty pages, searching for it is useless
/// anyway.
const MAX_INDEXED_BODY: usize = 64 * 1024;

/// The list row columns.
///
/// One set for all selections: there are six, and each reads them with one and the same
/// parser. A copy of this list in a separate query would not fail at
/// build time: it would silently return the fields in the wrong order.
pub(crate) fn summary_columns() -> &'static str {
    SUMMARY_COLUMNS
}

/// What to order the list by.
///
/// By date, as in any mail; the rest is needed when people look not for "the latest"
/// but for "the heaviest" or "everything from this person in a row".
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum Sort {
    #[default]
    Date,
    Sender,
    Size,
    Subject,
}

impl Sort {
    pub fn parse(raw: &str) -> Self {
        match raw {
            "from" => Self::Sender,
            "size" => Self::Size,
            "subject" => Self::Subject,
            _ => Self::Date,
        }
    }

    /// The query tail. The date stays the second key everywhere: without it the emails of one
    /// sender come in random order.
    pub fn order_by(self) -> &'static str {
        match self {
            Self::Date => "ORDER BY coalesce(m.woke_at, m.received_at) DESC",
            Self::Sender => {
                "ORDER BY lower_u(coalesce(nullif(m.from_name, ''), m.from_addr)),
                          coalesce(m.woke_at, m.received_at) DESC"
            }
            Self::Size => "ORDER BY m.size DESC, coalesce(m.woke_at, m.received_at) DESC",
            Self::Subject => {
                "ORDER BY lower_u(m.subject), coalesce(m.woke_at, m.received_at) DESC"
            }
        }
    }
}

/// How many columns a list row has: after them come those appended by the selection.
const SUMMARY_WIDTH: usize = 17;

const SUMMARY_COLUMNS: &str = "m.id, m.account_id, m.folder_id, m.uid, m.subject, m.from_name,
            m.from_addr, m.preview, m.received_at,
            coalesce(m.woke_at, m.received_at), m.size, m.flags, m.keywords,
            m.has_attachments, m.thread_id, m.snoozed_until, m.files";

impl Store {
    /// Puts an email into the index. A repeated call with the same UID updates the record:
    /// this is needed because the email's flags change while the email itself stays.
    pub fn upsert_message(&self, msg: &NewMessage) -> Result<i64> {
        let to_json = serde_json::to_string(&msg.to_addrs)?;
        let cc_json = serde_json::to_string(&msg.cc_addrs)?;
        let now = chrono::Utc::now().timestamp();

        self.with_conn(|conn| {
            let existing: Option<i64> = conn
                .query_row(
                    "SELECT id FROM messages WHERE folder_id = ?1 AND uid = ?2",
                    params![msg.folder_id, msg.uid],
                    |row| row.get(0),
                )
                .optional()?;

            let id = match existing {
                // The email is already known. Only flags and labels can change:
                // the body on the server is immutable, there is no point reindexing the text.
                Some(id) => {
                    conn.execute(
                        "UPDATE messages SET flags = ?1, keywords = ?2 WHERE id = ?3",
                        params![msg.flags, msg.keywords.join(" "), id],
                    )?;
                    return Ok(id);
                }

                None => {
                    conn.execute(
                        "INSERT INTO messages (
                            account_id, folder_id, uid, message_id, in_reply_to, refs,
                            subject, from_name, from_addr, reply_to_addr, to_addrs, cc_addrs,
                            sent_at, received_at, size, flags, has_attachments, preview,
                            spf_result, dkim_result, dmarc_result, list_unsubscribe, indexed_at,
                            keywords, has_calendar, event_at, kind, files, react, filed_at
                         ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26,?27,?28,?29,?23)",
                        params![
                            msg.account_id,
                            msg.folder_id,
                            msg.uid,
                            msg.message_id,
                            msg.in_reply_to,
                            msg.refs,
                            msg.subject,
                            msg.from_name,
                            msg.from_addr,
                            msg.reply_to_addr,
                            to_json,
                            cc_json,
                            msg.sent_at,
                            msg.received_at,
                            msg.size,
                            msg.flags,
                            msg.has_attachments as i64,
                            msg.preview,
                            msg.spf_result,
                            msg.dkim_result,
                            msg.dmarc_result,
                            msg.list_unsubscribe,
                            now,
                            msg.keywords.join(" "),
                            msg.has_calendar as i64,
                            msg.event_at,
                            msg.kind.as_str(),
                            msg.files,
                            msg.react,
                        ],
                    )
                    .context("cannot write the email to the index")?;
                    conn.last_insert_rowid()
                }
            };

            // The conversation thread. Computed once at indexing: going through
            // every email's headers when showing the list would be expensive.
            let thread_id = resolve_thread(conn, msg, id)?;
            conn.execute(
                "UPDATE messages SET thread_id = ?1 WHERE id = ?2",
                params![thread_id, id],
            )?;

            // This mailbox's reactions that had nothing to stand on yet:
            // either the reaction itself arrived, or the email it was waiting for.
            if msg.react.is_some() || msg.message_id.is_some() {
                super::reactions::adopt(conn, msg.account_id)?;
            }

            // The search index. The rowid is tied to messages.id one to one,
            // so what is found joins with the email itself at once.
            let mut body = msg.search_body.as_str();
            if body.len() > MAX_INDEXED_BODY {
                // We cut at a character boundary, otherwise we would get invalid UTF-8.
                let mut cut = MAX_INDEXED_BODY;
                while cut > 0 && !body.is_char_boundary(cut) {
                    cut -= 1;
                }
                body = &body[..cut];
            }

            let sender = if msg.from_name.is_empty() {
                msg.from_addr.clone()
            } else {
                format!("{} {}", msg.from_name, msg.from_addr)
            };

            // A record under this id in the index may have been left from a long
            // deleted email: then the insert would fail, and search would find
            // the new email by someone else's words.
            conn.execute("DELETE FROM messages_fts WHERE rowid = ?1", params![id])?;
            conn.execute(
                "INSERT INTO messages_fts (rowid, subject, sender, recipients, body, filenames)
                 VALUES (?1,?2,?3,?4,?5,?6)",
                params![
                    id,
                    msg.subject,
                    sender,
                    msg.to_addrs.join(" "),
                    body,
                    msg.attachment_names.join(" "),
                ],
            )?;

            Ok(id)
        })
    }

    /// Snoozed emails, with the nearest return time on top.
    ///
    /// The order here is the reverse of the usual: what matters is not when the email arrived but
    /// when it will return. This is a list of the future, not the past.
    pub fn snoozed(&self, user_id: i64, limit: i64, offset: i64) -> Result<Vec<MessageSummary>> {
        let sql = format!(
            "SELECT {SUMMARY_COLUMNS}
             FROM messages m
             JOIN account_access acc ON acc.account_id = m.account_id AND acc.user_id = ?1
             WHERE m.snoozed_until IS NOT NULL
             ORDER BY m.snoozed_until
             LIMIT ?2 OFFSET ?3"
        );
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(params![user_id, limit, offset], row_to_summary)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// The common part of any search: where from and under which conditions. From it
    /// both what is found and its number are built, and the ids, for an action "on
    /// everything found".
    fn search_parts(&self, user_id: i64, q: &SearchQuery) -> (String, Vec<Box<dyn rusqlite::ToSql>>) {
        let mut fts = build_fts_query(&q.words);
        // An attachment name is searched with the same index, in its own column.
        let file = build_fts_query(&q.filename);
        if !file.is_empty() {
            let part = format!("filenames : ({file})");
            fts = if fts.is_empty() { part } else { format!("({fts}) AND {part}") };
        }

        let (joins, conds, mut params) = q.list.parts(user_id);
        let mut sql = format!("FROM messages m {joins}");

        // The index is joined only if there is something to search in it: an empty
        // MATCH is a syntax error, not "find everything".
        if !fts.is_empty() {
            sql.push_str("JOIN messages_fts fts ON fts.rowid = m.id ");
        }
        sql.push_str("WHERE 1=1 ");
        sql.push_str(&conds);

        if !fts.is_empty() {
            sql.push_str("AND messages_fts MATCH ? ");
            params.push(Box::new(fts));
        }

        // "Without this word" is a separate pass into the index: FTS has no
        // query consisting of a negation alone.
        for word in &q.exclude {
            // Several words under a minus are a phrase: the phrase is excluded, not
            // each word separately.
            let gone = if word.contains(' ') {
                build_fts_query(&format!("\"{word}\""))
            } else {
                build_fts_query(word)
            };
            if !gone.is_empty() {
                sql.push_str("AND m.id NOT IN (SELECT rowid FROM messages_fts WHERE messages_fts MATCH ?) ");
                // A word is excluded whole, not everything starting with it.
                params.push(Box::new(gone.trim_end_matches('*').to_string()));
            }
        }

        // Addresses and the subject are compared as a substring regardless of case: a person
        // remembers "from Ivanov", not the exact whole address.
        let like = |field: &str, value: &str, sql: &mut String,
                        params: &mut Vec<Box<dyn rusqlite::ToSql>>| {
            if !value.trim().is_empty() {
                sql.push_str(&format!("AND lower_u({field}) LIKE ? "));
                params.push(Box::new(format!("%{}%", value.trim().to_lowercase())));
            }
        };

        like("m.from_name || ' ' || m.from_addr", &q.from, &mut sql, &mut params);
        like("m.to_addrs", &q.to, &mut sql, &mut params);
        like("m.cc_addrs", &q.cc, &mut sql, &mut params);
        like("m.subject", &q.subject, &mut sql, &mut params);

        if let Some(since) = q.since {
            sql.push_str("AND m.received_at >= ? ");
            params.push(Box::new(since));
        }
        if let Some(until) = q.until {
            sql.push_str("AND m.received_at < ? ");
            params.push(Box::new(until));
        }
        if let Some(larger) = q.larger {
            sql.push_str("AND m.size > ? ");
            params.push(Box::new(larger));
        }
        if let Some(smaller) = q.smaller {
            sql.push_str("AND m.size < ? ");
            params.push(Box::new(smaller));
        }
        if q.flagged {
            sql.push_str(&format!("AND (m.flags & {}) != 0 ", Flags::FLAGGED));
        }
        if q.read_only {
            sql.push_str(&format!("AND (m.flags & {}) != 0 ", Flags::SEEN));
        }
        if q.muted {
            sql.push_str("AND m.thread_id IN (SELECT thread_id FROM muted_threads WHERE user_id = ?) ");
            params.push(Box::new(user_id));
        }

        (sql, params)
    }

    /// Advanced search: words plus conditions on email fields.
    ///
    /// Words are searched with the full-text index, the rest with ordinary conditions
    /// on top of what was found. The split is essential: FTS answers well
    /// "where does the word occur", but poorly "from whom" and "over which period",
    /// while together they give an exact answer in the same time.
    pub fn search_advanced(
        &self,
        user_id: i64,
        q: &SearchQuery,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<MessageSummary>> {
        let (tail, mut params) = self.search_parts(user_id, q);
        let mut sql = format!("SELECT {SUMMARY_COLUMNS} {tail}");
        sql.push_str(q.list.sort.order_by());
        sql.push_str(" LIMIT ? OFFSET ?");
        params.push(Box::new(limit));
        params.push(Box::new(offset));

        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&sql)?;
            let refs: Vec<&dyn rusqlite::ToSql> = params.iter().map(|p| p.as_ref()).collect();
            let rows = stmt.query_map(refs.as_slice(), row_to_summary)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// How many were found in total by the same search.
    pub fn search_count(&self, user_id: i64, q: &SearchQuery) -> Result<i64> {
        let (tail, params) = self.search_parts(user_id, q);
        let sql = format!("SELECT count(*) {tail}");
        self.with_conn(|conn| {
            let refs: Vec<&dyn rusqlite::ToSql> = params.iter().map(|p| p.as_ref()).collect();
            Ok(conn.query_row(&sql, refs.as_slice(), |row| row.get(0))?)
        })
    }

    /// The ids of everything found, for an action on everything, not on the page.
    pub fn search_ids(&self, user_id: i64, q: &SearchQuery, limit: i64) -> Result<Vec<i64>> {
        let (tail, mut params) = self.search_parts(user_id, q);
        let sql = format!("SELECT m.id {tail}LIMIT ?");
        params.push(Box::new(limit));
        self.with_conn(|conn| {
            let refs: Vec<&dyn rusqlite::ToSql> = params.iter().map(|p| p.as_ref()).collect();
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(refs.as_slice(), |row| row.get(0))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// The ids of all emails of the list, for an action on the whole list. Emails,
    /// not rows: a folded conversation is named by all its emails.
    pub fn list_ids(&self, user_id: i64, q: &ListQuery, limit: i64) -> Result<Vec<i64>> {
        let (joins, conds, mut params) = q.parts(user_id);
        let sql = format!("SELECT m.id FROM messages m {joins} WHERE 1=1 {conds}LIMIT ?");
        params.push(Box::new(limit));
        self.with_conn(|conn| {
            let refs: Vec<&dyn rusqlite::ToSql> = params.iter().map(|p| p.as_ref()).collect();
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(refs.as_slice(), |row| row.get(0))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// How many emails (not rows) the list has: the number for "select all". The count
    /// goes no further than `limit`: the action will not take more anyway,
    /// and counting a hundred thousand emails for a refusal is pointless.
    pub fn count_letters(&self, user_id: i64, q: &ListQuery, limit: i64) -> Result<i64> {
        let (joins, conds, mut params) = q.parts(user_id);
        let sql = format!("SELECT count(*) FROM (SELECT 1 FROM messages m {joins} WHERE 1=1 {conds}LIMIT ?)");
        params.push(Box::new(limit));
        self.with_conn(|conn| {
            let refs: Vec<&dyn rusqlite::ToSql> = params.iter().map(|p| p.as_ref()).collect();
            Ok(conn.query_row(&sql, refs.as_slice(), |row| row.get(0))?)
        })
    }

    /// An email list, any: the inbox, a folder, a label, flagged, snoozed,
    /// with refinements or without. The condition is in `ListQuery`.
    pub fn list(
        &self,
        user_id: i64,
        q: &ListQuery,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<MessageSummary>> {
        if q.folds_threads() && q.sort == Sort::Date && matches!(q.scope, Scope::Inbox | Scope::Role(_) | Scope::Folder(_)) {
            return self.list_recent(user_id, q, limit, offset);
        }
        self.list_grouped(user_id, q, limit, offset)
    }

    /// A list as a folder, newest on top, a conversation as one row: the most common
    /// view, and on a big mailbox the most expensive.
    ///
    /// Folding the whole folder (`list_grouped`) on 120,000 emails took 0.12 s
    /// for fifty rows. Here emails go by the index from newest to
    /// oldest (a walk per folder of the place, the walks merged by time),
    /// and collection stops as soon as the needed number of
    /// conversations is gathered. A conversation's first row in this order is its
    /// last email: the same one the folding picks. Then come how much
    /// unread these conversations have, and the rows themselves.
    fn list_recent(&self, user_id: i64, q: &ListQuery, limit: i64, offset: i64) -> Result<Vec<MessageSummary>> {
        let (joins, conds, params) = q.parts(user_id);
        let want = usize::try_from(offset.max(0) + limit.max(0)).unwrap_or(usize::MAX);

        // The place's folders: those the person sees.
        let mut folder_sql = String::from(
            "SELECT f.id FROM folders f JOIN account_access acc ON acc.account_id = f.account_id AND acc.user_id = ? WHERE ",
        );
        let mut folder_params: Vec<Box<dyn rusqlite::ToSql>> = vec![Box::new(user_id)];
        match &q.scope {
            Scope::Inbox => folder_sql.push_str("f.role = 'inbox' "),
            Scope::Role(role) => {
                folder_sql.push_str("f.role = ? ");
                folder_params.push(Box::new(role.as_str()));
            }
            Scope::Folder(id) => {
                folder_sql.push_str("f.id = ? ");
                folder_params.push(Box::new(*id));
            }
            _ => return self.list_grouped(user_id, q, limit, offset),
        }
        if let Some(account_id) = q.account_id {
            folder_sql.push_str("AND f.account_id = ? ");
            folder_params.push(Box::new(account_id));
        }
        if !q.only_accounts.is_empty() {
            folder_sql.push_str(&format!("AND f.account_id IN ({}) ", vec!["?"; q.only_accounts.len()].join(", ")));
            for account_id in &q.only_accounts {
                folder_params.push(Box::new(*account_id));
            }
        }

        // The email first, access and folder after it (CROSS JOIN holds
        // this order): otherwise SQLite started with mailbox access, and the index
        // order was lost: a sort of the whole folder again.
        let joins = joins
            .replacen("JOIN account_access", "CROSS JOIN account_access", 1)
            .replacen("JOIN folders f", "CROSS JOIN folders f", 1);

        // A walk over a folder: from newest to oldest, the conversation key and the email id.
        let walk = format!(
            "SELECT coalesce(m.thread_id, m.id), coalesce(m.woke_at, m.received_at), m.id
             FROM messages m INDEXED BY idx_messages_recent {joins} WHERE 1=1 {conds}AND m.folder_id = ?
             ORDER BY coalesce(m.woke_at, m.received_at) DESC, m.id DESC"
        );

        self.with_conn(|conn| {
            let folders: Vec<i64> = {
                let refs: Vec<&dyn rusqlite::ToSql> = folder_params.iter().map(|p| p.as_ref()).collect();
                let mut stmt = conn.prepare(&folder_sql)?;
                let rows = stmt.query_map(refs.as_slice(), |row| row.get(0))?;
                rows.collect::<rusqlite::Result<_>>()?
            };

            // Conversations in display order: the key and its last email.
            let mut picked: Vec<(i64, i64)> = Vec::new();
            {
                let mut statements = Vec::with_capacity(folders.len());
                for _ in &folders {
                    statements.push(conn.prepare(&walk)?);
                }
                let mut cursors = Vec::with_capacity(folders.len());
                for (stmt, folder) in statements.iter_mut().zip(&folders) {
                    let mut values: Vec<&dyn rusqlite::ToSql> = params.iter().map(|p| p.as_ref()).collect();
                    values.push(folder);
                    cursors.push(stmt.query(values.as_slice())?);
                }
                let step = |rows: &mut rusqlite::Rows<'_>| -> rusqlite::Result<Option<(i64, i64, i64)>> {
                    Ok(match rows.next()? {
                        Some(row) => Some((row.get(1)?, row.get(2)?, row.get(0)?)),
                        None => None,
                    })
                };
                let mut heads = Vec::with_capacity(cursors.len());
                for rows in cursors.iter_mut() {
                    heads.push(step(rows)?);
                }
                let mut seen = std::collections::HashSet::new();
                while picked.len() < want {
                    // The freshest of all walks' heads: (time, id), the same
                    // order as the folding's.
                    let Some((at_head, _)) = heads
                        .iter()
                        .enumerate()
                        .filter_map(|(at, head)| head.map(|(when, id, _)| (at, (when, id))))
                        .max_by_key(|(_, order)| *order)
                    else {
                        break;
                    };
                    let (_, id, key) = heads[at_head].expect("the head was just found");
                    if seen.insert(key) {
                        picked.push((key, id));
                    }
                    heads[at_head] = step(&mut cursors[at_head])?;
                }
            }

            let page: Vec<(i64, i64)> = picked.into_iter().skip(usize::try_from(offset.max(0)).unwrap_or(0)).collect();
            if page.is_empty() {
                return Ok(Vec::new());
            }
            let keys: Vec<i64> = page.iter().map(|(key, _)| *key).collect();
            let marks = vec!["?"; keys.len()].join(", ");

            // The unread in a conversation, over all its emails in this place:
            // the row stays unread even if the last email is open.
            // In two parts (conversations by conversation id, single
            // emails by their own) and from emails to access: with one OR condition
            // SQLite went through the whole folder.
            let unread: std::collections::HashMap<i64, i64> = {
                let seen = Flags::SEEN;
                let sql = format!(
                    "SELECT key, sum(unread) FROM (
                         SELECT m.thread_id AS key, (m.flags & {seen}) = 0 AS unread
                         FROM messages m INDEXED BY idx_messages_thread {joins}
                         WHERE 1=1 {conds}AND m.thread_id IN ({marks})
                         UNION ALL
                         SELECT m.id, (m.flags & {seen}) = 0
                         FROM messages m {joins}
                         WHERE 1=1 {conds}AND m.thread_id IS NULL AND m.id IN ({marks}))
                     GROUP BY key"
                );
                let mut values: Vec<&dyn rusqlite::ToSql> = Vec::new();
                for _ in 0..2 {
                    values.extend(params.iter().map(|p| p.as_ref() as &dyn rusqlite::ToSql));
                    values.extend(keys.iter().map(|key| key as &dyn rusqlite::ToSql));
                }
                let mut stmt = conn.prepare(&sql)?;
                let rows = stmt.query_map(values.as_slice(), |row| Ok((row.get(0)?, row.get(1)?)))?;
                rows.collect::<rusqlite::Result<_>>()?
            };

            let mut found: std::collections::HashMap<i64, MessageSummary> = {
                let ids: Vec<i64> = page.iter().map(|(_, id)| *id).collect();
                let sql = format!("SELECT {SUMMARY_COLUMNS} FROM messages m WHERE m.id IN ({marks})");
                let values: Vec<&dyn rusqlite::ToSql> = ids.iter().map(|id| id as &dyn rusqlite::ToSql).collect();
                let mut stmt = conn.prepare(&sql)?;
                let rows = stmt.query_map(values.as_slice(), row_to_summary)?;
                rows.map(|row| row.map(|summary| (summary.id, summary))).collect::<rusqlite::Result<_>>()?
            };

            Ok(page
                .iter()
                .filter_map(|(key, id)| {
                    let mut summary = found.remove(id)?;
                    if unread.get(key).copied().unwrap_or(0) > 0 {
                        summary.flags = Flags(summary.flags.0 & !Flags::SEEN);
                    }
                    Some(summary)
                })
                .collect())
        })
    }

    /// Any list folded in one query: sorts not by time,
    /// selections by attribute, "Assigned to me", snoozed.
    fn list_grouped(
        &self,
        user_id: i64,
        q: &ListQuery,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<MessageSummary>> {
        let (joins, conds, mut params) = q.parts(user_id);

        // A conversation folds into one row: we show the last
        // email of the thread. `max(...)` next to ordinary columns in SQLite takes
        // the row where the maximum is reached: this is its documented
        // behaviour, not a coincidence of the selection.
        //
        // Second goes the number of unread in the conversation. As a sum, not
        // `min(...)`: with a second min/max SQLite no longer promises from which
        // row it takes the other columns.
        //
        // The maximum is over the time and the email id at once: two emails of one
        // conversation that arrived in the same second are equal by time, and
        // the conversation row was whichever came first,
        // not the last. The email id grows with arrival: it decides.
        let fold = q.folds_threads();
        let extra = format!(
            ", max(coalesce(m.woke_at, m.received_at) * 1000000000 + m.id % 1000000000), sum((m.flags & {}) = 0)",
            Flags::SEEN
        );
        let (extra, group) = if fold {
            (extra.as_str(), "GROUP BY coalesce(m.thread_id, m.id) ")
        } else {
            ("", "")
        };

        // Snoozed is a list of the future, not the past: what matters is not when
        // the email arrived but when it will return.
        let order = if q.scope == Scope::Snoozed {
            "ORDER BY m.snoozed_until"
        } else {
            q.sort.order_by()
        };

        let sql = format!(
            "SELECT {SUMMARY_COLUMNS}{extra} FROM messages m {joins} WHERE 1=1 {conds}\
             {group}{order} LIMIT ? OFFSET ?"
        );
        params.push(Box::new(limit));
        params.push(Box::new(offset));

        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&sql)?;
            let refs: Vec<&dyn rusqlite::ToSql> = params.iter().map(|p| p.as_ref()).collect();
            let rows = stmt.query_map(refs.as_slice(), |row| {
                let mut summary = row_to_summary(row)?;
                // The conversation has something unread: the row stays
                // unread even if the last email was already opened:
                // otherwise a new email in the middle of the thread is not visible in the list.
                if fold && row.get::<_, i64>(SUMMARY_WIDTH + 1)? > 0 {
                    summary.flags = Flags(summary.flags.0 & !Flags::SEEN);
                }
                Ok(summary)
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// The emails of the same conversations as the named ones, lying in the same folders.
    ///
    /// A list row is the whole conversation, and an action on it applies to
    /// all its emails in this place: filed the row to the archive, and all
    /// inbox emails of this thread go to the archive, not only the last one. Replies from
    /// "Sent" stay where they lay: their folder is different.
    pub fn with_thread_mates(&self, user_id: i64, ids: &[i64]) -> Result<Vec<i64>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut all: Vec<i64> = ids.to_vec();

        self.with_conn(|conn| {
            for part in ids.chunks(500) {
                let places = part.iter().map(|_| "?").collect::<Vec<_>>().join(",");
                let sql = format!(
                    "SELECT mate.id FROM messages m
                     JOIN account_access acc ON acc.account_id = m.account_id AND acc.user_id = ?
                     JOIN messages mate ON mate.thread_id = m.thread_id AND mate.folder_id = m.folder_id
                     WHERE m.id IN ({places}) AND m.thread_id IS NOT NULL AND mate.reaction = 0"
                );
                let mut params: Vec<Box<dyn rusqlite::ToSql>> = vec![Box::new(user_id)];
                for id in part {
                    params.push(Box::new(*id));
                }
                let refs: Vec<&dyn rusqlite::ToSql> = params.iter().map(|p| p.as_ref()).collect();
                let mut stmt = conn.prepare(&sql)?;
                let rows = stmt.query_map(refs.as_slice(), |row| row.get::<_, i64>(0))?;
                for row in rows {
                    all.push(row?);
                }
            }
            Ok(())
        })?;

        // Without repeats and in the previous order: the named emails go first.
        let mut seen = std::collections::HashSet::new();
        all.retain(|id| seen.insert(*id));
        Ok(all)
    }

    /// Emails with attachments whose file list is not recorded yet: the id
    /// and where the body lies.
    pub fn messages_without_files(&self, limit: i64) -> Result<Vec<(i64, String)>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, body_path FROM messages
                 WHERE has_attachments = 1 AND body_path IS NOT NULL AND files IS NULL
                 ORDER BY id DESC LIMIT ?1",
            )?;
            let rows = stmt.query_map(params![limit], |row| Ok((row.get(0)?, row.get(1)?)))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// Records an email's file list, as a JSON string, the way the list row
    /// reads it.
    pub fn set_files(&self, id: i64, files: &str) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute("UPDATE messages SET files = ?1 WHERE id = ?2", params![files, id])?;
            Ok(())
        })
    }

    /// How many rows the same list has: for pages and for the number in the header.
    /// Counted with the same condition as the list itself.
    pub fn count(&self, user_id: i64, q: &ListQuery) -> Result<i64> {
        let (joins, conds, params) = q.parts(user_id);
        let what = if q.folds_threads() {
            "count(DISTINCT coalesce(m.thread_id, m.id))"
        } else {
            "count(*)"
        };
        let sql = format!("SELECT {what} FROM messages m {joins} WHERE 1=1 {conds}");

        // On a big mailbox this goes through the whole folder: the number is remembered until
        // the first change in the mail.
        self.with_conn(|conn| {
            let refs: Vec<&dyn rusqlite::ToSql> = params.iter().map(|p| p.as_ref()).collect();
            self.remembered_count(conn, &sql, refs.as_slice())
        })
    }

    /// How many unread emails the same list has.
    pub fn count_unread(&self, user_id: i64, q: &ListQuery) -> Result<i64> {
        let mut unread = q.clone();
        unread.unread_only = true;
        let (joins, conds, params) = unread.parts(user_id);
        let sql = format!("SELECT count(*) FROM messages m {joins} WHERE 1=1 {conds}");

        self.with_conn(|conn| {
            let refs: Vec<&dyn rusqlite::ToSql> = params.iter().map(|p| p.as_ref()).collect();
            Ok(conn.query_row(&sql, refs.as_slice(), |row| row.get(0))?)
        })
    }

    /// How many unread each email kind has in the same list: the numbers
    /// on the inbox tabs. The tab itself and "unread only" do not count
    /// here: we count over the whole place.
    pub fn unread_by_kind(&self, user_id: i64, q: &ListQuery) -> Result<Vec<(String, i64)>> {
        let mut whole = q.clone();
        whole.category = None;
        whole.unread_only = true;
        let (joins, conds, mut params) = whole.parts(user_id);
        // The join with the kind stands right after the common ones: its value goes there too.
        params.insert(1, Box::new(user_id));
        let sql = format!(
            "SELECT {KIND_OF}, count(*) FROM messages m {joins} {KIND_JOIN} WHERE 1=1 {conds} GROUP BY 1"
        );

        self.with_conn(|conn| {
            let refs: Vec<&dyn rusqlite::ToSql> = params.iter().map(|p| p.as_ref()).collect();
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(refs.as_slice(), |row| Ok((row.get(0)?, row.get(1)?)))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// Where the person told to put this sender's emails. `None` means they
    /// said nothing, the guess from the email applies.
    pub fn sender_kind(&self, user_id: i64, address: &str) -> Result<Option<crate::kind::Kind>> {
        self.with_conn(|conn| {
            let kind: Option<String> = conn
                .query_row(
                    "SELECT kind FROM sender_kinds WHERE user_id = ?1 AND address = ?2",
                    params![user_id, address.trim().to_lowercase()],
                    |row| row.get(0),
                )
                .optional()?;
            Ok(kind.as_deref().and_then(crate::kind::Kind::parse))
        })
    }

    /// Records the person's word about a sender; `None` forgets it and
    /// returns to the guess. Returns what was recorded before,
    /// so that the move can be undone.
    pub fn set_sender_kind(
        &self,
        user_id: i64,
        address: &str,
        kind: Option<crate::kind::Kind>,
    ) -> Result<Option<crate::kind::Kind>> {
        let address = address.trim().to_lowercase();
        anyhow::ensure!(address.contains('@'), crate::i18n::told("told_address"));
        let was = self.sender_kind(user_id, &address)?;

        self.with_conn(|conn| {
            match kind {
                Some(kind) => conn.execute(
                    "INSERT INTO sender_kinds (user_id, address, kind, created_at) VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT (user_id, address) DO UPDATE SET kind = excluded.kind",
                    params![user_id, address, kind.as_str(), chrono::Utc::now().timestamp()],
                )?,
                None => conn.execute(
                    "DELETE FROM sender_kinds WHERE user_id = ?1 AND address = ?2",
                    params![user_id, address],
                )?,
            };
            Ok(())
        })?;
        Ok(was)
    }

    /// How many emails each of the shown ones has in its thread.
    ///
    /// A separate query, not a subquery in each selection: there are four selections
    /// (inbox, folder, flagged, search), and the thread condition in each of them
    /// would be a fourth copy of one rule.
    pub fn thread_sizes(&self, messages: &[MessageSummary]) -> Result<Vec<(i64, i64)>> {
        let threads: Vec<i64> = {
            let mut list: Vec<i64> = messages.iter().filter_map(|m| m.thread_id).collect();
            list.sort_unstable();
            list.dedup();
            list
        };

        if threads.is_empty() {
            return Ok(Vec::new());
        }

        let places = threads.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT m.thread_id, count(*) FROM messages m
             JOIN folders f ON f.id = m.folder_id
             WHERE m.thread_id IN ({places})
               AND m.reaction = 0 AND coalesce(f.role, '') != 'drafts'
             GROUP BY m.thread_id"
        );

        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&sql)?;
            let params = rusqlite::params_from_iter(threads.iter());
            let rows = stmt.query_map(params, |row| Ok((row.get(0)?, row.get(1)?)))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// The thread's emails in order: the conversation feed. `exclude` is an email
    /// not needed in the answer (zero means all are needed). There is nothing service-related in the feed:
    /// reaction emails stand as icons, and draft copies on the server
    /// are not emails but what is still being written.
    pub fn thread_messages(
        &self,
        user_id: i64,
        thread_id: i64,
        exclude: i64,
    ) -> Result<Vec<MessageSummary>> {
        let sql = format!(
            "SELECT {SUMMARY_COLUMNS}
             FROM messages m
             JOIN folders f ON f.id = m.folder_id
             JOIN account_access acc ON acc.account_id = m.account_id AND acc.user_id = ?1
             WHERE m.thread_id = ?2 AND m.id != ?3
               AND m.reaction = 0 AND coalesce(f.role, '') != 'drafts'
             ORDER BY m.received_at, m.id"
        );
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(params![user_id, thread_id, exclude], row_to_summary)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// The full email data for the reading screen.
    pub fn get_message(&self, user_id: i64, id: i64) -> Result<Option<MessageFull>> {
        self.with_conn(|conn| {
            let row = conn
                .query_row(
                    "SELECT m.id, m.account_id, m.folder_id, m.uid, m.subject,
                            m.from_name, m.from_addr, m.reply_to_addr, m.to_addrs, m.cc_addrs,
                            m.received_at, m.size, m.flags, m.has_attachments,
                            m.spf_result, m.dkim_result, m.dmarc_result, m.list_unsubscribe,
                            m.body_path, f.path, m.message_id, m.refs, m.thread_id,
                            m.keywords, m.snoozed_until, m.kind
                     FROM messages m
                     JOIN folders  f ON f.id = m.folder_id
                     JOIN account_access acc ON acc.account_id = m.account_id AND acc.user_id = ?1
                     WHERE m.id = ?2",
                    params![user_id, id],
                    |row| {
                        Ok(MessageFull {
                            id: row.get(0)?,
                            account_id: row.get(1)?,
                            folder_id: row.get(2)?,
                            uid: row.get::<_, i64>(3)? as u32,
                            subject: row.get(4)?,
                            from_name: row.get(5)?,
                            from_addr: row.get(6)?,
                            reply_to_addr: row.get(7)?,
                            to_addrs: parse_json_list(row.get::<_, String>(8)?),
                            cc_addrs: parse_json_list(row.get::<_, String>(9)?),
                            received_at: row.get(10)?,
                            size: row.get(11)?,
                            flags: Flags(row.get::<_, i64>(12)? as u32),
                            has_attachments: row.get::<_, i64>(13)? != 0,
                            spf_result: row.get(14)?,
                            dkim_result: row.get(15)?,
                            dmarc_result: row.get(16)?,
                            list_unsubscribe: row.get(17)?,
                            body_path: row.get(18)?,
                            folder_path: row.get(19)?,
                            message_id: row.get(20)?,
                            refs: row.get(21)?,
                            thread_id: row.get(22)?,
                            keywords: row.get(23)?,
                            snoozed_until: row.get(24)?,
                            kind: row.get(25)?,
                        })
                    },
                )
                .optional()?;
            Ok(row)
        })
    }

    /// Emails by a list of ids, for actions on the selection.
    ///
    /// The selection is limited to the user's mailboxes: someone else's id in the form
    /// is simply not found, and there is no need to check ownership separately.
    pub fn messages_for_action(&self, user_id: i64, ids: &[i64]) -> Result<Vec<ActionTarget>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }

        self.with_conn(|conn| {
            let mut found = Vec::with_capacity(ids.len());

            // In portions: "mark all read" names thousands of emails at once, while the number
            // of values in one query is not infinite in SQLite.
            for part in ids.chunks(500) {
                let places = part.iter().map(|_| "?").collect::<Vec<_>>().join(",");
                let sql = format!(
                    "SELECT m.id, m.account_id, m.folder_id, m.uid, f.path
                     FROM messages m
                     JOIN folders  f ON f.id = m.folder_id
                     JOIN account_access acc ON acc.account_id = m.account_id AND acc.user_id = ?1
                     WHERE m.id IN ({places})"
                );

                let mut stmt = conn.prepare(&sql)?;
                let mut params: Vec<Box<dyn rusqlite::ToSql>> = vec![Box::new(user_id)];
                for id in part {
                    params.push(Box::new(*id));
                }
                let refs: Vec<&dyn rusqlite::ToSql> = params.iter().map(|p| p.as_ref()).collect();

                let rows = stmt.query_map(refs.as_slice(), |row| {
                    Ok(ActionTarget {
                        id: row.get(0)?,
                        account_id: row.get(1)?,
                        folder_id: row.get(2)?,
                        uid: row.get::<_, i64>(3)? as u32,
                        folder_path: row.get(4)?,
                    })
                })?;
                for row in rows {
                    found.push(row?);
                }
            }
            Ok(found)
        })
    }

    /// The ids of a selection's unread emails, for "mark all read".
    ///
    /// The condition is the same as the list's and the number in its header: exactly
    /// what was counted there gets marked, and nothing beyond.
    pub fn unread_ids(&self, user_id: i64, q: &ListQuery) -> Result<Vec<i64>> {
        let mut unread = q.clone();
        unread.unread_only = true;
        let (joins, conds, params) = unread.parts(user_id);
        let sql = format!("SELECT m.id FROM messages m {joins} WHERE 1=1 {conds}");

        self.with_conn(|conn| {
            let refs: Vec<&dyn rusqlite::ToSql> = params.iter().map(|p| p.as_ref()).collect();
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(refs.as_slice(), |row| row.get(0))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// Where on disk the email body lies. The spam filter needs it: it learns from
    /// the whole raw email, with headers.
    pub fn body_path(&self, id: i64) -> Result<Option<String>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT body_path FROM messages WHERE id = ?1",
                    params![id],
                    |row| row.get(0),
                )
                .optional()?)
        })
    }

    /// Whom the email is addressed to: rules need it to look into the "To" field.
    pub fn get_message_recipients(&self, id: i64) -> Result<Vec<String>> {
        self.with_conn(|conn| {
            let raw: Option<String> = conn
                .query_row(
                    "SELECT to_addrs || ' ' || cc_addrs FROM messages WHERE id = ?1",
                    params![id],
                    |row| row.get(0),
                )
                .optional()?;

            Ok(raw
                .unwrap_or_default()
                .split(|c: char| !c.is_alphanumeric() && !"@.-_+".contains(c))
                .filter(|s| s.contains('@'))
                .map(str::to_string)
                .collect())
        })
    }

    /// A folder's path on the server by its index id.
    pub fn folder_path(&self, folder_id: i64) -> Result<Option<String>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT path FROM folders WHERE id = ?1",
                    params![folder_id],
                    |row| row.get(0),
                )
                .optional()?)
        })
    }

    /// Sets or removes a flag for a list of emails in the index.
    pub fn set_flag(&self, ids: &[i64], bit: u32, on: bool) -> Result<()> {
        self.each_id(ids, |conn, id| {
            let sql = if on {
                "UPDATE messages SET flags = flags | ?1 WHERE id = ?2"
            } else {
                "UPDATE messages SET flags = flags & ~?1 WHERE id = ?2"
            };
            conn.execute(sql, params![bit, id])?;
            Ok(())
        })
    }

    /// Removes from a folder the emails no longer on the server.
    ///
    /// Sync can only add new things: it goes up from the last
    /// known UID and knows nothing about the fate of earlier emails. An email
    /// deleted from a phone or from another mail program stayed in
    /// the list forever: looking ordinary, but not opening, because on
    /// the server it was long gone.
    ///
    /// Returns how many records were removed.
    pub fn forget_missing(&self, folder_id: i64, live: &[u32]) -> Result<usize> {
        // An empty server answer is no reason to clean the whole folder: a query failure
        // looks the same, and the price of a mistake would be a vanished list.
        if live.is_empty() {
            return Ok(0);
        }

        // The comparison is here, not in the query. A parameter per email in `NOT IN`
        // hit SQLite's variable limit (32,766): a bigger folder
        // did not sync at all, and every pass wrote to the log
        // a query with a hundred thousand question marks.
        let live: std::collections::HashSet<u32> = live.iter().copied().collect();

        self.with_conn(|conn| {
            let stale: Vec<i64> = {
                let mut stmt = conn.prepare("SELECT id, uid FROM messages WHERE folder_id = ?1")?;
                let rows = stmt.query_map(params![folder_id], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)? as u32)))?;
                let mut stale = Vec::new();
                for row in rows {
                    let (id, uid) = row?;
                    if !live.contains(&uid) {
                        stale.push(id);
                    }
                }
                stale
            };

            for id in &stale {
                conn.execute("DELETE FROM messages_fts WHERE rowid = ?1", params![id])?;
                conn.execute("DELETE FROM messages WHERE id = ?1", params![id])?;
            }

            Ok(stale.len())
        })
    }

    /// The ids of a folder's emails that we already have.
    pub fn uids_in_folder(&self, folder_id: i64) -> Result<std::collections::HashSet<u32>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare("SELECT uid FROM messages WHERE folder_id = ?1")?;
            let rows = stmt.query_map(params![folder_id], |row| Ok(row.get::<_, i64>(0)? as u32))?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
    }

    /// Removes all of a folder's emails from the index: the server said it is empty.
    pub fn forget_folder_messages(&self, folder_id: i64) -> Result<usize> {
        self.with_conn(|conn| {
            conn.execute(
                "DELETE FROM messages_fts WHERE rowid IN
                   (SELECT id FROM messages WHERE folder_id = ?1)",
                params![folder_id],
            )?;
            Ok(conn.execute("DELETE FROM messages WHERE folder_id = ?1", params![folder_id])?)
        })
    }

    /// Brings email flags and labels to what the server gave.
    ///
    /// That way an email read on a phone or flagged in another mail
    /// program becomes the same here. Returns for how many
    /// emails something actually changed.
    pub fn apply_flags(&self, folder_id: i64, rows: &[crate::imap::sync::FlagRow]) -> Result<usize> {
        if rows.is_empty() {
            return Ok(0);
        }

        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "UPDATE messages SET flags = ?1, keywords = ?2
                 WHERE folder_id = ?3 AND uid = ?4 AND (flags <> ?1 OR keywords <> ?2)",
            )?;

            let mut changed = 0;
            for row in rows {
                changed += stmt.execute(params![
                    row.flags.0,
                    row.keywords.join(" "),
                    folder_id,
                    row.uid,
                ])?;
            }
            Ok(changed)
        })
    }

    /// Moves an email record to another folder under a new id.
    ///
    /// Called after a move on the server, when it reported the new UID.
    /// The record stays the same: with the same id with us, with the note, the snooze
    /// time and the rules mark, and the email is visible in the new place at once, without
    /// waiting for sync. The body file moves along.
    ///
    /// Returns `false` if another record already lies in the new place
    /// (sync got there first): then the previous one is removed as extra.
    pub fn relocate(&self, id: i64, to_folder: i64, new_uid: u32) -> Result<bool> {
        self.with_conn(|conn| {
            let taken: Option<i64> = conn
                .query_row(
                    "SELECT id FROM messages WHERE folder_id = ?1 AND uid = ?2",
                    params![to_folder, new_uid],
                    |row| row.get(0),
                )
                .optional()?;

            if taken.is_some_and(|other| other != id) {
                conn.execute("DELETE FROM messages_fts WHERE rowid = ?1", params![id])?;
                conn.execute("DELETE FROM messages WHERE id = ?1", params![id])?;
                return Ok(false);
            }

            let found: Option<(i64, Option<String>)> = conn
                .query_row(
                    "SELECT folder_id, body_path FROM messages WHERE id = ?1",
                    params![id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let Some((old_folder, old_path)) = found else {
                return Ok(false);
            };

            // The body did not move: no problem: the path is cleared, and on opening
            // the email will be downloaded again.
            let new_path = old_path.and_then(|old| move_body(&old, old_folder, to_folder, new_uid));

            conn.execute(
                "UPDATE messages SET folder_id = ?1, uid = ?2, body_path = ?3, filed_at = ?5 WHERE id = ?4",
                params![to_folder, new_uid, new_path, id, chrono::Utc::now().timestamp()],
            )?;
            Ok(true)
        })
    }

    /// Emails by id regardless of whose they are, for background work
    /// that acts on behalf of the client itself.
    pub fn targets_by_ids(&self, ids: &[i64]) -> Result<Vec<ActionTarget>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }

        let places = ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT m.id, m.account_id, m.folder_id, m.uid, f.path
             FROM messages m
             JOIN folders f ON f.id = m.folder_id
             WHERE m.id IN ({places})"
        );

        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(ids.iter()), |row| {
                Ok(ActionTarget {
                    id: row.get(0)?,
                    account_id: row.get(1)?,
                    folder_id: row.get(2)?,
                    uid: row.get::<_, i64>(3)? as u32,
                    folder_path: row.get(4)?,
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// A mailbox email by its Message-ID header, to mark "answered"
    /// on the one a reply was sent to.
    pub fn target_by_message_id(&self, account_id: i64, message_id: &str) -> Result<Option<ActionTarget>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT m.id, m.account_id, m.folder_id, m.uid, f.path
                     FROM messages m
                     JOIN folders f ON f.id = m.folder_id
                     WHERE m.account_id = ?1 AND m.message_id = ?2
                     ORDER BY (f.role = 'inbox') DESC, m.id DESC
                     LIMIT 1",
                    params![account_id, message_id],
                    |row| {
                        Ok(ActionTarget {
                            id: row.get(0)?,
                            account_id: row.get(1)?,
                            folder_id: row.get(2)?,
                            uid: row.get::<_, i64>(3)? as u32,
                            folder_path: row.get(4)?,
                        })
                    },
                )
                .optional()?)
        })
    }

    /// Removes emails from the index after a move to another folder on the server,
    /// when it did not report new ids. They will appear there again with the next
    /// sync, with a new UID.
    pub fn forget_messages(&self, ids: &[i64]) -> Result<()> {
        self.each_id(ids, |conn, id| {
            // FTS is a virtual table, the foreign key cascade does not reach
            // it, so we clean by hand.
            conn.execute("DELETE FROM messages_fts WHERE rowid = ?1", params![id])?;
            conn.execute("DELETE FROM messages WHERE id = ?1", params![id])?;
            Ok(())
        })
    }

    fn each_id(
        &self,
        ids: &[i64],
        action: impl Fn(&rusqlite::Connection, i64) -> Result<()>,
    ) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        // One write to disk, not one per email: a thousand emails
        // marked at once would otherwise keep the database busy for seconds.
        self.with_conn(|conn| {
            let tx = conn.unchecked_transaction()?;
            for id in ids {
                action(&tx, *id)?;
            }
            tx.commit()?;
            Ok(())
        })
    }

    /// Remembers where on disk a downloaded email lies.
    pub fn set_body_path(&self, id: i64, path: &str) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE messages SET body_path = ?1, body_fetched_at = ?2 WHERE id = ?3",
                params![path, chrono::Utc::now().timestamp(), id],
            )?;
            Ok(())
        })
    }

    /// Sets the "read" flag in the index.
    /// On the server the flag is set separately, during sync: here is only our cache.
    pub fn mark_seen(&self, id: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE messages SET flags = flags | ?1 WHERE id = ?2",
                params![Flags::SEEN, id],
            )?;
            Ok(())
        })
    }

    /// Unread in the inbox, by mailbox.
    ///
    /// Counted by a query, not taken from the folder counter: the counter is updated by
    /// sync, and between its passes it differs from what the person
    /// sees in the list. A number contradicting the screen is worse than none.
    ///
    /// `people_only` counts only emails from people ("Primary"): when
    /// the inbox is split into tabs, the number at "Inbox" tells about what
    /// waits for a reply, not about newsletters that arrived overnight.
    pub fn unread_by_account(&self, user_id: i64, people_only: bool) -> Result<Vec<(i64, i64)>> {
        let sql = format!(
            "SELECT m.account_id, count(*)
             FROM messages m
             JOIN folders  f ON f.id = m.folder_id AND f.role = 'inbox'
             JOIN account_access acc ON acc.account_id = m.account_id AND acc.user_id = ?1
             LEFT JOIN sender_kinds sk ON sk.user_id = ?1 AND sk.address = m.from_addr
             WHERE (m.flags & {}) = 0 AND m.reaction = 0 {}
             GROUP BY m.account_id",
            // As a number, not a parameter: otherwise the condition would not match the condition
            // of the unread index (schema 67), and the count would go through the whole mailbox.
            Flags::SEEN,
            if people_only { "AND coalesce(sk.kind, m.kind) = 'people'" } else { "" }
        );
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(params![user_id], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// Snoozes emails until the given time.
    ///
    /// The return mark (`woke_at`) is reset: the email has not
    /// returned yet, and it needs no place in the list for now.
    pub fn snooze(&self, ids: &[i64], until: i64) -> Result<()> {
        self.each_id(ids, |conn, id| {
            conn.execute(
                "UPDATE messages SET snoozed_until = ?1, woke_at = NULL WHERE id = ?2",
                params![until, id],
            )?;
            Ok(())
        })
    }

    /// Returns a snoozed email to the inbox immediately.
    pub fn unsnooze(&self, ids: &[i64]) -> Result<()> {
        let now = chrono::Utc::now().timestamp();
        self.each_id(ids, |conn, id| {
            conn.execute(
                "UPDATE messages SET snoozed_until = NULL, woke_at = ?1 WHERE id = ?2",
                params![now, id],
            )?;
            Ok(())
        })
    }

    /// Wakes emails whose time has come.
    ///
    /// Returns their ids: waking an email is not enough, it must also be made
    /// unread, otherwise it returns silently, and the person who snoozed it
    /// exactly for a reminder notices nothing.
    pub fn wake_snoozed(&self) -> Result<Vec<i64>> {
        let now = chrono::Utc::now().timestamp();
        self.with_conn(|conn| {
            let ids: Vec<i64> = {
                let mut stmt = conn.prepare(
                    "SELECT id FROM messages WHERE snoozed_until IS NOT NULL AND snoozed_until <= ?1",
                )?;
                let rows = stmt.query_map(params![now], |row| row.get(0))?;
                rows.collect::<rusqlite::Result<Vec<_>>>()?
            };

            for id in &ids {
                conn.execute(
                    "UPDATE messages
                     SET snoozed_until = NULL, woke_at = ?1, flags = flags & ~?2
                     WHERE id = ?3",
                    params![now, Flags::SEEN, id],
                )?;
            }
            Ok(ids)
        })
    }

    /// Sets or removes a label in the index.
    ///
    /// On the server the same is done with an IMAP flag; here is our cache, so that
    /// the list answers at once without waiting for the next sync.
    pub fn set_keyword(&self, ids: &[i64], keyword: &str, on: bool) -> Result<()> {
        let keyword = keyword.trim().to_string();
        if keyword.is_empty() {
            return Ok(());
        }

        self.each_id(ids, |conn, id| {
            let current: String = conn.query_row(
                "SELECT keywords FROM messages WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )?;

            let mut words: Vec<&str> = current.split_whitespace().collect();
            words.retain(|w| *w != keyword);
            if on {
                words.push(&keyword);
            }

            conn.execute(
                "UPDATE messages SET keywords = ?1 WHERE id = ?2",
                params![words.join(" "), id],
            )?;
            Ok(())
        })
    }

    /// Emails the rules have not processed yet.
    ///
    /// Only the inbox: sorting sent emails or those already
    /// in the archive by rules is pointless: they got there for a reason.
    pub fn pending_rules(&self, account_id: i64, limit: i64) -> Result<Vec<MessageSummary>> {
        // From the folder to emails (CROSS JOIN holds this order): otherwise
        // SQLite went through all of the mailbox's emails and on a big mailbox spent
        // tens of milliseconds on an empty answer every minute.
        let sql = format!(
            "SELECT {SUMMARY_COLUMNS}
             FROM folders f
             CROSS JOIN messages m INDEXED BY idx_messages_rules_todo ON m.folder_id = f.id
             WHERE f.account_id = ?1 AND f.role = 'inbox' AND m.rules_at IS NULL
             ORDER BY m.received_at
             LIMIT ?2"
        );
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(params![account_id, limit], row_to_summary)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// All of a mailbox's inbox emails, for a rule applied to mail that
    /// already arrived. Each email by itself, without folding into a conversation:
    /// a rule looks at emails.
    pub fn inbox_letters(&self, account_id: i64, limit: i64) -> Result<Vec<MessageSummary>> {
        let sql = format!(
            "SELECT {SUMMARY_COLUMNS}
             FROM messages m
             JOIN folders f ON f.id = m.folder_id AND f.role = 'inbox'
             WHERE m.account_id = ?1 AND m.reaction = 0
             ORDER BY m.received_at DESC
             LIMIT ?2"
        );
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(params![account_id, limit], row_to_summary)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// Marks that the rules have processed these emails.
    pub fn mark_rules_done(&self, ids: &[i64]) -> Result<()> {
        let now = chrono::Utc::now().timestamp();
        self.each_id(ids, |conn, id| {
            conn.execute(
                "UPDATE messages SET rules_at = ?1 WHERE id = ?2",
                params![now, id],
            )?;
            Ok(())
        })
    }

    /// How many conversations are snoozed: the number at the "Snoozed" item.
    pub fn count_snoozed(&self, user_id: i64) -> Result<i64> {
        self.with_conn(|conn| {
            Ok(conn.query_row(
                "SELECT count(DISTINCT coalesce(m.thread_id, m.id))
                 FROM messages m
                 JOIN account_access acc ON acc.account_id = m.account_id AND acc.user_id = ?1
                 WHERE m.snoozed_until IS NOT NULL",
                params![user_id],
                |row| row.get(0),
            )?)
        })
    }

    /// Unread in the inbox that got into the index after the given
    /// time.
    ///
    /// `received_after` cuts off the archive, for notifications: about a year-old email
    /// moved from an old server the person need not be told,
    /// although it has only just appeared in the index. Updating the list
    /// on screen is worth it even for such an email: then the bound is zero.
    ///
    /// `people_only` means only emails from people: the person asked not to be woken
    /// for newsletters and notifications.
    pub fn fresh_since(
        &self,
        user_id: i64,
        since: i64,
        received_after: i64,
        limit: i64,
        people_only: bool,
    ) -> Result<Vec<MessageSummary>> {
        let sql = format!(
            "SELECT {SUMMARY_COLUMNS}
             FROM messages m
             JOIN folders  f ON f.id = m.folder_id AND f.role = 'inbox'
             JOIN account_access acc ON acc.account_id = m.account_id AND acc.user_id = ?1
             LEFT JOIN sender_kinds sk ON sk.user_id = ?1 AND sk.address = m.from_addr
             WHERE m.snoozed_until IS NULL AND m.indexed_at > ?2 AND (m.flags & {}) = 0
               AND m.received_at > ?3 AND m.reaction = 0 {}
             ORDER BY m.indexed_at DESC
             LIMIT ?4",
            Flags::SEEN,
            if people_only { "AND coalesce(sk.kind, m.kind) = 'people'" } else { "" }
        );
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(params![user_id, since, received_after, limit], row_to_summary)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// The inbox over the last days, each email separately, freshest first.
    ///
    /// The list on screen folds a conversation into a row and shows the
    /// last email; for the assistant looking for tasks in the mail that is not enough:
    /// "send the contract by Friday" stands in the first email of the conversation, while
    /// the last one is "and add the number to the invoice too".
    pub fn inbox_since(
        &self,
        user_id: i64,
        received_after: i64,
        limit: i64,
        people_only: bool,
    ) -> Result<Vec<MessageSummary>> {
        let sql = format!(
            "SELECT {SUMMARY_COLUMNS}
             FROM messages m
             JOIN folders  f ON f.id = m.folder_id AND f.role = 'inbox'
             JOIN account_access acc ON acc.account_id = m.account_id AND acc.user_id = ?1
             LEFT JOIN sender_kinds sk ON sk.user_id = ?1 AND sk.address = m.from_addr
             WHERE m.snoozed_until IS NULL AND m.received_at > ?2 AND m.reaction = 0 {}
             ORDER BY m.received_at DESC, m.id DESC
             LIMIT ?3",
            if people_only { "AND coalesce(sk.kind, m.kind) = 'people'" } else { "" }
        );
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(params![user_id, received_after, limit], row_to_summary)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// How many emails a mailbox has, for the settings screen.
    pub fn count_account_messages(&self, account_id: i64) -> Result<i64> {
        self.with_conn(|conn| {
            Ok(conn.query_row(
                "SELECT count(*) FROM messages WHERE account_id = ?1",
                params![account_id],
                |row| row.get(0),
            )?)
        })
    }

    /// Stitches conversations torn earlier: a reply was already there when
    /// the email it answers arrived, and each started its own thread.
    /// New emails are stitched by themselves on write (`resolve_thread`); this is
    /// for what was recorded earlier. Returns how many fragments merged
    /// into their conversations.
    pub fn resew_threads(&self) -> Result<usize> {
        self.with_conn(|conn| {
            let tx = conn.unchecked_transaction()?;
            // A fragment of a long chain moves more than once: we count the fragments
            // themselves, not their moves.
            let mut gone: std::collections::HashSet<(i64, i64)> = std::collections::HashSet::new();
            // Each pass reduces pairs "a reply and its email in different
            // threads" to the smaller id. Ids only decrease, so
            // the passes end by themselves; the limit guards against looping on data
            // we did not foresee.
            for _ in 0..64 {
                let pairs: Vec<(i64, i64, i64)> = {
                    let mut stmt = tx.prepare(
                        "SELECT DISTINCT c.account_id, coalesce(c.thread_id, c.id), coalesce(p.thread_id, p.id)
                         FROM messages c
                         JOIN messages p ON p.message_id = c.in_reply_to AND p.account_id = c.account_id AND p.id != c.id
                         WHERE c.in_reply_to IS NOT NULL
                           AND coalesce(c.thread_id, c.id) != coalesce(p.thread_id, p.id)",
                    )?;
                    let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
                    rows.collect::<rusqlite::Result<Vec<_>>>()?
                };
                if pairs.is_empty() {
                    break;
                }
                for (account_id, child, parent) in pairs {
                    if merge_threads(&tx, account_id, child.max(parent), child.min(parent))? > 0 {
                        gone.insert((account_id, child.max(parent)));
                    }
                }
            }
            tx.commit()?;
            Ok(gone.len())
        })
    }

    pub fn count_messages(&self, folder_id: i64) -> Result<i64> {
        self.with_conn(|conn| {
            Ok(conn.query_row(
                "SELECT count(*) FROM messages WHERE folder_id = ?1",
                params![folder_id],
                |row| row.get(0),
            )?)
        })
    }
}

/// Which thread an email belongs to.
///
/// We go along the `References` chain from the nearest ancestor to the farthest and take the thread
/// of the first email we already have. `In-Reply-To` is checked first:
/// it is a direct reply, and it is more precise than a long chain that mail programs
/// sometimes cut.
///
/// We may not have the ancestor: then we look the other way. Emails
/// arrive out of order: a reply lies in the inbox, while our email it
/// answers lies in "Sent", and those are synced later. The first
/// email of a conversation is moved by another program: with us it appears
/// anew, as a new row. So an email also looks for neighbours (those that
/// reply to the same thing it does: there is no ancestor, but the conversation is one) and its own
/// replies that arrived before it. Replies that managed to start their own threads
/// move to the common one. If nothing is found, the email itself becomes the root.
///
/// The subject deliberately does not take part: by a matching subject emails from
/// different people merge into one thread: all the "Invoice for payment" of a year.
fn resolve_thread(conn: &rusqlite::Connection, msg: &NewMessage, id: i64) -> Result<i64> {
    let mut candidates: Vec<String> = Vec::new();

    if let Some(parent) = &msg.in_reply_to {
        candidates.push(clean_id(parent));
    }
    if let Some(refs) = &msg.refs {
        // The near ancestors are at the end of the chain: we go from the end.
        candidates.extend(refs.split_whitespace().rev().map(clean_id));
    }

    let mut thread: Option<i64> = None;
    for candidate in &candidates {
        if candidate.is_empty() {
            continue;
        }
        thread = conn
            .query_row(
                "SELECT coalesce(thread_id, id) FROM messages
                 WHERE message_id = ?1 AND account_id = ?2 AND id != ?3
                 LIMIT 1",
                params![candidate, msg.account_id, id],
                |row| row.get(0),
            )
            .optional()?;
        if thread.is_some() {
            break;
        }
    }

    // Neighbours: emails replying to the same thing as this one. We were added to
    // the conversation in the middle, or the first email is already deleted: there is no ancestor, but
    // its replies hold together.
    //
    // The index here and below is named explicitly: without a hint SQLite takes the mailbox
    // index and on every new email goes through all of the mailbox's emails.
    if thread.is_none() {
        if let Some(parent) = msg.in_reply_to.as_deref().map(clean_id).filter(|parent| !parent.is_empty()) {
            thread = conn
                .query_row(
                    "SELECT coalesce(thread_id, id) FROM messages INDEXED BY idx_messages_reply
                     WHERE in_reply_to IN (?1, '<' || ?1 || '>') AND account_id = ?2 AND id != ?3
                     ORDER BY id LIMIT 1",
                    params![parent, msg.account_id, id],
                    |row| row.get(0),
                )
                .optional()?;
        }
    }

    // Replies to this email that arrived before it.
    let orphans: Vec<i64> = match msg.message_id.as_deref().map(clean_id).filter(|own| !own.is_empty()) {
        Some(own) => {
            let mut stmt = conn.prepare_cached(
                "SELECT DISTINCT coalesce(thread_id, id) FROM messages INDEXED BY idx_messages_reply
                 WHERE in_reply_to IN (?1, '<' || ?1 || '>') AND account_id = ?2 AND id != ?3
                 ORDER BY 1",
            )?;
            let rows = stmt.query_map(params![own, msg.account_id, id], |row| row.get(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        }
        None => Vec::new(),
    };

    let thread = thread.or_else(|| orphans.first().copied()).unwrap_or(id);
    for orphan in orphans {
        if orphan != thread {
            merge_threads(conn, msg.account_id, orphan, thread)?;
        }
    }
    Ok(thread)
}

/// Moves the emails of thread `from` into thread `into`, within a mailbox.
/// Returns how many emails moved.
fn merge_threads(conn: &rusqlite::Connection, account_id: i64, from: i64, into: i64) -> Result<usize> {
    let moved = conn.execute(
        "UPDATE messages SET thread_id = ?1 WHERE thread_id = ?2 AND account_id = ?3",
        params![into, from, account_id],
    )? + conn.execute(
        // An email that has no thread recorded yet is its own root.
        "UPDATE messages SET thread_id = ?1 WHERE id = ?2 AND thread_id IS NULL AND account_id = ?3",
        params![into, from, account_id],
    )?;
    if moved > 0 {
        // "Muted" was set on the conversation, not on its fragment: it moves
        // together with the emails.
        conn.execute(
            "INSERT OR IGNORE INTO muted_threads (user_id, thread_id, created_at)
             SELECT user_id, ?1, created_at FROM muted_threads WHERE thread_id = ?2",
            params![into, from],
        )?;
        conn.execute("DELETE FROM muted_threads WHERE thread_id = ?1", params![from])?;
    }
    Ok(moved)
}

/// `Message-ID` in emails is written both with angle brackets and without.
fn clean_id(raw: &str) -> String {
    raw.trim().trim_matches(['<', '>']).to_string()
}

/// Parsing a JSON address list. A broken value is no reason to fail showing an email.
fn parse_json_list(raw: String) -> Vec<String> {
    serde_json::from_str(&raw).unwrap_or_default()
}

pub(crate) fn row_to_summary(row: &rusqlite::Row<'_>) -> rusqlite::Result<MessageSummary> {
    Ok(MessageSummary {
        id: row.get(0)?,
        account_id: row.get(1)?,
        folder_id: row.get(2)?,
        uid: row.get::<_, i64>(3)? as u32,
        subject: row.get(4)?,
        from_name: row.get(5)?,
        from_addr: row.get(6)?,
        preview: row.get(7)?,
        received_at: row.get(8)?,
        list_at: row.get(9)?,
        size: row.get(10)?,
        flags: Flags(row.get::<_, i64>(11)? as u32),
        keywords: row.get(12)?,
        has_attachments: row.get::<_, i64>(13)? != 0,
        thread_id: row.get(14)?,
        snoozed_until: row.get(15)?,
        files: row.get(16)?,
    })
}

/// Turns what the person typed in the search line into an FTS5 query.
///
/// Live input contains quotes, brackets and signs that are operators
/// for FTS5. An uncleaned query either fails with a syntax error
/// or searches for something else entirely. We split it into words and glue them ourselves.
///
/// We understand two things beyond plain words, as in Gmail: a "quoted phrase"
/// (words next to each other and in this order) and `OR` between words. Everything else is
/// words, and all of them must be found.
///
/// The last word gets `*`: search searches already while typing.
fn build_fts_query(input: &str) -> String {
    // Pieces: a word, a phrase or the "or" sign.
    enum Piece {
        Word(String),
        Phrase(String),
        Or,
    }

    let clean = |raw: &str| -> Vec<String> {
        raw.split(|c: char| !c.is_alphanumeric() && c != '@' && c != '.' && c != '_' && c != '-')
            .filter(|w| !w.is_empty())
            .map(str::to_string)
            .collect()
    };

    let mut pieces: Vec<Piece> = Vec::new();
    for (at, part) in input.split('"').enumerate() {
        if at % 2 == 1 {
            // Inside quotes: the whole phrase.
            let words = clean(part);
            if !words.is_empty() {
                pieces.push(Piece::Phrase(words.join(" ")));
            }
            continue;
        }
        for raw in part.split_whitespace() {
            if raw == "OR" || raw == "ИЛИ" {
                pieces.push(Piece::Or);
                continue;
            }
            pieces.extend(clean(raw).into_iter().map(Piece::Word));
        }
    }

    // An "or" at the edges and in a row joins nothing.
    while matches!(pieces.first(), Some(Piece::Or)) {
        pieces.remove(0);
    }
    while matches!(pieces.last(), Some(Piece::Or)) {
        pieces.pop();
    }
    if pieces.is_empty() {
        return String::new();
    }

    // Groups of words joined by "or"; between groups, "and".
    let last = pieces.len() - 1;
    let mut groups: Vec<Vec<String>> = Vec::new();
    let mut joined = false;
    for (at, piece) in pieces.iter().enumerate() {
        let term = match piece {
            Piece::Or => {
                joined = true;
                continue;
            }
            Piece::Phrase(text) => format!("\"{text}\""),
            Piece::Word(word) if at == last && word.chars().count() >= 2 => format!("\"{word}\"*"),
            Piece::Word(word) => format!("\"{word}\""),
        };
        match groups.last_mut() {
            Some(group) if joined => group.push(term),
            _ => groups.push(vec![term]),
        }
        joined = false;
    }

    groups
        .iter()
        .map(|group| if group.len() > 1 { format!("({})", group.join(" OR ")) } else { group[0].clone() })
        .collect::<Vec<_>>()
        .join(" AND ")
}

impl Store {
    /// What to export to mbox.
    ///
    /// Only emails of mailboxes the person has access to: an export is
    /// the simplest way to carry off someone else's whole correspondence, and the rights
    /// check matters here more than anywhere.
    pub fn export_ids(
        &self,
        user_id: i64,
        role: Option<crate::store::models::FolderRole>,
        account_id: Option<i64>,
    ) -> Result<Vec<i64>> {
        // Conditions and values are collected together: when they drift apart, they give
        // not an empty answer but a parameter count error.
        let mut sql = String::from(
            "SELECT m.id FROM messages m
             JOIN folders f ON f.id = m.folder_id
             JOIN account_access acc ON acc.account_id = m.account_id AND acc.user_id = ?
             WHERE m.body_path IS NOT NULL",
        );
        let mut values: Vec<Box<dyn rusqlite::ToSql>> = vec![Box::new(user_id)];

        if let Some(role) = role {
            sql.push_str(" AND f.role = ?");
            values.push(Box::new(role.as_str().to_string()));
        }
        if let Some(account_id) = account_id {
            sql.push_str(" AND m.account_id = ?");
            values.push(Box::new(account_id));
        }
        sql.push_str(" ORDER BY m.received_at");

        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&sql)?;
            let refs: Vec<&dyn rusqlite::ToSql> = values.iter().map(|v| v.as_ref()).collect();
            let rows = stmt.query_map(refs.as_slice(), |row| row.get::<_, i64>(0))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// The sender and the time, for the mbox separator line.
    pub fn export_envelope(&self, id: i64) -> Result<(String, i64)> {
        self.with_conn(|conn| {
            Ok(conn.query_row(
                "SELECT from_addr, received_at FROM messages WHERE id = ?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?)
        })
    }
}

impl Store {
    /// Appends text from attachments to the search index.
    ///
    /// A separate step, not when inserting the email: the body comes from parsing
    /// headers, while attachments are parsed later, when the email file already
    /// lies on disk. Waiting for PDF parsing on insert would slow
    /// sync down on every invoice.
    pub fn append_search_text(&self, id: i64, extra: &str) -> Result<()> {
        if extra.trim().is_empty() {
            return Ok(());
        }

        self.with_conn(|conn| {
            // FTS5 cannot UPDATE a single column without rebuilding the row,
            // so we read and write the whole row.
            let existing: Option<(String, String, String, String, String)> = conn
                .query_row(
                    "SELECT subject, sender, recipients, body, filenames
                     FROM messages_fts WHERE rowid = ?1",
                    params![id],
                    |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                        ))
                    },
                )
                .optional()?;

            let Some((subject, sender, recipients, body, filenames)) = existing else {
                return Ok(());
            };

            // Already appended: no need a second time: sync goes
            // over an email more than once.
            if body.contains(extra) {
                return Ok(());
            }

            let body = format!("{body}\n{extra}");
            conn.execute("DELETE FROM messages_fts WHERE rowid = ?1", params![id])?;
            conn.execute(
                "INSERT INTO messages_fts (rowid, subject, sender, recipients, body, filenames)
                 VALUES (?1,?2,?3,?4,?5,?6)",
                params![id, subject, sender, recipients, body, filenames],
            )?;
            Ok(())
        })
    }

    /// Emails with a downloaded body and attachments whose text is not parsed yet.
    pub fn messages_with_files(&self, limit: i64) -> Result<Vec<(i64, String)>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, body_path FROM messages
                 WHERE has_attachments = 1 AND body_path IS NOT NULL AND files_read_at IS NULL
                 ORDER BY received_at DESC LIMIT ?1",
            )?;
            let rows = stmt.query_map(params![limit], |row| Ok((row.get(0)?, row.get(1)?)))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    pub fn mark_files_read(&self, id: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE messages SET files_read_at = ?1 WHERE id = ?2",
                params![chrono::Utc::now().timestamp(), id],
            )?;
            Ok(())
        })
    }
}

impl Store {
}


impl Store {
    /// How many emails are not downloaded to disk yet.
    ///
    /// Needed for exactly one thing: honestly explaining an empty search. The email body
    /// arrives during sync, and until it has arrived there is nothing to search
    /// inside it.
    pub fn undownloaded_count(&self, user_id: i64) -> Result<i64> {
        self.with_conn(|conn| {
            Ok(conn.query_row(
                "SELECT count(*) FROM messages m
                 JOIN account_access acc ON acc.account_id = m.account_id AND acc.user_id = ?1
                 WHERE m.body_path IS NULL",
                params![user_id],
                |row| row.get(0),
            )?)
        })
    }
}

impl Store {
    /// Records a note on an email.
    ///
    /// The note lives with us, not on the mail server: it is about what
    /// the person intends to do, and the other participants of the conversation have no
    /// need to know it.
    pub fn set_note(&self, user_id: i64, id: i64, note: &str) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE messages SET note = ?1
                 WHERE id = ?2 AND account_id IN (
                     SELECT account_id FROM account_access WHERE user_id = ?3
                 )",
                params![note.trim(), id, user_id],
            )?;
            Ok(())
        })
    }

    pub fn note_of(&self, user_id: i64, id: i64) -> Result<String> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT m.note FROM messages m
                     JOIN account_access acc ON acc.account_id = m.account_id AND acc.user_id = ?1
                     WHERE m.id = ?2",
                    params![user_id, id],
                    |row| row.get(0),
                )
                .optional()?
                .unwrap_or_default())
        })
    }
}

/// Moves the email body file after the record.
///
/// The new path is built from the previous one: `…/<mailbox>/<folder>/<uid>.eml`. If
/// the previous one does not lie this way (an email from an old client version), the file is not
/// touched: guessing whose folder is whose means risking showing someone else's
/// content.
fn move_body(old: &str, old_folder: i64, new_folder: i64, new_uid: u32) -> Option<String> {
    let old = std::path::Path::new(old);
    let folder_dir = old.parent()?;
    if folder_dir.file_name()?.to_str()? != old_folder.to_string() {
        return None;
    }

    let dir = folder_dir.parent()?.join(new_folder.to_string());
    std::fs::create_dir_all(&dir).ok()?;
    let new = dir.join(format!("{new_uid}.eml"));
    std::fs::rename(old, &new).ok()?;
    Some(new.to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::imap::sync::FlagRow;
    use crate::store::models::{Role, Security};
    use crate::store::users::NewAccount;

    /// A user's mailbox with settings that lead nowhere.
    fn mailbox(store: &Store, user: i64, name: &str) -> i64 {
        store
            .create_account(
                &crate::crypto::MasterKey::for_tests(),
                &NewAccount {
                    user_id: user,
                    label: name.into(),
                    email: format!("{name}@example.test"),
                    color: "#000000".into(),
                    imap_host: "127.0.0.1".into(),
                    imap_port: 993,
                    imap_security: Security::Tls,
                    imap_user: name.into(),
                    imap_password: "p".into(),
                    smtp_host: "127.0.0.1".into(),
                    smtp_port: 465,
                    smtp_security: Security::Tls,
                    smtp_user: name.into(),
                    smtp_password: "p".into(),
                    imap_trust: None,
                    smtp_trust: None,
                },
            )
            .unwrap()
    }

    /// How many emails the search finds: the same one the person searches with.
    fn found(store: &Store, user: i64, words: &str) -> usize {
        let query = SearchQuery {
            words: words.into(),
            ..Default::default()
        };
        store.search_advanced(user, &query, 10, 0).unwrap().len()
    }

    fn folder(store: &Store, account: i64, path: &str, role: FolderRole) -> i64 {
        store
            .upsert_folder(account, path, path, "/", Some(role), true, Some(1))
            .unwrap()
            .0
    }

    /// A store with one user, a mailbox and two folders.
    fn stand() -> (Store, i64, i64, i64, i64) {
        let store = Store::open_in_memory().unwrap();
        let user = store.create_user("test", "long-enough-pass", Role::Admin).unwrap();
        let account = mailbox(&store, user, "a");
        let inbox = folder(&store, account, "INBOX", FolderRole::Inbox);
        let archive = folder(&store, account, "Archive", FolderRole::Archive);
        (store, user, account, inbox, archive)
    }

    fn letter(account: i64, folder: i64, uid: u32, subject: &str) -> NewMessage {
        NewMessage {
            account_id: account,
            folder_id: folder,
            uid,
            subject: subject.into(),
            from_addr: "olga@partner.test".into(),
            received_at: 1_700_000_000 + i64::from(uid),
            search_body: format!("email text {subject}"),
            message_id: Some(format!("<{uid}@partner.test>")),
            ..NewMessage::default()
        }
    }

    #[test]
    fn the_index_list_matches_the_folding() {
        // The fast list (`list_recent`) must give exactly the same as
        // folding the whole folder: the same conversations, in the same order, with the same
        // last email and the same "unread" mark.
        use crate::kind::Kind;
        let (store, user, account, inbox, archive) = stand();
        let other = mailbox(&store, user, "b");
        let other_inbox = folder(&store, other, "INBOX", FolderRole::Inbox);
        let mut seed: u64 = 7;
        let mut next = |n: u64| {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) % n
        };
        for uid in 1..=400u32 {
            let (box_id, folder_id) = match next(5) {
                0 => (account, archive),
                1 | 2 => (other, other_inbox),
                _ => (account, inbox),
            };
            let mut m = letter(box_id, folder_id, uid, &format!("email {uid}"));
            // All emails have different times: with equal ones the folding promises no order.
            m.received_at = 1_700_000_000 + i64::from(uid) * 7_919 % 100_003;
            if uid > 1 && next(3) == 0 {
                m.in_reply_to = Some(format!("<{}@partner.test>", 1 + next(u64::from(uid) - 1)));
            }
            m.flags = if next(4) == 0 { 0 } else { Flags::SEEN };
            m.kind = if next(3) == 0 { Kind::News } else { Kind::People };
            m.has_attachments = next(5) == 0;
            m.from_addr = format!("p{}@partner.test", next(7));
            store.upsert_message(&m).unwrap();
        }
        store.set_sender_kind(user, "p3@partner.test", Some(Kind::Auto)).unwrap();

        let queries = [
            ListQuery::default(),
            ListQuery { category: Some(Kind::People), ..ListQuery::default() },
            ListQuery { unread_only: true, ..ListQuery::default() },
            ListQuery { has_attachment: true, ..ListQuery::default() },
            ListQuery { scope: Scope::Role(FolderRole::Archive), ..ListQuery::default() },
            ListQuery { scope: Scope::Folder(inbox), ..ListQuery::default() },
            ListQuery { account_id: Some(other), ..ListQuery::default() },
            ListQuery { only_accounts: vec![account], ..ListQuery::default() },
        ];
        let rows = |list: &[MessageSummary]| list.iter().map(|m| (m.id, m.flags.0 & Flags::SEEN)).collect::<Vec<_>>();
        for q in &queries {
            for (limit, offset) in [(50, 0), (20, 0), (20, 20), (20, 140), (50, 1000)] {
                let fast = store.list(user, q, limit, offset).unwrap();
                let whole = store.list_grouped(user, q, limit, offset).unwrap();
                assert_eq!(rows(&fast), rows(&whole), "{q:?}, {limit} from {offset}");
                assert!(offset > 0 || !whole.is_empty(), "an empty list checks nothing: {q:?}");
            }
        }
    }

    #[test]
    fn the_remembered_list_number_resets_on_any_change() {
        // The number in the header is remembered (schema 67), and it must change together
        // with the mail: an email arrived, went to the archive, the sender's kind changed.
        let (store, user, account, inbox, archive) = stand();
        let inbox_list = ListQuery::default();
        let people = ListQuery { category: Some(crate::kind::Kind::People), ..ListQuery::default() };
        let first = store.upsert_message(&letter(account, inbox, 1, "first")).unwrap();
        assert_eq!(store.count(user, &inbox_list).unwrap(), 1);
        assert_eq!(store.count(user, &inbox_list).unwrap(), 1, "the second time from memory, the same number");

        store.upsert_message(&letter(account, inbox, 2, "second")).unwrap();
        assert_eq!(store.count(user, &inbox_list).unwrap(), 2, "an email arrived");

        store.relocate(first, archive, 1).unwrap();
        assert_eq!(store.count(user, &inbox_list).unwrap(), 1, "the email went to the archive");

        let before = store.count(user, &people).unwrap();
        store.set_sender_kind(user, "olga@partner.test", Some(crate::kind::Kind::News)).unwrap();
        assert_ne!(store.count(user, &people).unwrap(), before, "the sender moved to another tab");
    }

    #[test]
    fn reconciling_a_folder_bigger_than_the_sqlite_variable_limit() {
        // Forty thousand ids on the server is more than SQLite's limit (32,766):
        // earlier such a folder was not reconciled at all.
        let (store, _, account, inbox, _) = stand();
        for uid in [5, 39_999, 50_001] {
            store.upsert_message(&letter(account, inbox, uid, &format!("email {uid}"))).unwrap();
        }
        let live: Vec<u32> = (1..=40_000).collect();
        assert_eq!(store.forget_missing(inbox, &live).unwrap(), 1, "only email 50001 disappeared from the server");
        assert_eq!(store.uids_in_folder(inbox).unwrap(), [5, 39_999].into_iter().collect());
    }

    #[test]
    fn a_move_keeps_the_record_the_note_and_the_body() {
        let (store, user, account, inbox, archive) = stand();
        let id = store.upsert_message(&letter(account, inbox, 47, "Reports")).unwrap();
        store.set_note(user, id, "waiting for the invoice by Friday").unwrap();

        // The body lies where sync puts it.
        let dir = std::env::temp_dir().join(format!("mailrust-test-{}", std::process::id()));
        let old_dir = dir.join(account.to_string()).join(inbox.to_string());
        std::fs::create_dir_all(&old_dir).unwrap();
        let old_path = old_dir.join("47.eml");
        std::fs::write(&old_path, b"Subject: x\r\n\r\nbody").unwrap();
        store.set_body_path(id, &old_path.to_string_lossy()).unwrap();

        assert!(store.relocate(id, archive, 3).unwrap());

        let moved = store.get_message(user, id).unwrap().expect("the record is in place under the same id");
        assert_eq!(moved.folder_id, archive);
        assert_eq!(moved.uid, 3);
        assert_eq!(store.note_of(user, id).unwrap(), "waiting for the invoice by Friday");

        let new_path = dir.join(account.to_string()).join(archive.to_string()).join("3.eml");
        assert_eq!(moved.body_path.as_deref(), Some(new_path.to_string_lossy().as_ref()));
        assert!(new_path.exists() && !old_path.exists());

        // The email's previous folder no longer knows it, the new one does.
        assert!(!store.uids_in_folder(inbox).unwrap().contains(&47));
        assert!(store.uids_in_folder(archive).unwrap().contains(&3));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn notify_about_a_fresh_email_not_about_a_moved_archive() {
        use crate::store::models::FRESH_MAIL_SECS;
        let (store, user, account, inbox, _) = stand();
        let now = chrono::Utc::now().timestamp();

        // A year-old email just moved from an old
        // server, and an email that arrived a minute ago.
        let mut old = letter(account, inbox, 1, "From the archive");
        old.received_at = now - 365 * 86_400;
        let mut new = letter(account, inbox, 2, "Just now");
        new.received_at = now - 60;
        store.upsert_message(&old).unwrap();
        let fresh_id = store.upsert_message(&new).unwrap();

        // Both are new in the index: the list on screen is worth updating.
        assert_eq!(store.fresh_since(user, 0, 0, 5, false).unwrap().len(), 2);
        // A notification only about what really arrived now.
        let loud = store.fresh_since(user, 0, now - FRESH_MAIL_SECS, 5, false).unwrap();
        assert_eq!(loud.iter().map(|m| m.id).collect::<Vec<_>>(), vec![fresh_id]);
        // A read one does not count as fresh at any bound.
        store.set_flag(&[fresh_id], Flags::SEEN, true).unwrap();
        assert!(store.fresh_since(user, 0, now - FRESH_MAIL_SECS, 5, false).unwrap().is_empty());
    }

    #[test]
    fn inbox_tabs_split_emails_by_kind_and_listen_to_the_person() {
        use crate::kind::Kind;

        let (store, user, account, inbox, archive) = stand();
        let of = |uid: u32, from: &str, kind: Kind| {
            let mut m = letter(account, inbox, uid, &format!("email {uid}"));
            m.from_addr = from.into();
            m.kind = kind;
            m
        };
        let person = store.upsert_message(&of(1, "olga@partner.test", Kind::People)).unwrap();
        let news = store.upsert_message(&of(2, "digest@media.test", Kind::News)).unwrap();
        let form = store.upsert_message(&of(3, "forms@site.test", Kind::Auto)).unwrap();
        let bill = store.upsert_message(&of(4, "billing@cloud.test", Kind::Auto)).unwrap();
        store.set_flag(&[bill], Flags::SEEN, true).unwrap();
        // An email in the archive has nothing to do with inbox tabs.
        let mut filed = letter(account, archive, 5, "In the archive");
        filed.kind = Kind::News;
        store.upsert_message(&filed).unwrap();

        let tab = |kind: Option<Kind>| {
            let q = ListQuery { category: kind, ..Default::default() };
            let mut ids: Vec<i64> = store.list(user, &q, 50, 0).unwrap().iter().map(|m| m.id).collect();
            ids.sort();
            (ids, store.count(user, &q).unwrap())
        };
        assert_eq!(tab(Some(Kind::People)), (vec![person], 1));
        assert_eq!(tab(Some(Kind::News)), (vec![news], 1));
        assert_eq!(tab(Some(Kind::Auto)), (vec![form, bill], 2));
        // "All": without splitting.
        assert_eq!(tab(None).1, 4);

        // The numbers on the tabs are the unread of each kind.
        let mut unread = store.unread_by_kind(user, &ListQuery { category: Some(Kind::News), ..Default::default() }).unwrap();
        unread.sort();
        assert_eq!(unread, vec![("auto".to_string(), 1), ("news".to_string(), 1), ("people".to_string(), 1)]);

        // A request from a site form is needed among emails from people: the person says
        // so, and both the stored emails and the future ones obey.
        assert_eq!(store.set_sender_kind(user, "Forms@Site.test", Some(Kind::People)).unwrap(), None);
        assert_eq!(tab(Some(Kind::People)).0, vec![person, form]);
        assert_eq!(tab(Some(Kind::Auto)).0, vec![bill]);
        let later = store.upsert_message(&of(6, "forms@site.test", Kind::Auto)).unwrap();
        assert!(tab(Some(Kind::People)).0.contains(&later));
        assert_eq!(store.sender_kind(user, "forms@site.test").unwrap(), Some(Kind::People));

        // Another person with access to the same mailbox has their own arrangement.
        let peer = store.create_user("peer", "long-enough-pass", Role::User).unwrap();
        store.grant_access(account, peer, "read").unwrap();
        let q = ListQuery { category: Some(Kind::Auto), ..Default::default() };
        assert_eq!(store.count(peer, &q).unwrap(), 3);

        // Changed one's mind: the previous word returns, the guess is in force again.
        assert_eq!(store.set_sender_kind(user, "forms@site.test", None).unwrap(), Some(Kind::People));
        assert_eq!(tab(Some(Kind::People)).0, vec![person]);
        assert!(store.set_sender_kind(user, "not an address", Some(Kind::News)).is_err());
    }

    #[test]
    fn mark_all_read_takes_only_this_lists_unread() {
        let (store, user, account, inbox, archive) = stand();
        let other = mailbox(&store, user, "b");
        let other_inbox = folder(&store, other, "INBOX", FolderRole::Inbox);

        let fresh = store.upsert_message(&letter(account, inbox, 1, "New")).unwrap();
        let read = store.upsert_message(&letter(account, inbox, 2, "Read")).unwrap();
        store.set_flag(&[read], Flags::SEEN, true).unwrap();
        let filed = store.upsert_message(&letter(account, archive, 3, "In the archive")).unwrap();
        let foreign = store.upsert_message(&letter(other, other_inbox, 4, "Neighbouring mailbox")).unwrap();

        // The inbox of all mailboxes: both unread, but not the archive.
        let mut ids = store.unread_ids(user, &ListQuery::default()).unwrap();
        ids.sort();
        assert_eq!(ids, vec![fresh, foreign]);

        // The list is narrowed to one mailbox: the neighbouring one is not touched.
        let one = ListQuery { account_id: Some(account), ..Default::default() };
        assert_eq!(store.unread_ids(user, &one).unwrap(), vec![fresh]);

        // The archive is its own selection.
        let archive_only = ListQuery { scope: Scope::Role(FolderRole::Archive), ..Default::default() };
        assert_eq!(store.unread_ids(user, &archive_only).unwrap(), vec![filed]);

        // Another person gets nothing.
        let stranger = store.create_user("guest", "long-enough-pass", Role::User).unwrap();
        assert!(store.unread_ids(stranger, &ListQuery::default()).unwrap().is_empty());
    }

    #[test]
    fn an_action_on_thousands_of_emails_does_not_hit_the_query_limit() {
        let (store, user, account, inbox, _) = stand();
        let ids: Vec<i64> = (1..=1300)
            .map(|uid| store.upsert_message(&letter(account, inbox, uid, "Email")).unwrap())
            .collect();

        assert_eq!(store.messages_for_action(user, &ids).unwrap().len(), 1300);
        store.set_flag(&ids, Flags::SEEN, true).unwrap();
        assert!(store.unread_ids(user, &ListQuery::default()).unwrap().is_empty());
    }

    #[test]
    fn renaming_a_folder_moves_nested_ones_and_leaves_similar_ones_alone() {
        let (store, _, account, _, _) = stand();
        let plain = |path: &str| store.upsert_folder(account, path, path, "/", None, true, Some(1)).unwrap().0;
        let parent = plain("Work");
        let child = plain("Work/2026");
        let lookalike = plain("Workshop");
        let letter_id = store.upsert_message(&letter(account, child, 7, "In the nested one")).unwrap();

        store.rename_folder(account, "Work", "Jobs", "Jobs").unwrap();

        let path = |id: i64| store.folder_path(id).unwrap().unwrap();
        assert_eq!(path(parent), "Jobs");
        assert_eq!(path(child), "Jobs/2026");
        // "Workshop" starts with the same letters, but does not lie in "Work".
        assert_eq!(path(lookalike), "Workshop");
        // The emails stay with their folders: there is nothing to download again.
        assert!(store.uids_in_folder(child).unwrap().contains(&7));
        assert_eq!(store.targets_by_ids(&[letter_id]).unwrap()[0].folder_path, "Jobs/2026");
    }

    #[test]
    fn a_move_onto_a_taken_place_removes_the_extra_record() {
        let (store, user, account, inbox, archive) = stand();
        let ours = store.upsert_message(&letter(account, inbox, 5, "Ours")).unwrap();
        // Sync managed to put the same email into the new place by itself.
        let theirs = store.upsert_message(&letter(account, archive, 9, "Ours")).unwrap();

        assert!(!store.relocate(ours, archive, 9).unwrap());
        assert!(store.get_message(user, ours).unwrap().is_none());
        assert!(store.get_message(user, theirs).unwrap().is_some());
    }

    #[test]
    fn server_flags_land_on_emails_and_only_changes_are_counted() {
        let (store, user, account, inbox, _) = stand();
        let a = store.upsert_message(&letter(account, inbox, 1, "First")).unwrap();
        let b = store.upsert_message(&letter(account, inbox, 2, "Second")).unwrap();

        let rows = vec![
            // Read on the phone and labelled.
            FlagRow { uid: 1, flags: Flags(Flags::SEEN), keywords: vec!["mr_label_1".into()] },
            // Nothing changed.
            FlagRow { uid: 2, flags: Flags(Flags::NONE), keywords: vec![] },
            // We have no email with this number: skipped silently.
            FlagRow { uid: 99, flags: Flags(Flags::FLAGGED), keywords: vec![] },
        ];
        assert_eq!(store.apply_flags(inbox, &rows).unwrap(), 1);

        let first = store.get_message(user, a).unwrap().unwrap();
        assert!(first.flags.is_seen());
        assert_eq!(first.keywords, "mr_label_1");
        assert!(!store.get_message(user, b).unwrap().unwrap().flags.is_seen());

        // Applying the same again gives zero changes.
        assert_eq!(store.apply_flags(inbox, &rows).unwrap(), 0);
    }

    #[test]
    fn a_vanished_folder_leaves_together_with_its_emails_and_search() {
        let (store, user, account, inbox, archive) = stand();
        store.upsert_message(&letter(account, inbox, 1, "Stays")).unwrap();
        let gone = store.upsert_message(&letter(account, archive, 1, "Goes")).unwrap();

        assert_eq!(store.forget_stale_folders(account, &["INBOX"]).unwrap(), 1);
        assert!(store.get_message(user, gone).unwrap().is_none());
        assert_eq!(found(&store, user, "Goes"), 0);
        assert_eq!(found(&store, user, "Stays"), 1);

        // An empty list from the server is no reason to clean everything.
        assert_eq!(store.forget_stale_folders(account, &[]).unwrap(), 0);
        assert_eq!(found(&store, user, "Stays"), 1);
    }

    #[test]
    fn after_a_mailbox_is_disconnected_its_emails_are_not_in_search_and_an_id_does_not_inherit_foreign_text() {
        let (store, user, account, inbox, _) = stand();
        let old = store.upsert_message(&letter(account, inbox, 1, "Secret contract")).unwrap();
        store.delete_account(user, account).unwrap();

        // A new mailbox; its first email gets the freed id.
        let second = mailbox(&store, user, "b");
        let inbox = folder(&store, second, "INBOX", FolderRole::Inbox);
        let fresh = store.upsert_message(&letter(second, inbox, 1, "Weather for tomorrow")).unwrap();

        assert_eq!(fresh, old, "the id is reused, otherwise the test checks nothing");
        assert_eq!(found(&store, user, "contract"), 0);
        assert_eq!(found(&store, user, "Weather"), 1);
    }

    #[test]
    fn search_refinements_narrow_what_is_found() {
        let (store, user, account, inbox, archive) = stand();
        let day = 86_400;
        let now = 1_700_000_000i64;
        let put = |uid: u32, folder: i64, from: &str, subject: &str, body: &str, at: i64, size: i64, files: &[&str]| {
            let mut m = letter(account, folder, uid, subject);
            m.from_addr = from.into();
            m.to_addrs = vec!["me@example.test".into()];
            m.cc_addrs = if uid == 2 { vec!["boss@example.test".into()] } else { Vec::new() };
            m.search_body = body.into();
            m.received_at = at;
            m.size = size;
            m.has_attachments = !files.is_empty();
            m.attachment_names = files.iter().map(|f| f.to_string()).collect();
            store.upsert_message(&m).unwrap()
        };
        let plain = put(1, inbox, "olga@partner.test", "Repair estimate", "the estimate is ready alpha", now, 2_000, &[]);
        let filed = put(2, inbox, "tom@becker.test", "Supply contract", "the contract is attached beta", now - day, 900_000, &["contract.pdf"]);
        let old = put(3, inbox, "olga@partner.test", "Old invoice", "invoice for last year alpha", now - 40 * day, 3_000, &[]);
        let done = put(4, archive, "olga@partner.test", "Invoice paid", "invoice paid alpha", now - 2 * day, 4_000, &[]);
        store.set_flag(&[plain], Flags::SEEN, true).unwrap();
        store.set_flag(&[filed], Flags::FLAGGED, true).unwrap();

        let ask = |q: SearchQuery| {
            let mut ids: Vec<i64> = store.search_advanced(user, &q, 50, 0).unwrap().iter().map(|m| m.id).collect();
            ids.sort();
            // The count and the id list come from the same selection as the page.
            assert_eq!(store.search_count(user, &q).unwrap() as usize, ids.len());
            let mut all = store.search_ids(user, &q, 50).unwrap();
            all.sort();
            assert_eq!(all, ids);
            ids
        };
        let everywhere = || ListQuery { scope: Scope::Anywhere, ..Default::default() };
        let base = || SearchQuery { list: everywhere(), ..Default::default() };

        assert_eq!(ask(base()), vec![plain, filed, old, done]);
        assert_eq!(ask(SearchQuery { from: "tom".into(), ..base() }), vec![filed]);
        assert_eq!(ask(SearchQuery { cc: "boss".into(), ..base() }), vec![filed]);
        assert_eq!(ask(SearchQuery { subject: "invoice".into(), ..base() }), vec![old, done]);
        assert_eq!(ask(SearchQuery { filename: "contract".into(), ..base() }), vec![filed]);
        assert_eq!(ask(SearchQuery { words: "alpha".into(), exclude: vec!["invoice".into()], ..base() }), vec![plain]);
        assert_eq!(ask(SearchQuery { since: Some(now - 3 * day), ..base() }), vec![plain, filed, done]);
        assert_eq!(ask(SearchQuery { until: Some(now - 30 * day), ..base() }), vec![old]);
        assert_eq!(ask(SearchQuery { larger: Some(100_000), ..base() }), vec![filed]);
        assert_eq!(ask(SearchQuery { smaller: Some(2_500), ..base() }), vec![plain]);
        assert_eq!(ask(SearchQuery { flagged: true, ..base() }), vec![filed]);
        assert_eq!(ask(SearchQuery { read_only: true, ..base() }), vec![plain]);
        assert_eq!(ask(SearchQuery { list: ListQuery { unread_only: true, ..everywhere() }, ..base() }), vec![filed, old, done]);
        assert_eq!(ask(SearchQuery { list: ListQuery { has_attachment: true, ..everywhere() }, ..base() }), vec![filed]);
        // The place: the inbox without the archive; the archive only itself.
        assert_eq!(ask(SearchQuery { list: ListQuery::default(), ..Default::default() }), vec![plain, filed, old]);
        assert_eq!(
            ask(SearchQuery { list: ListQuery { scope: Scope::Role(FolderRole::Archive), ..Default::default() }, ..Default::default() }),
            vec![done]
        );
        // Refinements add up.
        assert_eq!(ask(SearchQuery { words: "alpha".into(), from: "olga".into(), since: Some(now - 3 * day), ..base() }), vec![plain, done]);

        // A quoted phrase means words in a row; "or" means either of two.
        assert_eq!(ask(SearchQuery { words: "\"invoice paid\"".into(), ..base() }), vec![done]);
        assert_eq!(ask(SearchQuery { words: "\"paid invoice\"".into(), ..base() }), Vec::<i64>::new());
        assert_eq!(ask(SearchQuery { words: "beta OR paid".into(), ..base() }), vec![filed, done]);
        assert_eq!(ask(SearchQuery { words: "beta ИЛИ paid".into(), ..base() }), vec![filed, done]);

        // Ignored conversations are found with their own refinement.
        let thread = store.with_conn(|c| Ok(c.query_row("SELECT thread_id FROM messages WHERE id = ?1", [old], |r| r.get::<_, i64>(0))?)).unwrap();
        store.mute_thread(user, thread).unwrap();
        assert_eq!(ask(SearchQuery { muted: true, ..base() }), vec![old]);

        // Another person finds none of this.
        let peer = store.create_user("peer", "long-enough-pass", Role::User).unwrap();
        assert!(store.search_advanced(peer, &base(), 50, 0).unwrap().is_empty());
        assert_eq!(store.search_count(peer, &base()).unwrap(), 0);
    }

    #[test]
    fn a_conversation_is_stitched_whatever_order_the_emails_arrive_in() {
        let (store, user, account, inbox, archive) = stand();
        let sent = folder(&store, account, "Sent", FolderRole::Sent);
        let put = |account: i64, folder: i64, uid: u32, id: &str, to: Option<&str>| {
            let mut m = letter(account, folder, uid, "Supply");
            m.message_id = Some(id.into());
            m.in_reply_to = to.map(str::to_string);
            store.upsert_message(&m).unwrap()
        };
        let thread = |id: i64| store.get_message(user, id).unwrap().unwrap().thread_id.unwrap();

        // A reply arrived before the email it answers: ours lies in
        // "Sent", and its sync goes after the inbox.
        let reply = put(account, inbox, 1, "r@x.test", Some("ours@x.test"));
        assert_eq!(thread(reply), reply, "while there is no email, the reply is its own thread");
        let ours = put(account, sent, 1, "ours@x.test", None);
        assert_eq!(thread(ours), thread(reply), "the email found the reply that arrived before it");
        let third = put(account, inbox, 2, "t@x.test", Some("r@x.test"));
        assert_eq!(thread(third), thread(reply));

        // Two replies to an email we do not have at all: we were added to
        // the conversation in the middle. The conversation is one, and so is the thread.
        let one = put(account, inbox, 3, "s1@x.test", Some("gone@x.test"));
        let two = put(account, inbox, 4, "s2@x.test", Some("<gone@x.test>"));
        assert_eq!(thread(one), thread(two));
        assert_ne!(thread(one), thread(reply), "it did not merge with someone else's conversation");
        // The email did appear after all: it stands with its replies.
        let found = put(account, inbox, 5, "gone@x.test", None);
        assert_eq!(thread(found), thread(one));

        // The email has both an ancestor and replies that managed to start their own thread:
        // the threads merge, together with everything that has grown on them.
        let root = put(account, inbox, 6, "root@x.test", None);
        let leaf = put(account, inbox, 7, "leaf@x.test", Some("mid@x.test"));
        let tip = put(account, inbox, 8, "tip@x.test", Some("leaf@x.test"));
        assert_ne!(thread(leaf), thread(root));
        assert_eq!(thread(tip), thread(leaf));
        // "Muted" was set on a fragment: it will pass to the whole conversation.
        assert!(store.mute_thread(user, thread(leaf)).unwrap());
        let mid = put(account, inbox, 9, "mid@x.test", Some("root@x.test"));
        assert_eq!((thread(mid), thread(leaf), thread(tip)), (thread(root), thread(root), thread(root)));
        assert!(store.is_muted(user, thread(root)).unwrap());
        assert_eq!(store.thread_messages(user, thread(root), 0).unwrap().len(), 4);

        // The first email was moved by another program: the index row
        // is new, but the replies did not come off it.
        let before = thread(mid);
        store.forget_messages(&[root]).unwrap();
        let moved = put(account, archive, 1, "root@x.test", None);
        assert_eq!((thread(moved), thread(tip)), (before, before));

        // The same email in another mailbox is another conversation: mailboxes do not share
        // threads, even when the email ids match.
        let other = mailbox(&store, user, "b");
        let other_inbox = folder(&store, other, "INBOX", FolderRole::Inbox);
        let foreign = put(other, other_inbox, 1, "f@x.test", Some("root@x.test"));
        assert_eq!(thread(foreign), foreign);
        let twin = put(other, other_inbox, 2, "leaf@x.test", None);
        assert_eq!(thread(twin), twin, "a reply to this email lies in someone else's mailbox: not ours");
        assert_eq!(thread(tip), before);

        // An email replying to itself breaks nothing.
        let odd = put(account, inbox, 20, "odd@x.test", Some("odd@x.test"));
        assert_eq!(thread(odd), odd);
    }

    #[test]
    fn torn_conversations_are_stitched_by_a_one_off_pass() {
        let (store, user, account, inbox, _archive) = stand();
        let put = |uid: u32, id: &str, to: Option<&str>| {
            let mut m = letter(account, inbox, uid, "Supply");
            m.message_id = Some(id.into());
            m.in_reply_to = to.map(str::to_string);
            store.upsert_message(&m).unwrap()
        };
        let thread = |id: i64| store.get_message(user, id).unwrap().unwrap().thread_id.unwrap();
        let a = put(1, "a@x.test", None);
        let b = put(2, "b@x.test", Some("a@x.test"));
        let c = put(3, "c@x.test", Some("b@x.test"));
        let d = put(4, "d@x.test", Some("c@x.test"));
        let alone = put(5, "z@x.test", None);
        // As it was before the fix: every email of the chain is its own thread.
        store
            .with_conn(|conn| Ok(conn.execute("UPDATE messages SET thread_id = id WHERE id IN (?1, ?2, ?3, ?4)", params![a, b, c, d])?))
            .unwrap();
        assert!(store.mute_thread(user, d).unwrap());
        assert_ne!(thread(d), thread(a));

        assert_eq!(store.resew_threads().unwrap(), 3, "three fragments merged into the first email");
        assert_eq!((thread(b), thread(c), thread(d)), (thread(a), thread(a), thread(a)));
        assert_eq!(thread(alone), alone);
        assert!(store.is_muted(user, thread(a)).unwrap());
        // The second pass finds nothing.
        assert_eq!(store.resew_threads().unwrap(), 0);
    }

    #[test]
    fn a_conversation_is_one_row_in_the_list_and_an_action_on_it_is_on_all() {
        let (store, user, account, inbox, archive) = stand();
        let sent = folder(&store, account, "Sent", FolderRole::Sent);
        let reply = |uid: u32, folder: i64, id: &str, to: Option<&str>| {
            let mut m = letter(account, folder, uid, "Supply");
            m.message_id = Some(id.into());
            m.in_reply_to = to.map(str::to_string);
            store.upsert_message(&m).unwrap()
        };
        let first = reply(1, inbox, "a@x.test", None);
        let ours = reply(2, sent, "b@x.test", Some("a@x.test"));
        let second = reply(3, inbox, "c@x.test", Some("b@x.test"));
        let alone = store.upsert_message(&letter(account, inbox, 4, "Separate")).unwrap();
        store.set_flag(&[first, ours, alone], Flags::SEEN, true).unwrap();

        // In the inbox list the conversation stands as one row: its last email.
        let rows = store.list(user, &ListQuery::default(), 50, 0).unwrap();
        let ids: Vec<i64> = rows.iter().map(|m| m.id).collect();
        assert_eq!(ids, vec![alone, second]);
        // The row is unread while the conversation has something unread…
        assert!(!rows[1].flags.is_seen());
        // …and it counts all the emails, not rows.
        assert_eq!(store.count_letters(user, &ListQuery::default(), 100).unwrap(), 3);
        assert_eq!(store.count_letters(user, &ListQuery::default(), 2).unwrap(), 2, "the count goes no further than the limit");
        assert_eq!(store.list_ids(user, &ListQuery::default(), 50).unwrap().len(), 3);

        // The last is read, the first became unread: the row is still
        // unread: the conversation has something to read.
        store.set_flag(&[second], Flags::SEEN, true).unwrap();
        store.set_flag(&[first], Flags::SEEN, false).unwrap();
        let rows = store.list(user, &ListQuery::default(), 50, 0).unwrap();
        assert!(!rows.iter().find(|m| m.id == second).unwrap().flags.is_seen());
        store.set_flag(&[first], Flags::SEEN, true).unwrap();
        let rows = store.list(user, &ListQuery::default(), 50, 0).unwrap();
        assert!(rows.iter().all(|m| m.flags.is_seen()));

        // An action on the row is on all of the conversation's emails in this folder:
        // a reply from "Sent" stays where it lay.
        let mut mates = store.with_thread_mates(user, &[second]).unwrap();
        assert_eq!(mates[0], second, "the named email goes first");
        mates.sort();
        assert_eq!(mates, vec![first, second]);
        assert_eq!(store.with_thread_mates(user, &[alone]).unwrap(), vec![alone]);
        assert!(store.with_thread_mates(user, &[]).unwrap().is_empty());

        // For another person a conversation does not add their emails.
        let peer = store.create_user("peer", "long-enough-pass", Role::User).unwrap();
        assert_eq!(store.with_thread_mates(peer, &[second]).unwrap(), vec![second]);

        // Two emails of a conversation arrived in the same second: the row shows the one
        // that arrived later, not whichever came first.
        let twin = |uid: u32, id: &str, to: Option<&str>| {
            let mut m = letter(account, inbox, uid, "Twins");
            m.message_id = Some(id.into());
            m.in_reply_to = to.map(str::to_string);
            m.received_at = 1_800_000_000;
            store.upsert_message(&m).unwrap()
        };
        let one = twin(10, "t1@x.test", None);
        let two = twin(11, "t2@x.test", Some("t1@x.test"));
        let three = twin(12, "t3@x.test", Some("t2@x.test"));
        let top = store.list(user, &ListQuery::default(), 50, 0).unwrap()[0].id;
        assert_eq!(top, three, "of {one}, {two}, {three} the row must show the last one");

        // A folder where conversations are not folded must not be called a list.
        assert!(ListQuery::default().folds_threads());
        assert!(!ListQuery { scope: Scope::Anywhere, ..Default::default() }.folds_threads());
        let _ = archive;
    }

    #[test]
    fn the_inbox_counter_can_count_only_emails_from_people() {
        use crate::kind::Kind;

        let (store, user, account, inbox, _) = stand();
        let of = |uid: u32, from: &str, kind: Kind| {
            let mut m = letter(account, inbox, uid, &format!("email {uid}"));
            m.from_addr = from.into();
            m.kind = kind;
            store.upsert_message(&m).unwrap()
        };
        of(1, "olga@partner.test", Kind::People);
        of(2, "digest@media.test", Kind::News);
        let form = of(3, "forms@site.test", Kind::Auto);
        let _ = form;

        let total = |people_only: bool| -> i64 {
            store.unread_by_account(user, people_only).unwrap().iter().map(|(_, n)| *n).sum()
        };
        assert_eq!(total(false), 3);
        assert_eq!(total(true), 1);
        // The person's word about a sender outranks the guess, in the counter too.
        store.set_sender_kind(user, "forms@site.test", Some(Kind::People)).unwrap();
        assert_eq!(total(true), 2);

        // What to notify about: by the same split.
        let fresh = |people_only: bool| store.fresh_since(user, 0, 0, 50, people_only).unwrap().len();
        assert_eq!((fresh(false), fresh(true)), (3, 2));

        // A reaction email that stood as an icon under its email is not counted
        // anywhere: it is not in lists.
        let mut ours = letter(account, inbox, 8, "Our email");
        ours.message_id = Some("ours@example.test".into());
        ours.kind = Kind::News;
        let ours = store.upsert_message(&ours).unwrap();
        store.set_flag(&[ours], Flags::SEEN, true).unwrap();
        let mut reaction = letter(account, inbox, 9, "Re: Our email");
        reaction.in_reply_to = Some("ours@example.test".into());
        reaction.react = Some("👍".into());
        store.upsert_message(&reaction).unwrap();
        assert_eq!(total(false), 3);
        assert_eq!(fresh(false), 3, "nobody is notified about a reaction; one's own email is read");
        assert_eq!(store.count(user, &ListQuery::default()).unwrap(), 4);

        // But a reaction to an email we do not have stays an email, and
        // counts like any other.
        let mut orphan = letter(account, inbox, 10, "Re: Someone else's email");
        orphan.in_reply_to = Some("nowhere@example.test".into());
        orphan.react = Some("🎉".into());
        store.upsert_message(&orphan).unwrap();
        assert_eq!(total(false), 4);
        assert_eq!(store.count(user, &ListQuery::default()).unwrap(), 5);
    }
}

impl Store {
    /// Determines the kind of stored emails: from a person, a newsletter or
    /// a notification. Returns for how many it turned out not "from a person".
    ///
    /// Headers are read from disk; for an email whose body is not downloaded yet, the kind
    /// is taken from what is known about it anyway: the addresses and the unsubscribe.
    pub fn sort_kinds(&self) -> Result<usize> {
        type Row = (i64, Option<String>, String, String, bool, String);
        let rows: Vec<Row> = self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, body_path, from_addr, reply_to_addr, list_unsubscribe IS NOT NULL, kind FROM messages",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?))
            })?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })?;

        let mut changed = 0;
        for (id, path, from, reply_to, unsubscribe, was) in rows {
            // The database lock is not held while reading a file: there are thousands of emails.
            let kind = match path.as_deref().and_then(read_head) {
                Some(head) => crate::kind::of_headers(&crate::imap::sync::unfolded_headers(&head), &from, &reply_to),
                None => crate::kind::of_fields(&from, &reply_to, unsubscribe),
            };
            if kind.as_str() == was {
                continue;
            }
            self.with_conn(|conn| {
                conn.execute("UPDATE messages SET kind = ?1 WHERE id = ?2", params![kind.as_str(), id])?;
                Ok(())
            })?;
            changed += 1;
        }
        Ok(changed)
    }

    /// Rereads from emails on disk what earlier versions parsed
    /// wrongly: authenticity verdicts (taken from the first header that came along,
    /// including a forged one) and the unsubscribe address (lost entirely).
    ///
    /// Returns for how many emails something changed. Emails without a body on
    /// disk are skipped: they will be parsed correctly when downloaded.
    pub fn recheck_headers(&self) -> Result<usize> {
        type Row = (i64, String, Option<String>, Option<String>, Option<String>, Option<String>, String);
        let rows: Vec<Row> = self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT m.id, m.body_path, m.spf_result, m.dkim_result, m.dmarc_result,
                        m.list_unsubscribe, a.imap_host
                 FROM messages m
                 JOIN accounts a ON a.id = m.account_id
                 WHERE m.body_path IS NOT NULL",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            })?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })?;

        let mut changed = 0;
        for (id, path, spf, dkim, dmarc, unsubscribe, imap_host) in rows {
            // The database lock is not held while reading a file: there are thousands of emails. And
            // we read only the beginning: the headers lie there, and lifting the body with
            // attachments for them is pointless.
            let Some(head) = read_head(&path) else {
                continue;
            };
            let auth = crate::imap::sync::trusted_auth_results(&head, &imap_host);
            let fresh_unsubscribe = crate::imap::sync::list_unsubscribe(&head);

            if (auth.spf.as_ref(), auth.dkim.as_ref(), auth.dmarc.as_ref(), fresh_unsubscribe.as_ref())
                == (spf.as_ref(), dkim.as_ref(), dmarc.as_ref(), unsubscribe.as_ref())
            {
                continue;
            }

            self.with_conn(|conn| {
                conn.execute(
                    "UPDATE messages
                     SET spf_result = ?1, dkim_result = ?2, dmarc_result = ?3, list_unsubscribe = ?4
                     WHERE id = ?5",
                    params![auth.spf, auth.dkim, auth.dmarc, fresh_unsubscribe, id],
                )?;
                Ok(())
            })?;
            changed += 1;
        }

        Ok(changed)
    }
}

/// The beginning of an email file: as much as the headers take, with a margin.
pub(crate) fn read_head(path: &str) -> Option<Vec<u8>> {
    use std::io::Read;

    let mut head = Vec::with_capacity(16 * 1024);
    std::fs::File::open(path)
        .ok()?
        .take(128 * 1024)
        .read_to_end(&mut head)
        .ok()?;
    Some(head)
}

impl Store {
    /// The mailbox's mail server name.
    pub fn imap_host(&self, account_id: i64) -> Result<String> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT imap_host FROM accounts WHERE id = ?1",
                    params![account_id],
                    |row| row.get(0),
                )
                .optional()?
                .unwrap_or_default())
        })
    }
}

impl Store {
    /// An email's Message-ID header, so that a reply to it lands in the same
    /// conversation.
    pub fn message_id_of(&self, id: i64) -> Result<Option<String>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT message_id FROM messages WHERE id = ?1",
                    params![id],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()?
                .flatten())
        })
    }
}
