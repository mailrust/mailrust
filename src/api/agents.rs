// SPDX-License-Identifier: LicenseRef-mailrust-EE
//! The Agents screen: AI programs a person gave access to their
//! mail over MCP (see `crate::mcp`), what they may do, and agents' emails
//! waiting for the person's approval.

use axum::extract::{Query, State};
use axum::http::HeaderMap;
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum_extra::extract::cookie::CookieJar;
use serde::Deserialize;

use super::{AppState, LangQuery, PageContext, current_user, page_context, render_error, resolve_locale};
use crate::store::agents::{Agent, MailLevel, MailingsLevel, OutreachLevel, Plain, Rights};
use crate::store::users::User;

#[derive(Debug, Default, Deserialize)]
pub struct AgentsQuery {
    #[serde(default)]
    pub lang: Option<String>,
    #[serde(default)]
    pub saved: Option<String>,
    #[serde(default)]
    pub failed: Option<String>,
    /// Just created: show the key (the key itself is in memory, not in the URL).
    #[serde(default)]
    pub fresh: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct AgentForm {
    #[serde(default)]
    pub action: String,
    #[serde(default, deserialize_with = "super::or_zero")]
    pub id: i64,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub mail: String,
    #[serde(default)]
    pub contacts: String,
    #[serde(default)]
    pub calendar: String,
    #[serde(default)]
    pub tasks: String,
    #[serde(default)]
    pub outreach: String,
    #[serde(default)]
    pub mailings: String,
    #[serde(default)]
    pub analytics: Option<String>,
    #[serde(default)]
    pub delivery: Option<String>,
    #[serde(default, rename = "box")]
    pub boxes: Vec<i64>,
    #[serde(default)]
    pub approve: Option<String>,
    #[serde(default, deserialize_with = "super::or_zero")]
    pub daily: i64,
    #[serde(default)]
    pub expires: String,
}

fn level<T: serde::de::DeserializeOwned + Default>(raw: &str) -> T {
    serde_json::from_value(serde_json::Value::String(raw.trim().to_string())).unwrap_or_default()
}

/// Rights from the form. Mailboxes only from those the person sees.
pub(crate) fn rights_of(state: &AppState, user: &User, form: &AgentForm) -> Rights {
    let own: Vec<i64> = state.store.list_accounts(user.id).unwrap_or_default().iter().map(|a| a.id).collect();
    Rights {
        mail: level::<MailLevel>(&form.mail),
        contacts: level::<Plain>(&form.contacts),
        calendar: level::<Plain>(&form.calendar),
        tasks: level::<Plain>(&form.tasks),
        outreach: level::<OutreachLevel>(&form.outreach),
        mailings: level::<MailingsLevel>(&form.mailings),
        analytics: form.analytics.is_some(),
        delivery: form.delivery.is_some(),
        boxes: form.boxes.iter().copied().filter(|id| own.contains(id)).collect(),
        approve: form.approve.is_some(),
        daily_sends: if form.daily > 0 { form.daily } else { crate::store::agents::DAILY_SENDS },
    }
}

fn back(anchor: &str, key: &str, failed: bool) -> Response {
    let what = if failed { "failed" } else { "saved" };
    Redirect::to(&format!("/agents?{what}={key}#{anchor}")).into_response()
}

pub async fn act(State(state): State<AppState>, jar: CookieJar, axum_extra::extract::Form(form): axum_extra::extract::Form<AgentForm>) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };
    match form.action.as_str() {
        "create" => {
            let rights = rights_of(&state, &user, &form);
            let days = form.expires.trim().parse::<i64>().unwrap_or(0);
            let expires = (days > 0).then(|| chrono::Utc::now().timestamp() + days.min(3650) * 86_400);
            match state.store.create_agent(user.id, &form.name, &rights, expires) {
                Ok((_, key)) => {
                    crate::audit::note(&state.store, Some(&user), "agent_created", form.name.trim(), "");
                    state.shown.put_agent_key(user.id, key);
                    Redirect::to("/agents?fresh=1#connect").into_response()
                }
                Err(e) => Redirect::to(&format!("/agents?failed={}#new", super::urlencode(&super::explain(&e)))).into_response(),
            }
        }
        "rights" => {
            let rights = rights_of(&state, &user, &form);
            match state.store.set_agent_rights(user.id, form.id, &rights) {
                Ok(true) => {
                    let name = state.store.agent_of(user.id, form.id).ok().flatten().map(|a| a.name).unwrap_or_default();
                    crate::audit::note(&state.store, Some(&user), "agent_changed", &name, "");
                    back("agents", "agents_saved", false)
                }
                _ => back("agents", "told_agent_gone", true),
            }
        }
        "revoke" => {
            let name = state.store.agent_of(user.id, form.id).ok().flatten().map(|a| a.name).unwrap_or_default();
            match state.store.revoke_agent(Some(user.id), form.id) {
                Ok(true) => {
                    crate::audit::note(&state.store, Some(&user), "agent_revoked", &name, "");
                    back("agents", "agents_revoked", false)
                }
                _ => back("agents", "told_agent_gone", true),
            }
        }
        "approve" => approve(&state, &user, form.id).await,
        "reject" => {
            let summary = state.store.agent_send(user.id, form.id).ok().flatten().map(|s| s.summary).unwrap_or_default();
            match state.store.decide_agent_send(user.id, form.id, "rejected", "") {
                Ok(true) => {
                    crate::audit::note(&state.store, Some(&user), "agent_rejected", &summary, "");
                    back("waiting", "agents_rejected_ok", false)
                }
                _ => back("waiting", "told_agent_send_gone", true),
            }
        }
        _ => Redirect::to("/agents").into_response(),
    }
}

/// "Send" an agent's email. The decision is recorded before sending: a second
/// click (or a second tab) will not send anything.
async fn approve(state: &AppState, user: &User, id: i64) -> Response {
    let Ok(Some(waiting)) = state.store.agent_send(user.id, id) else {
        return back("waiting", "told_agent_send_gone", true);
    };
    let Ok(out) = serde_json::from_str::<crate::mcp::Outgoing>(&waiting.payload) else {
        return back("waiting", "told_agent_send_gone", true);
    };
    if !matches!(state.store.decide_agent_send(user.id, id, "sent", ""), Ok(true)) {
        return back("waiting", "told_agent_send_gone", true);
    }
    match out.send(state, user).await {
        Ok(queued) => {
            state.store.note_agent_send(id, &format!("queued {queued}")).ok();
            crate::audit::note(&state.store, Some(user), "agent_approved", &waiting.summary, &waiting.agent_name);
            back("waiting", "agents_sent_ok", false)
        }
        Err(e) => {
            state.store.fail_agent_send(id, &e.to_string()).ok();
            Redirect::to(&format!("/agents?failed={}#waiting", super::urlencode(&super::explain(&e)))).into_response()
        }
    }
}

pub async fn page(State(state): State<AppState>, jar: CookieJar, headers: HeaderMap, Query(query): Query<AgentsQuery>) -> Response {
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

/// Levels by area and terms: shared by the Agents screen and consent.
const MAIL_LEVELS: [&str; 5] = ["none", "read", "organize", "draft", "send"];
const PLAIN_LEVELS: [&str; 3] = ["none", "read", "write"];
const OUTREACH_LEVELS: [&str; 4] = ["none", "read", "work", "manage"];
const MAILINGS_LEVELS: [&str; 4] = ["none", "read", "subscribers", "issues"];
const EXPIRY: [&str; 4] = ["0", "30", "90", "365"];

/// Choices for the rights form (`agent_rights.html`) and the term.
pub(crate) fn choices(ctx: &PageContext) -> minijinja::Value {
    minijinja::context! {
        mail_levels => options(&MAIL_LEVELS, "agents_mail", ctx),
        plain_levels => options(&PLAIN_LEVELS, "agents_plain", ctx),
        outreach_levels => options(&OUTREACH_LEVELS, "agents_outreach", ctx),
        mailings_levels => options(&MAILINGS_LEVELS, "agents_mailings", ctx),
        expiry => options(&EXPIRY, "agents_expiry", ctx),
    }
}

/// Rights in the shape the form expects.
pub(crate) fn rights_view(r: &Rights) -> minijinja::Value {
    minijinja::context! {
        mail => key_of(r.mail),
        contacts => key_of(r.contacts),
        calendar => key_of(r.calendar),
        tasks => key_of(r.tasks),
        outreach => key_of(r.outreach),
        mailings => key_of(r.mailings),
        analytics => r.analytics,
        delivery => r.delivery,
        boxes => r.boxes.clone(),
        approve => r.approve,
        daily => r.daily_sends,
    }
}

/// Choices for a right: value and word.
fn options(keys: &[&str], prefix: &str, ctx: &PageContext) -> Vec<minijinja::Value> {
    keys.iter().map(|key| minijinja::context! { value => *key, label => word(ctx, &format!("{prefix}_{key}")) }).collect()
}

fn word(ctx: &PageContext, key: &str) -> String {
    ctx.dict.get(key).cloned().unwrap_or_else(|| key.to_string())
}

fn key_of<T: serde::Serialize>(value: T) -> String {
    serde_json::to_value(value).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default()
}

/// Rights in one line: what is allowed, how many mailboxes, how sending works.
fn summary(agent: &Agent, ctx: &PageContext, direct: bool) -> String {
    let r = &agent.rights;
    let mut parts = Vec::new();
    let mut area = |name: &str, key: String| {
        if key != "none" && !key.is_empty() {
            parts.push(format!("{}: {}", word(ctx, &format!("agents_area_{name}")), word(ctx, &format!("agents_{}_{key}", group(name)))));
        }
    };
    area("mail", key_of(r.mail));
    area("contacts", key_of(r.contacts));
    area("calendar", key_of(r.calendar));
    area("tasks", key_of(r.tasks));
    area("outreach", key_of(r.outreach));
    area("mailings", key_of(r.mailings));
    if r.analytics {
        parts.push(word(ctx, "agents_analytics"));
    }
    if r.delivery {
        parts.push(word(ctx, "agents_delivery"));
    }
    parts.push(if r.boxes.is_empty() { word(ctx, "agents_sum_boxes_all") } else { word(ctx, "agents_sum_boxes").replace("{n}", &r.boxes.len().to_string()) });
    if r.mail >= MailLevel::Send {
        parts.push(if !r.approve && direct { word(ctx, "agents_sum_alone") } else { word(ctx, "agents_sum_approve") });
        parts.push(word(ctx, "agents_sum_daily").replace("{n}", &r.daily_sends.to_string()));
    }
    parts.join(" · ")
}

/// Level words: contacts, calendar and tasks share them.
fn group(area: &str) -> &str {
    match area {
        "contacts" | "calendar" | "tasks" => "plain",
        other => other,
    }
}

fn build(state: &AppState, user: &User, ctx: &PageContext, query: &AgentsQuery) -> anyhow::Result<String> {
    let store = &state.store;
    let now = chrono::Utc::now().timestamp();
    let when = |at: i64| crate::when::brief(at, &ctx.dict);
    let direct = store.global_setting(crate::mcp::DIRECT_KEY).ok().flatten().as_deref() == Some("1");
    let accounts = store.list_accounts(user.id)?;
    let address = |id: Option<i64>| id.and_then(|id| accounts.iter().find(|a| a.id == id)).map(|a| a.email.clone()).unwrap_or_default();

    let waiting: Vec<minijinja::Value> = store
        .agent_sends_waiting(user.id)?
        .iter()
        .map(|send| {
            let out: crate::mcp::Outgoing = serde_json::from_str(&send.payload).unwrap_or_default();
            minijinja::context! {
                id => send.id,
                agent => send.agent_name,
                kind => word(ctx, &format!("agents_kind_{}", send.kind)),
                summary => send.summary,
                from => address(send.account_id),
                to => out.to,
                cc => out.cc,
                bcc => out.bcc,
                subject => out.subject,
                text => out.text,
                when => when(send.created_at),
            }
        })
        .collect();
    let recent: Vec<minijinja::Value> = store
        .agent_sends_recent(user.id, 20)?
        .iter()
        .filter(|send| send.decided_at.is_some())
        .map(|send| {
            let failed = send.decision.as_deref() == Some("failed");
            minijinja::context! {
                agent => send.agent_name,
                summary => send.summary,
                decision => word(ctx, &format!("agents_decision_{}", send.decision.clone().unwrap_or_default())),
                bad => failed,
                // Why it was not sent, in the words of the sending server.
                why => if failed { send.result.clone() } else { String::new() },
                when => when(send.decided_at.unwrap_or(send.created_at)),
            }
        })
        .collect();

    let agents: Vec<minijinja::Value> = store
        .agents_of(user.id)?
        .iter()
        .map(|agent| {
            let r = &agent.rights;
            minijinja::context! {
                id => agent.id,
                name => agent.name,
                hint => agent.key_hint,
                oauth => agent.kind == "oauth",
                // Signed in by itself: where the program comes from: its server or where it returns to.
                client => if agent.kind == "oauth" {
                    store.agent_client(&agent.client_id).ok().flatten().map(|client| crate::mcp::auth::client_host(&client)).unwrap_or_default()
                } else {
                    String::new()
                },
                live => agent.live(now),
                revoked => agent.revoked_at.is_some(),
                expired => agent.revoked_at.is_none() && !agent.live(now),
                last => agent.last_used_at.map(when).unwrap_or_default(),
                created => crate::when::date_short(agent.created_at, &ctx.dict),
                expires => agent.expires_at.map(|at| crate::when::date_short(at, &ctx.dict)).unwrap_or_default(),
                summary => summary(agent, ctx, direct),
                mail => key_of(r.mail),
                contacts => key_of(r.contacts),
                calendar => key_of(r.calendar),
                tasks => key_of(r.tasks),
                outreach => key_of(r.outreach),
                mailings => key_of(r.mailings),
                analytics => r.analytics,
                delivery => r.delivery,
                boxes => r.boxes.clone(),
                approve => r.approve,
                daily => r.daily_sends,
            }
        })
        .collect();

    let fresh = query.fresh.as_ref().and_then(|_| state.shown.take_agent_key(user.id)).unwrap_or_default();
    let template = state.templates.get_template("agents.html")?;
    Ok(template.render(minijinja::context! {
        t => ctx.dict.clone(),
        locale => ctx.locale,
        locales => ctx.locales.clone(),
        asset_version => super::asset_version(),
        look => ctx.look,
        shell => super::shell::build(state, user, ctx, "agents"),
        waiting => waiting,
        recent => recent,
        agents => agents,
        live_count => store.agents_of(user.id)?.iter().filter(|a| a.live(now)).count(),
        boxes => accounts.iter().map(|a| minijinja::context! { id => a.id, email => a.email }).collect::<Vec<_>>(),
        fresh => fresh,
        mcp_url => format!("{}/mcp", crate::site::base()),
        direct => direct,
        mail_levels => options(&MAIL_LEVELS, "agents_mail", ctx),
        plain_levels => options(&PLAIN_LEVELS, "agents_plain", ctx),
        outreach_levels => options(&OUTREACH_LEVELS, "agents_outreach", ctx),
        mailings_levels => options(&MAILINGS_LEVELS, "agents_mailings", ctx),
        expiry => options(&EXPIRY, "agents_expiry", ctx),
        saved => query.saved.as_deref().map(|key| word(ctx, key)),
        failed => query.failed.as_deref().map(|key| word(ctx, key)),
    })?)
}
