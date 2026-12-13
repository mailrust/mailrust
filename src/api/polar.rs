// SPDX-License-Identifier: LicenseRef-mailrust-EE
//! Buying through Polar on mailrust.com (see `crate::polar`).
//!
//! - `/buy?plan=business&interval=year&boxes=20`: a Polar checkout for that product, then
//!   back to `/account`, where the key is waiting.
//! - `/polar/webhook`: Polar says an order is paid; we sign a license, record
//!   it and email the key. A repeated webhook issues nothing new.
//! - `/license/next`: a customer's installation shows its current key and gets the
//!   next one of the same subscription, if it is already paid. That is how a
//!   monthly subscription keeps working without pasting a key every month.
//! - `/account/billing`: Polar's own portal for the signed-in customer.
//!
//! Everywhere else (customers' installations, no Polar token) these are 404.

use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum_extra::extract::CookieJar;
use serde::Deserialize;

use super::AppState;

#[derive(Debug, Deserialize, Default)]
pub struct BuyQuery {
    #[serde(default)]
    pub plan: String,
    #[serde(default)]
    pub interval: String,
    /// Mailboxes, for a product sold per mailbox.
    #[serde(default)]
    pub boxes: Option<u32>,
}

pub async fn buy(Query(query): Query<BuyQuery>) -> Response {
    if !crate::polar::on() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let interval = if query.interval == "month" { "month" } else { "year" };
    let boxes = query.boxes.unwrap_or(crate::polar::MIN_BOXES);
    match crate::polar::checkout(query.plan.trim(), interval, boxes, &crate::site::base()).await {
        Ok(url) => Redirect::to(&url).into_response(),
        Err(e) => {
            tracing::warn!("polar: no checkout for {} / {interval}: {e:#}", query.plan);
            Redirect::to("/pricing").into_response()
        }
    }
}

pub async fn webhook(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    if !crate::polar::on() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let header = |name: &str| headers.get(name).and_then(|value| value.to_str().ok()).unwrap_or_default().to_string();
    if !crate::polar::verify_here(&header("webhook-id"), &header("webhook-timestamp"), &header("webhook-signature"), &body) {
        tracing::warn!("polar: a webhook with a wrong signature");
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let Ok(event) = serde_json::from_slice::<serde_json::Value>(&body) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let kind = event.get("type").and_then(|kind| kind.as_str()).unwrap_or_default().to_string();
    if kind == "subscription.updated" {
        return match resize(&state, &event, &header("webhook-id")).await {
            Ok(_) => StatusCode::OK.into_response(),
            Err(e) => {
                tracing::warn!("polar: mailboxes of a subscription not changed: {e:#}");
                StatusCode::INTERNAL_SERVER_ERROR.into_response()
            }
        };
    }
    if kind != "order.paid" {
        tracing::info!("polar: {kind}");
        return StatusCode::ACCEPTED.into_response();
    }
    let Some(paid) = crate::polar::paid_of(&event) else {
        tracing::info!("polar: a paid order not for a mailrust product");
        return StatusCode::ACCEPTED.into_response();
    };
    match issue(&state, &paid).await {
        Ok(true) => StatusCode::OK.into_response(),
        Ok(false) => StatusCode::OK.into_response(),
        Err(e) => {
            // Polar retries until it hears 2xx: the license is issued on a later try.
            tracing::warn!("polar: license for order {} not issued: {e:#}", paid.order);
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// A license for a paid order: from today for a new subscription, from the day
/// after the previous one for a renewal. `false`: this order already has one.
/// A customer changed how many mailboxes a subscription pays for (in Polar's portal or
/// by us): a key for the new number at once, to the same last day. Polar settles the
/// money itself (proration); the key does not wait for the next invoice.
async fn resize(state: &AppState, event: &serde_json::Value, delivery: &str) -> anyhow::Result<bool> {
    let Some(change) = crate::polar::resized_of(event) else { return Ok(false) };
    let Some(last) = state.store.last_of_subscription(&change.subscription)? else { return Ok(false) };
    let today = chrono::Utc::now().date_naive();
    let Ok(until) = chrono::NaiveDate::parse_from_str(&last.until, "%Y-%m-%d") else { return Ok(false) };
    if last.boxes == change.boxes || until < today || delivery.is_empty() {
        return Ok(false);
    }
    let paid = crate::polar::Paid {
        order: format!("resize-{delivery}"),
        subscription: change.subscription.clone(),
        customer: change.customer.clone(),
        name: if last.name.is_empty() { change.email.clone() } else { last.name.clone() },
        email: if change.email.is_empty() { last.email.clone() } else { change.email.clone() },
        product: crate::polar::Product { id: String::new(), plan: "business".into(), interval: String::new(), boxes: change.boxes, per_box: true },
    };
    let days = (until - today).num_days() + 1;
    let note = format!("Polar · {} → {} mailboxes", last.boxes, change.boxes);
    issue_for(state, &paid, today, days, &note, &last.id).await
}

async fn issue(state: &AppState, paid: &crate::polar::Paid) -> anyhow::Result<bool> {
    let today = chrono::Utc::now().date_naive();
    let previous = state.store.last_of_subscription(&paid.subscription)?;
    let start = previous
        .as_ref()
        .and_then(|old| chrono::NaiveDate::parse_from_str(&old.until, "%Y-%m-%d").ok())
        .map(|until| crate::license::renewal_start(until, today))
        .unwrap_or(today);
    let note = format!("Polar · {} · {}", paid.product.plan, paid.product.interval);
    let renews = previous.as_ref().map(|old| old.id.clone()).unwrap_or_default();
    issue_for(state, paid, start, paid.product.days(), &note, &renews).await
}

/// Signs, records and emails one key for a paid order: from `start` for `days` days.
async fn issue_for(state: &AppState, paid: &crate::polar::Paid, start: chrono::NaiveDate, days: i64, note: &str, renews: &str) -> anyhow::Result<bool> {
    let to = format!("{} <{}>", paid.name, paid.email);
    let mut license = crate::license::starting(&to, paid.product.boxes, start, days);
    // What the site sells leaves out the tools for writing to strangers; see `License::off`.
    license.off = vec![crate::license::COLD.to_string()];
    let key = crate::license::sign(&license)?;
    let fresh = state.store.record_polar(
        &crate::store::licenses::NewIssued {
            license: &license,
            name: &paid.name,
            email: &paid.email,
            key: &key,
            note,
            source: "polar",
            order_ref: &paid.order,
            renews,
            created_by: None,
        },
        &paid.order,
        &paid.subscription,
        &paid.customer,
    )?;
    if !fresh {
        return Ok(false);
    }
    crate::audit::note(&state.store, None, "license_issued", &license.id, &format!("polar {} · {} · {}", paid.order, license.to, license.until));
    tracing::info!("polar: order {} paid, license {} until {}", paid.order, license.id, license.until);
    // The key is recorded and the customer finds it in the account; a failed email
    // must not make Polar pay twice.
    match super::licenses::vendor_sender(state) {
        Some(sender) => {
            let until = license.until.to_string();
            if let Err(why) = super::licenses::send(state, &sender, &license.id, &paid.name, &paid.email, &key, &license.boxes, &until).await {
                tracing::warn!("polar: key {} not emailed: {why}", license.id);
            }
        }
        None => tracing::warn!("polar: key {} not emailed: no MAILRUST_LICENSE_FROM mailbox", license.id),
    }
    Ok(true)
}

#[derive(Debug, Deserialize, Default)]
pub struct NextForm {
    #[serde(default)]
    pub key: String,
}

/// The next key of a paid subscription, for the one who shows the current key.
/// 204: nothing newer yet (renewal not paid, or a key bought by invoice).
pub async fn next(State(state): State<AppState>, axum::Form(form): axum::Form<NextForm>) -> Response {
    if !crate::license::vendor() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let key: String = form.key.chars().filter(|c| !c.is_whitespace()).collect();
    let Ok(current) = crate::license::read(&key) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    // The whole key must be the one we issued, not only its number.
    match state.store.issued_license(&current.id) {
        Ok(Some(issued)) if issued.key == key => {}
        _ => return StatusCode::NO_CONTENT.into_response(),
    }
    match state.store.next_license(&current.id) {
        Ok(Some(next)) => (StatusCode::OK, [("content-type", "text/plain; charset=utf-8")], next.key).into_response(),
        Ok(None) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => {
            tracing::warn!("license next: {e:#}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Polar's customer portal for the customer signed in to `/account`.
pub async fn billing(State(state): State<AppState>, jar: CookieJar) -> Response {
    if !crate::polar::on() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Some(email) = super::account::signed_in(&state, &jar) else {
        return Redirect::to("/account").into_response();
    };
    let Ok(Some(customer)) = state.store.polar_customer_of(&email) else {
        return Redirect::to("/account?said=nobilling").into_response();
    };
    match crate::polar::portal(&customer).await {
        Ok(url) => Redirect::to(&url).into_response(),
        Err(e) => {
            tracing::warn!("polar: no portal: {e:#}");
            Redirect::to("/account?said=busy").into_response()
        }
    }
}
