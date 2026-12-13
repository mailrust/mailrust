// SPDX-License-Identifier: AGPL-3.0-only
//! The consent screen: a program (claude.ai, ChatGPT, Claude Code, Cursor)
//! asks for access to a person's mail: `GET`/`POST /mcp/authorize`.
//!
//! Not signed in: send them to sign in and back here (the `NEXT_COOKIE` cookie,
//! see `open_session`). Signed in: they see who is asking, where the program's
//! description comes from and where it will return them after the answer; they choose rights with the same
//! form as on the Agents screen, and allow or refuse.
//! Allowed: the agent is created (for the same program its name, rights and
//! term change), and the program gets a code it exchanges for tokens.
//! `mcp::auth::check` checks the protocol; this is about the person.

use axum::extract::{OriginalUri, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum_extra::extract::cookie::CookieJar;
use serde::Deserialize;

use super::agents::{AgentForm, choices, rights_of, rights_view};
use super::{AppState, LangQuery, PageContext, current_user, page_context, remember_locale, render_error, resolve_locale};
use crate::mcp::auth::{self, Asked, AuthorizeQuery, Refused};
use crate::store::users::User;

/// The agent's name if the person did not change it: how the program named itself,
/// and if it did not, where it comes from.
fn default_name(asked: &Asked) -> String {
    if asked.client.name.is_empty() { auth::client_host(&asked.client) } else { asked.client.name.clone() }
}

/// The program's request without the language choice, so switching language does not lose it.
fn keep(uri: &Uri) -> String {
    uri.query()
        .unwrap_or_default()
        .split('&')
        .filter(|pair| !pair.is_empty() && !pair.starts_with("lang="))
        .map(|pair| format!("&{pair}"))
        .collect()
}

pub async fn page(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    Query(lang): Query<LangQuery>,
    Query(query): Query<AuthorizeQuery>,
) -> Response {
    let locale = resolve_locale(&jar, &headers, &lang);
    let ctx = page_context(locale, &jar);
    let jar = remember_locale(jar, &lang, locale);
    let asked = match auth::check(&state, &query).await {
        Ok(asked) => asked,
        Err(Refused::Back(to)) => return Redirect::to(&to).into_response(),
        Err(Refused::Page(key)) => return problem(&state, &ctx, &word(&ctx, key)),
    };
    let Some(user) = current_user(&state, &jar) else {
        // Sign in and come back here. A request longer than a cookie means that after sign-in
        // the program has to be connected again: better than a truncated one.
        let path = uri.path_and_query().map(|p| p.as_str()).unwrap_or("/mcp/authorize");
        let jar = if path.len() <= 2900 { jar.add(super::next_cookie(path)) } else { jar };
        return (jar, Redirect::to("/login")).into_response();
    };
    (jar, render(&state, &ctx, &user, &asked, &keep(&uri))).into_response()
}

fn word(ctx: &PageContext, key: &str) -> String {
    ctx.dict.get(key).cloned().unwrap_or_else(|| key.to_string())
}

/// The consent page. The form goes to this same address, and the answer to it goes
/// to the program's address: the browser allows that only explicitly (`form-action`).
fn render(state: &AppState, ctx: &PageContext, user: &User, asked: &Asked, keep: &str) -> Response {
    let existing = state.store.oauth_agent(user.id, &asked.client.client_id).ok().flatten();
    let rights = existing.as_ref().map(|agent| agent.rights.clone()).unwrap_or_default();
    let name = existing.as_ref().map(|agent| agent.name.clone()).unwrap_or_else(|| default_name(asked));
    let direct = state.store.global_setting(crate::mcp::DIRECT_KEY).ok().flatten().as_deref() == Some("1");
    let accounts = state.store.list_accounts(user.id).unwrap_or_default();
    let mut carry = vec![
        ("response_type", "code".to_string()),
        ("client_id", asked.client.client_id.clone()),
        ("redirect_uri", asked.redirect_uri.clone()),
        ("code_challenge", asked.challenge.clone()),
        ("code_challenge_method", "S256".to_string()),
        ("scope", asked.scope.clone()),
        ("resource", asked.resource.clone()),
    ];
    if let Some(given) = &asked.state {
        carry.push(("state", given.clone()));
    }
    let rendered = state.templates.get_template("consent.html").and_then(|template| {
        template.render(minijinja::context! {
            t => ctx.dict.clone(),
            locale => ctx.locale,
            locales => ctx.locales.clone(),
            asset_version => super::asset_version(),
            look => ctx.look,
            client => minijinja::context! {
                name => default_name(asked),
                returns => auth::host_of(&asked.redirect_uri),
                // We fetched the description from its address ourselves: the person sees where from.
                checked => if asked.client.kind == "cimd" { auth::host_of(&asked.client.client_id) } else { String::new() },
            },
            account => user.login,
            again => existing.is_some(),
            name => name,
            a => rights_view(&rights),
            boxes => accounts.iter().map(|a| minijinja::context! { id => a.id, email => a.email }).collect::<Vec<_>>(),
            direct => direct,
            c => choices(ctx),
            carry => carry.iter().map(|(name, value)| minijinja::context! { name => *name, value => value }).collect::<Vec<_>>(),
            keep => keep,
        })
    });
    let mut response = match rendered {
        Ok(html) => Html(html).into_response(),
        Err(e) => return render_error(e.into()),
    };
    let form_action = match auth::form_target(&asked.redirect_uri) {
        Some(target) => format!("form-action 'self' {target}"),
        None => "form-action 'self'".to_string(),
    };
    let policy = super::PAGE_POLICY.replace("form-action 'self'", &form_action).replace("frame-ancestors 'self'", "frame-ancestors 'none'");
    let out = response.headers_mut();
    if let Ok(value) = HeaderValue::from_str(&policy) {
        out.insert(header::CONTENT_SECURITY_POLICY, value);
    }
    // Another site cannot frame the consent page and slip in a click.
    out.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    out.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// Cannot be connected: tell the person in words; there is nowhere to answer the program.
fn problem(state: &AppState, ctx: &PageContext, text: &str) -> Response {
    let rendered = state.templates.get_template("consent.html").and_then(|template| {
        template.render(minijinja::context! {
            t => ctx.dict.clone(),
            locale => ctx.locale,
            locales => ctx.locales.clone(),
            asset_version => super::asset_version(),
            look => ctx.look,
            problem => text,
            keep => "",
        })
    });
    match rendered {
        Ok(html) => (StatusCode::BAD_REQUEST, Html(html)).into_response(),
        Err(e) => render_error(e.into()),
    }
}

/// The person's decision and the program's request, returned in hidden fields.
#[derive(Debug, Default, Deserialize)]
pub struct Decision {
    #[serde(default)]
    decision: String,
    #[serde(default)]
    response_type: String,
    #[serde(default)]
    client_id: String,
    #[serde(default)]
    redirect_uri: String,
    #[serde(default)]
    code_challenge: String,
    #[serde(default)]
    code_challenge_method: String,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    scope: String,
    #[serde(default)]
    resource: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    mail: String,
    #[serde(default)]
    contacts: String,
    #[serde(default)]
    calendar: String,
    #[serde(default)]
    tasks: String,
    #[serde(default)]
    outreach: String,
    #[serde(default)]
    mailings: String,
    #[serde(default)]
    analytics: Option<String>,
    #[serde(default)]
    delivery: Option<String>,
    #[serde(default, rename = "box")]
    boxes: Vec<i64>,
    #[serde(default)]
    approve: Option<String>,
    #[serde(default, deserialize_with = "super::or_zero")]
    daily: i64,
    #[serde(default)]
    expires: String,
}

/// The decision was sent from a page of this installation, not from another site:
/// the browser names where the form was sent from.
fn same_site(headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) else {
        return true;
    };
    let host = headers.get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or_default();
    origin.split_once("://").is_some_and(|(_, rest)| !host.is_empty() && rest.eq_ignore_ascii_case(host))
}

pub async fn decide(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
    axum_extra::extract::Form(form): axum_extra::extract::Form<Decision>,
) -> Response {
    let ctx = page_context(resolve_locale(&jar, &headers, &LangQuery::default()), &jar);
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };
    if !same_site(&headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let query = AuthorizeQuery {
        response_type: form.response_type.clone(),
        client_id: form.client_id.clone(),
        redirect_uri: form.redirect_uri.clone(),
        code_challenge: form.code_challenge.clone(),
        code_challenge_method: form.code_challenge_method.clone(),
        state: form.state.clone(),
        scope: form.scope.clone(),
        resource: form.resource.clone(),
    };
    let asked = match auth::check(&state, &query).await {
        Ok(asked) => asked,
        Err(Refused::Back(to)) => return Redirect::to(&to).into_response(),
        Err(Refused::Page(key)) => return problem(&state, &ctx, &word(&ctx, key)),
    };
    if form.decision != "allow" {
        let to = auth::back_to(&asked.redirect_uri, &[("error", Some("access_denied")), ("error_description", Some("the person declined")), ("state", asked.state.as_deref())]);
        return Redirect::to(&to).into_response();
    }

    let rights = rights_of(
        &state,
        &user,
        &AgentForm {
            mail: form.mail.clone(),
            contacts: form.contacts.clone(),
            calendar: form.calendar.clone(),
            tasks: form.tasks.clone(),
            outreach: form.outreach.clone(),
            mailings: form.mailings.clone(),
            analytics: form.analytics.clone(),
            delivery: form.delivery.clone(),
            boxes: form.boxes.clone(),
            approve: form.approve.clone(),
            daily: form.daily,
            ..AgentForm::default()
        },
    );
    let days = form.expires.trim().parse::<i64>().unwrap_or(0);
    let expires = (days > 0).then(|| chrono::Utc::now().timestamp() + days.min(3650) * 86_400);
    let name = if form.name.trim().is_empty() { default_name(&asked) } else { form.name.trim().to_string() };
    let from = format!("oauth · {}", auth::client_host(&asked.client));
    let agent_id = match state.store.oauth_agent(user.id, &asked.client.client_id) {
        Ok(Some(agent)) => match state.store.renew_oauth_agent(user.id, agent.id, &name, &rights, expires) {
            Ok(true) => {
                crate::audit::note(&state.store, Some(&user), "agent_changed", &name, &from);
                agent.id
            }
            Ok(false) => return problem(&state, &ctx, &word(&ctx, "told_agent_gone")),
            Err(e) => return problem(&state, &ctx, &super::explain(&e)),
        },
        Ok(None) => match state.store.create_oauth_agent(user.id, &name, &rights, expires, &asked.client.client_id) {
            Ok(id) => {
                crate::audit::note(&state.store, Some(&user), "agent_created", &name, &from);
                id
            }
            Err(e) => return problem(&state, &ctx, &super::explain(&e)),
        },
        Err(e) => return render_error(e),
    };
    match state.store.issue_agent_code(agent_id, &asked.client.client_id, &asked.redirect_uri, &asked.challenge) {
        Ok(code) => Redirect::to(&auth::back_to(&asked.redirect_uri, &[("code", Some(&code)), ("state", asked.state.as_deref())])).into_response(),
        Err(e) => render_error(e),
    }
}
