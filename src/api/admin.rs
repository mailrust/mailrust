// SPDX-License-Identifier: AGPL-3.0-only
//! The administrator console: the installation on one screen.
//!
//! Whoever is responsible for the mail of a whole office comes with three questions:
//! is everything working (mailboxes sync, the queue is not stuck), who did what
//! (the log), and what gets erased by itself (retention periods). The answers used to lie in
//! the server log and in the database, that is, nowhere. Here they are on one screen.
//!
//! The screen is for the administrator only: to everyone else it answers "no such
//! page", like any address that does not exist for them.

use axum::extract::{Query, State};
use axum::http::{StatusCode, header};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum_extra::extract::CookieJar;
use serde::Deserialize;

use super::{AppState, current_user, page_context, render_error, resolve_locale, urlencode};
use crate::store::audit::{Filter, Keep};
use crate::store::models::Role;

/// How many log entries per page.
const PAGE: i64 = 50;

/// How many entries an export hands out at once: a log covering years is not carried
/// into a spreadsheet in one piece.
const EXPORT_MAX: i64 = 20_000;

#[derive(Debug, Deserialize, Default)]
pub struct AdminQuery {
    #[serde(default)]
    pub lang: Option<String>,
    /// Whose actions to show: the person's id.
    #[serde(default, deserialize_with = "super::maybe")]
    pub who: Option<i64>,
    /// Which kind of action.
    #[serde(default)]
    pub kind: String,
    /// A word in the entry.
    #[serde(default)]
    pub q: String,
    /// Entries older than this one: "more".
    #[serde(default, deserialize_with = "super::maybe")]
    pub before: Option<i64>,
    /// The result of the action, in the page's words.
    #[serde(default)]
    pub saved: Option<String>,
    #[serde(default)]
    pub failed: Option<String>,
    /// A hosting API key was just made: show it once.
    #[serde(default)]
    pub hostkey: Option<String>,
}

impl AdminQuery {
    fn filter(&self) -> Filter {
        Filter {
            user_id: self.who.filter(|id| *id > 0),
            actions: crate::audit::actions_of(self.kind.trim()),
            query: self.q.trim().chars().take(100).collect(),
            before: self.before.filter(|id| *id > 0),
        }
    }

    /// A filter is named but there is no action of that kind: there must be no entries:
    /// an empty action list in the filter means "all".
    fn impossible(&self) -> bool {
        !self.kind.trim().is_empty() && crate::audit::actions_of(self.kind.trim()).is_empty()
    }
}

/// A log entry in words: what happened and to what.
fn told(entry: &crate::store::audit::Entry, dict: &std::collections::HashMap<String, String>) -> String {
    dict.get(&format!("audit_{}", entry.action)).cloned().unwrap_or_else(|| entry.action.clone())
}

pub async fn page(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: axum::http::HeaderMap,
    Query(query): Query<AdminQuery>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };
    if user.role != Role::Admin {
        return StatusCode::NOT_FOUND.into_response();
    }
    let locale = resolve_locale(&jar, &headers, &super::LangQuery { lang: query.lang.clone() });
    let ctx = page_context(locale, &jar);
    // We ask the antivirus before building the page, and briefly: the console must not
    // hang on a service that is precisely the one not answering.
    let antivirus = antivirus_now(&state.store).await;
    match build(&state, &user, &ctx, &query, &antivirus) {
        Ok(html) => Html(html).into_response(),
        Err(e) => render_error(e),
    }
}

/// What is up with the antivirus right now.
enum Antivirus {
    /// Not connected.
    Off,
    /// Answering, and here is its version.
    Up(String),
    /// An address is recorded, but nobody answers at it.
    Down,
}

/// How long the console waits for the antivirus to answer.
const ANTIVIRUS_WAIT: std::time::Duration = std::time::Duration::from_millis(1500);

async fn antivirus_now(store: &crate::store::Store) -> Antivirus {
    let address = store.clamd();
    if address.is_empty() {
        return Antivirus::Off;
    }
    let Ok(address) = crate::clam::parse_address(&address) else {
        return Antivirus::Down;
    };
    match tokio::time::timeout(ANTIVIRUS_WAIT, crate::clam::version(&address)).await {
        Ok(Ok(version)) => Antivirus::Up(version),
        _ => Antivirus::Down,
    }
}

fn build(
    state: &AppState,
    user: &crate::store::users::User,
    ctx: &super::PageContext,
    query: &AdminQuery,
    antivirus: &Antivirus,
) -> anyhow::Result<String> {
    let store = &state.store;
    let size = |bytes: i64| crate::mailview::human_size(bytes.max(0) as usize, &ctx.dict);
    let word = |key: &str| ctx.dict.get(key).cloned().unwrap_or_else(|| key.to_string());
    let when = |at: Option<i64>| at.map(|at| crate::when::brief(at, &ctx.dict)).unwrap_or_default();

    // ── Mailboxes ───────────────────────────────────────────────────────
    let accounts = store.every_account()?;
    let users = store.list_users()?;
    let weights = store.mail_by_account()?;
    let boxes: Vec<minijinja::Value> = accounts
        .iter()
        .map(|account| {
            let (letters, bytes) = weights.get(&account.id).copied().unwrap_or((0, 0));
            let people = store.account_people(account.id).unwrap_or_default();
            minijinja::context! {
                id => account.id,
                email => account.email.clone(),
                owner => users.iter().find(|u| u.id == account.user_id).map(|u| u.login.clone()).unwrap_or_default(),
                people => people.len(),
                letters => letters,
                size => size(bytes),
                synced => when(account.last_sync_at),
                // A sync error in the words the mailbox owner sees it in.
                error => account.last_error.as_deref().filter(|e| !e.is_empty()).map(|e| crate::problem::unpack(e, ctx.locale, &ctx.dict)).unwrap_or_default(),
                off => !account.sync_enabled,
            }
        })
        .collect();
    let failing = accounts.iter().filter(|a| a.last_error.as_deref().is_some_and(|e| !e.is_empty())).count();

    // ── People ──────────────────────────────────────────────────────────
    let overview = store.people_overview()?;
    let people: Vec<minijinja::Value> = overview
        .iter()
        .map(|(id, login, admin, active, totp, last_login, sessions)| {
            minijinja::context! {
                id => *id,
                login => login.clone(),
                admin => *admin,
                active => *active,
                totp => *totp,
                last_login => when(*last_login),
                sessions => *sessions,
                me => *id == user.id,
            }
        })
        .collect();

    // ── Log ─────────────────────────────────────────────────────────────
    let filter = query.filter();
    let (entries, total) = if query.impossible() {
        (Vec::new(), 0)
    } else {
        // One more than a page: the extra one shows whether there is "more".
        (store.audit_list(&filter, PAGE + 1)?, store.audit_count(&filter)?)
    };
    let more = entries.len() as i64 > PAGE;
    let shown: Vec<_> = entries.into_iter().take(PAGE as usize).collect();
    let next = if more { shown.last().map(|entry| entry.id) } else { None };
    // The log address with the same filter, for "more" and for the export.
    let mut tail = String::new();
    if let Some(who) = filter.user_id {
        tail.push_str(&format!("&who={who}"));
    }
    if !query.kind.trim().is_empty() {
        tail.push_str(&format!("&kind={}", urlencode(query.kind.trim())));
    }
    if !filter.query.is_empty() {
        tail.push_str(&format!("&q={}", urlencode(&filter.query)));
    }
    let journal = minijinja::context! {
        rows => shown
            .iter()
            .map(|entry| minijinja::context! {
                id => entry.id,
                when => crate::when::brief(entry.created_at, &ctx.dict),
                when_full => crate::when::full(entry.created_at, &ctx.dict),
                actor => entry.actor.clone(),
                action => entry.action.clone(),
                said => told(entry, &ctx.dict),
                target => entry.target.clone(),
                detail => entry.detail.clone(),
                ip => entry.ip.clone(),
                // A refused sign-in and erasing: what eyes look for.
                tone => match entry.action.as_str() {
                    "login_failed" => "warn",
                    "mail_purged" | "trash_emptied" | "kept_swept" | "person_deleted" | "box_removed" => "bad",
                    _ => "",
                },
            })
            .collect::<Vec<_>>(),
        total => total,
        next => next,
        tail => tail.clone(),
        who => filter.user_id.unwrap_or(0).to_string(),
        kind => query.kind.trim().to_string(),
        q => filter.query.clone(),
        filtered => filter.user_id.is_some() || !query.kind.trim().is_empty() || !filter.query.is_empty(),
        // Filter lists start with an "all" item: its value is empty.
        people => std::iter::once(minijinja::context! { value => "0", label => word("admin_filter_everyone") })
            .chain(users.iter().map(|u| minijinja::context! { value => u.id.to_string(), label => u.login.clone() }))
            .collect::<Vec<_>>(),
        groups => std::iter::once(minijinja::context! { value => "", label => word("admin_filter_all") })
            .chain(crate::audit::GROUPS.iter().map(|(name, _)| minijinja::context! {
                value => name.to_string(),
                label => word(&format!("audit_group_{name}")),
            }))
            .collect::<Vec<_>>(),
    };

    // ── Overview ────────────────────────────────────────────────────────
    let (waiting, stuck, hooks) = store.queues_overview()?;
    let base = std::fs::metadata(store.path()).map(|m| m.len() as i64).unwrap_or(0);
    let (letters, bytes) = weights.values().fold((0i64, 0i64), |sum, (n, b)| (sum.0 + n, sum.1 + b));
    let keep = store.keep();
    let status = crate::license::status(store);

    let template = state.templates.get_template("admin.html")?;
    Ok(template.render(minijinja::context! {
        t => ctx.dict.clone(),
        locale => ctx.locale,
        locales => ctx.locales.clone(),
        asset_version => super::asset_version(),
        look => ctx.look,
        shell => super::shell::build(state, user, ctx, "admin"),
        overview => minijinja::context! {
            people => overview.len(),
            people_active => overview.iter().filter(|p| p.3).count(),
            admins => overview.iter().filter(|p| p.2 && p.3).count(),
            // Without a second factor, among those who can sign in.
            no_totp => overview.iter().filter(|p| p.3 && !p.4).count(),
            boxes => accounts.len(),
            failing => failing,
            letters => letters,
            mail_size => size(bytes),
            base_size => size(base),
            waiting => waiting,
            stuck => stuck,
            hooks => hooks,
            version => env!("CARGO_PKG_VERSION"),
            update => crate::update::waiting(&store).map(|m| minijinja::Value::from_serialize(&m)),
            schema => crate::store::schema_version(),
            started => crate::when::brief(state.started_at, &ctx.dict),
            // An antivirus is recorded but silent: that is trouble: files go unchecked.
            antivirus_down => matches!(antivirus, Antivirus::Down),
        },
        // MCP agents: whether to let them in at all, whether they may send without
        // the person's confirmation, and who they are across the installation.
        agents => {
            let people = store.list_users().unwrap_or_default();
            let now = chrono::Utc::now().timestamp();
            minijinja::context! {
                on => store.global_setting(crate::mcp::ON_KEY).ok().flatten().as_deref() != Some("0"),
                direct => store.global_setting(crate::mcp::DIRECT_KEY).ok().flatten().as_deref() == Some("1"),
                list => store.every_agent().unwrap_or_default().iter().map(|agent| minijinja::context! {
                    id => agent.id,
                    name => agent.name,
                    owner => people.iter().find(|p| p.id == agent.user_id).map(|p| p.login.clone()).unwrap_or_default(),
                    live => agent.live(now),
                    last => agent.last_used_at.map(|at| crate::when::brief(at, &ctx.dict)).unwrap_or_default(),
                }).collect::<Vec<_>>(),
            }
        },
        // The installation address: where it comes from and whether it can be changed here.
        address => minijinja::context! {
            url => crate::site::base(),
            from_env => crate::site::source(store) == crate::site::Source::Env,
        },
        sso => {
            let shown = store.sso_shown();
            minijinja::context! {
                ready => shown.ready,
                issuer => shown.issuer,
                client_id => shown.client_id,
                label => shown.label,
                domains => shown.domains.join(", "),
                join => shown.join,
                // What to enter in the service's application settings.
                redirect => crate::sso::redirect_uri(),
                linked => store.sso_linked().unwrap_or(0),
            }
        },
        files => minijinja::context! {
            clamd => store.clamd(),
            block => store.files_blocked(),
            state => match antivirus {
                Antivirus::Off => "off",
                Antivirus::Up(_) => "up",
                Antivirus::Down => "down",
            },
            version => match antivirus {
                Antivirus::Up(version) => version.clone(),
                _ => String::new(),
            },
        },
        boxes => boxes,
        people => people,
        journal => journal,
        keep => minijinja::context! { trash => keep.trash_days, junk => keep.junk_days, audit => keep.audit_days },
        // The license: edition, to whom, until which day, how many mailboxes. Agents,
        // single sign-on and the log show how to turn it on without Business.
        license => license_view(&status, ctx),
        business => status.business(),
        // Hosting mode: the host's mail server, its customers, its API key and its brand.
        hosting => {
            let setup = crate::hosting::setup(store);
            let brand = crate::hosting::saved_brand(store);
            let spaces = store.spaces().unwrap_or_default();
            minijinja::context! {
                on => setup.on,
                imap_host => setup.imap_host,
                imap_port => setup.imap_port,
                imap_security => setup.imap_security,
                imap_trust => setup.imap_trust,
                smtp_host => setup.smtp_host,
                smtp_port => setup.smtp_port,
                smtp_security => setup.smtp_security,
                smtp_trust => setup.smtp_trust,
                domains => setup.domains.join(", "),
                business_default => setup.business_default,
                send_limit => setup.send_limit,
                servers => setup.servers.iter().map(|x| minijinja::context! {
                    domain => x.domain.clone(),
                    imap => format!("{}:{}", x.imap_host, x.imap_port),
                    smtp => format!("{}:{}", x.smtp_host, x.smtp_port),
                }).collect::<Vec<_>>(),
                // The API, the brand and Business come with a license; mail works without.
                licensed => status.business(),
                month_peak => store.usage_peak(&crate::hosting::month()).unwrap_or(0),
                securities => ["tls", "starttls", "none"].iter().map(|value| minijinja::context! {
                    value => *value,
                    label => word(&format!("hosting_security_{value}")),
                }).collect::<Vec<_>>(),
                key => crate::hosting::api_key_set(store),
                fresh => query.hostkey.as_ref().and_then(|_| state.shown.take_hosting_key(user.id)).unwrap_or_default(),
                api => format!("{}/api/hosting/v1", crate::site::base()),
                customers => spaces.len(),
                mailboxes => spaces.iter().map(|s| s.mailboxes).sum::<i64>(),
                paid => spaces.iter().map(|s| s.business).sum::<i64>(),
                spaces => spaces.iter().take(200).map(|s| minijinja::context! {
                    domain => s.domain.clone(),
                    mailboxes => s.mailboxes,
                    business => s.business,
                    active => s.active,
                }).collect::<Vec<_>>(),
                brand_name => brand.name.clone(),
                brand_accent => brand.accent.clone(),
                brand_logo_only => brand.logo_only,
                brand_logo => if brand.logo.is_empty() { String::new() } else { format!("/brand/logo?v={}", brand.logo) },
                // A brand is saved but not in force: hosting is off or the license is not active.
                brand_idle => !brand.empty() && crate::hosting::brand().is_none(),
            }
        },
        saved => query.saved.clone().unwrap_or_default(),
        failed => query.failed.clone().unwrap_or_default(),
    })?)
}

/// The license in the console's words.
fn license_view(status: &crate::license::Status, ctx: &super::PageContext) -> minijinja::Value {
    use crate::license::Status;
    let word = |key: &str| ctx.dict.get(key).cloned().unwrap_or_else(|| key.to_string());
    // The license day is noon UTC: in any zone it is the same day.
    let day = |date: chrono::NaiveDate| {
        crate::when::date_short(date.and_hms_opt(12, 0, 0).map(|at| at.and_utc().timestamp()).unwrap_or(0), &ctx.dict)
    };
    let moment = |at: i64| crate::when::date_short(at, &ctx.dict);
    let (state, edition) = match status {
        Status::Free { .. } => ("free", word("license_free")),
        Status::Trial { .. } => ("trial", word("license_trial")),
        Status::Active { .. } => ("active", word("license_business")),
        Status::Grace { .. } => ("grace", word("license_business")),
        Status::Expired { .. } => ("expired", word("license_free")),
    };
    let license = status.license();
    let boxes = match status {
        Status::Active { license, used } | Status::Grace { license, used, .. } => word("license_boxes_of")
            .replace("{used}", &used.to_string())
            .replace("{boxes}", &if license.boxes == 0 { word("license_unlimited") } else { license.boxes.to_string() }),
        _ => String::new(),
    };
    let note = match status {
        Status::Grace { license, until, .. } => word("license_grace").replace("{date}", &day(license.until)).replace("{off}", &moment(*until)),
        Status::Expired { license, .. } => word("license_expired").replace("{date}", &day(license.until)),
        _ => String::new(),
    };
    minijinja::context! {
        state => state,
        edition => edition,
        id => license.map(|l| l.id.clone()).unwrap_or_default(),
        to => license.map(|l| l.to.clone()).unwrap_or_default(),
        until => license.map(|l| day(l.until)).unwrap_or_default(),
        boxes => boxes,
        trial_until => match status { Status::Trial { until } => moment(*until), _ => String::new() },
        over => status.over().map(|(used, limit)| word("license_over").replace("{used}", &used.to_string()).replace("{boxes}", &limit.to_string())).unwrap_or_default(),
        note => note,
        can_try => status.can_try(),
        pricing => crate::license::PRICING_URL,
    }
}

#[derive(Debug, Deserialize)]
pub struct LicenseForm {
    #[serde(default)]
    pub action: String,
    /// The license key.
    #[serde(default)]
    pub key: String,
    /// Where mailrust.com sends the trial key.
    #[serde(default)]
    pub email: String,
}

/// The license: install a key or start a two-week trial.
pub async fn license(State(state): State<AppState>, jar: CookieJar, axum::Form(form): axum::Form<LicenseForm>) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };
    if user.role != Role::Admin {
        return StatusCode::NOT_FOUND.into_response();
    }
    // The trial key comes by email from mailrust.com and is pasted like any key.
    if form.action == "trial" {
        let email = form.email.trim();
        if email.is_empty() || !matches!(crate::verify::shape(email), crate::verify::Verdict::Good) {
            return Redirect::to("/admin?failed=license_trial_bad_email#license").into_response();
        }
        return match crate::license::ask_trial_key(email).await {
            Ok(()) => {
                crate::audit::note(&state.store, Some(&user), "license_trial", "", email);
                Redirect::to("/admin?saved=license_trial_sent#license").into_response()
            }
            Err(e) => {
                tracing::warn!("trial key not requested: {e:#}");
                Redirect::to("/admin?failed=license_trial_unreachable#license").into_response()
            }
        };
    }
    match crate::license::install(&state.store, &form.key) {
        Ok(Ok(license)) => {
            // A host's brand comes into force with a license.
            crate::hosting::refresh(&state.store);
            crate::audit::note(&state.store, Some(&user), "license_set", &license.id, &format!("{} · {}", license.to, license.until));
            Redirect::to("/admin?saved=license_saved#license").into_response()
        }
        Ok(Err(refusal)) => Redirect::to(&format!("/admin?failed={}#license", refusal.word())).into_response(),
        Err(e) => {
            tracing::warn!("license not saved: {e:#}");
            Redirect::to("/admin?failed=admin_keep_failed#license").into_response()
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct AgentsForm {
    #[serde(default)]
    pub action: String,
    #[serde(default)]
    pub on: Option<String>,
    #[serde(default)]
    pub direct: Option<String>,
    #[serde(default, deserialize_with = "super::or_zero")]
    pub id: i64,
}

/// MCP agents across the installation: turn on, allow sending without
/// confirmation, revoke someone else's agent.
pub async fn agents(State(state): State<AppState>, jar: CookieJar, axum::Form(form): axum::Form<AgentsForm>) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };
    if user.role != Role::Admin {
        return StatusCode::NOT_FOUND.into_response();
    }
    if form.action == "revoke" {
        let name = state.store.every_agent().unwrap_or_default().into_iter().find(|a| a.id == form.id).map(|a| a.name).unwrap_or_default();
        if matches!(state.store.revoke_agent(None, form.id), Ok(true)) {
            crate::audit::note(&state.store, Some(&user), "agent_revoked", &name, "admin");
        }
        return Redirect::to("/admin?saved=agents_revoked#agents").into_response();
    }
    let on = form.on.is_some();
    let direct = form.direct.is_some();
    let saved = state.store.set_global_setting(crate::mcp::ON_KEY, Some(if on { "1" } else { "0" }))
        .and_then(|_| state.store.set_global_setting(crate::mcp::DIRECT_KEY, Some(if direct { "1" } else { "0" })));
    if saved.is_err() {
        return Redirect::to("/admin?failed=admin_keep_failed#agents").into_response();
    }
    crate::audit::note(&state.store, Some(&user), "agents_policy", "", &format!("on={on} direct={direct}"));
    Redirect::to("/admin?saved=admin_agents_saved#agents").into_response()
}

#[derive(Debug, Deserialize)]
pub struct AddressForm {
    #[serde(default)]
    pub url: String,
}

/// The installation address: email links lead to it. It is changed when
/// the installation has moved.
pub async fn address(State(state): State<AppState>, jar: CookieJar, axum::Form(form): axum::Form<AddressForm>) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };
    if user.role != Role::Admin {
        return StatusCode::NOT_FOUND.into_response();
    }
    let before = crate::site::base();
    match crate::site::set(&state.store, &form.url) {
        Ok(url) => {
            if url != before {
                crate::audit::note(&state.store, Some(&user), "public_url_set", &url, &before);
            }
            Redirect::to("/admin?saved=admin_address_saved#address").into_response()
        }
        Err(_) => Redirect::to("/admin?failed=told_public_url_wrong#address").into_response(),
    }
}

#[derive(Debug, Deserialize)]
pub struct KeepForm {
    #[serde(default, deserialize_with = "super::or_zero")]
    pub trash: i64,
    #[serde(default, deserialize_with = "super::or_zero")]
    pub junk: i64,
    #[serde(default, deserialize_with = "super::or_zero")]
    pub audit: i64,
}

/// Retention periods: after how many days to clean the trash, spam and the log.
pub async fn keep(State(state): State<AppState>, jar: CookieJar, axum::Form(form): axum::Form<KeepForm>) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };
    if user.role != Role::Admin {
        return StatusCode::NOT_FOUND.into_response();
    }
    let before = state.store.keep();
    let wanted = Keep { trash_days: form.trash, junk_days: form.junk, audit_days: form.audit };
    if let Err(e) = state.store.set_keep(wanted) {
        tracing::warn!("retention terms not saved: {e:#}");
        return Redirect::to("/admin?failed=admin_keep_failed#keep").into_response();
    }
    let after = state.store.keep();
    if after != before {
        crate::audit::note(
            &state.store,
            Some(&user),
            "keep_changed",
            "",
            &format!("{} / {} / {}", after.trash_days, after.junk_days, after.audit_days),
        );
    }
    Redirect::to("/admin?saved=admin_keep_saved#keep").into_response()
}

#[derive(Debug, Deserialize)]
pub struct FilesForm {
    /// The antivirus address: a socket path or `name:port`. Empty means turn it off.
    #[serde(default)]
    pub clamd: String,
    /// Do not allow downloading programs from emails.
    #[serde(default)]
    pub block: Option<String>,
}

/// Attachments: the antivirus address and the ban on programs from emails.
pub async fn files(State(state): State<AppState>, jar: CookieJar, axum::Form(form): axum::Form<FilesForm>) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };
    if user.role != Role::Admin {
        return StatusCode::NOT_FOUND.into_response();
    }
    let store = &state.store;
    let (before, wanted) = (store.clamd(), form.clamd.trim().to_string());

    if wanted != before {
        if wanted.is_empty() {
            if store.set_clamd("").is_err() {
                return Redirect::to("/admin?failed=admin_files_failed#files").into_response();
            }
            crate::audit::note(store, Some(&user), "av_dropped", &before, "");
        } else {
            // The address is recorded only if an antivirus answers at it:
            // a typo in the path must not silently leave mail unchecked.
            let Ok(address) = crate::clam::parse_address(&wanted) else {
                return Redirect::to("/admin?failed=admin_av_bad#files").into_response();
            };
            let Ok(version) = crate::clam::version(&address).await else {
                return Redirect::to("/admin?failed=admin_av_silent#files").into_response();
            };
            if store.set_clamd(&address.to_string()).is_err() {
                return Redirect::to("/admin?failed=admin_files_failed#files").into_response();
            }
            crate::audit::note(store, Some(&user), "av_set", &address.to_string(), &version);
        }
        // The previous antivirus's verdicts do not bind the new one.
        if let Err(e) = store.forget_file_checks() {
            tracing::warn!("previous antivirus verdicts not cleared: {e:#}");
        }
    }

    let block = form.block.is_some();
    if block != store.files_blocked() {
        if store.set_files_blocked(block).is_err() {
            return Redirect::to("/admin?failed=admin_files_failed#files").into_response();
        }
        crate::audit::note(store, Some(&user), "files_block", "", if block { "on" } else { "off" });
    }
    Redirect::to("/admin?saved=admin_files_saved#files").into_response()
}

/// A spreadsheet field: quoted if it contains what the table is delimited with.
/// A value starting with a formula sign would be executed by a spreadsheet
/// program: such a value gets an apostrophe.
pub(super) fn cell(raw: &str) -> String {
    let mut text = raw.replace(['\r', '\n'], " ");
    if text.starts_with(['=', '+', '-', '@']) {
        text.insert(0, '\'');
    }
    if text.contains([',', '"', ';']) {
        format!("\"{}\"", text.replace('"', "\"\""))
    } else {
        text
    }
}

/// The log as a spreadsheet, with the same filter as on screen.
pub async fn audit_csv(State(state): State<AppState>, jar: CookieJar, headers: axum::http::HeaderMap, Query(query): Query<AdminQuery>) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    if user.role != Role::Admin {
        return StatusCode::NOT_FOUND.into_response();
    }
    let locale = resolve_locale(&jar, &headers, &super::LangQuery { lang: query.lang.clone() });
    let ctx = page_context(locale, &jar);
    let mut filter = query.filter();
    filter.before = None;
    let entries = if query.impossible() {
        Vec::new()
    } else {
        match state.store.audit_list(&filter, EXPORT_MAX) {
            Ok(entries) => entries,
            Err(e) => return render_error(e),
        }
    };
    let word = |key: &str| ctx.dict.get(key).cloned().unwrap_or_default();
    // A byte order mark, so that Excel reads non-Latin text correctly.
    let mut out = String::from("\u{feff}");
    out.push_str(&[word("admin_col_when"), word("admin_col_who"), word("admin_col_what"), word("admin_col_target"), word("admin_col_detail"), word("admin_col_ip")]
        .iter()
        .map(|head| cell(head))
        .collect::<Vec<_>>()
        .join(","));
    out.push_str("\r\n");
    for entry in &entries {
        let at = chrono::DateTime::from_timestamp(entry.created_at, 0).map(|t| t.format("%Y-%m-%d %H:%M:%S UTC").to_string()).unwrap_or_default();
        out.push_str(&[at, entry.actor.clone(), told(entry, &ctx.dict), entry.target.clone(), entry.detail.clone(), entry.ip.clone()]
            .iter()
            .map(|value| cell(value))
            .collect::<Vec<_>>()
            .join(","));
        out.push_str("\r\n");
    }
    (
        [
            (header::CONTENT_TYPE, "text/csv; charset=utf-8"),
            (header::CONTENT_DISPOSITION, "attachment; filename=\"mailrust-audit.csv\""),
        ],
        out,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_spreadsheet_field_neither_breaks_it_nor_executes() {
        assert_eq!(cell("derek"), "derek");
        assert_eq!(cell("olga · work"), "olga · work");
        assert_eq!(cell("a,b"), "\"a,b\"");
        assert_eq!(cell("he said \"yes\""), "\"he said \"\"yes\"\"\"");
        assert_eq!(cell("two\r\nlines"), "two  lines");
        // A formula from foreign words (a sign-in name, an issue subject) stays text.
        assert_eq!(cell("=HYPERLINK(\"http://x\")"), "\"'=HYPERLINK(\"\"http://x\"\")\"");
        assert_eq!(cell("+7 900"), "'+7 900");
        assert_eq!(cell("@admin"), "'@admin");
    }

    #[test]
    fn a_filter_by_an_unknown_kind_finds_nothing() {
        let none = AdminQuery { kind: "zzz".into(), ..Default::default() };
        assert!(none.impossible() && none.filter().actions.is_empty());
        let people = AdminQuery { kind: " people ".into(), who: Some(0), q: " x ".into(), before: Some(-4), ..Default::default() };
        assert!(!people.impossible());
        let filter = people.filter();
        // How many actions a kind has is known to the log itself: we do not repeat the number here.
        let known = crate::audit::actions_of("people").len();
        assert!(known > 0);
        assert_eq!((filter.actions.len(), filter.user_id, filter.query.as_str(), filter.before), (known, None, "x", None));
        assert!(!AdminQuery::default().impossible());
    }
}


#[derive(Debug, Deserialize)]
pub struct HostingForm {
    #[serde(default)]
    pub action: String,
    #[serde(default)]
    pub on: Option<String>,
    #[serde(default)]
    pub imap_host: String,
    #[serde(default, deserialize_with = "super::or_zero")]
    pub imap_port: i64,
    #[serde(default)]
    pub imap_security: String,
    #[serde(default)]
    pub imap_trust: String,
    #[serde(default)]
    pub smtp_host: String,
    #[serde(default, deserialize_with = "super::or_zero")]
    pub smtp_port: i64,
    #[serde(default)]
    pub smtp_security: String,
    #[serde(default)]
    pub smtp_trust: String,
    #[serde(default)]
    pub domains: String,
    #[serde(default)]
    pub business_default: Option<String>,
    /// Emails a day a customer's mailbox may send; empty keeps the saved number.
    #[serde(default)]
    pub send_limit: String,
    /// A domain's own server (`action=server`, `action=server_drop`).
    #[serde(default)]
    pub srv_domain: String,
    #[serde(default)]
    pub srv_imap_host: String,
    #[serde(default, deserialize_with = "super::or_zero")]
    pub srv_imap_port: i64,
    #[serde(default)]
    pub srv_imap_security: String,
    #[serde(default)]
    pub srv_imap_trust: String,
    #[serde(default)]
    pub srv_smtp_host: String,
    #[serde(default, deserialize_with = "super::or_zero")]
    pub srv_smtp_port: i64,
    #[serde(default)]
    pub srv_smtp_security: String,
    #[serde(default)]
    pub srv_smtp_trust: String,
}

/// Hosting mode: the host's mail server and who may sign in with a mailbox; the API key.
pub async fn hosting(State(state): State<AppState>, jar: CookieJar, axum::Form(form): axum::Form<HostingForm>) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };
    if user.role != Role::Admin {
        return StatusCode::NOT_FOUND.into_response();
    }
    match form.action.as_str() {
        "key" => {
            return match crate::hosting::new_api_key(&state.store) {
                Ok(secret) => {
                    state.shown.put_hosting_key(user.id, secret);
                    crate::audit::note(&state.store, Some(&user), "hosting_key", "", "made");
                    Redirect::to("/admin?hostkey=1&saved=hosting_key_made#hosting").into_response()
                }
                Err(e) => {
                    tracing::warn!("hosting key not made: {e:#}");
                    Redirect::to("/admin?failed=admin_keep_failed#hosting").into_response()
                }
            };
        }
        "drop_key" => {
            if crate::hosting::drop_api_key(&state.store).is_ok() {
                crate::audit::note(&state.store, Some(&user), "hosting_key", "", "dropped");
            }
            return Redirect::to("/admin?saved=hosting_key_dropped#hosting").into_response();
        }
        "server" | "server_drop" => return domain_server(&state, &user, form).await,
        _ => {}
    }
    let port = |value: i64, default: u16| u16::try_from(value).ok().filter(|p| *p > 0).unwrap_or(default);
    let saved = crate::hosting::setup(&state.store);
    let send_limit = match form.send_limit.trim() {
        "" => saved.send_limit,
        text => match text.parse::<i64>() {
            Ok(n) if n >= 0 => n,
            _ => return Redirect::to("/admin?failed=hosting_limit_bad#hosting").into_response(),
        },
    };
    let setup = crate::hosting::Setup {
        on: form.on.as_deref().is_some_and(|v| !v.is_empty()),
        imap_host: form.imap_host,
        imap_port: port(form.imap_port, 993),
        imap_security: form.imap_security,
        imap_trust: form.imap_trust,
        smtp_host: form.smtp_host,
        smtp_port: port(form.smtp_port, 465),
        smtp_security: form.smtp_security,
        smtp_trust: form.smtp_trust,
        domains: vec![form.domains],
        business_default: form.business_default.as_deref().is_some_and(|v| !v.is_empty()),
        // Domains with servers of their own are set apart, below the form.
        servers: saved.servers,
        send_limit,
    };
    let setup = match setup.tidy() {
        Ok(setup) => setup,
        Err(e) => return Redirect::to(&format!("/admin?failed={}#hosting", urlencode(&super::explain(&e)))).into_response(),
    };
    // Before turning on, the mail server must answer: otherwise every customer would get
    // "the mail server is not answering" at the sign-in, and nobody would know why.
    if setup.on {
        if let Err(e) = crate::hosting::reach(&setup.default_server()).await {
            tracing::info!("hosting: the mail server did not answer: {e:#}");
            return Redirect::to("/admin?failed=hosting_unreachable#hosting").into_response();
        }
    }
    match crate::hosting::save(&state.store, &setup) {
        Ok(moved) => {
            for account_id in moved {
                state.imap.forget(account_id).await;
            }
            crate::audit::note(&state.store, Some(&user), "hosting_set", &setup.imap_host, if setup.on { "on" } else { "off" });
            Redirect::to("/admin?saved=hosting_saved#hosting").into_response()
        }
        Err(e) => {
            tracing::warn!("hosting settings not saved: {e:#}");
            Redirect::to("/admin?failed=admin_keep_failed#hosting").into_response()
        }
    }
}

/// A domain's own mail server: set (it must answer first) or dropped.
async fn domain_server(state: &AppState, user: &crate::store::users::User, form: HostingForm) -> Response {
    let mut setup = crate::hosting::setup(&state.store);
    let domain = form.srv_domain.trim().trim_start_matches('@').to_lowercase();
    if form.action == "server_drop" {
        setup.put_server(&domain, None);
    } else {
        let port = |value: i64| u16::try_from(value).unwrap_or(0);
        let server = crate::hosting::Server {
            domain: domain.clone(),
            imap_host: form.srv_imap_host,
            imap_port: port(form.srv_imap_port),
            imap_security: form.srv_imap_security,
            imap_trust: form.srv_imap_trust,
            smtp_host: form.srv_smtp_host,
            smtp_port: port(form.srv_smtp_port),
            smtp_security: form.srv_smtp_security,
            smtp_trust: form.srv_smtp_trust,
        };
        let server = match server.tidy() {
            Ok(server) if !server.domain.is_empty() && !server.imap_host.is_empty() && !server.smtp_host.is_empty() => server,
            Ok(_) => return Redirect::to("/admin?failed=hosting_server_bad#hosting-servers").into_response(),
            Err(e) => return Redirect::to(&format!("/admin?failed={}#hosting-servers", urlencode(&super::explain(&e)))).into_response(),
        };
        if crate::hosting::reach(&server).await.is_err() {
            return Redirect::to("/admin?failed=hosting_unreachable#hosting-servers").into_response();
        }
        setup.put_server(&domain, Some(server));
    }
    match crate::hosting::save(&state.store, &setup) {
        Ok(moved) => {
            for account_id in moved {
                state.imap.forget(account_id).await;
            }
            crate::audit::note(&state.store, Some(user), "hosting_set", &domain, if form.action == "server_drop" { "server default" } else { "server" });
            Redirect::to("/admin?saved=hosting_saved#hosting-servers").into_response()
        }
        Err(e) => {
            tracing::warn!("hosting server not saved: {e:#}");
            Redirect::to("/admin?failed=admin_keep_failed#hosting-servers").into_response()
        }
    }
}

/// The host's brand: name, accent colour, logo. A form with a file, so it comes as multipart.
pub async fn brand(State(state): State<AppState>, jar: CookieJar, mut multipart: axum::extract::Multipart) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };
    if user.role != Role::Admin {
        return StatusCode::NOT_FOUND.into_response();
    }
    let mut brand = crate::hosting::saved_brand(&state.store);
    let before_logo = brand.logo.clone();
    let mut action = String::new();
    // A switch that is off is not sent at all: the form always comes whole.
    brand.logo_only = false;
    while let Ok(Some(field)) = multipart.next_field().await {
        let name = field.name().unwrap_or("").to_string();
        if name == "logo" {
            let Ok(bytes) = field.bytes().await else { continue };
            if bytes.is_empty() {
                continue;
            }
            if bytes.len() > 512 * 1024 {
                return Redirect::to("/admin?failed=brand_logo_big#brand").into_response();
            }
            match crate::hosting::store_logo(&state.data_dir, &bytes) {
                Ok(file) => brand.logo = file,
                Err(_) => return Redirect::to("/admin?failed=brand_logo_bad#brand").into_response(),
            }
            continue;
        }
        let Ok(text) = field.text().await else { continue };
        match name.as_str() {
            "name" => brand.name = text,
            "accent" => brand.accent = text,
            "logo_only" => brand.logo_only = !text.is_empty(),
            "action" => action = text,
            _ => {}
        }
    }
    if action == "drop_logo" {
        brand.logo.clear();
    }
    if action == "reset" {
        brand = crate::hosting::Brand::default();
    }
    let brand = match brand.tidy() {
        Ok(brand) => brand,
        Err(e) => return Redirect::to(&format!("/admin?failed={}#brand", urlencode(&super::explain(&e)))).into_response(),
    };
    if let Err(e) = crate::hosting::save_brand(&state.store, &brand) {
        tracing::warn!("brand not saved: {e:#}");
        return Redirect::to("/admin?failed=admin_keep_failed#brand").into_response();
    }
    // The previous logo is nobody's any more.
    if before_logo != brand.logo && crate::hosting::safe_logo_name(&before_logo) {
        std::fs::remove_file(state.data_dir.join("brand").join(&before_logo)).ok();
    }
    crate::audit::note(&state.store, Some(&user), "brand_set", &brand.name, &brand.accent);
    Redirect::to("/admin?saved=brand_saved#brand").into_response()
}

/// The brand logo. Served to everyone: it is on the sign-in page. SVG goes with a
/// policy that forbids scripts: a logo opened by its address cannot run anything.
pub async fn brand_logo(State(state): State<AppState>) -> Response {
    let brand = crate::hosting::saved_brand(&state.store);
    if !crate::hosting::safe_logo_name(&brand.logo) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Ok(bytes) = std::fs::read(state.data_dir.join("brand").join(&brand.logo)) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let kind = match brand.logo.rsplit('.').next() {
        Some("png") => "image/png",
        Some("jpg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("svg") => "image/svg+xml",
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    (
        [
            (header::CONTENT_TYPE, kind),
            (header::CACHE_CONTROL, "public, max-age=604800"),
            (header::CONTENT_SECURITY_POLICY, "default-src 'none'; style-src 'unsafe-inline'; sandbox"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        bytes,
    )
        .into_response()
}

