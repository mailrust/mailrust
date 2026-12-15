// SPDX-License-Identifier: AGPL-3.0-only
//! Sorting new mail by rules.
//!
//! It works after sync, not when the list is shown: an email must
//! be in its place before anyone looks at it. A rule
//! that fires before the person's eyes looks like an interface glitch.
//!
//! Each email goes through the rules in order and is marked as processed.
//! The mark is mandatory: without it a rule would fire again on every
//! pass, and "move to archive" on an already moved email is a needless
//! conversation with the server out of nowhere.

use anyhow::Result;

use crate::crypto::MasterKey;
use crate::imap::pool::ImapPool;
use crate::mailops;
use crate::store::Store;
use crate::store::models::{Flags, FolderRole};
use crate::store::users::Account;

/// How many emails we process in one pass.
///
/// The first sync brings tens of thousands of emails; running them all in
/// one go means keeping the connection busy for a long time and delaying the display
/// of mail. The rest will be processed on the next pass, a minute later.
const BATCH: i64 = 200;

/// Replies to new emails while the person is on vacation.
///
/// Four checks before every reply, and all are mandatory:
///
/// - an auto-reply goes once a day per address. Otherwise two auto-responders,
///   on meeting, start an endless correspondence: a classic, because of
///   which mail servers once went down;
/// - we do not reply to newsletters and robots: their headers carry a mark of
///   automatic sending or a mailing list, and nobody would read
///   the reply there;
/// - we do not reply to ourselves, otherwise the loop would close on our own mailbox;
/// - we reply only to emails addressed to us specifically. An email where
///   our address is in neither "To" nor "Cc" came through a list or
///   as a blind copy, and an auto-reply to it would either go to the whole list or
///   reveal that there was a blind copy.
///
/// The reply itself is marked as automatic and refers to the original email:
/// by the mark other auto-responders will not reply to it, by the reference it
/// lands in the same conversation.
pub async fn vacation_pass(
    store: &Store,
    key: &MasterKey,
    account: &Account,
    pending: &[crate::store::models::MessageSummary],
) -> Result<usize> {
    let settings = store.vacation_of(account.id)?;
    if !settings.active_now() || pending.is_empty() {
        return Ok(0);
    }

    let config = crate::mailops::smtp_config(store, key, account)?;

    let mut sent = 0usize;

    let now = chrono::Utc::now().timestamp();

    for message in pending {
        let to = message.from_addr.trim().to_lowercase();

        if to.is_empty() || to == account.email.to_lowercase() {
            continue;
        }
        // An archive moved or uploaded into the mailbox is not new mail.
        if !settings.answers(message.received_at, now) {
            continue;
        }
        if store.vacation_answered(account.id, &to)? {
            continue;
        }
        if is_robot(store, message) {
            continue;
        }
        let addressed = store
            .get_message_recipients(message.id)
            .unwrap_or_default()
            .iter()
            .any(|addr| addr.eq_ignore_ascii_case(&account.email));
        if !addressed {
            continue;
        }

        let subject = if settings.subject.trim().is_empty() {
            format!("Re: {}", message.subject)
        } else {
            settings.subject.clone()
        };

        let outgoing = crate::smtp::Outgoing {
            from_name: account.label.clone(),
            from_addr: account.email.clone(),
            to: vec![to.clone()],
            subject,
            text: settings.body.clone(),
            in_reply_to: store.message_id_of(message.id).ok().flatten(),
            auto_reply: true,
            ..Default::default()
        };

        let prepared = match crate::smtp::build(&outgoing) {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!("auto-reply not built: {e:#}");
                continue;
            }
        };

        // Hosting mode: a customer's mailbox that used up its day answers no more today.
        if !crate::hosting::may_send(store, account.id) {
            break;
        }
        match crate::smtp::send(&config, &account.email, &prepared).await {
            Ok(()) => {
                crate::hosting::spent(store, account.id, 1);
                store.mark_vacation_answered(account.id, &to)?;
                sent += 1;
                tracing::info!("auto-reply sent to {to}");
            }
            Err(e) => tracing::warn!("auto-reply to {to} not sent: {e:#}"),
        }
    }

    Ok(sent)
}

/// Whether an email looks automatic.
///
/// We look into the email itself on disk: newsletter and robot headers are not
/// stored in the index, and a mistake here is costly: an auto-reply to a newsletter is at best
/// useless, at worst it tells a spammer the mailbox is alive.
fn is_robot(store: &Store, message: &crate::store::models::MessageSummary) -> bool {
    let Ok(Some(path)) = store.body_path(message.id) else {
        return false;
    };
    let Ok(raw) = std::fs::read(path) else {
        return false;
    };

    // The headers lie before the first empty line: there is no point reading further.
    let head = String::from_utf8_lossy(&raw[..raw.len().min(16 * 1024)]).to_lowercase();

    for marker in [
        "auto-submitted: auto",
        "list-id:",
        "list-unsubscribe:",
        "precedence: bulk",
        "precedence: list",
        "precedence: junk",
        "x-auto-response-suppress:",
    ] {
        if head.contains(marker) {
            return true;
        }
    }

    // Addresses that say themselves that no reply is expected.
    let from = message.from_addr.to_lowercase();
    ["noreply", "no-reply", "donotreply", "mailer-daemon", "postmaster"]
        .iter()
        .any(|bad| from.contains(bad))
}

/// Whether an email fits a rule, with the same comparison as when receiving
/// new mail. The body is read from disk only if the rule looks into it.
pub fn fits(store: &Store, rule: &crate::store::rules::Rule, message: &crate::store::models::MessageSummary) -> bool {
    let needs_body = rule.conditions.iter().any(|c| c.field == crate::store::rules::Field::Body);
    let body = if needs_body {
        store
            .body_path(message.id)
            .ok()
            .flatten()
            .and_then(|path| std::fs::read(path).ok())
            .map(|raw| crate::mailview::plain_text(&raw))
            .unwrap_or_default()
    } else {
        String::new()
    };
    let recipients = store.get_message_recipients(message.id).unwrap_or_default().join(" ");
    let sender = format!("{} {}", message.from_name, message.from_addr);
    rule.matches(&sender, &recipients, &message.subject, &body, message.has_attachments)
}

/// The mark of an email forwarded by a rule. By it we do not forward
/// it a second time: otherwise two mailboxes with "forward to each other" rules
/// would chase one email in a circle until space ran out.
pub const FORWARDED: &str = "X-Mailrust-Forwarded";

/// Whether the email has such a header. We look only at the headers: a line
/// in the email text does not count as the mark.
fn has_header(raw: &[u8], name: &str) -> bool {
    let head = &raw[..raw.len().min(32 * 1024)];
    let text = String::from_utf8_lossy(head);
    let needle = format!("{}:", name.to_lowercase());
    text.lines()
        .take_while(|line| !line.trim().is_empty())
        .any(|line| line.to_lowercase().starts_with(&needle))
}

/// Queues an email sent by a rule. Through the queue, and
/// not directly: a mail server failure must not cost an email, and the copy
/// in "Sent" is the only thing by which the person will see what left in
/// their name.
fn queue_auto(store: &Store, account: &Account, outgoing: &crate::smtp::Outgoing) -> Result<()> {
    let prepared = crate::smtp::build(outgoing)?;
    let id = store.enqueue_mail(&crate::store::outbox::NewQueued {
        user_id: account.user_id,
        account_id: account.id,
        subject: outgoing.subject.clone(),
        recipients: prepared.recipients.clone(),
        raw: prepared.raw.clone(),
        message_id: prepared.message_id.clone(),
        send_at: chrono::Utc::now().timestamp(),
    })?;
    store.set_mail_kind(id, "auto")?;
    Ok(())
}

/// Forwards an email to the address from the rule: the text in the body, the files as
/// they were. In the name of one's own mailbox: we have no right to send in someone else's name, and
/// such an email would not pass the authenticity check on the other side.
fn forward_by_rule(
    store: &Store,
    account: &Account,
    rule: &crate::store::rules::Rule,
    message: &crate::store::models::MessageSummary,
) -> Result<bool> {
    let to = rule.act_forward.trim().to_lowercase();
    // We do not forward to ourselves or to whoever sent the email.
    if to.is_empty() || to == account.email.to_lowercase() || to == message.from_addr.to_lowercase() {
        return Ok(false);
    }
    let Some(path) = store.body_path(message.id)? else {
        return Ok(false);
    };
    let raw = std::fs::read(path)?;
    if has_header(&raw, FORWARDED) {
        return Ok(false);
    }

    // The header block uses the email's own headers: the background job does not know the person's language, and
    // "From" and "Subject" are understood in any.
    let recipients = store.get_message_recipients(message.id).unwrap_or_default().join(", ");
    let sender = if message.from_name.trim().is_empty() {
        message.from_addr.clone()
    } else {
        format!("{} <{}>", message.from_name, message.from_addr)
    };
    let when = chrono::DateTime::from_timestamp(message.received_at, 0)
        .map(|at| at.to_rfc2822())
        .unwrap_or_default();
    let text = format!(
        "---------- Forwarded message ----------\nFrom: {sender}\nDate: {when}\nSubject: {}\nTo: {recipients}\n\n{}",
        message.subject,
        crate::mailview::plain_text(&raw),
    );

    let attachments = crate::mailview::listed_files(&raw)
        .into_iter()
        .filter_map(|file| crate::mailview::attachment_at(&raw, file.index))
        .map(|file| crate::smtp::OutgoingFile { name: file.name, mime: file.mime, bytes: file.bytes })
        .collect();

    let subject = if message.subject.trim().to_lowercase().starts_with("fwd:") {
        message.subject.trim().to_string()
    } else {
        format!("Fwd: {}", message.subject.trim())
    };

    queue_auto(store, account, &crate::smtp::Outgoing {
        from_name: if account.label.eq_ignore_ascii_case(&account.email) { String::new() } else { account.label.clone() },
        from_addr: account.email.clone(),
        to: vec![to],
        subject,
        text,
        attachments,
        marks: vec![(FORWARDED, format!("rule-{}", rule.id))],
        ..Default::default()
    })?;
    Ok(true)
}

/// Replies to the sender with the template from the rule. The safeguards are the same as
/// for the vacation auto-reply, and for the same reason: a robot replying to a robot
/// is a correspondence without end.
fn reply_by_rule(
    store: &Store,
    account: &Account,
    rule: &crate::store::rules::Rule,
    message: &crate::store::models::MessageSummary,
) -> Result<bool> {
    let Some(snippet) = rule.act_reply else {
        return Ok(false);
    };
    let to = message.from_addr.trim().to_lowercase();
    if to.is_empty() || to == account.email.to_lowercase() || is_robot(store, message) {
        return Ok(false);
    }
    // Only to emails addressed to us: a reply to an email from a mailing
    // list would go to the whole list.
    let addressed = store
        .get_message_recipients(message.id)
        .unwrap_or_default()
        .iter()
        .any(|addr| addr.eq_ignore_ascii_case(&account.email));
    if !addressed || store.rule_replied(rule.id, &to)? {
        return Ok(false);
    }
    let Some(body) = store.snippet_body(account.user_id, snippet)? else {
        return Ok(false);
    };

    // The template is stored as markup, the way it was typed in the editor.
    let html = crate::api::compose::clean_html(&body);
    let subject = if message.subject.trim().to_lowercase().starts_with("re:") {
        message.subject.trim().to_string()
    } else {
        format!("Re: {}", message.subject.trim())
    };

    queue_auto(store, account, &crate::smtp::Outgoing {
        from_name: if account.label.eq_ignore_ascii_case(&account.email) { String::new() } else { account.label.clone() },
        from_addr: account.email.clone(),
        to: vec![to.clone()],
        subject,
        text: crate::api::compose::html_to_text(&html),
        html,
        in_reply_to: store.message_id_of(message.id).ok().flatten(),
        auto_reply: true,
        ..Default::default()
    })?;
    store.mark_rule_replied(rule.id, &to)?;
    Ok(true)
}

/// The email is addressed to one person, the mailbox owner, without copies. In
/// an ignored conversation such an email still lands in the inbox: it
/// addressed the person personally.
fn only_to_me(store: &Store, account: &Account, message_id: i64) -> bool {
    let recipients = store.get_message_recipients(message_id).unwrap_or_default();
    recipients.len() == 1 && recipients[0].eq_ignore_ascii_case(&account.email)
}

/// Runs the rules over the mailbox's new emails.
pub async fn apply_for_account(
    store: &Store,
    key: &MasterKey,
    pool: &ImapPool,
    account: &Account,
) -> Result<usize> {
    let rules = store.rules_for_account(account.id)?;
    let pending = store.pending_rules(account.id, BATCH)?;

    if pending.is_empty() {
        return Ok(0);
    }

    // Emails of conversations that were set to be ignored: they have no place in the inbox,
    // and rules do not apply to them: we carry them away first.
    let muted: Vec<&crate::store::models::MessageSummary> = pending
        .iter()
        .filter(|m| {
            store.muted_for_account(account.id, m.thread_id.unwrap_or(m.id)).unwrap_or(false)
                && !only_to_me(store, account, m.id)
        })
        .collect();

    // No rules and nothing ignored: the emails are still marked
    // processed. Otherwise every pass would lift the same
    // batch from the database again.
    if rules.is_empty() && muted.is_empty() {
        if let Err(e) = vacation_pass(store, key, account, &pending).await {
            tracing::warn!("auto-responder: {e:#}");
        }
        let ids: Vec<i64> = pending.iter().map(|m| m.id).collect();
        store.mark_rules_done(&ids)?;
        return Ok(0);
    }

    // The auto-reply goes before the rules: the email may move to the archive, and there
    // would be nothing left to reply to.
    if let Err(e) = vacation_pass(store, key, account, &pending).await {
        tracing::warn!("auto-responder: {e:#}");
    }

    let config = mailops::imap_config(store, key, account)?;
    let mut session = pool.acquire(account.id).await;
    let mut done: Vec<i64> = Vec::new();
    let mut fired = 0usize;

    for message in &pending {
        if muted.iter().any(|m| m.id == message.id) {
            if let Ok(Some(folder_path)) = store.folder_path(message.folder_id) {
                match mailops::move_to_role(
                    store,
                    &mut session,
                    &config,
                    account,
                    &folder_path,
                    &[message.uid],
                    &[message.id],
                    FolderRole::Archive,
                )
                .await
                {
                    Ok(()) => tracing::info!("email {} of a muted thread archived", message.id),
                    Err(e) => tracing::warn!("muted email not archived: {e:#}"),
                }
            }
            done.push(message.id);
            continue;
        }

        // The body is needed only by rules that look into the text. We read it from
        // disk, and only once per email.
        let body = if rules.iter().any(|r| {
            r.conditions
                .iter()
                .any(|c| c.field == crate::store::rules::Field::Body)
        }) {
            store
                .body_path(message.id)
                .ok()
                .flatten()
                .and_then(|path| std::fs::read(path).ok())
                .map(|raw| crate::mailview::plain_text(&raw))
                .unwrap_or_default()
        } else {
            String::new()
        };

        let recipients = store
            .get_message_recipients(message.id)
            .unwrap_or_default()
            .join(" ");

        let sender = format!("{} {}", message.from_name, message.from_addr);
        let uids = [message.uid];
        let ids = [message.id];

        for rule in &rules {
            if !rule.matches(
                &sender,
                &recipients,
                &message.subject,
                &body,
                message.has_attachments,
            ) {
                continue;
            }

            fired += 1;
            tracing::info!(
                "rule '{}' matched email {} from {}",
                rule.name,
                message.id,
                message.from_addr
            );

            let folder_path = match store.folder_path(message.folder_id) {
                Ok(Some(path)) => path,
                _ => continue,
            };

            if rule.act_read {
                mailops::set_flag(
                    store,
                    &mut session,
                    &config,
                    &folder_path,
                    &uids,
                    &ids,
                    "\\Seen",
                    Flags::SEEN,
                    true,
                )
                .await
                .unwrap_or_else(|e| tracing::warn!("rule: could not mark as read: {e:#}"));
            }

            if rule.act_flag {
                mailops::set_flag(
                    store,
                    &mut session,
                    &config,
                    &folder_path,
                    &uids,
                    &ids,
                    "\\Flagged",
                    Flags::FLAGGED,
                    true,
                )
                .await
                .unwrap_or_else(|e| tracing::warn!("rule: could not flag: {e:#}"));
            }

            if let Some(label_id) = rule.act_label {
                let keyword = crate::store::labels::keyword_of(label_id);
                mailops::set_label(
                    store,
                    &mut session,
                    &config,
                    &folder_path,
                    &uids,
                    &ids,
                    &keyword,
                    true,
                )
                .await
                .unwrap_or_else(|e| tracing::warn!("rule: could not add label: {e:#}"));
            }

            // Forward and reply before moving: the email still lies where
            // it was found.
            if !rule.act_forward.is_empty() {
                match forward_by_rule(store, account, rule, message) {
                    Ok(true) => tracing::info!("rule '{}': email {} forwarded", rule.name, message.id),
                    Ok(false) => {}
                    Err(e) => tracing::warn!("rule: could not forward email: {e:#}"),
                }
            }
            if rule.act_reply.is_some() {
                match reply_by_rule(store, account, rule, message) {
                    Ok(true) => tracing::info!("rule '{}': replied to email {} with a snippet", rule.name, message.id),
                    Ok(false) => {}
                    Err(e) => tracing::warn!("rule: could not reply with a snippet: {e:#}"),
                }
            }

            // Moving goes last and finishes the work with the email: after it
            // the email lives under another UID, and the other rules would address
            // nothing.
            if !rule.act_move.is_empty() {
                let Some(role) = FolderRole::parse(&rule.act_move) else {
                    continue;
                };
                match mailops::move_to_role(
                    store,
                    &mut session,
                    &config,
                    account,
                    &folder_path,
                    &uids,
                    &ids,
                    role,
                )
                .await
                {
                    Ok(()) => {}
                    Err(e) => tracing::warn!("rule: could not move email: {e:#}"),
                }
                break;
            }
        }

        // A moved email is marked too: its record moves together with
        // it, and if the person's hands bring it back to the inbox, the rule must not
        // carry it away a second time.
        done.push(message.id);
    }

    store.mark_rules_done(&done)?;
    Ok(fired)
}
