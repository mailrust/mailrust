// SPDX-License-Identifier: LicenseRef-mailrust-EE
//! The Deliverability screen: how domains look from outside and whether emails arrive.

use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};

use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum_extra::extract::cookie::CookieJar;
use serde::Deserialize;

use super::{AppState, LangQuery, asset_version, current_user, page_context, render_error, resolve_locale, urlencode};
use crate::delivery::{SPAMHAUS_KEY, domain_of, sending_domains};
use crate::health::{DOMAIN_LISTS, Dmarc, IP_LISTS, Listing, Spf, Verdict};
use crate::store::models::Role;
use crate::store::users::{Account, User};

/// How many test emails go out at once: one per test mailbox.
const MAX_SEEDS: usize = 8;

/// How often a domain may be rechecked by the button: more often makes no sense, and a button
/// held down must not flood other people's name servers with queries.
const CHECK_PAUSE: i64 = 60;

#[derive(Deserialize, Default)]
pub struct DeliveryQuery {
    #[serde(default)]
    pub lang: Option<String>,
    #[serde(default)]
    pub failed: Option<String>,
    #[serde(default)]
    pub saved: Option<String>,
}

pub async fn page(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<DeliveryQuery>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    let locale = resolve_locale(&jar, &headers, &LangQuery { lang: query.lang.clone() });
    let ctx = page_context(locale, &jar);

    match build(&state, &user, &ctx, &query) {
        Ok(html) => Html(html).into_response(),
        Err(e) => render_error(e),
    }
}

/// Mailboxes the person may write from: these are what the screen is about.
fn own_boxes(state: &AppState, user: &User) -> anyhow::Result<Vec<Account>> {
    Ok(state
        .store
        .list_accounts(user.id)?
        .into_iter()
        .filter(|account| state.store.may_write(user.id, account.id).unwrap_or(false))
        .collect())
}

/// Domains already being checked: a second visit to the page must not
/// start a second check of the same domain.
fn in_flight() -> &'static Mutex<HashSet<String>> {
    static CELL: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    CELL.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Checks a domain in the background when nothing is known about it yet.
/// The page does not wait: it shows "checking", and the result will be there
/// on the next visit.
fn check_in_background(state: &AppState, domain: String, hosts: Vec<String>) {
    let Ok(mut busy) = in_flight().lock() else { return };
    if !busy.insert(domain.clone()) {
        return;
    }
    drop(busy);

    let store = state.store.clone();
    tokio::spawn(async move {
        if let Err(e) = crate::delivery::check_domain(&store, &domain, hosts).await {
            tracing::warn!("domain {domain} not checked: {e:#}");
        }
        if let Ok(mut busy) = in_flight().lock() {
            busy.remove(&domain);
        }
    });
}

fn listing_view(lists: &[crate::health::List], listing: &Listing) -> minijinja::Value {
    let known = lists.iter().find(|list| list.zone == listing.zone);
    minijinja::context! {
        name => known.map(|list| list.name).unwrap_or(listing.zone.as_str()),
        about => known.map(|list| list.about).unwrap_or_default(),
        verdict => match listing.verdict {
            Verdict::Clean => "clean",
            Verdict::Listed => "listed",
            Verdict::Unknown => "unknown",
        },
        code => listing.code.clone(),
    }
}

/// A domain record row: name, value and verdict: `ok`, `warn` (present but
/// weak), `unsure` (not found, but that proves nothing), `bad` (missing), or
/// empty when the record is optional and absent.
fn record(name: &str, value: String, state: &str, note: &str) -> minijinja::Value {
    minijinja::context! { name => name, value => value, state => state, note => note }
}

fn build(
    state: &AppState,
    user: &User,
    ctx: &super::PageContext,
    query: &DeliveryQuery,
) -> anyhow::Result<String> {
    let store = &state.store;
    let boxes = own_boxes(state, user)?;
    let now = chrono::Utc::now().timestamp();
    let word = |key: &str| ctx.dict.get(key).cloned().unwrap_or_default();

    let probes = store.probes_of(user.id, 30)?;
    let main_host = crate::links::main_host();

    let mut domains: Vec<minijinja::Value> = Vec::new();
    for (domain, hosts) in sending_domains(&boxes) {
        let health = crate::delivery::known(store, &domain);
        if health.is_none() {
            check_in_background(state, domain.clone(), hosts.clone());
        }
        let health_ref = health.as_ref();

        // A signature that verified at the recipient proves DKIM better than any
        // guess about the record's name: only the signer knows the name.
        let signed = probes
            .iter()
            .any(|probe| domain_of(&probe.from_email) == domain && probe.dkim == "pass");

        let mut gaps: Vec<String> = Vec::new();
        let mut records: Vec<minijinja::Value> = Vec::new();
        let mut addresses: Vec<minijinja::Value> = Vec::new();
        let mut lists: Vec<minijinja::Value> = Vec::new();
        let (mut listed, mut unknown) = (0usize, 0usize);
        let mut reports_to = String::new();

        if let Some(health) = health_ref {
            for gap in health.gaps() {
                if gap == "dkim" && signed {
                    continue;
                }
                gaps.push(word(&format!("delivery_gap_{gap}")));
            }

            records.push(record("MX", health.mx.join(", "), if health.mx.is_empty() { "bad" } else { "ok" }, ""));
            records.push(record(
                "SPF",
                health.spf.clone(),
                match health.spf_kind() {
                    Spf::Missing => "bad",
                    Spf::Open => "warn",
                    Spf::Strict | Spf::Soft => "ok",
                },
                "",
            ));
            records.push(record(
                "DKIM",
                if health.dkim.is_empty() && signed { word("delivery_dkim_proven") } else { health.dkim.clone() },
                // Not found is not yet "missing": the record's name can only be guessed.
                if !health.dkim.is_empty() || signed { "ok" } else { "unsure" },
                if health.dkim.is_empty() && !signed { "delivery_dkim_note" } else { "" },
            ));
            records.push(record(
                "DMARC",
                health.dmarc.clone(),
                match health.dmarc_kind() {
                    Dmarc::Missing => "bad",
                    Dmarc::Watch => "warn",
                    Dmarc::Quarantine | Dmarc::Reject => "ok",
                },
                "",
            ));
            // Optional ones: present is good, missing is no trouble.
            for (name, present) in [("MTA-STS", health.mta_sts), ("TLS-RPT", health.tls_rpt), ("BIMI", health.bimi)] {
                records.push(record(name, if present { word("delivery_present") } else { String::new() }, if present { "ok" } else { "" }, ""));
            }

            for address in &health.addresses {
                listed += address.lists.iter().filter(|l| l.verdict == Verdict::Listed).count();
                unknown += address.lists.iter().filter(|l| l.verdict == Verdict::Unknown).count();
                addresses.push(minijinja::context! {
                    ip => address.ip.clone(),
                    ptr => address.ptr.clone(),
                    confirmed => address.confirmed,
                    lists => address.lists.iter().map(|l| listing_view(IP_LISTS, l)).collect::<Vec<_>>(),
                });
            }
            listed += health.lists.iter().filter(|l| l.verdict == Verdict::Listed).count();
            unknown += health.lists.iter().filter(|l| l.verdict == Verdict::Unknown).count();
            lists = health.lists.iter().map(|l| listing_view(DOMAIN_LISTS, l)).collect();
            reports_to = health.dmarc_reports_to().unwrap_or_default();
        }

        let dmarc = store.dmarc_summary(user.id, &domain, now - 30 * 86400)?;
        let (sent, bounced) = store.domain_sends(user.id, &domain, now - 7 * 86400)?;

        // Your own link domain: what is saved and how the check ended. It may be
        // changed by whoever manages a mailbox on this domain.
        let link = store.link_domain(&domain)?;
        let may_link = may_link(state, user, &boxes, &domain);
        let host = link.as_ref().map(|l| l.host.clone()).unwrap_or_default();
        let fill = |text: String| text.replace("{host}", &host).replace("{domain}", &domain).replace("{main}", &main_host);

        domains.push(minijinja::context! {
            name => domain.clone(),
            known => health.is_some(),
            checked => health_ref.map(|h| crate::when::brief(h.checked_at, &ctx.dict)).unwrap_or_default(),
            gaps => gaps,
            records => records,
            addresses => addresses,
            lists => lists,
            listed => listed,
            unknown => unknown,
            dmarc => minijinja::context! {
                total => dmarc.total,
                passed => dmarc.passed,
                failed => dmarc.total - dmarc.passed,
                rate => if dmarc.total > 0 { dmarc.passed * 100 / dmarc.total } else { 0 },
                failing => dmarc.failing.iter().map(|(ip, count, disposition)| minijinja::context! {
                    ip => ip, count => count, disposition => disposition,
                }).collect::<Vec<_>>(),
                orgs => dmarc.orgs.iter().map(|(org, count)| minijinja::context! { org => org, count => count }).collect::<Vec<_>>(),
                last => dmarc.last_at.map(|at| crate::when::brief(at, &ctx.dict)).unwrap_or_default(),
                reports_to => reports_to,
            },
            link => minijinja::context! {
                host => host.clone(),
                works => link.as_ref().is_some_and(|l| l.works()),
                // Stumbled but still in emails: the background check failed once or twice.
                shaky => link.as_ref().is_some_and(|l| l.works() && l.fails > 0),
                why => link.as_ref().filter(|l| !l.error.is_empty()).map(|l| fill(word(&l.error))).unwrap_or_default(),
                checked => link.as_ref().and_then(|l| l.checked_at).map(|at| crate::when::brief(at, &ctx.dict)).unwrap_or_default(),
                hint => fill(word("link_hint")),
                steps => ["link_how_1", "link_how_2", "link_how_3"].iter().map(|key| fill(word(key))).collect::<Vec<_>>(),
                may => may_link,
            },
            sent => sent,
            bounced => bounced,
            bounce_rate => if sent > 0 { bounced * 100 / sent } else { 0 },
            boxes => boxes.iter().filter(|a| domain_of(&a.email) == domain).map(|a| minijinja::context! {
                id => a.id,
                email => a.email.clone(),
                tone => super::shell::tone_of(a.id),
            }).collect::<Vec<_>>(),
        });
    }

    let probe_rows: Vec<minijinja::Value> = probes
        .iter()
        .map(|probe| {
            minijinja::context! {
                from => probe.from_email.clone(),
                to => probe.to_email.clone(),
                when => crate::when::brief(probe.sent_at, &ctx.dict),
                verdict => probe.verdict.clone(),
                spf => probe.spf.clone(),
                dkim => probe.dkim.clone(),
                dmarc => probe.dmarc.clone(),
            }
        })
        .collect();

    let template = state.templates.get_template("delivery.html")?;
    Ok(template.render(minijinja::context! {
        t => ctx.dict.clone(),
        locale => ctx.locale,
        locales => ctx.locales.clone(),
        asset_version => asset_version(),
        look => ctx.look,
        shell => super::shell::build(state, user, ctx, "delivery"),
        failed => query.failed.clone().unwrap_or_default(),
        saved => query.saved.clone().unwrap_or_default(),
        domains => domains,
        probes => probe_rows,
        // A person has as many test mailboxes as they have mailboxes
        // other than the one sending.
        seeds => store.list_accounts(user.id)?.len().saturating_sub(1),
        admin => user.role == Role::Admin,
        has_key => store.global_setting(SPAMHAUS_KEY)?.is_some_and(|key| !key.trim().is_empty()),
    })?)
}

fn back(note: &str, text: &str) -> Response {
    if text.is_empty() {
        return Redirect::to("/delivery").into_response();
    }
    Redirect::to(&format!("/delivery?{note}={}", urlencode(text))).into_response()
}

#[derive(Debug, Deserialize)]
pub struct CheckForm {
    #[serde(default)]
    pub domain: String,
}

/// "Check now": the domain's records and blocklists again.
pub async fn check(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::Form(form): axum::Form<CheckForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    // Only one's own domain may be checked: a foreign name in the form must not
    // turn the client into a tool for polling other people's servers.
    let wanted = form.domain.trim().to_lowercase();
    let own = own_boxes(&state, &user).map(|boxes| sending_domains(&boxes)).unwrap_or_default();
    let Some((domain, hosts)) = own.into_iter().find(|(domain, _)| *domain == wanted) else {
        return back("failed", &crate::i18n::word("delivery_not_yours"));
    };

    let recent = state
        .store
        .domain_health(&domain)
        .ok()
        .flatten()
        .is_some_and(|(_, at)| chrono::Utc::now().timestamp() - at < CHECK_PAUSE);
    if recent {
        return back("saved", &crate::i18n::word("delivery_checked_just"));
    }

    match crate::delivery::check_domain(&state.store, &domain, hosts).await {
        Ok(_) => back("saved", &format!("{} {domain}", crate::i18n::word("delivery_checked"))),
        Err(e) => back("failed", &super::explain(&e)),
    }
}

#[derive(Debug, Deserialize)]
pub struct ProbeForm {
    #[serde(default)]
    pub account_id: i64,
}

/// "Test delivery": an email from this mailbox goes to the person's other
/// mailboxes, and the client watches where it lands there.
pub async fn probe(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::Form(form): axum::Form<ProbeForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    match send_probes(&state, &user, form.account_id) {
        Ok(count) => back("saved", &format!("{} {count}", crate::i18n::word("delivery_probe_sent"))),
        Err(e) => back("failed", &super::explain(&e)),
    }
}

fn send_probes(state: &AppState, user: &User, account_id: i64) -> anyhow::Result<usize> {
    let store = &state.store;
    let all = store.list_accounts(user.id)?;
    let from = all
        .iter()
        .find(|account| account.id == account_id)
        .filter(|account| store.may_write(user.id, account.id).unwrap_or(false))
        .ok_or_else(|| anyhow::Error::new(crate::i18n::told("told_no_mailbox")))?;

    // The test mailboxes are the person's other mailboxes: the client sees their folders and
    // will look where the email landed itself.
    let seeds: Vec<&Account> = all
        .iter()
        .filter(|account| account.id != from.id && !account.email.eq_ignore_ascii_case(&from.email))
        .take(MAX_SEEDS)
        .collect();
    anyhow::ensure!(!seeds.is_empty(), crate::i18n::told("told_no_seeds"));

    for seed in &seeds {
        let outgoing = crate::smtp::Outgoing {
            from_name: from.label.clone(),
            from_addr: from.email.clone(),
            to: vec![seed.email.clone()],
            subject: crate::i18n::word("delivery_probe_subject"),
            text: crate::i18n::word("delivery_probe_body").replace("{from}", &from.email),
            ..Default::default()
        };
        let prepared = crate::smtp::build(&outgoing)?;
        let queued = store.enqueue_mail(&crate::store::outbox::NewQueued {
            user_id: user.id,
            account_id: from.id,
            subject: outgoing.subject.clone(),
            recipients: prepared.recipients.clone(),
            raw: prepared.raw.clone(),
            message_id: prepared.message_id.clone(),
            send_at: chrono::Utc::now().timestamp(),
        })?;
        // The editor did not write this email: undo simply takes it off sending.
        store.set_mail_kind(queued, "auto")?;
        store.start_probe(user.id, from.id, seed.id, &prepared.message_id)?;
    }

    Ok(seeds.len())
}

/// Whether the person may change a domain's link address: the administrator any,
/// others for a domain where they manage a mailbox.
fn may_link(state: &AppState, user: &User, boxes: &[Account], domain: &str) -> bool {
    user.role == Role::Admin
        || boxes
            .iter()
            .any(|account| domain_of(&account.email) == domain && state.store.may_manage(user.id, account.id).unwrap_or(false))
}

#[derive(Debug, Deserialize)]
pub struct LinkForm {
    #[serde(default)]
    pub domain: String,
    #[serde(default)]
    pub host: String,
    /// `set` saves and checks, `check` checks again, `drop` removes.
    #[serde(default)]
    pub action: String,
}

/// A domain's own link address: save, check, remove.
pub async fn link(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
    axum::Form(form): axum::Form<LinkForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    // Only one's own domain, and only for whoever manages it.
    let wanted = form.domain.trim().to_lowercase();
    let boxes = own_boxes(&state, &user).unwrap_or_default();
    if !sending_domains(&boxes).iter().any(|(domain, _)| *domain == wanted) {
        return back("failed", &crate::i18n::word("delivery_not_yours"));
    }
    if !may_link(&state, &user, &boxes, &wanted) {
        return back("failed", &crate::i18n::word("told_link_rights"));
    }
    let store = &state.store;
    let main = crate::links::main_host();
    let say = |key: &str, host: &str| crate::i18n::word(key).replace("{host}", host).replace("{domain}", &wanted).replace("{main}", &main);

    if form.action == "drop" {
        return match store.drop_link_domain(&wanted) {
            Ok(Some(gone)) => {
                state.links.reload(store);
                crate::audit::note(store, Some(&user), "link_dropped", &wanted, &gone.host);
                back("saved", &say("link_dropped", &gone.host))
            }
            Ok(None) => back("", ""),
            Err(e) => back("failed", &super::explain(&e)),
        };
    }

    if form.action != "check" {
        let host = match crate::links::clean_host(&form.host) {
            Ok(host) => host,
            Err(e) => return back("failed", &super::explain(&e)),
        };
        // The name the person used to open the client right now will not
        // become a link address: the link address has no sign-in page, and they would
        // lock out themselves and everyone who signs in through the same name.
        let here = headers.get(axum::http::header::HOST).and_then(|v| v.to_str().ok()).map(crate::links::host_of).unwrap_or_default();
        if here == host {
            return back("failed", &crate::i18n::word("told_link_in_use"));
        }
        let before = store.link_domain(&wanted).ok().flatten().map(|link| link.host);
        if let Err(e) = store.set_link_domain(&wanted, &host, user.id) {
            return back("failed", &super::explain(&e));
        }
        // The name must be known to requests before the check: the check will arrive by it.
        state.links.reload(store);
        if before.as_deref() != Some(host.as_str()) {
            crate::audit::note(store, Some(&user), "link_set", &wanted, &host);
        }
    }

    match crate::links::check(store, &wanted, true).await {
        Ok(Some(link)) if link.works() => back("saved", &say("link_saved", &link.host)),
        Ok(Some(link)) => back("failed", &say(&link.error, &link.host)),
        Ok(None) => back("", ""),
        Err(e) => back("failed", &super::explain(&e)),
    }
}

/// The answer to a link address check: the client names itself. By this string
/// the check learns that the name led to this very client.
pub async fn link_ping(State(state): State<AppState>) -> Response {
    match crate::links::ping_line(&state.store) {
        Ok(line) => ([(axum::http::header::CONTENT_TYPE, "text/plain; charset=utf-8")], line).into_response(),
        Err(e) => render_error(e),
    }
}

#[derive(Debug, Deserialize)]
pub struct KeyForm {
    #[serde(default)]
    pub key: String,
    #[serde(default)]
    pub action: String,
}

/// The Spamhaus key is shared by the installation, so the administrator sets it.
pub async fn key(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::Form(form): axum::Form<KeyForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };
    if user.role != Role::Admin {
        return back("failed", &crate::i18n::word("delivery_admin_only"));
    }

    let key = form.key.trim();
    // The key goes into the name of a DNS query: only letters and digits in it.
    let fits = !key.is_empty() && key.len() <= 64 && key.chars().all(|c| c.is_ascii_alphanumeric());
    let saved = if form.action == "drop" {
        state.store.set_global_setting(SPAMHAUS_KEY, None)
    } else if fits {
        state.store.set_global_setting(SPAMHAUS_KEY, Some(key))
    } else {
        return back("failed", &crate::i18n::word("delivery_key_bad"));
    };

    match saved {
        Ok(()) => back("saved", &crate::i18n::word("delivery_key_saved")),
        Err(e) => back("failed", &super::explain(&e)),
    }
}
