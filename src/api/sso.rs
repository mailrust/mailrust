// SPDX-License-Identifier: LicenseRef-mailrust-EE
//! Single sign-on: the road to the sign-in service and back.
//!
//! `/login/sso` takes the person to the organisation's sign-in service,
//! `/login/sso/callback` meets them with a code, exchanges the code for an identity token
//! and by it either lets them in or links the service to an already signed-in
//! person (the same road, started from the settings: `/settings/sso/link`).
//!
//! What the person left with (the check word, the departure token, whom we are linking)
//! travels with them, in a cookie sealed with the master key: it cannot be read or
//! altered in the browser, and the server has nothing to store. Those who do not
//! sign in leave too, and if the server stored every departure, requests to the sign-in page could
//! fill up its memory. The return is accepted only in the browser
//! it left from: a link with someone else's code slipped in from outside signs
//! into nothing and links nothing.

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use axum_extra::extract::cookie::{Cookie, CookieJar, SameSite};
use serde::{Deserialize, Serialize};

use super::{AppState, LangQuery, client_ip, current_user, page_context, resolve_locale};
use crate::sso::{self, Setup};
use crate::store::models::Role;

/// What the person left for the sign-in service with.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Gone {
    /// The departure token: the service returns it together with the person.
    word: String,
    /// The check word: it goes to the service together with the code.
    verifier: String,
    /// What the service must return inside the identity token.
    nonce: String,
    /// Whom we are linking; `None` means the person is signing in.
    link_for: Option<i64>,
    /// Until which minute the return is accepted.
    until: i64,
}

/// The cookie in which the sealed departure travels.
const GONE_COOKIE: &str = "mailrust_sso";
/// Where it is needed, and nowhere else.
const GONE_PATH: &str = "/login/sso";
/// How long a person may spend at the sign-in service.
const GONE_TTL: i64 = 15 * 60;

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// Seals a departure: it cannot be read or altered in the browser.
fn seal(state: &AppState, gone: &Gone) -> anyhow::Result<String> {
    Ok(hex::encode(state.key.seal_str(&serde_json::to_string(gone)?)?))
}

/// Unseals a departure. A foreign, altered or expired cookie is nothing.
fn open(state: &AppState, raw: &str) -> Option<Gone> {
    let text = state.key.open_str(&hex::decode(raw.trim()).ok()?).ok()?;
    serde_json::from_str::<Gone>(&text).ok().filter(|gone| gone.until > now())
}

/// The dictionary key that explains a refusal. Foreign errors (connection, parsing)
/// are not retold to the person: "try later"; the details are in the log.
fn told_key(error: &anyhow::Error) -> &'static str {
    error.downcast_ref::<crate::i18n::Told>().map(|told| told.0).unwrap_or("told_sso_later")
}

/// A comparison that gives no hint through timing.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Takes the person to the sign-in service. `link_for` says whom we are linking.
async fn leave(state: &AppState, jar: CookieJar, link_for: Option<i64>) -> Result<Response, &'static str> {
    let setup = state.store.sso_setup(&state.key).ok().flatten().ok_or("told_sso_off")?;
    let found = sso::discover(&setup.issuer).await.map_err(|e| told_key(&e))?;
    let (Ok(word), Ok(nonce), Ok((verifier, challenge))) = (crate::store::outreach::new_token(), crate::store::outreach::new_token(), crate::oauth::proof()) else {
        return Err("told_sso_later");
    };
    let url = sso::authorize_url(&found, &setup, &sso::redirect_uri(), &word, &nonce, &challenge).map_err(|_| "told_sso_later")?;
    let sealed = seal(state, &Gone { word, verifier, nonce, link_for, until: now() + GONE_TTL }).map_err(|_| "told_sso_later")?;

    let mut cookie = Cookie::new(GONE_COOKIE, sealed);
    cookie.set_path(GONE_PATH);
    cookie.set_http_only(true);
    // Lax: the return from the service is a link followed from another site; with Strict
    // the cookie would not come along.
    cookie.set_same_site(SameSite::Lax);
    cookie.set_secure(!cfg!(debug_assertions));
    cookie.set_max_age(time::Duration::seconds(GONE_TTL));
    Ok((jar.add(cookie), Redirect::to(&url)).into_response())
}

/// Signing in through the service, from the sign-in page.
pub async fn start(State(state): State<AppState>, jar: CookieJar, headers: HeaderMap, Query(query): Query<LangQuery>) -> Response {
    if current_user(&state, &jar).is_some() {
        return Redirect::to("/mail").into_response();
    }
    match leave(&state, jar.clone(), None).await {
        Ok(response) => response,
        Err(key) => {
            let ctx = page_context(resolve_locale(&jar, &headers, &query), &jar);
            super::views::render_login(&state, &ctx, Some(&ctx.dict.get(key).cloned().unwrap_or_default()))
        }
    }
}

/// The session token for the "link" link.
///
/// Linking takes the person to another site, and the page policy does not allow
/// a form to do that (`form-action 'self'`): the browser silently stops the navigation.
/// So linking starts with a link. But a link, unlike a form,
/// can be slipped in from outside, and then the person's account would get
/// linked to whatever service account someone else had signed in with in their
/// browser. The token is computed from the session cookie itself, which another
/// site cannot learn: a link without it starts nothing.
pub fn link_key(session: &str) -> String {
    crate::hooks::sign(session.as_bytes(), b"sso-link")
}

#[derive(Debug, Deserialize)]
pub struct LinkQuery {
    #[serde(default)]
    pub k: String,
}

/// Linking the sign-in service to oneself, with a link from the settings.
pub async fn link(State(state): State<AppState>, jar: CookieJar, Query(query): Query<LinkQuery>) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };
    let session = jar.get(super::SESSION_COOKIE).map(|cookie| cookie.value().to_string()).unwrap_or_default();
    if session.is_empty() || !same(&link_key(&session), query.k.trim()) {
        // The link is not from our page, or is an old one from a previous session.
        return Redirect::to("/settings?failed=told_sso_state#sso").into_response();
    }
    match leave(&state, jar, Some(user.id)).await {
        Ok(response) => response,
        Err(key) => Redirect::to(&format!("/settings?failed={key}#sso")).into_response(),
    }
}

#[derive(Debug, Deserialize)]
pub struct ManageForm {
    /// `unlink` unlinks the service from oneself.
    #[serde(default)]
    pub action: String,
}

/// Unlink the sign-in service, from the settings.
pub async fn manage(State(state): State<AppState>, jar: CookieJar, axum::Form(form): axum::Form<ManageForm>) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };
    match form.action.as_str() {
        "unlink" => match state.store.unlink_sso(user.id) {
            Ok(true) => {
                crate::audit::note(&state.store, Some(&user), "sso_unlinked", "", "");
                Redirect::to("/settings?added=sso_unlinked#sso").into_response()
            }
            _ => Redirect::to("/settings#sso").into_response(),
        },
        _ => Redirect::to("/settings#sso").into_response(),
    }
}

#[derive(Debug, Deserialize)]
pub struct CallbackQuery {
    #[serde(default)]
    pub code: String,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub error: String,
}

/// Whom to let in with this identity token. `None` means nobody: the service
/// account is not linked to anyone, and the person cannot be recognised by address.
fn person_for(state: &AppState, setup: &Setup, who: &sso::Identity) -> anyhow::Result<Option<i64>> {
    let store = &state.store;
    if let Some(known) = store.sso_owner(&who.subject)? {
        return Ok(Some(known));
    }
    // There is no link. We recognise by address only when the service vouches
    // for it and its domain is named by the administrator.
    if !sso::trusted(setup, who) {
        return Ok(None);
    }
    match store.user_named(&who.email)? {
        // The sign-in name matched the address: this is the account that was created
        // for this person. One taken by another service account is left alone.
        Some(id) if store.sso_link(id)?.is_none() => {
            store.link_sso(id, &who.subject, &who.email)?;
            crate::audit::note_system(store, "sso_linked", &who.email, "");
            Ok(Some(id))
        }
        Some(_) => Ok(None),
        None if setup.join => {
            // The password is random and known to nobody: the person signs in through
            // the service; the administrator will set a password for them if needed.
            let password = format!("{}{}", crate::store::outreach::new_token()?, crate::store::outreach::new_token()?);
            let id = store.create_user(&who.email, &password, Role::User)?;
            store.link_sso(id, &who.subject, &who.email)?;
            crate::audit::note_system(store, "person_created", &who.email, "sso");
            Ok(Some(id))
        }
        None => Ok(None),
    }
}

/// Meets a person coming back from the sign-in service.
pub async fn callback(State(state): State<AppState>, jar: CookieJar, headers: HeaderMap, Query(query): Query<CallbackQuery>) -> Response {
    let ctx = page_context(resolve_locale(&jar, &headers, &LangQuery { lang: None }), &jar);
    let gone = jar.get(GONE_COOKIE).and_then(|cookie| open(&state, cookie.value()));
    // The departure has served its purpose, however the return ends.
    let jar = jar.remove(Cookie::build((GONE_COOKIE, "")).path(GONE_PATH));

    // The return is only in the same browser and only for one's own departure.
    let pending = gone.filter(|gone| !query.state.is_empty() && same(&gone.word, &query.state));
    let link_for = pending.as_ref().and_then(|pending| pending.link_for);
    // The refusal is shown where the person expects it: to a signed-in one (they were linking
    // the service or opened an old return link) in the settings, to everyone else
    // on the sign-in page. For a signed-in person, a sign-in form with a refusal would say
    // they had been thrown out, and that is not so.
    let inside = link_for.is_some() || current_user(&state, &jar).is_some();
    let fail = |jar: CookieJar, key: &'static str| -> Response {
        if inside {
            (jar, Redirect::to(&format!("/settings?failed={key}#sso"))).into_response()
        } else {
            (jar, super::views::render_login(&state, &ctx, Some(&ctx.dict.get(key).cloned().unwrap_or_default()))).into_response()
        }
    };
    let Some(pending) = pending else {
        return fail(jar, "told_sso_state");
    };
    if !query.error.is_empty() || query.code.is_empty() {
        // The person pressed "cancel", or the service refused by itself.
        tracing::info!("SSO: provider returned the user without a code ({})", query.error.chars().take(60).collect::<String>());
        return fail(jar, "told_sso_denied");
    }
    let Ok(Some(setup)) = state.store.sso_setup(&state.key) else {
        return fail(jar, "told_sso_off");
    };

    let who = async {
        let found = sso::discover(&setup.issuer).await?;
        let token = sso::exchange(&found, &setup, &sso::redirect_uri(), &query.code, &pending.verifier).await?;
        sso::read_id_token(&setup, &token, &pending.nonce, chrono::Utc::now().timestamp())
    }
    .await;
    let who = match who {
        Ok(who) => who,
        Err(e) => {
            tracing::info!("SSO: ID token not accepted: {e:#}");
            return fail(jar, told_key(&e));
        }
    };

    // Linking: the same person who left, and still signed in.
    if let Some(user_id) = pending.link_for {
        let Some(user) = current_user(&state, &jar).filter(|user| user.id == user_id) else {
            return (jar, Redirect::to("/login")).into_response();
        };
        return match state.store.link_sso(user.id, &who.subject, &who.email) {
            Ok(()) => {
                crate::audit::note(&state.store, Some(&user), "sso_linked", &who.email, "");
                (jar, Redirect::to("/settings?added=sso_linked#sso")).into_response()
            }
            Err(e) => fail(jar, told_key(&e)),
        };
    }

    // Signing in.
    let found = match person_for(&state, &setup, &who) {
        Ok(found) => found,
        Err(e) => {
            tracing::warn!("SSO: user lookup failed: {e:#}");
            return fail(jar, "told_sso_later");
        }
    };
    // The sign-in service does not let in a disabled person, just like the password.
    let user = found.and_then(|id| state.store.list_users().unwrap_or_default().into_iter().find(|user| user.id == id && user.is_active));
    let Some(user) = user else {
        // The log gets the address that knocked: the identity token itself does not go there.
        crate::audit::note(&state.store, None, "login_failed", "", if who.email.is_empty() { "sso" } else { who.email.as_str() });
        return fail(jar, "told_sso_unknown");
    };
    if let Err(e) = state.store.touch_sso(user.id) {
        tracing::warn!("SSO: sign-in of {} not recorded: {e:#}", user.login);
    }
    let user_agent = headers.get(header::USER_AGENT).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    // The sign-in service replaces the password, not the second step: whoever turned on
    // a code is asked for it.
    match state.store.totp_enabled(user.id) {
        Ok(true) => super::ask_code(&state, jar, &ctx, user.id, &user_agent),
        Ok(false) => super::open_session(&state, jar, user.id, &user_agent, &client_ip(&headers), "login_sso"),
        Err(e) => super::render_error(e),
    }
}

#[derive(Debug, Deserialize)]
pub struct SetupForm {
    /// `save` (the default) records the setting, `drop` removes single sign-on.
    #[serde(default)]
    pub action: String,
    #[serde(default)]
    pub issuer: String,
    #[serde(default)]
    pub client_id: String,
    /// Empty means keep the previous secret.
    #[serde(default)]
    pub client_secret: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub domains: String,
    #[serde(default)]
    pub join: Option<String>,
}

/// Single sign-on settings, in the administrator console.
pub async fn admin(State(state): State<AppState>, jar: CookieJar, axum::Form(form): axum::Form<SetupForm>) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };
    if user.role != Role::Admin {
        return StatusCode::NOT_FOUND.into_response();
    }
    let store = &state.store;
    let failed = |key: &str| Redirect::to(&format!("/admin?failed={key}#sso")).into_response();

    if form.action == "drop" {
        let before = store.sso_shown().issuer;
        if store.drop_sso().is_err() {
            return failed("told_sso_later");
        }
        sso::forget();
        if !before.is_empty() {
            crate::audit::note(store, Some(&user), "sso_dropped", &before, "");
        }
        return Redirect::to("/admin?saved=admin_sso_dropped#sso").into_response();
    }

    let setup = Setup {
        issuer: form.issuer.clone(),
        client_id: form.client_id.clone(),
        client_secret: form.client_secret.clone(),
        label: form.label.clone(),
        domains: sso::clean_domains(&form.domains),
        // The switch sends a value only when it is on; an empty field
        // means "off", whatever sent it.
        join: form.join.as_deref().is_some_and(|value| !matches!(value.trim(), "" | "0")),
    };
    // First we ask the service itself: an address with a typo must not silently
    // leave people with a button that leads nowhere.
    let issuer = match sso::clean_issuer(&setup.issuer) {
        Ok(issuer) => issuer,
        Err(e) => return failed(told_key(&e)),
    };
    sso::forget();
    if let Err(e) = sso::discover(&issuer).await {
        return failed(told_key(&e));
    }
    match store.set_sso(&state.key, &setup) {
        Ok(changed) => {
            // The secret does not go to the log: only the service address and the fact that links were reset.
            crate::audit::note(store, Some(&user), "sso_set", &issuer, if changed { "links-reset" } else { "" });
            Redirect::to("/admin?saved=admin_sso_saved#sso").into_response()
        }
        Err(e) => failed(told_key(&e)),
    }
}
