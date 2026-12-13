// SPDX-License-Identifier: LicenseRef-mailrust-EE
//! Agent sign-in over OAuth 2.1, the way claude.ai, ChatGPT,
//! Claude Code, Cursor and the official MCP clients expect it (the MCP standard, section
//! Authorization).
//!
//! mailrust here is both the protected resource (`/mcp`) and the sign-in service:
//! - `/.well-known/oauth-protected-resource[/mcp]` (RFC 9728): whom to
//!   sign in with;
//! - `/.well-known/oauth-authorization-server` (RFC 8414): how to sign in;
//! - `/mcp/register` (RFC 7591): a program registers itself. Or it
//!   names itself by the address of its metadata document (CIMD, the way claude.ai signs in):
//!   then there is no need to register, we download the document ourselves, and the person
//!   sees where it comes from;
//! - `/mcp/authorize`: the consent screen (`api::consent`): the person signs in,
//!   sees who asks for access and where it will return, chooses the rights;
//! - `/mcp/token`: a code for tokens (only with a PKCE S256 secret) and
//!   a refresh token for a new pair;
//! - `/mcp/revoke` (RFC 7009): a program revokes its own token.
//!
//! Tokens are not JWTs but random strings (`store::grants`): only this same server
//! checks them, and a revoked agent stops working at once.

use std::time::Duration;

use anyhow::{Context, ensure};
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use reqwest::Url;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::api::AppState;
use crate::store::grants::{self, Client, Renewed, Taken};

/// The only scope. What the agent may do is decided not by it but by
/// the rights the person chose on the consent screen.
pub const SCOPE: &str = "mcp";

/// The sign-in service is the installation itself.
pub fn issuer() -> String {
    crate::site::base()
}

/// The resource is this installation's MCP address.
pub fn resource() -> String {
    format!("{}/mcp", crate::site::base())
}

/// Whether the right resource is asked for: this installation's MCP address (with or without a trailing
/// slash), while some clients name just the installation address.
pub fn resource_ok(asked: &str) -> bool {
    let asked = asked.trim().trim_end_matches('/');
    asked == resource() || asked == issuer()
}

/// A JSON answer: not to be stored, and it may be read from any page: it holds
/// nothing a cookie would give: everything is decided by the keys in the request itself.
fn reply(status: StatusCode, body: Value) -> Response {
    let mut response = (status, axum::Json(body)).into_response();
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
    response
}

/// An OAuth-style refusal: `error` and an explanation for the person reading the program's log.
fn refuse(status: StatusCode, error: &str, description: &str) -> Response {
    reply(status, json!({ "error": error, "error_description": description }))
}

/// The browser's preflight request (CORS) to the metadata, the exchange and `/mcp`.
pub async fn preflight() -> Response {
    let mut response = StatusCode::NO_CONTENT.into_response();
    let headers = response.headers_mut();
    headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
    headers.insert(header::ACCESS_CONTROL_ALLOW_METHODS, HeaderValue::from_static("GET, POST, OPTIONS"));
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("Authorization, Content-Type, Accept, MCP-Protocol-Version, Mcp-Method, Mcp-Name"),
    );
    headers.insert(header::ACCESS_CONTROL_MAX_AGE, HeaderValue::from_static("86400"));
    response
}

/// RFC 9728: where to sign in to get to `/mcp`.
pub async fn resource_metadata() -> Response {
    reply(
        StatusCode::OK,
        json!({
            "resource": resource(),
            "authorization_servers": [issuer()],
            "scopes_supported": [SCOPE],
            "bearer_methods_supported": ["header"],
            "resource_name": "mailrust",
        }),
    )
}

/// RFC 8414: how to sign in.
pub async fn server_metadata() -> Response {
    let base = issuer();
    reply(
        StatusCode::OK,
        json!({
            "issuer": base,
            "authorization_endpoint": format!("{base}/mcp/authorize"),
            "token_endpoint": format!("{base}/mcp/token"),
            "registration_endpoint": format!("{base}/mcp/register"),
            "revocation_endpoint": format!("{base}/mcp/revoke"),
            "response_types_supported": ["code"],
            "response_modes_supported": ["query"],
            "grant_types_supported": ["authorization_code", "refresh_token"],
            "code_challenge_methods_supported": ["S256"],
            "token_endpoint_auth_methods_supported": ["none", "client_secret_post", "client_secret_basic"],
            "revocation_endpoint_auth_methods_supported": ["none", "client_secret_post", "client_secret_basic"],
            "scopes_supported": [SCOPE],
            "client_id_metadata_document_supported": true,
            "authorization_response_iss_parameter_supported": true,
        }),
    )
}

// ── redirect addresses ──────────────────────────────────────────────────

fn loopback(url: &Url) -> bool {
    url.host_str().is_some_and(|host| {
        let host = host.trim_start_matches('[').trim_end_matches(']');
        host.eq_ignore_ascii_case("localhost") || host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
    })
}

/// Whether a redirect address is acceptable. `https` yes; `http` only on this same
/// machine (a program on the person's computer: Claude Code, Cursor); the program's own
/// scheme (`cursor://…`) yes, except schemes that themselves execute or
/// show something.
pub fn redirect_ok(raw: &str) -> bool {
    let Ok(url) = Url::parse(raw) else {
        return false;
    };
    if raw.len() > 512 || url.fragment().is_some() || !url.username().is_empty() || url.password().is_some() {
        return false;
    }
    match url.scheme() {
        "https" => url.host_str().is_some_and(|host| !host.is_empty()),
        "http" => loopback(&url),
        scheme => !matches!(
            scheme,
            "javascript" | "data" | "file" | "vbscript" | "about" | "blob" | "filesystem" | "ftp" | "ws" | "wss" | "mailto" | "tel" | "sms" | "intent" | "chrome" | "view-source"
        ),
    }
}

/// Whether the redirect address from the request matches the registered one. Exactly, except
/// for the port on this same machine: a program on the person's computer listens on whatever
/// port is free (RFC 8252, 7.3).
pub fn redirect_matches(registered: &str, given: &str) -> bool {
    if registered == given {
        return true;
    }
    let (Ok(a), Ok(b)) = (Url::parse(registered), Url::parse(given)) else {
        return false;
    };
    a.scheme() == "http" && b.scheme() == "http" && loopback(&a) && a.host_str() == b.host_str() && a.path() == b.path() && a.query() == b.query()
}

/// The redirect address with the answer: a code or a refusal, the program's `state`, and who
/// answers (`iss`, RFC 9207, so that the program is not tricked with a fake sign-in service).
pub fn back_to(uri: &str, pairs: &[(&str, Option<&str>)]) -> String {
    let Ok(mut url) = Url::parse(uri) else {
        return uri.to_string();
    };
    {
        let mut query = url.query_pairs_mut();
        for (name, value) in pairs {
            if let Some(value) = value {
                query.append_pair(name, value);
            }
        }
        query.append_pair("iss", &issuer());
    }
    url.to_string()
}

/// The source for the consent screen's `form-action`: the browser goes there after
/// "Allow". Without it the browser will not let the form answer to a foreign address.
pub fn form_target(redirect_uri: &str) -> Option<String> {
    let url = Url::parse(redirect_uri).ok()?;
    let source = match url.scheme() {
        "http" | "https" => url.origin().ascii_serialization(),
        scheme => format!("{scheme}:"),
    };
    source
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, ':' | '/' | '.' | '-' | '+' | '[' | ']'))
        .then_some(source)
}

/// The server name from the address, to show the person; for a custom scheme, the scheme itself.
pub fn host_of(raw: &str) -> String {
    match Url::parse(raw) {
        Ok(url) if matches!(url.scheme(), "http" | "https") => url.host_str().unwrap_or_default().to_string(),
        Ok(url) => format!("{}://", url.scheme()),
        Err(_) => String::new(),
    }
}

/// Where the program is from, for the person. A metadata document by address (CIMD) we downloaded
/// ourselves: its server is the program; a self-registered one, where it will return.
pub fn client_host(client: &Client) -> String {
    if client.kind == "cimd" {
        host_of(&client.client_id)
    } else {
        client.redirect_uris.first().map(|uri| host_of(uri)).unwrap_or_default()
    }
}

/// The program's name as it called itself: one line, without control characters.
fn clean_name(raw: &str) -> String {
    let name: String = raw.chars().filter(|ch| !ch.is_control()).collect::<String>().split_whitespace().collect::<Vec<_>>().join(" ");
    name.chars().take(80).collect()
}

// ── programs ───────────────────────────────────────────────────────────

/// The stand fetches program metadata on this same machine (like `MAILRUST_SSO_INTERNAL`).
fn internal_allowed() -> bool {
    std::env::var("MAILRUST_CIMD_INTERNAL").is_ok_and(|value| !matches!(value.trim(), "" | "0"))
}

/// Is the program id the address of its metadata document (CIMD)?
pub fn is_document(client_id: &str) -> bool {
    client_id.starts_with("https://") || (internal_allowed() && client_id.starts_with("http://"))
}

/// A program by id. A self-registered one comes from the database; a metadata document by address
/// from memory if fresh, otherwise we download it. A refusal is a word for the person.
pub async fn client_of(state: &AppState, client_id: &str) -> Result<Client, &'static str> {
    let known = state.store.agent_client(client_id).ok().flatten();
    if !is_document(client_id) {
        return known.filter(|client| client.kind == "dcr").ok_or("told_consent_unknown");
    }
    let now = chrono::Utc::now().timestamp();
    if let Some(client) = &known
        && client.fetched_at.is_some_and(|at| now - at < grants::CIMD_FRESH)
    {
        return Ok(client.clone());
    }
    match fetch_document(client_id).await {
        Ok(client) => {
            if let Err(e) = state.store.remember_agent_client(&client) {
                tracing::warn!("client metadata {client_id} not saved: {e:#}");
            }
            Ok(client)
        }
        Err(e) => {
            tracing::warn!("client metadata {client_id} not fetched: {e:#}");
            known.filter(|client| client.fetched_at.is_some_and(|at| now - at < grants::CIMD_STALE)).ok_or("told_consent_document")
        }
    }
}

/// Downloads and checks a program's metadata document (CIMD). The id inside
/// must match the address, there can be no secrets in a public document,
/// redirect addresses follow the same rules as for self-registered ones.
async fn fetch_document(client_id: &str) -> anyhow::Result<Client> {
    const MAX_BYTES: usize = 64 * 1024;
    let url = Url::parse(client_id).context("the metadata address was not parsed")?;
    ensure!(url.fragment().is_none() && url.username().is_empty() && url.password().is_none(), "the metadata address has extra parts");
    ensure!(!matches!(url.path(), "" | "/"), "the metadata address has no path");
    // For the stand, documents from this same machine; everything external goes the production way.
    let local = internal_allowed() && (url.scheme() == "http" || crate::outbound::check_url(client_id).is_err());
    let http = if local {
        reqwest::Client::builder().timeout(Duration::from_secs(5)).redirect(reqwest::redirect::Policy::none()).build()?
    } else {
        ensure!(url.scheme() == "https", "metadata only over https");
        crate::outbound::check_url(client_id)?;
        crate::outbound::direct(Duration::from_secs(5), "mailrust (client metadata)")?
    };
    let mut response = http.get(url).header(header::ACCEPT, "application/json").send().await?;
    ensure!(response.status().is_success(), "answer {}", response.status());
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        body.extend_from_slice(&chunk);
        ensure!(body.len() <= MAX_BYTES, "the metadata is longer than {MAX_BYTES} bytes");
    }
    let doc: Value = serde_json::from_slice(&body).context("the metadata is not JSON")?;
    ensure!(doc["client_id"].as_str() == Some(client_id), "the id inside the metadata does not match the address");
    ensure!(doc.get("client_secret").is_none() && doc.get("client_secret_expires_at").is_none(), "a secret in a public document");
    let method = doc["token_endpoint_auth_method"].as_str().unwrap_or("none");
    ensure!(method == "none", "client authentication method {method} is not supported");
    let uris: Vec<String> = doc["redirect_uris"].as_array().map(|all| all.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()).unwrap_or_default();
    ensure!(!uris.is_empty() && uris.len() <= 20 && uris.iter().all(|uri| redirect_ok(uri)), "the redirect addresses are not acceptable");
    Ok(Client {
        client_id: client_id.to_string(),
        kind: "cimd".into(),
        name: clean_name(doc["client_name"].as_str().unwrap_or_default()),
        redirect_uris: uris,
        auth_method: "none".into(),
        secret_hash: None,
        client_uri: doc["client_uri"].as_str().filter(|uri| uri.starts_with("https://") && uri.len() <= 200).unwrap_or_default().to_string(),
        fetched_at: Some(chrono::Utc::now().timestamp()),
    })
}

#[derive(Debug, Default, Deserialize)]
pub struct Registration {
    #[serde(default)]
    redirect_uris: Vec<String>,
    #[serde(default)]
    client_name: Option<String>,
    #[serde(default)]
    client_uri: Option<String>,
    #[serde(default)]
    token_endpoint_auth_method: Option<String>,
    #[serde(default)]
    grant_types: Option<Vec<String>>,
    #[serde(default)]
    response_types: Option<Vec<String>>,
}

/// RFC 7591: a program registers itself.
pub async fn register(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    let Ok(asked) = serde_json::from_slice::<Registration>(&body) else {
        return refuse(StatusCode::BAD_REQUEST, "invalid_client_metadata", "send a JSON object with redirect_uris");
    };
    if asked.redirect_uris.is_empty() || asked.redirect_uris.len() > 10 {
        return refuse(StatusCode::BAD_REQUEST, "invalid_redirect_uri", "name 1 to 10 redirect_uris");
    }
    if let Some(bad) = asked.redirect_uris.iter().find(|uri| !redirect_ok(uri)) {
        return refuse(
            StatusCode::BAD_REQUEST,
            "invalid_redirect_uri",
            &format!("not allowed: {bad} (https, http on localhost, or the app's own scheme)"),
        );
    }
    // RFC 7591: if it did not say how it authenticates, it is a secret in the header.
    let method = asked.token_endpoint_auth_method.as_deref().unwrap_or("client_secret_basic");
    if !matches!(method, "none" | "client_secret_post" | "client_secret_basic") {
        return refuse(StatusCode::BAD_REQUEST, "invalid_client_metadata", "token_endpoint_auth_method: none, client_secret_post or client_secret_basic");
    }
    if asked.grant_types.as_ref().is_some_and(|kinds| {
        !kinds.iter().any(|kind| kind == "authorization_code") || kinds.iter().any(|kind| !matches!(kind.as_str(), "authorization_code" | "refresh_token"))
    }) {
        return refuse(StatusCode::BAD_REQUEST, "invalid_client_metadata", "grant_types: authorization_code and refresh_token");
    }
    if asked.response_types.as_ref().is_some_and(|kinds| kinds.iter().any(|kind| kind != "code")) {
        return refuse(StatusCode::BAD_REQUEST, "invalid_client_metadata", "response_types: code");
    }
    let mut name = clean_name(asked.client_name.as_deref().unwrap_or_default());
    if name.is_empty() {
        name = host_of(&asked.redirect_uris[0]);
    }
    let client_uri = asked.client_uri.filter(|uri| uri.starts_with("https://") && uri.len() <= 200).unwrap_or_default();
    let ip = crate::api::client_ip(&headers);
    match state.store.register_agent_client(&name, &asked.redirect_uris, method, &client_uri, &ip) {
        Ok(Some((client, secret))) => {
            let mut out = json!({
                "client_id": client.client_id,
                "client_id_issued_at": chrono::Utc::now().timestamp(),
                "client_name": client.name,
                "redirect_uris": client.redirect_uris,
                "token_endpoint_auth_method": client.auth_method,
                "grant_types": ["authorization_code", "refresh_token"],
                "response_types": ["code"],
                "scope": SCOPE,
            });
            if let Some(secret) = secret {
                out["client_secret"] = json!(secret);
                out["client_secret_expires_at"] = json!(0);
            }
            if !client.client_uri.is_empty() {
                out["client_uri"] = json!(client.client_uri);
            }
            reply(StatusCode::CREATED, out)
        }
        Ok(None) => refuse(StatusCode::TOO_MANY_REQUESTS, "temporarily_unavailable", "too many registrations from this address; try again in an hour"),
        Err(e) => {
            tracing::error!("client not registered: {e:#}");
            refuse(StatusCode::INTERNAL_SERVER_ERROR, "server_error", "try again later")
        }
    }
}

// ── the sign-in request ────────────────────────────────────────────────

/// What the program sent to `/mcp/authorize`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct AuthorizeQuery {
    #[serde(default)]
    pub response_type: String,
    #[serde(default)]
    pub client_id: String,
    #[serde(default)]
    pub redirect_uri: String,
    #[serde(default)]
    pub code_challenge: String,
    #[serde(default)]
    pub code_challenge_method: String,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub scope: String,
    #[serde(default)]
    pub resource: String,
}

/// A checked sign-in request.
#[derive(Debug, Clone)]
pub struct Asked {
    pub client: Client,
    pub redirect_uri: String,
    pub challenge: String,
    pub state: Option<String>,
    pub scope: String,
    pub resource: String,
}

/// Why not further: show the person (there is nowhere to answer the program: its
/// redirect address is not confirmed) or return a refusal to the program.
#[derive(Debug)]
pub enum Refused {
    Page(&'static str),
    Back(String),
}

/// Checks a sign-in request. Until the program and its redirect address are
/// confirmed, errors go only to the person: leading them to an unchecked
/// address is exactly what a forgery is after.
pub async fn check(state: &AppState, asked: &AuthorizeQuery) -> Result<Asked, Refused> {
    if state.store.global_setting(super::ON_KEY).ok().flatten().as_deref() == Some("0") {
        return Err(Refused::Page("told_consent_off"));
    }
    let client_id = asked.client_id.trim();
    if client_id.is_empty() {
        return Err(Refused::Page("told_consent_client"));
    }
    let client = client_of(state, client_id).await.map_err(Refused::Page)?;
    let redirect_uri = if asked.redirect_uri.is_empty() {
        match client.redirect_uris.as_slice() {
            [only] => only.clone(),
            _ => return Err(Refused::Page("told_consent_redirect")),
        }
    } else if redirect_ok(&asked.redirect_uri) && client.redirect_uris.iter().any(|known| redirect_matches(known, &asked.redirect_uri)) {
        asked.redirect_uri.clone()
    } else {
        return Err(Refused::Page("told_consent_redirect"));
    };
    if asked.state.as_ref().is_some_and(|state| state.len() > 2048) {
        return Err(Refused::Page("told_consent_client"));
    }
    let back = |error: &str, description: &str| {
        Refused::Back(back_to(&redirect_uri, &[("error", Some(error)), ("error_description", Some(description)), ("state", asked.state.as_deref())]))
    };
    if asked.response_type != "code" {
        return Err(back("unsupported_response_type", "only response_type=code"));
    }
    let challenge = asked.code_challenge.trim();
    if asked.code_challenge_method != "S256" {
        return Err(back("invalid_request", "PKCE is required: code_challenge with code_challenge_method=S256"));
    }
    if challenge.len() != 43 || !challenge.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
        return Err(back("invalid_request", "code_challenge must be base64url of SHA-256 (43 characters)"));
    }
    if !asked.resource.is_empty() && !resource_ok(&asked.resource) {
        return Err(back("invalid_target", &format!("this server protects {}", resource())));
    }
    Ok(Asked {
        client,
        redirect_uri,
        challenge: challenge.to_string(),
        state: asked.state.clone(),
        scope: asked.scope.chars().take(200).collect(),
        resource: asked.resource.trim().to_string(),
    })
}

// ── exchange ───────────────────────────────────────────────────────────

#[derive(Debug, Default, Deserialize)]
pub struct TokenForm {
    #[serde(default)]
    grant_type: String,
    #[serde(default)]
    code: String,
    #[serde(default)]
    redirect_uri: Option<String>,
    #[serde(default)]
    code_verifier: String,
    #[serde(default)]
    client_id: String,
    #[serde(default)]
    client_secret: Option<String>,
    #[serde(default)]
    refresh_token: String,
    #[serde(default)]
    resource: Option<String>,
}

/// Who is exchanging: the id and secret, from `Authorization: Basic` or from the form.
fn credentials(headers: &HeaderMap, client_id: &str, secret: Option<&str>) -> (String, Option<String>) {
    use base64::Engine;
    let basic = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split_once(' ').filter(|(scheme, _)| scheme.eq_ignore_ascii_case("basic")).map(|(_, rest)| rest.trim().to_string()))
        .and_then(|raw| base64::engine::general_purpose::STANDARD.decode(raw).ok())
        .and_then(|raw| String::from_utf8(raw).ok());
    if let Some(text) = basic
        && let Some((id, secret)) = text.split_once(':')
    {
        return (crate::api::percent_decode(id), Some(crate::api::percent_decode(secret)));
    }
    (client_id.trim().to_string(), secret.map(str::to_string))
}

/// The program that exchanges: registered and with the right secret.
fn authenticate(state: &AppState, client_id: &str, secret: Option<&str>) -> Result<Client, Response> {
    let client = state.store.agent_client(client_id).ok().flatten().filter(|client| client.kind == "dcr" || is_document(&client.client_id));
    match client {
        Some(client) if client.secret_ok(secret) => Ok(client),
        Some(_) => Err(refuse(StatusCode::UNAUTHORIZED, "invalid_client", "wrong client secret")),
        None => Err(refuse(StatusCode::UNAUTHORIZED, "invalid_client", "unknown client: register again")),
    }
}

/// A code or refresh token presented a second time goes to the log: the agent's
/// tokens are revoked, and the program will ask the person to allow again.
fn replayed(state: &AppState, agent_id: i64, client: &Client) {
    let name = state.store.agent_by_id(agent_id).ok().flatten().map(|agent| agent.name).unwrap_or_default();
    crate::audit::note_system(&state.store, "agent_replay", &name, &format!("{} · {}", client.name, client_host(client)));
}

fn tokens(issued: grants::Tokens) -> Response {
    reply(
        StatusCode::OK,
        json!({
            "access_token": issued.access,
            "token_type": "Bearer",
            "expires_in": grants::ACCESS_TTL,
            "refresh_token": issued.refresh,
            "scope": SCOPE,
        }),
    )
}

/// `/mcp/token`: a code for tokens, a refresh token for a new pair.
pub async fn token(State(state): State<AppState>, headers: HeaderMap, axum::Form(form): axum::Form<TokenForm>) -> Response {
    let (client_id, secret) = credentials(&headers, &form.client_id, form.client_secret.as_deref());
    let client = match authenticate(&state, &client_id, secret.as_deref()) {
        Ok(client) => client,
        Err(response) => return response,
    };
    if state.store.global_setting(super::ON_KEY).ok().flatten().as_deref() == Some("0") {
        return refuse(StatusCode::BAD_REQUEST, "invalid_grant", "agent access is turned off on this mailrust installation");
    }
    if form.resource.as_deref().is_some_and(|asked| !resource_ok(asked)) {
        return refuse(StatusCode::BAD_REQUEST, "invalid_target", &format!("this server protects {}", resource()));
    }
    let failed = |e: anyhow::Error| {
        tracing::error!("agent tokens not issued: {e:#}");
        refuse(StatusCode::INTERNAL_SERVER_ERROR, "server_error", "try again later")
    };
    match form.grant_type.as_str() {
        "authorization_code" => {
            if form.code.is_empty() || form.code_verifier.is_empty() {
                return refuse(StatusCode::BAD_REQUEST, "invalid_request", "code and code_verifier are required");
            }
            match state.store.take_agent_code(&form.code, &client.client_id, form.redirect_uri.as_deref(), &form.code_verifier) {
                Ok(Taken::Fresh { agent_id, chain, .. }) => match state.store.issue_agent_tokens(agent_id, &client.client_id, &chain) {
                    Ok(issued) => tokens(issued),
                    Err(e) => failed(e),
                },
                Ok(Taken::Again { agent_id }) => {
                    replayed(&state, agent_id, &client);
                    refuse(StatusCode::BAD_REQUEST, "invalid_grant", "this code was already used; the tokens issued for it are revoked")
                }
                Ok(Taken::Bad) => refuse(StatusCode::BAD_REQUEST, "invalid_grant", "the code is unknown, expired, or does not match the client, redirect_uri or code_verifier"),
                Err(e) => failed(e),
            }
        }
        "refresh_token" => match state.store.renew_agent_tokens(form.refresh_token.trim(), &client.client_id) {
            Ok(Renewed::Fresh(issued)) => tokens(issued),
            Ok(Renewed::Stolen { agent_id }) => {
                replayed(&state, agent_id, &client);
                refuse(StatusCode::BAD_REQUEST, "invalid_grant", "this refresh token was already exchanged; all tokens of this sign-in are revoked")
            }
            Ok(Renewed::Bad) => refuse(StatusCode::BAD_REQUEST, "invalid_grant", "the refresh token is unknown, expired or revoked"),
            Err(e) => failed(e),
        },
        _ => refuse(StatusCode::BAD_REQUEST, "unsupported_grant_type", "authorization_code or refresh_token"),
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct RevokeForm {
    #[serde(default)]
    token: String,
    #[serde(default)]
    client_id: String,
    #[serde(default)]
    client_secret: Option<String>,
}

/// RFC 7009: a program revokes its token. The answer is the same whether such a
/// token existed or not: other people's tokens must not be checkable through us.
pub async fn revoke(State(state): State<AppState>, headers: HeaderMap, axum::Form(form): axum::Form<RevokeForm>) -> Response {
    let (client_id, secret) = credentials(&headers, &form.client_id, form.client_secret.as_deref());
    let client = match authenticate(&state, &client_id, secret.as_deref()) {
        Ok(client) => client,
        Err(response) => return response,
    };
    if !form.token.trim().is_empty()
        && let Err(e) = state.store.revoke_agent_token(form.token.trim(), &client.client_id)
    {
        tracing::warn!("agent token not revoked: {e:#}");
    }
    reply(StatusCode::OK, json!({}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redirect_addresses() {
        assert!(redirect_ok("https://claude.ai/api/mcp/auth_callback"));
        assert!(redirect_ok("http://localhost:33418/callback") && redirect_ok("http://127.0.0.1:5173/cb") && redirect_ok("http://[::1]:8080/cb"));
        assert!(redirect_ok("cursor://anysphere.cursor-mcp/oauth/callback"));
        assert!(!redirect_ok("http://evil.test/cb"), "http only on this machine");
        assert!(!redirect_ok("javascript:alert(1)") && !redirect_ok("data:text/html,x") && !redirect_ok("file:///etc/passwd"));
        assert!(!redirect_ok("https://claude.ai/cb#frag") && !redirect_ok("https://user:pw@claude.ai/cb"));
        assert!(!redirect_ok("not an address"));
        // The match is exact; on this machine any port.
        assert!(redirect_matches("https://claude.ai/cb", "https://claude.ai/cb"));
        assert!(!redirect_matches("https://claude.ai/cb", "https://claude.ai/cb/"));
        assert!(!redirect_matches("https://claude.ai/cb", "https://claude.ai.evil.test/cb"));
        assert!(redirect_matches("http://127.0.0.1/callback", "http://127.0.0.1:51004/callback"));
        assert!(!redirect_matches("http://127.0.0.1/callback", "http://127.0.0.1:51004/other"));
        assert!(!redirect_matches("http://localhost/callback", "http://127.0.0.1:51004/callback"));
    }

    #[test]
    fn the_answer_to_the_program_and_the_form_source() {
        let to = back_to("https://claude.ai/cb?x=1", &[("code", Some("abc")), ("state", Some("s t")), ("error", None)]);
        assert!(to.starts_with("https://claude.ai/cb?x=1&code=abc&state=s+t&iss="), "{to}");
        assert_eq!(form_target("https://claude.ai/api/mcp/auth_callback").as_deref(), Some("https://claude.ai"));
        assert_eq!(form_target("http://localhost:33418/callback").as_deref(), Some("http://localhost:33418"));
        assert_eq!(form_target("cursor://anysphere.cursor-mcp/oauth/callback").as_deref(), Some("cursor:"));
        assert_eq!(host_of("cursor://anysphere.cursor-mcp/oauth/callback"), "cursor://");
        assert_eq!(clean_name("  Claude\u{0007}\n Code  "), "Claude Code");
    }
}
