// SPDX-License-Identifier: AGPL-3.0-only
//! Background sync.
//!
//! Mail must appear by itself. A client that fetches emails only when
//! asked shifts a machine's work onto the person: they have to press
//! "refresh" and guess whether everything has arrived.
//!
//! It works through the same connection pool as the interface: there is one session
//! to the server, and the background pass does not open a second one. But it holds it not for
//! the whole pass, step by step instead: between folders and between batches of emails the connection
//! is given away: a person who pressed "archive" does not wait for sync to end.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use anyhow::Result;

use crate::crypto::MasterKey;
use crate::imap::pool::ImapPool;
use crate::imap::{ImapConfig, sync};
use crate::store::Store;
use crate::store::users::Account;

/// How often to look at the server.
///
/// A minute is a compromise: more often makes no sense, emails take that long to travel the network by themselves,
/// and less often is already noticeable to a person. IMAP IDLE below wakes the client
/// sooner when the server supports it; polling stays as insurance.
const INTERVAL: Duration = Duration::from_secs(60);

/// How often we look into the send queue.
///
/// A minute does not fit here: the pause before sending is short on purpose:
/// the person expects the email to have left. Five seconds is enough to press
/// "undo", and unnoticeable for someone who was not going to undo anything.
const OUTBOX_TICK: Duration = Duration::from_secs(5);

/// How often the mailing pass runs. When nothing is leaving, it costs two
/// short queries; when something is, it sets the granularity of the pace.
const MAILING_TICK: Duration = Duration::from_secs(3);

/// How often the webhook pass runs. Usually the queue is empty, and the pass is one
/// index query; and a site waiting for "email left" must not wait a minute.
const HOOK_TICK: Duration = Duration::from_secs(3);

/// How long we keep the webhook log: while people figure out from it what did not arrive.
const HOOK_LOG_KEPT: i64 = 14 * 86400;

/// How long the log of emails sent by sites with a key is kept, and how
/// often the old is removed from it.
const SITE_LOG_KEPT: i64 = 90 * 86400;
const SITE_LOG_SWEEP: i64 = 6 * 3600;

/// How many seconds before expiry we refresh the short-lived key of a mailbox
/// that signs in by permission, and after how long we retry if the sign-in service
/// did not answer.
const GRANT_AHEAD: i64 = 10 * 60;
const GRANT_RETRY: i64 = 5 * 60;

/// How many emails we send in one round.
const OUTBOX_BATCH: i64 = 10;

/// How many times we try to send before giving up.
const MAX_SEND_ATTEMPTS: i64 = 5;

/// After how long we retry a failed send.
const RETRY_AFTER: i64 = 60;

/// How long we wait for server events in one round.
///
/// The standard requires asking again at least every half hour, otherwise
/// the server may consider the session abandoned and drop it. We take twenty
/// minutes with a margin for a slow network.
const IDLE_WINDOW: Duration = Duration::from_secs(20 * 60);

/// The pause before reconnecting a failed wait.
///
/// Without it a broken network turns into an endless reconnection loop
/// at full speed, and both in the logs and in load it looks like an attack
/// on one's own mail server.
const IDLE_RETRY: Duration = Duration::from_secs(30);

/// A customer's mailbox in hosting mode keeps a connection open only while someone uses
/// it: signed in or opened mail within these days, or it has Business. A host with
/// thousands of mailboxes would otherwise hold thousands of connections to its own
/// mail server, most of them for people who never come.
const AWAKE_DAYS: i64 = 14;

/// How often a resting customer mailbox is synced: its mail is fresh enough when the
/// person comes back, and the sign-in syncs it at once anyway.
const RESTING_SYNC: i64 = 6 * 3600;

/// The state of the customers' mailboxes; empty outside hosting mode.
fn hosted_watch(store: &Store) -> HashMap<i64, crate::store::hosting::Watch> {
    store.hosting_watch(chrono::Utc::now().timestamp() - AWAKE_DAYS * 86_400).unwrap_or_default()
}

/// A customer mailbox failed to sync: maybe the host's server no longer takes its
/// password (changed or the mailbox removed in the host's panel). Then mailrust stops
/// knocking with the old one (the host's fail2ban would ban mailrust for everyone), the
/// person's sessions close (whoever is in with the old password is out), and what
/// Business had running pauses. The next sign-in with the new password brings it all back.
async fn check_refused(store: &Store, key: &MasterKey, pool: &ImapPool, account: &Account) {
    if crate::hosting::still_taken(store, key, account).await != Some(false) {
        return;
    }
    pool.forget(account.id).await;
    let why = anyhow::Error::new(crate::i18n::told("told_hosting_refused"));
    store.set_account_error(account.id, Some(&crate::problem::pack(&why))).ok();
    match store.mark_refused(account.user_id) {
        Ok(true) => {
            let stopped = store.pause_work_of(account.user_id, "mailbox").unwrap_or(0);
            tracing::info!("hosting: the server refused the password of {}, sessions closed, stopped: {stopped}", account.email);
            crate::audit::note_system(store, "hosting_mailbox_refused", &account.email, "");
        }
        Ok(false) => {}
        Err(e) => tracing::warn!("hosting: refusal of {} not recorded: {e:#}", account.email),
    }
}

/// Waits for new emails in a mailbox and syncs it as soon as they arrive.
///
/// This is what separates "mail appeared at once" from "mail appeared a
/// minute later". Polling once a minute stays as insurance: the server may not support
/// IDLE, and the connection may break unnoticed.
fn spawn_idle(
    store: Store,
    key: MasterKey,
    data_dir: PathBuf,
    pool: ImapPool,
    account_id: i64,
    watched: Arc<Mutex<HashSet<i64>>>,
) {
    tokio::spawn(async move {
        loop {
            match idle_once(&store, &key, &data_dir, &pool, account_id).await {
                Ok(Idle::Gone) => break,
                // There is no point coming back every half minute: polling runs anyway.
                Ok(Idle::Unsupported) => tokio::time::sleep(INTERVAL * 10).await,
                Err(e) => {
                    tracing::debug!("mailbox {account_id}: IDLE interrupted: {e:#}");
                    tokio::time::sleep(IDLE_RETRY).await;
                }
            }
        }

        // The mailbox is gone. We free its place in the list: if it is connected again
        // under the same id, the task will be created again.
        if let Ok(mut set) = watched.lock() {
            set.remove(&account_id);
        }
    });
}

/// What the waiting task should do next.
enum Idle {
    /// The server cannot wait: we try again much later.
    Unsupported,
    /// The mailbox is gone: the task should end.
    Gone,
}

async fn idle_once(
    store: &Store,
    key: &MasterKey,
    data_dir: &PathBuf,
    pool: &ImapPool,
    account_id: i64,
) -> Result<Idle> {
    let Some(mut account) = store.all_accounts()?.into_iter().find(|a| a.id == account_id) else {
        return Ok(Idle::Gone);
    };
    // A customer mailbox nobody uses, or one whose password the server refused: no
    // connection held. The list below starts the wait again when it is needed.
    if hosted_watch(store).get(&account_id).is_some_and(|w| w.refused || !w.awake) {
        return Ok(Idle::Gone);
    }
    // The permission was revoked: knocking on the service every half minute with an invalid
    // key is a sure way to get its door closed for a long time.
    if grant_revoked(store, &account) {
        return Ok(Idle::Unsupported);
    }

    // A mailbox from earlier versions: first we find out which certificate to trust,
    // otherwise the very first wait would hit the strict check.
    if crate::trust::awaits(&account) {
        account = crate::trust::settle(store, &account).await;
    }

    let config = crate::mailops::imap_config(store, key, &account)?;

    // Its own connection: while waiting it is busy entirely, and the working pool
    // would grind to a halt because of it.
    let mut conn = crate::imap::ImapConnection::connect(&config).await?;

    if !conn.supports_idle() {
        tracing::info!("mailbox {}: server has no IDLE, polling instead", account.email);
        conn.logout().await.ok();
        return Ok(Idle::Unsupported);
    }

    let inbox = store
        .list_folders(account.id)?
        .into_iter()
        .find(|f| f.role == Some(crate::store::models::FolderRole::Inbox))
        .map(|f| f.path)
        .unwrap_or_else(|| "INBOX".to_string());

    conn.select(&inbox).await?;
    tracing::info!("mailbox {}: waiting for new mail in {inbox}", account.email);

    // We sync right after starting to wait. Between the previous sync and
    // this second the server did not wake us about anything (neither after startup nor
    // after a connection break), and an email that arrived in that gap would wait for
    // the scheduled pass.
    if let Err(e) = sync_account(store, key, data_dir, pool, &account).await {
        tracing::debug!("mailbox {}: sync before waiting: {e:#}", account.email);
    }
    apply_rules(store, key, pool, &account).await;

    loop {
        let (returned, fresh) = conn.wait_for_news(IDLE_WINDOW).await?;
        conn = returned;

        if !fresh {
            // The wait expired: we ask again, nothing happened.
            // Along the way we check whether the mailbox is still there: there is no point waiting for a disconnected one.
            if !store.all_accounts()?.iter().any(|a| a.id == account_id)
                || hosted_watch(store).get(&account_id).is_some_and(|w| w.refused || !w.awake)
            {
                conn.logout().await.ok();
                return Ok(Idle::Gone);
            }
            continue;
        }

        // The server wakes us not only for a new email but also for flag changes:
        // read on the phone, and that is also a reason to sync.
        tracing::debug!("mailbox {}: server reported changes", account.email);
        if let Err(e) = sync_account(store, key, data_dir, pool, &account).await {
            tracing::warn!("mailbox {}: sync after the signal: {e:#}", account.email);
        }
        apply_rules(store, key, pool, &account).await;
    }
}

/// How often outreach runs.
///
/// Once a minute is enough: campaign emails go out with pauses of
/// several minutes anyway, and looking more often only wakes the database in vain.

/// How often the outreach pass runs.
///
/// A minute: more often is pointless: campaign emails are separated by its own pause,
/// and a reply caught half a minute later changes nothing. For the stand a minute
/// is too long: its checks wait for every pass, so the period can be set by
/// a variable.
/// How often to look whether it is time to place someone's weekly report. Ten
/// minutes: the report is expected by morning, not to the second. The stand needs it more often, otherwise
/// the check would wait ten minutes.
fn report_tick() -> Duration {
    let seconds = std::env::var("MAILRUST_REPORT_TICK").ok().and_then(|raw| raw.trim().parse::<u64>().ok()).filter(|seconds| *seconds >= 1).unwrap_or(600);
    Duration::from_secs(seconds)
}

fn outreach_tick() -> Duration {
    let seconds = std::env::var("MAILRUST_OUTREACH_TICK")
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .filter(|seconds| *seconds >= 1)
        .unwrap_or(60);
    Duration::from_secs(seconds)
}

/// Removes from "Inbox" the service emails the client processed itself:
/// bounces and complaints about campaign, mailing and site emails, DMARC reports.
/// The email becomes read and goes to the archive, not to the trash: it is
/// a document, and someone may still want to look into it.
///
/// A bounce of an ordinary email does not get here: the client does not "recognise" it, and
/// the person must see for themselves that their email did not arrive.
async fn tidy_service(store: &Store, key: &MasterKey, pool: &ImapPool, ids: &[i64]) -> Result<usize> {
    let targets = store.tidy_targets(ids)?;
    if targets.is_empty() {
        return Ok(0);
    }
    let accounts = store.all_accounts()?;
    let mut moved = 0usize;
    let mut at = 0;
    while at < targets.len() {
        // A batch is the emails of one folder of one mailbox.
        let (account_id, path) = (targets[at].1, targets[at].3.clone());
        let end = targets[at..].iter().position(|t| t.1 != account_id || t.3 != path).map_or(targets.len(), |n| at + n);
        let group = &targets[at..end];
        at = end;

        let Some(account) = accounts.iter().find(|a| a.id == account_id) else { continue };
        let ids: Vec<i64> = group.iter().map(|t| t.0).collect();
        let uids: Vec<u32> = group.iter().map(|t| t.2).collect();
        let done = async {
            let config = crate::mailops::imap_config(store, key, account)?;
            let mut session = pool.acquire(account.id).await;
            crate::mailops::set_flag(store, &mut session, &config, &path, &uids, &ids, "\\Seen", crate::store::models::Flags::SEEN, true).await?;
            crate::mailops::move_to_role(store, &mut session, &config, account, &path, &uids, &ids, crate::store::models::FolderRole::Archive).await
        }
        .await;
        match done {
            Ok(()) => moved += ids.len(),
            Err(e) => tracing::warn!("mailbox {}: service mail not moved out: {e:#}", account.email),
        }
    }
    Ok(moved)
}

/// How many emails we erase by retention period in one round per folder: over
/// the network in portions, and one overflowing trash must not take the whole pass.
const KEEP_BATCH: i64 = 500;

/// Retention periods: erases from trash and spam what has lain there
/// longer than the administrator set, and cleans the action log itself.
///
/// The period counts from the day the email got into the folder (`filed_at`), not
/// from the day it arrived: a last-year email thrown away today
/// lies in the trash its thirty days, just like yesterday's. By default
/// the periods are "do not clean": the client has no right to erase someone's mail without asking.
async fn keep_pass(store: &Store, key: &MasterKey, pool: &ImapPool) -> Result<usize> {
    let keep = store.keep();
    let now = chrono::Utc::now().timestamp();
    if keep.audit_days > 0 {
        match store.forget_old_audit(now - keep.audit_days * 86400) {
            Ok(0) => {}
            Ok(gone) => tracing::info!("audit log: erased entries older than {} days: {gone}", keep.audit_days),
            Err(e) => tracing::warn!("audit log not cleaned: {e:#}"),
        }
    }
    if keep.trash_days == 0 && keep.junk_days == 0 {
        return Ok(0);
    }

    let mut swept = 0usize;
    for account in store.all_accounts()?.iter().filter(|a| a.sync_enabled) {
        for folder in store.list_folders(account.id)? {
            let days = match folder.role {
                Some(crate::store::models::FolderRole::Trash) => keep.trash_days,
                Some(crate::store::models::FolderRole::Junk) => keep.junk_days,
                _ => 0,
            };
            if days == 0 {
                continue;
            }
            let old = store.expired_in_folder(folder.id, now - days * 86400, KEEP_BATCH)?;
            if old.is_empty() {
                continue;
            }
            let ids: Vec<i64> = old.iter().map(|(id, _)| *id).collect();
            let uids: Vec<u32> = old.iter().map(|(_, uid)| *uid).collect();
            let done = async {
                let config = crate::mailops::imap_config(store, key, account)?;
                let marked = store.team_anchors_of(&ids).unwrap_or_default();
                let mut session = pool.acquire(account.id).await;
                session.purge(&config, &folder.path, &uids).await?;
                drop(session);
                store.forget_messages(&ids)?;
                store.drop_team_of_gone(&marked).ok();
                store.refresh_folder_counts(folder.id).ok();
                anyhow::Ok(())
            }
            .await;
            match done {
                Ok(()) => {
                    swept += ids.len();
                    tracing::info!("mailbox {}: erased from {} by retention ({days} days): {}", account.email, folder.path, ids.len());
                    // To the log on behalf of the installation itself: it was not a person who erased it.
                    crate::audit::note_system(store, "kept_swept", &account.email, &format!("{} · {}", folder.path, ids.len()));
                }
                Err(e) => tracing::warn!("mailbox {}: retention cleanup of {} failed: {e:#}", account.email, folder.path),
            }
        }
    }
    Ok(swept)
}

/// How often the retention pass runs, in seconds. An hour; for the stand an hour
/// is too long: its checks wait for the pass, so the period can be set by a variable.
fn keep_tick() -> i64 {
    std::env::var("MAILRUST_KEEP_TICK").ok().and_then(|raw| raw.trim().parse::<i64>().ok()).filter(|seconds| *seconds >= 1).unwrap_or(3600)
}

/// How often we recheck already placed links.
///
/// Once a day: a link is not removed within the same hour but months later, and going
/// to someone else's site more often is impolite and pointless.
const LINK_RECHECK: i64 = 24 * 3600;

/// The outreach pass: send the next emails, catch replies, find
/// addresses, check links.
async fn outreach_pass(
    store: &Store,
    key: &MasterKey,
    pool: &ImapPool,
    last_seen: &mut i64,
) -> Result<()> {
    // Mail first: a recipient may have replied between passes, and sending them
    // a reminder after that is the worst thing one can do. The same round
    // processes bounces; a campaign that has too many of them
    // stops by itself, and the person must be told about it.
    match crate::outreach::catch_mail(store) {
        Ok((caught, halted)) => {
            if caught != crate::outreach::Caught::default() {
                tracing::info!(
                    "mail sorted: replies {}, auto-replies {}, bounces {}, complaints {}, DMARC reports {}",
                    caught.replies,
                    caught.autos,
                    caught.bounces,
                    caught.complaints,
                    caught.reports
                );
            }
            for stopped in &halted {
                match stopped {
                    crate::outreach::Stopped::Campaign(campaign) => tell_halted(store, key, campaign).await,
                    crate::outreach::Stopped::Issue(issue) => tell_issue_halted(store, key, issue).await,
                }
            }
            // Processed service emails out of "Inbox": what was in them already
            // stands in the campaign, the mailing and on the deliverability screen.
            match tidy_service(store, key, pool, &caught.tidy).await {
                Ok(0) => {}
                Ok(count) => tracing::info!("service mail moved out of inbox: {count}"),
                Err(e) => tracing::warn!("service mail not moved out: {e:#}"),
            }
        }
        Err(e) => tracing::warn!("outreach: mail not sorted: {e:#}"),
    }

    // Text from attachments into the search index. A separate pass and
    // small portions: parsing a PDF takes time, and sync must not
    // wait while a hundred-page scan is being read.
    match read_attachments(store, 20) {
        Ok(count) => {
            if count > 0 {
                tracing::info!("attachments indexed for search: {count}");
            }
        }
        Err(e) => tracing::warn!("attachments not indexed: {e:#}"),
    }

    // File lists of old emails, for the chips in the list row. In bigger
    // portions: only part headers are parsed here, no files are read.
    if let Err(e) = list_files(store, 200) {
        tracing::warn!("file lists not saved: {e:#}");
    }

    // Reactions that arrived before the emails they were put on: that
    // email lay in a folder the turn had not reached yet. Usually
    // there are none, and the pass costs nothing.
    match store.adopt_reactions() {
        Ok(0) => {}
        Ok(count) => tracing::info!("reactions attached: {count}"),
        Err(e) => tracing::warn!("reactions not attached: {e:#}"),
    }

    // Notifications to devices. A separate pass over the same fresh
    // emails: the page learns about them by itself, while there is nobody else to tell
    // a closed browser.
    match notify_devices(store, key, *last_seen).await {
        Ok(count) => {
            if count > 0 {
                tracing::info!("notifications sent: {count}");
            }
        }
        Err(e) => tracing::warn!("notifications not sent: {e:#}"),
    }

    // Expired links and the files behind them. A deadline is a promise: a file
    // that lies past its deadline breaks the promise.
    if let Ok(expired) = store.expired_shares() {
        for (id, path) in expired {
            std::fs::remove_file(&path).ok();
            store.forget_share(id).ok();
        }
    }

    // Invitations into the calendar. We parse emails that have a calendar
    // part but no meeting for them yet.
    match read_invites(store, 20) {
        Ok(count) => {
            if count > 0 {
                tracing::info!("events added to calendar: {count}");
            }
        }
        Err(e) => tracing::warn!("invitations not processed: {e:#}"),
    }

    // In the same pass we remove "nobody replied to me" reminders: an email that
    // was replied to has nothing more to wait for.
    match store.catch_answers(*last_seen) {
        Ok(count) => {
            if count > 0 {
                tracing::info!("awaited replies cleared: {count}");
            }
        }
        Err(e) => tracing::warn!("awaited replies not checked: {e:#}"),
    }

    *last_seen = chrono::Utc::now().timestamp();

    // Next is Business: warm-up, deliverability, campaigns. Without a license
    // the mail above is already processed, and there are no campaign or warm-up emails.
    if !business_on(store) {
        return Ok(());
    }

    // Warm-up: one's own mailboxes correspond with each other, take emails out of
    // spam and teach the filter on them. It runs in the background, independently of campaigns.
    match crate::warmup::pass(store, key).await {
        Ok(0) => {}
        Ok(count) => tracing::debug!("warm-up: emails sent: {count}"),
        Err(e) => tracing::debug!("warm-up: {e:#}"),
    }

    match crate::warmup::handle_incoming(store, key, pool).await {
        Ok(0) => {}
        Ok(count) => tracing::info!("warm-up: emails processed: {count}"),
        Err(e) => tracing::debug!("warm-up: processing failed: {e:#}"),
    }

    // Deliverability: where the emails sent to oneself for checking landed, and
    // how domains look from outside: one domain per pass.
    match crate::delivery::settle_probes(store) {
        Ok(0) => {}
        Ok(count) => tracing::info!("delivery tests finished: {count}"),
        Err(e) => tracing::warn!("delivery tests not processed: {e:#}"),
    }
    match crate::delivery::refresh_stale(store).await {
        Ok(Some(found)) => {
            tracing::info!("domain {}: records and blocklists rechecked", found.domain);
            if found.newly_listed {
                tracing::warn!("domain {} is on a blocklist", found.domain);
                tell_listed(store, key, &found.domain).await;
            }
        }
        Ok(None) => {}
        Err(e) => tracing::warn!("domain not rechecked: {e:#}"),
    }

    // Own link addresses: one per pass, each at its own time. One
    // that stopped answering leaves new emails, and we say so.
    // A new release: once a day, the manifest only (the administrator sees it).
    if let Err(e) = crate::update::look(store).await {
        tracing::debug!("no word on a new release: {e:#}");
    }

    match crate::links::refresh_stale(store).await {
        Ok(Some(found)) if found.went_down => {
            tracing::warn!("link domain {} of {} stopped responding", found.host, found.domain);
            tell_link_down(store, key, &found.domain).await;
        }
        Ok(_) => {}
        Err(e) => tracing::warn!("link domain not rechecked: {e:#}"),
    }

    // Addresses are checked before the first email: bad ones are sifted out here,
    // not by bounces. Not in the demo: the check knocks on other people's mail
    // servers.
    if !crate::demo::on()
        && let Err(e) = crate::outreach::check_addresses(store).await
    {
        tracing::warn!("outreach: addresses not verified: {e:#}");
    }

    // The assistant: email first lines and reply reading, for those who turned it on.
    match crate::outreach::write_openers(store, key).await {
        Ok(0) => {}
        Ok(count) => tracing::info!("outreach: first lines written: {count}"),
        Err(e) => tracing::warn!("outreach: first lines not written: {e:#}"),
    }
    match crate::outreach::sort_replies(store, key).await {
        Ok(0) => {}
        Ok(count) => tracing::info!("outreach: replies classified: {count}"),
        Err(e) => tracing::warn!("outreach: replies not classified: {e:#}"),
    }

    for campaign in store.running_campaigns()? {
        match crate::outreach::run_campaign(store, &campaign).await {
            Ok(0) => {}
            Ok(sent) => tracing::info!("outreach '{}': emails queued: {sent}", campaign.name),
            Err(e) => tracing::warn!("outreach '{}': {e:#}", campaign.name),
        }
    }

    // Tasks created by campaigns: the recipient replied or a different decision was made about them:
    // there is nothing left to do on the task, and it is removed.
    if let Err(e) = store.sweep_prospect_tasks() {
        tracing::warn!("outreach: stale tasks not removed: {e:#}");
    }

    // Next is walking other people's sites: finding addresses and checking
    // placements. The demo is open to everyone and does not touch other sites.
    if crate::demo::on() {
        return Ok(());
    }

    // Finding addresses: one site per pass, so as not to bang on
    // other people's servers in batches. Part of the cold module.
    let finding = if crate::license::cold(&store) { store.prospects_without_email(2)? } else { Vec::new() };
    for prospect in finding {
        match crate::prospecting::find_contact(&prospect.domain).await {
            Ok(Some(contact)) => {
                store.set_prospect_email(prospect.id, &contact.email, "")?;
                store.log_event(prospect.id, "found", &format!("{} · {}", contact.email, contact.source))?;
                tracing::info!("outreach: {} → {}", prospect.domain, contact.email);
            }
            Ok(None) => {
                store.set_prospect_state(prospect.id, "lost", "not_found")?;
                store.log_event(prospect.id, "not_found", "")?;
            }
            Err(e) => {
                store.log_event(prospect.id, "check_error", &format!("{e:#}"))?;
                store.set_prospect_state(prospect.id, "lost", "not_found")?;
            }
        }
    }

    // Checking placements: both new ones and long-standing ones.
    for prospect in store.prospects_with_links(LINK_RECHECK, 3)? {
        let target = store
            .get_campaign_target(prospect.campaign_id)
            .unwrap_or_default();
        if target.is_empty() {
            continue;
        }

        match crate::prospecting::check_link(&prospect.placement_url, &target).await {
            Ok(result) => {
                let was = prospect.link_ok;
                store.set_link_result(prospect.id, result.found, &result.rel, &result.anchor)?;

                if result.found && !was {
                    store.log_event(prospect.id, "placed", &result.rel)?;
                    tracing::info!("outreach: link to {} is up", prospect.domain);
                } else if !result.found && was {
                    // The link was removed: that is exactly what the check is for.
                    store.log_event(prospect.id, "lost_link", &prospect.placement_url)?;
                    tracing::warn!("outreach: link to {} is gone", prospect.domain);
                } else if let Some(gone) = &result.gone {
                    // The promised page does not exist at all: the person should know.
                    note_once(store, prospect.id, "check_error", gone)?;
                }
            }
            Err(e) => {
                // The page did not open: the server is down, refused, or timed out.
                // We mark the attempt: the next one is in a day, as
                // after a successful one. Earlier there was no mark, and such a page
                // was checked on every pass: someone else's site got a request a
                // minute, the log an entry a minute, and the other placements
                // were not checked at all.
                store.touch_link_check(prospect.id)?;
                note_once(store, prospect.id, "check_error", &format!("{e:#}"))?;
            }
        }
    }

    Ok(())
}

/// Whether Business works (see `crate::license`). A change goes as one line into
/// the server log, not a line on every pass.
fn business_on(store: &Store) -> bool {
    use std::sync::atomic::{AtomicU8, Ordering};
    // 2 means not looked at yet.
    static WAS: AtomicU8 = AtomicU8::new(2);
    let on = crate::license::business(store);
    // A license running out takes a host's brand away with it, and a new one brings it back.
    crate::hosting::refresh(store);
    if WAS.swap(on as u8, Ordering::Relaxed) != on as u8 {
        if on {
            tracing::info!("Business is active: campaigns, newsletters and warm-up are running");
        } else {
            tracing::info!("Business is not active: campaigns, newsletters and warm-up are paused, mail works");
        }
    }
    on
}

/// Writes to the recipient log if the last entry there is not the same:
/// one and the same trouble repeated every day only clutters the log.
fn note_once(store: &Store, prospect_id: i64, kind: &str, detail: &str) -> Result<()> {
    let detail: String = detail.chars().take(400).collect();
    if store.last_event_said(prospect_id)?.is_some_and(|(was, said)| was == kind && said == detail) {
        return Ok(());
    }
    store.log_event(prospect_id, kind, &detail)
}

/// Starts the background passes. Returns control at once.
///
/// There are two, and they live apart: sync goes to other mailboxes and may
/// get stuck for a minute, while the send queue must fire within five
/// seconds. In one loop the slow one would smother the fast one.
pub fn spawn(store: Store, key: MasterKey, data_dir: PathBuf, pool: ImapPool) {
    {
        let store = store.clone();
        let key = key.clone();
        let pool = pool.clone();
        let data_dir = data_dir.clone();
        tokio::spawn(async move {
            loop {
                if let Err(e) = send_pass(&store, &key, &data_dir, &pool).await {
                    tracing::warn!("send queue: {e:#}");
                }
                if let Err(e) = wake_pass(&store, &key, &pool).await {
                    tracing::warn!("snoozed mail return: {e:#}");
                }
                if let Err(e) = draft_pass(&store, &key, &pool).await {
                    tracing::debug!("drafts not uploaded: {e:#}");
                }
                tokio::time::sleep(OUTBOX_TICK).await;
            }
        });
    }

    // Waiting for new emails: a task per mailbox. The mailbox list is reread
    // once a minute: a mailbox connected on the fly gets its own wait without
    // restarting the client. Earlier the list was taken once at startup, and
    // a new mailbox lived on once-a-minute polling until a restart.
    {
        let store2 = store.clone();
        let key2 = key.clone();
        let dir2 = data_dir.clone();
        let pool2 = pool.clone();
        tokio::spawn(async move {
            let watched: Arc<Mutex<HashSet<i64>>> = Arc::default();

            loop {
                // A short pause, so as not to start in the same second as
                // the first sync pass. Waiting longer is pointless:
                // "Inbox" is called INBOX on any server by the standard,
                // and every wait starts with a sync.
                tokio::time::sleep(Duration::from_secs(2)).await;

                match store2.all_accounts() {
                    Ok(accounts) => {
                        let hosted = hosted_watch(&store2);
                        for account in accounts {
                            if hosted.get(&account.id).is_some_and(|w| w.refused || !w.awake) {
                                continue;
                            }
                            let fresh = watched
                                .lock()
                                .map(|mut set| set.insert(account.id))
                                .unwrap_or(false);
                            if fresh {
                                spawn_idle(
                                    store2.clone(),
                                    key2.clone(),
                                    dir2.clone(),
                                    pool2.clone(),
                                    account.id,
                                    Arc::clone(&watched),
                                );
                            }
                        }
                    }
                    Err(e) => tracing::warn!("could not list mailboxes to watch: {e:#}"),
                }

                tokio::time::sleep(INTERVAL).await;
            }
        });
    }

    // Outreach lives in its own loop: it walks other sites and waits for the
    // network's answer, and mail must not be held up by that wait.
    {
        let store = store.clone();
        let key = key.clone();
        let pool = pool.clone();
        tokio::spawn(async move {
            // The reference point for replies is the moment of startup: emails that arrived
            // earlier were processed by the previous run.
            let mut last_seen = chrono::Utc::now().timestamp();
            // Retention once an hour: the period is measured in days, and a pass
            // with nothing to do is one query per folder.
            let mut kept_at = 0i64;

            let tick = outreach_tick();
            loop {
                tokio::time::sleep(tick).await;
                if let Err(e) = outreach_pass(&store, &key, &pool, &mut last_seen).await {
                    tracing::warn!("outreach: pass failed: {e:#}");
                }
                let now = chrono::Utc::now().timestamp();
                if now - kept_at >= keep_tick() {
                    kept_at = now;
                    if let Err(e) = keep_pass(&store, &key, &pool).await {
                        tracing::warn!("retention: pass failed: {e:#}");
                    }
                }
            }
        });
    }

    // Mailings in their own loop: an issue leaves over hours, and its pace must not
    // depend either on the queue of ordinary emails or on how long outreach
    // waited for someone else's site.
    {
        let store = store.clone();
        let key = key.clone();
        tokio::spawn(async move {
            let mut runs = std::collections::HashMap::new();
            let mut series = std::collections::HashMap::new();
            let mut swept_at = 0i64;
            loop {
                tokio::time::sleep(MAILING_TICK).await;
                // Mailings are Business: without a license issues and chains stand
                // where the end of the term caught them, and will continue with a key.
                if business_on(&store) {
                    match crate::mailing::pass(&store, &key, &mut runs).await {
                        Ok((sent, halted)) => {
                            if sent > 0 {
                                tracing::debug!("newsletters: emails sent: {sent}");
                            }
                            for issue in &halted {
                                tell_issue_halted(&store, &key, issue).await;
                            }
                        }
                        Err(e) => tracing::warn!("newsletters: pass failed: {e:#}"),
                    }
                    // Chains: each subscriber gets their email at their time.
                    match crate::mailing::series_pass(&store, &key, &mut series).await {
                        Ok((sent, halted)) => {
                            if sent > 0 {
                                tracing::debug!("newsletters: series emails sent: {sent}");
                            }
                            for stopped in &halted {
                                tell_issue_halted(&store, &key, stopped).await;
                            }
                        }
                        Err(e) => tracing::warn!("newsletters: series pass failed: {e:#}"),
                    }
                }
                // The site email log is needed while a bounce may still come for an email
                // and while the owner remembers it: three months. After that it
                // only piles up: a site sends them by the thousands.
                let now = chrono::Utc::now().timestamp();
                if now - swept_at >= SITE_LOG_SWEEP {
                    swept_at = now;
                    match store.forget_old_api_sends(now - SITE_LOG_KEPT) {
                        Ok(0) => {}
                        Ok(gone) => tracing::info!("website mail: old log entries removed: {gone}"),
                        Err(e) => tracing::warn!("website mail: log not cleaned: {e:#}"),
                    }
                }
            }
        });
    }

    // The weekly report in its own rare loop: once every ten minutes the client
    // looks whether Monday morning has come for anyone.
    {
        let store = store.clone();
        let key = key.clone();
        let pool = pool.clone();
        tokio::spawn(async move {
            let tick = report_tick();
            loop {
                tokio::time::sleep(tick).await;
                match crate::report::pass(&store, &key, &pool).await {
                    Ok(0) => {}
                    Ok(delivered) => tracing::info!("weekly report: delivered: {delivered}"),
                    Err(e) => tracing::warn!("weekly report: pass failed: {e:#}"),
                }
            }
        });
    }

    // Webhooks in their own loop: a foreign address answers when it likes, and neither
    // emails nor mail processing must wait for it.
    {
        let store = store.clone();
        let key = key.clone();
        tokio::spawn(async move {
            let mut swept_at = 0i64;
            loop {
                tokio::time::sleep(HOOK_TICK).await;
                match crate::hooks::pass(&store, &key).await {
                    Ok((delivered, paused)) => {
                        if delivered > 0 {
                            tracing::debug!("webhooks: delivered: {delivered}");
                        }
                        // The address has been silent for too long: the webhook is turned off, and
                        // the person must be told: they will not go to the settings
                        // screen by themselves.
                        for hook in &paused {
                            let title = if hook.name.is_empty() { hook.url.clone() } else { hook.name.clone() };
                            tell_user(&store, &key, hook.user_id, store.locale_of(hook.user_id), &title, "hooks_push_paused", "/settings#hooks",
                                      &format!("mailrust-hook-{}", hook.id)).await;
                        }
                    }
                    Err(e) => tracing::warn!("webhooks: pass failed: {e:#}"),
                }
                let now = chrono::Utc::now().timestamp();
                if now - swept_at >= 3600 {
                    swept_at = now;
                    if let Err(e) = store.forget_old_calls(now - HOOK_LOG_KEPT) {
                        tracing::warn!("webhooks: log not cleaned: {e:#}");
                    }
                    if let Err(e) = store.forget_old_api_requests(now) {
                        tracing::warn!("website API: idempotency records not cleaned: {e:#}");
                    }
                }
            }
        });
    }

    // A paid subscription renews its key by itself; see `license::renew`. Twice a day
    // is enough: the key is asked for ten days before the end, with a week of grace after it.
    {
        let store = store.clone();
        tokio::spawn(async move {
            loop {
                if let Err(e) = crate::license::renew(&store).await {
                    tracing::warn!("license: next key not fetched: {e:#}");
                }
                tokio::time::sleep(std::time::Duration::from_secs(12 * 3600)).await;
            }
        });
    }

    tokio::spawn(async move {
        let mut later = HashMap::new();
        // The first pass without delay: a freshly started client must show
        // mail at once, not a minute after startup.
        loop {
            grant_pass(&store, &key, &mut later).await;
            if let Err(e) = pass(&store, &key, &data_dir, &pool).await {
                tracing::warn!("background sync failed: {e:#}");
            }
            tokio::time::sleep(INTERVAL).await;
        }
    });
}

/// How long a draft must lie untouched before it goes to the server.
///
/// Half a minute: people type in bursts, and putting the email into IMAP on every
/// pause means filling the folder with a hundred copies of one email.
const DRAFT_QUIET: i64 = 30;

/// Sends drafts to the server so that they are visible from the phone.
///
/// The previous copy is deleted: otherwise the folder accumulates an email per
/// edit. We find it by our own header: it also stays
/// the sign that "this draft is ours".
async fn draft_pass(store: &Store, key: &MasterKey, pool: &ImapPool) -> Result<()> {
    let pending = store.drafts_to_sync(DRAFT_QUIET, 5)?;

    let accounts = store.all_accounts()?;

    for (user_id, draft) in pending {
        let account = draft
            .account_id
            .and_then(|id| accounts.iter().find(|a| a.id == id))
            .or_else(|| accounts.iter().find(|a| a.user_id == user_id));

        let Some(account) = account else {
            // The mailbox was disconnected: there is nowhere to sync to, but there is also no reason to keep
            // the draft in the queue forever.
            store.mark_draft_synced(draft.id)?;
            continue;
        };

        // A draft is put on the server on behalf of the mailbox, which means its author
        // must have the right to write to this mailbox. Otherwise someone else's mailbox id in
        // the form would turn into writing into someone else's mail.
        if !store.may_write(user_id, account.id).unwrap_or(false) {
            store.mark_draft_synced(draft.id)?;
            continue;
        }

        if let Err(e) = sync_draft(store, key, pool, account, &draft).await {
            tracing::debug!("draft {} not uploaded to the server: {e:#}", draft.id);
            continue;
        }

        store.mark_draft_synced(draft.id)?;
    }

    bury_draft_copies(store, key, pool, &accounts).await
}

/// The mark of a draft copy on the server: the value of the `X-Mailrust-Draft` header.
fn draft_tag(draft_id: i64) -> String {
    format!("mailrust-draft-{draft_id}")
}

/// Copies of one draft in the "Drafts" folder on the server.
///
/// The server searches by header as a substring: for "…-draft-5" it also returns copies
/// of drafts 50, 51, 500. Earlier what was found counted as copies of one
/// email, and editing the fifth draft erased the fifty-first from the server.
/// So each find is checked: the mark must match in full.
async fn draft_copies(
    session: &mut crate::imap::pool::Session,
    config: &ImapConfig,
    path: &str,
    draft_id: i64,
) -> Result<Vec<u32>> {
    let tag = draft_tag(draft_id);
    let found = session
        .search(config, path, &format!("HEADER X-Mailrust-Draft {tag}"))
        .await?;

    let mut exact = Vec::new();
    for uid in found {
        if let Ok(Some(raw)) = session.fetch_raw(config, path, uid).await {
            if draft_tag_of(&raw).as_deref() == Some(tag.as_str()) {
                exact.push(uid);
            }
        }
    }
    exact.sort_unstable();
    Ok(exact)
}

/// The mark from a raw email's headers.
fn draft_tag_of(raw: &[u8]) -> Option<String> {
    let head_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .or_else(|| raw.windows(2).position(|w| w == b"\n\n"))
        .unwrap_or(raw.len());

    String::from_utf8_lossy(&raw[..head_end])
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("x-mailrust-draft")
                .then(|| value.trim().to_string())
        })
}

/// Removes from the server copies of drafts that no longer exist: the email left
/// or the draft was deleted. What to remove is recorded in the database (`draft_graves`).
async fn bury_draft_copies(
    store: &Store,
    key: &MasterKey,
    pool: &ImapPool,
    accounts: &[Account],
) -> Result<()> {
    for (draft_id, account_id) in store.draft_graves(10)? {
        // The send was undone, and the draft lives in this same mailbox again: its
        // copy on the server is current, there is no reason to touch it.
        let current = store.draft_home(draft_id)? == Some(account_id);
        let Some(account) = accounts.iter().find(|a| a.id == account_id).filter(|_| !current) else {
            store.forget_draft_grave(draft_id, account_id)?;
            continue;
        };

        match bury_one(store, key, pool, account, draft_id).await {
            Ok(removed) => {
                if removed > 0 {
                    tracing::debug!("copy of draft {draft_id} removed from {}", account.email);
                }
                store.forget_draft_grave(draft_id, account_id)?;
            }
            // The server did not answer: the record stays, we will try on the next pass.
            Err(e) => tracing::debug!("copy of draft {draft_id} not removed: {e:#}"),
        }
    }

    Ok(())
}

async fn bury_one(
    store: &Store,
    key: &MasterKey,
    pool: &ImapPool,
    account: &Account,
    draft_id: i64,
) -> Result<usize> {
    // There is no folder, so there is no copy either.
    let Some(path) = store
        .list_folders(account.id)?
        .into_iter()
        .find(|f| f.role == Some(crate::store::models::FolderRole::Drafts))
        .map(|f| f.path)
    else {
        return Ok(0);
    };

    let config = crate::mailops::imap_config(store, key, account)?;
    let mut session = pool.acquire(account.id).await;

    let copies = draft_copies(&mut session, &config, &path, draft_id).await?;
    if !copies.is_empty() {
        session.purge(&config, &path, &copies).await?;
    }
    Ok(copies.len())
}

async fn sync_draft(
    store: &Store,
    key: &MasterKey,
    pool: &ImapPool,
    account: &Account,
    draft: &crate::store::drafts::Draft,
) -> Result<()> {
    let config = crate::mailops::imap_config(store, key, account)?;
    let mut session = pool.acquire(account.id).await;

    let path = crate::mailops::ensure_folder(
        store,
        &mut session,
        &config,
        account,
        crate::store::models::FolderRole::Drafts,
    )
    .await?;

    // The mark of one's own draft. By it we also find and remove the previous copy:
    // without it every edit would leave one more email in the folder.
    let tag = draft_tag(draft.id);

    // Text images go into the copy the same way they will go into the email: in another
    // mail program the draft must open with them, not with empty
    // frames pointing at our address.
    let kept = if draft.body_html.contains("<img") {
        store.draft_pictures_of(draft.id).unwrap_or_default()
    } else {
        Vec::new()
    };
    let (html, inline) = crate::api::compose::inline_pictures(&kept, &draft.body_html);

    let raw = crate::smtp::build_draft(&crate::smtp::Outgoing {
        from_name: account.label.clone(),
        from_addr: account.email.clone(),
        to: crate::smtp::parse_addresses(&draft.to),
        cc: crate::smtp::parse_addresses(&draft.cc),
        bcc: crate::smtp::parse_addresses(&draft.bcc),
        subject: draft.subject.clone(),
        text: draft.body.clone(),
        html,
        inline,
        in_reply_to: draft.in_reply_to.clone(),
        references: draft.refs.clone(),
        attachments: Vec::new(),
        // A draft does not ask for receipts: the email has not left yet.
        want_receipt: false,
        auto_reply: false,
        ..Default::default()
    }, &tag)?;

    // First we put the new one, then remove the old one: on a connection break it is better to have
    // two copies of the draft than none.
    session.append_draft(&config, &path, &raw).await?;

    // The freshest copy has the biggest UID, and that is the one we keep.
    if let Ok(copies) = draft_copies(&mut session, &config, &path, draft.id).await {
        if copies.len() > 1 {
            session.purge(&config, &path, &copies[..copies.len() - 1]).await.ok();
        }
    }

    Ok(())
}

/// Sends the emails whose time has come.
async fn send_pass(store: &Store, key: &MasterKey, data_dir: &PathBuf, pool: &ImapPool) -> Result<()> {
    let due = store.take_due_mail(OUTBOX_BATCH)?;
    if due.is_empty() {
        return Ok(());
    }

    let accounts = store.all_accounts()?;

    for mail in due {
        let campaign = mail.kind == "campaign";
        // Emails not written by a person: a site email and a service one
        // (a subscription confirmation). They are not in "Outbox", and an undelivered
        // one does not stay hanging there: a site email's fate is remembered by its own
        // record, and for a confirmation the person will come to the form again.
        let site = mail.kind == "api";
        let machine = site || mail.kind == "service";

        let Some(account) = accounts.iter().find(|a| a.id == mail.account_id) else {
            let why = crate::i18n::told("told_no_mailbox");
            let said = why.to_string();
            store.mark_failed(mail.id, &crate::problem::pack(&anyhow::Error::new(why)), RETRY_AFTER, 0)?;
            if site {
                if let Some(send) = store.api_failed(mail.id, &said)? {
                    crate::hooks::email(store, &send, "email.failed", &said);
                }
            }
            if machine {
                store.forget_sent_mail(mail.id)?;
            }
            continue;
        };

        // Hosting mode: a customer's mailbox that used up its emails for the day waits
        // until tomorrow; the email is not lost and no attempt is spent.
        if !crate::hosting::may_send(store, account.id) {
            let why = anyhow::Error::new(crate::i18n::told("told_hosting_limit"));
            store.defer_mail(mail.id, crate::hosting::tomorrow(), &crate::problem::pack(&why))?;
            continue;
        }

        match deliver(store, key, data_dir, pool, account, &mail).await {
            Ok(()) => {
                crate::hosting::spent(store, account.id, mail.recipients.len());
                tracing::info!(
                    "email '{}' sent from {} to {}",
                    mail.subject,
                    account.email,
                    mail.recipients.join(", ")
                );
                store.mark_sent(mail.id)?;
                // A service email (a subscription confirmation) and a site email
                // need no trace in the queue: there are thousands of them. A site email's
                // fate is remembered by its own record.
                if site {
                    if let Some(send) = store.api_sent(mail.id)? {
                        crate::hooks::email(store, &send, "email.sent", "");
                    }
                }
                if machine {
                    store.forget_sent_mail(mail.id)?;
                }
                if campaign {
                    if let Err(e) = crate::outreach::on_sent(store, mail.id) {
                        tracing::warn!("outreach: send not recorded: {e:#}");
                    }
                }
            }
            Err(e) => {
                tracing::warn!("email '{}' not sent: {e:#}", mail.subject);
                let said = format!("{e:#}");
                // For a campaign email, a site email and a subscription confirmation
                // the server's final refusal ("no such mailbox")
                // is pointless to repeat: five attempts are five refusals
                // counted against the sender.
                let attempts = if (campaign || machine) && said.contains("Code: 5") { 0 } else { MAX_SEND_ATTEMPTS };
                let gave_up = store.mark_failed(mail.id, &crate::problem::pack(&e), RETRY_AFTER, attempts)?;
                if site && gave_up {
                    // The refusal is recorded for the site email; "no such mailbox" also
                    // puts the address on the stop list: the site will no longer write to it.
                    if let Some(send) = store.api_failed(mail.id, &said)? {
                        if crate::bounce::judge(550, "", &said) == crate::bounce::Fate::Hard && said.contains("Code: 5") {
                            store.suppress(send.user_id, &send.to_addr, "bounced", &said)?;
                        }
                        crate::hooks::email(store, &send, "email.failed", &said);
                    }
                }
                if machine && gave_up {
                    store.forget_sent_mail(mail.id)?;
                }
                if campaign && gave_up {
                    match crate::outreach::on_failed(store, mail.id, &said) {
                        Ok(Some(halted)) => tell_halted(store, key, &halted).await,
                        Ok(None) => {}
                        Err(e) => tracing::warn!("outreach: failure not recorded: {e:#}"),
                    }
                }
            }
        }
    }

    Ok(())
}

/// Hands one email over to the server and puts a copy into "Sent".
async fn deliver(
    store: &Store,
    key: &MasterKey,
    data_dir: &PathBuf,
    pool: &ImapPool,
    account: &Account,
    mail: &crate::store::outbox::Queued,
) -> Result<()> {
    let config = crate::mailops::smtp_config(store, key, account)?;

    crate::smtp::send_raw(&config, &account.email, &mail.recipients, &mail.raw).await?;

    // A service email and a site email are not written by a person: a copy of every
    // subscription confirmation and every "order received" would flood
    // "Sent".
    if matches!(mail.kind.as_str(), "service" | "api") {
        return Ok(());
    }

    // A copy into "Sent". The email has already left, so a failure here is a reason
    // for a log entry, not an error: otherwise it would go out a second time.
    // The "blind copy" line is added to one's own copy: it did not go
    // to the recipients, and without it the sender cannot later learn whom the email went to blindly.
    let copy = crate::smtp::sent_copy(&mail.raw, &mail.recipients);
    if let Err(e) = save_to_sent(store, key, data_dir, pool, account, &copy).await {
        tracing::warn!("copy not saved to Sent: {e:#}");
    }

    // A reply means it is time to mark the original email "answered": both
    // with us and on the server, so that the phone and other programs see it.
    if let Err(e) = mark_answered(store, key, pool, account, &mail.raw).await {
        tracing::debug!("answered flag not set: {e:#}");
    }

    Ok(())
}

/// Marks as "answered" the email a reply was just sent to.
///
/// Which email it is, the reply itself says: the In-Reply-To header carries
/// its Message-ID.
async fn mark_answered(
    store: &Store,
    key: &MasterKey,
    pool: &ImapPool,
    account: &Account,
    raw: &[u8],
) -> Result<()> {
    let Some(parsed) = mail_parser::MessageParser::default().parse(raw) else {
        return Ok(());
    };
    let Some(original) = parsed
        .in_reply_to()
        .as_text_list()
        .and_then(|list| list.first().map(|s| s.to_string()))
    else {
        return Ok(());
    };

    let Some(target) = store.target_by_message_id(account.id, &original)? else {
        return Ok(());
    };

    let config = crate::mailops::imap_config(store, key, account)?;
    let mut session = pool.acquire(account.id).await;
    crate::mailops::set_flag(
        store,
        &mut session,
        &config,
        &target.folder_path,
        &[target.uid],
        &[target.id],
        "\\Answered",
        crate::store::models::Flags::ANSWERED,
        true,
    )
    .await
}

async fn save_to_sent(
    store: &Store,
    key: &MasterKey,
    data_dir: &PathBuf,
    pool: &ImapPool,
    account: &Account,
    raw: &[u8],
) -> Result<()> {
    let config = crate::mailops::imap_config(store, key, account)?;
    let path = {
        let mut session = pool.acquire(account.id).await;
        let path = crate::mailops::ensure_folder(
            store,
            &mut session,
            &config,
            account,
            crate::store::models::FolderRole::Sent,
        )
        .await?;

        session.append(&config, &path, raw).await?;
        path
    };

    // The email has just landed in "Sent" on the server: we show it
    // there and with us at once. Earlier it appeared with the next pass, and
    // for up to a minute the person could not find their own email. If a full pass
    // over the mailbox is running, we do not interfere: it will go through this folder anyway.
    let lock = sync_lock(account.id);
    if let (Ok(_pass), Ok(Some(folder_id))) = (lock.try_lock(), store.folder_id_by_path(account.id, &path)) {
        let known = move |_: &crate::imap::MailboxState| -> Result<i64> { Ok(folder_id) };
        let role = Some(crate::store::models::FolderRole::Sent);
        if let Err(e) = sync_path(store, data_dir, pool, &config, account, &path, role, &known).await {
            tracing::debug!("Sent of {} not synced right away: {e:#}", account.email);
        }
    }

    Ok(())
}

/// Returns to the inbox the emails whose snooze time has run out.
///
/// A returned email becomes unread, on the server too. Otherwise
/// the very first flag sync would give it back "read", and an email
/// snoozed for a reminder would come back silently.
async fn wake_pass(store: &Store, key: &MasterKey, pool: &ImapPool) -> Result<()> {
    let woken = store.wake_snoozed()?;
    if woken.is_empty() {
        return Ok(());
    }
    tracing::info!("snoozed emails returned: {}", woken.len());

    let accounts = store.all_accounts()?;
    let mut groups: HashMap<(i64, String), Vec<u32>> = HashMap::new();
    for target in store.targets_by_ids(&woken)? {
        groups
            .entry((target.account_id, target.folder_path))
            .or_default()
            .push(target.uid);
    }

    for ((account_id, path), uids) in groups {
        let Some(account) = accounts.iter().find(|a| a.id == account_id) else {
            continue;
        };
        let config = crate::mailops::imap_config(store, key, account)?;
        let mut session = pool.acquire(account_id).await;
        if let Err(e) = session.set_flags(&config, &path, &uids, "\\Seen", false).await {
            tracing::warn!(
                "mailbox {}: returned emails not marked unread on the server: {e:#}",
                account.email
            );
        }
    }

    Ok(())
}

async fn pass(store: &Store, key: &MasterKey, data_dir: &PathBuf, pool: &ImapPool) -> Result<()> {
    // A database copy. Once a day: it holds everything that cannot be restored
    // from anywhere: keys, mailbox passwords, the second factor. Before the first launch
    // there is nothing to copy: the check would reject an empty copy, and the log
    // of a fresh installation would complain about a copy failure every minute.
    if crate::backup::due(data_dir) && store.count_users().unwrap_or(0) > 0 {
        // Index statistics once a day, in the same step: emails keep arriving,
        // and without fresh statistics counters on a big mailbox are slow again.
        store.optimize().ok();
        let db = store.path().to_path_buf();
        let dir = data_dir.clone();
        match tokio::task::spawn_blocking(move || crate::backup::make(&db, &dir)).await {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => tracing::warn!("database backup failed: {e:#}"),
            Err(e) => tracing::warn!("backup task crashed: {e}"),
        }
    }

    // Hosting mode: what the host is billed for is written down once an hour.
    static NOTED: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
    let now = chrono::Utc::now().timestamp();
    if now - NOTED.load(std::sync::atomic::Ordering::Relaxed) >= 3600 {
        NOTED.store(now, std::sync::atomic::Ordering::Relaxed);
        crate::hosting::note_usage(store);
        // A hosting partner's key reports usage; in its own task, not to hold up the mail.
        let reporter = store.clone();
        tokio::spawn(async move {
            if let Err(e) = crate::license::report_usage(&reporter).await {
                tracing::warn!("license: usage not reported: {e:#}");
            }
        });
    }

    let hosted = hosted_watch(store);
    for account in store.all_accounts()? {
        if let Some(watch) = hosted.get(&account.id) {
            // The server refused its password: knocking with it again would get mailrust
            // banned by the host's fail2ban. The person's next sign-in brings it back.
            if watch.refused {
                continue;
            }
            // Nobody uses it lately: synced now and then, not every minute.
            if !watch.awake && account.last_sync_at.is_some_and(|at| now - at < RESTING_SYNC) {
                continue;
            }
        }
        // The service's permission was revoked: the server will answer "not letting you in", and instead of
        // its words the mailbox says its own: "sign in again".
        if grant_revoked(store, &account) {
            let why = anyhow::Error::new(crate::i18n::told("told_oauth_revoked"));
            store.set_account_error(account.id, Some(&crate::problem::pack(&why))).ok();
            continue;
        }
        if let Err(e) = sync_account(store, key, data_dir, pool, &account).await {
            tracing::warn!("mailbox {}: {e:#}", account.email);
            // The error is shown in the interface: a silently broken
            // sync looks like "there are simply no emails".
            // Packed: on screen it unfolds in the language of whoever
            // opens the settings; see `problem`.
            store.set_account_error(account.id, Some(&crate::problem::pack(&e))).ok();
            if hosted.contains_key(&account.id) {
                check_refused(store, key, pool, &account).await;
            }
        } else {
            store.set_account_error(account.id, None).ok();
        }

        apply_rules(store, key, pool, &account).await;
    }
    Ok(())
}

/// The mailbox signs in by a service's permission, and it was revoked: until the person
/// signs in again, it cannot get to the server.
fn grant_revoked(store: &Store, account: &Account) -> bool {
    account.by_grant() && store.oauth_grant(account.id).ok().flatten().is_some_and(|grant| !grant.failed.is_empty())
}

/// Refreshes the short-lived keys of mailboxes that sign in by permission (Gmail,
/// Microsoft 365).
///
/// A short-lived key lives an hour. A new one is taken in advance, ten minutes before
/// expiry: a connection opened with the old key is not dropped by the service at that
/// moment, and the next one opens with the new one. It runs before every
/// sync pass: after downtime (a restart, a night without a network)
/// mailboxes first get a fresh key and only then go for mail.
///
/// `later` says to whom and until which minute not to repeat: the sign-in service did not
/// answer, and knocking on it once a minute is pointless.
async fn grant_pass(store: &Store, key: &MasterKey, later: &mut HashMap<i64, i64>) {
    let now = chrono::Utc::now().timestamp();
    let due = match store.oauth_due(key, now + GRANT_AHEAD) {
        Ok(due) => due,
        Err(e) => {
            tracing::warn!("sign-in tokens not read: {e:#}");
            return;
        }
    };
    for (account_id, provider_id, refresh) in due {
        if later.get(&account_id).is_some_and(|until| *until > now) {
            continue;
        }
        let Some(provider) = crate::oauth::provider(&provider_id) else { continue };
        let app = match store.oauth_app(key, provider.id) {
            Ok(Some(app)) => app,
            // The application was removed from the settings: there is nothing to refresh the key with.
            _ => {
                tracing::warn!("mailbox {account_id}: sign-in with {} is not set up, token cannot be refreshed", provider.name);
                later.insert(account_id, now + GRANT_RETRY);
                continue;
            }
        };
        match provider.refresh(&app, &refresh).await {
            Ok(tokens) => {
                later.remove(&account_id);
                let saved = store.save_oauth_tokens(key, account_id, provider.id, &tokens.access, tokens.refresh.as_deref(), now + tokens.expires_in);
                match saved {
                    Ok(()) => tracing::debug!("mailbox {account_id}: {} token refreshed", provider.name),
                    Err(e) => tracing::warn!("mailbox {account_id}: new token not saved: {e:#}"),
                }
            }
            Err(crate::oauth::Refused::Revoked(said)) => {
                tracing::warn!("mailbox {account_id}: {} access revoked: {said}", provider.name);
                store.oauth_failed(account_id, &said).ok();
            }
            Err(crate::oauth::Refused::Later(said)) => {
                tracing::warn!("mailbox {account_id}: {} did not refresh the token: {said}", provider.name);
                later.insert(account_id, now + GRANT_RETRY);
            }
        }
    }
}

/// Sorts a mailbox's new mail by rules.
///
/// It runs after the same mailbox's sync, not as a separate loop: an email
/// must be in place before the person sees it, and an extra pass
/// over all mailboxes is not needed for that.
async fn apply_rules(store: &Store, key: &MasterKey, pool: &ImapPool, account: &Account) {
    match crate::rules::apply_for_account(store, key, pool, account).await {
        Ok(0) => {}
        Ok(count) => tracing::info!("mailbox {}: rules applied: {count}", account.email),
        Err(e) => tracing::warn!("mailbox {}: rules failed: {e:#}", account.email),
    }
}

/// A lock on a mailbox pass.
///
/// There are two kinds of passes (scheduled and on a server signal), and if
/// they came at once, both would sync the same folders and download the same
/// emails. The lock puts them in a queue. It does not hinder the interface: that
/// takes the connection itself, and here it is busy only for the duration of a step.
fn sync_lock(account_id: i64) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<i64, Arc<tokio::sync::Mutex<()>>>>> = OnceLock::new();
    let map = LOCKS.get_or_init(Default::default);
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    Arc::clone(guard.entry(account_id).or_default())
}

async fn sync_account(
    store: &Store,
    key: &MasterKey,
    data_dir: &PathBuf,
    pool: &ImapPool,
    account: &Account,
) -> Result<()> {
    let lock = sync_lock(account.id);
    let _pass = lock.lock().await;

    // A mailbox from earlier versions: first we find out which certificate to trust.
    let settled;
    let account = if crate::trust::awaits(account) {
        settled = crate::trust::settle(store, account).await;
        &settled
    } else {
        account
    };

    let config = crate::mailops::imap_config(store, key, account)?;

    let folders = {
        let mut session = pool.acquire(account.id).await;

        // Mailbox quota: we ask in the same round. The server may not
        // support it: then we simply do not show it.
        match session.quota(&config, "INBOX").await {
            Ok(Some((used, total))) => {
                store.set_quota(account.id, used, total).ok();
            }
            Ok(None) => {}
            Err(e) => tracing::debug!("quota not read: {e:#}"),
        }

        // The folder list is updated on every pass: folders are created and
        // renamed from other mail programs, and the only way to learn about it
        // is to ask.
        session.list_folders(&config).await?
    };

    // Folders no longer on the server are removed together with their emails:
    // otherwise a folder deleted from the phone would hang in the list forever, and its
    // emails would be found by search and not open. The same with a folder
    // that stopped opening or turned out to be a view of the same emails
    // (Gmail's "All Mail"): we will not sync it, and there is no point keeping its
    // previous content.
    let live: Vec<&str> = folders.iter().filter(|f| f.selectable).map(|f| f.path.as_str()).collect();
    match store.forget_stale_folders(account.id, &live) {
        Ok(0) => {}
        Ok(gone) => tracing::info!("mailbox {}: vanished folders removed: {gone}", account.email),
        Err(e) => tracing::warn!("mailbox {}: vanished folders not removed: {e:#}", account.email),
    }

    for folder in &folders {
        if !folder.selectable {
            continue;
        }
        if let Err(e) = sync_one_folder(store, data_dir, pool, &config, account, folder).await {
            tracing::warn!("folder {} not synced: {e:#}", folder.path);
        }
    }

    Ok(())
}

/// Syncs one folder, giving the connection away between steps.
async fn sync_one_folder(
    store: &Store,
    data_dir: &PathBuf,
    pool: &ImapPool,
    config: &ImapConfig,
    account: &Account,
    folder: &crate::imap::FolderInfo,
) -> Result<()> {
    // The sync is one round: open the folder, remove what disappeared, catch up
    // the flags, learn what is missing. The folder record is created by its
    // state, which is known only after opening.
    let folder_of = |state: &crate::imap::MailboxState| -> Result<i64> {
        let (folder_id, _) = store.upsert_folder(
            account.id,
            &folder.path,
            &folder.display_name,
            &folder.delimiter,
            folder.role,
            folder.selectable,
            state.uid_validity,
        )?;
        Ok(folder_id)
    };

    sync_path(store, data_dir, pool, config, account, &folder.path, folder.role, &folder_of).await
}

/// Syncs and downloads the rest of one folder by its path. The folder record is given by
/// the caller: the pass creates it by the state from the server, while the catch-up after
/// sending takes an already known one.
#[allow(clippy::too_many_arguments)]
async fn sync_path(
    store: &Store,
    data_dir: &PathBuf,
    pool: &ImapPool,
    config: &ImapConfig,
    account: &Account,
    path: &str,
    role: Option<crate::store::models::FolderRole>,
    folder_of: &(dyn Fn(&crate::imap::MailboxState) -> Result<i64> + Send + Sync),
) -> Result<()> {
    let (folder_id, scan) = {
        let mut session = pool.acquire(account.id).await;
        session.scan_folder(config, store, path, folder_of).await?
    };

    if scan.missing.is_empty() {
        return Ok(());
    }

    let mut report = sync::SyncReport::default();
    for chunk in scan.missing.chunks(sync::BATCH) {
        // The connection is taken for one portion: between portions the interface
        // uses it.
        let mut session = pool.acquire(account.id).await;
        let part = session
            .fetch_messages(config, store, data_dir, account.id, path, folder_id, chunk)
            .await?;
        report.fetched += part.fetched;
        report.errors += part.errors;
        report.senders.extend(part.senders);
    }

    // Site icons for new senders, now, while the email has just
    // arrived. Spam does not count: nobody will see its icons, and going to
    // addresses from spam is an extra risk.
    if role != Some(crate::store::models::FolderRole::Junk) {
        crate::logos::warm(data_dir.clone(), std::mem::take(&mut report.senders));
    }

    // "Synced up to here" is set only if everything landed: otherwise
    // the next pass would decide there is nothing left to download.
    if report.errors == 0 {
        sync::settle(store, folder_id, scan.uid_next)?;
    } else {
        store.refresh_folder_counts(folder_id)?;
    }

    tracing::info!(
        "{} · {}: fetched {}{}",
        account.email,
        path,
        report.fetched,
        if report.errors > 0 { format!(", not saved {}", report.errors) } else { String::new() }
    );

    Ok(())
}



/// Reads attachment text into the search index.
///
/// An email is marked processed in any case, even when no text was
/// found: otherwise images and archives would be parsed on every round forever.
fn read_attachments(store: &Store, limit: i64) -> anyhow::Result<usize> {
    let mut done = 0usize;

    for (id, path) in store.messages_with_files(limit)? {
        let Ok(raw) = std::fs::read(&path) else {
            store.mark_files_read(id)?;
            continue;
        };

        let text = crate::docs::text_of_attachments(&raw);
        if !text.is_empty() {
            store.append_search_text(id, &text)?;
            done += 1;
        }
        store.mark_files_read(id)?;
    }

    Ok(done)
}


/// Records the file lists of emails downloaded before the list row
/// learned to show files as chips. Sync writes the list for new emails
/// itself; here the old ones are caught up, a little on every round.
fn list_files(store: &Store, limit: i64) -> anyhow::Result<usize> {
    let mut done = 0usize;
    for (id, path) in store.messages_without_files(limit)? {
        // The email disappeared from disk: we write an empty list: otherwise it
        // would be lifted from the database on every round forever.
        let files = std::fs::read(&path)
            .map(|raw| crate::mailview::listed_files_json(&raw))
            .unwrap_or_else(|_| "[]".into());
        store.set_files(id, &files)?;
        done += 1;
    }
    Ok(done)
}

/// Moves invitations from emails into the calendar.
fn read_invites(store: &Store, limit: i64) -> anyhow::Result<usize> {
    let mut added = 0usize;

    // Emails go from old to new: a meeting reschedule comes later than
    // the invitation and must lie on top of it, not the other way round.
    for (message_id, users, path) in store.messages_with_invites(limit)? {
        let invite = std::fs::read(&path)
            .ok()
            .and_then(|raw| crate::mailview::calendar_part(&raw))
            .and_then(|part| crate::ics::parse(&part));

        if let Some(invite) = invite {
            // The meeting goes into the calendar of everyone the mailbox is open to.
            for user_id in users {
                store.upsert_event(user_id, Some(message_id), &invite)?;
            }
            added += 1;
        }

        // We mark it in any case: an email that did not parse now
        // will not parse in a minute either.
        store.mark_invite_read(message_id)?;
    }

    Ok(added)
}


/// Sends notifications about new emails to subscribed devices.
///
/// We write about the email, not "you have something new": a notification without a subject
/// forces opening mail to understand whether it was worth opening.
async fn notify_devices(store: &Store, key: &MasterKey, since: i64) -> anyhow::Result<usize> {
    let users = store.users_with_push()?;
    if users.is_empty() {
        return Ok(0);
    }

    let (public, secret) = store.push_keys(key)?;
    // The delivery service address was sent by the browser on subscribing, which means it
    // came from outside. The client goes only to public addresses (see `outbound`).
    let client = crate::outbound::client(std::time::Duration::from_secs(15), "mailrust/0.1")?;

    let mut sent = 0usize;

    for user_id in users {
        // Only about fresh mail: a migrated archive is also "new" in the index,
        // but there is no point waking the phone with it.
        let recent = chrono::Utc::now().timestamp() - crate::store::models::FRESH_MAIL_SECS;
        let fresh = store.fresh_since(user_id, since, recent, 5, !store.notify_all(user_id))?;
        if fresh.is_empty() {
            continue;
        }

        // A batch of emails is folded into one notification: three pop-ups in a row
        // annoy more than they help. There are no words of our own in it, only
        // the sender and the subject of the freshest email, and for the rest a number:
        // background work does not know the person's language, and "new emails: 3" on
        // a phone with a Russian interface would be foreign text.
        let mail = &fresh[0];
        let title = if mail.from_name.is_empty() {
            mail.from_addr.clone()
        } else {
            mail.from_name.clone()
        };
        let body = if fresh.len() == 1 {
            mail.subject.clone()
        } else {
            format!("{} (+{})", mail.subject, fresh.len() - 1)
        };

        let payload = serde_json::json!({
            "title": title,
            "body": body,
            "tag": format!("mailrust-{}", fresh[0].id),
            "url": "/mail",
        })
        .to_string();

        sent += push_to(store, &client, (&public, &secret), user_id, &payload).await?;
    }

    Ok(sent)
}

/// Sends one notification to all of a person's devices. Returns to
/// how many devices it went.
async fn push_to(
    store: &Store,
    client: &reqwest::Client,
    (public, secret): (&str, &str),
    user_id: i64,
    payload: &str,
) -> anyhow::Result<usize> {
    // Responsible for these notifications is the person's own address: the delivery
    // service writes to it if something goes wrong.
    let contact = std::env::var("MAILRUST_CONTACT").ok().filter(|v| v.contains('@')).unwrap_or_else(|| {
        store
            .list_accounts(user_id)
            .ok()
            .and_then(|accounts| accounts.first().map(|a| a.email.clone()))
            .unwrap_or_else(|| "postmaster@localhost".to_string())
    });

    let mut sent = 0usize;
    for (id, subscription) in store.push_subs(user_id)? {
        match crate::push::send(client, &subscription, secret, &contact, public, payload).await {
            Ok(crate::push::Outcome::Sent) => {
                store.touch_push_sub(id).ok();
                sent += 1;
            }
            // The device no longer exists: we remove it, otherwise the queue piles up
            // dead addresses and goes to them in vain every time.
            Ok(crate::push::Outcome::Gone) => {
                tracing::info!("push subscription {id} is no longer valid, removing");
                store.drop_push_sub(id).ok();
            }
            Err(e) => tracing::warn!("notification not delivered: {e:#}"),
        }
    }
    Ok(sent)
}

/// One notification to a person: a title, a word from the dictionary in their language and
/// the address that opens on a click.
async fn tell(
    store: &Store,
    key: &MasterKey,
    user_id: i64,
    lang: &str,
    (title, word, url, tag): (&str, &str, &str, &str),
) -> anyhow::Result<usize> {
    if store.push_subs(user_id)?.is_empty() {
        return Ok(0);
    }
    let (public, secret) = store.push_keys(key)?;
    let client = crate::outbound::client(std::time::Duration::from_secs(15), "mailrust/0.1")?;
    let payload = serde_json::json!({
        "title": title,
        "body": crate::i18n::dictionary(lang).get(word).cloned().unwrap_or_default(),
        "tag": tag,
        "url": url,
    })
    .to_string();
    push_to(store, &client, (&public, &secret), user_id, &payload).await
}

/// Tells the person that a campaign stopped by itself.
///
/// The campaign screen will say the same, but one has to go there, while the emails have stopped
/// already. The words are in the campaign's language: background work has no interface
/// language, and the person created the campaign in theirs.
async fn tell_halted(store: &Store, key: &MasterKey, campaign: &crate::store::outreach::Campaign) {
    let about = (
        campaign.name.as_str(),
        "outreach_push_halted",
        &*format!("/outreach?id={}", campaign.id),
        &*format!("mailrust-campaign-{}", campaign.id),
    );
    if let Err(e) = tell(store, key, campaign.user_id, &campaign.lang, about).await {
        tracing::warn!("outreach: could not notify about the stopped campaign: {e:#}");
    }
}

/// Tells the person that a mailing issue stopped by itself, in the list's
/// language, with the issue subject as the title.
async fn tell_issue_halted(store: &Store, key: &MasterKey, halted: &crate::mailing::Halted) {
    // The chain stopped, not an issue: we call to the list screen: the reason and
    // the "turn on" button are there.
    if halted.issue.in_series() {
        let about = (
            halted.list.name.as_str(),
            "mailing_push_series_halted",
            &*format!("/mailings?list={}#series", halted.list.id),
            &*format!("mailrust-series-{}", halted.list.id),
        );
        if let Err(e) = tell(store, key, halted.list.user_id, &halted.list.lang, about).await {
            tracing::warn!("newsletters: could not notify about the stopped series: {e:#}");
        }
        return;
    }
    let title = if halted.issue.subject.trim().is_empty() { halted.list.name.as_str() } else { halted.issue.subject.as_str() };
    let about = (
        title,
        "mailing_push_halted",
        &*format!("/mailings/issue?id={}", halted.issue.id),
        &*format!("mailrust-issue-{}", halted.issue.id),
    );
    if let Err(e) = tell(store, key, halted.list.user_id, &halted.list.lang, about).await {
        tracing::warn!("newsletters: could not notify about the stopped issue: {e:#}");
    }
}

/// A notification to a team member from a page handler: "an email was assigned
/// to you", "you were mentioned". A failure goes to the log: the action it is
/// sent for is already done.
pub async fn tell_user(store: &Store, key: &MasterKey, user_id: i64, lang: &str, title: &str, word: &str, url: &str, tag: &str) {
    if let Err(e) = tell(store, key, user_id, lang, (title, word, url, tag)).await {
        tracing::warn!("notification to user {user_id} not sent: {e:#}");
    }
}

/// Tells everyone with a mailbox on the domain that the domain or its
/// server's address got onto a blacklist.
async fn tell_listed(store: &Store, key: &MasterKey, domain: &str) {
    let people = match store.people_of_domain(domain) {
        Ok(people) => people,
        Err(e) => {
            tracing::warn!("no one to notify about the blocklist: {e:#}");
            return;
        }
    };
    let tag = format!("mailrust-domain-{domain}");
    for (user_id, lang) in people {
        if let Err(e) = tell(store, key, user_id, &lang, (domain, "delivery_push_listed", "/delivery", &tag)).await {
            tracing::warn!("could not notify about the blocklist: {e:#}");
        }
    }
}

/// Tells those who write from the domain that its link address stopped
/// answering: new emails go with links through the shared address, while links in
/// emails already sent do not open: it must be fixed now, not when someone notices.
async fn tell_link_down(store: &Store, key: &MasterKey, domain: &str) {
    let people = match store.people_of_domain(domain) {
        Ok(people) => people,
        Err(e) => {
            tracing::warn!("no one to notify about the link domain: {e:#}");
            return;
        }
    };
    let tag = format!("mailrust-link-{domain}");
    for (user_id, lang) in people {
        if let Err(e) = tell(store, key, user_id, &lang, (domain, "link_push_down", "/delivery", &tag)).await {
            tracing::warn!("could not notify about the link domain: {e:#}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_draft_mark_is_read_whole_not_by_its_start() {
        let fifth = b"From: a@x.test\r\nX-Mailrust-Draft: mailrust-draft-5\r\nSubject: s\r\n\r\nbody";
        let fifty = b"From: a@x.test\r\nx-mailrust-draft:  mailrust-draft-51 \r\n\r\nbody";

        assert_eq!(draft_tag_of(fifth).as_deref(), Some("mailrust-draft-5"));
        assert_eq!(draft_tag_of(fifty).as_deref(), Some("mailrust-draft-51"));
        // For a search for "…-5" the server returns both emails; only the first one
        // must count as a copy of the fifth draft.
        assert_eq!(draft_tag(5), "mailrust-draft-5");
        assert_ne!(draft_tag_of(fifty).as_deref(), Some(draft_tag(5).as_str()));

        // A line in the email body does not count as a mark.
        let quoted = b"Subject: s\r\n\r\nX-Mailrust-Draft: mailrust-draft-5\r\n";
        assert_eq!(draft_tag_of(quoted), None);
    }
}
