// SPDX-License-Identifier: AGPL-3.0-only
//! The door for sites: send an email and pass a subscriber with a key.
//!
//! It speaks JSON and knows neither cookies nor pages: what comes to it is not
//! a person but someone else's program: a site that sends "your order is received"
//! or passes an address from its sign-up form. It is opened by the key in
//! the `Authorization: Bearer mr_…` header; what the key is allowed (one
//! mailbox and a daily limit) is recorded with it.
//!
//! Answers are in English and in codes: they are read by a program and its author, not
//! by whoever's language the mail speaks.
//!
//! The second half of the door is campaign recipients: a site or a CRM passes a lead
//! into a campaign, learns what became of it, and reports how it ended on their side.
//! This is a separate right of the key (`ApiKey::leads`): a key that lies in
//! a site's code for "order received" emails is not trusted with cold outreach.

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use super::AppState;
use crate::mailing;
use crate::store::apikeys::ApiKey;
use crate::store::hooks::Begun;
use crate::store::mailing::{Imported, Joined, NewSubscriber};

/// How many recipients one request may write to.
const MAX_RECIPIENTS: usize = 50;

/// The email limit: subject and body.
const SUBJECT_MAX: usize = 300;
const BODY_MAX: usize = 1024 * 1024;

/// How many new subscribers per hour a site may pass into one list. The same
/// limit as the subscribe form has: each new one gets an email
/// (a confirmation or the first chain email), and a stolen key must not
/// turn into a mailing to other people's addresses. A ready base is imported as a file.
const SUBSCRIBERS_HOURLY: i64 = 600;

/// The limits of what a site tells about a subscriber.
const NAME_MAX: usize = 200;
const FIELDS_MAX: usize = 30;
const FIELD_NAME_MAX: usize = 40;
const FIELD_VALUE_MAX: usize = 500;

fn reply(status: StatusCode, body: Value) -> Response {
    (status, axum::Json(body)).into_response()
}

fn refuse(status: StatusCode, error: &str) -> Response {
    reply(status, json!({ "ok": false, "error": error }))
}

/// Whose key came in the request. A refusal comes as a ready answer.
fn key_of(state: &AppState, headers: &HeaderMap) -> Result<ApiKey, Response> {
    let secret = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer ").or_else(|| value.strip_prefix("bearer ")))
        .map(str::trim)
        .unwrap_or("");
    if secret.is_empty() {
        return Err(refuse(StatusCode::UNAUTHORIZED, "missing key: send `Authorization: Bearer <key>`"));
    }
    match state.store.api_key_by_secret(secret) {
        Ok(Some(key)) => Ok(key),
        Ok(None) => Err(refuse(StatusCode::UNAUTHORIZED, "unknown or revoked key")),
        Err(e) => {
            tracing::error!("API key not checked: {e:#}");
            Err(refuse(StatusCode::INTERNAL_SERVER_ERROR, "try again later"))
        }
    }
}

/// How many characters we take into a repeat key.
const IDEM_MAX: usize = 200;

/// Executes a request once, however many times it comes.
///
/// A site that did not get an answer (the connection broke, its timeout ran out) does not
/// know whether the email left, and repeats the request. With the
/// `Idempotency-Key` header the repeat gets the previous answer, and the customer does not
/// get a second email. Only work done is remembered: a refusal
/// ("no such address", "daily limit") did no work, and after
/// fixing, the same key is good again. The memory is a day.
async fn once<F>(state: &AppState, key: &ApiKey, headers: &HeaderMap, raw: &[u8], what: &str, run: F) -> Response
where
    F: std::future::Future<Output = Response>,
{
    let Some(idem) = headers.get("idempotency-key") else {
        return run.await;
    };
    let idem = idem.to_str().unwrap_or("").trim();
    if idem.is_empty() || idem.len() > IDEM_MAX || !idem.chars().all(|c| c.is_ascii_graphic()) {
        return refuse(StatusCode::BAD_REQUEST, "`Idempotency-Key` must be 1 to 200 printable ASCII characters");
    }
    // The fingerprint is of the request itself: the same key under another email
    // is a site error, and silently handing it someone else's answer would be worse than a refusal.
    use sha2::Digest;
    let mut hash = sha2::Sha256::new();
    hash.update(what.as_bytes());
    hash.update([0]);
    hash.update(raw);
    let digest = hex::encode(hash.finalize());

    match state.store.api_request_begin(key.id, idem, &digest) {
        Ok(Begun::Fresh) => {}
        Ok(Begun::Replay(status, body)) => {
            let status = StatusCode::from_u16(status).unwrap_or(StatusCode::OK);
            return (status, [(header::CONTENT_TYPE, "application/json"), (header::HeaderName::from_static("idempotent-replayed"), "true")], body)
                .into_response();
        }
        Ok(Begun::Busy) => return refuse(StatusCode::CONFLICT, "a request with this Idempotency-Key is still in progress"),
        Ok(Begun::Mismatch) => {
            return refuse(StatusCode::UNPROCESSABLE_ENTITY, "this Idempotency-Key was already used with a different request");
        }
        Err(e) => {
            tracing::error!("API request with idempotency key not started: {e:#}");
            return refuse(StatusCode::INTERNAL_SERVER_ERROR, "try again later");
        }
    }

    let response = run.await;
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), BODY_MAX * 2).await.unwrap_or_default();
    let body = String::from_utf8_lossy(&body).into_owned();
    if let Err(e) = state.store.api_request_end(key.id, idem, status.is_success().then_some((status.as_u16(), body.as_str()))) {
        tracing::warn!("API response not stored: {e:#}");
    }
    (status, [(header::CONTENT_TYPE, "application/json")], body).into_response()
}

/// How many recipients we accept in one request, and how many per hour per
/// key. Each new one will get a cold email, and a stolen key
/// must not turn into a mailing over someone else's base.
const LEADS_BATCH: usize = 100;
const LEADS_HOURLY: u32 = 1000;

/// How many more recipients the key may pass this hour, and a record of
/// what it passed `adding`. `None` means the limit is used up.
fn leads_room(key_id: i64, adding: u32, now: i64) -> Option<u32> {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    static SEEN: OnceLock<Mutex<HashMap<i64, (i64, u32)>>> = OnceLock::new();
    let mut seen = SEEN.get_or_init(Default::default).lock().ok()?;
    let entry = seen.entry(key_id).or_insert((now, 0));
    if now - entry.0 >= 3600 {
        *entry = (now, 0);
    }
    if entry.1 + adding > LEADS_HOURLY {
        return None;
    }
    entry.1 += adding;
    Some(LEADS_HOURLY - entry.1)
}

/// A key with the right to campaign recipients. A refusal comes as a ready answer.
fn leads_key(state: &AppState, headers: &HeaderMap) -> Result<ApiKey, Response> {
    let key = key_of(state, headers)?;
    if !key.leads {
        return Err(refuse(StatusCode::FORBIDDEN, "this key may not manage campaign prospects: create a key with that permission"));
    }
    state.store.touch_api_key(key.id).ok();
    Ok(key)
}

/// A campaign by id from the request: only one's own.
fn campaign_of(state: &AppState, key: &ApiKey, id: Option<&Value>) -> Result<crate::store::outreach::Campaign, Response> {
    let id = match id {
        Some(Value::Number(number)) => number.as_i64().unwrap_or(0),
        Some(Value::String(text)) => text.trim().parse().unwrap_or(0),
        _ => 0,
    };
    match state.store.get_campaign(key.user_id, id) {
        Ok(Some(campaign)) => Ok(campaign),
        Ok(None) => Err(refuse(StatusCode::NOT_FOUND, "`campaign` is required: an id from GET /api/v1/campaigns")),
        Err(e) => {
            tracing::error!("campaign for API key not found: {e:#}");
            Err(refuse(StatusCode::INTERNAL_SERVER_ERROR, "try again later"))
        }
    }
}

fn moment(at: Option<i64>) -> Value {
    at.and_then(|at| chrono::DateTime::<chrono::Utc>::from_timestamp(at, 0)).map(|at| json!(at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))).unwrap_or(Value::Null)
}

/// A recipient as a program sees it: the state as a code, the time
/// in UTC.
fn prospect_json(campaign: &crate::store::outreach::Campaign, prospect: &crate::store::outreach::Prospect) -> Value {
    json!({
        "id": prospect.id,
        "email": prospect.email,
        "name": prospect.name,
        "site": prospect.domain,
        "status": prospect.status,
        "reason": prospect.why,
        "step": prospect.step_done,
        "stage": prospect.stage,
        "stage_name": campaign.stage_name(prospect.stage).unwrap_or_default(),
        "value": prospect.value,
        "reply": prospect.reply_kind,
        "replied_at": moment(prospect.reply_at),
        "next_at": moment(prospect.next_at),
        "closed_at": moment(prospect.closed_at),
    })
}

/// A recipient from the request: an address or a site is mandatory, the rest is whatever there is.
fn lead_of(item: &serde_json::Map<String, Value>) -> Option<crate::store::outreach::Lead> {
    let email = text_of(item, "email").trim().to_lowercase();
    let site = text_of(item, "site").trim().to_string();
    let address_ok = email.len() <= 254
        && !email.contains(char::is_whitespace)
        && email.split_once('@').is_some_and(|(user, host)| !user.is_empty() && host.contains('.') && !host.starts_with('.') && !host.ends_with('.'));
    if (email.is_empty() && site.is_empty()) || (!email.is_empty() && !address_ok) {
        return None;
    }
    Some(crate::store::outreach::Lead {
        domain: site,
        email,
        name: text_of(item, "name").split_whitespace().collect::<Vec<_>>().join(" ").chars().take(NAME_MAX).collect(),
        vars: fields_of(item),
    })
}

/// `GET /api/v1/campaigns`: the key owner's campaigns: where to pass recipients.
pub async fn campaigns(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let key = match leads_key(&state, &headers) {
        Ok(key) => key,
        Err(response) => return response,
    };
    let campaigns: Vec<Value> = state
        .store
        .list_campaigns(key.user_id)
        .unwrap_or_default()
        .into_iter()
        .map(|campaign| {
            let total: i64 = state.store.campaign_stats(campaign.id).map(|stats| stats.iter().map(|(_, count)| *count).sum()).unwrap_or(0);
            json!({ "id": campaign.id, "name": campaign.name, "status": campaign.status, "goal": campaign.goal, "stages": campaign.stages, "prospects": total })
        })
        .collect();
    reply(StatusCode::OK, json!({ "ok": true, "campaigns": campaigns }))
}

/// `POST /api/v1/prospects`: a recipient into a campaign: one (`email`, `name`,
/// `site`, `fields`) or up to a hundred as a `prospects` list.
///
/// One who is already in the campaign is not created a second time but supplemented; an address
/// from the stop list is not added at all. The new one gets an email by the campaign's
/// rules: in its hours, at its pace and after the address check.
pub async fn prospects_add(State(state): State<AppState>, headers: HeaderMap, raw: axum::body::Bytes) -> Response {
    let key = match leads_key(&state, &headers) {
        Ok(key) => key,
        Err(response) => return response,
    };
    once(&state, &key, &headers, &raw, "prospects", prospects_now(&state, &key, &raw)).await
}

async fn prospects_now(state: &AppState, key: &ApiKey, raw: &[u8]) -> Response {
    use crate::store::outreach::Added;
    let body = match body_of(raw) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let campaign = match campaign_of(state, key, body.get("campaign")) {
        Ok(campaign) => campaign,
        Err(response) => return response,
    };
    let items: Vec<serde_json::Map<String, Value>> = match body.get("prospects") {
        Some(Value::Array(many)) => many.iter().filter_map(|item| item.as_object().cloned()).collect(),
        Some(_) => return refuse(StatusCode::BAD_REQUEST, "`prospects` must be a list of objects"),
        None => vec![body.clone()],
    };
    if items.is_empty() || items.len() > LEADS_BATCH {
        return refuse(StatusCode::BAD_REQUEST, "send 1 to 100 prospects per request");
    }
    if leads_room(key.id, items.len() as u32, chrono::Utc::now().timestamp()).is_none() {
        return refuse(StatusCode::TOO_MANY_REQUESTS, "hourly limit of prospects for this key is reached");
    }

    let cold = crate::license::cold(&state.store);
    let (mut added, mut updated, mut same, mut stopped, mut invalid) = (0, 0, 0, 0, 0);
    let mut results: Vec<Value> = Vec::with_capacity(items.len());
    for item in &items {
        let shown = if text_of(item, "email").trim().is_empty() { text_of(item, "site") } else { text_of(item, "email") };
        // A site without an address means finding one on the site: part of the cold module.
        let outcome = lead_of(item)
            .filter(|lead| cold || !lead.email.is_empty())
            .map(|lead| state.store.add_prospect(&campaign, &lead));
        let (result, id) = match outcome {
            Some(Ok(Added::New(id))) => {
                added += 1;
                ("added", Some(id))
            }
            Some(Ok(Added::Updated(id))) => {
                updated += 1;
                ("updated", Some(id))
            }
            Some(Ok(Added::Same(id))) => {
                same += 1;
                ("same", Some(id))
            }
            Some(Ok(Added::Stopped)) => {
                stopped += 1;
                ("stopped", None)
            }
            Some(Err(_)) | None => {
                invalid += 1;
                ("invalid", None)
            }
        };
        results.push(json!({ "contact": shown.trim(), "result": result, "id": id }));
    }
    tracing::info!("API key '{}': prospects in '{}': {added} new, {updated} updated", key.name, campaign.name);
    reply(
        StatusCode::OK,
        json!({ "ok": true, "campaign": campaign.id, "added": added, "updated": updated, "same": same, "stopped": stopped, "invalid": invalid, "prospects": results }),
    )
}

#[derive(Debug, serde::Deserialize)]
pub struct ProspectQuery {
    #[serde(default)]
    pub campaign: String,
    #[serde(default)]
    pub email: String,
    #[serde(default)]
    pub site: String,
}

/// `GET /api/v1/prospects?campaign=…&email=…`: what became of a recipient.
pub async fn prospect_get(State(state): State<AppState>, headers: HeaderMap, axum::extract::Query(query): axum::extract::Query<ProspectQuery>) -> Response {
    let key = match leads_key(&state, &headers) {
        Ok(key) => key,
        Err(response) => return response,
    };
    let campaign = match campaign_of(&state, &key, Some(&Value::String(query.campaign.clone()))) {
        Ok(campaign) => campaign,
        Err(response) => return response,
    };
    match state.store.prospect_by_contact(campaign.id, &query.email, &query.site) {
        Ok(Some(prospect)) => reply(StatusCode::OK, json!({ "ok": true, "prospect": prospect_json(&campaign, &prospect) })),
        Ok(None) => refuse(StatusCode::NOT_FOUND, "no such prospect in this campaign: pass `email` or `site`"),
        Err(e) => {
            tracing::error!("prospect for API key not found: {e:#}");
            refuse(StatusCode::INTERNAL_SERVER_ERROR, "try again later")
        }
    }
}

/// `POST /api/v1/prospects/state`: how it ended on the site's or CRM's side:
/// `replied` means replied not by email, `agreed` means agreed, `lost` means it did not
/// work out (`reason` says why), `stop` means never write again.
/// The deal amount (`value`) can be sent together with the state.
pub async fn prospect_state(State(state): State<AppState>, headers: HeaderMap, raw: axum::body::Bytes) -> Response {
    let key = match leads_key(&state, &headers) {
        Ok(key) => key,
        Err(response) => return response,
    };
    let body = match body_of(&raw) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let campaign = match campaign_of(&state, &key, body.get("campaign")) {
        Ok(campaign) => campaign,
        Err(response) => return response,
    };
    let store = &state.store;
    let prospect = match store.prospect_by_contact(campaign.id, &text_of(&body, "email"), &text_of(&body, "site")) {
        Ok(Some(prospect)) => prospect,
        Ok(None) => return refuse(StatusCode::NOT_FOUND, "no such prospect in this campaign: pass `email` or `site`"),
        Err(e) => {
            tracing::error!("prospect for API key not found: {e:#}");
            return refuse(StatusCode::INTERNAL_SERVER_ERROR, "try again later");
        }
    };

    let wanted = text_of(&body, "state");
    let done: anyhow::Result<&'static str> = (|| match wanted.trim() {
        "replied" => {
            anyhow::ensure!(prospect.step_done > 0 && matches!(prospect.status.as_str(), "writing" | "hold" | "later"), "nothing to mark");
            store.mark_replied(prospect.id, None, chrono::Utc::now().timestamp())?;
            for colleague in store.hold_colleagues(prospect.id)? {
                store.log_event(colleague, "colleague", &prospect.email)?;
            }
            Ok("replied")
        }
        "agreed" => store.set_prospect_state(prospect.id, "agreed", "").map(|()| "agreed"),
        "lost" => {
            let reason = text_of(&body, "reason");
            let why = crate::store::outreach::LOST_WHY.iter().copied().find(|known| *known == reason.trim()).unwrap_or("declined");
            store.set_prospect_state(prospect.id, "lost", why).map(|()| "lost")
        }
        "stop" => {
            anyhow::ensure!(!prospect.email.is_empty(), "nothing to mark");
            store.suppress(campaign.user_id, &prospect.email, "manual", &campaign.name)?;
            store.stop_prospects(campaign.user_id, &prospect.email, "suppressed")?;
            store.set_prospect_state(prospect.id, "lost", "suppressed").map(|()| "stop")
        }
        "" => Ok(""),
        _ => anyhow::bail!("unknown state"),
    })();
    let state_set = match done {
        Ok(state) => state,
        Err(e) if e.to_string() == "unknown state" => return refuse(StatusCode::BAD_REQUEST, "`state` is one of: replied, agreed, lost, stop"),
        Err(e) if e.to_string() == "nothing to mark" => {
            return refuse(StatusCode::CONFLICT, "this state does not apply: nothing was sent yet, or the conversation is already with a person");
        }
        Err(e) => {
            tracing::error!("prospect state from API key not saved: {e:#}");
            return refuse(StatusCode::INTERNAL_SERVER_ERROR, "try again later");
        }
    };
    if !state_set.is_empty() {
        store.log_event(prospect.id, "api", state_set).ok();
    }
    // The deal amount is a number; not a number means we do not touch it.
    if let Some(value) = body.get("value").and_then(Value::as_i64).filter(|value| *value >= 0) {
        store.set_prospect_value(prospect.id, value).ok();
    } else if state_set.is_empty() {
        return refuse(StatusCode::BAD_REQUEST, "nothing to change: pass `state` or `value`");
    }
    match store.prospect(prospect.id) {
        Ok(Some(now)) => reply(StatusCode::OK, json!({ "ok": true, "prospect": prospect_json(&campaign, &now) })),
        _ => refuse(StatusCode::INTERNAL_SERVER_ERROR, "try again later"),
    }
}

fn body_of(raw: &[u8]) -> Result<serde_json::Map<String, Value>, Response> {
    match serde_json::from_slice::<Value>(raw) {
        Ok(Value::Object(map)) => Ok(map),
        _ => Err(refuse(StatusCode::BAD_REQUEST, "the body must be a JSON object")),
    }
}

fn text_of(body: &serde_json::Map<String, Value>, name: &str) -> String {
    body.get(name).and_then(Value::as_str).unwrap_or("").to_string()
}

/// Recipients: a string with one address or a list.
fn recipients_of(body: &serde_json::Map<String, Value>) -> Vec<String> {
    match body.get("to") {
        Some(Value::String(one)) => vec![one.trim().to_string()],
        Some(Value::Array(many)) => many.iter().filter_map(Value::as_str).map(|to| to.trim().to_string()).collect(),
        _ => Vec::new(),
    }
}

/// `POST /api/v1/send`: an email from a site: "order received", "password changed".
///
/// Each recipient gets their own email: they do not see each other, and a bounce
/// finds exactly its own. The email leaves by the ordinary queue, but without a copy in
/// "Sent": a site sends them by the hundreds.
pub async fn send(State(state): State<AppState>, headers: HeaderMap, raw: axum::body::Bytes) -> Response {
    let key = match key_of(&state, &headers) {
        Ok(key) => key,
        Err(response) => return response,
    };
    once(&state, &key, &headers, &raw, "send", send_now(&state, &key, &raw)).await
}

async fn send_now(state: &AppState, key: &ApiKey, raw: &[u8]) -> Response {
    let body = match body_of(raw) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let store = &state.store;

    let to = recipients_of(&body);
    let subject = text_of(&body, "subject");
    let (text, html) = (text_of(&body, "text"), text_of(&body, "html"));
    if to.is_empty() {
        return refuse(StatusCode::BAD_REQUEST, "`to` is required: an address or a list of addresses");
    }
    if to.len() > MAX_RECIPIENTS {
        return refuse(StatusCode::BAD_REQUEST, "too many recipients in one request: 50 at most");
    }
    if subject.trim().is_empty() || subject.chars().count() > SUBJECT_MAX {
        return refuse(StatusCode::BAD_REQUEST, "`subject` is required, 300 characters at most");
    }
    if text.trim().is_empty() && html.trim().is_empty() {
        return refuse(StatusCode::BAD_REQUEST, "`text` or `html` is required");
    }
    if text.len() + html.len() > BODY_MAX {
        return refuse(StatusCode::PAYLOAD_TOO_LARGE, "the email is over one megabyte");
    }

    // The key's mailbox is the one named with it, if the owner may still send
    // from it: the right may have been taken away after the key was created.
    let account = store
        .all_accounts()
        .unwrap_or_default()
        .into_iter()
        .find(|account| account.id == key.account_id)
        .filter(|account| store.may_write(key.user_id, account.id).unwrap_or(false));
    let Some(account) = account else {
        return refuse(StatusCode::CONFLICT, "the mailbox of this key is gone or no longer writable");
    };

    // Whom one may not write to is sifted out before counting: the daily limit counts emails,
    // not attempts.
    let mut good: Vec<String> = Vec::new();
    let mut skipped: Vec<Value> = Vec::new();
    for address in &to {
        let Some(clean) = crate::store::mailing::clean_email(address) else {
            skipped.push(json!({ "to": address, "why": "bad_address" }));
            continue;
        };
        // A "no such address" bounce and a complaint close the address for the site too:
        // emails into nowhere spoil the name of the same domain.
        match store.suppressed(key.user_id, &clean) {
            Ok(Some(reason)) if matches!(reason.as_str(), "bounced" | "complained") => {
                skipped.push(json!({ "to": address, "why": "suppressed" }));
            }
            _ if good.contains(&clean) => {}
            _ => good.push(clean),
        }
    }
    if good.is_empty() {
        return reply(StatusCode::UNPROCESSABLE_ENTITY, json!({ "ok": false, "error": "nobody to write to", "skipped": skipped }));
    }
    match store.count_api_send(key.id, good.len() as i64) {
        Ok(true) => {}
        Ok(false) => return refuse(StatusCode::TOO_MANY_REQUESTS, "the daily limit of this key is reached"),
        Err(e) => {
            tracing::error!("website mail not counted: {e:#}");
            return refuse(StatusCode::INTERNAL_SERVER_ERROR, "try again later");
        }
    }

    let from_name = Some(text_of(&body, "from_name")).filter(|name| !name.trim().is_empty()).unwrap_or_else(|| account.label.clone());
    let reply_to = text_of(&body, "reply_to");
    let mut marks: Vec<(&'static str, String)> = Vec::new();
    if let Some(address) = crate::store::mailing::clean_email(&reply_to) {
        marks.push(("Reply-To", format!("<{address}>")));
    }
    // Markup alone without text is a sure way into spam: we make the text ourselves.
    let text = if text.trim().is_empty() { mailing::text_of_html(&html) } else { text };

    let mut sent: Vec<Value> = Vec::new();
    for address in good {
        let queued = (|| -> anyhow::Result<(i64, String)> {
            let prepared = crate::smtp::build(&crate::smtp::Outgoing {
                from_name: from_name.clone(),
                from_addr: account.email.clone(),
                to: vec![address.clone()],
                subject: subject.trim().to_string(),
                text: text.clone(),
                html: html.clone(),
                marks: marks.clone(),
                ..Default::default()
            })?;
            let id = store.enqueue_mail(&crate::store::outbox::NewQueued {
                user_id: key.user_id,
                account_id: account.id,
                subject: subject.trim().to_string(),
                recipients: prepared.recipients.clone(),
                raw: prepared.raw,
                message_id: prepared.message_id.clone(),
                send_at: chrono::Utc::now().timestamp(),
            })?;
            store.set_mail_kind(id, "api")?;
            let record = store.record_api_send(key, &address, subject.trim(), &prepared.message_id, id)?;
            Ok((record, prepared.message_id))
        })();
        match queued {
            Ok((id, message_id)) => sent.push(json!({ "to": address, "id": id, "message_id": message_id })),
            Err(e) => {
                tracing::warn!("website email to {address} not queued: {e:#}");
                skipped.push(json!({ "to": address, "why": "failed" }));
            }
        }
    }

    reply(StatusCode::ACCEPTED, json!({ "ok": true, "sent": sent, "skipped": skipped }))
}

/// Tags from the request: as a list or as a space-separated string.
fn tags_of(body: &serde_json::Map<String, Value>) -> Vec<String> {
    let tags = match body.get("tags") {
        Some(Value::String(line)) => mailing::tags_of(line),
        Some(Value::Array(many)) => mailing::tags_of(&many.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" ")),
        _ => Vec::new(),
    };
    tags.into_iter().take(20).collect()
}

/// A subscriber's custom fields from the request, within the same bounds as the form: the field
/// name is short, the value is a string, a number or yes/no. Nested and
/// oversized ones are not taken: a field is substituted into an email, not used to store someone else's
/// base.
fn fields_of(body: &serde_json::Map<String, Value>) -> serde_json::Map<String, Value> {
    let mut fields = serde_json::Map::new();
    let Some(Value::Object(given)) = body.get("fields") else {
        return fields;
    };
    for (name, value) in given {
        let name = name.trim();
        if name.is_empty() || name.chars().count() > FIELD_NAME_MAX || fields.len() >= FIELDS_MAX {
            continue;
        }
        let kept = match value {
            Value::String(text) => Value::String(text.trim().chars().take(FIELD_VALUE_MAX).collect()),
            Value::Number(_) | Value::Bool(_) => value.clone(),
            _ => continue,
        };
        fields.insert(name.to_string(), kept);
    }
    fields
}

/// A list by token from the request: only one's own.
fn list_of(state: &AppState, key: &ApiKey, body: &serde_json::Map<String, Value>) -> Result<crate::store::mailing::List, Response> {
    match state.store.list_by_key(text_of(body, "list").trim()) {
        Ok(Some(list)) if list.user_id == key.user_id => Ok(list),
        Ok(_) => Err(refuse(StatusCode::NOT_FOUND, "`list` is required: the key from the list's sign-up address")),
        Err(e) => {
            tracing::error!("list for API key not found: {e:#}");
            Err(refuse(StatusCode::INTERNAL_SERVER_ERROR, "try again later"))
        }
    }
}

/// `POST /api/v1/subscribers`: a subscriber from a site.
///
/// Without `confirmed` everything goes as from the form: a list with confirmation will send
/// an email with a link. With `"confirmed": true` the site vouches that the address was already
/// checked by it (the person signed up and signed in): subscribed at once.
pub async fn subscribe(State(state): State<AppState>, headers: HeaderMap, raw: axum::body::Bytes) -> Response {
    let key = match key_of(&state, &headers) {
        Ok(key) => key,
        Err(response) => return response,
    };
    once(&state, &key, &headers, &raw, "subscribe", subscribe_now(&state, &key, &raw)).await
}

async fn subscribe_now(state: &AppState, key: &ApiKey, raw: &[u8]) -> Response {
    let body = match body_of(raw) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let list = match list_of(state, key, &body) {
        Ok(list) => list,
        Err(response) => return response,
    };
    let store = &state.store;
    store.touch_api_key(key.id).ok();

    let new = NewSubscriber {
        email: text_of(&body, "email"),
        name: text_of(&body, "name").trim().chars().take(NAME_MAX).collect(),
        tags: tags_of(&body),
        fields: fields_of(&body),
        ..Default::default()
    };
    if crate::store::mailing::clean_email(&new.email).is_none() {
        return refuse(StatusCode::BAD_REQUEST, "`email` is not an address");
    }
    // The limit applies to new ones: an address sent again costs nothing, and
    // the site may send it on every sign-in of the person.
    let known = store.subscriber_in(list.id, &new.email).ok().flatten();
    if known.is_none() && store.joins_last_hour_from(list.id, "api").unwrap_or(0) >= SUBSCRIBERS_HOURLY {
        return refuse(StatusCode::TOO_MANY_REQUESTS, "too many new subscribers this hour: 600 at most; import a file for a ready base");
    }

    let confirmed = body.get("confirmed").and_then(Value::as_bool).unwrap_or(false);
    let status = if confirmed {
        match store.import_subscriber(&list, &new, "api") {
            Ok(Imported::New(id)) => {
                // They subscribed themselves, just now: the list's chain is for them.
                if let Err(e) = mailing::start_series(store, &list, id) {
                    tracing::warn!("series for website subscriber not started: {e:#}");
                }
                mailing::tell_hooks(store, id, "subscriber.confirmed");
                "active"
            }
            // They were waiting for confirmation by email, and the site vouches for the address itself:
            // subscribed from this minute, as if they had clicked the link.
            Ok(Imported::Updated(id) | Imported::Same(id)) if known.as_ref().is_some_and(|k| k.status == "pending") => {
                match known.as_ref().map(|k| store.confirm_subscriber(&k.token)) {
                    Some(Ok(Some((_, true)))) => {
                        if let Err(e) = mailing::start_series(store, &list, id) {
                            tracing::warn!("series for website subscriber not started: {e:#}");
                        }
                        mailing::tell_hooks(store, id, "subscriber.confirmed");
                        "active"
                    }
                    _ => "exists",
                }
            }
            Ok(Imported::Updated(id) | Imported::Same(id)) => {
                // A site sends a known address again with new tags: a sequence may start on one.
                mailing::subscriber_changed(store, id);
                "exists"
            }
            Ok(Imported::Gone) => "gone",
            Ok(Imported::Stopped) => "suppressed",
            Ok(Imported::Bad) => return refuse(StatusCode::BAD_REQUEST, "`email` is not an address"),
            Err(e) => {
                tracing::error!("website subscriber not saved: {e:#}");
                return refuse(StatusCode::INTERNAL_SERVER_ERROR, "try again later");
            }
        }
    } else {
        match mailing::subscribe_as(store, &list, &new, "api") {
            Ok(Joined::New(subscriber) | Joined::Back(subscriber)) => {
                if subscriber.status == "pending" { "pending" } else { "active" }
            }
            Ok(Joined::Pending(_)) => "pending",
            Ok(Joined::Active) => {
                if let Some(known) = known.as_ref() {
                    mailing::subscriber_changed(store, known.id);
                }
                "exists"
            }
            Ok(Joined::Stopped) => "suppressed",
            Err(e) => {
                tracing::warn!("website subscriber not saved: {e:#}");
                return refuse(StatusCode::BAD_REQUEST, "`email` is not an address");
            }
        }
    };
    reply(StatusCode::OK, json!({ "ok": true, "status": status }))
}

/// `DELETE /api/v1/subscribers`: the person unsubscribed on the site itself.
pub async fn unsubscribe(State(state): State<AppState>, headers: HeaderMap, raw: axum::body::Bytes) -> Response {
    let key = match key_of(&state, &headers) {
        Ok(key) => key,
        Err(response) => return response,
    };
    let body = match body_of(&raw) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let list = match list_of(&state, &key, &body) {
        Ok(list) => list,
        Err(response) => return response,
    };
    let store = &state.store;
    store.touch_api_key(key.id).ok();

    // Exactly this address: a "contains" search would also find neighbours, and among
    // the first found the right one might not be there.
    let found = match store.subscriber_in(list.id, &text_of(&body, "email")) {
        Ok(found) => found,
        Err(e) => {
            tracing::error!("website subscriber not found: {e:#}");
            return refuse(StatusCode::INTERNAL_SERVER_ERROR, "try again later");
        }
    };
    let status = match found {
        Some(subscriber) if matches!(subscriber.status.as_str(), "active" | "pending") => {
            if let Err(e) = store.retire_subscriber(subscriber.id) {
                tracing::error!("website subscriber not unsubscribed: {e:#}");
                return refuse(StatusCode::INTERNAL_SERVER_ERROR, "try again later");
            }
            mailing::tell_hooks(store, subscriber.id, "subscriber.unsubscribed");
            "unsubscribed"
        }
        Some(_) => "gone",
        None => "absent",
    };
    reply(StatusCode::OK, json!({ "ok": true, "status": status }))
}

/// `GET /api/v1/lists`: the key owner's lists: tokens and the number subscribed.
pub async fn lists(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let key = match key_of(&state, &headers) {
        Ok(key) => key,
        Err(response) => return response,
    };
    state.store.touch_api_key(key.id).ok();
    let lists: Vec<Value> = state
        .store
        .lists_of(key.user_id)
        .unwrap_or_default()
        .into_iter()
        .map(|list| {
            let active = state.store.list_stats(list.id).map(|stats| stats.active).unwrap_or(0);
            json!({ "key": list.key, "name": list.name, "subscribers": active, "confirm": list.confirm })
        })
        .collect();
    reply(StatusCode::OK, json!({ "ok": true, "lists": lists }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn object(raw: &str) -> serde_json::Map<String, Value> {
        serde_json::from_str(raw).unwrap()
    }

    #[test]
    fn recipients_and_tags_are_read_as_a_string_and_as_a_list() {
        assert_eq!(recipients_of(&object(r#"{"to": " olga@partner.test "}"#)), vec!["olga@partner.test"]);
        assert_eq!(recipients_of(&object(r#"{"to": ["a@b.test", 5, "c@d.test"]}"#)), vec!["a@b.test", "c@d.test"]);
        assert!(recipients_of(&object(r#"{"to": {"x": 1}}"#)).is_empty());
        assert!(recipients_of(&object("{}")).is_empty());

        assert_eq!(tags_of(&object(r##"{"tags": "Client, #wholesale"}"##)), vec!["client", "wholesale"]);
        assert_eq!(tags_of(&object(r#"{"tags": ["VIP", "wholesale", 7]}"#)), vec!["vip", "wholesale"]);
        assert!(tags_of(&object(r#"{"tags": 5}"#)).is_empty());
        let many: Vec<String> = (0..50).map(|n| format!("t{n}")).collect();
        assert_eq!(tags_of(&object(&json!({ "tags": many }).to_string())).len(), 20, "no more than twenty tags");
    }

    #[test]
    fn custom_subscriber_fields_are_taken_within_bounds() {
        let long = "ü".repeat(2000);
        let body = object(
            &json!({ "fields": {
                "city": "  Austin ", "orders": 7, "vip": true,
                "about": long, "nested": {"a": 1}, "list": [1, 2], "none": null,
                " ": "empty name", "x".repeat(41): "long name",
            }})
            .to_string(),
        );
        let fields = fields_of(&body);
        assert_eq!(fields.get("city"), Some(&json!("Austin")));
        assert_eq!((fields.get("orders"), fields.get("vip")), (Some(&json!(7)), Some(&json!(true))));
        assert_eq!(fields.get("about").and_then(Value::as_str).map(|text| text.chars().count()), Some(FIELD_VALUE_MAX));
        assert_eq!(fields.len(), 4, "nested, empty and nameless ones are not taken: {fields:?}");

        let crowd: serde_json::Map<String, Value> = (0..100).map(|n| (format!("f{n}"), json!(n))).collect();
        assert_eq!(fields_of(&object(&json!({ "fields": crowd }).to_string())).len(), FIELDS_MAX);
        assert!(fields_of(&object(r#"{"fields": "a string"}"#)).is_empty());
        assert!(fields_of(&object("{}")).is_empty());
    }

    #[test]
    fn a_recipient_from_the_request_is_taken_with_an_address_or_a_site() {
        let lead = lead_of(&object(r#"{"email": " Ivan@Firm.Test ", "name": "  Ivan   Petrov ", "site": "firm.test", "fields": {"company": "Firm", "deep": {"x": 1}}}"#)).unwrap();
        assert_eq!((lead.email.as_str(), lead.name.as_str(), lead.domain.as_str()), ("ivan@firm.test", "Ivan Petrov", "firm.test"));
        assert_eq!(lead.vars.len(), 1);
        // A site without an address will do (the robot will find the address); neither of the two, or a crooked address, will not.
        assert!(lead_of(&object(r#"{"site": "blog.test"}"#)).is_some());
        assert!(lead_of(&object(r#"{"name": "Somebody"}"#)).is_none());
        assert!(lead_of(&object(r#"{"email": "not an address"}"#)).is_none());
        assert!(lead_of(&object(r#"{"email": "a@b"}"#)).is_none());
    }

    #[test]
    fn each_key_has_its_own_hourly_recipient_limit() {
        let now = 1_800_000_000;
        assert_eq!(leads_room(-7, 100, now), Some(LEADS_HOURLY - 100));
        assert_eq!(leads_room(-7, LEADS_HOURLY - 100, now), Some(0));
        // The limit is used up: no more taken; another key has its own count; an hour later it is allowed again.
        assert_eq!(leads_room(-7, 1, now), None);
        assert_eq!(leads_room(-8, 1, now), Some(LEADS_HOURLY - 1));
        assert_eq!(leads_room(-7, 1, now + 3600), Some(LEADS_HOURLY - 1));
    }

    #[test]
    fn the_request_body_must_be_an_object() {
        assert!(body_of(br#"{"to": "a@b.test"}"#).is_ok());
        assert_eq!(body_of(b"[1, 2]").unwrap_err().status(), StatusCode::BAD_REQUEST);
        assert_eq!(body_of(b"not json").unwrap_err().status(), StatusCode::BAD_REQUEST);
        assert_eq!(body_of(b"").unwrap_err().status(), StatusCode::BAD_REQUEST);
    }
}
