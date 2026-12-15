// SPDX-License-Identifier: LicenseRef-mailrust-EE
//! The hosting API: the host's billing and panel manage its customers' mailboxes.
//!
//! One key for the whole installation (`mrh_…`, made in Admin, Hosting), in
//! `Authorization: Bearer`. JSON in, JSON out, always with `ok`.
//!
//!   GET    /api/hosting/v1/mailboxes[?domain=]   the customers' mailboxes
//!   POST   /api/hosting/v1/mailboxes             add one: {email, business?, password?}
//!   GET    /api/hosting/v1/mailboxes/{email}     one mailbox
//!   PATCH  /api/hosting/v1/mailboxes/{email}     {business?, active?, password?, send_limit?}
//!   DELETE /api/hosting/v1/mailboxes/{email}     remove it from mailrust (mail stays on the server)
//!   GET    /api/hosting/v1/domains               customers in numbers
//!   DELETE /api/hosting/v1/domains/{domain}      remove a customer from mailrust
//!   PUT    /api/hosting/v1/domains/{domain}/server   the domain's own mail server
//!   DELETE /api/hosting/v1/domains/{domain}/server   back to the default server
//!   GET    /api/hosting/v1/usage                 what to bill: Business mailboxes
//!
//! The API, the brand and Business come with a Business license; mail itself (sign-in
//! with the mailbox, spaces) works without one and never stops when a license ends.
//!
//! A mailbox added without a password is waiting: the person signs in with it once and
//! mailrust connects it. With a password it is connected at once (the password is checked
//! by the mail server), and its mail is there by the first sign-in.
//!
//! Nothing here touches the mail itself: removing a mailbox from mailrust leaves its
//! letters on the host's mail server, where they always were.

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Value, json};

use super::AppState;
use crate::hosting::SignIn;
use crate::store::hosting::Hosted;

fn reply(status: StatusCode, body: Value) -> Response {
    (status, Json(body)).into_response()
}

fn refuse(status: StatusCode, error: &str, message: &str) -> Response {
    reply(status, json!({ "ok": false, "error": error, "message": message }))
}

/// The request carries the hosting key, and hosting mode is on. A refusal comes ready.
fn admitted(state: &AppState, headers: &HeaderMap) -> Result<(), Response> {
    let secret = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split_once(' '))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
        .map(|(_, token)| token.trim().to_string())
        .unwrap_or_default();
    if secret.is_empty() {
        return Err(refuse(StatusCode::UNAUTHORIZED, "unauthorized", "send `Authorization: Bearer <hosting key>`"));
    }
    if !crate::hosting::api_key_ok(&state.store, &secret) {
        return Err(refuse(StatusCode::UNAUTHORIZED, "unauthorized", "unknown hosting key"));
    }
    if !crate::hosting::on(&state.store) {
        return Err(refuse(StatusCode::CONFLICT, "hosting_off", "hosting mode is off on this installation: turn it on in Admin, Hosting"));
    }
    if !crate::license::business(&state.store) {
        return Err(refuse(StatusCode::PAYMENT_REQUIRED, "license", "the hosting API comes with a Business license: install a key in Admin, License"));
    }
    Ok(())
}

fn shown(mailbox: &Hosted) -> Value {
    json!({
        "email": mailbox.email,
        "domain": mailbox.domain,
        "business": mailbox.business,
        "active": mailbox.active,
        "connected": mailbox.connected,
        "created_at": mailbox.created_at,
        "last_login_at": mailbox.last_login_at,
        // The host's server refused the saved password: the person must sign in again.
        "refused": mailbox.refused_at.is_some(),
        "refused_at": mailbox.refused_at,
        "send_limit": mailbox.send_limit,
    })
}

/// A server as the API shows it.
fn shown_server(server: &crate::hosting::Server) -> Value {
    json!({
        "imap_host": server.imap_host,
        "imap_port": server.imap_port,
        "imap_security": server.imap_security,
        "imap_trust": server.imap_trust,
        "smtp_host": server.smtp_host,
        "smtp_port": server.smtp_port,
        "smtp_security": server.smtp_security,
        "smtp_trust": server.smtp_trust,
    })
}

fn one(state: &AppState, email: &str) -> Response {
    match state.store.hosted_by_address(email) {
        Ok(Some(mailbox)) => reply(StatusCode::OK, json!({ "ok": true, "mailbox": shown(&mailbox) })),
        Ok(None) => refuse(StatusCode::NOT_FOUND, "not_found", "no such mailbox in mailrust"),
        Err(e) => failed(e),
    }
}

fn failed(e: anyhow::Error) -> Response {
    tracing::error!("hosting API: {e:#}");
    refuse(StatusCode::INTERNAL_SERVER_ERROR, "internal", "try again later")
}

#[derive(Debug, Deserialize)]
pub struct DomainQuery {
    #[serde(default)]
    pub domain: Option<String>,
}

pub async fn list(State(state): State<AppState>, headers: HeaderMap, Query(query): Query<DomainQuery>) -> Response {
    if let Err(refused) = admitted(&state, &headers) {
        return refused;
    }
    match state.store.hosted(query.domain.as_deref().filter(|d| !d.trim().is_empty())) {
        Ok(all) => reply(StatusCode::OK, json!({ "ok": true, "mailboxes": all.iter().map(shown).collect::<Vec<_>>() })),
        Err(e) => failed(e),
    }
}

pub async fn get(State(state): State<AppState>, headers: HeaderMap, Path(email): Path<String>) -> Response {
    if let Err(refused) = admitted(&state, &headers) {
        return refused;
    }
    one(&state, &email)
}

#[derive(Debug, Default, Deserialize)]
pub struct Change {
    #[serde(default)]
    pub email: String,
    #[serde(default)]
    pub business: Option<bool>,
    #[serde(default)]
    pub active: Option<bool>,
    #[serde(default)]
    pub password: Option<String>,
    /// Emails a day: a number, or `null` for the host's default. Absent: unchanged.
    #[serde(default, deserialize_with = "present")]
    pub send_limit: Option<Option<i64>>,
}

/// A field that may be `null`: present as `Some(None)`, absent as `None`.
fn present<'de, D: serde::Deserializer<'de>>(to: D) -> Result<Option<Option<i64>>, D::Error> {
    Option::<i64>::deserialize(to).map(Some)
}

fn body(raw: &[u8]) -> Result<Change, Response> {
    if raw.iter().all(u8::is_ascii_whitespace) {
        return Ok(Change::default());
    }
    serde_json::from_slice(raw).map_err(|e| refuse(StatusCode::BAD_REQUEST, "bad_json", &format!("the body is not the expected JSON: {e}")))
}

/// Adds a mailbox. Adding one that is already there changes nothing but `business`,
/// if it is given: a billing that repeats a request after a timeout gets the same answer.
pub async fn add(State(state): State<AppState>, headers: HeaderMap, raw: axum::body::Bytes) -> Response {
    if let Err(refused) = admitted(&state, &headers) {
        return refused;
    }
    let change = match body(&raw) {
        Ok(change) => change,
        Err(refused) => return refused,
    };
    let email = change.email.trim().to_lowercase();
    let setup = crate::hosting::setup(&state.store);
    if !setup.admits(&email) {
        return refuse(StatusCode::UNPROCESSABLE_ENTITY, "not_admitted", "not an address of a domain this installation serves");
    }
    match state.store.find_user_by_login(&email) {
        Ok(Some(user)) if !user.mailbox => {
            return refuse(StatusCode::CONFLICT, "local_login", "this address is the login of one of the host's own staff");
        }
        Ok(_) => {}
        Err(e) => return failed(e),
    }

    let existed = matches!(state.store.hosted_by_address(&email), Ok(Some(_)));
    if let Some(password) = change.password.as_deref().filter(|p| !p.is_empty()) {
        // With a password the mailbox is connected now: the mail server checks it.
        match crate::hosting::sign_in(&state.store, &state.key, &email, password, None).await {
            Ok(SignIn::Admitted { account_id, renewed, .. }) => {
                if renewed {
                    state.imap.forget(account_id).await;
                }
            }
            Ok(SignIn::Refused) => return refuse(StatusCode::UNPROCESSABLE_ENTITY, "password_rejected", "the mail server did not accept this address and password"),
            Ok(SignIn::Unreachable) => return refuse(StatusCode::BAD_GATEWAY, "mail_server", "the mail server did not answer: try again later"),
            Err(e) => return failed(e),
        }
    } else if !existed {
        if let Err(e) = state.store.create_mailbox_user(&email, change.business.unwrap_or(setup.business_default)) {
            return failed(e);
        }
        crate::audit::note(&state.store, None, "hosting_mailbox_added", &email, "api");
    }
    if let Some(on) = change.business
        && let Err(response) = set_business(&state, &email, on)
    {
        return response;
    }
    let status = if existed { StatusCode::OK } else { StatusCode::CREATED };
    match state.store.hosted_by_address(&email) {
        Ok(Some(mailbox)) => reply(status, json!({ "ok": true, "mailbox": shown(&mailbox) })),
        Ok(None) => refuse(StatusCode::INTERNAL_SERVER_ERROR, "internal", "the mailbox was not saved"),
        Err(e) => failed(e),
    }
}

/// Turns Business on or off for a mailbox. Off stops what it had running.
fn set_business(state: &AppState, email: &str, on: bool) -> Result<(), Response> {
    let Some(mailbox) = state.store.hosted_by_address(email).map_err(failed)? else {
        return Err(refuse(StatusCode::NOT_FOUND, "not_found", "no such mailbox in mailrust"));
    };
    if mailbox.business == on {
        return Ok(());
    }
    state.store.set_user_business(mailbox.user_id, on).map_err(failed)?;
    if !on {
        let stopped = state.store.pause_work_of(mailbox.user_id, "business").map_err(failed)?;
        if stopped > 0 {
            tracing::info!("hosting: Business off for {email}, stopped: {stopped}");
        }
    }
    crate::audit::note(&state.store, None, "hosting_mailbox_changed", email, if on { "business on" } else { "business off" });
    Ok(())
}

pub async fn change(State(state): State<AppState>, headers: HeaderMap, Path(email): Path<String>, raw: axum::body::Bytes) -> Response {
    if let Err(refused) = admitted(&state, &headers) {
        return refused;
    }
    let change = match body(&raw) {
        Ok(change) => change,
        Err(refused) => return refused,
    };
    let email = email.trim().to_lowercase();
    let mailbox = match state.store.hosted_by_address(&email) {
        Ok(Some(mailbox)) => mailbox,
        Ok(None) => return refuse(StatusCode::NOT_FOUND, "not_found", "no such mailbox in mailrust"),
        Err(e) => return failed(e),
    };

    // The password changed in the host's panel: the connected mailbox takes the new one,
    // checked first, so mail does not stop until the person signs in again.
    if let Some(password) = change.password.as_deref().filter(|p| !p.is_empty()) {
        if !mailbox.connected {
            return refuse(StatusCode::CONFLICT, "not_connected", "the mailbox is not connected yet: it takes the password at the first sign-in");
        }
        match crate::hosting::sign_in(&state.store, &state.key, &email, password, None).await {
            Ok(SignIn::Admitted { account_id, renewed, .. }) => {
                if renewed {
                    state.imap.forget(account_id).await;
                }
            }
            Ok(SignIn::Refused) => return refuse(StatusCode::UNPROCESSABLE_ENTITY, "password_rejected", "the mail server did not accept this password"),
            Ok(SignIn::Unreachable) => return refuse(StatusCode::BAD_GATEWAY, "mail_server", "the mail server did not answer: try again later"),
            Err(e) => return failed(e),
        }
        crate::audit::note(&state.store, None, "hosting_mailbox_changed", &email, "password");
    }
    if let Some(on) = change.business
        && let Err(response) = set_business(&state, &email, on)
    {
        return response;
    }
    if let Some(limit) = change.send_limit {
        if limit.is_some_and(|n| n < 0) {
            return refuse(StatusCode::BAD_REQUEST, "bad_limit", "send_limit is a number of emails a day, 0 or more, or null");
        }
        if let Err(e) = state.store.set_send_limit(mailbox.user_id, limit) {
            return failed(e);
        }
        let said = limit.map_or("send limit default".to_string(), |n| format!("send limit {n}"));
        crate::audit::note(&state.store, None, "hosting_mailbox_changed", &email, &said);
    }
    if let Some(active) = change.active
        && active != mailbox.active
    {
        // Off: the person cannot sign in, open windows close at once.
        if let Err(e) = state.store.set_user_active(mailbox.user_id, active) {
            return failed(e);
        }
        crate::audit::note(&state.store, None, "hosting_mailbox_changed", &email, if active { "enabled" } else { "disabled" });
    }
    one(&state, &email)
}

/// Removes a person and their connected mailboxes from mailrust, with what mailrust
/// downloaded. The letters on the mail server stay.
async fn remove_one(state: &AppState, mailbox: &Hosted) -> anyhow::Result<()> {
    for account_id in state.store.owned_accounts(mailbox.user_id)? {
        super::settings::disconnect(state, mailbox.user_id, account_id).await?;
    }
    state.store.delete_user(mailbox.user_id)?;
    crate::audit::note(&state.store, None, "hosting_mailbox_removed", &mailbox.email, "api");
    Ok(())
}

pub async fn remove(State(state): State<AppState>, headers: HeaderMap, Path(email): Path<String>) -> Response {
    if let Err(refused) = admitted(&state, &headers) {
        return refused;
    }
    match state.store.hosted_by_address(&email) {
        Ok(Some(mailbox)) => match remove_one(&state, &mailbox).await {
            Ok(()) => reply(StatusCode::OK, json!({ "ok": true, "removed": mailbox.email })),
            Err(e) => failed(e),
        },
        Ok(None) => refuse(StatusCode::NOT_FOUND, "not_found", "no such mailbox in mailrust"),
        Err(e) => failed(e),
    }
}

pub async fn domains(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(refused) = admitted(&state, &headers) {
        return refused;
    }
    let setup = crate::hosting::setup(&state.store);
    match state.store.spaces() {
        Ok(spaces) => reply(
            StatusCode::OK,
            json!({
                "ok": true,
                "domains": spaces.iter().map(|s| json!({
                    "domain": s.domain,
                    "mailboxes": s.mailboxes,
                    "business": s.business,
                    "active_30d": s.active,
                    // Only a domain with a server of its own: the rest use the default one.
                    "server": setup.servers.iter().find(|x| x.domain == s.domain).map(shown_server),
                })).collect::<Vec<_>>(),
                "servers": setup.servers.iter().map(|x| json!({ "domain": x.domain, "server": shown_server(x) })).collect::<Vec<_>>(),
            }),
        ),
        Err(e) => failed(e),
    }
}

/// Puts a domain on a mail server of its own: the host keeps mail on many servers and
/// runs one mailrust for all of them. The server must answer before it is saved; the
/// domain's connected mailboxes move to it at once.
pub async fn put_server(State(state): State<AppState>, headers: HeaderMap, Path(domain): Path<String>, raw: axum::body::Bytes) -> Response {
    if let Err(refused) = admitted(&state, &headers) {
        return refused;
    }
    let mut server: crate::hosting::Server = match serde_json::from_slice(&raw) {
        Ok(server) => server,
        Err(e) => return refuse(StatusCode::BAD_REQUEST, "bad_json", &format!("the body is not the expected JSON: {e}")),
    };
    server.domain = domain.trim().to_lowercase();
    let server = match server.tidy() {
        Ok(server) if !server.domain.is_empty() && !server.imap_host.is_empty() && !server.smtp_host.is_empty() => server,
        Ok(_) => return refuse(StatusCode::UNPROCESSABLE_ENTITY, "bad_server", "name the domain, imap_host and smtp_host"),
        Err(e) => return refuse(StatusCode::UNPROCESSABLE_ENTITY, "bad_server", &e.to_string()),
    };
    if crate::hosting::reach(&server).await.is_err() {
        return refuse(StatusCode::BAD_GATEWAY, "mail_server", "the IMAP server did not answer at this address and port: nothing was saved");
    }
    let mut setup = crate::hosting::setup(&state.store);
    setup.put_server(&server.domain, Some(server.clone()));
    save_servers(&state, &setup, &server.domain).await
}

pub async fn drop_server(State(state): State<AppState>, headers: HeaderMap, Path(domain): Path<String>) -> Response {
    if let Err(refused) = admitted(&state, &headers) {
        return refused;
    }
    let domain = domain.trim().to_lowercase();
    let mut setup = crate::hosting::setup(&state.store);
    setup.put_server(&domain, None);
    save_servers(&state, &setup, &domain).await
}

async fn save_servers(state: &AppState, setup: &crate::hosting::Setup, domain: &str) -> Response {
    match crate::hosting::save(&state.store, setup) {
        Ok(moved) => {
            for account_id in &moved {
                state.imap.forget(*account_id).await;
            }
            crate::audit::note(&state.store, None, "hosting_set", domain, "server");
            reply(
                StatusCode::OK,
                json!({ "ok": true, "domain": domain, "server": shown_server(&setup.server_for(domain)), "moved": moved.len() }),
            )
        }
        Err(e) => failed(e),
    }
}

pub async fn remove_domain(State(state): State<AppState>, headers: HeaderMap, Path(domain): Path<String>) -> Response {
    if let Err(refused) = admitted(&state, &headers) {
        return refused;
    }
    let domain = domain.trim().to_lowercase();
    if domain.is_empty() {
        return refuse(StatusCode::BAD_REQUEST, "bad_domain", "name a domain");
    }
    let all = match state.store.hosted(Some(&domain)) {
        Ok(all) => all,
        Err(e) => return failed(e),
    };
    let mut removed = Vec::new();
    for mailbox in &all {
        if let Err(e) = remove_one(&state, mailbox).await {
            return failed(e);
        }
        removed.push(mailbox.email.clone());
    }
    reply(StatusCode::OK, json!({ "ok": true, "domain": domain, "removed": removed }))
}

/// What to bill: how many mailboxes have Business, in all and by customer. The host is
/// billed for Business mailboxes; the rest is free mail.
pub async fn usage(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(refused) = admitted(&state, &headers) {
        return refused;
    }
    match state.store.spaces() {
        Ok(spaces) => {
            let sum = |f: fn(&crate::store::hosting::Space) -> i64| spaces.iter().map(f).sum::<i64>();
            reply(
                StatusCode::OK,
                json!({
                    "ok": true,
                    "at": chrono::Utc::now().timestamp(),
                    "domains": spaces.len(),
                    "mailboxes": sum(|s| s.mailboxes),
                    "business": sum(|s| s.business),
                    "active_30d": sum(|s| s.active),
                    // The bill: the highest day of the month, not today.
                    "month": crate::hosting::month(),
                    "business_month_peak": state.store.usage_peak(&crate::hosting::month()).unwrap_or(0).max(sum(|s| s.business)),
                }),
            )
        }
        Err(e) => failed(e),
    }
}
