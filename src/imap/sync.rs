// SPDX-License-Identifier: AGPL-3.0-only
//! Sync: we reconcile a folder with the server and put emails into the index.
//!
//! The reconciliation works with sets, not "from the last number up":
//!   * what is no longer on the server, we remove locally,
//!   * what we do not have, we fetch,
//!   * for what both have, we catch up the flags: an email read on
//!     the phone must become read here too.
//!
//! Sync used to go from the highest known UID. That broke
//! twice: an email whose number turned out lower than an already known one was never
//! fetched, and the flags of long-stored emails were never updated at all.
//!
//! Emails are read with BODY.PEEK: the server must not set "read"
//! because we built an index.

use std::collections::HashSet;
use std::path::Path;

use anyhow::{Context, Result};
use futures::StreamExt;
use mail_parser::{Message, MessageParser, MimeHeaders};

use super::{ImapConnection, MailboxState};
use crate::store::Store;
use crate::store::messages::NewMessage;
use crate::store::models::Flags;

/// How many emails we fetch in one round. Between rounds the mailbox connection
/// is given to others: a person who pressed "archive" in the middle of the first load
/// of a big mailbox must not wait for it to end.
pub const BATCH: usize = 200;

/// For how many of the latest emails we reread flags if the server keeps no
/// change counter. Going through the whole folder on every pass is not allowed: on
/// a big mailbox that is megabytes of answer for a couple of changed flags.
const FLAG_WINDOW: u32 = 500;

/// The result of a pass over one folder.
#[derive(Debug, Default, Clone)]
pub struct SyncReport {
    pub fetched: usize,
    pub errors: usize,
    /// The sender addresses of fetched emails whose authenticity
    /// is confirmed. The server fetches site icons by them.
    pub senders: Vec<String>,
}

/// What the folder reconciliation showed.
#[derive(Debug, Default)]
pub struct Scan {
    /// The ids of emails that are on the server and that we do not have.
    pub missing: Vec<u32>,
    /// How many records were removed: these emails are no longer on the server.
    pub gone: usize,
    /// For how many emails the flags or labels changed.
    pub reflagged: usize,
    /// The folder's UIDNEXT at the time of reconciliation. It is remembered when `missing`
    /// are fetched entirely; see `settle`.
    pub uid_next: Option<u32>,
}

/// One email's flags, as the server gave them.
#[derive(Debug, Clone)]
pub struct FlagRow {
    pub uid: u32,
    pub flags: Flags,
    pub keywords: Vec<String>,
}

/// Reconciles a folder with the server.
///
/// The usual case, "nothing changed", costs one SELECT command:
/// the number of emails, the next id and the change counter show that
/// there is nothing to go through.
///
/// Our folder id is learned along the way: the folder record is created by its
/// state (uid_validity), and that is known only after opening. So
/// the caller passes not an id but a way to get it.
pub async fn scan_folder(
    conn: &mut ImapConnection,
    store: &Store,
    folder_path: &str,
    folder_of: &(dyn Fn(&MailboxState) -> Result<i64> + Send + Sync),
) -> Result<(i64, Scan)> {
    let state = conn.select(folder_path).await?;
    let folder_id = folder_of(&state)?;
    let (known_next, known_modseq) = store.folder_marks(folder_id)?;
    let local_count = store.count_messages(folder_id)?;

    // The same next id and the same number of emails means the set is the same:
    // an email cannot be added without moving the id, and since nothing was added
    // and the number matches, nothing was removed either.
    let same_set = state.uid_next.is_some()
        && known_next == state.uid_next.map(i64::from)
        && local_count == i64::from(state.exists);
    let same_flags = state.highest_modseq.is_some()
        && known_modseq == state.highest_modseq.map(|m| m as i64);

    let mut scan = Scan {
        uid_next: state.uid_next,
        ..Scan::default()
    };

    if same_set && same_flags {
        return Ok((folder_id, scan));
    }

    if !same_set {
        if state.exists == 0 {
            // The server itself said the folder is empty: that is not a request failure.
            scan.gone = store.forget_folder_messages(folder_id)?;
        } else {
            // We could not ask: we leave with an error without touching anything:
            // a list cleaned by a connection error is worse than a list with an extra
            // email.
            let live = conn.uid_list().await?;
            scan.gone = store.forget_missing(folder_id, &live)?;

            let known: HashSet<u32> = store.uids_in_folder(folder_id)?;
            scan.missing = live.into_iter().filter(|uid| !known.contains(uid)).collect();
            scan.missing.sort_unstable();
        }
    }

    if !same_flags && store.count_messages(folder_id)? > 0 {
        scan.reflagged = refresh_flags(conn, store, folder_id, &state, known_modseq).await?;
    }
    // The change counter is remembered at once: the flags are already ours. A change
    // that happened between SELECT and the fetch will come again: that is not a problem.
    store.set_folder_modseq(folder_id, state.highest_modseq)?;

    if scan.gone > 0 {
        tracing::info!("{folder_path}: vanished emails removed: {}", scan.gone);
    }
    if scan.reflagged > 0 {
        tracing::debug!("{folder_path}: flags updated on {} emails", scan.reflagged);
    }

    if scan.missing.is_empty() {
        settle(store, folder_id, scan.uid_next)?;
    }

    Ok((folder_id, scan))
}

/// Remembers that the folder is reconciled up to this UIDNEXT, and recomputes its
/// counters. Called when everything missing has been fetched: otherwise the next
/// pass would decide there is nothing left to download.
pub fn settle(store: &Store, folder_id: i64, uid_next: Option<u32>) -> Result<()> {
    store.set_folder_uid_next(folder_id, uid_next)?;
    store.refresh_folder_counts(folder_id)?;
    Ok(())
}

/// Catches up the flags of emails we already have.
async fn refresh_flags(
    conn: &mut ImapConnection,
    store: &Store,
    folder_id: i64,
    state: &MailboxState,
    known_modseq: Option<i64>,
) -> Result<usize> {
    let rows = match (state.highest_modseq, known_modseq) {
        // The server keeps a counter, and we remember the previous value: we ask
        // only for what changed since then.
        (Some(_), Some(known)) => fetch_flags(conn, "1:*", Some(known as u64)).await?,
        // There is a counter but no previous value: the first time we reread
        // the whole folder: the index may have drifted from the server over months.
        (Some(_), None) => fetch_flags(conn, "1:*", None).await?,
        // No counter: we make do with the latest emails: they are
        // worked with most often.
        (None, _) => {
            let top = store.max_uid(folder_id)?;
            let low = top.saturating_sub(FLAG_WINDOW).max(1);
            fetch_flags(conn, &format!("{low}:*"), None).await?
        }
    };

    store.apply_flags(folder_id, &rows)
}

/// The flags of the open folder's emails. `changed_since` means only those changed
/// after this counter value.
async fn fetch_flags(
    conn: &mut ImapConnection,
    set: &str,
    changed_since: Option<u64>,
) -> Result<Vec<FlagRow>> {
    let query = match changed_since {
        Some(modseq) => format!("(UID FLAGS) (CHANGEDSINCE {modseq})"),
        None => "(UID FLAGS)".to_string(),
    };

    let mut stream = conn
        .session_mut()
        .uid_fetch(set, &query)
        .await
        .context("cannot get the email flags")?;

    let mut rows = Vec::new();
    while let Some(item) = stream.next().await {
        let fetch = item.context("a broken answer while reading flags")?;
        let Some(uid) = fetch.uid else { continue };
        let (flags, keywords) = split_flags(fetch.flags());
        rows.push(FlagRow { uid, flags, keywords });
    }

    Ok(rows)
}

/// Fetches emails by id and puts them into the index.
///
/// The folder must be open. No more than `BATCH` ids at a time: that way
/// the caller gives the connection to others between rounds.
pub async fn fetch_messages(
    conn: &mut ImapConnection,
    store: &Store,
    data_dir: &Path,
    account_id: i64,
    folder_id: i64,
    uids: &[u32],
) -> Result<SyncReport> {
    let mut report = SyncReport::default();
    if uids.is_empty() {
        return Ok(report);
    }

    // The mailbox server's name: it decides whose authenticity verdicts to trust.
    let imap_host = store.imap_host(account_id).unwrap_or_default();

    // BODY.PEEK[] instead of BODY[] is essential. A plain BODY[] marks
    // the email read, and building the index would have "read" the whole mailbox.
    let query = "(UID FLAGS INTERNALDATE RFC822.SIZE BODY.PEEK[])";
    let set = compact_set(uids);

    let mut stream = conn
        .session_mut()
        .uid_fetch(&set, query)
        .await
        .with_context(|| format!("cannot fetch the emails {set}"))?;

    // Each email is written as soon as it arrives: keeping the whole batch in memory
    // is not allowed: two hundred emails with attachments are gigabytes.
    while let Some(item) = stream.next().await {
        let fetch = match item {
            Ok(f) => f,
            Err(e) => {
                tracing::warn!("broken response while fetching {set}: {e}");
                report.errors += 1;
                continue;
            }
        };

        let Some(uid) = fetch.uid else { continue };

        // Flags are parsed by variant, not by their text form: system ones
        // have a single form, while user labels come as a separate
        // variant, and it is exactly those we need as labels.
        let (flags, keywords) = split_flags(fetch.flags());
        let size = fetch.size.unwrap_or(0) as i64;
        let internal_date = fetch
            .internal_date()
            .map(|d| d.timestamp())
            .unwrap_or_else(|| chrono::Utc::now().timestamp());

        let Some(raw) = fetch.body() else {
            report.errors += 1;
            continue;
        };

        // A warm-up service email is not shown to the person: it does not go into the index
        // and triggers no notifications. Warm-up itself will process it and remove it from the server;
        // see `warmup::handle_incoming`.
        if crate::warmup::is_ours(store, account_id, raw) {
            continue;
        }

        let msg = build_message(
            account_id, folder_id, uid, flags, keywords, size, internal_date, raw, &imap_host,
        );

        let id = match store.upsert_message(&msg) {
            Ok(id) => {
                report.fetched += 1;
                // An icon is needed only for a verified sender: for the others
                // it is not shown, and there is no point fetching it.
                if msg.dkim_result.as_deref() == Some("pass") || msg.dmarc_result.as_deref() == Some("pass") {
                    report.senders.push(msg.from_addr.clone());
                }
                id
            }
            Err(e) => {
                tracing::warn!("email uid {uid} not saved: {e:#}");
                report.errors += 1;
                continue;
            }
        };

        // The sender address remembers itself. An address book that has to be
        // filled in by hand stays empty for everyone.
        store
            .remember_incoming(account_id, &msg.from_addr, &msg.from_name)
            .ok();

        // The body goes to disk. This is exactly what makes opening an email instant:
        // a click only has to read a file, not bring up a TLS session to the server.
        if let Err(e) = cache_body(store, data_dir, account_id, folder_id, uid, id, raw) {
            tracing::warn!("body of email uid {uid} not saved: {e:#}");
        }
    }

    Ok(report)
}

/// An id set in a form IMAP understands: consecutive ones collapse into
/// ranges: `3:7,12,15:16`. The ids come in ascending order.
fn compact_set(uids: &[u32]) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut iter = uids.iter().copied();
    let Some(mut start) = iter.next() else {
        return String::new();
    };
    let mut end = start;

    let flush = |start: u32, end: u32, parts: &mut Vec<String>| {
        if start == end {
            parts.push(start.to_string());
        } else {
            parts.push(format!("{start}:{end}"));
        }
    };

    for uid in iter {
        if uid == end + 1 {
            end = uid;
        } else {
            flush(start, end, &mut parts);
            start = uid;
            end = uid;
        }
    }
    flush(start, end, &mut parts);

    parts.join(",")
}

/// Puts a raw email on disk and remembers the path.
fn cache_body(
    store: &Store,
    data_dir: &Path,
    account_id: i64,
    folder_id: i64,
    uid: u32,
    message_id: i64,
    raw: &[u8],
) -> Result<()> {
    // The folder is mandatory in the path: a UID is unique only within it, and without
    // this email No. 11 from "Sent" overwrote email No. 11 from
    // "Inbox": an open email showed someone else's content.
    let dir = crate::mailview::body_dir(data_dir, account_id, folder_id);
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("cannot create the folder for email bodies: {}", dir.display()))?;

    let path = dir.join(format!("{uid}.eml"));
    std::fs::write(&path, raw).with_context(|| format!("cannot write {}", path.display()))?;
    store.set_body_path(message_id, &path.to_string_lossy())?;
    Ok(())
}

/// Splits an email's flags into system and user ones.
///
/// System ones become a bit mask, user ones stay strings:
/// labels live under them, and inventing a place in the mask for them is not possible: their set
/// is not known in advance.
fn split_flags<'a>(
    flags: impl Iterator<Item = async_imap::types::Flag<'a>>,
) -> (Flags, Vec<String>) {
    use async_imap::types::Flag as F;

    let mut mask = Flags(Flags::NONE);
    let mut keywords = Vec::new();

    for flag in flags {
        let bit = match flag {
            F::Seen => Flags::SEEN,
            F::Answered => Flags::ANSWERED,
            F::Flagged => Flags::FLAGGED,
            F::Draft => Flags::DRAFT,
            F::Deleted => Flags::DELETED,
            // "Recent" is a property of the session, not of the email: the server sets
            // it for the first one who looked into the folder. There is no point storing it, and during
            // flag reconciliation it would look like an eternal "change".
            F::Recent | F::MayCreate => continue,
            F::Custom(name) => {
                let name = name.trim();
                // `$Forwarded` is a flag, not a label: it has its own bit.
                if name.eq_ignore_ascii_case("$forwarded") {
                    mask.0 |= Flags::FORWARDED;
                } else if !name.is_empty() {
                    keywords.push(name.to_string());
                }
                continue;
            }
        };
        mask.0 |= bit;
    }

    (mask, keywords)
}

/// Parses a raw email into an index record.
///
/// A record is always produced. An email that could not be parsed goes in as
/// a stub: otherwise reconciliation would find it "missing" on every pass and
/// download it again, while the person would never learn that it is in the mailbox.
#[allow(clippy::too_many_arguments)]
fn build_message(
    account_id: i64,
    folder_id: i64,
    uid: u32,
    flags: Flags,
    keywords: Vec<String>,
    size: i64,
    received_at: i64,
    raw: &[u8],
    imap_host: &str,
) -> NewMessage {
    if let Some(msg) = parse_message(
        account_id,
        folder_id,
        uid,
        flags,
        keywords.clone(),
        size,
        received_at,
        raw,
        imap_host,
    ) {
        return msg;
    }

    tracing::warn!("email uid {uid} not parsed, storing a placeholder");
    NewMessage {
        account_id,
        folder_id,
        uid,
        received_at,
        size,
        flags: flags.0,
        keywords,
        preview: make_preview(&String::from_utf8_lossy(raw), 200),
        ..NewMessage::default()
    }
}

#[allow(clippy::too_many_arguments)]
fn parse_message(
    account_id: i64,
    folder_id: i64,
    uid: u32,
    flags: Flags,
    keywords: Vec<String>,
    size: i64,
    received_at: i64,
    raw: &[u8],
    imap_host: &str,
) -> Option<NewMessage> {
    let parsed: Message<'_> = MessageParser::default().parse(raw)?;

    let subject = parsed.subject().unwrap_or_default().to_string();

    let (from_name, from_addr) = parsed
        .from()
        .and_then(|list| list.first())
        .map(|addr| {
            (
                addr.name().unwrap_or_default().to_string(),
                addr.address().unwrap_or_default().to_lowercase(),
            )
        })
        .unwrap_or_default();

    let reply_to_addr = parsed
        .reply_to()
        .and_then(|list| list.first())
        .and_then(|a| a.address())
        .unwrap_or_default()
        .to_lowercase();

    let collect = |list: Option<&mail_parser::Address<'_>>| -> Vec<String> {
        list.map(|l| {
            l.iter()
                .filter_map(|a| a.address().map(|s| s.to_lowercase()))
                .collect()
        })
        .unwrap_or_default()
    };

    let to_addrs = collect(parsed.to());
    let cc_addrs = collect(parsed.cc());

    // The email text for search and for the preview line. If the email is only
    // HTML, we take its text extract, otherwise newsletters become unfindable.
    let body_text = parsed
        .body_text(0)
        .map(|s| s.into_owned())
        .or_else(|| parsed.body_html(0).map(|html| strip_html(&html)))
        .unwrap_or_default();

    let preview = make_preview(&body_text, 200);

    let mut attachment_names = Vec::new();
    for attachment in parsed.attachments() {
        if let Some(name) = attachment.attachment_name() {
            attachment_names.push(name.to_string());
        }
    }

    // A meeting invitation is parsed at once: the "Today" screen shows
    // the nearest meetings, and opening hundreds of emails from disk for that on
    // every page view is not allowed.
    let invite = crate::mailview::calendar_part(raw).and_then(|ics| crate::ics::parse(&ics));

    let auth = trusted_auth_results(raw, imap_host);

    // The email kind, for the inbox tabs. It is computed right here, once: when
    // the list is shown, the email headers are no longer at hand.
    let kind = crate::kind::of_headers(&unfolded_headers(raw), &from_addr, &reply_to_addr);

    Some(NewMessage {
        account_id,
        folder_id,
        uid,
        message_id: parsed.message_id().map(|s| s.to_string()),
        in_reply_to: parsed
            .in_reply_to()
            .as_text_list()
            .and_then(|list| list.first().map(|s| s.to_string())),
        refs: parsed
            .references()
            .as_text_list()
            .map(|list| list.join(" ")),
        subject,
        from_name,
        from_addr,
        reply_to_addr,
        to_addrs,
        cc_addrs,
        sent_at: parsed.date().map(|d| d.to_timestamp()),
        received_at,
        size,
        flags: flags.0,
        keywords,
        has_attachments: !attachment_names.is_empty(),
        preview,
        spf_result: auth.spf,
        dkim_result: auth.dkim,
        dmarc_result: auth.dmarc,
        // As raw text, from the email lines themselves. The parser considers this
        // header an address list and does not give it as text: because of that
        // "unsubscribe" did not appear for a single newsletter.
        list_unsubscribe: list_unsubscribe(raw),
        kind,
        // The file list right away: the list row will show them as chips without
        // opening the email from disk.
        files: Some(crate::mailview::listed_files_json(raw)),
        react: crate::mailview::reaction_of(raw),
        search_body: body_text,
        attachment_names,
        // A cancelled meeting is not counted as an invitation: showing it in
        // upcoming plans means inviting the person where they are no longer invited.
        has_calendar: invite.is_some(),
        event_at: invite
            .as_ref()
            .filter(|inv| !inv.cancelled())
            .and_then(|inv| inv.starts_at),
    })
}

#[derive(Debug, Default, PartialEq)]
pub struct AuthResults {
    pub spf: Option<String>,
    pub dkim: Option<String>,
    pub dmarc: Option<String>,
}

/// Authenticity check verdicts: only those that can be trusted.
///
/// The `Authentication-Results` header can be added by anyone, including
/// the sender: "dkim=pass" in a fraudster's email is common.
/// Only what was set by the server that accepted the email for us can be trusted.
///
/// Our own server is recognised by the top `Received` line: it is added by whoever
/// puts the email into the mailbox, and the sender cannot forge it: everything
/// they sent lies below. The name after the word "by" in it is the name of our
/// server; a verdict header is accepted only if it is signed by it.
/// `Received` lines below the top one do not count: the second from the top
/// the sender can already write themselves, together with "verdicts" in its name.
///
/// At big mail services the verdicts are signed with a different name than the one in
/// the top line: for them the names are listed in `provider_ids`.
///
/// Earlier the first header that came along was taken, and the "sender
/// verified" badge could stand on an email nobody had verified.
///
/// One loophole remains: a forgery signed with exactly our
/// server's name. A properly configured server strips such headers itself (the standard
/// requires it), but if there is no checking on the server at all, there is nobody to strip them. From
/// the client's side this cannot be told apart.
pub fn trusted_auth_results(raw: &[u8], imap_host: &str) -> AuthResults {
    let headers = unfolded_headers(raw);

    let own = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("received"))
        .and_then(|(_, value)| by_host(value));
    let known = provider_ids(imap_host);

    for (name, value) in &headers {
        if !name.eq_ignore_ascii_case("authentication-results") {
            continue;
        }
        let (id, verdicts) = value.split_once(';').unwrap_or((value.as_str(), ""));
        // A version number may stand after the name: `mx.example.com 1`.
        let id = id.split_whitespace().next().unwrap_or("").to_ascii_lowercase();
        if id.is_empty() {
            continue;
        }

        let trusted = own.as_deref() == Some(id.as_str())
            || known.iter().any(|suffix| id == *suffix || id.ends_with(&format!(".{suffix}")));
        if trusted {
            let from = headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("from"))
                .and_then(|(_, value)| crate::domain::of_address(value));
            return parse_auth_results(verdicts, from.as_deref());
        }
    }

    AuthResults::default()
}

/// Which name the mailbox's mail service signs verdicts with.
///
/// At big services one server accepts an email and another puts it into the mailbox,
/// and the top `Received` line is named differently than the verdicts. The services
/// themselves strip foreign headers with their name, so their
/// name can be trusted, but only in a mailbox that lives at that service.
fn provider_ids(imap_host: &str) -> &'static [&'static str] {
    let host = imap_host.to_ascii_lowercase();
    let on = |suffix: &str| host == suffix || host.ends_with(&format!(".{suffix}"));

    if on("gmail.com") || on("googlemail.com") {
        &["mx.google.com"]
    } else if on("yandex.ru") || on("yandex.com") || on("yandex.net") || on("ya.ru") {
        &["yandex.net", "yandex.ru"]
    } else if on("mail.ru") {
        &["mail.ru"]
    } else if on("outlook.com") || on("office365.com") || on("outlook.office365.com") {
        &["outlook.com", "microsoft.com"]
    } else {
        &[]
    }
}

/// The newsletter header "how to unsubscribe": a mail address, a link or both.
pub fn list_unsubscribe(raw: &[u8]) -> Option<String> {
    unfolded_headers(raw)
        .into_iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("list-unsubscribe"))
        .map(|(_, value)| value)
        .filter(|value| !value.trim().is_empty())
}

/// The email headers in order, with folded lines joined.
pub(crate) fn unfolded_headers(raw: &[u8]) -> Vec<(String, String)> {
    // Headers end with the first empty line; after that comes the body, and there is no point
    // reading it. We take a margin: service headers can be long.
    let limit = raw.len().min(128 * 1024);
    let text = String::from_utf8_lossy(&raw[..limit]);

    let mut out: Vec<(String, String)> = Vec::new();
    for line in text.lines() {
        if line.is_empty() {
            break;
        }
        if line.starts_with([' ', '\t']) {
            if let Some((_, value)) = out.last_mut() {
                value.push(' ');
                value.push_str(line.trim());
            }
            continue;
        }
        if let Some((name, value)) = line.split_once(':') {
            out.push((name.trim().to_string(), value.trim().to_string()));
        }
    }
    out
}

/// The server name from a `Received` line: what stands after the word "by".
fn by_host(received: &str) -> Option<String> {
    let lower = received.to_ascii_lowercase();
    let rest = match lower.strip_prefix("by ") {
        Some(rest) => rest,
        None => &lower[lower.find(" by ")? + 4..],
    };
    let host = rest
        .split(|c: char| c.is_whitespace() || c == ';' || c == '(')
        .next()?
        .trim_matches(['[', ']', '.']);
    (!host.is_empty()).then(|| host.to_string())
}

/// Pulls the verdicts out of the `Authentication-Results` header.
///
/// The header looks like this:
///   `mx.example.com; spf=pass smtp.mailfrom=...; dkim=pass header.d=...; dmarc=pass`
/// We parse it once at indexing, so that the "signature valid" badge in the interface
/// does not cost a header parse on every email view.
///
/// There is a subtlety with signatures (DKIM): "signature valid" only means that
/// the email was signed by the owner of some domain, and not necessarily the one
/// in the "From" field. A fraudster honestly signs an email with their own domain and
/// writes someone's bank into "From". So we record `pass` only when
/// the signing domain and the sender domain have one owner; a valid signature of a foreign
/// domain is recorded as `foreign` and gives no "verified" badge.
fn parse_auth_results(verdicts: &str, from_domain: Option<&str>) -> AuthResults {
    let mut out = AuthResults::default();
    // An email may have several signatures: its own and the mail service's.
    let mut signatures: Vec<(String, Option<String>)> = Vec::new();

    let clean = strip_comments(&verdicts.to_ascii_lowercase());

    for entry in clean.split(';') {
        let entry = entry.trim();
        let Some((method, rest)) = entry.split_once('=') else {
            continue;
        };
        let result: String = rest.chars().take_while(|c| c.is_ascii_alphabetic()).collect();
        if result.is_empty() {
            continue;
        }

        match method.trim() {
            "spf" => {
                out.spf.get_or_insert(result);
            }
            "dmarc" => {
                out.dmarc.get_or_insert(result);
            }
            "dkim" => {
                let domain = property(rest, "header.d=").or_else(|| {
                    property(rest, "header.i=").map(|id| id.rsplit('@').next().unwrap_or("").to_string())
                });
                signatures.push((result, domain.filter(|d| !d.is_empty())));
            }
            _ => {}
        }
    }

    out.dkim = dkim_verdict(&signatures, from_domain);
    out
}

/// Reduces an email's signatures to one verdict.
fn dkim_verdict(signatures: &[(String, Option<String>)], from_domain: Option<&str>) -> Option<String> {
    let passed: Vec<&Option<String>> = signatures
        .iter()
        .filter(|(result, _)| result == "pass")
        .map(|(_, domain)| domain)
        .collect();

    if !passed.is_empty() {
        let aligned = passed.iter().any(|domain| match (domain, from_domain) {
            (Some(signed), Some(from)) => crate::domain::same_owner(signed, from),
            // The server did not say whose domain signed, or the sender was not
            // parsed: there is nothing to compare with, we take the server's word.
            _ => true,
        });
        return Some(if aligned { "pass" } else { "foreign" }.to_string());
    }

    // There are no valid signatures: a failed one outweighs all other outcomes.
    signatures
        .iter()
        .find(|(result, _)| result == "fail")
        .or(signatures.first())
        .map(|(result, _)| result.clone())
}

/// The value of a property like `header.d=example.com` from one verdict entry.
fn property(entry: &str, key: &str) -> Option<String> {
    let rest = &entry[entry.find(key)? + key.len()..];
    let value: String = rest.chars().take_while(|c| !c.is_whitespace()).collect();
    Some(value.trim_matches(['"', '\'']).to_string())
}

/// Removes comments in brackets: `pass (2048-bit key; unprotected)`.
/// They may contain a semicolon, by which entries are split.
fn strip_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut depth = 0usize;
    for ch in text.chars() {
        match ch {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            c if depth == 0 => out.push(c),
            _ => {}
        }
    }
    out
}

/// The preview line for the email list.
/// We collapse spaces and line breaks: the list has one line, and "\n\n\n"
/// in it looks like a hole.
fn make_preview(text: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(max_chars);
    let mut last_was_space = false;

    for ch in text.chars() {
        if out.chars().count() >= max_chars {
            break;
        }
        if ch.is_whitespace() {
            if !last_was_space && !out.is_empty() {
                out.push(' ');
            }
            last_was_space = true;
        } else {
            out.push(ch);
            last_was_space = false;
        }
    }

    out.trim_end().to_string()
}

/// A rough conversion of HTML to text for the search index.
///
/// Here we deliberately do not try to keep the layout: this is not what is shown
/// to the user but raw material for search. Showing an email goes another way:
/// through a sandbox with ammonia cleaning.
fn strip_html(html: &str) -> String {
    let mut out = String::with_capacity(html.len() / 2);
    let mut inside_tag = false;
    let mut skip_until: Option<&str> = None;

    let lower = html.to_ascii_lowercase();
    let mut idx = 0;
    let bytes = html.as_bytes();

    while idx < bytes.len() {
        // The content of script and style does not get into the text: that is code, not words.
        if let Some(closing) = skip_until {
            if lower[idx..].starts_with(closing) {
                idx += closing.len();
                skip_until = None;
                inside_tag = false;
                continue;
            }
            // We step by whole characters: a one-byte step in the middle of a multi-byte
            // letter in styles crashed the parsing of the whole email.
            idx += html[idx..].chars().next().map_or(1, char::len_utf8);
            continue;
        }

        if lower[idx..].starts_with("<script") {
            skip_until = Some("</script>");
            idx += 7;
            continue;
        }
        if lower[idx..].starts_with("<style") {
            skip_until = Some("</style>");
            idx += 6;
            continue;
        }

        let ch = html[idx..].chars().next().unwrap_or(' ');
        let ch_len = ch.len_utf8();

        match ch {
            '<' => inside_tag = true,
            '>' => {
                inside_tag = false;
                if !out.ends_with(' ') {
                    out.push(' ');
                }
            }
            _ if !inside_tag => out.push(ch),
            _ => {}
        }

        idx += ch_len;
    }

    // The most common entities. Expanding the full table here is pointless:
    // it is enough for search.
    out.replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_collapse_into_ranges() {
        assert_eq!(compact_set(&[]), "");
        assert_eq!(compact_set(&[7]), "7");
        assert_eq!(compact_set(&[3, 4, 5, 6, 7, 12, 15, 16]), "3:7,12,15:16");
        assert_eq!(compact_set(&[1, 3, 5]), "1,3,5");
    }

    #[test]
    fn multibyte_letters_in_styles_do_not_break_parsing() {
        let html = "<html><head><style>/* Kopfzeile für Brief */ p{color:red}</style>\
                    <script>var größe = 'ü';</script></head><body><p>Grüße, Welt</p></body></html>";
        let text = strip_html(html);
        assert!(text.contains("Grüße, Welt"));
        assert!(!text.contains("Kopfzeile"));
        assert!(!text.contains("größe"));
    }

    #[test]
    fn an_unparsed_email_goes_in_as_a_stub() {
        let msg = build_message(1, 2, 3, Flags(Flags::SEEN), vec!["label".into()], 0, 100, b"", "");
        assert_eq!(msg.uid, 3);
        assert_eq!(msg.folder_id, 2);
        assert_eq!(msg.flags, Flags::SEEN);
        assert_eq!(msg.keywords, vec!["label".to_string()]);
    }

    fn mail(headers: &str) -> Vec<u8> {
        format!("{headers}\r\nFrom: a@b.test\r\nSubject: x\r\n\r\nbody").into_bytes()
    }

    #[test]
    fn our_own_servers_verdicts_are_trusted() {
        // This is how an email looks on our own server: delivery, verdicts, receipt from outside.
        let raw = mail(
            "Return-Path: <a@b.test>\r\n\
             Received: from MX1\r\n\tby MX1 with LMTP id abc; Tue, 7 Oct 2026 04:05:00 +0000\r\n\
             Authentication-Results: MX1;\r\n\tdkim=pass (2048-bit key) header.d=b.test\r\n\
             Received: from mail.b.test ([203.0.113.7])\r\n\tby MX1 with esmtps; Tue, 7 Oct 2026 04:05:00 +0000",
        );
        let got = trusted_auth_results(&raw, "mail.fornax.org");
        assert_eq!(got.dkim.as_deref(), Some("pass"));
        assert_eq!(got.spf, None);
    }

    /// This is how Gmail lays out headers: one server accepted the email, another
    /// put it into the mailbox, and the verdicts are signed with the first one's name.
    const GMAIL: &str = "Received: by 2002:a05:6402:1a2b:b0:5c9:1234:5678 with SMTP id x1csp1;\r\n\
        Received: from mail.b.test (mail.b.test. [203.0.113.7])\r\n        by mx.google.com with ESMTPS id q9;\r\n\
        Received-SPF: pass (google.com: domain of a@b.test designates 203.0.113.7)\r\n\
        Authentication-Results: mx.google.com;\r\n       dkim=pass header.i=@b.test;\r\n       spf=pass smtp.mailfrom=a@b.test;\r\n       dmarc=pass header.from=b.test";

    #[test]
    fn a_mail_services_verdicts_are_trusted_in_its_mailbox() {
        let got = trusted_auth_results(&mail(GMAIL), "imap.gmail.com");
        assert_eq!(
            (got.spf.as_deref(), got.dkim.as_deref(), got.dmarc.as_deref()),
            (Some("pass"), Some("pass"), Some("pass"))
        );

        // The same email in a mailbox on our own server: "mx.google.com" here is
        // a foreign name, and there is no reason to trust it.
        assert_eq!(trusted_auth_results(&mail(GMAIL), "mail.fornax.org"), AuthResults::default());
    }

    #[test]
    fn foreign_verdicts_are_not_trusted() {
        // The sender wrote "everything verified" to themselves, and a receipt line
        // from the same name, to look more convincing.
        let raw = mail(
            "Received: from mail.evil.test ([198.51.100.9])\r\n\tby MX1 with esmtp; Tue, 7 Oct 2026 04:05:00 +0000\r\n\
             Authentication-Results: mx.evil.test; spf=pass; dkim=pass; dmarc=pass\r\n\
             Received: from localhost by mx.evil.test with smtp",
        );
        assert_eq!(trusted_auth_results(&raw, "mail.fornax.org"), AuthResults::default());

        // No verdicts at all: no badge either.
        assert_eq!(
            trusted_auth_results(&mail("Received: from a by MX1"), "mail.fornax.org"),
            AuthResults::default()
        );

        // A service name in someone else's tail does not count: `evil-mx.google.com.attacker.test`.
        let raw = mail(
            "Received: by 10.0.0.1 with SMTP id 1;\r\n\
             Authentication-Results: mx.google.com.attacker.test; dkim=pass",
        );
        assert_eq!(trusted_auth_results(&raw, "imap.gmail.com"), AuthResults::default());
    }

    #[test]
    fn the_unsubscribe_header_is_read_from_the_email() {
        let raw = mail(
            "List-Unsubscribe: <mailto:off@news.test?subject=stop>,\r\n <https://news.test/off?id=7>\r\n\
             List-Unsubscribe-Post: List-Unsubscribe=One-Click",
        );
        assert_eq!(
            list_unsubscribe(&raw).as_deref(),
            Some("<mailto:off@news.test?subject=stop>, <https://news.test/off?id=7>")
        );
        assert_eq!(list_unsubscribe(&mail("X-Other: 1")), None);

        // And it ends up in the email record: earlier it was lost during parsing.
        let msg = build_message(1, 2, 3, Flags(0), vec![], 0, 0, &raw, "");
        assert!(msg.list_unsubscribe.is_some());
    }

    #[test]
    fn the_server_name_is_read_from_the_receipt_line() {
        assert_eq!(by_host("from a.test ([1.2.3.4]) by MX1 with esmtps (TLS1.3) id 1").as_deref(), Some("mx1"));
        assert_eq!(by_host("by mx.google.com with ESMTPS id q9;").as_deref(), Some("mx.google.com"));
        assert_eq!(by_host("from nowhere"), None);
    }

    #[test]
    fn verdicts_are_pulled_out_of_the_header() {
        let got = parse_auth_results(
            " spf=pass smtp.mailfrom=a@b.c; dkim=fail header.d=b.c; dmarc=none",
            Some("b.c"),
        );
        assert_eq!(got.spf.as_deref(), Some("pass"));
        assert_eq!(got.dkim.as_deref(), Some("fail"));
        assert_eq!(got.dmarc.as_deref(), Some("none"));
    }

    #[test]
    fn a_signature_by_a_foreign_domain_does_not_confirm_the_sender() {
        // A fraudster signed the email with their own domain and wrote a bank into "From".
        let got = parse_auth_results(
            " dkim=pass (2048-bit key; unprotected) header.d=evil.test header.i=@evil.test",
            Some("bank.test"),
        );
        assert_eq!(got.dkim.as_deref(), Some("foreign"));

        // A signature by a subdomain of the same owner is one's own.
        let got = parse_auth_results(" dkim=pass header.d=mail.bank.test", Some("bank.test"));
        assert_eq!(got.dkim.as_deref(), Some("pass"));

        // Two signatures: the mail service's and one's own. One's own is enough.
        let got = parse_auth_results(
            " dkim=pass header.d=mcsv.test; dkim=pass header.i=@news.bank.test",
            Some("bank.test"),
        );
        assert_eq!(got.dkim.as_deref(), Some("pass"));

        // No valid ones, one failed: a failure outweighs "no signature".
        let got = parse_auth_results(" dkim=none; dkim=fail header.d=bank.test", Some("bank.test"));
        assert_eq!(got.dkim.as_deref(), Some("fail"));
    }

    #[test]
    fn on_our_server_a_valid_signature_of_ones_own_domain_gives_the_badge() {
        let raw = b"Received: from MX1\r\n\tby MX1 with LMTP id 1;\r\n\
            Authentication-Results: MX1;\r\n\tdkim=pass (2048-bit key; unprotected) header.d=github.com header.i=@github.com header.b=\"abc\"\r\n\
            Received: from out.github.com by MX1 with esmtps;\r\n\
            From: \"GitHub\" <notifications@github.com>\r\nSubject: x\r\n\r\nbody";
        assert_eq!(trusted_auth_results(raw, "mail.fornax.org").dkim.as_deref(), Some("pass"));
    }
}
