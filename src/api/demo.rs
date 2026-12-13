// SPDX-License-Identifier: AGPL-3.0-only
//! The demo over HTTP: one-button sign-in and what is closed (see `crate::demo`).

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::Next;
use axum::response::{Html, IntoResponse, Response};
use axum_extra::extract::CookieJar;

use super::{AppState, LangQuery, asset_version, client_ip, page_context, render_error, resolve_locale};

/// Middleware: in the demo, what is closed never reaches the handler. The answer is a page
/// in words: this is off in the demo and why, while it works in your own installation.
pub async fn gate(State(state): State<AppState>, jar: CookieJar, headers: HeaderMap, request: Request, next: Next) -> Response {
    let (method, path) = (request.method().as_str().to_string(), request.uri().path().to_string());
    if crate::demo::blocked(&method, &path) {
        return off(&state, &jar, &headers);
    }
    if !crate::demo::watched(&method, &path) {
        return next.run(request).await;
    }
    // Not everything under the path is closed, only one action: read the form here and
    // hand it to the handler intact.
    let (parts, body) = request.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, FORM_MAX).await else {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    };
    if form_urlencoded::parse(&bytes).any(|(name, value)| name == "action" && crate::demo::blocked_action(&path, &value)) {
        return off(&state, &jar, &headers);
    }
    next.run(Request::from_parts(parts, Body::from(bytes))).await
}

/// An action form is never larger: that is thousands of selected emails.
const FORM_MAX: usize = 4 * 1024 * 1024;

fn off(state: &AppState, jar: &CookieJar, headers: &HeaderMap) -> Response {
    let locale = resolve_locale(jar, headers, &LangQuery::default());
    let ctx = page_context(locale, jar);
    let word = |key: &str| ctx.dict.get(key).cloned().unwrap_or_default();
    let rendered = state.templates.get_template("error.html").and_then(|template| {
        template.render(minijinja::context! {
            t => ctx.dict.clone(),
            locale => ctx.locale,
            asset_version => asset_version(),
            look => ctx.look,
            code => "demo",
            title => word("demo_off_title"),
            text => word("demo_off_text"),
        })
    });
    match rendered {
        Ok(html) => (StatusCode::FORBIDDEN, Html(html)).into_response(),
        Err(e) => render_error(e.into()),
    }
}

/// "Open the demo": sign-in as the demo person without a password. Outside the demo
/// the page does not exist.
pub async fn enter(State(state): State<AppState>, jar: CookieJar, headers: HeaderMap) -> Response {
    if !crate::demo::on() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let login = crate::demo::person();
    let Some(user) = state.store.list_users().ok().and_then(|users| users.into_iter().find(|user| user.login == login)) else {
        tracing::warn!("demo: no user '{login}', nothing to sign in to");
        return StatusCode::NOT_FOUND.into_response();
    };
    let user_agent = headers.get(header::USER_AGENT).and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
    super::open_session(&state, jar, user.id, &user_agent, &client_ip(&headers), "login")
}
