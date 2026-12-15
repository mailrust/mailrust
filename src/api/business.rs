// SPDX-License-Identifier: AGPL-3.0-only
//! The Business edition lock.
//!
//! What is paid is decided here, in one table of addresses (`LOCKED`). All of
//! the mail is free; Business is outreach, newsletters, deliverability, agents,
//! single sign-on settings and the log export. Without a license (see
//! `crate::license`) a section's page says what it holds and how to
//! turn it on; the section's forms are not accepted; the website API and agents get
//! a refusal in words.
//!
//! What a person sees from outside (unsubscribe, subscription confirmation, counters,
//! newsletter images, booking) is never closed: they must not
//! suffer because the sender's license ran out. Single sign-on
//! always works too: only its settings are closed, not the
//! door to the mail.

use axum::extract::{Request, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum_extra::extract::CookieJar;
use serde_json::json;

use super::{AppState, LangQuery, current_user, page_context, render_error, resolve_locale};
use crate::license::Status;
use crate::store::models::Role;

/// A Business section.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Area {
    Outreach,
    Newsletters,
    Delivery,
    Agents,
    Sso,
    Journal,
}

impl Area {
    /// The section name for pages and markup.
    pub fn name(self) -> &'static str {
        match self {
            Area::Outreach => "outreach",
            Area::Newsletters => "mailings",
            Area::Delivery => "delivery",
            Area::Agents => "agents",
            Area::Sso => "sso",
            Area::Journal => "journal",
        }
    }

    /// Where to return after a refused form and after starting the trial.
    pub fn home(self) -> &'static str {
        match self {
            Area::Outreach => "/outreach",
            Area::Newsletters => "/mailings",
            Area::Delivery => "/delivery",
            Area::Agents => "/agents",
            Area::Sso => "/admin#sso",
            Area::Journal => "/admin#journal",
        }
    }

    /// The sidebar item.
    fn nav(self) -> &'static str {
        match self {
            Area::Outreach => "outreach",
            Area::Newsletters => "mailings",
            Area::Delivery => "delivery",
            Area::Agents => "agents",
            Area::Sso | Area::Journal => "admin",
        }
    }

    /// The title: a dictionary key.
    fn title(self) -> &'static str {
        match self {
            Area::Outreach => "outreach_title",
            Area::Newsletters => "mailing_title",
            Area::Delivery => "delivery_title",
            Area::Agents => "agents_title",
            Area::Sso => "sso_title",
            Area::Journal => "admin_journal",
        }
    }
}

/// Business addresses: the path, whether everything under it is closed, and whose section it is.
const LOCKED: [(&str, bool, Area); 14] = [
    ("/outreach", true, Area::Outreach),
    ("/api/v1/campaigns", true, Area::Outreach),
    ("/api/v1/prospects", true, Area::Outreach),
    ("/mailings", true, Area::Newsletters),
    ("/api/v1/lists", true, Area::Newsletters),
    ("/api/v1/subscribers", true, Area::Newsletters),
    ("/delivery", true, Area::Delivery),
    ("/settings/warmup", false, Area::Delivery),
    ("/agents", false, Area::Agents),
    ("/admin/agents", false, Area::Agents),
    ("/mcp", false, Area::Agents),
    ("/mcp/authorize", false, Area::Agents),
    ("/admin/sso", false, Area::Sso),
    ("/admin/audit.csv", false, Area::Journal),
];

/// Whose section this address belongs to; `None` if it is not Business.
pub fn area_of(path: &str) -> Option<Area> {
    LOCKED
        .iter()
        .find(|(at, deep, _)| path == *at || (*deep && path.strip_prefix(at).is_some_and(|rest| rest.starts_with('/'))))
        .map(|(_, _, area)| *area)
}

/// Middleware: a Business address without a license does not reach the handler.
pub async fn gate(State(state): State<AppState>, jar: CookieJar, headers: HeaderMap, request: Request, next: Next) -> Response {
    let path = request.uri().path().to_string();
    let Some(area) = area_of(&path) else {
        return next.run(request).await;
    };
    // A browser preflight request (CORS) passes: the real request
    // that follows gets a refusal in words, not "network unavailable".
    if request.method() == Method::OPTIONS {
        return next.run(request).await;
    }
    let status = crate::license::status(&state.store);
    // In hosting mode Business is also a switch on each person (see src/hosting.rs):
    // the license is the host's, and the host turns it on for the mailboxes that paid.
    let mailbox_off = status.business() && owner(&state, &jar, request.headers(), &path).is_some_and(|user| !personal(&user));
    if status.business() && !mailbox_off {
        return next.run(request).await;
    }
    if mailbox_off && path.starts_with("/api/") {
        let body = json!({
            "ok": false,
            "error": "business_required",
            "message": "this is part of Business, and Business is not on for this mailbox: ask your hosting provider",
        });
        return (StatusCode::PAYMENT_REQUIRED, axum::Json(body)).into_response();
    }
    if mailbox_off && path == "/mcp" {
        let body = json!({
            "jsonrpc": "2.0",
            "error": {
                "code": -32001,
                "message": "AI agents are part of Business, and Business is not on for this mailbox. Ask your hosting provider to turn it on.",
            },
        });
        return (StatusCode::FORBIDDEN, axum::Json(body)).into_response();
    }
    if path.starts_with("/api/") {
        let body = json!({
            "ok": false,
            "error": "business_required",
            "message": "this is part of mailrust Business: the license of this installation is not active",
        });
        return (StatusCode::PAYMENT_REQUIRED, axum::Json(body)).into_response();
    }
    if path == "/mcp" {
        // For an agent, a JSON-RPC error: the program will show its text to the person.
        let body = json!({
            "jsonrpc": "2.0",
            "error": {
                "code": -32001,
                "message": "AI agents are part of mailrust Business, and Business is not active on this installation. \
                            An administrator can start a 14-day trial or enter a license key in Admin, License.",
            },
        });
        return (StatusCode::FORBIDDEN, axum::Json(body)).into_response();
    }
    // Not signed in: as before, the handler itself sends to sign-in.
    let Some(user) = current_user(&state, &jar) else {
        return next.run(request).await;
    };
    if request.method() != Method::GET {
        return Redirect::to(area.home()).into_response();
    }
    let locale = resolve_locale(&jar, &headers, &LangQuery { lang: None });
    let ctx = page_context(locale, &jar);
    match page(&state, &user, &ctx, area, &status) {
        Ok(html) => Html(html).into_response(),
        Err(e) => render_error(e),
    }
}

/// Whose request this is: the signed-in person, the owner of a website key, or the person
/// an agent works for. `None` when nobody is recognised: then the handler answers as it does.
fn owner(state: &AppState, jar: &CookieJar, headers: &HeaderMap, path: &str) -> Option<crate::store::users::User> {
    let bearer = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split_once(' '))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
        .map(|(_, token)| token.trim().to_string());
    let user_id = if path.starts_with("/api/") {
        state.store.api_key_by_secret(bearer.as_deref()?).ok().flatten()?.user_id
    } else if path == "/mcp" {
        let token = bearer?;
        let agent = if token.starts_with(crate::store::grants::ACCESS_PREFIX) { state.store.agent_by_access(&token) } else { state.store.agent_by_key(&token) };
        agent.ok().flatten()?.user_id
    } else {
        return current_user(state, jar);
    };
    state.store.user_by_id(user_id).ok().flatten()
}

/// Business is on for this person: always on an ordinary installation, per mailbox in
/// hosting mode. The host's administrators always have it.
fn personal(user: &crate::store::users::User) -> bool {
    user.business || user.role == Role::Admin
}

/// The page of a closed section: what it holds and how to turn it on.
fn page(state: &AppState, user: &crate::store::users::User, ctx: &super::PageContext, area: Area, status: &Status) -> anyhow::Result<String> {
    let word = |key: &str| ctx.dict.get(key).cloned().unwrap_or_else(|| key.to_string());
    let title = word(area.title());
    let ended = match status {
        Status::Expired { license, .. } => word("business_ended")
            .replace("{id}", &license.id)
            .replace("{date}", &license.until.format("%Y-%m-%d").to_string()),
        _ => String::new(),
    };
    let template = state.templates.get_template("business.html")?;
    Ok(template.render(minijinja::context! {
        t => ctx.dict.clone(),
        locale => ctx.locale,
        locales => ctx.locales.clone(),
        asset_version => super::asset_version(),
        look => ctx.look,
        shell => super::shell::build(state, user, ctx, area.nav()),
        area => area.name(),
        title => title.clone(),
        heading => word("business_heading").replace("{area}", &title),
        ended => ended,
        admin => user.role == Role::Admin,
        hosted => user.mailbox,
        can_try => status.can_try(),
        back => area.home(),
        pricing => crate::license::PRICING_URL,
    })?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paid_by_address() {
        for (path, area) in [
            ("/outreach", Some(Area::Outreach)),
            ("/outreach/campaign", Some(Area::Outreach)),
            ("/outreach/prospects.csv", Some(Area::Outreach)),
            ("/mailings/issue", Some(Area::Newsletters)),
            ("/api/v1/subscribers", Some(Area::Newsletters)),
            ("/api/v1/prospects/state", Some(Area::Outreach)),
            ("/delivery/probe", Some(Area::Delivery)),
            ("/settings/warmup", Some(Area::Delivery)),
            ("/agents", Some(Area::Agents)),
            ("/mcp", Some(Area::Agents)),
            ("/mcp/authorize", Some(Area::Agents)),
            ("/admin/sso", Some(Area::Sso)),
            ("/admin/audit.csv", Some(Area::Journal)),
        ] {
            assert_eq!(area_of(path), area, "{path}");
        }
        // Mail, sign-in, unsubscribe, subscription and everything a person sees from outside
        // are free.
        for path in [
            "/", "/mail", "/admin", "/settings", "/login/sso", "/settings/sso/link", "/outreachx", "/u/abc", "/s/key",
            "/s/c/token", "/t/o/x.gif", "/t/c/x/1", "/m/pic", "/t/ping", "/api/v1/send", "/mcp/token", "/mcp/register",
            "/meet/anna", "/analytics", "/calendar", "/tasks", "/contacts", "/agentsx", "/docs/agents/rights",
        ] {
            assert_eq!(area_of(path), None, "{path}");
        }
    }
}
