// SPDX-License-Identifier: AGPL-3.0-only
//! The assistant in the interface: setting up the key and its work.
//!
//! Answers come as data, not as a page: the assistant thinks for seconds, and all that
//! time the screen must stay alive. The page shows "writing…" and fills in
//! the answer when it arrives.

use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Redirect, Response};
use axum_extra::extract::cookie::CookieJar;
use serde::Deserialize;
use serde_json::json;

use super::{AppState, LangQuery, current_user, resolve_locale, urlencode};
use crate::assist::{self, Access, Letter, Task};
use crate::i18n::told;
use crate::store::users::User;

/// The person's key, unsealed, with the service and model. No key means
/// the assistant is off for them.
pub(crate) fn access(state: &AppState, user: &User) -> anyhow::Result<Access> {
    let Some(saved) = state.store.assistant(user.id)? else {
        anyhow::bail!(told("told_assist_off"));
    };
    let Some(provider) = assist::provider(&saved.provider) else {
        anyhow::bail!(told("told_assist_off"));
    };
    // There is a key but no model chosen: that happens with a service whose models
    // we do not know by name: the person saved the key and left.
    anyhow::ensure!(!saved.model.trim().is_empty(), told("told_assist_no_model"));
    Ok(Access {
        provider,
        base: assist::base_of(provider, &saved.url),
        key: state.key.open_str(&saved.sealed)?,
        model: saved.model,
        trusted: user.role == crate::store::models::Role::Admin,
        meter: Some(assist::Meter { store: state.store.clone(), user_id: user.id }),
    })
}

/// Which language to answer the person in: by their interface language.
fn language_of(locale: &str) -> &'static str {
    if locale == "ru" { "Russian" } else { "English" }
}

fn fail(error: &anyhow::Error) -> Response {
    axum::Json(json!({ "ok": false, "error": super::explain(error) })).into_response()
}

/// An email the way the model reads it.
async fn letter_of(state: &AppState, user: &User, id: i64) -> Option<Letter> {
    let message = state.store.get_message(user.id, id).ok().flatten()?;
    let accounts = state.store.list_accounts(user.id).ok()?;
    let account = accounts.iter().find(|a| a.id == message.account_id)?;
    let raw = state.raw_message(account, &message).await.ok()?;

    Some(Letter {
        sender: if message.from_name.trim().is_empty() {
            message.from_addr.clone()
        } else {
            format!("{} <{}>", message.from_name, message.from_addr)
        },
        subject: message.subject.clone(),
        // The date in digits: in words it would be text in the interface
        // language, and the model chooses the reply language by everything it sees.
        when: crate::when::stamp(message.received_at),
        text: crate::mailview::plain_text(&raw),
    })
}

// ── Setup ─────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct KeyForm {
    #[serde(default)]
    pub action: String,
    /// The service in question.
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub key: String,
    #[serde(default)]
    pub model: String,
    /// The address of one's own service.
    #[serde(default)]
    pub url: String,
    /// Suggest a continuation while typing, for the `next` action.
    #[serde(default)]
    pub next: Option<String>,
}

/// Save a service key and model, switch to a service, or remove its
/// key.
///
/// The key is checked at once: learning that it does not fit is better here than
/// on the first email the assistant did not write. The check goes in two
/// steps. First we ask the service for the model list: it also shows that
/// the key is real, and we remember it to offer for choosing. Then,
/// if a model is named, the shortest request to it: a model in the list
/// does not yet mean a model available with this key.
pub async fn save(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::Form(form): axum::Form<KeyForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };
    // The typing hint is not about the service but about how the assistant behaves
    // in the editor: it has its own switch.
    if form.action == "next" {
        let on = form.next.as_deref().is_some_and(|value| !matches!(value.trim(), "" | "0"));
        return match state.store.set_assist_next(user.id, on) {
            Ok(()) => Redirect::to("/settings?saved=1#assistant").into_response(),
            Err(e) => Redirect::to(&format!("/settings?failed={}#assistant", urlencode(&super::explain(&e)))).into_response(),
        };
    }
    let Some(provider) = assist::provider(form.provider.trim()) else {
        return Redirect::to("/settings#assistant").into_response();
    };
    let back = |pair: &str| {
        Redirect::to(&format!("/settings?assist={}&{pair}#assistant", provider.id)).into_response()
    };
    let failed = |e: &anyhow::Error| back(&format!("failed={}", urlencode(&super::explain(e))));

    match form.action.as_str() {
        "drop" => {
            return match state.store.drop_assistant(user.id, provider.id) {
                Ok(()) => back("added=assist_dropped"),
                Err(e) => failed(&e),
            };
        }
        // One can switch only to a service that already has a key.
        "use" => {
            let known = state.store.assistant_keys(user.id).iter().any(|id| id == provider.id);
            return match known.then(|| state.store.use_assistant(user.id, provider.id)) {
                Some(Ok(())) => back("added=assist_used"),
                Some(Err(e)) => failed(&e),
                None => back(""),
            };
        }
        _ => {}
    }

    let trusted = user.role == crate::store::models::Role::Admin;
    let typed = form.key.trim();
    let own = provider.id == assist::OWN;

    let result = async {
        // The address of one's own service comes first: without it there is nobody to go to.
        let url = if own { assist::own_url(&form.url, trusted)? } else { String::new() };

        // An empty key field means the key stays; the model or address is being changed. One's
        // own service may have no key at all.
        let kept = state.store.assistant_key(user.id, provider.id)?;
        let key = if !typed.is_empty() {
            typed.to_string()
        } else if let Some(sealed) = &kept {
            state.key.open_str(sealed)?
        } else if own {
            String::new()
        } else {
            anyhow::bail!(told("told_assist_no_key"));
        };

        let mut access = Access {
            provider,
            base: assist::base_of(provider, &url),
            key: key.clone(),
            model: form.model.trim().to_string(),
            trusted,
            // Checking the key on save is also a request to the service, also at the person's expense.
            meter: Some(assist::Meter { store: state.store.clone(), user_id: user.id }),
        };

        // The model list. Not every custom service has one: then the person
        // names the model themselves, and the request below checks it.
        let listed = match assist::models(&access).await {
            Ok(list) => list,
            Err(e) if own => {
                tracing::info!("custom provider did not return the model list: {e:#}");
                Vec::new()
            }
            Err(e) => return Err(e),
        };

        // For Claude the default model is known; for the others the person's
        // choice is required.
        if access.model.is_empty() && provider.id == assist::FIRST {
            access.model = assist::DEFAULT_MODEL.to_string();
        }
        if !access.model.is_empty() {
            assist::check(&access).await?;
        }

        let sealed = state.key.seal_str(&key)?;
        state.store.set_assistant(
            user.id,
            provider.id,
            (!typed.is_empty() || kept.is_none()).then_some(sealed.as_slice()),
            &access.model,
            own.then_some(url.as_str()),
        )?;
        if !listed.is_empty() {
            state.store.set_assistant_models(user.id, provider.id, &listed)?;
        }
        Ok::<_, anyhow::Error>(!access.model.is_empty())
    }
    .await;

    match result {
        Ok(true) => back("added=assist_saved"),
        // The key is accepted; what remains is to choose a model from what the service gave.
        Ok(false) => back("added=assist_pick_model"),
        Err(e) => failed(&e),
    }
}

// ── Email ─────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct WriteForm {
    #[serde(default)]
    pub task: String,
    /// What the person asked for in words.
    #[serde(default)]
    pub prompt: String,
    /// What they have already written: their part of the email, without the signature and quote.
    #[serde(default)]
    pub text: String,
    /// The email they are replying to.
    #[serde(default, deserialize_with = "super::maybe")]
    pub reply_id: Option<i64>,
    /// The subject is empty: let the assistant suggest one.
    #[serde(default)]
    pub subject: String,
}

pub async fn write(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::Form(form): axum::Form<WriteForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return axum::http::StatusCode::UNAUTHORIZED.into_response();
    };

    let result = async {
        let access = access(&state, &user)?;
        let task = Task::parse(&form.task).ok_or_else(|| anyhow::Error::new(told("told_assist_nothing")))?;
        // The email being replied to is needed only to write a reply.
        // Editing one's own text has no use for it, so it does not go out either.
        let original = match form.reply_id.filter(|id| *id > 0 && task == Task::Draft) {
            Some(id) => letter_of(&state, &user, id).await,
            None => None,
        };
        let want_subject = form.subject.trim().is_empty() && original.is_none();
        assist::write(&access, task, &form.prompt, &form.text, original.as_ref(), want_subject).await
    }
    .await;

    match result {
        Ok(written) => axum::Json(json!({ "ok": true, "text": written.body, "subject": written.subject })).into_response(),
        Err(e) => fail(&e),
    }
}

// ── Continuation while typing ─────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct NextForm {
    /// The person's own text before the cursor, without the signature and quote.
    #[serde(default)]
    pub text: String,
    /// The email they are replying to.
    #[serde(default, deserialize_with = "super::maybe")]
    pub reply_id: Option<i64>,
}

/// How many suggestions per minute we give one person. The editor asks for them
/// by itself, on pauses, and a stuck page or a foreign script must not
/// burn the person's key.
const NEXT_PER_MINUTE: u32 = 20;

/// Whether the suggestion limit is exceeded: counted per person and per minute.
fn next_allowed(user_id: i64) -> bool {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    static CALLS: OnceLock<Mutex<HashMap<i64, (i64, u32)>>> = OnceLock::new();
    let minute = chrono::Utc::now().timestamp() / 60;
    let Ok(mut calls) = CALLS.get_or_init(|| Mutex::new(HashMap::new())).lock() else {
        return true;
    };
    calls.retain(|_, (at, _)| *at == minute);
    let entry = calls.entry(user_id).or_insert((minute, 0));
    entry.1 += 1;
    entry.1 <= NEXT_PER_MINUTE
}

/// How to continue the phrase. Returns an empty string when there is nothing to suggest
/// or it is not allowed: the editor then simply shows nothing: the person does not need
/// refusals in the middle of typing.
pub async fn next(State(state): State<AppState>, jar: CookieJar, axum::Form(form): axum::Form<NextForm>) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return axum::http::StatusCode::UNAUTHORIZED.into_response();
    };
    // Turned off means no suggestions, whoever asks: the setting is on the server,
    // not in the page.
    if !state.store.assist_next(user.id) || !next_allowed(user.id) {
        return axum::Json(json!({ "ok": true, "more": "" })).into_response();
    }

    let result = async {
        let access = access(&state, &user)?;
        let original = match form.reply_id.filter(|id| *id > 0) {
            Some(id) => letter_of(&state, &user, id).await,
            None => None,
        };
        assist::next(&access, &form.text, original.as_ref()).await
    }
    .await;

    match result {
        Ok(more) => axum::Json(json!({ "ok": true, "more": more })).into_response(),
        Err(e) => {
            // Not a warning: a suggestion is a convenience, the email is written just as well without it.
            tracing::debug!("completion suggestion not received: {e:#}");
            axum::Json(json!({ "ok": true, "more": "" })).into_response()
        }
    }
}

// ── Summary ───────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct BriefForm {
    pub id: i64,
}

pub async fn brief(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
    axum::Form(form): axum::Form<BriefForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return axum::http::StatusCode::UNAUTHORIZED.into_response();
    };
    let locale = resolve_locale(&jar, &headers, &LangQuery::default());

    // Already summarised: we neither pay nor wait a second time for the same thing.
    if let Ok(Some(text)) = state.store.brief_of(user.id, form.id) {
        return axum::Json(json!({ "ok": true, "text": text })).into_response();
    }

    let result = async {
        let access = access(&state, &user)?;
        let letter = letter_of(&state, &user, form.id)
            .await
            .ok_or_else(|| anyhow::Error::new(told("told_no_letter")))?;
        anyhow::ensure!(!letter.text.trim().is_empty(), told("told_assist_nothing"));
        let text = assist::brief(&access, &letter, language_of(locale)).await?;
        state.store.put_brief(user.id, form.id, &text, &access.model).ok();
        Ok::<_, anyhow::Error>(text)
    }
    .await;

    match result {
        Ok(text) => axum::Json(json!({ "ok": true, "text": text })).into_response(),
        Err(e) => fail(&e),
    }
}

// ── A question to the mail ────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct AskForm {
    #[serde(default)]
    pub q: String,
}

/// How many emails we give the model for one question.
const ASK_LETTERS: usize = 8;

pub async fn ask(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
    axum::Form(form): axum::Form<AskForm>,
) -> Response {
    use crate::store::messages::{ListQuery, Scope, SearchQuery};

    let Some(user) = current_user(&state, &jar) else {
        return axum::http::StatusCode::UNAUTHORIZED.into_response();
    };
    let dict = crate::i18n::dictionary(resolve_locale(&jar, &headers, &LangQuery::default()));
    let question = form.q.trim().to_string();

    let result = async {
        anyhow::ensure!(!question.is_empty(), told("told_assist_nothing"));
        let access = access(&state, &user)?;
        let now = chrono::Utc::now();

        // The question becomes search words, and the search is our usual one, over one's own
        // mail: the model does not see the emails until we have found them ourselves.
        let lookups = assist::plan(&access, &question, &now.format("%Y-%m-%d").to_string()).await;
        let mut found: Vec<crate::store::models::MessageSummary> = Vec::new();
        let look = |lookups: &[assist::Lookup], found: &mut Vec<crate::store::models::MessageSummary>| {
            for lookup in lookups {
                let query = SearchQuery {
                    words: lookup.words.clone(),
                    from: lookup.from.clone(),
                    since: (lookup.days > 0).then(|| now.timestamp() - lookup.days * 86_400),
                    list: ListQuery { scope: Scope::Everywhere, ..Default::default() },
                    ..Default::default()
                };
                for hit in state.store.search_advanced(user.id, &query, 6, 0).unwrap_or_default() {
                    if found.len() < ASK_LETTERS && !found.iter().any(|m| m.id == hit.id) {
                        found.push(hit);
                    }
                }
            }
        };
        look(&lookups, &mut found);
        // The exact query found nothing: we search wider. Most often the sender
        // gets in the way: in the question it is "Sara", in the mailbox "Sarah Lindqvist", and
        // the model every other time writes it the way it was asked. First the same words
        // without the sender; if that does not help, the words of the question itself.
        if found.is_empty() {
            let wider: Vec<assist::Lookup> = lookups
                .iter()
                .filter(|lookup| !lookup.from.is_empty() && !lookup.words.is_empty())
                .map(|lookup| assist::Lookup { from: String::new(), ..lookup.clone() })
                .collect();
            look(&wider, &mut found);
        }
        if found.is_empty() {
            let own = assist::keywords(&question);
            if !own.is_empty() && !lookups.iter().any(|lookup| lookup.from.is_empty() && lookup.words == own) {
                look(&[assist::Lookup { words: own, ..Default::default() }], &mut found);
            }
        }

        if found.is_empty() {
            return Ok((dict.get("assist_ask_nothing").cloned().unwrap_or_default(), Vec::new()));
        }

        let mut letters = Vec::new();
        let mut cards = Vec::new();
        for hit in &found {
            let Some(letter) = letter_of(&state, &user, hit.id).await else { continue };
            cards.push(json!({
                "n": letters.len() + 1,
                "id": hit.id,
                "subject": if hit.subject.trim().is_empty() { dict.get("no_subject").cloned().unwrap_or_default() } else { hit.subject.clone() },
                "sender": if hit.from_name.trim().is_empty() { hit.from_addr.clone() } else { hit.from_name.clone() },
                "when": crate::when::date_short(hit.received_at, &dict),
            }));
            letters.push(letter);
        }
        anyhow::ensure!(!letters.is_empty(), told("told_no_letter"));

        let text = assist::answer(&access, &question, &letters).await?;
        Ok::<_, anyhow::Error>((text, cards))
    }
    .await;

    match result {
        Ok((text, cards)) => axum::Json(json!({ "ok": true, "text": text, "letters": cards })).into_response(),
        Err(e) => fail(&e),
    }
}

// ── Reply options ─────────────────────────────────────────────────────

/// Three short replies to an email, to choose from. Computed once: the email
/// does not change, and neither do the replies to it.
pub async fn replies(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::Form(form): axum::Form<BriefForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return axum::http::StatusCode::UNAUTHORIZED.into_response();
    };

    let result = async {
        // The email first: a stranger does not get even a ready answer.
        let letter = letter_of(&state, &user, form.id)
            .await
            .ok_or_else(|| anyhow::Error::new(told("told_no_letter")))?;
        if let Some(found) = state
            .store
            .assist_cached(user.id, "replies", form.id, "")?
            .and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok())
        {
            return Ok(found);
        }

        let access = access(&state, &user)?;
        anyhow::ensure!(!letter.text.trim().is_empty(), told("told_assist_nothing"));
        let found = assist::replies(&access, &letter).await?;
        state
            .store
            .put_assist_cached(user.id, "replies", form.id, "", &serde_json::to_string(&found)?, &access.model)
            .ok();
        Ok::<_, anyhow::Error>(found)
    }
    .await;

    match result {
        Ok(found) => axum::Json(json!({ "ok": true, "replies": found })).into_response(),
        Err(e) => fail(&e),
    }
}

// ── Conversation summary ──────────────────────────────────────────────

/// A summary of the whole conversation the email is in. Recomputed
/// only when an email was added to the conversation.
pub async fn thread(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
    axum::Form(form): axum::Form<BriefForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return axum::http::StatusCode::UNAUTHORIZED.into_response();
    };
    let locale = resolve_locale(&jar, &headers, &LangQuery::default());

    let result = async {
        let message = state
            .store
            .get_message(user.id, form.id)?
            .ok_or_else(|| anyhow::Error::new(told("told_no_letter")))?;
        let thread_id = message.thread_id.unwrap_or(message.id);

        // The conversation's emails as this person sees them, in order.
        let mut ids: Vec<(i64, i64)> = state
            .store
            .thread_messages(user.id, thread_id, 0)?
            .iter()
            .map(|m| (m.received_at, m.id))
            .collect();
        if !ids.iter().any(|(_, id)| *id == message.id) {
            ids.push((message.received_at, message.id));
        }
        ids.sort_unstable();
        let ids: Vec<i64> = ids.into_iter().map(|(_, id)| id).collect();
        let ids = &ids[ids.len().saturating_sub(assist::THREAD_LETTERS)..];

        let stamp = format!("{}:{}:{locale}", ids.len(), ids.last().copied().unwrap_or(0));
        if let Some(text) = state.store.assist_cached(user.id, "thread", thread_id, &stamp)? {
            return Ok(text);
        }

        let access = access(&state, &user)?;
        let mut letters = Vec::new();
        for id in ids {
            if let Some(letter) = letter_of(&state, &user, *id).await {
                letters.push(letter);
            }
        }
        anyhow::ensure!(!letters.is_empty(), told("told_no_letter"));

        let text = assist::thread_brief(&access, &letters, language_of(locale)).await?;
        state.store.put_assist_cached(user.id, "thread", thread_id, &stamp, &text, &access.model).ok();
        Ok::<_, anyhow::Error>(text)
    }
    .await;

    match result {
        Ok(text) => axum::Json(json!({ "ok": true, "text": text })).into_response(),
        Err(e) => fail(&e),
    }
}

// ── Email translation ─────────────────────────────────────────────────

/// Translating an email into the interface language.
pub async fn translate(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
    axum::Form(form): axum::Form<BriefForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return axum::http::StatusCode::UNAUTHORIZED.into_response();
    };
    let locale = resolve_locale(&jar, &headers, &LangQuery::default());

    let result = async {
        let letter = letter_of(&state, &user, form.id)
            .await
            .ok_or_else(|| anyhow::Error::new(told("told_no_letter")))?;
        if let Some(text) = state.store.assist_cached(user.id, "translate", form.id, locale)? {
            return Ok(text);
        }

        let access = access(&state, &user)?;
        anyhow::ensure!(!letter.text.trim().is_empty(), told("told_assist_nothing"));
        let text = assist::translate(&access, &letter, language_of(locale)).await?;
        state.store.put_assist_cached(user.id, "translate", form.id, locale, &text, &access.model).ok();
        Ok::<_, anyhow::Error>(text)
    }
    .await;

    match result {
        Ok(text) => axum::Json(json!({ "ok": true, "text": text })).into_response(),
        Err(e) => fail(&e),
    }
}

// ── Proofreading ──────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct ProofForm {
    /// What the person wrote themselves, without the signature and quote.
    #[serde(default)]
    pub text: String,
}

/// Fixes to a draft: one by one, with an explanation.
pub async fn proof(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::Form(form): axum::Form<ProofForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return axum::http::StatusCode::UNAUTHORIZED.into_response();
    };

    let result = async {
        let access = access(&state, &user)?;
        assist::proof(&access, &form.text).await
    }
    .await;

    match result {
        Ok(fixes) => axum::Json(json!({ "ok": true, "fixes": fixes })).into_response(),
        Err(e) => fail(&e),
    }
}

// ── What needs action ─────────────────────────────────────────────────

/// How many fresh emails we give for analysis, and over how many days.
const TODAY_LETTERS: i64 = 25;
const TODAY_DAYS: i64 = 7;

#[derive(Debug, Deserialize, Default)]
pub struct TodayForm {
    /// Recompute even if it was already computed today.
    #[serde(default)]
    pub again: String,
}

/// Emails of the last days that wait for action: a reply, a decision, a payment.
///
/// We take the inbox emails from people (newsletters and notifications do not wait for action) and
/// give the model the beginning of each. It is computed once a day and over the same set of
/// emails: a new one arrived, and we compute again.
pub async fn today(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
    axum::Form(form): axum::Form<TodayForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return axum::http::StatusCode::UNAUTHORIZED.into_response();
    };
    let locale = resolve_locale(&jar, &headers, &LangQuery::default());
    let dict = crate::i18n::dictionary(locale);

    let result = async {
        let access = access(&state, &user)?;
        let now = chrono::Utc::now();
        let since = now.timestamp() - TODAY_DAYS * 86_400;

        // Emails each separately, not as conversation rows: the task is often
        // named in the first email of the conversation, not in the last.
        let fresh = state.store.inbox_since(user.id, since, TODAY_LETTERS, true)?;
        if fresh.is_empty() {
            return Ok((Vec::new(), fresh));
        }

        let ids: Vec<i64> = fresh.iter().map(|m| m.id).collect();
        let stamp = format!(
            "{}:{locale}:{}",
            now.format("%Y-%m-%d"),
            ids.iter().map(|id| id.to_string()).collect::<Vec<_>>().join(",")
        );
        if form.again != "1" {
            if let Some(found) = state
                .store
                .assist_cached(user.id, "today", 0, &stamp)?
                .and_then(|raw| serde_json::from_str::<Vec<assist::Todo>>(&raw).ok())
            {
                return Ok((found, fresh));
            }
        }

        // The text comes from the search index: opening two dozen emails from disk
        // for their first lines is pointless.
        let texts = state.store.indexed_text(&ids)?;
        let letters: Vec<Letter> = fresh
            .iter()
            .map(|m| Letter {
                sender: if m.from_name.trim().is_empty() {
                    m.from_addr.clone()
                } else {
                    format!("{} <{}>", m.from_name, m.from_addr)
                },
                // What was already replied to the assistant must know: the task
                // is most likely done.
                subject: if m.flags.has(crate::store::models::Flags::ANSWERED) {
                    format!("{} (already replied)", m.subject)
                } else {
                    m.subject.clone()
                },
                when: crate::when::stamp(m.received_at),
                text: texts.get(&m.id).cloned().unwrap_or_else(|| m.preview.clone()),
            })
            .collect();

        let found = assist::todo(
            &access,
            &letters,
            language_of(locale),
            &now.format("%Y-%m-%d").to_string(),
        )
        .await?;
        state
            .store
            .put_assist_cached(user.id, "today", 0, &stamp, &serde_json::to_string(&found)?, &access.model)
            .ok();
        Ok::<_, anyhow::Error>((found, fresh))
    }
    .await;

    match result {
        Ok((found, fresh)) => {
            let items: Vec<_> = found
                .iter()
                .filter_map(|todo| fresh.get(todo.n - 1).map(|m| (todo, m)))
                .map(|(todo, m)| {
                    json!({
                        "id": m.id,
                        "what": todo.what,
                        "due": todo.due,
                        "sender": if m.from_name.trim().is_empty() { m.from_addr.clone() } else { m.from_name.clone() },
                        "subject": if m.subject.trim().is_empty() { dict.get("no_subject").cloned().unwrap_or_default() } else { m.subject.clone() },
                        "when": crate::when::date_short(m.received_at, &dict),
                    })
                })
                .collect();
            let nothing = dict.get("assist_today_nothing").cloned().unwrap_or_default();
            axum::Json(json!({ "ok": true, "items": items, "nothing": nothing })).into_response()
        }
        Err(e) => fail(&e),
    }
}

