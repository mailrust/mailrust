// SPDX-License-Identifier: LicenseRef-mailrust-EE
//! Mailbox warm-up: our own network instead of a bought one.
//!
//! The point of warm-up is not the emails but what happens to them on the other
//! side: they are read, replied to and, most importantly, taken out of spam.
//! The spam filter learns from these actions, and the domain gradually stops
//! being considered suspicious.
//!
//! Usually access to someone else's network of mailboxes is bought for this. We have our own network,
//! on our own server: emails travel between our own domains, and nothing gets into
//! other people's hands.
//!
//! Processed warm-up emails are deleted. Otherwise in a month the mailbox would hold
//! a thousand service emails, and the mail would be unusable. For the same
//! reason the person does not see them at all: they do not get into the email list and
//! do not trigger notifications (`is_ours`: sync asks it about
//! every new email).
//!
//! What warm-up between one's own mailboxes does NOT give. The emails do not leave the server, and
//! only our own spam filter sees them. It learns, and along the way it becomes
//! visible whether the domain's emails fall into spam even with one's own: that is a check of
//! the domain records and the signature. Reputation with Gmail and other external services cannot
//! be earned this way: it grows only from correspondence with their users.

use anyhow::Result;
use chrono::Timelike;

use crate::crypto::MasterKey;
use crate::imap::pool::ImapPool;
use crate::store::Store;
use crate::store::models::FolderRole;
use crate::store::users::Account;

/// The header by which a warm-up email is recognised on the other side.
pub const HEADER: &str = "X-Mailrust-Warmup";

/// Subjects and texts. Different on purpose: the spam filter would remember a hundred identical emails
/// between one's own mailboxes as a template, and they would be useless.
const SUBJECTS: [&str; 8] = [
    "A question about the documents",
    "Clarifying the deadlines",
    "Agreeing on the edits",
    "Weekly report",
    "Project notes",
    "Plans for next week",
    "A small clarification",
    "About the meeting",
];

const BODIES: [&str; 6] = [
    "Hi! I looked through the materials, everything is clear overall, no questions.\n\nLet me know if anything changes.",
    "Good afternoon. Sending this for approval, I expect an answer this week.\n\nThank you.",
    "Hi. The deadlines still stand, we will finish by Friday.\n\nTalk soon.",
    "Hello! Attaching a short summary of the meeting, there are only a few points.\n\nHave a good day.",
    "Hi! I made the edits, take a look when you can.\n\nIf all is well, we close the task.",
    "Good afternoon. Could you please clarify the last point? The rest is agreed.",
];

/// Replies to warm-up emails. A reply is the strongest signal for
/// the spam filter: nobody replies to spam.
const REPLIES: [&str; 4] = [
    "Thanks, got it. I will look today.",
    "Noted, all clear.",
    "Yes, that is right. Let us proceed.",
    "Good, thanks for the clarification.",
];

/// A choice without randomness: the same number gives the same text.
/// Randomness is not needed here, and reproducibility helps when reading
/// the logs.
fn pick<'a>(list: &[&'a str], seed: u64) -> &'a str {
    list[(seed.wrapping_mul(2654435761) as usize) % list.len()]
}

/// The hours when the correspondence goes: from eight in the morning to ten in the evening.
/// Emails leaving in a neat row at four in the morning look like what they
/// are: a robot.
const DAY_STARTS: i64 = 8 * 60;
const DAY_LASTS: i64 = 14 * 60;

/// How many emails of the daily quota are due by this minute of the day.
///
/// The quota is spread over the day: earlier all of it left in a row right after
/// midnight: twenty emails in twenty minutes, in one volley.
fn due_by(quota: i64, minute_of_day: i64) -> i64 {
    let passed = (minute_of_day - DAY_STARTS).clamp(0, DAY_LASTS);
    (quota * passed + DAY_LASTS - 1) / DAY_LASTS
}

/// Sends the next warm-up email.
///
/// The pair is chosen so that a mailbox does not write to itself and the load
/// is spread: the sender is the one that has sent the least today
/// relative to its quota.
pub async fn pass(store: &Store, key: &MasterKey) -> Result<usize> {
    let warming = store.warming_accounts()?;
    if warming.len() < 2 {
        // A single mailbox has nobody to warm up with: emails to oneself do not build
        // reputation, and the spam filter would not even see them.
        return Ok(0);
    }

    let now = crate::when::Local::now();
    let minute_of_day = now.hour() as i64 * 60 + now.minute() as i64;

    let accounts = store.all_accounts()?;
    let mut sent = 0usize;

    for warm in &warming {
        let already = store.warmup_sent_today(warm.account_id)?;
        if already >= due_by(warm.today_quota(), minute_of_day) {
            continue;
        }

        let Some(from) = accounts.iter().find(|a| a.id == warm.account_id) else {
            continue;
        };

        // The recipient is another warming mailbox. We go round in a circle based on
        // the number already sent: that way pairs do not repeat in a row.
        let others: Vec<&Warm> = warming
            .iter()
            .filter(|w| w.account_id != warm.account_id)
            .collect();
        if others.is_empty() {
            continue;
        }
        let target = others[(already as usize) % others.len()];

        let Some(to) = accounts.iter().find(|a| a.id == target.account_id) else {
            continue;
        };

        if let Err(e) = send_one(store, key, from, to, already).await {
            tracing::debug!("warm-up {} → {}: {e:#}", from.email, to.email);
            continue;
        }

        sent += 1;
        // Per pass we send one email from each mailbox: warm-up is an
        // even background, not a volley.
    }

    Ok(sent)
}

type Warm = crate::store::warmup::Warmup;

async fn send_one(store: &Store, key: &MasterKey, from: &Account, to: &Account, seed: i64) -> Result<()> {
    let token = format!("{:x}", uuid::Uuid::new_v4().as_u128());
    let seed = seed.unsigned_abs() ^ (from.id as u64) << 8;

    let subject = pick(&SUBJECTS, seed);
    let body = pick(&BODIES, seed >> 3);

    let raw = crate::smtp::build_tagged(
        &crate::smtp::Outgoing {
            from_name: from.label.clone(),
            from_addr: from.email.clone(),
            to: vec![to.email.clone()],
            subject: subject.to_string(),
            text: body.to_string(),
            ..Default::default()
        },
        HEADER,
        &token,
    )?;

    let config = crate::mailops::smtp_config(store, key, from)?;

    anyhow::ensure!(crate::hosting::may_send(store, from.id), "the mailbox used up its emails for today");
    // The log entry comes before sending: the email may arrive faster than
    // we return from this function, and the other side must recognise it.
    store.log_warmup(from.id, to.id, &token)?;
    crate::smtp::send_raw(&config, &from.email, &[to.email.clone()], &raw).await?;
    crate::hosting::spent(store, from.id, 1);

    tracing::debug!("warm-up: {} → {}", from.email, to.email);
    Ok(())
}

/// A warm-up email's token: from the header `X-Mailrust-Warmup: mailrust <token> [re]`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Tag {
    token: String,
    /// This is a reply to a warm-up email, not the email itself.
    reply: bool,
}

/// Gets the token out of a raw email. We look only at the headers.
fn tag_of(raw: &[u8]) -> Option<Tag> {
    let head_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .or_else(|| raw.windows(2).position(|w| w == b"\n\n"))
        .unwrap_or(raw.len());
    let head = String::from_utf8_lossy(&raw[..head_end]);
    let wanted = format!("{}:", HEADER.to_ascii_lowercase());

    let line = head
        .lines()
        .find(|line| line.to_ascii_lowercase().starts_with(&wanted))?;
    let mut words = line[wanted.len()..].split_whitespace();

    if words.next()? != "mailrust" {
        return None;
    }
    let token = words.next()?.to_string();
    let reply = words.next() == Some("re");

    Some(Tag { token, reply })
}

/// Whether this is our warm-up email that arrived in this mailbox.
///
/// Sync asks this about every new email: one's own does not get into the
/// list. The decision is made not by the header but by the log entry: anyone can set the header,
/// and the person must see a foreign email with it.
pub fn is_ours(store: &Store, account_id: i64, raw: &[u8]) -> bool {
    let Some(tag) = tag_of(raw) else {
        return false;
    };

    match store.warmup_letter(&tag.token) {
        // A reply comes to the one who wrote; an email comes to the one written to.
        Ok(Some(letter)) if tag.reply => letter.from_account == account_id,
        Ok(Some(letter)) => letter.to_account == account_id,
        _ => false,
    }
}

/// We reply to every third email: live people do not reply to everything.
fn wants_reply(token: &str) -> bool {
    token.bytes().map(u64::from).sum::<u64>() % 3 == 0
}

/// Processes arrived warm-up emails.
///
/// This is where all the work happens: the email is marked read, taken out
/// of spam if needed, sometimes gets a reply, and is deleted
/// so as not to clutter the mailbox.
pub async fn handle_incoming(store: &Store, key: &MasterKey, pool: &ImapPool) -> Result<usize> {
    // Whom we process: warming mailboxes and those between which emails travelled
    // recently: warm-up may have been turned off while emails are still on the way.
    let recently = chrono::Utc::now().timestamp() - 3 * 86_400;
    let mut ids: Vec<i64> = store.warming_accounts()?.iter().map(|w| w.account_id).collect();
    ids.extend(store.warmup_participants(recently)?);
    ids.sort_unstable();
    ids.dedup();

    if ids.is_empty() {
        return Ok(0);
    }

    let accounts = store.all_accounts()?;
    let mut handled = 0usize;

    for account in accounts.iter().filter(|a| ids.contains(&a.id)) {
        let config = crate::mailops::imap_config(store, key, account)?;
        let mut session = pool.acquire(account.id).await;
        let folders = store.list_folders(account.id)?;

        let inbox = folders
            .iter()
            .find(|f| f.role == Some(FolderRole::Inbox))
            .map(|f| f.path.clone())
            .unwrap_or_else(|| "INBOX".into());

        // Spam first: what got there matters more than what arrived normally:
        // that is exactly where the email must be taken out from.
        for role in [FolderRole::Junk, FolderRole::Inbox] {
            let Some(folder) = folders.iter().find(|f| f.role == Some(role)) else {
                continue;
            };
            let in_spam = role == FolderRole::Junk;

            let found = match session
                .search(&config, &folder.path, &format!("HEADER {HEADER} mailrust"))
                .await
            {
                Ok(list) => list,
                Err(e) => {
                    tracing::debug!("warm-up: search in {} failed: {e:#}", folder.path);
                    continue;
                }
            };

            let mut ours = Vec::new();

            for uid in found {
                let Ok(Some(raw)) = session.fetch_raw(&config, &folder.path, uid).await else {
                    continue;
                };
                // A foreign email with our header is not touched: it is ordinary,
                // and the person will see it in the list.
                if !is_ours(store, account.id, &raw) {
                    continue;
                }
                let Some(tag) = tag_of(&raw) else { continue };

                if in_spam {
                    // Teaching the filter: an email taken out of spam is the strongest
                    // signal that can be given to it at all.
                    learn_not_spam(raw.clone()).await;
                }

                let fresh = !tag.reply
                    && store
                        .warmup_letter(&tag.token)?
                        .is_some_and(|letter| !letter.handled);

                if fresh {
                    store.mark_warmup_handled(&tag.token, in_spam)?;
                    handled += 1;

                    if wants_reply(&tag.token) {
                        match reply(store, key, account, &raw, &tag.token).await {
                            Ok(()) => store.mark_warmup_replied(&tag.token)?,
                            Err(e) => tracing::debug!("warm-up: reply from {} not sent: {e:#}", account.email),
                        }
                    }
                }

                ours.push(uid);
            }

            if ours.is_empty() {
                continue;
            }

            if in_spam {
                // We take it out of spam for real, by moving: on many
                // servers the move out of this folder is itself a lesson for the filter.
                // In the inbox the email will wait for the next round of this cycle.
                session.move_to(&config, &folder.path, &ours, &inbox).await.ok();
                tracing::info!("warm-up: {} emails rescued from spam at {}", ours.len(), account.email);
            } else {
                // Read, and removed: the email has done its job, and it has no reason
                // to take up space in the mailbox.
                session
                    .set_flags(&config, &folder.path, &ours, "\\Seen", true)
                    .await
                    .ok();
                session.purge(&config, &folder.path, &ours).await.ok();
            }
        }
    }

    Ok(handled)
}

/// Replies to a warm-up email. A reply is the strongest signal for
/// the spam filter: nobody replies to spam.
async fn reply(store: &Store, key: &MasterKey, from: &Account, raw: &[u8], token: &str) -> Result<()> {
    let parsed = mail_parser::MessageParser::default()
        .parse(raw)
        .ok_or_else(|| anyhow::anyhow!("the warm-up email cannot be parsed"))?;

    let to = parsed
        .from()
        .and_then(|from| from.first())
        .and_then(|addr| addr.address())
        .ok_or_else(|| anyhow::anyhow!("the warm-up email has no sender"))?
        .to_string();
    let subject = parsed.subject().unwrap_or_default();
    let message_id = parsed.message_id().map(|id| format!("<{id}>"));

    let seed = token.bytes().map(u64::from).sum::<u64>();
    let raw = crate::smtp::build_tagged(
        &crate::smtp::Outgoing {
            from_name: from.label.clone(),
            from_addr: from.email.clone(),
            to: vec![to.clone()],
            subject: if subject.to_lowercase().starts_with("re:") {
                subject.to_string()
            } else {
                format!("Re: {subject}")
            },
            text: pick(&REPLIES, seed).to_string(),
            references: message_id.clone(),
            in_reply_to: message_id,
            ..Default::default()
        },
        HEADER,
        &format!("{token} re"),
    )?;

    let config = crate::mailops::smtp_config(store, key, from)?;
    anyhow::ensure!(crate::hosting::may_send(store, from.id), "the mailbox used up its emails for today");
    crate::smtp::send_raw(&config, &from.email, &[to], &raw).await?;
    crate::hosting::spent(store, from.id, 1);
    Ok(())
}

/// Feeds an email to the spam filter as "not spam".
///
/// This is someone else's program and waiting for its answer: in a thread for blocking
/// work, not among the handlers.
async fn learn_not_spam(raw: Vec<u8>) {
    let job = move || {
        use std::io::Write;

        let Ok(mut child) = std::process::Command::new("rspamc")
            .arg("learn_ham")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        else {
            return;
        };

        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(&raw).ok();
        }
        child.wait().ok();
    };

    tokio::task::spawn_blocking(job).await.ok();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_quota_is_spread_over_the_day_not_sent_in_a_volley() {
        let at = |hour: i64, minute: i64| due_by(20, hour * 60 + minute);

        assert_eq!(at(0, 5), 0, "we do not write at night");
        assert_eq!(at(8, 0), 0);
        assert_eq!(at(8, 1), 1, "the first email comes with the start of the day");
        assert_eq!(at(15, 0), 10, "by midday, half of the quota");
        assert_eq!(at(22, 0), 20);
        assert_eq!(at(23, 59), 20, "after ten in the evening the quota does not grow");
        assert_eq!(due_by(0, 15 * 60), 0, "a turned-off mailbox has nothing to write");
    }

    #[test]
    fn the_token_is_read_from_the_header() {
        let letter = b"From: a@x.test\r\nX-Mailrust-Warmup: mailrust abc123\r\nSubject: Hi\r\n\r\nbody";
        assert_eq!(tag_of(letter), Some(Tag { token: "abc123".into(), reply: false }));

        let answer = b"From: b@x.test\nx-mailrust-warmup: mailrust abc123 re\n\nbody";
        assert_eq!(tag_of(answer), Some(Tag { token: "abc123".into(), reply: true }));

        // A line in the email body does not count as the header.
        let quoted = b"From: a@x.test\r\n\r\nX-Mailrust-Warmup: mailrust abc123\r\n";
        assert_eq!(tag_of(quoted), None);
        assert_eq!(tag_of(b"Subject: plain\r\n\r\nhello"), None);
    }

    #[test]
    fn the_log_entry_makes_an_email_ours_not_the_header() {
        let store = Store::open_in_memory().unwrap();
        store.log_warmup(1, 2, "abc123").unwrap();

        let letter = b"X-Mailrust-Warmup: mailrust abc123\r\n\r\n";
        let answer = b"X-Mailrust-Warmup: mailrust abc123 re\r\n\r\n";
        let forged = b"X-Mailrust-Warmup: mailrust zzz999\r\n\r\n";

        assert!(is_ours(&store, 2, letter), "the recipient recognises the email");
        assert!(!is_ours(&store, 1, letter));
        assert!(is_ours(&store, 1, answer), "the one who wrote recognises the reply");
        assert!(!is_ours(&store, 2, answer));
        // A header set by someone outside: the email stays ordinary.
        assert!(!is_ours(&store, 2, forged));
    }

    #[test]
    fn we_do_not_reply_to_everything() {
        let tokens: Vec<String> = (0..300).map(|n| format!("{n:x}")).collect();
        let answered = tokens.iter().filter(|t| wants_reply(t)).count();
        assert!((60..=140).contains(&answered), "{answered} replies out of 300");
    }
}
