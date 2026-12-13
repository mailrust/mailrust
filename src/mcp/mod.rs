// SPDX-License-Identifier: LicenseRef-mailrust-EE
//! Agent access over MCP: `POST /mcp`.
//!
//! MCP (Model Context Protocol) is how AI programs (Claude, ChatGPT,
//! Cursor, custom agents) use other systems: the server names its
//! tools, the agent calls them. Here the server is mailrust, the tools are
//! mail, contacts, calendar, tasks, outreach, newsletters, numbers.
//!
//! Two protocol eras on one address (the standard itself says so for
//! a "bilingual" server):
//! - the current one, 2026-07-28: stateless: every request carries in `_meta`
//!   the client's version and capabilities, there is no handshake, there is `server/discover`;
//!   the `MCP-Protocol-Version`, `Mcp-Method`, `Mcp-Name` headers must
//!   match the body;
//! - earlier ones (2025-03-26 … 2025-11-25): with the `initialize` handshake. We do not
//!   create sessions here either: the answer to a request does not depend on the past.
//!
//! Who is asking is decided by the agent key or a token issued over OAuth
//! (`auth`), in `Authorization: Bearer`. The sign-in cookie does not work here:
//! the browser would add it by itself, and someone else's site would control the mail
//! of an open tab.
//!
//! An agent sees and calls only what it is allowed to (`store::agents`).

pub mod auth;
mod campaigns;
mod insight;
mod mail;
mod newsletters;
mod organizer;
mod tools;

pub use mail::Outgoing;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use crate::api::AppState;
use crate::store::agents::Agent;
use crate::store::users::User;

/// The current protocol version.
pub const MODERN: &str = "2026-07-28";
/// Earlier versions we understand through `initialize`.
pub const LEGACY: [&str; 3] = ["2025-11-25", "2025-06-18", "2025-03-26"];

/// Whether agent access is on for the installation (administrator console).
pub const ON_KEY: &str = "agents_on";
/// Whether the installation lets agents send without a person's approval.
/// No by default: even for an agent with the "no approval" right the email waits.
pub const DIRECT_KEY: &str = "agents_direct_send";

const META_VERSION: &str = "io.modelcontextprotocol/protocolVersion";

/// A hint for the model: how to use this server.
const INSTRUCTIONS: &str = "mailrust is the user's email, outreach and newsletter workspace. \
Find messages with mail_search (Gmail-like operators work: from:, to:, subject:, has:attachment, is:unread, newer_than:7d, in:sent) \
and open one with mail_read using the numeric id from the results; mail_thread shows the whole conversation. \
Only the tools you can see are allowed for this agent; the user can grant more in mailrust under Agents. \
When a send tool says the email waits for approval, tell the user it is queued and they will send it from mailrust.";

fn server_info() -> Value {
    json!({ "name": "mailrust", "title": "mailrust", "version": env!("CARGO_PKG_VERSION") })
}

/// Who is asking: the agent and the person on whose behalf it acts.
pub struct Caller {
    pub agent: Agent,
    pub user: User,
}

/// A JSON-RPC answer with an HTTP code.
fn reply(status: StatusCode, body: Value) -> Response {
    let mut response = (status, axum::Json(body)).into_response();
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    // An agent in a browser (MCP Inspector) is allowed: the cookie does not work here,
    // the key in the request itself decides everything.
    headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
    headers.insert(header::ACCESS_CONTROL_EXPOSE_HEADERS, HeaderValue::from_static("WWW-Authenticate, MCP-Protocol-Version"));
    response
}

fn error(status: StatusCode, id: Option<Value>, code: i64, message: &str, data: Option<Value>) -> Response {
    let mut error = json!({ "code": code, "message": message });
    if let Some(data) = data {
        error["data"] = data;
    }
    let mut body = json!({ "jsonrpc": "2.0", "error": error });
    if let Some(id) = id {
        body["id"] = id;
    }
    reply(status, body)
}

/// A refusal without a key: where to find sign-in, for those who sign in by themselves (OAuth).
/// There was a token but it does not fit (`invalid`): the program will understand it is time
/// to exchange the long token for a new pair.
fn unauthorized(message: &str, invalid: bool) -> Response {
    let base = crate::site::base();
    let mut response = error(StatusCode::UNAUTHORIZED, None, -32001, message, None);
    let error = if invalid { "error=\"invalid_token\", " } else { "" };
    let challenge = format!("Bearer {error}resource_metadata=\"{base}/.well-known/oauth-protected-resource/mcp\", scope=\"{}\"", auth::SCOPE);
    if let Ok(value) = HeaderValue::from_str(&challenge) {
        response.headers_mut().insert(header::WWW_AUTHENTICATE, value);
    }
    response
}

/// `GET` and `DELETE` on the MCP address: we have no server stream and no sessions.
pub async fn other() -> Response {
    let mut response = StatusCode::METHOD_NOT_ALLOWED.into_response();
    response.headers_mut().insert(header::ALLOW, HeaderValue::from_static("POST"));
    response
}

/// A header value; an encoded one (`=?base64?…?=`) decoded.
fn header_value(headers: &HeaderMap, name: &str) -> Option<String> {
    let raw = headers.get(name)?.to_str().ok()?.trim().to_string();
    if let Some(inner) = raw.strip_prefix("=?base64?").and_then(|rest| rest.strip_suffix("?=")) {
        use base64::Engine;
        let bytes = base64::engine::general_purpose::STANDARD.decode(inner).ok()?;
        return String::from_utf8(bytes).ok();
    }
    Some(raw)
}

/// `Origin` from a browser: our own address and any https will do: a key is needed
/// anyway, and without it the browser gets nowhere. Clearly foreign (http not from
/// this machine, garbage) gets 403, as the standard says.
fn origin_ok(origin: &str) -> bool {
    let origin = origin.trim();
    origin == "null"
        || origin.starts_with("https://")
        || origin.starts_with("http://localhost")
        || origin.starts_with("http://127.0.0.1")
        || origin.trim_end_matches('/') == crate::site::base()
}

/// The agent key from `Authorization: Bearer`.
fn bearer(headers: &HeaderMap) -> Option<String> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?.trim();
    let (scheme, token) = value.split_once(' ')?;
    scheme.eq_ignore_ascii_case("bearer").then(|| token.trim().to_string()).filter(|t| !t.is_empty())
}

/// Who is asking. A refusal comes as a ready answer.
fn caller(state: &AppState, headers: &HeaderMap) -> Result<Caller, Response> {
    if state.store.global_setting(ON_KEY).ok().flatten().as_deref() == Some("0") {
        return Err(error(StatusCode::FORBIDDEN, None, -32001, "agent access is turned off on this mailrust installation", None));
    }
    let Some(token) = bearer(headers) else {
        return Err(unauthorized("missing token: sign in with OAuth or send Authorization: Bearer <agent key>", false));
    };
    let found = if token.starts_with(crate::store::grants::ACCESS_PREFIX) { state.store.agent_by_access(&token) } else { state.store.agent_by_key(&token) };
    let agent = match found {
        Ok(Some(agent)) => agent,
        Ok(None) => return Err(unauthorized("unknown, revoked or expired agent key or token", true)),
        Err(e) => {
            tracing::error!("agent key not checked: {e:#}");
            return Err(error(StatusCode::INTERNAL_SERVER_ERROR, None, -32603, "try again later", None));
        }
    };
    let Ok(Some(user)) = state.store.active_user(agent.user_id) else {
        return Err(unauthorized("the person this agent works for cannot sign in", true));
    };
    state.store.touch_agent(agent.id).ok();
    Ok(Caller { agent, user })
}

/// `POST /mcp`.
pub async fn endpoint(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    if let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
        if !origin_ok(origin) {
            return error(StatusCode::FORBIDDEN, None, -32600, "origin not allowed", None);
        }
    }
    let caller = match caller(&state, &headers) {
        Ok(caller) => caller,
        Err(refused) => return refused,
    };

    let Ok(message) = serde_json::from_slice::<Value>(&body) else {
        return error(StatusCode::BAD_REQUEST, None, -32700, "parse error", None);
    };
    if !message.is_object() {
        return error(StatusCode::BAD_REQUEST, None, -32600, "send one JSON-RPC message per request", None);
    }
    let Some(method) = message.get("method").and_then(Value::as_str).map(str::to_string) else {
        return error(StatusCode::BAD_REQUEST, None, -32600, "a request or notification is expected", None);
    };
    let id = message.get("id").cloned().filter(|id| !id.is_null());
    let params = message.get("params").cloned().unwrap_or_else(|| json!({}));

    // A notification expects no answer.
    let Some(id) = id else {
        return StatusCode::ACCEPTED.into_response();
    };

    let asked = params.get("_meta").and_then(|meta| meta.get(META_VERSION)).and_then(Value::as_str).map(str::to_string);
    let modern = asked.is_some() || method == "server/discover";
    if modern {
        if let Some(refused) = check_modern(&headers, &method, &params, asked.as_deref(), &id) {
            return refused;
        }
    }

    let outcome = match method.as_str() {
        "initialize" if !modern => {
            let wanted = params.get("protocolVersion").and_then(Value::as_str).unwrap_or(LEGACY[0]);
            let version = if LEGACY.contains(&wanted) { wanted } else { LEGACY[0] };
            Ok(json!({
                "protocolVersion": version,
                "capabilities": { "tools": { "listChanged": false } },
                "serverInfo": server_info(),
                "instructions": INSTRUCTIONS,
            }))
        }
        "server/discover" => Ok(json!({
            "supportedVersions": [MODERN, LEGACY[0], LEGACY[1], LEGACY[2]],
            "capabilities": { "tools": {} },
            "instructions": INSTRUCTIONS,
            "ttlMs": 3_600_000,
            "cacheScope": "public",
        })),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({
            "tools": tools::listed(&caller.agent.rights),
            "ttlMs": 60_000,
            // The list depends on the agent's rights: it must not be shared with others.
            "cacheScope": "private",
        })),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            match tools::call(&state, &caller, name, &args).await {
                Some(result) => Ok(result),
                None => Err((StatusCode::OK, -32602, format!("unknown tool: {name}"))),
            }
        }
        _ => Err((if modern { StatusCode::NOT_FOUND } else { StatusCode::OK }, -32601, format!("method not found: {method}"))),
    };

    match outcome {
        Ok(mut result) => {
            if modern {
                result["resultType"] = json!("complete");
                result["_meta"] = json!({ "io.modelcontextprotocol/serverInfo": server_info() });
            }
            reply(StatusCode::OK, json!({ "jsonrpc": "2.0", "id": id, "result": result }))
        }
        Err((status, code, message)) => error(status, Some(id), code, &message, None),
    }
}

/// The current era: the version is known, the headers match the body.
fn check_modern(headers: &HeaderMap, method: &str, params: &Value, asked: Option<&str>, id: &Value) -> Option<Response> {
    let header_version = header_value(headers, "mcp-protocol-version");
    let version = asked.map(str::to_string).or_else(|| header_version.clone()).unwrap_or_default();
    if version != MODERN {
        return Some(error(
            StatusCode::BAD_REQUEST,
            Some(id.clone()),
            -32022,
            "Unsupported protocol version",
            Some(json!({ "supported": [MODERN, LEGACY[0], LEGACY[1], LEGACY[2]], "requested": version })),
        ));
    }
    let mismatch = |what: &str| Some(error(StatusCode::BAD_REQUEST, Some(id.clone()), -32020, &format!("Header mismatch: {what}"), None));
    if header_version.as_deref() != Some(MODERN) {
        return mismatch("MCP-Protocol-Version is missing or differs from _meta");
    }
    if header_value(headers, "mcp-method").as_deref() != Some(method) {
        return mismatch("Mcp-Method is missing or differs from the method");
    }
    if matches!(method, "tools/call" | "resources/read" | "prompts/get") {
        let name = params.get("name").or_else(|| params.get("uri")).and_then(Value::as_str).unwrap_or("");
        if header_value(headers, "mcp-name").as_deref() != Some(name) {
            return mismatch("Mcp-Name is missing or differs from the name");
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut out = HeaderMap::new();
        for (name, value) in pairs {
            out.insert(axum::http::HeaderName::from_bytes(name.as_bytes()).unwrap(), HeaderValue::from_str(value).unwrap());
        }
        out
    }

    #[test]
    fn the_current_era_checks_headers_against_the_body() {
        let id = json!(1);
        let call = json!({ "name": "mail_search" });
        let good = headers(&[("mcp-protocol-version", MODERN), ("mcp-method", "tools/call"), ("mcp-name", "mail_search")]);
        assert!(check_modern(&good, "tools/call", &call, Some(MODERN), &id).is_none());
        // The tool name is encoded: it is compared decoded.
        let encoded = headers(&[("mcp-protocol-version", MODERN), ("mcp-method", "tools/call"), ("mcp-name", "=?base64?bWFpbF9zZWFyY2g=?=")]);
        assert!(check_modern(&encoded, "tools/call", &call, Some(MODERN), &id).is_none());
        let status = |h: &HeaderMap, asked: Option<&str>| check_modern(h, "tools/call", &call, asked, &id).map(|r| r.status().as_u16());
        assert_eq!(status(&headers(&[("mcp-protocol-version", MODERN), ("mcp-method", "tools/call"), ("mcp-name", "mail_send")]), Some(MODERN)), Some(400));
        assert_eq!(status(&headers(&[("mcp-protocol-version", MODERN), ("mcp-method", "tools/list")]), Some(MODERN)), Some(400));
        assert_eq!(status(&headers(&[("mcp-method", "tools/call"), ("mcp-name", "mail_search")]), Some(MODERN)), Some(400));
        assert_eq!(status(&good, Some("1999-01-01")), Some(400), "an unknown version is refused with the list of known ones");
    }

    #[test]
    fn key_only_from_the_bearer_header() {
        assert_eq!(bearer(&headers(&[("authorization", "Bearer mra_abc")])).as_deref(), Some("mra_abc"));
        assert_eq!(bearer(&headers(&[("authorization", "bearer  mra_abc ")])).as_deref(), Some("mra_abc"));
        assert_eq!(bearer(&headers(&[("authorization", "Basic xyz")])), None);
        assert_eq!(bearer(&headers(&[("cookie", "mailrust_session=abc")])), None);
        assert!(origin_ok("https://claude.ai") && origin_ok("http://localhost:6274") && !origin_ok("http://evil.test"));
    }
}
