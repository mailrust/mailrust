// SPDX-License-Identifier: LicenseRef-mailrust-EE
//! The customer account: `mailrust.com/account` ("My licenses").
//!
//! A customer has no account or password: they enter the address they
//! bought with and get an email with a link. The link lets them in for a day, into a browser
//! cookie scoped to `/account`. Inside: their licenses: term, mailboxes,
//! key, "send me the key again".
//!
//! Whoever has no licenses gets no link, but the page answers the same:
//! the form cannot reveal whether anyone bought with this address. Link emails
//! are counted per address and per visitor, so the form cannot become
//! a cannon aimed at other people's mailboxes.
//!
//! Only the vendor has the account page (`license::vendor()`); customers' installations return 404.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum_extra::extract::CookieJar;
use axum_extra::extract::cookie::{Cookie, SameSite};
use serde::Deserialize;

use super::{AppState, client_ip, render_error};

const COOKIE: &str = "mailrust_account";

/// How long a link lets you in.
const LINK_SECONDS: i64 = 24 * 3600;

/// How many link emails per hour per address and per visitor.
const PER_EMAIL: u32 = 3;
const PER_VISITOR: u32 = 10;

static SENT: LazyLock<Mutex<HashMap<String, (i64, u32)>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// Whether one more may be sent, counting it.
fn allowed_once(key: String, limit: u32) -> bool {
    let hour = chrono::Utc::now().timestamp() / 3600;
    let Ok(mut sent) = SENT.lock() else { return false };
    sent.retain(|_, (at, _)| *at == hour);
    let entry = sent.entry(key).or_insert((hour, 0));
    if entry.1 >= limit {
        return false;
    }
    entry.1 += 1;
    true
}

#[derive(Debug, Deserialize, Default)]
pub struct AccountQuery {
    /// What to say above the form: `sent`, `expired`, `key`, `busy`.
    #[serde(default)]
    pub said: String,
}

/// The signed-in customer's address, for other account pages (`/account/billing`).
pub(super) fn signed_in(state: &AppState, jar: &CookieJar) -> Option<String> {
    who(state, jar)
}

fn who(state: &AppState, jar: &CookieJar) -> Option<String> {
    let token = jar.get(COOKIE)?.value().to_string();
    state.store.customer_of(&token).ok().flatten()
}

pub async fn page(State(state): State<AppState>, jar: CookieJar, Query(query): Query<AccountQuery>) -> Response {
    if !crate::license::vendor() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let email = who(&state, &jar);
    let today = chrono::Utc::now().date_naive();
    let licenses: Vec<minijinja::Value> = match &email {
        Some(email) => state
            .store
            .licenses_of(email)
            .unwrap_or_default()
            .iter()
            .map(|license| {
                let until = chrono::NaiveDate::parse_from_str(&license.until, "%Y-%m-%d").unwrap_or(today);
                let left = (until - today).num_days();
                minijinja::context! {
                    id => license.id.clone(),
                    name => license.name.clone(),
                    boxes => license.boxes,
                    starts => license.starts.clone(),
                    until => license.until.clone(),
                    status => if left < 0 { "ended" } else if left < 30 { "ending" } else { "active" },
                    key => license.key.clone(),
                }
            })
            .collect(),
        None => Vec::new(),
    };
    super::www::show(&state, &jar, "site/account.html", minijinja::context! {
        email => email.clone().unwrap_or_default(),
        licenses => licenses,
        said => query.said.clone(),
    })
}

#[derive(Debug, Deserialize, Default)]
pub struct AskForm {
    #[serde(default)]
    pub email: String,
}

/// "Send me a link": the email goes only if the address has licenses;
/// the page answers the same either way.
pub async fn ask(State(state): State<AppState>, headers: HeaderMap, axum::Form(form): axum::Form<AskForm>) -> Response {
    if !crate::license::vendor() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let email = form.email.trim().to_lowercase();
    if email.is_empty() || email.len() > 254 || matches!(crate::verify::shape(&email), crate::verify::Verdict::Shape) {
        return Redirect::to("/account?said=bad").into_response();
    }
    if !allowed_once(format!("ip:{}", client_ip(&headers)), PER_VISITOR) || !allowed_once(format!("to:{email}"), PER_EMAIL) {
        return Redirect::to("/account?said=busy").into_response();
    }
    let has = state.store.licenses_of(&email).map(|found| !found.is_empty()).unwrap_or(false);
    if has && let Some(user) = super::licenses::vendor_sender(&state) {
        match state.store.create_customer_link(&email, LINK_SECONDS) {
            Ok(token) => {
                let url = format!("{}/account/{token}", crate::site::base());
                let text = format!(
                    "Hello,\n\nHere is your link to your mailrust licenses:\n\n{url}\n\n\
                     It signs you in for 24 hours. If you did not ask for it, just ignore this email.\n\nmailrust\n"
                );
                if let Err(why) = super::licenses::mail(&state, &user, &email, "Your mailrust licenses: sign-in link", text).await {
                    tracing::warn!("account: link not sent ({why})");
                }
            }
            Err(e) => tracing::warn!("account: link not saved: {e:#}"),
        }
    }
    Redirect::to("/account?said=sent").into_response()
}

/// The link from the email: valid means into the cookie and to the page, otherwise say so.
pub async fn enter(State(state): State<AppState>, jar: CookieJar, Path(token): Path<String>) -> Response {
    if !crate::license::vendor() {
        return StatusCode::NOT_FOUND.into_response();
    }
    if !matches!(state.store.customer_of(&token), Ok(Some(_))) {
        return Redirect::to("/account?said=expired").into_response();
    }
    let mut cookie = Cookie::new(COOKIE, token);
    cookie.set_path("/account");
    cookie.set_http_only(true);
    cookie.set_same_site(SameSite::Lax);
    cookie.set_secure(!cfg!(debug_assertions));
    cookie.set_max_age(time::Duration::seconds(LINK_SECONDS));
    (jar.add(cookie), Redirect::to("/account")).into_response()
}

#[derive(Debug, Deserialize, Default)]
pub struct KeyForm {
    #[serde(default)]
    pub id: String,
}

/// "Send me the key again": only one's own license and only to oneself.
pub async fn resend(State(state): State<AppState>, jar: CookieJar, axum::Form(form): axum::Form<KeyForm>) -> Response {
    if !crate::license::vendor() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Some(email) = who(&state, &jar) else {
        return Redirect::to("/account?said=expired").into_response();
    };
    let Some(license) = state.store.licenses_of(&email).unwrap_or_default().into_iter().find(|license| license.id == form.id.trim()) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !allowed_once(format!("key:{}", license.id), PER_EMAIL) {
        return Redirect::to("/account?said=busy").into_response();
    }
    let Some(user) = super::licenses::vendor_sender(&state) else {
        return render_error(anyhow::anyhow!("no vendor sender"));
    };
    match super::licenses::send(&state, &user, &license.id, &license.name, &license.email, &license.key, &license.boxes, &license.until).await {
        Ok(()) => Redirect::to("/account?said=key").into_response(),
        Err(_) => Redirect::to("/account?said=busy").into_response(),
    }
}

/// Sign out: the link no longer lets anyone in, the cookie is erased.
pub async fn out(State(state): State<AppState>, jar: CookieJar) -> Response {
    if let Some(cookie) = jar.get(COOKIE) {
        state.store.forget_customer_link(cookie.value()).ok();
    }
    let mut gone = Cookie::from(COOKIE);
    gone.set_path("/account");
    (jar.remove(gone), Redirect::to("/account")).into_response()
}
