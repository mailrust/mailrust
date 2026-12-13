// SPDX-License-Identifier: AGPL-3.0-only
//! First run: the first administrator and the installation address.
//!
//! The page lives while the installation has no people, and opens
//! only with the first-run token (see `crate::site`). Then it is closed
//! for good: the administrator changes the address in the console, people are added in
//! settings.

use axum::extract::{Query, State};
use axum::http::HeaderMap;
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum_extra::extract::cookie::CookieJar;
use serde::Deserialize;

use super::{AppState, LangQuery, PageContext, asset_version, page_context, render_error, resolve_locale};

/// Two people at once will not create two owners: the "no people" check and creation
/// run under one lock.
static ONE_AT_A_TIME: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Whether the installation has at least one person. A database failure counts as "yes":
/// opening first run by mistake is worse than not opening it.
pub fn done(state: &AppState) -> bool {
    state.store.count_users().map(|count| count > 0).unwrap_or(true)
}

#[derive(Debug, Default, Deserialize)]
pub struct SetupQuery {
    #[serde(default)]
    pub token: String,
    #[serde(default)]
    pub lang: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct SetupForm {
    #[serde(default)]
    pub token: String,
    #[serde(default)]
    pub login: String,
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    pub password2: String,
    #[serde(default)]
    pub public_url: String,
}

/// The address the page was opened with: that is what we offer to save. Behind a reverse
/// proxy, the scheme and name come from headers.
fn seen_url(headers: &HeaderMap) -> String {
    let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok()).map(|v| v.split(',').next().unwrap_or("").trim().to_string()).filter(|v| !v.is_empty());
    let host = header("x-forwarded-host").or_else(|| header("host")).unwrap_or_default();
    let scheme = header("x-forwarded-proto").unwrap_or_else(|| if crate::tls::tls_on() { "https" } else { "http" }.into());
    crate::site::clean(&format!("{scheme}://{host}")).unwrap_or_default()
}

pub async fn page(State(state): State<AppState>, jar: CookieJar, headers: HeaderMap, Query(query): Query<SetupQuery>) -> Response {
    if done(&state) {
        return Redirect::to("/login").into_response();
    }
    let locale = resolve_locale(&jar, &headers, &LangQuery { lang: query.lang.clone() });
    let ctx = page_context(locale, &jar);
    // A token from the link that does not fit is not hidden in the field: let it be seen
    // so the right one can be pasted.
    let token = if crate::site::token_ok(&state.data_dir, &query.token) { query.token.trim().to_string() } else { String::new() };
    let error = (!query.token.trim().is_empty() && token.is_empty()).then(|| word(&ctx, "setup_token_wrong"));
    render(&state, &ctx, &token, "admin", &seen_url(&headers), error.as_deref())
}

pub async fn submit(State(state): State<AppState>, jar: CookieJar, headers: HeaderMap, axum::Form(form): axum::Form<SetupForm>) -> Response {
    let _turn = ONE_AT_A_TIME.lock().await;
    if done(&state) {
        return Redirect::to("/login").into_response();
    }
    let locale = resolve_locale(&jar, &headers, &LangQuery::default());
    let ctx = page_context(locale, &jar);
    let ip = super::client_ip(&headers);
    let login = form.login.trim();
    let token_ok = crate::site::token_ok(&state.data_dir, &form.token);
    // A wrong token is not put back into the form: let them paste it again.
    let token = if token_ok { form.token.trim() } else { "" };
    let again = |key: &str| render(&state, &ctx, token, login, &form.public_url, Some(&word(&ctx, key)));

    // The token is being guessed: lock it like sign-in: the same counter, its own name.
    if matches!(state.store.login_locked(&ip, "~setup"), Ok(left) if left > 0) {
        return again("setup_locked");
    }
    state.store.note_attempt(&ip, "~setup", token_ok).ok();
    if !token_ok {
        return again("setup_token_wrong");
    }
    if login.is_empty() || login.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return again("people_login_empty");
    }
    if form.password.chars().count() < super::settings::MIN_PASSWORD {
        return again("password_short");
    }
    if form.password != form.password2 {
        return again("setup_password_mismatch");
    }
    if crate::site::clean(&form.public_url).is_err() {
        return again("told_public_url_wrong");
    }

    let user_id = match state.store.create_user(login, &form.password, crate::store::models::Role::Admin) {
        Ok(id) => id,
        Err(e) => return render_error(e),
    };
    let url = match crate::site::set(&state.store, &form.public_url) {
        Ok(url) => url,
        Err(e) => return render_error(e),
    };
    crate::site::setup_done(&state.data_dir);
    tracing::info!("first run done: administrator {login}, address {url}");
    if let Ok(Some(user)) = state.store.find_user_by_login(login) {
        crate::audit::note(&state.store, Some(&user), "setup_done", &url, "");
    }

    let user_agent = headers.get(axum::http::header::USER_AGENT).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    super::open_session(&state, jar, user_id, &user_agent, &ip, "login")
}

fn word(ctx: &PageContext, key: &str) -> String {
    ctx.dict.get(key).cloned().unwrap_or_else(|| key.to_string())
}

fn render(state: &AppState, ctx: &PageContext, token: &str, login: &str, public_url: &str, error: Option<&str>) -> Response {
    let template = match state.templates.get_template("setup.html") {
        Ok(t) => t,
        Err(e) => return render_error(e.into()),
    };
    match template.render(minijinja::context! {
        t => ctx.dict.clone(),
        locale => ctx.locale,
        locales => ctx.locales.clone(),
        asset_version => asset_version(),
        look => ctx.look,
        token => token,
        login => login,
        public_url => public_url,
        min_password => super::settings::MIN_PASSWORD,
        error => error,
    }) {
        Ok(html) => Html(html).into_response(),
        Err(e) => render_error(e.into()),
    }
}
