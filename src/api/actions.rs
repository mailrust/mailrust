// SPDX-License-Identifier: AGPL-3.0-only
//! Actions on selected emails.
//!
//! Everything goes through one form: tick the emails, press a button: an ordinary POST.
//! Hotkeys and mouse selection work on top of this, not instead of it,
//! so mail stays manageable even without working JS.
//!
//! The operations themselves live in `mailops`: the very same ones are needed by mail
//! sorting rules, and there must be no second copy of them here.

use anyhow::Result;
use axum::extract::State;
use axum::response::{IntoResponse, Redirect, Response};
use axum_extra::extract::cookie::CookieJar;
use chrono::{Datelike, Days, TimeZone, Timelike};

use crate::when::Local;
use serde::Deserialize;

use super::undo::Revert;
use super::{AppState, current_user, urlencode};
use crate::mailops;
use crate::store::messages::ActionTarget;
use crate::store::models::{Flags, FolderRole};
use crate::store::users::{Account, User};

/// What we do with the selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Read,
    Unread,
    Flag,
    Unflag,
    Archive,
    Spam,
    NotSpam,
    /// Back to the inbox, from the archive or a custom folder. It differs from "not spam"
    /// in that the spam filter does not learn from it.
    Inbox,
    Trash,
    /// Delete from the server for good, without the trash and without return.
    Purge,
    /// Snooze until a time computed from the person's choice.
    Snooze(i64),
    /// Return a snoozed email to the inbox right now.
    Unsnooze,
    /// Set or remove a label.
    Label(i64),
    Unlabel(i64),
    /// Move to a custom folder on the server.
    MoveTo(i64),
    /// Retrain the spam filter: `true` means "this is spam", `false` "this is not spam".
    /// It does not come from the form; only undo needs it: returning an email from spam
    /// is not enough, the filter already remembered it as spam.
    Learn(bool),
    /// Remove the block from the senders of these emails. Also only for undo:
    /// "block" creates a rule, and returning one email from spam
    /// is not enough: the next one from the same person would go there too.
    Unblock,
    /// A shared mailbox: assign a conversation to a person, and remove the assignment.
    Assign(i64),
    Unassign,
}

impl Action {
    /// Parses the action name. The second parameter is a detail: the snooze
    /// time or a label id.
    fn parse(raw: &str, detail: &str) -> Option<Self> {
        Some(match raw {
            "read" => Self::Read,
            "unread" => Self::Unread,
            "flag" => Self::Flag,
            "unflag" => Self::Unflag,
            "move" => Self::MoveTo(detail.parse().ok()?),
            "archive" => Self::Archive,
            "spam" => Self::Spam,
            "not-spam" => Self::NotSpam,
            "inbox" => Self::Inbox,
            "trash" => Self::Trash,
            "purge" => Self::Purge,
            "snooze" => Self::Snooze(snooze_until(detail)?),
            "unsnooze" => Self::Unsnooze,
            "label" => Self::Label(detail.trim().parse().ok()?),
            "unlabel" => Self::Unlabel(detail.trim().parse().ok()?),
            "assign" => Self::Assign(detail.trim().parse().ok().filter(|id| *id > 0)?),
            "unassign" => Self::Unassign,
            _ => return None,
        })
    }

    /// Where to move the email. `None` means the action only changes flags.
    fn destination(&self) -> Option<FolderRole> {
        match self {
            Self::Archive => Some(FolderRole::Archive),
            Self::Spam => Some(FolderRole::Junk),
            Self::NotSpam | Self::Inbox => Some(FolderRole::Inbox),
            Self::Trash => Some(FolderRole::Trash),
            _ => None,
        }
    }

    /// Whether the action removes the email from the list it stood in. After
    /// that there is no point showing the open email, and the next one
    /// can be opened.
    fn takes_away(&self) -> bool {
        matches!(
            self,
            Self::Archive | Self::Spam | Self::NotSpam | Self::Inbox | Self::Trash | Self::Purge | Self::MoveTo(_) | Self::Snooze(_)
        )
    }

    /// Whether the action applies to the whole conversation when done on its
    /// row. Removing, reading, snoozing, labelling are about the
    /// whole conversation. The flag and "unread" are about one email: they
    /// mark exactly the one people want to come back to.
    fn whole_thread(&self) -> bool {
        !matches!(self, Self::Unread | Self::Flag | Self::Unflag | Self::Learn(_) | Self::Unblock)
    }

    /// Actions done entirely in our database: the server does not know about snoozing
    /// and cannot: IMAP has no such notion.
    fn local_only(&self) -> bool {
        matches!(self, Self::Snooze(_) | Self::Unsnooze | Self::Learn(_) | Self::Unblock | Self::Assign(_) | Self::Unassign)
    }
}

/// When to bring a snoozed email back.
///
/// The options are named the human way: "tomorrow morning", not "in 17 hours".
/// A person snoozes an email not for a period but until the moment they can
/// deal with it, and Monday morning is easier to picture than the number of hours until
/// it.
fn snooze_until(choice: &str) -> Option<i64> {
    let now = Local::now();

    // One's own time from the input field: `2026-08-12T09:00`.
    if let Some(exact) = choice.strip_prefix("at:") {
        let naive = chrono::NaiveDateTime::parse_from_str(exact.trim(), "%Y-%m-%dT%H:%M").ok()?;
        let at = Local.from_local_datetime(&naive).single()?;
        return Some(at.timestamp());
    }

    let morning = |day: chrono::DateTime<Local>| -> Option<i64> {
        day.with_hour(9)?
            .with_minute(0)?
            .with_second(0)?
            .with_nanosecond(0)
            .map(|dt| dt.timestamp())
    };

    match choice {
        "later" => Some((now + chrono::Duration::hours(3)).timestamp()),
        "evening" => {
            let evening = now
                .with_hour(18)?
                .with_minute(0)?
                .with_second(0)?
                .with_nanosecond(0)?;
            // If the evening has already come, "this evening" makes no sense:
            // we move it to tomorrow morning.
            if evening > now {
                Some(evening.timestamp())
            } else {
                morning(now.checked_add_days(Days::new(1))?)
            }
        }
        "tomorrow" => morning(now.checked_add_days(Days::new(1))?),
        "weekend" => {
            // The nearest Saturday; if today is Saturday, the next one.
            let ahead = (6 - now.weekday().num_days_from_monday() as i64 + 7) % 7;
            let days = if ahead == 0 { 7 } else { ahead };
            morning(now.checked_add_days(Days::new(days as u64))?)
        }
        "monday" => {
            let ahead = (7 - now.weekday().num_days_from_monday() as i64) % 7;
            let days = if ahead == 0 { 7 } else { ahead };
            morning(now.checked_add_days(Days::new(days as u64))?)
        }
        "week" => morning(now.checked_add_days(Days::new(7))?),
        _ => None,
    }
}

/// An action on one email right from the list row: the id comes in
/// the address, not as a checkbox. Ticking an email for one click is an extra step.
#[derive(Debug, Deserialize, Default)]
pub struct OneQuery {
    #[serde(default, deserialize_with = "super::maybe")]
    pub one: Option<i64>,
}

#[derive(Debug, Deserialize)]
pub struct ActionForm {
    pub action: String,
    /// The action's detail: the snooze time or a label id.
    #[serde(default)]
    pub detail: String,
    /// The ticked emails. The browser sends one field per checkbox.
    #[serde(default)]
    pub id: Vec<i64>,
    /// Where to return: the list itself or the search results.
    #[serde(default)]
    pub q: String,
    /// Which folder they came from, so as to return there and not to the inbox.
    #[serde(default)]
    pub folder: String,
    /// The whole list address: with refinements, order and page. If it is
    /// there, we return exactly here.
    #[serde(default)]
    pub back: String,
    /// The action came from an open email, not from the list.
    #[serde(default)]
    pub open: String,
    /// An action on all emails of the list, not on those ticked on
    /// the page: the person pressed "select all N".
    #[serde(default)]
    pub whole: String,
}

/// Checks the return address from the form.
///
/// It comes from the browser, which means from anyone. We accept only
/// a path inside mail: otherwise a link with a substituted `back` would lead
/// the person to someone else's site after the action.
pub(crate) fn safe_back(raw: &str) -> Option<String> {
    let raw = raw.trim();
    // Actions on emails start from three screens: from mail, from the subscription
    // list ("remove all of the newsletter's emails") and from the settings ("apply
    // the rule to mail that already arrived").
    let inside = ["/mail", "/subscriptions", "/settings"]
        .iter()
        .any(|screen| raw == *screen || raw.strip_prefix(screen).is_some_and(|rest| rest.starts_with('?')));
    let clean = !raw.contains("//")
        && !raw.contains('\\')
        && !raw.chars().any(|c| c.is_control() || c.is_whitespace());

    (inside && clean).then(|| raw.to_string())
}

/// Appends a condition to an address.
fn with_param(url: &mut String, pair: &str) {
    url.push(if url.contains('?') { '&' } else { '?' });
    url.push_str(pair);
}

/// The form is parsed with an extended extractor: the ordinary one understands only one
/// value per name, while the browser sends `id` as many times as there are
/// ticked emails, and the whole selection would silently collapse into one email.
pub async fn apply(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::extract::Query(one): axum::extract::Query<OneQuery>,
    axum_extra::extract::Form(form): axum_extra::extract::Form<ActionForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    // We return exactly where we came from: to our folder and with our
    // search. Otherwise sorting the trash would throw the person into the inbox
    // after the very first action.
    let mut back = safe_back(&form.back).unwrap_or_else(|| {
        let mut back = String::from("/mail");
        if !form.folder.trim().is_empty() {
            with_param(&mut back, &format!("folder={}", urlencode(form.folder.trim())));
        }
        if !form.q.trim().is_empty() {
            with_param(&mut back, &format!("q={}", urlencode(form.q.trim())));
        }
        back
    });

    // Drafts are not emails from the server but our own records: they have their own ids,
    // and the common executor does not know about them.
    if form.action == "drop-drafts" {
        // A button in the draft's own row outranks what is ticked, as with emails.
        let picked: Vec<i64> = match one.one {
            Some(id) => vec![id],
            None => form.id.clone(),
        };
        for id in &picked {
            if let Err(e) = state.store.delete_draft(user.id, *id) {
                tracing::warn!("draft {id} not deleted: {e:#}");
            }
        }
        return Redirect::to(&back).into_response();
    }

    // "Empty trash" and "empty spam": we erase everything in the folder
    // on the server. There is no undo for this, as for "delete forever".
    if form.action == "empty" {
        let left = match super::views::bin_of(&back) {
            Some((role, only)) => empty_bin(&state, &user, role, only).await,
            None => 0,
        };
        if left > 0 {
            with_param(&mut back, &format!("fail={left}"));
        }
        return Redirect::to(&back).into_response();
    }

    // "Mark all read" is the same "read", only the emails are named not by
    // the person's checkboxes but by the list itself: everything unread in it,
    // not only what fit on the page.
    let whole = form.action == "read-all";

    let parsed = if whole { Some(Action::Read) } else { Action::parse(&form.action, &form.detail) };
    let Some(action) = parsed else {
        tracing::warn!("unknown action: {} {}", form.action, form.detail);
        return Redirect::to(&back).into_response();
    };

    let tabbed = super::shell::look(&jar).tabbed();
    // The email named alone: the neighbour is looked up by it after the action.
    let mut named_one: Option<i64> = None;

    // A quick button in a row outranks what is ticked: the person poked exactly
    // this email and did not ask to do anything with the others.
    let targets: Vec<i64> = if whole {
        super::views::whole_list(&state, &user, &back, tabbed)
            .and_then(|list| state.store.unread_ids(user.id, &list).ok())
            .unwrap_or_default()
    } else if form.whole == "1" && one.one.is_none() {
        // "Select all N": the emails are named by the list itself: all of them, not only
        // those that fit on the page. Too many: we refuse out loud: thousands
        // of emails are not moved by one request from a browser.
        match super::views::everything(&state, &user, &back, tabbed) {
            Some(ids) if ids.len() as i64 > super::views::EVERYTHING_MAX => {
                with_param(&mut back, "many=1");
                return Redirect::to(&back).into_response();
            }
            Some(ids) => ids,
            None => form.id.clone(),
        }
    } else {
        let named = match one.one {
            Some(id) => vec![id],
            None => form.id.clone(),
        };
        if let [id] = named.as_slice() {
            named_one = Some(*id);
        }
        // A list row and the open panel are the whole conversation: an action
        // on it applies to all of its emails in this folder. In lists
        // where each email stands by itself (search, flagged, a label),
        // only to the named ones.
        let together = action.whole_thread()
            && (!form.open.is_empty() || super::views::folds(&state, &user, &back, tabbed));
        if together {
            state.store.with_thread_mates(user.id, &named).unwrap_or(named)
        } else {
            named
        }
    };

    // Nothing to mark is not a refusal: the unread may have run out while
    // the page stood open.
    if whole && targets.is_empty() {
        return Redirect::to(&back).into_response();
    }

    // How to bring everything back we know only before doing it: after
    // a move the email's previous folder is recorded nowhere.
    let undo = plan_undo(&state, &user, &action, &targets);

    // Going through mail in a row: the email was removed from the open panel, so we open
    // the neighbour. Who the neighbour is we also learn before the action: after it the email
    // is no longer in the list, and there is nothing to find its place in.
    let neighbour = match named_one {
        Some(id) if !form.open.is_empty() && action.takes_away() && super::shell::look(&jar).after == "next" => {
            super::views::neighbour(&state, &user, &back, id, tabbed)
        }
        _ => None,
    };

    let failed = match run(&state, &user, &action, &targets).await {
        Ok(failed) => failed,
        Err(e) => {
            tracing::error!("action {:?} failed: {e:#}", action);
            targets.len()
        }
    };

    // It did not work: we say so instead of keeping quiet. Earlier a server refusal went
    // only to the log, while the screen showed "Moved to archive ·
    // Undo" over emails that had not gone anywhere.
    //
    // An assignment has its own refusal: the mail server has nothing to do with it: the email
    // lies in a mailbox where there is nobody to assign to.
    if failed > 0 {
        let note = if matches!(action, Action::Assign(_) | Action::Unassign) { "lone" } else { "fail" };
        with_param(&mut back, &format!("{note}={failed}"));
    }

    if failed == 0 {
        if let Some(next) = neighbour {
            with_param(&mut back, &format!("id={next}"));
        }
    }

    // Undo is offered only if the action went through entirely: undoing
    // half means guessing which half.
    //
    // And not for a flag on one email: it is set and removed with one
    // click on the same spot, and a "flagged · undo" line after
    // every such click is noise, not insurance.
    let toggle = matches!(action, Action::Flag | Action::Unflag) && targets.len() == 1;

    if failed == 0 && !toggle {
        if let Some((label_key, count, ops)) = undo {
            if let Some(token) = state.undo.remember(user.id, &label_key, count, Revert::Mail(ops)) {
                with_param(&mut back, &format!("undo={token}"));
            }
        }
    }

    Redirect::to(&back).into_response()
}

/// An action on emails not from the list form: "remove all of the newsletter's
/// emails", "send and archive". Returns on how many emails
/// it did not go through, and the undo key if it went through on all.
pub(crate) async fn carry_out(
    state: &AppState,
    user: &User,
    action: &Action,
    ids: &[i64],
) -> (usize, Option<String>) {
    if ids.is_empty() {
        return (0, None);
    }
    // How to bring it back we know only before doing it.
    let undo = plan_undo(state, user, action, ids);
    let failed = match run(state, user, action, ids).await {
        Ok(failed) => failed,
        Err(e) => {
            tracing::error!("action {:?} failed: {e:#}", action);
            ids.len()
        }
    };
    let token = match (failed, undo) {
        (0, Some((label_key, count, ops))) => state.undo.remember(user.id, &label_key, count, Revert::Mail(ops)),
        _ => None,
    };
    (failed, token)
}

/// Applies a rule to mail already lying in the inbox.
///
/// Only what changes the emails themselves: read, flag, label, move.
/// A rule must not forward or reply to emails that arrived a month ago,
/// as in Gmail. Returns how many emails the rule matched,
/// on how many it did not go through, and the undo key.
pub(crate) async fn apply_rule(
    state: &AppState,
    user: &User,
    rule: &crate::store::rules::Rule,
) -> (usize, usize, Option<String>) {
    // A person's rules act in their own mailboxes, the same place where
    // they sort new mail.
    let accounts = state.store.list_accounts(user.id).unwrap_or_default();
    let mut ids: Vec<i64> = Vec::new();
    for account in accounts.iter().filter(|a| a.user_id == user.id) {
        let letters = state
            .store
            .inbox_letters(account.id, super::views::EVERYTHING_MAX)
            .unwrap_or_default();
        ids.extend(
            letters
                .iter()
                .filter(|letter| crate::rules::fits(&state.store, rule, letter))
                .map(|letter| letter.id),
        );
    }
    if ids.is_empty() {
        return (0, 0, None);
    }

    // The actions in the same order as on receipt: marks, then
    // the move. The move goes last: after it the email lies in another place.
    let mut steps: Vec<Action> = Vec::new();
    if rule.act_read {
        steps.push(Action::Read);
    }
    if rule.act_flag {
        steps.push(Action::Flag);
    }
    if let Some(label) = rule.act_label {
        steps.push(Action::Label(label));
    }
    match rule.act_move.as_str() {
        "archive" => steps.push(Action::Archive),
        "junk" => steps.push(Action::Spam),
        "trash" => steps.push(Action::Trash),
        _ => {}
    }

    let mut failed = 0usize;
    let mut back: Vec<(Action, Vec<i64>)> = Vec::new();
    for step in &steps {
        // How to bring it back we know only before doing it.
        let undo = plan_undo(state, user, step, &ids);
        match run(state, user, step, &ids).await {
            Ok(0) => {
                // Undo goes in reverse order: first back into place,
                // then removing the marks.
                if let Some((_, _, ops)) = undo {
                    back.splice(0..0, ops);
                }
            }
            Ok(lost) => failed = failed.max(lost),
            Err(e) => {
                tracing::error!("rule '{}': step {:?} failed: {e:#}", rule.name, step);
                failed = ids.len();
            }
        }
    }

    let token = if failed == 0 {
        state.undo.remember(user.id, "undo_rule_applied", ids.len(), Revert::Mail(back))
    } else {
        None
    };
    (ids.len(), failed, token)
}

/// Prepares the reverse action: what to press to get back to how it was.
///
/// Returns the label for the bar, the number of emails and "action, emails" pairs.
/// There are several pairs when the emails lay in different folders: each must
/// return to its own, not to a common "inbox".
fn plan_undo(
    state: &AppState,
    user: &User,
    action: &Action,
    ids: &[i64],
) -> Option<(String, usize, Vec<(Action, Vec<i64>)>)> {
    // What was erased for good does not come back, and that must not be promised.
    if matches!(action, Action::Purge) {
        return None;
    }

    let targets = state.store.messages_for_action(user.id, ids).ok()?;
    if targets.is_empty() {
        return None;
    }
    let count = targets.len();
    let all: Vec<i64> = targets.iter().map(|t| t.id).collect();

    let (label_key, ops) = match action {
        Action::Read => ("undo_read", vec![(Action::Unread, all)]),
        Action::Unread => ("undo_unread", vec![(Action::Read, all)]),
        Action::Flag => ("undo_flagged", vec![(Action::Unflag, all)]),
        Action::Unflag => ("undo_unflagged", vec![(Action::Flag, all)]),
        Action::Label(id) => ("undo_labeled", vec![(Action::Unlabel(*id), all)]),
        Action::Unlabel(id) => ("undo_unlabeled", vec![(Action::Label(*id), all)]),
        Action::Snooze(_) => ("undo_snoozed", vec![(Action::Unsnooze, all)]),

        // Moves: we return each group to its previous folder.
        Action::Archive
        | Action::Spam
        | Action::NotSpam
        | Action::Inbox
        | Action::Trash
        | Action::MoveTo(_) => {
            let mut by_folder: Vec<(i64, Vec<i64>)> = Vec::new();
            for target in &targets {
                match by_folder.iter_mut().find(|(folder, _)| *folder == target.folder_id) {
                    Some((_, list)) => list.push(target.id),
                    None => by_folder.push((target.folder_id, vec![target.id])),
                }
            }
            let mut ops: Vec<(Action, Vec<i64>)> = Vec::new();
            // First we retrain the filter, then return: the same order
            // as for the direct action.
            match action {
                Action::Spam => ops.push((Action::Learn(false), all.clone())),
                Action::NotSpam => ops.push((Action::Learn(true), all.clone())),
                _ => {}
            }
            ops.extend(
                by_folder
                    .into_iter()
                    .map(|(folder_id, ids)| (Action::MoveTo(folder_id), ids)),
            );
            let key = match action {
                Action::Archive => "undo_archived",
                Action::Spam => "undo_spammed",
                Action::NotSpam => "undo_not_spammed",
                Action::Inbox => "undo_inboxed",
                Action::Trash => "undo_trashed",
                _ => "undo_moved",
            };
            (key, ops)
        }

        // The assignment returns to what it was: each conversation has
        // its own previous person, and some had none at all.
        Action::Assign(_) | Action::Unassign => {
            let mut ops: Vec<(Action, Vec<i64>)> = Vec::new();
            for (before, ids) in super::team::assigned_before(state, user, &all) {
                ops.push((before.map(Action::Assign).unwrap_or(Action::Unassign), ids));
            }
            (if matches!(action, Action::Assign(_)) { "undo_assigned" } else { "undo_unassigned" }, ops)
        }

        // The previous snooze time is not saved, and returning "to the inbox"
        // instead of it is not undo but a different action.
        Action::Unsnooze | Action::Purge | Action::Learn(_) | Action::Unblock => return None,
    };

    Some((label_key.to_string(), count, ops))
}

/// Undo: we perform the saved reverse actions.
pub async fn undo(
    State(state): State<AppState>,
    jar: CookieJar,
    axum_extra::extract::Form(form): axum_extra::extract::Form<UndoForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    let mut back = safe_back(&form.back).unwrap_or_else(|| {
        let mut back = String::from("/mail");
        if !form.folder.trim().is_empty() {
            with_param(&mut back, &format!("folder={}", urlencode(form.folder.trim())));
        }
        back
    });

    let ops = match state.undo.take(user.id, &form.token, |what| {
        matches!(what, Revert::Mail(_) | Revert::Kinds(_) | Revert::Mute(..))
    }) {
        Some(Revert::Mail(ops)) => ops,
        // We stop ignoring the conversation and return its emails to where
        // ignoring took them from.
        Some(Revert::Mute(threads, ops)) => {
            for thread in threads {
                state.store.unmute_thread(user.id, thread).ok();
            }
            ops
        }
        // Senders are returned to their previous tabs: this is a record of ours,
        // the mail server knows nothing about tabs.
        Some(Revert::Kinds(senders)) => {
            let failed = senders
                .iter()
                .filter(|(address, was)| state.store.set_sender_kind(user.id, address, *was).is_err())
                .count();
            with_param(&mut back, if failed > 0 { "fail=1" } else { "undone=1" });
            return Redirect::to(&back).into_response();
        }
        _ => {
            // The time ran out or the key is someone else's: we touch nothing, and say
            // so. Earlier we returned silently, and a person who pressed
            // "undo" on a page that had stood open for five minutes
            // looked for the email where it had not returned.
            with_param(&mut back, "undone=0");
            return Redirect::to(&back).into_response();
        }
    };

    let failed = replay(&state, &user, ops).await;
    if failed > 0 {
        with_param(&mut back, &format!("fail={failed}"));
    } else {
        with_param(&mut back, "undone=1");
    }

    Redirect::to(&back).into_response()
}

/// Performs the saved reverse actions. Returns how many emails
/// could not be returned.
async fn replay(state: &AppState, user: &User, ops: Vec<(Action, Vec<i64>)>) -> usize {
    let mut failed = 0usize;
    for (action, ids) in ops {
        match run(state, user, &action, &ids).await {
            Ok(count) => failed += count,
            Err(e) => {
                tracing::error!("undo {:?} failed: {e:#}", action);
                failed += ids.len();
            }
        }
    }
    failed
}

/// Returns emails by the undo key, for whoever undoes an action not with
/// the "undo" button but together with another: undoing a send "and archive"
/// also returns the email that was replied to. If the key expired, the emails
/// stay where they lie: silently, because the main thing (the send) is undone.
pub(crate) async fn revert_mail(state: &AppState, user: &User, token: &str) {
    let Some(Revert::Mail(ops)) = state.undo.take(user.id, token, |what| matches!(what, Revert::Mail(_))) else {
        return;
    };
    let failed = replay(state, user, ops).await;
    if failed > 0 {
        tracing::warn!("send undone, but emails not returned from archive: {failed}");
    }
}

#[derive(serde::Deserialize)]
pub struct UndoForm {
    pub token: String,
    #[serde(default)]
    pub folder: String,
    #[serde(default)]
    pub back: String,
}

/// Performs an action. Returns on how many emails it did NOT go through:
/// zero means everything is done.
async fn run(state: &AppState, user: &User, action: &Action, ids: &[i64]) -> Result<usize> {
    let targets = state.store.messages_for_action(user.id, ids)?;
    if targets.is_empty() {
        // There are no emails with these ids: already moved, deleted or someone else's.
        return Ok(ids.len());
    }

    // Snoozing lives only with us, and there is no point talking to the server
    // for it: IMAP has no such notion.
    if action.local_only() {
        let ids: Vec<i64> = targets.iter().map(|t| t.id).collect();
        match action {
            Action::Snooze(until) => state.store.snooze(&ids, *until)?,
            Action::Unsnooze => state.store.unsnooze(&ids)?,
            Action::Learn(spam) => mailops::learn_spam(&state.store, &ids, *spam),
            Action::Unblock => {
                for id in &ids {
                    if let Some(message) = state.store.get_message(user.id, *id)? {
                        state.store.unblock_sender(user.id, &message.from_addr)?;
                    }
                }
            }
            Action::Assign(who) => return super::team::assign_many(state, user, &ids, Some(*who)),
            Action::Unassign => return super::team::assign_many(state, user, &ids, None),
            _ => {}
        }
        return Ok(0);
    }

    let accounts = state.store.list_accounts(user.id)?;

    // Emails may be from different mailboxes and different folders, while IMAP works
    // with one folder of one mailbox at a time. So we group them.
    let mut groups: Vec<(i64, String, Vec<ActionTarget>)> = Vec::new();
    for target in targets {
        match groups
            .iter_mut()
            .find(|(acc, path, _)| *acc == target.account_id && path == &target.folder_path)
        {
            Some((_, _, list)) => list.push(target),
            None => groups.push((target.account_id, target.folder_path.clone(), vec![target])),
        }
    }

    let mut failed = 0usize;

    for (account_id, folder_path, group) in groups {
        let Some(account) = accounts.iter().find(|a| a.id == account_id) else {
            failed += group.len();
            continue;
        };

        // The "read" level allows viewing but not changing. We check
        // here, not in the interface: one may not press the button and send
        // the request by hand.
        if !state.store.may_write(user.id, account_id)? {
            tracing::warn!(
                "{} has no right to change mail in mailbox {}",
                user.login,
                account.email
            );
            failed += group.len();
            continue;
        }
        if let Err(e) = apply_to_group(state, user, account, action, &folder_path, &group).await {
            tracing::warn!("mailbox {}: action failed: {e:#}", account.email);
            failed += group.len();
        }
    }

    Ok(failed)
}

async fn apply_to_group(
    state: &AppState,
    user: &User,
    account: &Account,
    action: &Action,
    folder_path: &str,
    group: &[ActionTarget],
) -> Result<()> {
    let uids: Vec<u32> = group.iter().map(|t| t.uid).collect();
    let ids: Vec<i64> = group.iter().map(|t| t.id).collect();

    let config = state.imap_config(account)?;
    let mut session = state.imap.acquire(account.id).await;

    match action {
        Action::Read | Action::Unread => {
            let add = *action == Action::Read;
            mailops::set_flag(
                &state.store,
                &mut session,
                &config,
                folder_path,
                &uids,
                &ids,
                "\\Seen",
                Flags::SEEN,
                add,
            )
            .await?;
        }

        Action::Flag | Action::Unflag => {
            let add = *action == Action::Flag;
            mailops::set_flag(
                &state.store,
                &mut session,
                &config,
                folder_path,
                &uids,
                &ids,
                "\\Flagged",
                Flags::FLAGGED,
                add,
            )
            .await?;
        }

        Action::Label(label_id) | Action::Unlabel(label_id) => {
            // The label is taken from one's own list: someone else's id in the form will not let
            // set someone else's label: there is simply no list of other people's labels here.
            let Some(label) = state.store.get_label(user.id, *label_id)? else {
                anyhow::bail!("label {label_id} not found");
            };
            let add = matches!(action, Action::Label(_));
            mailops::set_label(
                &state.store,
                &mut session,
                &config,
                folder_path,
                &uids,
                &ids,
                &label.keyword,
                add,
            )
            .await?;
        }

        Action::Archive | Action::Spam | Action::NotSpam | Action::Inbox | Action::Trash => {
            let role = action.destination().expect("a move has a target");

            // The spam filter learns before the move: after it the email can no longer be found
            // by the old path, while the file on disk is still there.
            match action {
                Action::Spam => mailops::learn_spam(&state.store, &ids, true),
                Action::NotSpam => mailops::learn_spam(&state.store, &ids, false),
                _ => {}
            }

            mailops::move_to_role(
                &state.store,
                &mut session,
                &config,
                account,
                folder_path,
                &uids,
                &ids,
                role,
            )
            .await?;
        }

        // A move to a custom folder. The path is taken from the database by id, not from
        // the form: a path from the form would allow moving the email into
        // someone else's mailbox.
        Action::MoveTo(folder_id) => {
            let Some((account_id, path, name)) = state.store.folder_of(user.id, *folder_id)? else {
                anyhow::bail!("folder not found");
            };

            anyhow::ensure!(
                account_id == account.id,
                "the folder belongs to another mailbox"
            );

            if path != folder_path {
                mailops::move_to_path(
                    &state.store,
                    &mut session,
                    &config,
                    account.id,
                    folder_path,
                    &uids,
                    &ids,
                    &path,
                )
                .await?;
                tracing::info!("emails moved to '{name}': {}", ids.len());
            }
        }

        Action::Purge => {
            // The spam filter is not taught here. Earlier it was taught "this is spam" on
            // every email erased from the trash, while the trash holds ordinary
            // correspondence: invoices, notifications, colleagues' replies. The filter remembered
            // them as spam and started hiding similar new ones.
            // What the team said about the emails goes with them: we learn
            // which ones have something attached while the emails still exist.
            let marked = state.store.team_anchors_of(&ids).unwrap_or_default();
            session.purge(&config, folder_path, &uids).await?;
            state.store.forget_messages(&ids)?;
            state.store.drop_team_of_gone(&marked).ok();
            tracing::info!("emails deleted permanently: {}", ids.len());
            crate::audit::note(&state.store, Some(user), "mail_purged", &account.email, &ids.len().to_string());
        }

        Action::Snooze(_) | Action::Unsnooze | Action::Learn(_) | Action::Unblock | Action::Assign(_) | Action::Unassign => {}
    }

    Ok(())
}

/// Where to return after an action from an open email. The other fields of the same
/// form are not needed here.
#[derive(Debug, Deserialize, Default)]
pub struct BackForm {
    #[serde(default)]
    pub back: String,
}

/// Block an email's sender: a rule "their emails go to
/// spam" is created, and the email itself goes there too.
///
/// The spam filter does not learn from this. "I do not want emails from this person"
/// is not the same as "this is spam": people block an annoying acquaintance too, and the filter
/// has no reason to remember their ordinary emails as a spam sample.
pub async fn block_sender(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::extract::Path(id): axum::extract::Path<i64>,
    axum::Form(form): axum::Form<BackForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };
    let mut back = safe_back(&form.back).unwrap_or_else(|| "/mail".into());

    let target = state.store.messages_for_action(user.id, &[id]).ok().and_then(|list| list.into_iter().next());
    let message = state.store.get_message(user.id, id).ok().flatten();
    let (Some(target), Some(message)) = (target, message) else {
        return Redirect::to(&back).into_response();
    };

    let address = message.from_addr.trim().to_lowercase();
    if !blockable(&state, &user, &address) {
        tracing::warn!("sender {address} cannot be blocked: it is an own address or not an address");
        return Redirect::to(&back).into_response();
    }

    if let Err(e) = state.store.block_sender(user.id, &address) {
        tracing::warn!("sender {address} not blocked: {e:#}");
        with_param(&mut back, "fail=1");
        return Redirect::to(&back).into_response();
    }
    tracing::info!("{} blocked sender {address}", user.login);

    // Undo removes the block and returns the email to where it lay.
    let ops = vec![(Action::Unblock, vec![id]), (Action::MoveTo(target.folder_id), vec![id])];

    match file_as_junk(&state, &user, &target).await {
        Ok(()) => {
            if let Some(token) = state.undo.remember(user.id, "undo_blocked", 1, Revert::Mail(ops)) {
                with_param(&mut back, &format!("undo={token}"));
            }
        }
        // The rule is created, but the email stayed in place: we say so:
        // the block works, but this email will have to be removed by hand.
        Err(e) => {
            tracing::warn!("email {id} of a blocked sender not moved to spam: {e:#}");
            with_param(&mut back, "fail=1");
        }
    }

    Redirect::to(&back).into_response()
}

/// Remove the block from an email's sender. The email itself stays where it
/// lies: returning it to the inbox is a separate decision ("not spam").
pub async fn unblock_sender(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::extract::Path(id): axum::extract::Path<i64>,
    axum::Form(form): axum::Form<BackForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };
    let mut back = safe_back(&form.back).unwrap_or_else(|| "/mail".into());

    if let Ok(Some(message)) = state.store.get_message(user.id, id) {
        match state.store.unblock_sender(user.id, &message.from_addr) {
            Ok(_) => tracing::info!("{} unblocked {}", user.login, message.from_addr),
            Err(e) => tracing::warn!("block on {} not lifted: {e:#}", message.from_addr),
        }
        // We stay on the same email: the person was just reading it.
        with_param(&mut back, &format!("id={id}"));
    }

    Redirect::to(&back).into_response()
}

/// Move the senders of emails to another inbox tab, for good:
/// both the emails already there and those that will come.
///
/// A rule based on headers assigns an email its tab, and it makes mistakes: a request
/// from a site form is a "notification" from a robot, but it is needed as a client's email.
/// The person's word wins; it is their own and does not act on someone else's shared mailbox
/// for another person.
#[derive(Debug, Deserialize)]
pub struct KindForm {
    #[serde(default)]
    pub id: Vec<i64>,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub back: String,
}

#[derive(Debug, Deserialize)]
pub struct MuteForm {
    #[serde(default)]
    pub id: Vec<i64>,
    /// `off` stops ignoring.
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub back: String,
}

/// Ignore a conversation: its emails leave the inbox for the archive, and new ones
/// no longer land there. Or stop: then new emails again
/// arrive as usual.
pub async fn mute(
    State(state): State<AppState>,
    jar: CookieJar,
    axum_extra::extract::Form(form): axum_extra::extract::Form<MuteForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };
    let mut back = safe_back(&form.back).unwrap_or_else(|| "/mail".into());

    // The conversations of the named emails: those the person may
    // manage: a reader of someone else's mailbox cannot carry emails off to the archive.
    let mut threads: Vec<i64> = Vec::new();
    for id in &form.id {
        let Ok(Some(message)) = state.store.get_message(user.id, *id) else { continue };
        if !state.store.may_write(user.id, message.account_id).unwrap_or(false) {
            continue;
        }
        let thread = message.thread_id.unwrap_or(message.id);
        if !threads.contains(&thread) {
            threads.push(thread);
        }
    }
    if threads.is_empty() {
        with_param(&mut back, "fail=1");
        return Redirect::to(&back).into_response();
    }

    if form.mode == "off" {
        for thread in &threads {
            state.store.unmute_thread(user.id, *thread).ok();
        }
        with_param(&mut back, "muted=0");
        return Redirect::to(&back).into_response();
    }

    for thread in &threads {
        if let Err(e) = state.store.mute_thread(user.id, *thread) {
            tracing::warn!("thread {thread} not muted: {e:#}");
        }
    }

    // What already lies in the inbox goes to the archive, as after the
    // "archive" button, and comes back with the same undo.
    let inbox = state.store.thread_inbox_ids(user.id, &threads).unwrap_or_default();
    let undo = plan_undo(&state, &user, &Action::Archive, &inbox);
    let failed = if inbox.is_empty() {
        0
    } else {
        run(&state, &user, &Action::Archive, &inbox).await.unwrap_or(inbox.len())
    };
    if failed > 0 {
        with_param(&mut back, &format!("fail={failed}"));
    }

    let count = threads.len();
    let ops = undo.map(|(_, _, ops)| ops).unwrap_or_default();
    if let Some(token) = state.undo.remember(user.id, "undo_muted", count, Revert::Mute(threads, ops)) {
        with_param(&mut back, &format!("undo={token}"));
    }
    Redirect::to(&back).into_response()
}

pub async fn sort_senders(
    State(state): State<AppState>,
    jar: CookieJar,
    axum_extra::extract::Form(form): axum_extra::extract::Form<KindForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };
    let mut back = safe_back(&form.back).unwrap_or_else(|| "/mail".into());

    let Some(kind) = crate::kind::Kind::parse(&form.kind) else {
        return Redirect::to(&back).into_response();
    };

    // The senders of these emails, each once. One's own addresses are not touched:
    // nobody needs a tab for emails to oneself.
    let mut senders: Vec<String> = Vec::new();
    for id in &form.id {
        let Ok(Some(message)) = state.store.get_message(user.id, *id) else { continue };
        let address = message.from_addr.trim().to_lowercase();
        if blockable(&state, &user, &address) && !senders.contains(&address) {
            senders.push(address);
        }
    }

    let mut moved = Vec::new();
    for address in senders {
        match state.store.set_sender_kind(user.id, &address, Some(kind)) {
            Ok(was) => moved.push((address, was)),
            Err(e) => tracing::warn!("sender {address} not moved to the tab: {e:#}"),
        }
    }

    if moved.is_empty() {
        with_param(&mut back, "fail=1");
        return Redirect::to(&back).into_response();
    }
    let count = moved.len();
    let label = format!("kind_moved_{}", kind.as_str());
    if let Some(token) = state.undo.remember(user.id, &label, count, Revert::Kinds(moved)) {
        with_param(&mut back, &format!("undo={token}"));
    }
    Redirect::to(&back).into_response()
}

/// Whether this address can be blocked. One's own mailboxes and aliases cannot:
/// the rule would send one's own emails and replies to oneself to spam.
pub fn blockable(state: &AppState, user: &User, address: &str) -> bool {
    let address = address.trim();
    if !address.contains('@') {
        return false;
    }
    let accounts = state.store.list_accounts(user.id).unwrap_or_default();
    let aliases = state.store.list_aliases(user.id).unwrap_or_default();

    !accounts.iter().any(|account| account.email.eq_ignore_ascii_case(address))
        && !aliases.iter().any(|alias| alias.email.eq_ignore_ascii_case(address))
}

/// Moves an email to spam without teaching the filter on it.
async fn file_as_junk(state: &AppState, user: &User, target: &ActionTarget) -> Result<()> {
    let accounts = state.store.list_accounts(user.id)?;
    let Some(account) = accounts.iter().find(|a| a.id == target.account_id) else {
        anyhow::bail!("the email's mailbox was not found");
    };
    anyhow::ensure!(
        state.store.may_write(user.id, account.id)?,
        "{} has no right to change emails in mailbox {}",
        user.login,
        account.email
    );

    let config = state.imap_config(account)?;
    let mut session = state.imap.acquire(account.id).await;
    mailops::move_to_role(
        &state.store,
        &mut session,
        &config,
        account,
        &target.folder_path,
        &[target.uid],
        &[target.id],
        FolderRole::Junk,
    )
    .await
}

/// Erases everything from trash or spam. Returns how many emails were left
/// untouched: zero means the folders are empty.
///
/// What lies in the folder we ask the server, not ourselves: the index may
/// lack emails not downloaded yet, and the "emptied" trash would stay
/// half full.
async fn empty_bin(state: &AppState, user: &User, role: FolderRole, only: Option<i64>) -> usize {
    let accounts = state.store.list_accounts(user.id).unwrap_or_default();
    let mut left = 0usize;

    for account in accounts.iter().filter(|a| only.is_none_or(|id| a.id == id)) {
        let folders: Vec<_> = state
            .store
            .list_folders(account.id)
            .unwrap_or_default()
            .into_iter()
            .filter(|f| f.role == Some(role))
            .collect();

        for folder in folders {
            let known = state.store.count_messages(folder.id).unwrap_or(0).max(0) as usize;

            // The "read" level does not allow erasing: we check here, not
            // with the button: the request can be sent without it.
            if !state.store.may_write(user.id, account.id).unwrap_or(false) {
                tracing::warn!("{} has no right to empty folders of mailbox {}", user.login, account.email);
                left += known;
                continue;
            }

            let marked = state.store.team_anchors_in_folder(folder.id).unwrap_or_default();
            match empty_folder(state, account, &folder.path).await {
                Ok(gone) => {
                    state.store.forget_folder_messages(folder.id).ok();
                    state.store.drop_team_of_gone(&marked).ok();
                    if gone > 0 {
                        crate::audit::note(&state.store, Some(user), "trash_emptied", &account.email, &format!("{} · {gone}", folder.path));
                    }
                    state.store.refresh_folder_counts(folder.id).ok();
                    tracing::info!("mailbox {}: emails erased from {}: {gone}", account.email, folder.path);
                }
                Err(e) => {
                    tracing::warn!("mailbox {}: folder {} not emptied: {e:#}", account.email, folder.path);
                    left += known.max(1);
                }
            }
        }
    }

    left
}

async fn empty_folder(state: &AppState, account: &Account, path: &str) -> Result<usize> {
    let config = state.imap_config(account)?;
    let mut session = state.imap.acquire(account.id).await;

    let uids = session.search(&config, path, "ALL").await?;
    session.purge(&config, path, &uids).await?;
    Ok(uids.len())
}


/// Remove a reply wait by hand.
///
/// The person decided there is nothing more to wait for: agreed otherwise, the question
/// went away, the recipient replied in another channel.
#[derive(Debug, serde::Deserialize)]
pub struct FollowupForm {
    /// The id of a wait set by the person.
    #[serde(default)]
    pub id: i64,
    /// Or the id of a sent email that has simply been met with long silence:
    /// it has no wait, and the email itself must be removed from the list.
    #[serde(default)]
    pub message: i64,
}

pub async fn followup(
    axum::extract::State(state): axum::extract::State<super::AppState>,
    jar: axum_extra::extract::cookie::CookieJar,
    axum::Form(form): axum::Form<FollowupForm>,
) -> axum::response::Response {
    use axum::response::IntoResponse;

    let Some(user) = super::current_user(&state, &jar) else {
        return axum::response::Redirect::to("/login").into_response();
    };

    let done = if form.message > 0 {
        state.store.dismiss_waiting(user.id, form.message)
    } else {
        state.store.close_followup(user.id, form.id)
    };

    match done {
        Ok(()) => axum::response::Redirect::to("/mail?folder=waiting").into_response(),
        Err(e) => super::render_error(e),
    }
}

/// Saved searches: save the current one, remove an unneeded one.
#[derive(Debug, serde::Deserialize)]
pub struct SearchForm {
    pub action: String,
    #[serde(default)]
    pub id: i64,
    #[serde(default)]
    pub name: String,
    /// The whole query string, with refinements, as the form assembled it.
    #[serde(default)]
    pub query: String,
    /// Where to return after deletion: searches are deleted from the settings.
    #[serde(default)]
    pub back: String,
}

pub async fn saved_search(
    axum::extract::State(state): axum::extract::State<super::AppState>,
    jar: axum_extra::extract::cookie::CookieJar,
    axum::Form(form): axum::Form<SearchForm>,
) -> axum::response::Response {
    use axum::response::IntoResponse;

    let Some(user) = super::current_user(&state, &jar) else {
        return axum::response::Redirect::to("/login").into_response();
    };

    match form.action.as_str() {
        "add" => {
            // There may be no name: the person saves what they already found,
            // and should not have to invent a name for it: we take the query itself.
            let name = if form.name.trim().is_empty() {
                short_name(&form.query)
            } else {
                form.name.clone()
            };

            match state.store.add_search(user.id, &name, &form.query) {
                Ok(_) => axum::response::Redirect::to(&format!("/mail?{}", form.query.trim_start_matches('?')))
                    .into_response(),
                Err(e) => super::render_error(e),
            }
        }

        "delete" => match state.store.delete_search(user.id, form.id) {
            Ok(()) => {
                // The return address comes from the form, so we accept exactly one.
                let back = if form.back == "/settings#searches" { "/settings?saved=1#searches" } else { "/mail" };
                axum::response::Redirect::to(back).into_response()
            }
            Err(e) => super::render_error(e),
        },

        _ => axum::response::Redirect::to("/mail").into_response(),
    }
}

/// A search name from the query itself: we take what the person searched for in words.
fn short_name(query: &str) -> String {
    let words = query
        .split('&')
        .find_map(|pair| pair.strip_prefix("q="))
        .unwrap_or("")
        .replace('+', " ");

    // The common parsing goes by bytes: the previous local one cut the string as text
    // and failed on `%a` followed by a multi-byte letter: the letter was broken in half.
    let words = super::percent_decode(&words);
    if words.trim().is_empty() {
        crate::i18n::word("search_untitled")
    } else {
        words.chars().take(40).collect()
    }
}


