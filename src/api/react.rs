// SPDX-License-Identifier: AGPL-3.0-only
//! Reactions: an icon on an email instead of a reply.
//!
//! Works like Gmail's and is compatible with it: a reaction goes out as
//! a special kind of email to everyone in the conversation. A program that
//! knows such emails puts an icon under the original email; the others
//! show a regular email with the icon and a line "so-and-so reacted".

use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use axum_extra::extract::cookie::CookieJar;
use serde::Deserialize;
use serde_json::json;

use super::{AppState, LangQuery, current_user, resolve_locale};
use crate::smtp;
use crate::store::models::MessageFull;
use crate::store::users::{Account, User};

/// One person puts no more than this many icons under one email: Gmail
/// limits it the same way: a reaction must not become a mailing.
const MAX_OWN: i64 = 20;
/// An email with more recipients gets no reactions: the icon
/// would spread by email to all of them.
const MAX_CROWD: usize = 20;

/// The person's own addresses: mailboxes and aliases, lowercased.
pub(crate) fn own_addresses(state: &AppState, user: &User, accounts: &[Account]) -> Vec<String> {
    accounts
        .iter()
        .map(|a| a.email.to_lowercase())
        .chain(
            state
                .store
                .list_aliases(user.id)
                .unwrap_or_default()
                .into_iter()
                .map(|alias| alias.email.to_lowercase()),
        )
        .collect()
}

/// Why a reaction cannot be put on this email, as a dictionary key.
///
/// The rules are the same as Gmail's, for the same reason: a reaction is an
/// email to every participant. A newsletter does not need it, a hundred recipients
/// even less, and for someone who got the email as a blind copy it would reveal
/// them to the others.
pub(crate) fn refusal(message: &MessageFull, own: &[String]) -> Option<&'static str> {
    let mine = |addr: &String| own.contains(&addr.to_lowercase());

    if message.message_id.as_deref().unwrap_or("").trim().is_empty() {
        return Some("react_no_list");
    }
    if mine(&message.from_addr) {
        return Some("react_no_own");
    }
    if message.list_unsubscribe.is_some() || message.kind != crate::kind::Kind::People.as_str() {
        return Some("react_no_list");
    }
    if message.to_addrs.len() + message.cc_addrs.len() > MAX_CROWD {
        return Some("react_no_crowd");
    }
    if !message.to_addrs.iter().chain(&message.cc_addrs).any(mine) {
        return Some("react_no_hidden");
    }
    None
}

#[derive(Debug, Deserialize)]
pub struct ReactForm {
    #[serde(default)]
    pub emoji: String,
}

fn word(dict: &std::collections::HashMap<String, String>, key: &str) -> String {
    dict.get(key).cloned().unwrap_or_else(|| key.to_string())
}

/// The icons under an email, for the page to redraw them in place.
pub async fn list(
    State(state): State<AppState>,
    jar: CookieJar,
    Path(id): Path<i64>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return axum::http::StatusCode::UNAUTHORIZED.into_response();
    };
    // Someone else's email is like a missing one: no icons are visible under it.
    if !matches!(state.store.get_message(user.id, id), Ok(Some(_))) {
        return axum::http::StatusCode::NOT_FOUND.into_response();
    }
    let accounts = state.store.list_accounts(user.id).unwrap_or_default();
    let own = own_addresses(&state, &user, &accounts);
    let reactions = state
        .store
        .reactions_of(&[id], &own)
        .ok()
        .and_then(|mut found| found.remove(&id))
        .unwrap_or_default();
    axum::Json(json!({ "ok": true, "reactions": reactions })).into_response()
}

/// Put an icon. The email with it enters the queue for the same seconds as
/// a regular one: changed your mind, undo.
pub async fn react(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<i64>,
    axum::Form(form): axum::Form<ReactForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return axum::http::StatusCode::UNAUTHORIZED.into_response();
    };
    let dict = crate::i18n::dictionary(resolve_locale(&jar, &headers, &LangQuery::default()));
    let fail = |key: &str| axum::Json(json!({ "ok": false, "error": word(&dict, key) })).into_response();

    let emoji = form.emoji.trim();
    if !crate::mailview::single_emoji(emoji) {
        return fail("react_bad");
    }

    let Ok(Some(message)) = state.store.get_message(user.id, id) else {
        return fail("told_no_letter");
    };
    let accounts = state.store.list_accounts(user.id).unwrap_or_default();
    let Some(account) = accounts.iter().find(|a| a.id == message.account_id) else {
        return fail("told_no_mailbox");
    };
    if !state.store.may_write(user.id, account.id).unwrap_or(false) {
        return fail("send_error_rights");
    }

    let own = own_addresses(&state, &user, &accounts);
    if let Some(reason) = refusal(&message, &own) {
        return fail(reason);
    }
    if state.store.own_reactions(id, &account.email).unwrap_or(0) >= MAX_OWN {
        return fail("react_many");
    }

    let from_name = if account.label.eq_ignore_ascii_case(&account.email) {
        String::new()
    } else {
        account.label.clone()
    };
    // Who puts the icon, in words for those whose program does not know reactions:
    // the mailbox name, and if there is none the person's name, and only then the address.
    let who = [from_name.as_str(), user.display_name.as_str(), account.email.as_str()]
        .into_iter()
        .map(str::trim)
        .find(|name| !name.is_empty())
        .unwrap_or_default()
        .to_string();

    // To whom: the email's author and everyone who got it together with us, so
    // the icon is seen by everyone in the conversation, like a reply to all.
    let author = if message.reply_to_addr.trim().is_empty() {
        message.from_addr.clone()
    } else {
        message.reply_to_addr.clone()
    };
    let others: Vec<String> = message
        .to_addrs
        .iter()
        .chain(&message.cc_addrs)
        .filter(|addr| !own.contains(&addr.to_lowercase()) && !addr.eq_ignore_ascii_case(&author))
        .fold(Vec::new(), |mut list, addr| {
            if !list.iter().any(|known: &String| known.eq_ignore_ascii_case(addr)) {
                list.push(addr.clone());
            }
            list
        });

    let parent = message.message_id.clone().unwrap_or_default();
    let references = match message.refs.as_deref().map(str::trim).filter(|refs| !refs.is_empty()) {
        Some(refs) => format!("{refs} {parent}"),
        None => parent.clone(),
    };

    // For programs that do not know reactions: the same in words.
    let line = word(&dict, "react_line").replace("{x}", &who);
    let outgoing = smtp::Outgoing {
        from_name: from_name.clone(),
        from_addr: account.email.clone(),
        to: vec![author],
        cc: others,
        subject: super::compose::prefixed(&message.subject, "Re:"),
        text: format!("{emoji}\n\n{line}"),
        html: format!(
            "<p style=\"font-size:32px;line-height:1.2;margin:0 0 8px\">{emoji}</p><p style=\"color:#666\">{}</p>",
            v_htmlescape(&line)
        ),
        in_reply_to: Some(parent.clone()),
        references: Some(references),
        reaction: Some(emoji.to_string()),
        ..Default::default()
    };

    let prepared = match smtp::build(&outgoing) {
        Ok(prepared) => prepared,
        Err(e) => {
            tracing::warn!("reaction to email {id} not built: {e:#}");
            return fail("react_failed");
        }
    };

    let grace = super::shell::look(&jar).grace_secs();
    let queued = match state.store.enqueue_mail(&crate::store::outbox::NewQueued {
        user_id: user.id,
        account_id: account.id,
        subject: outgoing.subject.clone(),
        recipients: prepared.recipients.clone(),
        raw: prepared.raw.clone(),
        message_id: prepared.message_id.clone(),
        send_at: chrono::Utc::now().timestamp() + grace,
    }) {
        Ok(queued) => queued,
        Err(e) => {
            tracing::error!("reaction to email {id} not queued: {e:#}");
            return fail("react_failed");
        }
    };
    // A reaction cannot return from the queue to the editor: it never had an editor.
    state.store.set_mail_kind(queued, "reaction").ok();

    // The icon appears under the email at once: the person sees what they did.
    state.store.add_reaction(id, emoji, &account.email, &from_name).ok();

    let reactions = state
        .store
        .reactions_of(&[id], &own)
        .ok()
        .and_then(|mut found| found.remove(&id))
        .unwrap_or_default();

    axum::Json(json!({ "ok": true, "queued": queued, "grace": grace, "reactions": reactions })).into_response()
}

/// Text into markup, without surprises.
fn v_htmlescape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A person's email that reached us openly, and how it differs.
    fn letter(patch: serde_json::Value) -> MessageFull {
        let mut base = json!({
            "id": 1, "account_id": 1, "folder_id": 1, "uid": 1,
            "message_id": "ask@partner.test", "refs": null, "thread_id": 1,
            "subject": "Contract", "from_name": "Tom", "from_addr": "tom@partner.test", "reply_to_addr": "",
            "to_addrs": ["derek@fornax.test"], "cc_addrs": [],
            "received_at": 0, "size": 0, "flags": 0, "keywords": "", "snoozed_until": null,
            "has_attachments": false, "spf_result": null, "dkim_result": null, "dmarc_result": null,
            "list_unsubscribe": null, "kind": "people", "body_path": null, "folder_path": "INBOX",
        });
        for (key, value) in patch.as_object().unwrap() {
            base[key] = value.clone();
        }
        serde_json::from_value(base).unwrap()
    }

    #[test]
    fn a_reaction_fits_only_where_a_person_expects_it() {
        let own = vec!["derek@fornax.test".to_string(), "sales@fornax.test".to_string()];

        assert_eq!(refusal(&letter(json!({})), &own), None);
        // We are in copy, the address is an alias, the case is different: still us.
        assert_eq!(refusal(&letter(json!({"to_addrs": ["boss@x.test"], "cc_addrs": ["Sales@Fornax.test"]})), &own), None);

        // A newsletter and a robot do not need an icon.
        assert_eq!(refusal(&letter(json!({"list_unsubscribe": "<mailto:off@x.test>"})), &own), Some("react_no_list"));
        assert_eq!(refusal(&letter(json!({"kind": "news"})), &own), Some("react_no_list"));
        assert_eq!(refusal(&letter(json!({"kind": "auto"})), &own), Some("react_no_list"));
        // An email without an id has nothing to refer to.
        assert_eq!(refusal(&letter(json!({"message_id": null})), &own), Some("react_no_list"));
        assert_eq!(refusal(&letter(json!({"message_id": "  "})), &own), Some("react_no_list"));
        // One does not react to one's own email.
        assert_eq!(refusal(&letter(json!({"from_addr": "Derek@fornax.test"})), &own), Some("react_no_own"));
        // A blind copy: the reaction would reveal us to the others.
        assert_eq!(refusal(&letter(json!({"to_addrs": ["boss@x.test"]})), &own), Some("react_no_hidden"));

        // Twenty recipients is still fine, twenty-one is already a mailing.
        let crowd = |n: usize| -> Vec<String> {
            std::iter::once("derek@fornax.test".to_string()).chain((1..n).map(|i| format!("p{i}@x.test"))).collect()
        };
        assert_eq!(refusal(&letter(json!({"to_addrs": crowd(20)})), &own), None);
        assert_eq!(refusal(&letter(json!({"to_addrs": crowd(21)})), &own), Some("react_no_crowd"));
        assert_eq!(refusal(&letter(json!({"to_addrs": crowd(11), "cc_addrs": crowd(11)})), &own), Some("react_no_crowd"));
    }

    #[test]
    fn reaction_text_goes_into_markup_escaped() {
        assert_eq!(v_htmlescape("Tom <tom@x.test> & Co"), "Tom &lt;tom@x.test&gt; &amp; Co");
    }
}

