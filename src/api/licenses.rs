// SPDX-License-Identifier: LicenseRef-mailrust-EE
//! Vendor licenses: `/licenses`, only on mailrust.com.
//!
//! To whom issued, how many mailboxes, until when, whether it reached the customer. Issue
//! (by hand: to a hosting provider for a pilot, to a client by invoice), send by email again,
//! renew for a year. Licenses issued by payment will land here too.
//!
//! The screen exists only for the vendor (`license::vendor()`: the site and license
//! signing) and only for the administrator; everyone else gets "no such page".

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum_extra::extract::CookieJar;
use serde::Deserialize;

use super::{AppState, LangQuery, current_user, page_context, render_error, resolve_locale};
use crate::store::models::Role;

/// How many days before the end already count as "ending soon".
const ENDING_DAYS: i64 = 30;

#[derive(Debug, Deserialize, Default)]
pub struct LicensesQuery {
    #[serde(default)]
    pub lang: Option<String>,
    #[serde(default)]
    pub saved: Option<String>,
    #[serde(default)]
    pub failed: Option<String>,
    /// Just issued: its row is highlighted.
    #[serde(default)]
    pub fresh: Option<String>,
}

fn allowed(state: &AppState, jar: &CookieJar) -> Option<crate::store::users::User> {
    let user = current_user(state, jar)?;
    (user.role == Role::Admin && crate::license::vendor()).then_some(user)
}

pub async fn page(State(state): State<AppState>, jar: CookieJar, headers: HeaderMap, Query(query): Query<LicensesQuery>) -> Response {
    let Some(user) = allowed(&state, &jar) else {
        return match current_user(&state, &jar) {
            None => Redirect::to("/login").into_response(),
            Some(_) => StatusCode::NOT_FOUND.into_response(),
        };
    };
    let locale = resolve_locale(&jar, &headers, &LangQuery { lang: query.lang.clone() });
    let ctx = page_context(locale, &jar);
    match build(&state, &user, &ctx, &query) {
        Ok(html) => Html(html).into_response(),
        Err(e) => render_error(e),
    }
}

fn build(state: &AppState, user: &crate::store::users::User, ctx: &super::PageContext, query: &LicensesQuery) -> anyhow::Result<String> {
    let word = |key: &str| ctx.dict.get(key).cloned().unwrap_or_else(|| key.to_string());
    let today = chrono::Utc::now().date_naive();
    let day = |raw: &str| {
        chrono::NaiveDate::parse_from_str(raw, "%Y-%m-%d")
            .ok()
            .and_then(|date| date.and_hms_opt(12, 0, 0))
            .map(|at| crate::when::date_short(at.and_utc().timestamp(), &ctx.dict))
            .unwrap_or_else(|| raw.to_string())
    };
    let issued = state.store.issued_licenses()?;
    let (mut active, mut ending, mut ended) = (0, 0, 0);
    let rows: Vec<minijinja::Value> = issued
        .iter()
        .map(|license| {
            let until = chrono::NaiveDate::parse_from_str(&license.until, "%Y-%m-%d").unwrap_or(today);
            let left = (until - today).num_days();
            let status = if left < 0 {
                ended += 1;
                "ended"
            } else if left < ENDING_DAYS {
                ending += 1;
                "ending"
            } else {
                active += 1;
                "active"
            };
            minijinja::context! {
                id => license.id.clone(),
                name => license.name.clone(),
                email => license.email.clone(),
                boxes => if license.boxes == 0 { word("license_unlimited") } else { license.boxes.to_string() },
                starts => day(&license.starts),
                until => day(&license.until),
                status => status,
                status_word => word(&format!("licenses_status_{status}")),
                key => license.key.clone(),
                note => license.note.clone(),
                source => word(&format!("licenses_source_{}", license.source)),
                renews => license.renews.clone(),
                sent => license.sent_at.map(|at| crate::when::brief(at, &ctx.dict)).unwrap_or_default(),
                created => crate::when::brief(license.created_at, &ctx.dict),
                fresh => query.fresh.as_deref() == Some(license.id.as_str()),
            }
        })
        .collect();
    let template = state.templates.get_template("licenses.html")?;
    Ok(template.render(minijinja::context! {
        t => ctx.dict.clone(),
        locale => ctx.locale,
        locales => ctx.locales.clone(),
        asset_version => super::asset_version(),
        look => ctx.look,
        shell => super::shell::build(state, user, ctx, "licenses"),
        rows => rows,
        active => active,
        ending => ending,
        ended => ended,
        sender => sender(state, user).map(|account| account.email).unwrap_or_default(),
        saved => query.saved.clone().unwrap_or_default(),
        failed => query.failed.clone().unwrap_or_default(),
    })?)
}

/// The mailbox license emails go out from: `MAILRUST_LICENSE_FROM` or
/// the administrator's first mailbox.
fn sender(state: &AppState, user: &crate::store::users::User) -> Option<crate::store::users::Account> {
    let wanted = std::env::var("MAILRUST_LICENSE_FROM").unwrap_or_default().trim().to_lowercase();
    let boxes = state.store.list_accounts(user.id).ok()?;
    match wanted.as_str() {
        "" => boxes.into_iter().next(),
        address => boxes.into_iter().find(|account| account.email.to_lowercase() == address),
    }
}

/// The sender of emails to customers when it is the site sending, not a person
/// (an account sign-in link): the owner of the `MAILRUST_LICENSE_FROM` mailbox.
pub(super) fn vendor_sender(state: &AppState) -> Option<crate::store::users::User> {
    let wanted = std::env::var("MAILRUST_LICENSE_FROM").unwrap_or_default().trim().to_lowercase();
    if wanted.is_empty() {
        return None;
    }
    let account = state.store.every_account().ok()?.into_iter().find(|account| account.email.to_lowercase() == wanted)?;
    state.store.list_users().ok()?.into_iter().find(|user| user.id == account.user_id)
}

/// An email to a customer on the vendor's behalf, the same way as an email from the editor.
pub(super) async fn mail(state: &AppState, user: &crate::store::users::User, to: &str, subject: &str, text: String) -> Result<(), &'static str> {
    let Some(account) = sender(state, user) else {
        return Err("licenses_no_sender");
    };
    let form = crate::api::compose::SendForm {
        account_id: account.id,
        to: to.trim().to_string(),
        subject: subject.to_string(),
        text,
        ..Default::default()
    };
    crate::api::compose::deliver_for_agent(state, user, &form).await.map(|_| ()).map_err(|e| {
        tracing::warn!("email to the customer not sent: {e:#}");
        "licenses_send_failed"
    })
}

#[derive(Debug, Deserialize, Default)]
pub struct LicenseForm {
    #[serde(default)]
    pub action: String,
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub email: String,
    /// Mailboxes; 0 means unlimited.
    #[serde(default, deserialize_with = "super::or_zero")]
    pub boxes: i64,
    #[serde(default, deserialize_with = "super::or_zero")]
    pub days: i64,
    #[serde(default)]
    pub note: String,
    /// Send it to the customer by email.
    #[serde(default)]
    pub send: Option<String>,
}

pub async fn act(State(state): State<AppState>, jar: CookieJar, axum::Form(form): axum::Form<LicenseForm>) -> Response {
    let Some(user) = allowed(&state, &jar) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let back = |key: &str, ok: bool, fresh: &str| {
        let mut to = format!("/licenses?{}={key}", if ok { "saved" } else { "failed" });
        if !fresh.is_empty() {
            to.push_str(&format!("&fresh={}", super::urlencode(fresh)));
        }
        Redirect::to(&to).into_response()
    };
    match form.action.as_str() {
        "issue" => {
            let name = form.name.trim();
            let email = form.email.trim();
            if name.is_empty() || name.chars().count() > 200 {
                return back("licenses_need_name", false, "");
            }
            if !email.is_empty() && matches!(crate::verify::shape(email), crate::verify::Verdict::Shape) {
                return back("licenses_bad_email", false, "");
            }
            if !(1..=3660).contains(&form.days) || !(0..=1_000_000).contains(&form.boxes) {
                return back("licenses_bad_terms", false, "");
            }
            let to = if email.is_empty() { name.to_string() } else { format!("{name} <{email}>") };
            let license = crate::license::fresh(&to, form.boxes as u32, form.days);
            match issue(&state, &user, &license, name, email, form.note.trim(), "", form.send.is_some()).await {
                Ok(sent) => back(if sent { "licenses_issued_sent" } else { "licenses_issued" }, true, &license.id),
                Err(key) => back(key, false, ""),
            }
        }
        "renew" => {
            let Ok(Some(old)) = state.store.issued_license(form.id.trim()) else {
                return back("licenses_gone", false, "");
            };
            let today = chrono::Utc::now().date_naive();
            let until = chrono::NaiveDate::parse_from_str(&old.until, "%Y-%m-%d").unwrap_or(today);
            let to = if old.email.is_empty() { old.name.clone() } else { format!("{} <{}>", old.name, old.email) };
            let license = crate::license::starting(&to, old.boxes, crate::license::renewal_start(until, today), 365);
            match issue(&state, &user, &license, &old.name, &old.email, &old.note, &old.id, form.send.is_some()).await {
                Ok(sent) => back(if sent { "licenses_renewed_sent" } else { "licenses_renewed" }, true, &license.id),
                Err(key) => back(key, false, ""),
            }
        }
        "send" => {
            let Ok(Some(issued)) = state.store.issued_license(form.id.trim()) else {
                return back("licenses_gone", false, "");
            };
            match send(&state, &user, &issued.id, &issued.name, &issued.email, &issued.key, &issued.boxes, &issued.until).await {
                Ok(()) => back("licenses_sent", true, &issued.id),
                Err(key) => back(key, false, &issued.id),
            }
        }
        _ => back("licenses_gone", false, ""),
    }
}

/// Issue: sign, record, log, and email it if asked. `true` means it was sent.
#[allow(clippy::too_many_arguments)]
async fn issue(
    state: &AppState,
    user: &crate::store::users::User,
    license: &crate::license::License,
    name: &str,
    email: &str,
    note: &str,
    renews: &str,
    mail: bool,
) -> Result<bool, &'static str> {
    let key = crate::license::sign(license).map_err(|e| {
        tracing::warn!("license not signed: {e:#}");
        "licenses_no_seal"
    })?;
    state
        .store
        .record_issued(&crate::store::licenses::NewIssued {
            license,
            name,
            email,
            key: &key,
            note,
            source: "manual",
            order_ref: "",
            renews,
            created_by: Some(user.id),
        })
        .map_err(|e| {
            tracing::warn!("license not saved: {e:#}");
            "admin_keep_failed"
        })?;
    crate::audit::note(&state.store, Some(user), "license_issued", &license.id, &format!("{} · {} · {}", license.to, license.boxes, license.until));
    if !mail || email.is_empty() {
        return Ok(false);
    }
    let until = license.until.to_string();
    send(state, user, &license.id, name, email, &key, &license.boxes, &until).await.map(|()| true)
}

/// How long a trial key lasts.
const TRIAL_DAYS: i64 = 14;

/// Trial key requests per visitor per hour: the form must not become a way to fill
/// other people's mailboxes.
const TRIALS_PER_VISITOR: u32 = 5;
/// Letters to one address an hour: the form must not flood someone else's inbox.
const TRIALS_PER_ADDRESS: u32 = 1;
/// Letters from the form an hour in all: a cap on what a crowd of visitors can make us send.
const TRIALS_PER_HOUR: u32 = 30;

static TRIAL_ASKS: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<String, (i64, u32)>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

fn trial_allowed(visitor: &str, email: &str) -> bool {
    let hour = chrono::Utc::now().timestamp() / 3600;
    let Ok(mut asks) = TRIAL_ASKS.lock() else { return false };
    asks.retain(|_, (at, _)| *at == hour);
    let limits = [
        (format!("ip:{visitor}"), TRIALS_PER_VISITOR),
        (format!("to:{email}"), TRIALS_PER_ADDRESS),
        ("all".to_string(), TRIALS_PER_HOUR),
    ];
    if limits.iter().any(|(name, most)| asks.get(name).is_some_and(|(_, n)| n >= most)) {
        return false;
    }
    for (name, _) in limits {
        asks.entry(name).or_insert((hour, 0)).1 += 1;
    }
    true
}

#[derive(Debug, Deserialize, Default)]
pub struct TrialForm {
    #[serde(default)]
    pub email: String,
}

/// `POST /trial/key` on mailrust.com: a 14-day Business key by email. One per address:
/// asking again sends the same key again. The answer is the same whatever happened,
/// so the form cannot tell whether an address already tried. The key leaves out the
/// cold module, as everything the site sells.
pub async fn trial_key(State(state): State<AppState>, headers: HeaderMap, axum::Form(form): axum::Form<TrialForm>) -> Response {
    if !crate::license::vendor() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let email = form.email.trim().to_lowercase();
    if !matches!(crate::verify::shape(&email), crate::verify::Verdict::Good) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    if !trial_allowed(&super::client_ip(&headers), &email) {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    }
    let Some(sender) = vendor_sender(&state) else {
        tracing::warn!("trial: no MAILRUST_LICENSE_FROM mailbox");
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let earlier = state.store.licenses_of(&email).ok().unwrap_or_default().into_iter().find(|issued| issued.source == "trial");
    let (id, key, until) = match earlier {
        Some(issued) => (issued.id, issued.key, issued.until),
        None => {
            let mut license = crate::license::fresh(&email, 0, TRIAL_DAYS);
            license.off = vec![crate::license::COLD.to_string()];
            let Ok(key) = crate::license::sign(&license) else {
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            };
            let recorded = state.store.record_issued(&crate::store::licenses::NewIssued {
                license: &license,
                name: &email,
                email: &email,
                key: &key,
                note: "trial",
                source: "trial",
                order_ref: "",
                renews: "",
                created_by: None,
            });
            if let Err(e) = recorded {
                tracing::warn!("trial: not recorded: {e:#}");
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
            crate::audit::note(&state.store, None, "license_issued", &license.id, &format!("trial · {email}"));
            (license.id.clone(), key, license.until.to_string())
        }
    };
    let text = format!(
        "Hello,\n\n\
         Here is your mailrust Business trial key, valid for {TRIAL_DAYS} days:\n\n\
         {key}\n\n\
         License: {id}\n\
         Valid until: {until}\n\n\
         Open Admin, then License in your mailrust, paste the key and choose Install key. \
         Or run on the server:\n\n\
         sudo -u mailrust mailrust license set '{key}'\n\n\
         When you are ready to keep Business: https://mailrust.com/pricing\n\
         Questions? Just reply to this email.\n\n\
         mailrust\n"
    );
    match mail(&state, &sender, &email, "Your mailrust Business trial key", text).await {
        Ok(()) => {
            state.store.mark_license_sent(&id).ok();
            StatusCode::ACCEPTED.into_response()
        }
        Err(why) => {
            tracing::warn!("trial: key {id} not emailed: {why}");
            StatusCode::SERVICE_UNAVAILABLE.into_response()
        }
    }
}

/// The email to the customer: the key and how to install it. In English: customers
/// are all over the world.
#[allow(clippy::too_many_arguments)]
pub(super) async fn send(
    state: &AppState,
    user: &crate::store::users::User,
    id: &str,
    name: &str,
    email: &str,
    key: &str,
    boxes: &u32,
    until: &str,
) -> Result<(), &'static str> {
    if email.trim().is_empty() {
        return Err("licenses_no_email");
    }
    // A hosting partner's key is told apart by the key itself, so every way a key is
    // sent (payment, the account page) writes the partner's letter.
    let partner = crate::license::read(key).is_ok_and(|license| license.plan == crate::polar::HOSTING);
    let (subject, text) = letter(name, id, key, *boxes, until, partner);
    mail(state, user, email, &subject, text).await?;
    state.store.mark_license_sent(id).ok();
    crate::audit::note(&state.store, Some(user), "license_sent", id, email);
    Ok(())
}

/// The subject and text of the key email. A hosting partner pays each month for the
/// most mailboxes with Business that month, so its key has no mailbox number and the
/// letter says how the bill is counted.
fn letter(name: &str, id: &str, key: &str, boxes: u32, until: &str, partner: bool) -> (String, String) {
    let (subject, intro, mailboxes, more) = if partner {
        (
            format!("Your mailrust hosting partner key {id}"),
            "Thank you for becoming a mailrust hosting partner. Here is your partner key:",
            "any number; each month is billed by the most mailboxes with Business that month".to_string(),
            "Hosting mode: https://mailrust.com/docs/admin/hosting\nBilling API: https://mailrust.com/docs/api/hosting",
        )
    } else {
        (
            format!("Your mailrust Business license {id}"),
            "Thank you for choosing mailrust Business. Here is your license key:",
            if boxes == 0 { "unlimited".to_string() } else { boxes.to_string() },
            "More: https://mailrust.com/docs/admin/license",
        )
    };
    let text = format!(
        "Hello {name},\n\n\
         {intro}\n\n\
         {key}\n\n\
         License: {id}\n\
         Mailboxes: {mailboxes}\n\
         Valid until: {until}\n\n\
         To turn Business on, open Admin, then License in your mailrust, paste the key and choose Install key. \
         Or run on the server:\n\n\
         sudo -u mailrust mailrust license set '{key}'\n\n\
         {more}\n\
         All your licenses, any time: https://mailrust.com/account\n\n\
         Questions? Just reply to this email.\n\n\
         mailrust\n"
    );
    (subject, text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hosting_partner_gets_a_partner_letter() {
        let (subject, text) = letter("Acme", "L-1", "mrl1.k", 0, "2027-01-15", true);
        assert_eq!(subject, "Your mailrust hosting partner key L-1");
        assert!(text.contains("hosting partner") && text.contains("most mailboxes with Business") && text.contains("/docs/admin/hosting"), "{text}");
        assert!(!text.contains("unlimited"), "{text}");
        let (subject, text) = letter("Acme", "L-2", "mrl1.k", 25, "2027-01-15", false);
        assert_eq!(subject, "Your mailrust Business license L-2");
        assert!(text.contains("Mailboxes: 25") && !text.contains("partner"), "{text}");
    }

    #[test]
    fn the_trial_form_writes_once_an_hour_to_an_address() {
        assert!(trial_allowed("203.0.113.7", "first@example.com"));
        assert!(!trial_allowed("203.0.113.8", "first@example.com"), "another visitor, same address");
        assert!(trial_allowed("203.0.113.7", "second@example.com"));
        for n in 0..3 {
            trial_allowed("203.0.113.7", &format!("more{n}@example.com"));
        }
        assert!(!trial_allowed("203.0.113.7", "sixth@example.com"), "five a visitor");
    }
}
