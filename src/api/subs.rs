// SPDX-License-Identifier: AGPL-3.0-only
//! The Subscriptions screen.
//!
//! All newsletters in a list: who writes, how much they wrote, when the last
//! time was, and what to do about it. Unsubscribe, move the backlog to the bin,
//! block whoever did not respond to the request to unsubscribe.
//!
//! Unsubscribing here is the same as the button in the email itself (`views::unsubscribe`):
//! first by one request if the sender allowed it, otherwise by email to
//! its unsubscribe address. We do not visit someone else's site for the person: if there is no other
//! way, the button leads them there themselves, and it says so.

use axum::extract::{Query, State};
use axum::http::HeaderMap;
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum_extra::extract::cookie::CookieJar;
use serde::Deserialize;

use super::actions::Action;
use super::{AppState, LangQuery, asset_version, current_user, page_context, render_error, resolve_locale, urlencode};
use crate::i18n;

/// How many senders we show. A person has dozens of newsletters; hundreds are
/// already a reason not to scroll but to clean from the top.
const SHOWN: i64 = 300;
/// How many emails of one sender are removed at once.
const SWEEP: i64 = 2000;
/// How long after unsubscribing emails from a sender stop being "had no time to
/// process it" and become "ignored it".
const GRACE: i64 = 3 * 86_400;

#[derive(Deserialize, Default)]
pub struct SubsParams {
    #[serde(default)]
    pub lang: Option<String>,
    /// The outcome of the last action, as a dictionary key.
    #[serde(default)]
    pub saved: Option<String>,
    #[serde(default)]
    pub failed: Option<String>,
    /// On how many emails the action failed.
    #[serde(default, deserialize_with = "super::maybe")]
    pub fail: Option<i64>,
    #[serde(default)]
    pub undo: Option<String>,
    #[serde(default)]
    pub undone: Option<String>,
}

pub async fn page(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(params): Query<SubsParams>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    let locale = resolve_locale(&jar, &headers, &LangQuery { lang: params.lang.clone() });
    let ctx = page_context(locale, &jar);

    match build(&state, &user, &ctx, &params) {
        Ok(html) => Html(html).into_response(),
        Err(e) => render_error(e),
    }
}

fn build(
    state: &AppState,
    user: &crate::store::users::User,
    ctx: &super::PageContext,
    params: &SubsParams,
) -> anyhow::Result<String> {
    let dict = &ctx.dict;
    let word = |key: &str| dict.get(key).cloned().unwrap_or_else(|| key.to_string());
    let now = chrono::Utc::now().timestamp();

    let list = state.store.subscriptions(user.id, SHOWN)?;
    let active = list.iter().filter(|s| s.unsubscribed_at.is_none()).count() as i64;

    let rows: Vec<minijinja::Value> = list
        .iter()
        .map(|s| {
            // Unsubscribe by one request only if the sender explicitly
            // allowed it with a separate header. It is not in the index, so it is read from
            // the email itself: its start is on disk.
            let post = s
                .body_path
                .as_deref()
                .and_then(crate::store::messages::read_head)
                .and_then(|head| {
                    crate::imap::sync::unfolded_headers(&head)
                        .into_iter()
                        .find(|(name, _)| name.eq_ignore_ascii_case("list-unsubscribe-post"))
                        .map(|(_, value)| value)
                });
            let options = crate::unsubscribe::parse(&s.header, post.as_deref());
            let title = if s.name.trim().is_empty() { s.address.clone() } else { s.name.clone() };

            minijinja::context! {
                address => s.address,
                title => title,
                named => !s.name.trim().is_empty(),
                initial => super::views::first_letter(&title),
                tone => super::shell::tone_of_text(&s.address),
                letters => i18n::plural(dict, "count_messages", s.letters),
                unread => s.unread,
                last => crate::when::date_short(s.last_at, dict),
                // How to unsubscribe: by request or by email, a button; only
                // through the website, a link the person follows themselves.
                how => options.kind(),
                site => options.url.clone().filter(|_| options.kind() == "link").unwrap_or_default(),
                off => s.unsubscribed_at.map(|at| crate::when::date_short(at, dict)).unwrap_or_default(),
                // Unsubscribed, the grace period passed, and emails keep coming: the sender
                // ignored it. Blocking is all that is left.
                still => s.unsubscribed_at.is_some_and(|at| s.last_at > at + GRACE && now > at + GRACE),
                blocked => state.store.block_rule(user.id, &s.address).ok().flatten().is_some(),
                find => format!("/mail?from={}", urlencode(&s.address)),
                // The name leads to the latest email: see what this
                // newsletter is before unsubscribing from it.
                latest => format!("/mail?id={}", s.message_id),
            }
        })
        .collect();

    // Our own messages come as a dictionary key and are translated here.
    let told = |raw: &Option<String>| raw.as_deref().map(word).unwrap_or_default();

    let template = state.templates.get_template("subscriptions.html")?;
    Ok(template.render(minijinja::context! {
        t => dict.clone(),
        locale => ctx.locale,
        locales => ctx.locales.clone(),
        asset_version => asset_version(),
        look => ctx.look,
        shell => super::shell::build(state, user, ctx, "subscriptions"),

        count_line => i18n::plural(dict, "count_subs", active),
        rows => rows,

        saved => told(&params.saved),
        failed => told(&params.failed),
        fail => params.fail.filter(|n| *n > 0),
        revert => params
            .undo
            .as_deref()
            .and_then(|token| state.undo.offer(user.id, token))
            .map(|offer| minijinja::context! {
                token => offer.token,
                label => word(&offer.label_key),
                count => offer.count,
            }),
        undone => params.undone.clone().unwrap_or_default(),
    })?)
}

#[derive(Debug, Deserialize)]
pub struct SenderForm {
    #[serde(default)]
    pub address: String,
    /// For blocking: `off` lifts it.
    #[serde(default)]
    pub mode: String,
}

fn back(pair: &str) -> Response {
    Redirect::to(&format!("/subscriptions?{pair}")).into_response()
}

/// Unsubscribe from a sender's newsletter.
pub async fn off(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::Form(form): axum::Form<SenderForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    // By the latest email: a sender may change its unsubscribe address.
    let Ok(Some(id)) = state.store.subscription_letter(user.id, &form.address) else {
        return back("failed=unsub_failed");
    };

    match super::views::do_unsubscribe(&state, &user, id).await {
        Ok(true) => {
            if let Err(e) = state.store.mark_unsubscribed(user.id, &form.address) {
                tracing::warn!("unsubscribe from {} sent but not recorded: {e:#}", form.address);
            }
            back("saved=unsub_done")
        }
        Ok(false) => back("failed=unsub_failed"),
        Err(e) => {
            tracing::warn!("unsubscribe from {} failed: {e:#}", form.address);
            back("failed=unsub_failed")
        }
    }
}

/// Move every newsletter email from this sender to the bin. With undo,
/// like any action on emails.
pub async fn sweep(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::Form(form): axum::Form<SenderForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    let ids = state.store.subscription_letters(user.id, &form.address, SWEEP).unwrap_or_default();
    if ids.is_empty() {
        return Redirect::to("/subscriptions").into_response();
    }

    let (failed, undo) = super::actions::carry_out(&state, &user, &Action::Trash, &ids).await;
    match (failed, undo) {
        (0, Some(token)) => back(&format!("undo={token}")),
        (0, None) => Redirect::to("/subscriptions").into_response(),
        (failed, _) => back(&format!("fail={failed}")),
    }
}

/// Block a sender or lift the block: their new emails
/// go to spam. For those who did not respond to a request to unsubscribe.
pub async fn block(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::Form(form): axum::Form<SenderForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    if form.mode == "off" {
        return match state.store.unblock_sender(user.id, &form.address) {
            Ok(_) => back("saved=subs_unblocked"),
            Err(e) => {
                tracing::warn!("block on {} not lifted: {e:#}", form.address);
                back("failed=subs_block_failed")
            }
        };
    }

    // One's own address cannot be blocked: the rule would send one's own
    // emails to spam.
    if !super::actions::blockable(&state, &user, &form.address) {
        return back("failed=subs_block_failed");
    }
    match state.store.block_sender(user.id, &form.address) {
        Ok(_) => back("saved=undo_blocked"),
        Err(e) => {
            tracing::warn!("sender {} not blocked: {e:#}", form.address);
            back("failed=subs_block_failed")
        }
    }
}
