// SPDX-License-Identifier: AGPL-3.0-only
//! Actions on emails on the server.
//!
//! The same thing is needed by two: interface buttons and mail rules.
//! If each had its own implementation, they would drift apart, and not at
//! build time but silently, in production: the "archive" button would create the folder, and the
//! "archive" rule would fail because it is missing.
//!
//! The order is the same everywhere: the server first, then our index. The reverse order
//! gives an interface that shows something other than what is really in the mailbox.

use anyhow::Result;

use crate::imap::ImapConfig;
use crate::imap::pool::Session;
use crate::store::Store;
use crate::store::models::FolderRole;
use crate::store::users::Account;

/// Sets or clears a system flag.
pub async fn set_flag(
    store: &Store,
    session: &mut Session,
    config: &ImapConfig,
    folder_path: &str,
    uids: &[u32],
    ids: &[i64],
    flag: &str,
    bit: u32,
    on: bool,
) -> Result<()> {
    session.set_flags(config, folder_path, uids, flag, on).await?;
    store.set_flag(ids, bit, on)?;
    Ok(())
}

/// Sets or clears a label.
///
/// A label is an IMAP user flag, so it travels with the email
/// when moved and is visible to other mail programs. Our index is updated
/// right after, so the list responds at once, without waiting for sync.
pub async fn set_label(
    store: &Store,
    session: &mut Session,
    config: &ImapConfig,
    folder_path: &str,
    uids: &[u32],
    ids: &[i64],
    keyword: &str,
    on: bool,
) -> Result<()> {
    session
        .set_flags(config, folder_path, uids, keyword, on)
        .await?;
    store.set_keyword(ids, keyword, on)?;
    Ok(())
}

/// Moves emails to the target folder, creating it if needed.
pub async fn move_to_role(
    store: &Store,
    session: &mut Session,
    config: &ImapConfig,
    account: &Account,
    folder_path: &str,
    uids: &[u32],
    ids: &[i64],
    role: FolderRole,
) -> Result<()> {
    let destination = ensure_folder(store, session, config, account, role).await?;

    // Already there: nowhere to move. Without this check an email from the
    // Trash would be sent to the Trash and vanish from the index until the
    // next sync.
    if destination == folder_path {
        return Ok(());
    }

    move_to_path(store, session, config, account.id, folder_path, uids, ids, &destination).await
}

/// Moves emails to a folder by its path and rearranges them in the index right away.
///
/// The server reports under which numbers the emails landed in the new place, and
/// the rows move after them as they are: the email shows in the new folder at once, and
/// its note, snooze and rules mark stay with it. Previously the row
/// was erased and came back through sync as a different one: without the note, with
/// another number, and "undo" after a move found nothing to bring back.
///
/// If the server did not report the numbers, we do it the old way: forget the emails
/// until the next sync.
#[allow(clippy::too_many_arguments)]
pub async fn move_to_path(
    store: &Store,
    session: &mut Session,
    config: &ImapConfig,
    account_id: i64,
    folder_path: &str,
    uids: &[u32],
    ids: &[i64],
    destination: &str,
) -> Result<()> {
    if destination == folder_path {
        return Ok(());
    }

    let pairs = session.move_to(config, folder_path, uids, destination).await?;
    let target = store.folder_id_by_path(account_id, destination)?;

    let mut lost = Vec::new();
    for (uid, id) in uids.iter().zip(ids) {
        let landed = pairs.iter().find(|(old, _)| old == uid).map(|(_, new)| *new);
        match (target, landed) {
            (Some(folder_id), Some(new_uid)) => {
                store.relocate(*id, folder_id, new_uid)?;
            }
            _ => lost.push(*id),
        }
    }

    store.forget_messages(&lost)?;
    Ok(())
}

/// Finds a folder with the needed role, creating it on the server if needed.
pub async fn ensure_folder(
    store: &Store,
    session: &mut Session,
    config: &ImapConfig,
    account: &Account,
    role: FolderRole,
) -> Result<String> {
    let folders = store.list_folders(account.id)?;

    if let Some(folder) = folders.iter().find(|f| f.role == Some(role)) {
        return Ok(folder.path.clone());
    }

    // The name is English: that is how other mail programs recognise the folder,
    // including mobile ones that look for standard names.
    let name = match role {
        FolderRole::Archive => "Archive",
        FolderRole::Junk => "Junk",
        FolderRole::Trash => "Trash",
        FolderRole::Sent => "Sent",
        FolderRole::Drafts => "Drafts",
        FolderRole::Inbox => "INBOX",
    };

    // Repeat the layout of existing folders: some hosts keep them
    // at the root, others inside INBOX.
    let path = match folders
        .iter()
        .find(|f| !f.path.eq_ignore_ascii_case("INBOX") && f.path.contains('.'))
    {
        Some(sample) => {
            let cut = sample.path.rfind('.').unwrap_or(0);
            format!("{}.{name}", &sample.path[..cut])
        }
        None => name.to_string(),
    };

    tracing::info!("creating folder {path} in mailbox {}", account.email);
    session.create_folder(config, &path).await?;
    store.upsert_folder(account.id, &path, name, ".", Some(role), true, None)?;

    Ok(path)
}

/// Feeds an email to the server's spam filter.
///
/// If the server runs rspamd, this is an advantage web clients do not have:
/// clicking "spam" trains not an abstract model in the cloud but the filter on your
/// server, on your own mail. A training failure must not get in the way of the
/// action itself: the email is moved anyway.
pub fn learn_spam(store: &Store, ids: &[i64], spam: bool) {
    let command = if spam { "learn_spam" } else { "learn_ham" };

    for id in ids {
        let path = match store.body_path(*id) {
            Ok(Some(path)) => path,
            _ => continue,
        };

        match std::process::Command::new("rspamc")
            .arg(command)
            .arg(&path)
            .output()
        {
            Ok(out) if out.status.success() => {
                tracing::debug!("rspamd trained on email {id} ({command})");
            }
            Ok(out) => {
                tracing::debug!(
                    "rspamc {command} returned {}: {}",
                    out.status,
                    String::from_utf8_lossy(&out.stderr).trim()
                );
            }
            Err(e) => {
                // Usually this means rspamc simply is not installed:
                // normal for a client on someone else's machine.
                tracing::debug!("rspamc unavailable: {e}");
                return;
            }
        }
    }
}

/// A connection to a mailbox together with its decrypted password.
///
/// Needed by both the web layer and background jobs, so it lives here rather than in the
/// application state: the worker has no state.
///
/// This is the only place where mailbox settings turn into a connection,
/// and the only place where it is decided how to check its server's certificate.
/// While there were a dozen such places, each said "accept anything".
pub fn imap_config(
    store: &Store,
    key: &crate::crypto::MasterKey,
    account: &Account,
) -> Result<ImapConfig> {
    // A mailbox that signs in by permission has the service's short token
    // in place of the password; background work refreshes it: see `worker::grant_pass`.
    let password = store.imap_password(key, account.id)?;
    Ok(
        ImapConfig::new(&account.imap_host, &account.imap_user, &password)
            .with_port(account.imap_port)
            .with_security(account.imap_security)
            .with_trust(crate::trust::policy(account.imap_trust.as_deref()))
            .with_bearer(account.by_grant()),
    )
}

/// The same for sending.
pub fn smtp_config(
    store: &Store,
    key: &crate::crypto::MasterKey,
    account: &Account,
) -> Result<crate::smtp::SmtpConfig> {
    Ok(crate::smtp::SmtpConfig {
        host: account.smtp_host.clone(),
        port: account.smtp_port,
        security: account.smtp_security,
        user: account.smtp_user.clone(),
        password: store.smtp_password(key, account.id)?,
        trust: crate::trust::policy(account.smtp_trust.as_deref()),
        bearer: account.by_grant(),
    })
}
