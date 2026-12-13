// SPDX-License-Identifier: AGPL-3.0-only
//! Webhooks: what happened, for whoever asked to be told.
//!
//! An event is queued where it happened (`emit`), and that is the end of it
//! for whatever caused it: the receiver's address may be down, take
//! ten seconds to answer or not exist, and an email must not wait for that.
//! Messages go out in a separate pass (`pass`), with retries on a
//! schedule; an address that does not answer for too long switches itself off.
//!
//! Every message is signed: the receiver checks with the webhook secret
//! that it is from us and was not altered on the way. The signature is like Stripe's:
//! `t=<seconds>,v1=<HMAC-SHA256(secret, "<seconds>.<body>")>`.

use std::time::Duration;

use anyhow::Result;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::crypto::MasterKey;
use crate::store::Store;
use crate::store::hooks::{Due, Webhook};

/// How many seconds to wait before trying again after the first, second… failure.
/// So there are six attempts, spread over nine hours: in that
/// time the address is either brought back up, or it is time to tell the person.
pub const BACKOFF: [i64; 5] = [60, 300, 1800, 7200, 21600];

/// How long we wait for the address to answer.
const TIMEOUT: Duration = Duration::from_secs(10);

/// What we call ourselves to the address: messages are recognised by this string in its logs.
const AGENT: &str = "mailrust-webhook/1";

/// How many messages per pass: in total and per webhook.
const PER_PASS: i64 = 40;
const PER_HOOK: i64 = 8;

/// How much of the address's answer goes into the log.
const REPLY_KEPT: usize = 200;

/// A message signature: HMAC-SHA256 as a hex string.
pub fn sign(secret: &[u8], message: &[u8]) -> String {
    const BLOCK: usize = 64;
    let mut key = [0u8; BLOCK];
    if secret.len() > BLOCK {
        key[..32].copy_from_slice(&Sha256::digest(secret));
    } else {
        key[..secret.len()].copy_from_slice(secret);
    }
    let mut inner = Sha256::new();
    inner.update(key.map(|byte| byte ^ 0x36));
    inner.update(message);
    let mut outer = Sha256::new();
    outer.update(key.map(|byte| byte ^ 0x5c));
    outer.update(inner.finalize());
    hex::encode(outer.finalize())
}

/// The signature header for a message body sent this second.
pub fn signature(secret: &str, at: i64, body: &str) -> String {
    format!("t={at},v1={}", sign(secret.as_bytes(), format!("{at}.{body}").as_bytes()))
}

/// Whether an address fits a webhook: only `https`, and not into the internal network.
pub fn check_url(url: &str) -> Result<()> {
    anyhow::ensure!(url.trim().starts_with("https://"), crate::i18n::told("told_hook_https"));
    crate::outbound::check_url(url.trim()).map_err(|_| anyhow::anyhow!(crate::i18n::told("told_hook_url")))
}

/// Queues an event for the person's webhooks. A failure goes to the log:
/// the event already happened, and whatever caused it does not fail because of a webhook.
pub fn emit(store: &Store, user_id: i64, event: &str, data: Value) {
    match store.queue_hook(user_id, None, event, &data) {
        Ok(_) => {}
        Err(e) => tracing::warn!("webhooks: event {event} not queued: {e:#}"),
    }
}

/// The fate of a website email: `email.sent`, `email.failed`, `email.bounced`,
/// `email.complained`. `detail` is what the server said or why it bounced.
pub fn email(store: &Store, send: &crate::store::apikeys::ApiSend, event: &str, detail: &str) {
    if !store.hooks_want(send.user_id, "email") {
        return;
    }
    let mut data = json!({
        "id": send.id,
        "to": send.to_addr,
        "subject": send.subject,
        "message_id": send.message_id,
    });
    if !detail.is_empty() {
        data["detail"] = Value::String(detail.chars().take(500).collect());
    }
    emit(store, send.user_id, event, data);
}

/// What became of a subscriber: `subscriber.joined` (waiting for confirmation),
/// `subscriber.confirmed`, `subscriber.unsubscribed`, `subscriber.bounced`,
/// `subscriber.complained`.
pub fn subscriber(store: &Store, list: &crate::store::mailing::List, person: &crate::store::mailing::Subscriber, event: &str) {
    if !store.hooks_want(list.user_id, "subscriber") {
        return;
    }
    emit(
        store,
        list.user_id,
        event,
        json!({
            "list": list.key,
            "list_name": list.name,
            "email": person.email,
            "name": person.name,
            "status": person.status,
            "tags": person.tags.split_whitespace().collect::<Vec<_>>(),
            "source": person.source,
        }),
    );
}

/// An email arrived: for everyone the mailbox is open to who asked to be told.
/// Only about fresh mail and not about service mail: the caller decides that.
pub fn mail_received(store: &Store, message: &crate::store::outreach::Incoming) {
    let people: Vec<i64> = store
        .account_people(message.account_id)
        .unwrap_or_default()
        .into_iter()
        .map(|(user_id, _, _)| user_id)
        .filter(|user_id| store.hooks_want(*user_id, "mail"))
        .collect();
    if people.is_empty() {
        return;
    }
    let Ok(Some(brief)) = store.hook_brief(message.id) else { return };
    // Spam is not news; one's own sent mail and drafts do not get here.
    if brief.role == "junk" || brief.role == "trash" {
        return;
    }
    let data = json!({
        "id": message.id,
        "mailbox": brief.mailbox,
        "from": brief.from_addr,
        "from_name": brief.from_name,
        "subject": brief.subject,
        "preview": brief.preview,
        "received_at": brief.received_at,
        "has_attachments": brief.has_attachments,
        "kind": brief.kind,
        "url": format!("{}/mail?id={}", crate::outreach::public_base(), message.id),
    });
    for user_id in people {
        emit(store, user_id, "mail.received", data.clone());
    }
}

/// A campaign email got a reply.
pub fn replied(
    store: &Store,
    campaign: &crate::store::outreach::Campaign,
    prospect: &crate::store::outreach::Prospect,
    message: &crate::store::outreach::Incoming,
) {
    if !store.hooks_want(campaign.user_id, "outreach") {
        return;
    }
    emit(
        store,
        campaign.user_id,
        "outreach.replied",
        json!({
            "campaign": campaign.name,
            "campaign_id": campaign.id,
            "site": prospect.domain,
            "email": prospect.email,
            "from": message.from_addr,
            "subject": message.subject,
            "message": message.id,
            "url": format!("{}/mail?id={}", crate::outreach::public_base(), message.id),
        }),
    );
}

/// A campaign prospect booked a meeting: the CRM puts it into its calendar
/// and moves the deal, without waiting for a person to copy it over by hand.
pub fn booked(store: &Store, campaign: &crate::store::outreach::Campaign, prospect: &crate::store::outreach::Prospect, starts_at: i64) {
    if !store.hooks_want(campaign.user_id, "outreach") {
        return;
    }
    emit(
        store,
        campaign.user_id,
        "outreach.booked",
        json!({
            "campaign": campaign.name,
            "campaign_id": campaign.id,
            "site": prospect.domain,
            "email": prospect.email,
            "name": prospect.name,
            "starts_at": chrono::DateTime::<chrono::Utc>::from_timestamp(starts_at, 0).map(|at| at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
        }),
    );
}

/// What a webhook gets as a test: the person checks the address and signature with it.
pub fn ping(store: &Store, hook: &Webhook) -> Result<usize> {
    store.queue_hook(hook.user_id, Some(hook.id), "ping", &json!({ "message": "It works", "webhook": hook.name }))
}

/// The root cause of a network failure in one line: the webhook log needs
/// the words "connection refused", not three wrappers around them.
fn root_of(error: &reqwest::Error) -> String {
    let mut cause: &dyn std::error::Error = error;
    while let Some(next) = cause.source() {
        cause = next;
    }
    cause.to_string().chars().take(120).collect()
}

/// Where the message really goes. On the test stand every webhook points to its
/// stub (`MAILRUST_HOOK_URL`), as the assistant points to its own: checks must not
/// knock on other people's addresses.
fn target(due: &Due) -> (String, bool) {
    match std::env::var("MAILRUST_HOOK_URL").ok().filter(|base| !base.trim().is_empty()) {
        Some(base) => (format!("{}/hook/{}", base.trim().trim_end_matches('/'), due.call.webhook_id), true),
        None => (due.url.clone(), false),
    }
}

/// A delivery pass: everything that is due. Returns how many messages were accepted,
/// and the webhooks that switched themselves off after this pass.
pub async fn pass(store: &Store, key: &MasterKey) -> Result<(usize, Vec<Webhook>)> {
    let now = chrono::Utc::now().timestamp();
    let due = store.due_calls(now, PER_HOOK, PER_PASS)?;
    if due.is_empty() {
        return Ok((0, Vec::new()));
    }
    // Outside only to public addresses and without redirects: a "go here"
    // answer for a signed message is not a delivery.
    let outer = crate::outbound::direct(TIMEOUT, AGENT)?;
    let stand = reqwest::Client::builder().timeout(TIMEOUT).user_agent(AGENT).redirect(reqwest::redirect::Policy::none()).build()?;

    let mut delivered = 0usize;
    let mut paused = Vec::new();
    // An address that did not answer in this pass is left alone until the next:
    // eight waits of ten seconds would hold up everyone else.
    let mut dead: std::collections::HashSet<i64> = std::collections::HashSet::new();

    for item in due {
        if dead.contains(&item.call.webhook_id) {
            continue;
        }
        let secret = match key.open_str(&item.secret) {
            Ok(secret) => secret,
            Err(e) => {
                tracing::warn!("webhook {}: secret could not be decrypted: {e:#}", item.call.webhook_id);
                store.call_failed(item.call.id, 0, "could not open the webhook secret", None)?;
                continue;
            }
        };
        let (url, on_stand) = target(&item);
        let at = chrono::Utc::now().timestamp();
        let outcome = match if on_stand { Ok(()) } else { crate::outbound::check_url(&url) } {
            Err(e) => Err((0, e.to_string())),
            Ok(()) => {
                let mut request = if on_stand { stand.post(&url) } else { outer.post(&url) }
                    .header("Content-Type", "application/json")
                    .header("X-Mailrust-Event", &item.call.event)
                    .header("X-Mailrust-Delivery", &item.call.uid)
                    .header("X-Mailrust-Signature", signature(&secret, at, &item.call.body))
                    .body(item.call.body.clone());
                if on_stand {
                    request = request.header("X-Stand-Target", &item.url);
                }
                match request.send().await {
                    Ok(reply) if reply.status().is_success() => Ok(i64::from(reply.status().as_u16())),
                    Ok(reply) => {
                        let status = i64::from(reply.status().as_u16());
                        let said: String = reply.text().await.unwrap_or_default().chars().take(REPLY_KEPT).collect();
                        Err((status, format!("HTTP {status} {}", said.split_whitespace().collect::<Vec<_>>().join(" ")).trim().to_string()))
                    }
                    Err(e) if e.is_timeout() => Err((0, "the address did not answer within ten seconds".to_string())),
                    Err(e) => Err((0, format!("no connection to the address: {}", root_of(&e)))),
                }
            }
        };

        match outcome {
            Ok(status) => {
                store.call_delivered(item.call.id, status)?;
                delivered += 1;
            }
            Err((status, error)) => {
                let retry = BACKOFF.get(item.call.attempts as usize).map(|wait| at + wait);
                tracing::debug!("webhook {}: {} not delivered ({error})", item.call.webhook_id, item.call.event);
                if let Some(hook) = store.call_failed(item.call.id, status, &error, retry)? {
                    tracing::warn!("webhook '{}' turned off: {} does not respond", hook.name, hook.url);
                    paused.push(hook);
                }
                dead.insert(item.call.webhook_id);
            }
        }
    }
    Ok((delivered, paused))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_signature_matches_the_hmac_sha256_references() {
        // RFC 4231, cases 1, 2 and 6: a short key, a text key and a key
        // longer than a block.
        assert_eq!(sign(&[0x0b; 20], b"Hi There"), "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7");
        assert_eq!(sign(b"Jefe", b"what do ya want for nothing?"), "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843");
        assert_eq!(
            sign(&[0xaa; 131], b"Test Using Larger Than Block-Size Key - Hash Key First"),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
    }

    #[test]
    fn the_signature_header_carries_the_time_and_depends_on_every_character() {
        let header = signature("whsec_abc", 1_700_000_000, "{\"event\":\"ping\"}");
        assert!(header.starts_with("t=1700000000,v1=") && header.len() == "t=1700000000,v1=".len() + 64);
        assert_ne!(header, signature("whsec_abd", 1_700_000_000, "{\"event\":\"ping\"}"), "another secret");
        assert_ne!(header, signature("whsec_abc", 1_700_000_001, "{\"event\":\"ping\"}"), "another time");
        assert_ne!(header, signature("whsec_abc", 1_700_000_000, "{\"event\":\"pong\"}"), "another body");
        // The receiver computes it the same way: secret, "time.body".
        let again = sign(b"whsec_abc", b"1700000000.{\"event\":\"ping\"}");
        assert_eq!(header, format!("t=1700000000,v1={again}"));
    }

    #[test]
    fn a_webhook_address_only_outside_and_only_https() {
        assert!(check_url("https://crm.example.com/hooks/mailrust").is_ok());
        for bad in ["http://crm.example.com/h", "https://127.0.0.1/h", "https://localhost/h", "https://10.0.0.5/h", "ftp://x.example/h", "crm.example.com", ""] {
            assert!(check_url(bad).is_err(), "{bad} accepted");
        }
    }

    #[test]
    fn the_retry_schedule_grows_and_ends() {
        assert!(BACKOFF.windows(2).all(|pair| pair[0] < pair[1]));
        // The schedule knows no sixth failure: the message is dropped.
        assert!(BACKOFF.get(5).is_none() && BACKOFF.get(4).is_some());
    }
}
