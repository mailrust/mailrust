// SPDX-License-Identifier: LicenseRef-mailrust-EE
//! Payments through Polar (polar.sh), only on mailrust.com.
//!
//! Polar is the merchant of record: it takes the card, the taxes and the
//! receipts. We learn only that an order was paid, and answer with a license
//! key: a fresh one for a new subscription, the next one for each paid renewal.
//!
//! Products live in Polar and are found by their metadata (`mailrust_plan`,
//! `mailrust_interval`, `mailrust_boxes`), so prices change in Polar without a
//! release. The access token and the webhook secret are handed over by systemd
//! (`LoadCredential=polar-token:…`, `polar-webhook:…`) or named by
//! `MAILRUST_POLAR_TOKEN` / `MAILRUST_POLAR_WEBHOOK` (paths to files).
//!
//! Hosting partners pay by use: their product (`mailrust_plan` = `hosting`) has a
//! metered price on the meter that sums `HOSTING_EVENT` events. A partner's installation
//! reports how many mailboxes its license counts; we keep the peak of the subscription's
//! current period and send Polar only what the peak grew by, so the period's bill is its
//! highest day. Polar charges the card at the end of the period, and that paid order
//! renews the partner's key.

use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, Result};
use base64::Engine;
use serde_json::{Value, json};

const API: &str = "https://api.polar.sh/v1";
const VERSION: &str = "2026-10";
const AGENT: &str = "mailrust (+https://mailrust.com)";

/// How far a webhook timestamp may be from our clock.
const WEBHOOK_SKEW: i64 = 300;

/// How long the product list is kept before asking Polar again.
const PRODUCTS_SECONDS: i64 = 3600;

/// The plan of hosting partners, billed by use.
pub const HOSTING: &str = "hosting";

/// The event a partner's usage goes to Polar as, and its number: the hosting meter
/// sums `HOSTING_PROPERTY` of these events.
pub const HOSTING_EVENT: &str = "mailrust_hosting";
pub const HOSTING_PROPERTY: &str = "mailboxes";

fn secret(env: &str, credential: &str) -> Option<String> {
    let path = std::env::var(env)
        .ok()
        .filter(|path| !path.trim().is_empty())
        .or_else(|| std::env::var("CREDENTIALS_DIRECTORY").ok().map(|dir| format!("{dir}/{credential}")))?;
    std::fs::read_to_string(path.trim()).ok().map(|text| text.trim().to_string()).filter(|text| !text.is_empty())
}

fn token() -> Option<String> {
    secret("MAILRUST_POLAR_TOKEN", "polar-token")
}

fn webhook_secret() -> Option<String> {
    secret("MAILRUST_POLAR_WEBHOOK", "polar-webhook")
}

/// Whether payments are connected here: the seller's installation with a Polar token.
pub fn on() -> bool {
    crate::license::vendor() && token().is_some()
}

/// The price of Business per mailbox a month, in cents, by ranges (graduated: each
/// range at its own rate). The one place the price is written: the site's slider counts
/// from it, and the Polar products are made to match it (`unit_based`, graduated tiers).
pub const TIERS: &[(Option<u32>, u32)] = &[(Some(10), 800), (Some(50), 600), (Some(200), 400), (None, 300)];
/// The fewest mailboxes one can buy.
pub const MIN_BOXES: u32 = 3;
/// The most the slider and the checkout take; more is a conversation.
pub const MAX_BOXES: u32 = 1000;
/// A year costs ten months: two months free.
pub const YEAR_MONTHS: u32 = 10;

/// What `boxes` mailboxes cost, in cents, for a month or a year.
pub fn price_cents(boxes: u32, interval: &str) -> u64 {
    let boxes = boxes.clamp(MIN_BOXES, MAX_BOXES);
    let mut left = boxes;
    let mut below = 0u32;
    let mut month = 0u64;
    for (bound, cents) in TIERS {
        let upto = bound.unwrap_or(u32::MAX);
        let here = left.min(upto.saturating_sub(below));
        month += u64::from(here) * u64::from(*cents);
        left -= here;
        below = upto;
        if left == 0 {
            break;
        }
    }
    if interval == "year" { month * u64::from(YEAR_MONTHS) } else { month }
}

/// The stops of the site's price slider: mailboxes one can pick.
pub const STEPS: &[u32] = &[3, 5, 10, 15, 20, 25, 30, 40, 50, 75, 100, 150, 200, 300, 500, 750, 1000];
/// Where the slider starts.
pub const START_BOXES: u32 = 10;

/// Dollars for the eye: `$1,190`, cents only when there are some.
pub fn dollars(cents: u64) -> String {
    let whole = (cents / 100).to_string();
    let mut grouped = String::new();
    for (index, digit) in whole.chars().enumerate() {
        if index > 0 && (whole.len() - index) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    if cents % 100 == 0 { format!("${grouped}") } else { format!("${grouped}.{:02}", cents % 100) }
}

/// The monthly rate of the mailbox after `boxes`: the range it falls into.
pub fn next_box_cents(boxes: u32) -> u64 {
    let after = boxes.saturating_add(1);
    TIERS
        .iter()
        .find(|(upto, _)| upto.is_none_or(|upto| after <= upto))
        .map_or(0, |(_, cents)| u64::from(*cents))
}

/// Every stop of the slider with its prices, counted here once: the page shows the
/// starting one, the script swaps in the others, and nothing is counted twice.
pub fn price_steps() -> Value {
    let steps: Vec<Value> = STEPS
        .iter()
        .map(|&boxes| {
            let month = price_cents(boxes, "month");
            json!({
                "boxes": boxes,
                "month": dollars(month),
                "year": dollars(price_cents(boxes, "year")),
                "year_full": dollars(month * 12),
                // What one more mailbox adds a month, and whether the rate drops right
                // after this stop (a tick on the slider's scale).
                "next": dollars(next_box_cents(boxes)),
                "edge": TIERS.iter().any(|(upto, _)| *upto == Some(boxes)),
            })
        })
        .collect();
    let start = STEPS.iter().position(|&boxes| boxes == START_BOXES).unwrap_or(0);
    // The ranges themselves too: a number typed by hand, between the stops, is counted
    // in the page by the same rule (and checked against `price_cents` in the tests).
    let tiers: Vec<Value> = TIERS.iter().map(|(upto, cents)| json!({ "upto": upto, "cents": cents })).collect();
    json!({ "steps": steps, "start": start, "last": STEPS.len() - 1, "min": MIN_BOXES, "max": MAX_BOXES,
            "tiers": tiers, "year_months": YEAR_MONTHS })
}

/// One product on sale: which plan, how often it bills, how many mailboxes.
#[derive(Debug, Clone, PartialEq)]
pub struct Product {
    pub id: String,
    pub plan: String,
    pub interval: String,
    /// Mailboxes; 0 means unlimited.
    pub boxes: u32,
    /// Sold per mailbox (`mailrust_boxes` = `per_box`): the buyer picks how many, and the
    /// order's `units` is the number of mailboxes.
    pub per_box: bool,
}

impl Product {
    /// The license term one payment buys, in days.
    pub fn days(&self) -> i64 {
        if self.interval == "year" { 365 } else { 31 }
    }
}

/// A product from Polar's answer; `None` for anything that is not ours.
pub fn product_of(item: &Value) -> Option<Product> {
    let meta = item.get("metadata")?;
    let text = |key: &str| meta.get(key).and_then(Value::as_str).map(str::to_string);
    let boxes = text("mailrust_boxes").unwrap_or_default();
    Some(Product {
        id: item.get("id")?.as_str()?.to_string(),
        plan: text("mailrust_plan")?,
        interval: text("mailrust_interval")?,
        boxes: boxes.parse().unwrap_or(0),
        per_box: boxes == "per_box",
    })
}

fn client() -> Result<reqwest::Client> {
    reqwest::Client::builder().timeout(Duration::from_secs(20)).user_agent(AGENT).build().context("cannot build the Polar client")
}

async fn call(method: reqwest::Method, path: &str, body: Option<Value>) -> Result<Value> {
    let token = token().context("no Polar token here")?;
    let mut request = client()?
        .request(method, format!("{API}{path}"))
        .bearer_auth(token)
        .header("Polar-Version", VERSION)
        .header("Content-Type", "application/json");
    if let Some(body) = body {
        request = request.body(serde_json::to_vec(&body)?);
    }
    let response = request.send().await.context("Polar did not answer")?;
    let status = response.status();
    let bytes = response.bytes().await.unwrap_or_default();
    anyhow::ensure!(status.is_success(), "Polar answered {status}: {}", String::from_utf8_lossy(&bytes[..bytes.len().min(300)]));
    Ok(serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

static PRODUCTS: Mutex<Option<(i64, Vec<Product>)>> = Mutex::new(None);

/// Our products on sale, from Polar, kept for an hour.
pub async fn products() -> Result<Vec<Product>> {
    let now = chrono::Utc::now().timestamp();
    if let Some((at, list)) = PRODUCTS.lock().ok().and_then(|cached| cached.clone())
        && now - at < PRODUCTS_SECONDS
    {
        return Ok(list);
    }
    let answer = call(reqwest::Method::GET, "/products/?is_archived=false&limit=100", None).await?;
    let list: Vec<Product> = answer.get("items").and_then(Value::as_array).map(|items| items.iter().filter_map(product_of).collect()).unwrap_or_default();
    if let Ok(mut cached) = PRODUCTS.lock() {
        *cached = Some((now, list.clone()));
    }
    Ok(list)
}

/// Whether a plan is on sale, from the kept product list, without waiting for Polar: a page
/// must not hang on it. A stale list is refreshed in the background for the next visitor.
pub fn on_sale(plan: &str) -> bool {
    if !on() {
        return false;
    }
    let now = chrono::Utc::now().timestamp();
    let kept = PRODUCTS.lock().ok().and_then(|cached| cached.clone());
    if kept.as_ref().is_none_or(|(at, _)| now - at >= PRODUCTS_SECONDS)
        && let Ok(runtime) = tokio::runtime::Handle::try_current()
    {
        runtime.spawn(async {
            if let Err(e) = products().await {
                tracing::warn!("polar: products not refreshed: {e:#}");
            }
        });
    }
    kept.is_some_and(|(_, list)| list.iter().any(|product| product.plan == plan))
}

/// A checkout for a plan and term; the address to send the buyer to. For a product sold
/// per mailbox `boxes` is how many (kept within the limits), for others it is ignored.
pub async fn checkout(plan: &str, interval: &str, boxes: u32, base: &str) -> Result<String> {
    let product = products()
        .await?
        .into_iter()
        .find(|product| product.plan == plan && product.interval == interval)
        .context("no such product on sale")?;
    let mut body = json!({
        "products": [product.id],
        "success_url": format!("{base}/account?said=bought"),
        "return_url": format!("{base}{}", if plan == HOSTING { "/hosting" } else { "/pricing" }),
    });
    if product.per_box {
        body["units"] = json!(boxes.clamp(MIN_BOXES, MAX_BOXES));
        body["min_units"] = json!(MIN_BOXES);
        body["max_units"] = json!(MAX_BOXES);
    }
    let answer = call(reqwest::Method::POST, "/checkouts/", Some(body)).await?;
    answer.get("url").and_then(Value::as_str).map(str::to_string).context("Polar gave no checkout address")
}

/// A link into Polar's own customer portal (cards, invoices, cancelling) for a customer.
pub async fn portal(customer_id: &str) -> Result<String> {
    let answer = call(reqwest::Method::POST, "/customer-sessions/", Some(json!({ "customer_id": customer_id }))).await?;
    answer.get("customer_portal_url").and_then(Value::as_str).map(str::to_string).context("Polar gave no portal address")
}

/// Checks a webhook by the Standard Webhooks rules: the signature is HMAC-SHA256 of
/// `id.timestamp.body` with the key after `whsec_`, and the header can carry several
/// `v1,<signature>` separated by spaces.
pub fn verify(secret: &str, id: &str, timestamp: &str, signatures: &str, body: &[u8], now: i64) -> bool {
    let Ok(at) = timestamp.trim().parse::<i64>() else { return false };
    if (now - at).abs() > WEBHOOK_SKEW || id.is_empty() {
        return false;
    }
    let raw = secret.trim().strip_prefix("whsec_").unwrap_or(secret.trim());
    // Polar's secret after the prefix is used as is (it is not base64 everywhere);
    // decode when it decodes.
    let key_bytes = base64::engine::general_purpose::STANDARD.decode(raw).unwrap_or_else(|_| raw.as_bytes().to_vec());
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &key_bytes);
    let mut signed = Vec::with_capacity(id.len() + timestamp.len() + body.len() + 2);
    signed.extend_from_slice(id.as_bytes());
    signed.push(b'.');
    signed.extend_from_slice(timestamp.trim().as_bytes());
    signed.push(b'.');
    signed.extend_from_slice(body);
    signatures.split_whitespace().filter_map(|one| one.strip_prefix("v1,")).any(|sig| {
        base64::engine::general_purpose::STANDARD.decode(sig).map(|sig| ring::hmac::verify(&key, &signed, &sig).is_ok()).unwrap_or(false)
    })
}

/// The webhook check with the secret of this installation.
pub fn verify_here(id: &str, timestamp: &str, signatures: &str, body: &[u8]) -> bool {
    webhook_secret().is_some_and(|secret| verify(&secret, id, timestamp, signatures, body, chrono::Utc::now().timestamp()))
}

/// A paid order, as much as a license needs.
#[derive(Debug, Clone, PartialEq)]
pub struct Paid {
    pub order: String,
    /// Why Polar made the order: `subscription_create`, `subscription_cycle`, … Empty
    /// for a start we record ourselves.
    pub reason: String,
    pub subscription: String,
    pub customer: String,
    pub name: String,
    pub email: String,
    pub product: Product,
}

/// A paid order from an `order.paid` event; `None` when it is not for one of our products.
pub fn paid_of(event: &Value) -> Option<Paid> {
    let data = event.get("data")?;
    let text = |value: Option<&Value>| value.and_then(Value::as_str).unwrap_or_default().trim().to_string();
    let mut product = data.get("product").and_then(product_of)?;
    if product.per_box {
        // Mailboxes are the units bought: the order's own, else the subscription's.
        let units = [data.get("units"), data.get("subscription").and_then(|s| s.get("units"))]
            .into_iter()
            .flatten()
            .find_map(Value::as_u64)?;
        product.boxes = u32::try_from(units).ok().filter(|units| *units > 0)?;
    }
    let customer = data.get("customer");
    let email = text(customer.and_then(|c| c.get("email")));
    let name = [text(customer.and_then(|c| c.get("name"))), text(data.get("billing_name"))]
        .into_iter()
        .find(|name| !name.is_empty())
        .unwrap_or_else(|| email.clone());
    Some(Paid {
        order: text(data.get("id")),
        reason: text(data.get("billing_reason")),
        subscription: text(data.get("subscription_id")),
        customer: [text(customer.and_then(|c| c.get("id"))), text(data.get("customer_id"))].into_iter().find(|id| !id.is_empty()).unwrap_or_default(),
        name,
        email,
        product,
    })
    .filter(|paid| !paid.order.is_empty() && !paid.email.is_empty())
}

/// A subscription that now pays for another number of mailboxes.
#[derive(Debug, Clone, PartialEq)]
pub struct Resized {
    pub subscription: String,
    pub customer: String,
    pub email: String,
    pub boxes: u32,
}

/// From a `subscription.updated` event: an active per-mailbox subscription and how many
/// mailboxes it pays for now. `None` for anything else (cancelled, not ours, no units).
pub fn resized_of(event: &Value) -> Option<Resized> {
    let data = event.get("data")?;
    let text = |value: Option<&Value>| value.and_then(Value::as_str).unwrap_or_default().trim().to_string();
    if !matches!(text(data.get("status")).as_str(), "active" | "trialing") {
        return None;
    }
    let product = data.get("product").and_then(product_of)?;
    if !product.per_box {
        return None;
    }
    let boxes = u32::try_from(data.get("units")?.as_u64()?).ok().filter(|units| *units > 0)?;
    let subscription = text(data.get("id"));
    let customer = data.get("customer");
    Some(Resized {
        customer: [text(customer.and_then(|c| c.get("id"))), text(data.get("customer_id"))].into_iter().find(|id| !id.is_empty()).unwrap_or_default(),
        email: text(customer.and_then(|c| c.get("email"))),
        subscription,
        boxes,
    })
    .filter(|change| !change.subscription.is_empty())
}

/// A hosting partner's subscription that just became active: the first key does not wait
/// for money (the partner pays at the end of the period, for what was used). `None` for
/// anything else.
pub fn started_of(event: &Value) -> Option<Paid> {
    let data = event.get("data")?;
    let text = |value: Option<&Value>| value.and_then(Value::as_str).unwrap_or_default().trim().to_string();
    if text(data.get("status")) != "active" {
        return None;
    }
    let product = data.get("product").and_then(product_of).filter(|product| product.plan == HOSTING)?;
    let subscription = text(data.get("id"));
    let customer = data.get("customer");
    let email = text(customer.and_then(|c| c.get("email")));
    let name = text(customer.and_then(|c| c.get("name")));
    Some(Paid {
        order: format!("start-{subscription}"),
        reason: String::new(),
        customer: [text(customer.and_then(|c| c.get("id"))), text(data.get("customer_id"))].into_iter().find(|id| !id.is_empty()).unwrap_or_default(),
        name: if name.is_empty() { email.clone() } else { name },
        email,
        subscription,
        product,
    })
    .filter(|paid| !paid.subscription.is_empty() && !paid.email.is_empty())
}

/// A subscription's current billing period: its customer, the start as Polar writes it,
/// and the end in seconds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Period {
    pub customer: String,
    pub start: String,
    pub end: i64,
}

/// The period from Polar's subscription object; `None` without both ends.
pub fn period_of(subscription: &Value) -> Option<Period> {
    let text = |key: &str| subscription.get(key).and_then(Value::as_str).unwrap_or_default().trim().to_string();
    let start = text("current_period_start");
    let end = chrono::DateTime::parse_from_rfc3339(&text("current_period_end")).ok()?.timestamp();
    (!start.is_empty()).then(|| Period { customer: text("customer_id"), start, end })
}

/// Asks Polar for a subscription's current period.
pub async fn period(subscription: &str) -> Result<Period> {
    let answer = call(reqwest::Method::GET, &format!("/subscriptions/{subscription}"), None).await?;
    period_of(&answer).context("Polar gave no current period for the subscription")
}

/// The hosting usage event: `mailboxes` more for the customer's current period.
/// `external_id` makes a repeat harmless: Polar skips an event it already has.
pub fn usage_event(customer: &str, external_id: &str, mailboxes: i64) -> Value {
    json!({ "events": [{
        "name": HOSTING_EVENT,
        "customer_id": customer,
        "external_id": external_id,
        "metadata": { HOSTING_PROPERTY: mailboxes },
    }]})
}

/// Sends usage to Polar's meter.
pub async fn ingest(customer: &str, external_id: &str, mailboxes: i64) -> Result<()> {
    call(reqwest::Method::POST, "/events/ingest", Some(usage_event(customer, external_id, mailboxes))).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hosting_subscription_starts_without_waiting_for_money() {
        let event = json!({"type": "subscription.active", "data": {
            "id": "sub_9", "status": "active", "customer_id": "cus_9",
            "customer": {"id": "cus_9", "email": "ops@host.test", "name": "Host Ltd"},
            "product": {"id": "prod_h", "metadata": {"mailrust_plan": "hosting", "mailrust_interval": "month", "mailrust_boxes": "metered"}}
        }});
        let started = started_of(&event).unwrap();
        assert_eq!((started.order.as_str(), started.subscription.as_str(), started.customer.as_str()), ("start-sub_9", "sub_9", "cus_9"));
        assert_eq!((started.product.plan.as_str(), started.product.boxes, started.product.days()), ("hosting", 0, 31));
        let mut other = event.clone();
        other["data"]["product"]["metadata"]["mailrust_plan"] = json!("business");
        assert_eq!(started_of(&other), None, "only the hosting plan starts this way");
        let mut waiting = event.clone();
        waiting["data"]["status"] = json!("incomplete");
        assert_eq!(started_of(&waiting), None, "not before it is active");
    }

    #[test]
    fn the_period_and_the_usage_event_have_polar_shapes() {
        let period = period_of(&json!({"customer_id": "cus_9", "current_period_start": "2026-12-14T10:00:00Z",
                                       "current_period_end": "2027-01-14T10:00:00Z"})).unwrap();
        assert_eq!(period.customer, "cus_9");
        assert_eq!(period.start, "2026-12-14T10:00:00Z");
        assert_eq!(period.end, 1_799_920_800);
        assert_eq!(period_of(&json!({"current_period_start": "2026-12-14T10:00:00Z"})), None);
        let event = usage_event("cus_9", "sub_9:2026-12-14:12", 5);
        assert_eq!(event["events"][0]["name"], "mailrust_hosting");
        assert_eq!(event["events"][0]["customer_id"], "cus_9");
        assert_eq!(event["events"][0]["external_id"], "sub_9:2026-12-14:12");
        assert_eq!(event["events"][0]["metadata"]["mailboxes"], 5);
    }

    #[test]
    fn a_subscription_with_other_units_is_a_resize_only_while_active() {
        let event = |status: &str, units: Value| json!({"type": "subscription.updated", "data": {"id": "sub_1", "status": status, "units": units,
            "customer": {"id": "cus_1", "email": "a@b.test"},
            "product": {"id": "p", "metadata": {"mailrust_plan": "business", "mailrust_interval": "year", "mailrust_boxes": "per_box"}}}});
        assert_eq!(resized_of(&event("active", json!(30))).map(|c| (c.subscription, c.boxes)), Some(("sub_1".into(), 30)));
        assert_eq!(resized_of(&event("canceled", json!(30))), None);
        assert_eq!(resized_of(&event("active", json!(0))), None);
        assert_eq!(resized_of(&event("active", Value::Null)), None);
    }


    #[test]
    fn the_price_grows_by_ranges_and_a_year_is_ten_months() {
        assert_eq!(price_cents(3, "month"), 2400, "the least one can buy");
        assert_eq!(price_cents(1, "month"), 2400, "below the least counts as the least");
        assert_eq!(price_cents(10, "month"), 8000);
        assert_eq!(price_cents(11, "month"), 8600, "the eleventh is at the second rate, and costs more than ten");
        assert_eq!(price_cents(50, "month"), 32000);
        assert_eq!(price_cents(200, "month"), 92000);
        assert_eq!(price_cents(1000, "month"), 332000);
        assert_eq!(price_cents(50, "year"), 320000);
        assert!((MIN_BOXES..MAX_BOXES).all(|boxes| price_cents(boxes + 1, "month") > price_cents(boxes, "month")),
                "one more mailbox never makes the bill smaller");
        assert!((MIN_BOXES..MAX_BOXES).all(|boxes| price_cents(boxes + 1, "month") - price_cents(boxes, "month") == next_box_cents(boxes)),
                "the \"one more mailbox\" line says what it really adds");
        let edges: Vec<u64> = price_steps()["steps"].as_array().unwrap().iter()
            .filter(|step| step["edge"] == true).filter_map(|step| step["boxes"].as_u64()).collect();
        assert_eq!(edges, vec![10, 50, 200], "every range edge is a stop of the slider, so its tick has a place");
        assert_eq!(price_cents(5000, "month"), price_cents(MAX_BOXES, "month"));
        assert_eq!((dollars(4000), dollars(1_190_000), dollars(1250)), ("$40".into(), "$11,900".into(), "$12.50".into()));
        let steps = price_steps();
        let start = &steps["steps"][steps["start"].as_u64().unwrap() as usize];
        assert_eq!((start["boxes"].as_u64(), start["month"].as_str(), start["year"].as_str()), (Some(10), Some("$80"), Some("$800")));
        assert!(STEPS.iter().all(|boxes| (MIN_BOXES..=MAX_BOXES).contains(boxes)), "every stop can be bought");
    }

    #[test]
    fn a_per_box_order_licenses_as_many_mailboxes_as_were_bought() {
        let event = json!({"type": "order.paid", "data": {"id": "ord_7", "units": 23, "subscription_id": "sub_7",
            "customer": {"id": "cus_7", "email": "a@b.test"},
            "product": {"id": "prod_b", "metadata": {"mailrust_plan": "business", "mailrust_interval": "month", "mailrust_boxes": "per_box"}}}});
        let paid = paid_of(&event).unwrap();
        assert_eq!((paid.product.boxes, paid.product.per_box, paid.product.days()), (23, true, 31));
        let renewal = json!({"type": "order.paid", "data": {"id": "ord_8", "subscription": {"units": 40},
            "customer": {"email": "a@b.test"},
            "product": {"id": "prod_b", "metadata": {"mailrust_plan": "business", "mailrust_interval": "month", "mailrust_boxes": "per_box"}}}});
        assert_eq!(paid_of(&renewal).unwrap().product.boxes, 40, "a renewal names the units on the subscription");
        let none = json!({"type": "order.paid", "data": {"id": "ord_9", "customer": {"email": "a@b.test"},
            "product": {"id": "prod_b", "metadata": {"mailrust_plan": "business", "mailrust_interval": "month", "mailrust_boxes": "per_box"}}}});
        assert_eq!(paid_of(&none), None, "no units, no license: never an unlimited one by mistake");
    }

    #[test]
    fn webhook_signature_is_checked_like_standard_webhooks() {
        let secret = format!("whsec_{}", base64::engine::general_purpose::STANDARD.encode(b"0123456789abcdef0123456789abcdef"));
        let raw = base64::engine::general_purpose::STANDARD.decode(secret.trim_start_matches("whsec_")).unwrap();
        let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &raw);
        let body = br#"{"type":"order.paid"}"#;
        let sig = base64::engine::general_purpose::STANDARD.encode(ring::hmac::sign(&key, b"msg_1.1000.{\"type\":\"order.paid\"}").as_ref());
        assert!(verify(&secret, "msg_1", "1000", &format!("v1,{sig}"), body, 1000));
        assert!(verify(&secret, "msg_1", "1000", &format!("v1,AAAA v1,{sig}"), body, 1100), "any of several signatures");
        assert!(!verify(&secret, "msg_1", "1000", &format!("v1,{sig}"), b"{}", 1000), "another body");
        assert!(!verify(&secret, "msg_2", "1000", &format!("v1,{sig}"), body, 1000), "another id");
        assert!(!verify(&secret, "msg_1", "1000", &format!("v1,{sig}"), body, 1000 + WEBHOOK_SKEW + 1), "too old");
        assert!(!verify(&secret, "msg_1", "1000", "", body, 1000));
    }

    #[test]
    fn a_paid_order_names_the_product_and_the_customer() {
        let event = json!({"type": "order.paid", "data": {
            "id": "ord_1", "subscription_id": "sub_1", "customer_id": "cus_1", "billing_name": "Acme Ltd",
            "customer": {"id": "cus_1", "email": "jane@acme.test", "name": ""},
            "product": {"id": "prod_1", "metadata": {"mailrust_plan": "team", "mailrust_interval": "year", "mailrust_boxes": "10"}}
        }});
        let paid = paid_of(&event).unwrap();
        assert_eq!((paid.order.as_str(), paid.subscription.as_str(), paid.customer.as_str()), ("ord_1", "sub_1", "cus_1"));
        assert_eq!((paid.name.as_str(), paid.email.as_str()), ("Acme Ltd", "jane@acme.test"));
        assert_eq!(paid.reason, "");
        assert_eq!((paid.product.plan.as_str(), paid.product.boxes, paid.product.days()), ("team", 10, 365));
        let foreign = json!({"type": "order.paid", "data": {"id": "ord_2", "customer": {"email": "x@y.test"}, "product": {"id": "p", "metadata": {}}}});
        assert_eq!(paid_of(&foreign), None, "not our product");
    }
}
