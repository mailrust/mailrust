// SPDX-License-Identifier: AGPL-3.0-only
//! Settings: connecting and editing mailboxes.
//!
//! The main decision here: a person enters an address and a password, and the client
//! finds out the rest itself and checks it with a live connection. The form with ten
//! fields of ports and encryption methods has not gone anywhere, but it moved
//! under the "set up manually" button: it is rarely needed and scares everyone.

use anyhow::Result;
use anyhow::Context as _;
use axum::extract::State;
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum_extra::extract::cookie::CookieJar;
use serde::{Deserialize, Serialize};

use std::collections::HashSet;

use super::once::{Held, Question, Source};
use super::{AppState, current_user, page_context, render_error, resolve_locale, urlencode};
use crate::autoconfig::{Outcome, Unknown, Wish};
use crate::store::users::NewAccount;
use crate::trust::{Endpoint, Service, Verdict};

/// A short device name from the browser string.
///
/// The full string is a list of engine versions that says
/// nothing. A person needs to recognise their own device and notice a foreign one.
pub(crate) fn short_agent(raw: &str, dict: &crate::when::Dict) -> String {
    let low = raw.to_lowercase();

    let system = if low.contains("android") {
        "Android".to_string()
    } else if low.contains("iphone") {
        "iPhone".to_string()
    } else if low.contains("ipad") {
        "iPad".to_string()
    } else if low.contains("mac os") || low.contains("macintosh") {
        "Mac".to_string()
    } else if low.contains("windows") {
        "Windows".to_string()
    } else if low.contains("linux") {
        "Linux".to_string()
    } else {
        dict.get("sessions_unknown").cloned().unwrap_or_default()
    };

    let browser = if low.contains("edg/") {
        "Edge"
    } else if low.contains("chrome") && !low.contains("chromium") {
        "Chrome"
    } else if low.contains("safari") && !low.contains("chrome") {
        "Safari"
    } else if low.contains("firefox") {
        "Firefox"
    } else if low.contains("curl") {
        "curl"
    } else {
        ""
    };

    if browser.is_empty() {
        system
    } else {
        format!("{browser} · {system}")
    }
}

/// Returning to the settings after saving, to the same section.
///
/// Earlier any save threw one to the top of the page: fixed the auto-reply
/// of the twentieth mailbox, now look for it again.
fn back(anchor: &str) -> Response {
    Redirect::to(&format!("/settings?saved=1#{anchor}")).into_response()
}

/// Time in the form an input field expects: `2026-08-12T09:00`.
fn local_input(ts: i64) -> String {
    use chrono::TimeZone;
    crate::when::Local
        .timestamp_opt(ts, 0)
        .single()
        .map(|dt| dt.format("%Y-%m-%dT%H:%M").to_string())
        .unwrap_or_default()
}

/// A row of the mailbox table on the settings screen.
#[derive(Serialize)]
struct AccountRow {
    id: i64,
    label: String,
    email: String,
    tone: i64,
    imap: String,
    smtp: String,
    /// How the incoming and outgoing servers' certificates are checked.
    imap_cert: CertLine,
    smtp_cert: CertLine,
    last_error: Option<String>,
    /// A new email starts from this mailbox.
    is_default: bool,
    /// The service by whose permission the mailbox signs in to the server (`google`,
    /// `microsoft`); empty means it signs in by password.
    grant: String,
    /// Its name for a person.
    grant_name: String,
    /// The permission was revoked or expired: one must sign in again.
    grant_revoked: bool,
    /// "128 emails": a number with a word in the right form.
    messages_line: String,
    signature: String,
    /// The mailbox quota. Empty if the server does not report it.
    quota: Option<minijinja::Value>,
    /// The domain's mail records: without them writing outside is not possible.
    dns: minijinja::Value,
    /// The mailbox warm-up.
    warmup: minijinja::Value,
    /// The auto-reply for the time away.
    vacation: minijinja::Value,
    /// The addresses one can write from with this mailbox.
    aliases: Vec<minijinja::Value>,
    /// Who has access to the mailbox and with which rights.
    people: Vec<PersonRow>,
    /// To whom access can still be given: active people who are not in the list
    /// above.
    outsiders: Vec<PersonRow>,
}

/// The line about the server certificate in the mailbox card.
#[derive(Serialize)]
struct CertLine {
    /// In words: verified, pinned or still being found out.
    state: String,
    /// The pinned fingerprint, as groups of pairs separated by colons. Empty
    /// if the certificate is checked the usual way.
    print: Vec<String>,
}

impl CertLine {
    fn of(stored: Option<&str>, dict: &crate::when::Dict) -> Self {
        let word = |key: &str| dict.get(key).cloned().unwrap_or_default();

        match stored.map(str::trim) {
            Some(print) if crate::trust::is_print(print) => Self {
                state: word("trust_pinned"),
                print: crate::imap::tls::fingerprint_rows(print),
            },
            Some(crate::trust::LEGACY) => Self {
                state: word("trust_pending"),
                print: Vec::new(),
            },
            _ => Self {
                state: word("trust_public"),
                print: Vec::new(),
            },
        }
    }
}

/// A certificate question as it is shown on screen.
#[derive(Serialize)]
struct TrustAsk {
    /// What is postponed: `add`, `recheck` or `migrate`.
    what: &'static str,
    /// Whom it is about: mailbox addresses or the old server's name.
    whom: String,
    certs: Vec<TrustCert>,
    /// Fingerprints separated by commas: what the person agrees to.
    seen: String,
}

#[derive(Serialize)]
struct TrustCert {
    /// Which services presented it: `imap`, `smtp` or both.
    services: Vec<&'static str>,
    /// The servers that presented this certificate: the first three and how many more.
    servers: String,
    more: usize,
    /// The fingerprint in groups of eight pairs.
    print: Vec<String>,
}

impl TrustAsk {
    fn of(question: &Question, accounts: &[crate::store::users::Account]) -> Self {
        // One certificate for forty names of one server is one line, not
        // forty: a person compares the fingerprint, not a list. For the same reason
        // incoming and outgoing with a shared certificate stand together.
        let mut certs: Vec<(String, Vec<&'static str>, Vec<String>)> = Vec::new();
        for unknown in &question.unknown {
            let address = unknown.endpoint.address();
            let service = match unknown.endpoint.service {
                Service::Imap => "imap",
                Service::Smtp => "smtp",
            };

            match certs.iter_mut().find(|(print, _, _)| *print == unknown.fingerprint) {
                Some((_, services, servers)) => {
                    if !services.contains(&service) {
                        services.push(service);
                    }
                    if !servers.contains(&address) {
                        servers.push(address);
                    }
                }
                None => certs.push((unknown.fingerprint.clone(), vec![service], vec![address])),
            }
        }

        let (what, whom) = match &question.held {
            Held::Add(wishes) => (
                "add",
                wishes.iter().map(|w| w.address.as_str()).collect::<Vec<_>>().join(", "),
            ),
            Held::Recheck(id) => (
                "recheck",
                accounts
                    .iter()
                    .find(|a| a.id == *id)
                    .map(|a| a.email.clone())
                    .unwrap_or_default(),
            ),
            Held::Migrate(source) => ("migrate", source.host.clone()),
        };

        Self {
            what,
            whom,
            seen: question
                .unknown
                .iter()
                .map(|u| u.fingerprint.as_str())
                .collect::<HashSet<_>>()
                .into_iter()
                .collect::<Vec<_>>()
                .join(","),
            certs: certs
                .into_iter()
                .map(|(print, services, servers)| TrustCert {
                    services,
                    more: servers.len().saturating_sub(3),
                    servers: servers.into_iter().take(3).collect::<Vec<_>>().join(", "),
                    print: crate::imap::tls::fingerprint_rows(&print),
                })
                .collect(),
        }
    }
}

#[derive(Serialize)]
struct PersonRow {
    id: i64,
    login: String,
    level: String,
    /// The mailbox owner cannot be deprived of access.
    owner: bool,
}

#[derive(Serialize)]
struct UserRow {
    id: i64,
    login: String,
    admin: bool,
    /// The account is active. A disabled one stays in the list: it can be
    /// brought back, and one can see whose access it was.
    active: bool,
    /// This is the viewer themselves: one cannot disable oneself.
    me: bool,
    /// Sign-in is protected by a second step, and it can be removed if the person
    /// was left without a phone.
    totp: bool,
}

#[derive(Deserialize, Default)]
pub struct SettingsQuery {
    #[serde(default)]
    pub lang: Option<String>,
    /// The result of the last action: shown as a line above the table.
    #[serde(default)]
    pub added: Option<String>,
    #[serde(default)]
    pub failed: Option<String>,
    /// Saved, without details.
    #[serde(default)]
    pub saved: Option<String>,
    /// The second-factor secret during setup: until it is confirmed with a code
    /// it is stored nowhere.
    #[serde(default)]
    pub totp: Option<String>,
    /// The code did not match on confirmation.
    #[serde(default)]
    pub bad: Option<String>,
    /// Backup codes: shown exactly once, right after turning on.
    #[serde(default)]
    pub codes: Option<String>,
    /// A site key was just created: show it, the only time.
    #[serde(default)]
    pub apikey: Option<String>,
    /// A webhook secret was just issued: show it, the only time.
    #[serde(default)]
    pub hook: Option<String>,
    /// The assistant service whose form is open in its section.
    #[serde(default)]
    pub assist: Option<String>,
    /// Which rule is open for editing.
    #[serde(default, deserialize_with = "super::maybe")]
    pub rule: Option<i64>,
    /// The sender address for a new rule, when it is created from an email.
    #[serde(default)]
    pub rule_from: String,
    /// A rule was applied to mail that already arrived: how many emails it
    /// matched. `none` means there was nothing to apply it with.
    #[serde(default)]
    pub applied: Option<String>,
    /// On how many emails the action did not go through.
    #[serde(default, deserialize_with = "super::maybe")]
    pub fail: Option<i64>,
    /// The undo key of the last action and how the undo ended.
    #[serde(default)]
    pub undo: Option<String>,
    #[serde(default)]
    pub undone: Option<String>,
}

pub async fn page(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: axum::http::HeaderMap,
    axum::extract::Query(query): axum::extract::Query<SettingsQuery>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    let token = jar
        .get("mailrust_session")
        .map(|c| c.value().to_string())
        .unwrap_or_default();

    let lang = super::LangQuery {
        lang: query.lang.clone(),
    };
    let locale = resolve_locale(&jar, &headers, &lang);
    let ctx = page_context(locale, &jar);

    match build(&state, &user, &ctx, &query, &token) {
        Ok(html) => Html(html).into_response(),
        Err(e) => render_error(e),
    }
}

fn build(
    state: &AppState,
    user: &crate::store::users::User,
    ctx: &super::PageContext,
    query: &SettingsQuery,
    token: &str,
) -> Result<String> {
    let accounts = state.store.list_accounts(user.id)?;

    // The main mailbox: the one set, and until one is set, the first in order:
    // an email starts from it.
    let default_account = state
        .store
        .default_account(user.id)
        .ok()
        .flatten()
        .filter(|id| accounts.iter().any(|a| a.id == *id))
        .or_else(|| accounts.first().map(|a| a.id));

    // Whom a mailbox can be shared with: in hosting mode, one's own space only.
    let users = state.store.people_for(user).unwrap_or_default();

    let rows: Vec<AccountRow> = accounts
        .iter()
        .map(|a| AccountRow {
            id: a.id,
            is_default: Some(a.id) == default_account,
            grant: if a.by_grant() { a.auth.clone() } else { String::new() },
            grant_name: crate::oauth::provider(&a.auth).map(|p| p.name.to_string()).unwrap_or_default(),
            grant_revoked: a.by_grant()
                && state.store.oauth_grant(a.id).ok().flatten().is_some_and(|grant| !grant.failed.is_empty()),
            label: a.label.clone(),
            email: a.email.clone(),
            tone: super::shell::tone_of(a.id),
            imap: format!("{}:{}", a.imap_host, a.imap_port),
            smtp: format!("{}:{}", a.smtp_host, a.smtp_port),
            imap_cert: CertLine::of(a.imap_trust.as_deref(), &ctx.dict),
            smtp_cert: CertLine::of(a.smtp_trust.as_deref(), &ctx.dict),
            last_error: a
                .last_error
                .clone()
                .filter(|e| !e.trim().is_empty())
                .map(|e| crate::problem::unpack(&e, ctx.locale, &ctx.dict)),
            messages_line: crate::i18n::plural(
                &ctx.dict,
                "count_messages",
                state.store.count_account_messages(a.id).unwrap_or(0),
            ),
            // The mailbox quota. Shown only when the server reported it:
            // made-up percentages are worse than none: a person decides by them
            // whether to clean their mail or not.
            quota: state
                .store
                .quota_of(a.id)
                .ok()
                .flatten()
                .map(|(used, total)| {
                    let dict = &ctx.dict;
                    minijinja::context! {
                        used => crate::mailview::human_size(used as usize, dict),
                        total => crate::mailview::human_size(total as usize, dict),
                        percent => if total > 0 { (used * 100 / total).min(100) } else { 0 },
                        // Over ninety percent is already a reason to clean, not
                        // "some time later".
                        tight => total > 0 && used * 100 / total >= 90,
                    }
                }),
            signature: a.signature.clone(),
            dns: {
                // Domain records are taken from memory, and the page is not held up by them:
                // missing ones are fetched in the background; see `dns::peek`.
                let known = crate::dns::peek(&a.email);
                let check = known.clone().unwrap_or_default();
                minijinja::context! {
                    known => known.is_some(),
                    domain => check.domain.clone(),
                    ready => check.ready(),
                    missing => check.missing(),
                    spf => check.spf.clone().unwrap_or_default(),
                    dmarc => check.dmarc.clone().unwrap_or_default(),
                    dkim => check.dkim_selector.clone().unwrap_or_default(),
                    weak_dmarc => check.dmarc_is_none(),
                    mx => check.mx.len(),
                }
            },
            warmup: {
                let w = state.store.warmup_of(a.id).ok().flatten();
                let stats = state.store.warmup_stats(a.id, 14).unwrap_or_default();
                minijinja::context! {
                    enabled => w.as_ref().map(|w| w.enabled).unwrap_or(false),
                    daily_target => w.as_ref().map(|w| w.daily_target).unwrap_or(20),
                    today => w.as_ref().map(|w| w.today_quota()).unwrap_or(0),
                    sent => stats.sent,
                    handled => stats.handled,
                    spam => stats.spam,
                    replied => stats.replied,
                    spam_rate => stats.spam_rate(),
                }
            },
            vacation: {
                let v = state.store.vacation_of(a.id).unwrap_or_default();
                minijinja::context! {
                    enabled => v.enabled,
                    subject => v.subject,
                    body => v.body,
                    starts_at => v.starts_at.map(local_input).unwrap_or_default(),
                    ends_at => v.ends_at.map(local_input).unwrap_or_default(),
                }
            },
            aliases: state
                .store
                .list_aliases(user.id)
                .unwrap_or_default()
                .into_iter()
                .filter(|al| al.account_id == a.id)
                .map(|al| minijinja::context! { id => al.id, email => al.email, name => al.name })
                .collect(),
            people: state
                .store
                .account_people(a.id)
                .unwrap_or_default()
                .into_iter()
                .map(|(id, login, level)| PersonRow {
                    owner: id == a.user_id,
                    id,
                    login,
                    level,
                })
                .collect(),
            outsiders: {
                let inside: Vec<i64> = state
                    .store
                    .account_people(a.id)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|(id, _, _)| id)
                    .collect();
                users
                    .iter()
                    .filter(|u| u.is_active && !inside.contains(&u.id))
                    .map(|u| PersonRow {
                        id: u.id,
                        login: u.login.clone(),
                        level: String::new(),
                        owner: false,
                    })
                    .collect()
            },
        })
        .collect();

    let people: Vec<UserRow> = state
        .store
        .people_for(user)?
        .into_iter()
        .map(|u| UserRow {
            me: u.id == user.id,
            active: u.is_active,
            totp: state.store.totp_enabled(u.id).unwrap_or(false),
            id: u.id,
            login: u.login,
            admin: matches!(u.role, crate::store::models::Role::Admin),
        })
        .collect();


    // ── Second factor ────────────────────────────────────────────────
    // The secret lives in the page address until the person confirms it
    // with a code: until confirmation it must not be turned on: with a misconfigured
    // app they would lock themselves out.
    let totp_on = state.store.totp_enabled(user.id)?;
    // The key and backup codes do not travel in the address: there is only a mark that it is
    // time to show them; they themselves lie with us until the first showing.
    let setup = query
        .totp
        .as_ref()
        .and_then(|_| state.shown.setup(user.id))
        .unwrap_or_default();
    let security = minijinja::context! {
        on => totp_on,
        left => if totp_on { state.store.recovery_left(user.id)? } else { 0 },
        secret => setup.clone(),
        bad => query.bad.is_some(),
        qr => if setup.is_empty() {
            String::new()
        } else {
            qr_svg(&crate::totp::provisioning_url(&setup, &user.login, "mailrust"))
        },
        codes => query
            .codes
            .as_ref()
            .and_then(|_| state.shown.take_codes(user.id))
            .unwrap_or_default(),
    };

    // Signing in to a mailbox without a password: which services are set up. Application data
    // is seen only by the administrator, and the secret does not come back to the page:
    // only the fact that it exists.
    let grants = {
        let is_admin = matches!(user.role, crate::store::models::Role::Admin);
        let services: Vec<minijinja::Value> = crate::oauth::PROVIDERS
            .iter()
            .map(|provider| {
                let (client_id, tenant) = if is_admin { state.store.oauth_app_shown(provider.id) } else { Default::default() };
                minijinja::context! {
                    id => provider.id,
                    name => provider.name,
                    ready => state.store.oauth_ready(provider.id),
                    client_id => client_id,
                    tenant => tenant,
                }
            })
            .collect();
        minijinja::context! {
            any => crate::oauth::PROVIDERS.iter().any(|provider| state.store.oauth_ready(provider.id)),
            services => services,
            redirect => crate::oauth::redirect_uri(),
        }
    };

    // Site keys: the key itself is visible once, right after creation.
    let api = {
        let accounts = state.store.list_accounts(user.id)?;
        let keys: Vec<minijinja::Value> = state
            .store
            .api_keys_of(user.id)?
            .into_iter()
            .map(|key| {
                minijinja::context! {
                    id => key.id,
                    name => key.name,
                    prefix => key.prefix,
                    mailbox => accounts.iter().find(|a| a.id == key.account_id).map(|a| a.email.clone()).unwrap_or_default(),
                    used => key.used_today,
                    limit => key.daily_limit,
                    leads => key.leads,
                    last => key.last_used_at.map(|at| crate::when::brief(at, &ctx.dict)).unwrap_or_default(),
                }
            })
            .collect();
        let sends: Vec<minijinja::Value> = state
            .store
            .api_sends_of(user.id, 12)?
            .into_iter()
            .map(|send| {
                let fate = if !send.bounce.is_empty() {
                    "bounced"
                } else if send.failed.is_some() {
                    "failed"
                } else if send.sent_at.is_some() {
                    "sent"
                } else {
                    "queued"
                };
                minijinja::context! {
                    to => send.to_addr,
                    subject => send.subject,
                    when => crate::when::brief(send.queued_at, &ctx.dict),
                    fate => fate,
                }
            })
            .collect();
        minijinja::context! {
            fresh => query.apikey.as_ref().and_then(|_| state.shown.take_key(user.id)).unwrap_or_default(),
            keys => keys,
            sends => sends,
            boxes => accounts
                .iter()
                .filter(|a| state.store.may_write(user.id, a.id).unwrap_or(false))
                .map(|a| minijinja::context! { id => a.id, label => a.email.clone(), tone => super::shell::tone_of(a.id) })
                .collect::<Vec<_>>(),
            base => crate::outreach::public_base(),
        }
    };

    let snippets: Vec<minijinja::Value> = state
        .store
        .list_snippets(user.id)?
        .into_iter()
        .map(|s| minijinja::context! { id => s.id, title => s.title, body => s.body, uses => s.uses })
        .collect();

    let pgp_keys: Vec<minijinja::Value> = state
        .store
        .list_pgp_keys(user.id)?
        .into_iter()
        .map(|k| {
            minijinja::context! {
                id => k.id,
                email => k.email,
                label => k.label,
                // The fingerprint is split into groups of four characters: it is compared by eye,
                // and a solid forty-character string cannot be compared by eye.
                fingerprint => k.fingerprint
                    .as_bytes()
                    .chunks(4)
                    .map(|c| String::from_utf8_lossy(c).to_string())
                    .collect::<Vec<_>>()
                    .join(" "),
                own => k.own,
                public_key => k.public_key,
            }
        })
        .collect();

    let template = state.templates.get_template("settings.html")?;
    Ok(template.render(minijinja::context! {
        t => ctx.dict.clone(),
        // The panel is one for all screens: without this list saved searches
        // would disappear on going to the settings or the calendar.
        // Database copies: when they were taken and how much they weigh.
        backups => crate::backup::list(&state.data_dir)
            .unwrap_or_default()
            .into_iter()
            .map(|(path, made_at, size)| minijinja::context! {
                name => path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(),
                when => crate::when::full(made_at, &ctx.dict),
                size => crate::mailview::human_size(size as usize, &ctx.dict),
            })
            .collect::<Vec<_>>(),

        // The server owner or an ordinary person: it decides which
        // sections to show at all. Rights are checked on the server too, but
        // a button that will answer "no rights" is a promise the
        // interface does not keep.
        is_admin => matches!(user.role, crate::store::models::Role::Admin),
        // Signs in with the mailbox: the password is the mailbox's, changed at the host.
        mailbox_person => user.mailbox,
        security => security,
        grants => grants,
        api => api,
        snippets => snippets,
        pgp_keys => pgp_keys,
        locale => ctx.locale,
        locales => ctx.locales.clone(),
        asset_version => super::asset_version(),
        look => ctx.look,
        shell => super::shell::build(state, user, ctx, "settings"),
        boxes => rows,
        people => people,
        labels => state.store.list_labels(user.id)?.into_iter().map(|l| minijinja::context! {
            id => l.id,
            name => l.name,
            tone => super::shell::tone_of(l.id),
        }).collect::<Vec<_>>(),
        rules => state.store.list_rules(user.id)?.into_iter().map(|r| minijinja::context! {
            id => r.id,
            name => r.name,
            enabled => r.enabled,
            match_all => r.match_all,
            conditions => r.conditions.iter().map(|c| minijinja::context! {
                field => c.field.as_str(),
                op => c.op.clone(),
                value => c.value.clone(),
            }).collect::<Vec<_>>(),
            act_read => r.act_read,
            act_flag => r.act_flag,
            act_label => r.act_label,
            act_move => r.act_move,
            act_forward => r.act_forward,
            act_reply => r.act_reply,
            // Whether there is something to sort already arrived mail with: forwarding and
            // replying with a template are not applied to old emails.
            files_mail => r.files_mail(),
        }).collect::<Vec<_>>(),
        rule_form => rule_form(state, user.id, query),
        // What a rule can reply with: "do not reply" and the person's templates,
        // right away as a list to choose from.
        rule_replies => std::iter::once(minijinja::context! {
            value => "",
            label => ctx.dict.get("rule_reply_none").cloned().unwrap_or_default(),
        })
        .chain(state.store.list_snippets(user.id).unwrap_or_default().into_iter().map(|s| minijinja::context! {
            value => s.id.to_string(),
            label => s.title,
        }))
        .collect::<Vec<_>>(),
        // A rule was applied to mail that already arrived: how it ended.
        applied => query.applied.clone().unwrap_or_default(),
        fail => query.fail.filter(|n| *n > 0),
        revert => query
            .undo
            .as_deref()
            .and_then(|token| state.undo.offer(user.id, token))
            .map(|offer| minijinja::context! {
                token => offer.token,
                label => ctx.dict.get(&offer.label_key).cloned().unwrap_or_else(|| offer.label_key.clone()),
                count => offer.count,
            }),
        undone => query.undone.clone().unwrap_or_default(),
        // Which emails to wake for: all, or only emails from people.
        notify_all => state.store.notify_all(user.id),
        // Whether to remove processed bounces, complaints and reports from the inbox.
        tidy_service => state.store.tidies_service(user.id),
        hooks => hooks_view(state, user, query, ctx)?,
        sessions => state.store.list_sessions(user.id, token)?.into_iter().map(|s| {
            minijinja::context! {
                current => s.current,
                // From the browser string we take only what tells a person something:
                // the full string is a couple of dozen versions in a row.
                device => short_agent(&s.user_agent, &ctx.dict),
                ip => s.ip,
                seen => crate::when::full(s.last_seen_at, &ctx.dict),
            }
        }).collect::<Vec<_>>(),

        // Single sign-on: whether it is set up and whether the service account is linked
        // to the person.
        sso => {
            let shown = state.store.sso_shown();
            let link = state.store.sso_link(user.id).ok().flatten();
            minijinja::context! {
                ready => shown.ready,
                label => shown.label,
                // The session token for the "link" link; see `sso::link_key`.
                key => super::sso::link_key(token),
                linked => link.is_some(),
                email => link.as_ref().map(|link| link.email.clone()).unwrap_or_default(),
                since => link.as_ref().map(|link| crate::when::brief(link.linked_at, &ctx.dict)),
                used => link.as_ref().and_then(|link| link.last_used_at).map(|at| crate::when::brief(at, &ctx.dict)),
            }
        },

        // Passkeys: what it is named, when it was added and when it was used to sign in.
        passkeys => state.store.passkeys(user.id)?.into_iter().map(|key| minijinja::context! {
            id => key.id,
            name => key.name,
            added => crate::when::brief(key.created_at, &ctx.dict),
            used => key.last_used_at.map(|at| crate::when::brief(at, &ctx.dict)),
        }).collect::<Vec<_>>(),

        // A server certificate question the person has not answered yet.
        trust_ask => state.shown.question(user.id).map(|q| TrustAsk::of(&q, &accounts)),

        // The assistant: whether it is connected and which model it writes with. The key itself
        // does not come back to the page: only the fact that it exists.
        assistant => assistant_view(&state, &user, query.assist.as_deref().unwrap_or(""), &ctx.dict),

        // The result of the last action. Our own messages come as a dictionary key
        // and are translated here; foreign ones (a mail server's answer) as they are.
        added => query
            .added
            .as_deref()
            .map(|text| ctx.dict.get(text).cloned().unwrap_or_else(|| text.to_string()))
            .or_else(|| query.saved.is_some().then(|| ctx.dict.get("settings_saved").cloned().unwrap_or_default()))
            .unwrap_or_default(),
        failed => query
            .failed
            .as_deref()
            .map(|text| ctx.dict.get(text).cloned().unwrap_or_else(|| text.to_string()))
            .unwrap_or_default(),
    })?)
}

#[derive(Debug, Deserialize)]
pub struct AddForm {
    pub email: String,
    pub password: String,
    /// Manual settings. Empty ones mean we find them ourselves.
    #[serde(default)]
    pub imap_host: String,
    #[serde(default)]
    pub imap_port: String,
    #[serde(default)]
    pub smtp_host: String,
    #[serde(default)]
    pub smtp_port: String,
}

impl AddForm {
    /// What the person asks to connect: without extra spaces, ports as numbers.
    fn wish(&self) -> Wish {
        let host = |value: &str| Some(value.trim().to_string()).filter(|v| !v.is_empty());

        let imap = host(&self.imap_host)
            .map(|name| (name, self.imap_port.trim().parse().unwrap_or(993)));

        // An outgoing server without a name but with a port is the same server that
        // receives, only the port differs.
        let smtp = match (host(&self.smtp_host), self.smtp_port.trim().parse::<u16>().ok()) {
            (Some(name), port) => Some((name, port.unwrap_or(465))),
            (None, Some(port)) => imap.as_ref().map(|(name, _)| (name.clone(), port)),
            (None, None) => None,
        };

        Wish {
            address: self.email.trim().to_string(),
            password: self.password.clone(),
            imap,
            smtp,
        }
    }
}

/// Connecting one mailbox.
pub async fn add(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::Form(form): axum::Form<AddForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    let trusted = state.store.trusted_prints(user.id).unwrap_or_default();
    let batch = connect_many(&state, &user, vec![form.wish()], &trusted).await;

    finish_batch(&state, user.id, batch, HashSet::new())
}

/// How an attempt to connect a mailbox ended.
enum Added {
    Done {
        folders: usize,
        /// Why sending was not checked. The mailbox is connected anyway.
        sending: Option<String>,
    },
    /// The server presented an unknown self-signed certificate: without the person's answer
    /// we go no further.
    Ask(Vec<Unknown>),
}

async fn connect_one(
    state: &AppState,
    user: &crate::store::users::User,
    wish: &Wish,
    trusted: &HashSet<String>,
) -> Result<Added> {
    anyhow::ensure!(wish.address.contains('@'), crate::i18n::told("told_address"));

    // The same mailbox a second time means every email twice in the common list.
    // It happens more easily than it seems: the form was submitted with a double click or
    // the list was pasted again.
    let already = state
        .store
        .list_accounts(user.id)?
        .iter()
        .any(|a| a.user_id == user.id && a.email.eq_ignore_ascii_case(&wish.address));
    anyhow::ensure!(!already, crate::i18n::told("told_mailbox_twice"));

    let found = match crate::autoconfig::discover(wish, trusted).await? {
        Outcome::Found(found) => found,
        Outcome::Ask(unknown) => return Ok(Added::Ask(unknown)),
    };

    let sending = found.smtp_problem.as_ref().map(super::explain);
    let email = wish.address.clone();
    crate::audit::note(&state.store, Some(user), "box_added", &email, "");

    state.store.create_account(
        &state.key,
        &NewAccount {
            user_id: user.id,
            label: email.clone(),
            email: email.clone(),
            color: String::new(),
            imap_host: found.imap_host,
            imap_port: found.imap_port,
            imap_security: found.imap_security,
            imap_user: email.clone(),
            imap_password: wish.password.clone(),
            smtp_host: found.smtp_host,
            smtp_port: found.smtp_port,
            smtp_security: found.smtp_security,
            smtp_user: email,
            smtp_password: wish.password.clone(),
            imap_trust: found.imap_trust,
            smtp_trust: found.smtp_trust,
        },
    )?;

    Ok(Added::Done {
        folders: found.folders,
        sending,
    })
}

/// The result of connecting several mailboxes.
#[derive(Default)]
struct Batch {
    /// How many are connected.
    ok: usize,
    /// A line about the single connected one: "address · 12 folders".
    single: String,
    errors: Vec<String>,
    /// Mailboxes waiting for a certificate answer, and the certificates themselves.
    waiting: Vec<Wish>,
    unknown: Vec<Unknown>,
}

async fn connect_many(
    state: &AppState,
    user: &crate::store::users::User,
    wishes: Vec<Wish>,
    trusted: &HashSet<String>,
) -> Batch {
    let mut batch = Batch::default();

    for wish in wishes {
        match connect_one(state, user, &wish, trusted).await {
            Ok(Added::Done { folders, sending }) => {
                batch.ok += 1;
                batch.single = format!(
                    "{} · {}",
                    wish.address,
                    crate::i18n::count("count_folders", folders as i64)
                );
                if let Some(reason) = sending {
                    batch.errors.push(format!(
                        "{}: {} — {reason}",
                        wish.address,
                        crate::i18n::word("settings_sending_unchecked")
                    ));
                }
            }
            Ok(Added::Ask(unknown)) => {
                for cert in unknown {
                    if !batch.unknown.contains(&cert) {
                        batch.unknown.push(cert);
                    }
                }
                batch.waiting.push(wish);
            }
            Err(e) => batch
                .errors
                .push(format!("{}: {}", wish.address, super::explain(&e))),
        }
    }

    batch
}

/// Answers the person about connecting: what went in, what did not, what needs asking.
fn finish_batch(state: &AppState, user_id: i64, batch: Batch, accepted: HashSet<String>) -> Response {
    let mut query: Vec<String> = Vec::new();

    if batch.ok == 1 {
        query.push(format!("added={}", urlencode(&batch.single)));
    } else if batch.ok > 1 {
        query.push(format!(
            "added={}",
            urlencode(&format!("{} {}", crate::i18n::word("bulk_connected"), batch.ok))
        ));
    }
    if !batch.errors.is_empty() {
        query.push(format!("failed={}", urlencode(&batch.errors.join(" · "))));
    }

    // An unknown certificate: the action is postponed until the answer, and the page
    // opens on the question itself.
    let anchor = if batch.waiting.is_empty() {
        "mailboxes"
    } else {
        state.shown.put_question(
            user_id,
            Question {
                held: Held::Add(batch.waiting),
                unknown: batch.unknown,
                accepted,
            },
        );
        "trust"
    };

    let query = if query.is_empty() { String::new() } else { format!("?{}", query.join("&")) };
    Redirect::to(&format!("/settings{query}#{anchor}")).into_response()
}

#[derive(Debug, Deserialize)]
pub struct BulkForm {
    pub list: String,
}

/// Connecting as a list: an "address password" line per mailbox.
///
/// Forty-five domains through the form one by one are forty-five rounds.
/// Here they connect in one move, and the result comes as a table:
/// which went in, which did not and why.
pub async fn add_bulk(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::Form(form): axum::Form<BulkForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    let mut wishes = Vec::new();
    let mut unreadable = Vec::new();

    for line in form.list.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }

        // The separator may be a space, a tab or a colon: people
        // copy lists from different places, and there is nothing to nitpick here.
        match line.split_once([' ', '\t', ':', ';', ',']) {
            Some((email, rest)) => wishes.push(Wish {
                address: email.trim().to_string(),
                password: rest.trim().to_string(),
                imap: None,
                smtp: None,
            }),
            None => unreadable.push(format!("{line}: {}", crate::i18n::word("bulk_no_password"))),
        }
    }

    let trusted = state.store.trusted_prints(user.id).unwrap_or_default();
    let mut batch = connect_many(&state, &user, wishes, &trusted).await;
    batch.errors.splice(0..0, unreadable);

    // A list always gets a numeric result, even if it has one mailbox.
    if batch.ok == 1 {
        batch.single = format!("{} 1", crate::i18n::word("bulk_connected"));
    }

    finish_batch(&state, user.id, batch, HashSet::new())
}

/// An answer to a certificate question.
#[derive(Debug, Deserialize)]
pub struct TrustForm {
    #[serde(default)]
    pub action: String,
    /// The fingerprints the person saw on screen, separated by commas.
    #[serde(default)]
    pub seen: String,
}

/// The person answered whether to trust a certificate: we finish what was postponed.
pub async fn trust_answer(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::Form(form): axum::Form<TrustForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    let Some(question) = state.shown.take_question(user.id) else {
        // The question is stale or was already answered in a neighbouring tab.
        return back_failed("mailboxes", &crate::i18n::word("trust_expired"));
    };

    if form.action != "accept" {
        return Redirect::to("/settings#mailboxes").into_response();
    }

    // People agree to what they saw. If the question changed in the meantime
    // (another tab, another mailbox), we show the new one instead of accepting
    // it blindly.
    let shown: HashSet<&str> = form.seen.split(',').map(str::trim).filter(|p| !p.is_empty()).collect();
    let asked: HashSet<&str> = question.unknown.iter().map(|u| u.fingerprint.as_str()).collect();
    if shown != asked {
        state.shown.put_question(user.id, question);
        return Redirect::to("/settings#trust").into_response();
    }

    let mut accepted = question.accepted;
    accepted.extend(question.unknown.iter().map(|u| u.fingerprint.clone()));

    let mut trusted = state.store.trusted_prints(user.id).unwrap_or_default();
    trusted.extend(accepted.iter().cloned());

    match question.held {
        Held::Add(wishes) => {
            let batch = connect_many(&state, &user, wishes, &trusted).await;
            finish_batch(&state, user.id, batch, accepted)
        }
        Held::Recheck(account_id) => recheck_reply(&state, &user, account_id, &trusted, accepted).await,
        Held::Migrate(source) => migrate_reply(&state, &user, source, &trusted, accepted).await,
    }
}

/// Gets acquainted with a mailbox's servers again and records what to trust.
///
/// Needed when the certificate on the server changed: the pinned fingerprint
/// no longer matches, and the mailbox stands with an error until the person looks
/// at the new one. `Some` means there is something to ask about.
async fn recheck(
    state: &AppState,
    user: &crate::store::users::User,
    account_id: i64,
    trusted: &HashSet<String>,
) -> anyhow::Result<Option<Vec<Unknown>>> {
    anyhow::ensure!(
        state.store.access_level(user.id, account_id)?.as_deref() == Some("manage"),
        crate::i18n::told("told_no_rights")
    );
    let account = account_of(state, user, account_id)?;

    // What is already accepted on this mailbox stays accepted, whichever of
    // those with access pressed the button.
    let mut trusted = trusted.clone();
    for stored in [&account.imap_trust, &account.smtp_trust].into_iter().flatten() {
        if crate::trust::is_print(stored) {
            trusted.insert(stored.to_lowercase());
        }
    }

    let imap = Endpoint::imap(&account);
    let smtp = Endpoint::smtp(&account);

    let imap_verdict = crate::trust::judge(
        crate::trust::observe(&imap)
            .await
            .with_context(|| format!("cannot reach {}", imap.address()))?
            .as_ref(),
        &trusted,
    );

    // Sending may not answer: then nothing changes for it.
    let smtp_verdict = match crate::trust::observe(&smtp).await {
        Ok(seen) => Some(crate::trust::judge(seen.as_ref(), &trusted)),
        Err(e) => {
            tracing::info!("{}: SMTP server {} does not respond: {e:#}", account.email, smtp.address());
            None
        }
    };

    let mut unknown = Vec::new();
    if let Verdict::Ask(fingerprint) = &imap_verdict {
        unknown.push(Unknown { endpoint: imap.clone(), fingerprint: fingerprint.clone() });
    }
    if let Some(Verdict::Ask(fingerprint)) = &smtp_verdict {
        unknown.push(Unknown { endpoint: smtp.clone(), fingerprint: fingerprint.clone() });
    }
    if !unknown.is_empty() {
        return Ok(Some(unknown));
    }

    state.store.set_imap_trust(account.id, imap_verdict.stored().as_deref())?;
    if let Some(verdict) = smtp_verdict {
        state.store.set_smtp_trust(account.id, verdict.stored().as_deref())?;
    }

    // The error the mailbox stood with concerned the previous certificate;
    // and a live connection holds the previous decision: let the pool bring up a new one.
    state.store.set_account_error(account.id, None).ok();
    state.imap.forget(account.id).await;

    Ok(None)
}

async fn recheck_reply(
    state: &AppState,
    user: &crate::store::users::User,
    account_id: i64,
    trusted: &HashSet<String>,
    accepted: HashSet<String>,
) -> Response {
    let anchor = format!("mbox-{account_id}");

    match recheck(state, user, account_id, trusted).await {
        Ok(None) => Redirect::to(&format!(
            "/settings?added={}#{anchor}",
            urlencode(&crate::i18n::word("trust_checked"))
        ))
        .into_response(),
        Ok(Some(unknown)) => {
            state.shown.put_question(
                user.id,
                Question { held: Held::Recheck(account_id), unknown, accepted },
            );
            Redirect::to("/settings#trust").into_response()
        }
        Err(e) => back_failed(&anchor, &super::explain(&e)),
    }
}

#[derive(Debug, Deserialize)]
pub struct AccountAction {
    pub id: i64,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub signature: String,
    /// The mailbox's new password, for the `password` action.
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    pub action: String,
}

/// Editing a mailbox: the name, signature, password, disabling.
pub async fn account_action(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::Form(form): axum::Form<AccountAction>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    // The new password is first checked with a live connection: a saved
    // wrong password would look like "the mailbox broke" a minute later, when
    // the person has already left the page.
    if form.action == "password" {
        let anchor = format!("mbox-{}", form.id);
        let accounts = state.store.list_accounts(user.id).unwrap_or_default();
        let Some(account) = accounts.iter().find(|a| a.id == form.id) else {
            return back_failed(&anchor, "settings_no_rights");
        };

        // The server is trusted the same way as when the mailbox was connected: a new
        // password is no reason to get acquainted with the certificate again.
        let config = crate::imap::ImapConfig::new(&account.imap_host, &account.imap_user, &form.password)
            .with_port(account.imap_port)
            .with_security(account.imap_security)
            .with_trust(crate::trust::policy(account.imap_trust.as_deref()));

        return match crate::autoconfig::try_connect(&config).await {
            Ok(_) => match state
                .store
                .set_account_password(&state.key, user.id, form.id, &form.password)
            {
                Ok(()) => {
                    // The old connection holds the previous password: let the pool
                    // bring up a new one.
                    state.imap.forget(form.id).await;
                    crate::audit::note(&state.store, Some(&user), "box_password", &account.email, "");
                    back(&anchor)
                }
                Err(_) => back_failed(&anchor, "settings_no_rights"),
            },
            // The server did not let in because of the certificate: the password has nothing to do with it, and
            // saying "the password did not fit" would send the person to look
            // in the wrong place.
            Err(e) if crate::imap::tls::is_cert_refusal(&e) => back_failed(&anchor, &super::explain(&e)),
            Err(e) => {
                tracing::info!("new password for mailbox {} did not work: {e:#}", account.email);
                back_failed(&anchor, "settings_password_rejected")
            }
        };
    }

    // The certificate on the server changed: look at the new one and decide
    // whether to trust it.
    if form.action == "recheck" {
        let trusted = state.store.trusted_prints(user.id).unwrap_or_default();
        return recheck_reply(&state, &user, form.id, &trusted, HashSet::new()).await;
    }

    // What is being disconnected we learn before disconnecting: after it there is nobody to ask.
    let leaving = if form.action == "delete" {
        state.store.list_accounts(user.id).ok().and_then(|all| all.into_iter().find(|a| a.id == form.id)).map(|a| a.email)
    } else {
        None
    };
    let result = match form.action.as_str() {
        "delete" => disconnect(&state, user.id, form.id).await.inspect(|()| {
            crate::audit::note(&state.store, Some(&user), "box_removed", leaving.as_deref().unwrap_or(""), "");
        }),
        "rename" => state
            .store
            .rename_account(user.id, form.id, form.label.trim()),
        "signature" => state
            .store
            .set_signature(user.id, form.id, form.signature.trim_end()),
        "default" => state.store.set_default_account(user.id, form.id),
        _ => Ok(()),
    };

    let anchor = if form.action == "delete" { "mailboxes".to_string() } else { format!("mbox-{}", form.id) };

    // A refusal is shown: earlier it went only to the log, while the screen
    // said "saved" above a mailbox nothing happened to.
    match result {
        Ok(()) => back(&anchor),
        Err(e) => back_failed(&anchor, &super::explain(&e)),
    }
}


/// Disconnects a mailbox from its owner, entirely.
///
/// Together with the mailbox goes everything left of it outside the database: the live
/// connection and the downloaded emails on disk. A disconnected mailbox must not
/// leave correspondence behind. On the mail server the emails stay.
pub(super) async fn disconnect(state: &AppState, owner_id: i64, account_id: i64) -> anyhow::Result<()> {
    state.store.delete_account(owner_id, account_id)?;

    state.imap.forget(account_id).await;
    let bodies = state.data_dir.join("bodies").join(account_id.to_string());
    match std::fs::remove_dir_all(&bodies) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => tracing::warn!("mail of mailbox {account_id} not removed from disk: {e}"),
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
pub struct PersonForm {
    /// `create` (the default), `reset` a new password, `toggle`
    /// disable or bring back, `totp-off` remove the second step, `delete`
    /// erase a disabled record.
    #[serde(default)]
    pub action: String,
    #[serde(default)]
    pub id: i64,
    #[serde(default)]
    pub login: String,
    #[serde(default)]
    pub password: String,
}

/// Returning to the settings with a refusal. The reason is a dictionary key or ready
/// text (the dictionary does not know a mail server's answer).
fn back_failed(anchor: &str, reason: &str) -> Response {
    Redirect::to(&format!("/settings?failed={}#{anchor}", urlencode(reason))).into_response()
}

/// The shortest password we accept. Mail is open to the internet,
/// and eight characters are brute-forced in a reasonable time.
pub(super) const MIN_PASSWORD: usize = 10;

#[derive(Debug, Deserialize)]
pub struct PasswordForm {
    pub current: String,
    pub fresh: String,
}

/// Changing one's own password.
///
/// The previous password is mandatory: mail left open on someone else's desk
/// must not allow changing the password and locking out the owner. After the change all
/// other sessions close: a password is changed exactly when people
/// suspect someone else is using it.
pub async fn password(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::Form(form): axum::Form<PasswordForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    if !matches!(state.store.authenticate(&user.login, &form.current), Ok(Some(_))) {
        return back_failed("security", "password_wrong");
    }
    if form.fresh.chars().count() < MIN_PASSWORD {
        return back_failed("security", "password_short");
    }

    if let Err(e) = state.store.set_password(&user.login, &form.fresh) {
        tracing::warn!("password of {} not changed: {e:#}", user.login);
        return back_failed("security", &super::explain(&e));
    }

    let token = jar
        .get("mailrust_session")
        .map(|c| c.value().to_string())
        .unwrap_or_default();
    state.store.revoke_other_sessions(user.id, &token).ok();
    crate::audit::note(&state.store, Some(&user), "password_changed", "", "");

    Redirect::to("/settings?added=password_changed#security").into_response()
}

/// Creates a person. At first they have no mailboxes: access is granted separately
/// and one by one: "created an employee" and "gave them the keys to all mail" are
/// different decisions, and taking them with one click is not a good idea.
pub async fn add_person(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::Form(form): axum::Form<PersonForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    if !matches!(user.role, crate::store::models::Role::Admin) {
        return back_failed("people", "settings_no_rights");
    }

    let people = state.store.list_users().unwrap_or_default();
    let target = people.iter().find(|p| p.id == form.id);

    match form.action.as_str() {
        // A new password for a person, when they forgot theirs. Their sessions
        // close: they must sign in again with the new one.
        "reset" => {
            let Some(target) = target else {
                return back_failed("people", "people_missing");
            };
            if form.password.chars().count() < MIN_PASSWORD {
                return back_failed("people", "password_short");
            }
            if let Err(e) = state.store.set_password(&target.login, &form.password) {
                return back_failed("people", &super::explain(&e));
            }
            state.store.destroy_user_sessions(target.id).ok();
            // A reset answers both "forgot the password" and "someone else was in
            // the account": in the second case the stranger may have kept a passkey.
            if let Err(e) = state.store.drop_user_passkeys(target.id) {
                tracing::warn!("passkeys of {} not removed on reset: {e:#}", target.login);
            }
            // The calendar subscription address is also a way to look inside
            // without a password: on a reset it stops working.
            if let Err(e) = state.store.drop_calendar_feed(target.id) {
                tracing::warn!("calendar feed of {} not disconnected on reset: {e:#}", target.login);
            }
            // And the link to the sign-in service: the stranger may have linked their own.
            if let Err(e) = state.store.unlink_sso(target.id) {
                tracing::warn!("SSO link of {} not removed on reset: {e:#}", target.login);
            }
            crate::audit::note(&state.store, Some(&user), "person_reset", &target.login, "");
            back("people")
        }

        // Remove the second step: the person was left without a phone and without backup
        // codes. Otherwise they could be helped only by deleting the account
        // together with its settings. One's own second step is turned off at home, in
        // "Security": there the signed-in person is asked themselves.
        "totp-off" => {
            let Some(target) = target else {
                return back_failed("people", "people_missing");
            };
            if target.id == user.id {
                return back_failed("people", "people_not_self");
            }
            match state.store.disable_totp(target.id) {
                Ok(()) => {
                    crate::audit::note(&state.store, Some(&user), "person_totp_off", &target.login, "");
                    back("people")
                }
                Err(e) => back_failed("people", &super::explain(&e)),
            }
        }

        // Disable or bring back. Oneself and the last administrator
        // cannot be disabled: there would be nobody to manage.
        "toggle" => {
            let Some(target) = target else {
                return back_failed("people", "people_missing");
            };
            if target.id == user.id {
                return back_failed("people", "people_not_self");
            }
            let last_admin = matches!(target.role, crate::store::models::Role::Admin)
                && target.is_active
                && state.store.count_active_admins().unwrap_or(1) <= 1;
            if last_admin {
                return back_failed("people", "people_last_admin");
            }
            match state.store.set_user_active(target.id, !target.is_active) {
                Ok(()) => {
                    let action = if target.is_active { "person_disabled" } else { "person_enabled" };
                    crate::audit::note(&state.store, Some(&user), action, &target.login, "");
                    back("people")
                }
                Err(e) => back_failed("people", &super::explain(&e)),
            }
        }

        // Erase for good. Only a disabled record: between "works" and
        // "erased" there must be two clicks, not one, and a disabled one
        // can still be brought back, while an erased one cannot.
        "delete" => {
            let Some(target) = target else {
                return back_failed("people", "people_missing");
            };
            if target.id == user.id {
                return back_failed("people", "people_not_self");
            }
            if target.is_active {
                return back_failed("people", "people_delete_active");
            }

            // The person's own mailboxes are disconnected the same way they would do it themselves:
            // with the connection and the emails on disk.
            for account_id in state.store.owned_accounts(target.id).unwrap_or_default() {
                if let Err(e) = disconnect(&state, target.id, account_id).await {
                    return back_failed("people", &super::explain(&e));
                }
            }

            match state.store.delete_user(target.id) {
                Ok(()) => {
                    tracing::info!("{} deleted account {}", user.login, target.login);
                    crate::audit::note(&state.store, Some(&user), "person_deleted", &target.login, "");
                    back("people")
                }
                Err(e) => back_failed("people", &super::explain(&e)),
            }
        }

        _ => {
            let login = form.login.trim();
            if login.is_empty() {
                return back_failed("people", "people_login_empty");
            }
            if form.password.chars().count() < MIN_PASSWORD {
                return back_failed("people", "password_short");
            }
            if people.iter().any(|p| p.login.eq_ignore_ascii_case(login)) {
                return back_failed("people", "people_exists");
            }

            match state
                .store
                .create_user(login, &form.password, crate::store::models::Role::User)
            {
                Ok(_) => {
                    crate::audit::note(&state.store, Some(&user), "person_created", login, "");
                    back("people")
                }
                Err(e) => back_failed("people", &format!("{login}: {}", super::explain(&e))),
            }
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct AccessForm {
    pub account_id: i64,
    pub user_id: i64,
    #[serde(default)]
    pub level: String,
    #[serde(default)]
    pub action: String,
}

/// Grants and revokes access to a mailbox.
pub async fn access(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::Form(form): axum::Form<AccessForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    // Handing out access to a mailbox is the right of whoever manages it, and nobody
    // else's, even if they can see the mailbox read-only.
    let allowed = matches!(user.role, crate::store::models::Role::Admin)
        || state
            .store
            .access_level(user.id, form.account_id)
            .ok()
            .flatten()
            .as_deref()
            == Some("manage");

    if !allowed {
        return back_failed(&format!("mbox-{}", form.account_id), "settings_no_rights");
    }

    let result = if form.action == "revoke" {
        state.store.revoke_access(form.account_id, form.user_id)
    } else {
        state
            .store
            .grant_access(form.account_id, form.user_id, form.level.trim())
    };

    match result {
        Ok(()) => {
            // To whom and which mailbox: nothing is clear from ids in the log.
            let mailbox = state.store.every_account().ok().and_then(|all| all.into_iter().find(|a| a.id == form.account_id)).map(|a| a.email).unwrap_or_default();
            let person = state.store.list_users().ok().and_then(|all| all.into_iter().find(|p| p.id == form.user_id)).map(|p| p.login).unwrap_or_default();
            if form.action == "revoke" {
                crate::audit::note(&state.store, Some(&user), "access_revoked", &mailbox, &person);
            } else {
                crate::audit::note(&state.store, Some(&user), "access_granted", &mailbox, &format!("{person} · {}", form.level.trim()));
            }
            back(&format!("mbox-{}", form.account_id))
        }
        Err(e) => Redirect::to(&format!(
            "/settings?failed={}",
            urlencode(&super::explain(&e))
        ))
        .into_response(),
    }
}


/// How much a photo weighs. More is not needed: in the interface it is shown
/// thirty pixels in size.
const MAX_AVATAR: usize = 2 * 1024 * 1024;

/// Uploading a profile photo.
///
/// The image lies as a file next to the mail, and only the name stays in the database:
/// images inside SQLite bloat the file and go whole into every
/// backup, although they change once a year.
pub async fn upload_avatar(
    State(state): State<AppState>,
    jar: CookieJar,
    mut multipart: axum::extract::Multipart,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    // The refusal is said in words. Earlier an unfit file was skipped silently, and
    // the page answered "Saved" above a photo that had not changed.
    let mut saved = false;

    while let Ok(Some(field)) = multipart.next_field().await {
        if field.file_name().is_none() {
            continue;
        }

        let Ok(bytes) = field.bytes().await else { continue };
        if bytes.is_empty() || bytes.len() > MAX_AVATAR {
            continue;
        }

        // We check the content, not the extension: all kinds of things are sent
        // disguised as an image, and we later serve it to the browser.
        let Some(kind) = image_kind(&bytes) else { continue };

        // The name is new each time: the photo is served with a long cache, and under the previous
        // name the browser would show the previous face for a day.
        let name = format!("{}-{}.{kind}", user.id, chrono::Utc::now().timestamp());
        let dir = state.data_dir.join("avatars");
        if std::fs::create_dir_all(&dir).is_err() || std::fs::write(dir.join(&name), &bytes).is_err() {
            break;
        }

        let before = state.store.avatar_of(user.id).ok().flatten();
        if state.store.set_avatar(user.id, &name).is_ok() {
            saved = true;
            // Nobody will show the previous photo any more, and it needs no space.
            if let Some(old) = before.filter(|old| *old != name && safe_avatar_name(old)) {
                std::fs::remove_file(dir.join(old)).ok();
            }
        }
        break;
    }

    if saved {
        back("look")
    } else {
        back_failed("look", "avatar_bad")
    }
}

/// What image it is, by its first bytes. `None` means not an image of those
/// we show.
fn image_kind(bytes: &[u8]) -> Option<&'static str> {
    match bytes {
        b if b.starts_with(b"\x89PNG") => Some("png"),
        b if b.starts_with(&[0xFF, 0xD8, 0xFF]) => Some("jpg"),
        // RIFF is a common wrapper: sound and video live in it too.
        b if b.starts_with(b"RIFF") && b.get(8..12) == Some(b"WEBP".as_slice()) => Some("webp"),
        b if b.starts_with(b"GIF8") => Some("gif"),
        _ => None,
    }
}

/// A photo file name that we could have written ourselves. The name comes both from the address
/// and from the database: only such a name is let into a disk path.
fn safe_avatar_name(name: &str) -> bool {
    !name.is_empty()
        && !name.contains("..")
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
}

/// Serves a profile photo.
pub async fn avatar(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::extract::Path(name): axum::extract::Path<String>,
) -> Response {
    if current_user(&state, &jar).is_none() {
        return axum::http::StatusCode::NOT_FOUND.into_response();
    }

    // The name comes from the address: only what we ourselves
    // could have written is let into a path.
    if !safe_avatar_name(&name) {
        return axum::http::StatusCode::NOT_FOUND.into_response();
    }

    match std::fs::read(state.data_dir.join("avatars").join(&name)) {
        Ok(bytes) => {
            let mime = if name.ends_with(".png") {
                "image/png"
            } else if name.ends_with(".webp") {
                "image/webp"
            } else if name.ends_with(".gif") {
                "image/gif"
            } else {
                "image/jpeg"
            };
            (
                [
                    (axum::http::header::CONTENT_TYPE, mime),
                    (axum::http::header::CACHE_CONTROL, "private, max-age=86400"),
                ],
                bytes,
            )
                .into_response()
        }
        Err(_) => axum::http::StatusCode::NOT_FOUND.into_response(),
    }
}

/// Actions on labels: create, rename, remove.
///
/// One form for three actions, as with mailboxes: they share a subject, and
/// spreading them over three handlers means writing the same
/// rights check three times.
#[derive(Debug, Deserialize)]
pub struct LabelForm {
    pub action: String,
    #[serde(default)]
    pub id: i64,
    #[serde(default)]
    pub name: String,
}

pub async fn label_action(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::Form(form): axum::Form<LabelForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    let result = match form.action.as_str() {
        "create" => state.store.create_label(user.id, &form.name).map(|_| ()),
        "rename" => state.store.rename_label(user.id, form.id, &form.name),
        "delete" => state.store.delete_label(user.id, form.id),
        other => {
            tracing::warn!("unknown label action: {other}");
            Ok(())
        }
    };

    match result {
        Ok(()) => back("labels"),
        Err(e) => Redirect::to(&format!("/settings?failed={}", urlencode(&super::explain(&e))))
            .into_response(),
    }
}

/// Actions on rules.
#[derive(Debug, Deserialize)]
pub struct RuleForm {
    pub action: String,
    #[serde(default)]
    pub id: i64,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub field: Vec<String>,
    #[serde(default)]
    pub op: Vec<String>,
    #[serde(default)]
    pub value: Vec<String>,
    /// `all` means all conditions must match, `any` that any one is enough.
    #[serde(default)]
    pub match_all: Option<String>,
    #[serde(default)]
    pub act_read: Option<String>,
    #[serde(default)]
    pub act_flag: Option<String>,
    #[serde(default)]
    pub act_label: String,
    #[serde(default)]
    pub act_move: String,
    /// Which address to forward to.
    #[serde(default)]
    pub act_forward: String,
    /// Which template to reply with.
    #[serde(default)]
    pub act_reply: String,
}

pub async fn rule_action(
    State(state): State<AppState>,
    jar: CookieJar,
    // The extended extractor: the ordinary one understands one value per name,
    // while a rule now has several conditions, and all of them come under one
    // name. With the ordinary one only one of three conditions would get through.
    axum_extra::extract::Form(form): axum_extra::extract::Form<RuleForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    let result = match form.action.as_str() {
        "create" => state.store.create_rule(user.id, &rule_of(&form)).map(|_| ()),
        "update" => state.store.update_rule(user.id, form.id, &rule_of(&form)),
        "delete" => state.store.delete_rule(user.id, form.id),
        "toggle" => state.store.toggle_rule(user.id, form.id),
        // Apply to what has already arrived: a rule is created after looking
        // at the mail lying in the inbox, and people expect it to sort
        // that too, not only tomorrow's.
        "apply" => {
            let Ok(Some(rule)) = state.store.get_rule(user.id, form.id) else {
                return back("rules");
            };
            // The rule only forwards or replies: there is nothing to apply it to old mail
            // with. We say so instead of keeping quiet.
            if !rule.files_mail() {
                return Redirect::to("/settings?applied=none#rules").into_response();
            }
            let (matched, failed, token) = super::actions::apply_rule(&state, &user, &rule).await;
            let mut url = format!("/settings?applied={matched}");
            if failed > 0 {
                url.push_str(&format!("&fail={failed}"));
            }
            if let Some(token) = token {
                url.push_str(&format!("&undo={token}"));
            }
            url.push_str("#rules");
            return Redirect::to(&url).into_response();
        }
        other => {
            tracing::warn!("unknown rule action: {other}");
            Ok(())
        }
    };

    match result {
        Ok(()) => back("rules"),
        Err(e) => Redirect::to(&format!("/settings?failed={}", urlencode(&super::explain(&e))))
            .into_response(),
    }
}


#[derive(Debug, Deserialize)]
pub struct NotifyForm {
    /// `1` means notify about all emails, otherwise only about emails from people.
    #[serde(default)]
    pub all: String,
}

/// Which emails to wake the phone and the browser for.
pub async fn notify(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::Form(form): axum::Form<NotifyForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };
    if let Err(e) = state.store.set_notify_all(user.id, form.all == "1") {
        return Redirect::to(&format!("/settings?failed={}", urlencode(&super::explain(&e)))).into_response();
    }
    back("look")
}

/// A rule as the form sent it, both new and edited.
fn rule_of(form: &RuleForm) -> crate::store::rules::NewRule {
    crate::store::rules::NewRule {
        name: form.name.clone(),
        // The browser sends one value per condition row; extra empty rows
        // are sifted out by the storage itself.
        conditions: form
            .field
            .iter()
            .enumerate()
            .map(|(i, field)| {
                (
                    field.clone(),
                    form.op.get(i).cloned().unwrap_or_default(),
                    form.value.get(i).cloned().unwrap_or_default(),
                )
            })
            .collect(),
        match_all: form.match_all.as_deref() != Some("any"),
        // A checkbox comes only when ticked: its absence is exactly "no".
        act_read: form.act_read.is_some(),
        act_flag: form.act_flag.is_some(),
        act_label: form.act_label.trim().parse().ok().filter(|id| *id > 0),
        act_move: form.act_move.clone(),
        act_forward: form.act_forward.trim().to_string(),
        act_reply: form.act_reply.trim().parse().ok().filter(|id| *id > 0),
    }
}

/// How many condition rows the rule form has.
const RULE_SLOTS: usize = 3;

/// What the rule form is filled with: empty, an existing rule (editing) or
/// a sender address (the rule is created from an email).
///
/// There are always equally many condition rows: the template does not have to guess whether there is
/// a third.
fn rule_form(state: &AppState, user_id: i64, query: &SettingsQuery) -> minijinja::Value {
    let editing = query
        .rule
        .and_then(|id| state.store.get_rule(user_id, id).ok().flatten());

    let from = query.rule_from.trim();
    let mut slots: Vec<(String, String, String)> = match &editing {
        Some(rule) => rule
            .conditions
            .iter()
            .map(|c| (c.field.as_str().to_string(), c.op.clone(), c.value.clone()))
            .collect(),
        // From an email: the sender is already filled in, and must match exactly:
        // "contains" would also catch other similar addresses.
        None if from.contains('@') && from.len() <= 254 => vec![("from".into(), "equals".into(), from.to_lowercase())],
        None => Vec::new(),
    };
    // Extra conditions are not lost: a rule created not by this form may
    // have more than three.
    while slots.len() < RULE_SLOTS {
        slots.push(("from".into(), "contains".into(), String::new()));
    }

    minijinja::context! {
        id => editing.as_ref().map(|rule| rule.id).unwrap_or(0),
        // The form is expanded when the person came for it.
        open => editing.is_some() || !from.is_empty(),
        slots => slots
            .into_iter()
            .map(|(field, op, value)| minijinja::context! { field => field, op => op, value => value })
            .collect::<Vec<_>>(),
        match_all => editing.as_ref().map(|rule| rule.match_all).unwrap_or(true),
        act_read => editing.as_ref().is_some_and(|rule| rule.act_read),
        act_flag => editing.as_ref().is_some_and(|rule| rule.act_flag),
        act_label => editing.as_ref().and_then(|rule| rule.act_label).unwrap_or(0),
        act_move => editing.as_ref().map(|rule| rule.act_move.clone()).unwrap_or_default(),
        act_forward => editing.as_ref().map(|rule| rule.act_forward.clone()).unwrap_or_default(),
        act_reply => editing.as_ref().and_then(|rule| rule.act_reply).unwrap_or(0),
    }
}

/// The auto-reply for the time away.
#[derive(Debug, Deserialize)]
pub struct VacationForm {
    pub account_id: i64,
    #[serde(default)]
    pub enabled: Option<String>,
    #[serde(default)]
    pub subject: String,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub starts_at: String,
    #[serde(default)]
    pub ends_at: String,
}

pub async fn vacation(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::Form(form): axum::Form<VacationForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    // The auto-reply can be managed by whoever may write from this mailbox:
    // the auto-reply goes out in their name.
    match state.store.may_write(user.id, form.account_id) {
        Ok(true) => {}
        _ => return back(&format!("mbox-{}", form.account_id)),
    }

    let settings = crate::store::vacation::Vacation {
        enabled: form.enabled.is_some(),
        subject: form.subject.trim().to_string(),
        body: form.body.clone(),
        starts_at: parse_local(&form.starts_at),
        ends_at: parse_local(&form.ends_at),
    };

    if let Err(e) = state.store.set_vacation(form.account_id, &settings) {
        tracing::warn!("auto-responder not saved: {e:#}");
    }

    back(&format!("mbox-{}", form.account_id))
}

/// Aliases: create and remove.
#[derive(Debug, Deserialize)]
pub struct AliasForm {
    pub action: String,
    #[serde(default)]
    pub account_id: i64,
    #[serde(default)]
    pub id: i64,
    #[serde(default)]
    pub email: String,
    #[serde(default)]
    pub name: String,
}

pub async fn alias(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::Form(form): axum::Form<AliasForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    let result = match form.action.as_str() {
        "add" => match state.store.may_write(user.id, form.account_id) {
            Ok(true) => state.store.add_alias(form.account_id, &form.email, &form.name),
            _ => Ok(()),
        },
        "delete" => state.store.delete_alias(user.id, form.id),
        _ => Ok(()),
    };

    match result {
        Ok(()) => back(&format!("mbox-{}", form.account_id)),
        Err(e) => Redirect::to(&format!("/settings?failed={}", urlencode(&super::explain(&e))))
            .into_response(),
    }
}

/// Time from an input field. An empty field means "no limit".
fn parse_local(raw: &str) -> Option<i64> {
    use chrono::TimeZone;
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let naive = chrono::NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M").ok()?;
    crate::when::Local.from_local_datetime(&naive).single().map(|dt| dt.timestamp())
}


/// Closes all sessions except the current one.
pub async fn revoke_sessions(State(state): State<AppState>, jar: CookieJar) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    let token = jar
        .get("mailrust_session")
        .map(|c| c.value().to_string())
        .unwrap_or_default();

    match state.store.revoke_other_sessions(user.id, &token) {
        Ok(gone) => {
            tracing::info!("other sessions closed: {gone}");
            crate::audit::note(&state.store, Some(&user), "sessions_closed", "", &gone.to_string());
        }
        Err(e) => tracing::warn!("sessions not closed: {e:#}"),
    }

    back("security")
}


/// Mailbox warm-up: turn on, turn off, set the quota.
#[derive(Debug, Deserialize)]
pub struct WarmupForm {
    pub account_id: i64,
    #[serde(default)]
    pub enabled: Option<String>,
    #[serde(default, deserialize_with = "super::or_zero")]
    pub daily_target: i64,
}

pub async fn warmup(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::Form(form): axum::Form<WarmupForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    // A mailbox can be warmed up by whoever may write from it: warm-up is
    // sending emails in their name.
    match state.store.may_write(user.id, form.account_id) {
        Ok(true) => {}
        _ => return back(&format!("mbox-{}", form.account_id)),
    }

    let target = if form.daily_target > 0 { form.daily_target } else { 20 };

    if let Err(e) = state
        .store
        .set_warmup(form.account_id, form.enabled.is_some(), target)
    {
        tracing::warn!("warm-up not saved: {e:#}");
    }

    back(&format!("mbox-{}", form.account_id))
}

/// The second factor: turn on, confirm, turn off.
#[derive(Debug, Deserialize)]
pub struct TotpForm {
    pub action: String,
    #[serde(default)]
    pub code: String,
}

pub async fn totp(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::Form(form): axum::Form<TotpForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    match form.action.as_str() {
        // We show the secret and wait for confirmation with a code. Turning it on at once
        // is not allowed: a person whose app is misconfigured
        // would lock themselves out.
        "begin" => {
            let secret = match crate::totp::new_secret() {
                Ok(s) => s,
                Err(e) => return render_error(e),
            };
            // The key stays with us; only a "setup in progress" mark goes into the address:
            // the address settles in the browser history and in the web server
            // log; see `once`.
            state.shown.put_setup(user.id, secret);
            Redirect::to("/settings?totp=1#security").into_response()
        }

        "confirm" => {
            // We take our own key, not the one from the form: one that came with the form
            // could be anybody's.
            let Some(secret) = state.shown.setup(user.id) else {
                return Redirect::to("/settings#security").into_response();
            };

            if !crate::totp::verify(&secret, &form.code, crate::totp::seconds_now()) {
                return Redirect::to("/settings?totp=1&bad=1#security").into_response();
            }

            match state.store.enable_totp(&state.key, user.id, &secret) {
                // Backup codes are shown once, right after
                // turning on. There is no second chance to see them: the database
                // holds only hashes.
                Ok(codes) => {
                    state.shown.clear_setup(user.id);
                    state.shown.put_codes(user.id, codes);
                    crate::audit::note(&state.store, Some(&user), "totp_on", "", "");
                    Redirect::to("/settings?codes=1#security").into_response()
                }
                Err(e) => render_error(e),
            }
        }

        "disable" => match state.store.disable_totp(user.id) {
            Ok(()) => {
                crate::audit::note(&state.store, Some(&user), "totp_off", "", "");
                Redirect::to("/settings#security").into_response()
            }
            Err(e) => render_error(e),
        },

        _ => Redirect::to("/settings#security").into_response(),
    }
}


/// Draws a QR code right into the markup.
///
/// There is nothing to serve as an image: a file with the secret on disk or a separate route
/// would have to be protected from other eyes. An SVG inserted into the page lives
/// exactly as long as the page is open.
fn qr_svg(data: &str) -> String {
    use qrcode::QrCode;
    use qrcode::render::svg;

    match QrCode::new(data.as_bytes()) {
        Ok(code) => code
            .render::<svg::Color>()
            .min_dimensions(190, 190)
            .quiet_zone(true)
            // Dark interface: black on white is kept as is:
            // scanners expect exactly this contrast, and recolouring the QR
            // for the theme breaks recognition on half of the phones.
            .dark_color(svg::Color("#0d0f12"))
            .light_color(svg::Color("#ffffff"))
            .build(),
        Err(e) => {
            tracing::warn!("QR code not built: {e:#}");
            String::new()
        }
    }
}

/// Templates for frequent replies: add, insert, remove.
#[derive(Debug, Deserialize)]
pub struct SnippetForm {
    pub action: String,
    #[serde(default)]
    pub id: i64,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub body: String,
}

/// A person's webhooks, for the settings section: each with its own log.
fn hooks_view(
    state: &AppState,
    user: &crate::store::users::User,
    query: &SettingsQuery,
    ctx: &super::PageContext,
) -> anyhow::Result<minijinja::Value> {
    use crate::store::hooks::KINDS;

    let list: Vec<minijinja::Value> = state
        .store
        .webhooks_of(user.id)?
        .into_iter()
        .map(|hook| {
            let calls = state.store.calls_of(hook.id, 8).unwrap_or_default();
            let last = calls.first().cloned();
            let state_key = match (hook.active, hook.paused_why.as_str(), last.as_ref()) {
                (false, "failing", _) => "failing",
                (false, _, _) => "off",
                (true, _, Some(call)) if call.delivered_at.is_none() && call.attempts > 0 => "trouble",
                (true, _, _) => "on",
            };
            minijinja::context! {
                id => hook.id,
                name => hook.name.clone(),
                url => hook.url.clone(),
                // Whose name is in the row heading: one's own, and without it the address.
                title => if hook.name.is_empty() { hook.url.clone() } else { hook.name.clone() },
                kinds => hook.events.clone(),
                active => hook.active,
                state => state_key,
                calls => calls
                    .iter()
                    .map(|call| minijinja::context! {
                        event => call.event.clone(),
                        when => crate::when::brief(call.created_at, &ctx.dict),
                        // How it ended: delivered, waiting for a retry or dropped.
                        fate => if call.delivered_at.is_some() { "ok" } else if call.next_at.is_some() { "wait" } else { "lost" },
                        attempts => call.attempts,
                        status => call.status,
                        error => call.error.clone(),
                    })
                    .collect::<Vec<_>>(),
            }
        })
        .collect();
    Ok(minijinja::context! {
        fresh => query.hook.as_ref().and_then(|_| state.shown.take_hook(user.id)).unwrap_or_default(),
        list => list,
        kinds => KINDS.to_vec(),
        full => state.store.webhooks_of(user.id)?.len() as i64 >= crate::store::hooks::MAX_HOOKS,
    })
}

#[derive(Debug, Deserialize)]
pub struct HookForm {
    pub action: String,
    #[serde(default, deserialize_with = "super::or_zero")]
    pub id: i64,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub url: String,
    /// Event kinds: a field per ticked checkbox.
    #[serde(default)]
    pub kind: Vec<String>,
}

/// Webhooks: create, test, turn off and on, change the secret,
/// remove.
pub async fn hook(
    State(state): State<AppState>,
    jar: CookieJar,
    axum_extra::extract::Form(form): axum_extra::extract::Form<HookForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };
    let failed = |text: String| Redirect::to(&format!("/settings?failed={}#hooks", urlencode(&text))).into_response();
    let said = |key: &str| Redirect::to(&format!("/settings?added={key}#hooks")).into_response();
    let mine = |id: i64| state.store.webhooks_of(user.id).ok().and_then(|list| list.into_iter().find(|hook| hook.id == id));

    match form.action.as_str() {
        "create" => {
            // The address is checked before recording: a webhook into the internal network or over
            // an open channel is not created at all.
            if let Err(e) = crate::hooks::check_url(&form.url) {
                return failed(super::explain(&e));
            }
            match state.store.create_webhook(&state.key, user.id, &form.name, &form.url, &form.kind) {
                Ok((_, secret)) => {
                    // The secret does not travel in the address: the address stays in the browser
                    // history and in the web server log.
                    state.shown.put_hook(user.id, secret);
                    crate::audit::note(&state.store, Some(&user), "hook_created", form.url.trim(), form.name.trim());
                    Redirect::to("/settings?hook=1#hooks").into_response()
                }
                Err(e) => failed(super::explain(&e)),
            }
        }
        "rotate" => match state.store.rotate_webhook(&state.key, user.id, form.id) {
            Ok(Some(secret)) => {
                state.shown.put_hook(user.id, secret);
                crate::audit::note(&state.store, Some(&user), "hook_rotated", &mine(form.id).map(|hook| hook.url).unwrap_or_default(), "");
                Redirect::to("/settings?hook=1#hooks").into_response()
            }
            Ok(None) => Redirect::to("/settings#hooks").into_response(),
            Err(e) => failed(super::explain(&e)),
        },
        "ping" => match mine(form.id) {
            Some(hook) if hook.active => match crate::hooks::ping(&state.store, &hook) {
                Ok(_) => said("hooks_ping_sent"),
                Err(e) => failed(super::explain(&e)),
            },
            Some(_) => failed(crate::i18n::word("hooks_ping_off")),
            None => Redirect::to("/settings#hooks").into_response(),
        },
        "on" | "off" => {
            if let Err(e) = state.store.set_webhook_active(user.id, form.id, form.action == "on") {
                tracing::warn!("webhook {} not toggled: {e:#}", form.id);
            }
            Redirect::to("/settings?saved=1#hooks").into_response()
        }
        "drop" => {
            let gone = mine(form.id).map(|hook| hook.url).unwrap_or_default();
            match state.store.drop_webhook(user.id, form.id) {
                Ok(true) => crate::audit::note(&state.store, Some(&user), "hook_dropped", &gone, ""),
                Ok(false) => {}
                Err(e) => tracing::warn!("webhook {} not removed: {e:#}", form.id),
            }
            Redirect::to("/settings#hooks").into_response()
        }
        other => {
            tracing::warn!("unknown webhook action: {other}");
            Redirect::to("/settings#hooks").into_response()
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct TidyForm {
    /// `1` means remove processed service emails from the inbox.
    #[serde(default)]
    pub on: String,
}

/// Whether to remove from the inbox the service emails the client processed itself.
pub async fn tidy(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::Form(form): axum::Form<TidyForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };
    if let Err(e) = state.store.set_tidy_service(user.id, form.on == "1") {
        return Redirect::to(&format!("/settings?failed={}", urlencode(&super::explain(&e)))).into_response();
    }
    back("look")
}

#[derive(Debug, Deserialize)]
pub struct ApiKeyForm {
    pub action: String,
    #[serde(default, deserialize_with = "super::or_zero")]
    pub id: i64,
    #[serde(default)]
    pub name: String,
    #[serde(default, deserialize_with = "super::or_zero")]
    pub account_id: i64,
    #[serde(default, deserialize_with = "super::or_zero")]
    pub daily_limit: i64,
    /// The right to pass recipients into campaigns.
    #[serde(default)]
    pub leads: Option<String>,
}

/// Site keys: create and revoke.
pub async fn api_key(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::Form(form): axum::Form<ApiKeyForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };
    let failed = |text: String| Redirect::to(&format!("/settings?failed={}#api", urlencode(&text))).into_response();

    match form.action.as_str() {
        "create" => {
            // A key writes from one mailbox, and only from one the
            // person may write from themselves.
            if !state.store.may_write(user.id, form.account_id).unwrap_or(false) {
                return failed(crate::i18n::word("api_need_box"));
            }
            match state.store.create_api_key(user.id, &form.name, form.account_id, form.daily_limit) {
                Ok((id, secret)) => {
                    // The right to campaign recipients only on the person's word.
                    if form.leads.is_some() {
                        state.store.set_api_key_leads(user.id, id, true).ok();
                    }
                    // The key itself does not travel in the address: the address stays in the browser
                    // history and in the web server log.
                    state.shown.put_key(user.id, secret);
                    crate::audit::note(&state.store, Some(&user), "key_created", form.name.trim(), "");
                    Redirect::to("/settings?apikey=1#api").into_response()
                }
                Err(e) => failed(super::explain(&e)),
            }
        }
        "drop" => {
            let gone = state.store.api_keys_of(user.id).ok().and_then(|keys| keys.into_iter().find(|key| key.id == form.id)).map(|key| key.name);
            match state.store.drop_api_key(user.id, form.id) {
                Ok(true) => crate::audit::note(&state.store, Some(&user), "key_dropped", gone.as_deref().unwrap_or(""), ""),
                Ok(false) => {}
                Err(e) => tracing::warn!("API key {} not revoked: {e:#}", form.id),
            }
            Redirect::to("/settings#api").into_response()
        }
        other => {
            tracing::warn!("unknown API key action: {other}");
            Redirect::to("/settings#api").into_response()
        }
    }
}

pub async fn snippet(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::Form(form): axum::Form<SnippetForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    match form.action.as_str() {
        // Inserting goes from the editor and gets text in reply: there is no point keeping
        // the bodies of all templates in the page markup: there may be
        // many, and one is needed.
        "use" => match state.store.use_snippet(user.id, form.id) {
            Ok(Some(body)) => ([(axum::http::header::CONTENT_TYPE, "text/plain; charset=utf-8")], body)
                .into_response(),
            Ok(None) => axum::http::StatusCode::NOT_FOUND.into_response(),
            Err(e) => render_error(e),
        },

        "add" => {
            // The title is optional: if the person just saved a piece of
            // an email, we take the first words: making them invent a name
            // for saving a paragraph is pointless.
            let title = if form.title.trim().is_empty() {
                first_words(&form.body)
            } else {
                form.title.clone()
            };

            match state.store.add_snippet(user.id, &title, &form.body) {
                Ok(_) => axum::http::StatusCode::NO_CONTENT.into_response(),
                Err(e) => (axum::http::StatusCode::BAD_REQUEST, super::explain(&e)).into_response(),
            }
        }

        "delete" => match state.store.delete_snippet(user.id, form.id) {
            Ok(()) => Redirect::to("/settings#snippets").into_response(),
            Err(e) => render_error(e),
        },

        "edit" => match state.store.rename_snippet(user.id, form.id, &form.title, &form.body) {
            Ok(()) => Redirect::to("/settings#snippets").into_response(),
            Err(e) => render_error(e),
        },

        _ => Redirect::to("/settings#snippets").into_response(),
    }
}

/// A title from the first words of the text.
fn first_words(body: &str) -> String {
    let plain: String = crate::mailview::strip_tags(body);
    let mut title: String = plain.split_whitespace().take(5).collect::<Vec<_>>().join(" ");
    if title.chars().count() > 48 {
        title = title.chars().take(48).collect();
    }
    if title.is_empty() {
        crate::i18n::word("snippet_untitled")
    } else {
        title
    }
}

/// OpenPGP keys: create one's own, enter someone else's, remove.
#[derive(Debug, Deserialize)]
pub struct PgpForm {
    pub action: String,
    #[serde(default)]
    pub id: i64,
    #[serde(default)]
    pub email: String,
    #[serde(default)]
    pub armored: String,
}

pub async fn pgp(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::Form(form): axum::Form<PgpForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    match form.action.as_str() {
        // One's own pair. Creation takes a fraction of a second, but goes in a separate
        // thread: generating a key is computational work, and hanging the whole
        // server on it is pointless.
        "create" => {
            let email = form.email.trim().to_lowercase();
            if email.is_empty() {
                return Redirect::to("/settings#pgp").into_response();
            }

            let name = user.display_name.clone();
            let made = tokio::task::spawn_blocking(move || crate::pgp::generate(&email, &name)).await;

            match made {
                Ok(Ok(key)) => {
                    let email = form.email.trim().to_lowercase();
                    match state.store.add_pgp_key(
                        &state.key,
                        user.id,
                        &email,
                        &user.display_name,
                        &key.fingerprint,
                        &key.public_armored,
                        Some(&key.secret_armored),
                    ) {
                        Ok(()) => Redirect::to("/settings#pgp").into_response(),
                        Err(e) => render_error(e),
                    }
                }
                Ok(Err(e)) => render_error(e),
                Err(e) => render_error(anyhow::anyhow!("key creation failed: {e}")),
            }
        }

        // Someone else's public key. The address is taken from the key itself, not from the field:
        // an address typed by hand is wrong exactly when it is most
        // dangerous: the email will leave encrypted for the wrong person.
        "import" => match crate::pgp::read_public(&form.armored) {
            Ok((email, label, fingerprint)) => {
                match state.store.add_pgp_key(
                    &state.key,
                    user.id,
                    &email,
                    &label,
                    &fingerprint,
                    form.armored.trim(),
                    None,
                ) {
                    Ok(()) => Redirect::to("/settings#pgp").into_response(),
                    Err(e) => render_error(e),
                }
            }
            Err(e) => Redirect::to(&format!(
                "/settings?failed={}#pgp",
                urlencode(&super::explain(&e))
            ))
            .into_response(),
        },

        "delete" => match state.store.delete_pgp_key(user.id, form.id) {
            Ok(()) => Redirect::to("/settings#pgp").into_response(),
            Err(e) => render_error(e),
        },

        _ => Redirect::to("/settings#pgp").into_response(),
    }
}

/// How many emails we take from one file at a time.
///
/// Each email is put on the server with a separate command, and an archive of tens
/// of thousands of emails would take hours, keeping the browser request open.
/// A limit is more honest than a silent hang: the rest can be uploaded in a second
/// round, and we say so directly.
const IMPORT_LIMIT: usize = 2000;

/// Uploading mail from mbox.
///
/// The other side of export: a client that can only give out but not
/// take in is a one-way road. Emails are put on the server over
/// IMAP, so they appear in all programs, not only here.
pub async fn import_mbox(
    State(state): State<AppState>,
    jar: CookieJar,
    mut multipart: axum::extract::Multipart,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    let mut account_id = 0i64;
    let mut folder_role = String::from("archive");
    let mut file: Vec<u8> = Vec::new();

    while let Ok(Some(field)) = multipart.next_field().await {
        match field.name().unwrap_or("") {
            "account_id" => {
                account_id = field.text().await.unwrap_or_default().trim().parse().unwrap_or(0)
            }
            "folder" => folder_role = field.text().await.unwrap_or_default(),
            "file" => file = field.bytes().await.map(|b| b.to_vec()).unwrap_or_default(),
            _ => {}
        }
    }

    if file.is_empty() || account_id == 0 {
        return Redirect::to("/settings#export").into_response();
    }

    let letters = crate::api::export::split_mbox(&file);
    if letters.is_empty() {
        return Redirect::to(&format!(
            "/settings?failed={}#export",
            urlencode(&crate::i18n::word("import_empty"))
        ))
        .into_response();
    }

    // How far this very file has already been uploaded. "The rest in a second round"
    // used to mean the same first two thousand emails once more: the file is recognised
    // by its fingerprint, and a repeated upload continues instead of duplicating.
    let print = {
        use sha2::{Digest, Sha256};
        hex::encode(&Sha256::digest(&file)[..8])
    };
    let mark_of = format!("mbox:{print}:{folder_role}");
    if !state.store.may_write(user.id, account_id).unwrap_or(false) {
        return back_failed("export", "told_no_rights");
    }
    let done = state.store.migration_mark(account_id, &mark_of, 0).unwrap_or(0) as usize;

    let total = letters.len();
    let remaining = total.saturating_sub(done);
    if remaining == 0 {
        return Redirect::to(&format!(
            "/settings?added={}#export",
            urlencode(&crate::i18n::word("import_nothing"))
        ))
        .into_response();
    }
    let taken = remaining.min(IMPORT_LIMIT);

    match put_letters(&state, &user, account_id, &folder_role, &letters[done..done + taken]).await {
        Ok(added) => {
            state
                .store
                .set_migration_mark(account_id, &mark_of, 0, (done + taken) as u32)
                .ok();

            let hint = if remaining > taken {
                crate::i18n::word("import_partial")
                    .replace("{added}", &added.to_string())
                    .replace("{left}", &(remaining - taken).to_string())
            } else {
                format!("{} {added}", crate::i18n::word("import_added"))
            };
            Redirect::to(&format!("/settings?added={}#export", urlencode(&hint))).into_response()
        }
        Err(e) => Redirect::to(&format!("/settings?failed={}#export", urlencode(&super::explain(&e))))
            .into_response(),
    }
}

/// Puts emails into a mailbox folder.
async fn put_letters(
    state: &AppState,
    user: &crate::store::users::User,
    account_id: i64,
    folder_role: &str,
    letters: &[Vec<u8>],
) -> anyhow::Result<usize> {
    // The right to write into the mailbox is checked separately: reading and writing are different
    // rights, and view access must not allow pouring an archive in there.
    anyhow::ensure!(
        state.store.may_write(user.id, account_id)?,
        crate::i18n::told("told_no_rights")
    );

    let account = state
        .store
        .list_accounts(user.id)?
        .into_iter()
        .find(|a| a.id == account_id)
        .ok_or_else(|| anyhow::Error::new(crate::i18n::told("told_no_mailbox")))?;

    let role = match folder_role {
        "inbox" => crate::store::models::FolderRole::Inbox,
        "sent" => crate::store::models::FolderRole::Sent,
        _ => crate::store::models::FolderRole::Archive,
    };

    let path = state
        .store
        .list_folders(account.id)?
        .into_iter()
        .find(|f| f.role == Some(role))
        .map(|f| f.path)
        .ok_or_else(|| anyhow::Error::new(crate::i18n::told("told_no_folder")))?;

    let config = crate::mailops::imap_config(&state.store, &state.key, &account)?;
    let mut session = state.imap.acquire(account.id).await;
    let mut added = 0usize;

    for letter in letters {
        // We put them as read: an archive that all appeared new would flood
        // the unread counter and notifications. But the date is taken from
        // the email itself: without it the whole archive would stand at today's date.
        // We put them through the pool, the same way as all other writes into
        // the mailbox: one place to fix if the server refuses.
        match session.append_as(&config, &path, letter, "(\\Seen)", written_at(letter)).await {
            Ok(()) => added += 1,
            Err(e) => {
                tracing::warn!("email from the archive not saved: {e:#}");
                // One crooked email must not stop the whole archive.
                continue;
            }
        }
    }

    tracing::info!("mbox import: {added} emails added to {path}");
    Ok(added)
}

/// When an email was written, by its own "Date" header.
fn written_at(raw: &[u8]) -> Option<i64> {
    mail_parser::MessageParser::default()
        .parse(raw)
        .and_then(|message| message.date().map(|date| date.to_timestamp()))
        .filter(|at| *at > 0)
}

/// A device's subscription to notifications.
#[derive(Debug, Deserialize)]
pub struct PushForm {
    pub endpoint: String,
    pub p256dh: String,
    pub auth: String,
}

pub async fn push_subscribe(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: axum::http::HeaderMap,
    axum::Form(form): axum::Form<PushForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return axum::http::StatusCode::UNAUTHORIZED.into_response();
    };

    let agent = headers
        .get(axum::http::header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();

    // The delivery service address is named by the browser, and the server later goes to it
    // by itself. We accept only a secure outside address: otherwise a subscription
    // would turn into a way to knock on the internal network.
    if !form.endpoint.starts_with("https://") || crate::outbound::check_url(&form.endpoint).is_err() {
        return axum::http::StatusCode::BAD_REQUEST.into_response();
    }

    match state
        .store
        .add_push_sub(user.id, &form.endpoint, &form.p256dh, &form.auth, &agent)
    {
        Ok(()) => {
            tracing::info!("device subscribed to notifications: {}", user.login);
            axum::http::StatusCode::NO_CONTENT.into_response()
        }
        Err(e) => render_error(e),
    }
}

/// The public key for subscribing: the page asks for it before
/// asking the browser for permission.
pub async fn push_key(State(state): State<AppState>, jar: CookieJar) -> Response {
    if current_user(&state, &jar).is_none() {
        return axum::http::StatusCode::UNAUTHORIZED.into_response();
    }

    match state.store.push_keys(&state.key) {
        Ok((public, _)) => (
            [(axum::http::header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            public,
        )
            .into_response(),
        Err(e) => render_error(e),
    }
}

/// Custom folders: create, rename, remove.
#[derive(Debug, Deserialize)]
pub struct FolderForm {
    pub action: String,
    #[serde(default)]
    pub account_id: i64,
    #[serde(default)]
    pub id: i64,
    #[serde(default)]
    pub name: String,
}

pub async fn folder(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::Form(form): axum::Form<FolderForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    match run_folder_action(&state, &user, &form).await {
        Ok(()) => Redirect::to("/settings#folders").into_response(),
        Err(e) => {
            // The reason goes to the log in full: only the top fits into
            // the address line, while one has to look into the whole chain.
            tracing::warn!("folder action failed: {e:#}");
            Redirect::to(&format!("/settings?failed={}#folders", urlencode(&super::explain(&e))))
                .into_response()
        }
    }
}

async fn run_folder_action(
    state: &AppState,
    user: &crate::store::users::User,
    form: &FolderForm,
) -> anyhow::Result<()> {
    // The folder is created on the server, not only with us: it must appear
    // in other mail programs too, otherwise it is not a folder but our invention.
    match form.action.as_str() {
        "create" => {
            let name = folder_name(&form.name)?;
            anyhow::ensure!(
                state.store.may_write(user.id, form.account_id)?,
                crate::i18n::told("told_no_rights")
            );

            let account = account_of(state, user, form.account_id)?;
            let config = crate::mailops::imap_config(&state.store, &state.key, &account)?;
            let mut session = state.imap.acquire(account.id).await;

            // The place in the tree follows the existing folders: at some
            // hosters they lie at the root, at others inside INBOX.
            // The name goes to the server in the protocol encoding: a non-Latin name
            // in plain form the server does not accept at all.
            let path = sibling_path(state, account.id, &crate::imap::utf7::encode(name))?;
            session.create_folder(&config, &path).await?;
            // The folder goes into the index at once. Sync would learn about it
            // by itself, but up to a minute later, while a person who created a folder looks for it
            // right away: in the folder list and in "move to…".
            state.store.upsert_folder(account.id, &path, name, ".", None, true, None)?;
            tracing::info!("folder {path} created in {}", account.email);
        }

        "delete" => {
            let Some((account_id, path, name)) = state.store.folder_of(user.id, form.id)? else {
                anyhow::bail!(crate::i18n::told("told_no_folder"));
            };
            anyhow::ensure!(
                state.store.may_write(user.id, account_id)?,
                crate::i18n::told("told_no_rights")
            );

            let account = account_of(state, user, account_id)?;
            let config = crate::mailops::imap_config(&state.store, &state.key, &account)?;
            let mut session = state.imap.acquire(account.id).await;

            session.delete_folder(&config, &path).await?;
            state.store.forget_folder(form.id)?;
            tracing::info!("folder {name} removed in {}", account.email);
        }

        "rename" => {
            let name = folder_name(&form.name)?;
            let Some((account_id, path, old_name)) = state.store.folder_of(user.id, form.id)? else {
                anyhow::bail!(crate::i18n::told("told_no_folder"));
            };
            anyhow::ensure!(
                state.store.may_write(user.id, account_id)?,
                crate::i18n::told("told_no_rights")
            );

            // Only one's own folders can be renamed. For service folders the name is part
            // of an agreement with the server and other programs: "Sent"
            // under a new name would stop being sent.
            let own = state.store.custom_folders(user.id)?.iter().any(|(id, _, _)| *id == form.id);
            anyhow::ensure!(own, crate::i18n::told("told_folder_system"));

            // The same name: there is nothing to do: "Save" was pressed without
            // changing anything.
            if name == old_name {
                return Ok(());
            }

            // The new path is in the same place in the tree as the previous one: only
            // the last link changes.
            let delimiter = state.store.folder_delimiter(form.id)?;
            let to = renamed_path(&path, &delimiter, &crate::imap::utf7::encode(name));

            // The server would reject a taken name in its own words: we say it in ours.
            anyhow::ensure!(
                state.store.folder_id_by_path(account_id, &to)?.is_none(),
                crate::i18n::told("told_folder_exists")
            );

            let account = account_of(state, user, account_id)?;
            let config = crate::mailops::imap_config(&state.store, &state.key, &account)?;
            let mut session = state.imap.acquire(account.id).await;

            session.rename_folder(&config, &path, &to).await?;
            state.store.rename_folder(account_id, &path, &to, name)?;
            tracing::info!("folder {old_name} in {} renamed to {name}", account.email);
        }

        _ => {}
    }

    Ok(())
}

/// A folder name as the person typed it, checked.
///
/// A dot and a slash are path separators at mail servers: a folder with
/// such a name would land not where it was put.
fn folder_name(raw: &str) -> anyhow::Result<&str> {
    let name = raw.trim();
    anyhow::ensure!(!name.is_empty(), crate::i18n::told("told_folder_name"));
    anyhow::ensure!(
        !name.contains('/') && !name.contains('.'),
        crate::i18n::told("told_folder_slash")
    );
    Ok(name)
}

/// A folder path with a new last link: "INBOX.Old" → "INBOX.New".
fn renamed_path(path: &str, delimiter: &str, name: &str) -> String {
    match delimiter.chars().next().and_then(|d| path.rfind(d).map(|at| at + d.len_utf8())) {
        Some(cut) => format!("{}{name}", &path[..cut]),
        None => name.to_string(),
    }
}

fn account_of(
    state: &AppState,
    user: &crate::store::users::User,
    account_id: i64,
) -> anyhow::Result<crate::store::users::Account> {
    state
        .store
        .list_accounts(user.id)?
        .into_iter()
        .find(|a| a.id == account_id)
        .ok_or_else(|| anyhow::Error::new(crate::i18n::told("told_no_mailbox")))
}

/// The path for a new folder: next to those that already exist.
fn sibling_path(state: &AppState, account_id: i64, name: &str) -> anyhow::Result<String> {
    let folders = state.store.list_folders(account_id)?;

    let nested = folders
        .iter()
        .find(|f| !f.path.eq_ignore_ascii_case("INBOX") && f.path.contains('.'));

    Ok(match nested {
        Some(sample) => {
            let cut = sample.path.rfind('.').unwrap_or(0);
            format!("{}.{name}", &sample.path[..cut])
        }
        None => name.to_string(),
    })
}

/// Moving mail from someone else's server.
#[derive(Debug, Deserialize)]
pub struct MigrateForm {
    /// Where we move to: a mailbox already connected here.
    pub account_id: i64,
    /// Where from: the foreign server and the credentials on it.
    pub host: String,
    /// An erased port field means "the usual", not a refusal of the whole form.
    #[serde(default, deserialize_with = "super::maybe")]
    pub port: Option<u16>,
    pub login: String,
    pub password: String,
}

/// How many emails we take in one round.
///
/// Each email is moved with a separate command, and a mailbox of tens of thousands
/// would take hours, keeping the browser request open. A limit is more honest
/// than a silent hang: the rest is moved in a second round, and we say so
/// directly.
const MIGRATE_LIMIT: usize = 500;

pub async fn migrate(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::Form(form): axum::Form<MigrateForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    let source = Source {
        account_id: form.account_id,
        host: form.host.trim().to_string(),
        port: form.port.filter(|port| *port > 0).unwrap_or(993),
        login: form.login.trim().to_string(),
        password: form.password,
    };

    let trusted = state.store.trusted_prints(user.id).unwrap_or_default();
    migrate_reply(&state, &user, source, &trusted, HashSet::new()).await
}

async fn migrate_reply(
    state: &AppState,
    user: &crate::store::users::User,
    source: Source,
    trusted: &HashSet<String>,
    accepted: HashSet<String>,
) -> Response {
    match run_migration(state, user, &source, trusted).await {
        Ok(Migrated::Done { moved, left }) => {
            let hint = if left > 0 {
                format!(
                    "{} {moved}; {}",
                    crate::i18n::word("migrate_moved"),
                    crate::i18n::word("migrate_more").replace("{left}", &left.to_string())
                )
            } else if moved == 0 {
                crate::i18n::word("migrate_nothing")
            } else {
                format!("{} {moved}", crate::i18n::word("migrate_moved"))
            };
            Redirect::to(&format!("/settings?added={}#migrate", urlencode(&hint))).into_response()
        }
        Ok(Migrated::Ask(unknown)) => {
            state.shown.put_question(
                user.id,
                Question { held: Held::Migrate(source), unknown, accepted },
            );
            Redirect::to("/settings#trust").into_response()
        }
        Err(e) => {
            tracing::warn!("migration failed: {e:#}");
            Redirect::to(&format!("/settings?failed={}#migrate", urlencode(&super::explain(&e))))
                .into_response()
        }
    }
}

/// How a migration round ended.
enum Migrated {
    Done { moved: usize, left: usize },
    /// The old server presented an unknown self-signed certificate.
    Ask(Vec<Unknown>),
}

async fn run_migration(
    state: &AppState,
    user: &crate::store::users::User,
    source: &Source,
    trusted: &HashSet<String>,
) -> anyhow::Result<Migrated> {
    anyhow::ensure!(
        state.store.may_write(user.id, source.account_id)?,
        crate::i18n::told("told_no_rights")
    );

    let account = account_of(state, user, source.account_id)?;

    // We first get acquainted with the old server: the password of someone else's mailbox goes
    // only to one whose certificate is verified or accepted by the person.
    let endpoint = Endpoint {
        service: Service::Imap,
        host: source.host.clone(),
        port: source.port,
        security: if source.port == 143 {
            crate::store::models::Security::Starttls
        } else {
            crate::store::models::Security::Tls
        },
    };
    let seen = crate::trust::observe(&endpoint)
        .await
        .context("cannot connect to the old server")?;
    let verdict = crate::trust::judge(seen.as_ref(), trusted);
    if let Verdict::Ask(fingerprint) = verdict {
        return Ok(Migrated::Ask(vec![Unknown { endpoint, fingerprint }]));
    }

    // The connection to the old server is one-off, past the pool: the pool holds
    // sessions of our mailboxes, and a foreign one has no place there.
    let config = crate::imap::ImapConfig::new(&source.host, &source.login, &source.password)
        .with_port(source.port)
        .with_security(endpoint.security)
        .with_trust(verdict.policy());

    let mut from = crate::imap::ImapConnection::connect(&config)
        .await
        .context("cannot connect to the old server")?;

    // We move only the inbox: the rest on the old server is usually already
    // sorted into its folders, and repeating someone else's tree here is work
    // for enthusiasts. The person will create folders themselves, and sort emails with rules.
    let mailbox = from.select("INBOX").await.context("the old server has no inbox")?;

    // We continue from the email we stopped at in the previous round.
    // Without this mark a repeat would move the same emails again.
    let mark_of = format!("{}@{}", source.login, source.host).to_lowercase();
    let validity = mailbox.uid_validity.unwrap_or(0);
    let done_upto = state.store.migration_mark(account.id, &mark_of, validity)?;

    let mut uids: Vec<u32> = from.uid_list().await?.into_iter().filter(|uid| *uid > done_upto).collect();
    uids.sort_unstable();
    let total = uids.len();
    let take = total.min(MIGRATE_LIMIT);

    let config = crate::mailops::imap_config(&state.store, &state.key, &account)?;
    let mut session = state.imap.acquire(account.id).await;

    let path = state
        .store
        .list_folders(account.id)?
        .into_iter()
        .find(|f| f.role == Some(crate::store::models::FolderRole::Inbox))
        .map(|f| f.path)
        .unwrap_or_else(|| "INBOX".into());

    let mut moved = 0usize;
    let mut passed = 0usize;

    for uid in uids.into_iter().take(take) {
        match from.fetch_whole(uid).await {
            // An email travels with everything the previous server knew about it: whether it was
            // read, flagged, answered, and when it arrived. Earlier everything
            // landed as read and with today's date: mail over years
            // stood in the list as one day, and the unread was lost.
            Ok(Some(letter)) => {
                let arrived = letter.arrived.or_else(|| written_at(&letter.raw));
                match session.append_as(&config, &path, &letter.raw, &letter.flags(), arrived).await {
                    Ok(()) => moved += 1,
                    // One crooked email must not stop the whole migration.
                    Err(e) => tracing::warn!("email {uid} not migrated: {e:#}"),
                }
            }
            Ok(None) => {}
            // The old server stopped answering: we go no further and do not move the mark for
            // this email: the next round will start from it.
            Err(e) => {
                tracing::warn!("migration stopped at email {uid}: {e:#}");
                break;
            }
        }

        // The mark moves with every email, not at the end: should
        // the migration break in the middle, a repeat will not start from the beginning.
        state.store.set_migration_mark(account.id, &mark_of, validity, uid)?;
        passed += 1;
    }

    from.logout().await.ok();

    tracing::info!("migration from {}: {moved} emails into {}", source.host, account.email);

    Ok(Migrated::Done {
        moved,
        left: total.saturating_sub(passed),
    })
}

/// Backups: take one now, download a ready one.
#[derive(Debug, Deserialize)]
pub struct BackupForm {
    pub action: String,
}

pub async fn backup(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::Form(form): axum::Form<BackupForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    // A copy is all the mail of all mailboxes at once, including other people's. Only the server
    // owner may take it.
    if user.role != crate::store::models::Role::Admin {
        return Redirect::to("/settings#backups").into_response();
    }

    if form.action != "now" {
        return Redirect::to("/settings#backups").into_response();
    }

    let db = state.store.path().to_path_buf();
    let dir = state.data_dir.clone();

    match tokio::task::spawn_blocking(move || crate::backup::make(&db, &dir)).await {
        Ok(Ok((_, size))) => {
            crate::audit::note(&state.store, Some(&user), "backup_made", "", &size.to_string());
            let hint = format!(
                "{} {}",
                crate::i18n::word("backup_made"),
                crate::mailview::human_size(size as usize, &crate::i18n::dictionary(crate::i18n::here()))
            );
            Redirect::to(&format!("/settings?added={}#backups", urlencode(&hint))).into_response()
        }
        Ok(Err(e)) => {
            tracing::warn!("backup failed: {e:#}");
            Redirect::to(&format!("/settings?failed={}#backups", urlencode(&super::explain(&e))))
                .into_response()
        }
        Err(e) => render_error(anyhow::anyhow!("taking the copy failed: {e}")),
    }
}

/// Serves a copy as a file.
pub async fn backup_file(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::extract::Path(name): axum::extract::Path<String>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    if user.role != crate::store::models::Role::Admin {
        return axum::http::StatusCode::FORBIDDEN.into_response();
    }

    // The name is taken only from the list of our own copies: a name from the address would allow
    // pulling any file from disk.
    let Ok(list) = crate::backup::list(&state.data_dir) else {
        return axum::http::StatusCode::NOT_FOUND.into_response();
    };

    let Some((path, _, _)) = list
        .into_iter()
        .find(|(path, _, _)| path.file_name().map(|n| n.to_string_lossy() == name).unwrap_or(false))
    else {
        return axum::http::StatusCode::NOT_FOUND.into_response();
    };

    let Ok(bytes) = std::fs::read(&path) else {
        return axum::http::StatusCode::NOT_FOUND.into_response();
    };
    // A copy is all the mail of all mailboxes: who took it away must be recorded.
    crate::audit::note(&state.store, Some(&user), "backup_downloaded", &name, "");

    (
        [
            (axum::http::header::CONTENT_TYPE, "application/x-sqlite3".to_string()),
            (
                axum::http::header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{name}\""),
            ),
        ],
        bytes,
    )
        .into_response()
}


#[cfg(test)]
mod folder_tests {
    use super::{folder_name, renamed_path};

    #[test]
    fn a_new_name_takes_the_place_of_the_last_link() {
        assert_eq!(renamed_path("INBOX.Old", ".", "New"), "INBOX.New");
        assert_eq!(renamed_path("Work/2026/Q1", "/", "Q2"), "Work/2026/Q2");
        // A folder at the root: there is nothing to change except the name itself.
        assert_eq!(renamed_path("Projects", "/", "Clients"), "Clients");
        // A dot in the name with the "/" separator is part of the name, not of the path.
        assert_eq!(renamed_path("a.b/c", "/", "d"), "a.b/d");
    }

    #[test]
    fn a_folder_name_has_no_separators_and_is_not_empty() {
        assert_eq!(folder_name("  Contracts ").unwrap(), "Contracts");
        assert!(folder_name("   ").is_err());
        assert!(folder_name("a/b").is_err());
        assert!(folder_name("a.b").is_err());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_image_is_recognised_by_content_not_by_name() {
        assert_eq!(image_kind(b"\x89PNG\r\n\x1a\n...."), Some("png"));
        assert_eq!(image_kind(&[0xFF, 0xD8, 0xFF, 0xE0]), Some("jpg"));
        assert_eq!(image_kind(b"GIF89a...."), Some("gif"));
        assert_eq!(image_kind(b"RIFF\x24\x00\x00\x00WEBPVP8 "), Some("webp"));
        // Sound lives in the same RIFF wrapper: it is not a photo.
        assert_eq!(image_kind(b"RIFF\x24\x00\x00\x00WAVEfmt "), None);
        assert_eq!(image_kind(b"<svg onload=alert(1)>"), None);
        assert_eq!(image_kind(b""), None);
    }

    #[test]
    fn only_our_own_file_name_goes_into_a_disk_path() {
        assert!(safe_avatar_name("7-1791340000.png"));
        assert!(safe_avatar_name("7.jpg"), "names from earlier versions are ours too");
        assert!(!safe_avatar_name("../master.key"));
        assert!(!safe_avatar_name("a/b.png"));
        assert!(!safe_avatar_name(""));
    }

    #[test]
    fn manual_mailbox_settings_are_parsed_into_a_request() {
        let form = |imap: &str, iport: &str, smtp: &str, sport: &str| AddForm {
            email: " derek@fornax.test ".into(),
            password: "p".into(),
            imap_host: imap.into(),
            imap_port: iport.into(),
            smtp_host: smtp.into(),
            smtp_port: sport.into(),
        };

        let auto = form("", "", "", "").wish();
        assert_eq!(auto.address, "derek@fornax.test");
        assert_eq!((auto.imap, auto.smtp), (None, None));

        let manual = form("mx.host.net", "", "", "").wish();
        assert_eq!(manual.imap, Some(("mx.host.net".into(), 993)));
        assert_eq!(manual.smtp, None, "sending is on the same server, the port will be found");

        // Only the outgoing port: the server is the same as the incoming one.
        let port_only = form("mx.host.net", "143", "", "587").wish();
        assert_eq!(port_only.imap, Some(("mx.host.net".into(), 143)));
        assert_eq!(port_only.smtp, Some(("mx.host.net".into(), 587)));

        let both = form("imap.host.net", "993", " smtp.host.net ", "").wish();
        assert_eq!(both.smtp, Some(("smtp.host.net".into(), 465)));
    }
}

/// How many models we show at once; the rest are under "more".
const MODELS_SHOWN: usize = 8;

/// The "Assistant" section: services that have a key, and the form of the one that
/// is open. The key itself does not come back to the page: only the fact that it exists.
fn assistant_view(
    state: &AppState,
    user: &crate::store::users::User,
    asked: &str,
    dict: &std::collections::HashMap<String, String>,
) -> minijinja::Value {
    use crate::assist;

    let own_name = dict.get("assist_own").cloned().unwrap_or_default();
    let name_of = |p: &assist::Provider| if p.name.is_empty() { own_name.clone() } else { p.name.to_string() };

    let keys = state.store.assistant_keys(user.id);
    let active = state.store.assistant_provider(user.id);
    let on = state.store.assistant_ready(user.id);

    // Open is the service named in the address; if none is named, the one
    // in use.
    let shown = assist::provider(asked)
        .or_else(|| assist::provider(&active))
        .unwrap_or(&assist::PROVIDERS[0]);
    let has_key = keys.iter().any(|id| id == shown.id);
    let model = state.store.assistant_model(user.id, shown.id);

    // Models to choose from: what the service named for the key; for Claude, also those
    // we know ourselves. The chosen one stands first, even if it is not in the list.
    let mut models: Vec<String> = Vec::new();
    if !model.is_empty() {
        models.push(model.clone());
    }
    if shown.id == assist::FIRST {
        models.extend(assist::CLAUDE_MODELS.iter().map(|m| m.to_string()));
    }
    models.extend(state.store.assistant_models(user.id, shown.id));
    let mut seen = std::collections::HashSet::new();
    models.retain(|m| seen.insert(m.clone()));
    let more = models.split_off(models.len().min(MODELS_SHOWN));

    minijinja::context! {
        on => on,
        // The continuation hint while typing: whether it is on.
        next => state.store.assist_next(user.id),
        active => active,
        active_name => assist::provider(&active).map(name_of).unwrap_or_default(),
        active_model => state.store.assistant_model(user.id, &active),
        providers => assist::PROVIDERS
            .iter()
            .map(|p| minijinja::context! {
                id => p.id,
                name => name_of(p),
                has_key => keys.iter().any(|id| id == p.id),
                active => p.id == active && keys.iter().any(|id| id == p.id),
                shown => p.id == shown.id,
            })
            .collect::<Vec<_>>(),
        form => minijinja::context! {
            id => shown.id,
            name => name_of(shown),
            own => shown.id == assist::OWN,
            has_key => has_key,
            active => shown.id == active && has_key,
            key_like => shown.key_like,
            console => shown.console,
            url => if shown.id == assist::OWN { state.store.assistant_url(user.id) } else { String::new() },
            model => model,
            models => models,
            more => more,
        },
    }
}

