// SPDX-License-Identifier: AGPL-3.0-only
//! Mailbox sign-in without a password: the way to the service and back.
//!
//! `/oauth/start` sends the person to Google or Microsoft, `/oauth/callback`
//! meets them with a code, exchanges the code for tokens and connects the mailbox. Between
//! them is a one-time memory (`Shown`): which person left, for which service and with
//! which check word. It also cuts off a foreign return:
//! a link with a code slipped to a signed-in person from outside, without a record of
//! their own departure, connects nothing.

use axum::extract::{Query, State};
use axum::response::{IntoResponse, Redirect, Response};
use axum_extra::extract::CookieJar;
use serde::Deserialize;

use super::{AppState, current_user, urlencode};
use crate::imap::{ImapConfig, ImapConnection};
use crate::oauth::{self, Provider, Refused};
use crate::store::models::Role;
use crate::store::oauth::App;
use crate::store::users::NewAccount;

/// What the person left for the service with.
#[derive(Debug, Clone)]
pub struct Pending {
    pub user_id: i64,
    pub provider: String,
    /// The check word: goes to the service together with the code.
    pub verifier: String,
    /// The mailbox being signed into again; `None` means connecting a new one.
    pub account_id: Option<i64>,
}

fn back(anchor: &str, added: &str) -> Response {
    Redirect::to(&format!("/settings?added={}#{anchor}", urlencode(added))).into_response()
}

fn failed(anchor: &str, reason: &str) -> Response {
    Redirect::to(&format!("/settings?failed={}#{anchor}", urlencode(reason))).into_response()
}

#[derive(Debug, Deserialize)]
pub struct StartQuery {
    #[serde(default)]
    pub provider: String,
    /// Sign in again for an already connected mailbox.
    #[serde(default, deserialize_with = "super::or_zero")]
    pub account: i64,
}

/// Sends the person to the service to grant permission.
pub async fn start(State(state): State<AppState>, jar: CookieJar, Query(query): Query<StartQuery>) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };
    let anchor = if query.account > 0 { format!("mbox-{}", query.account) } else { "mailboxes".to_string() };
    let Some(provider) = oauth::provider(&query.provider) else {
        return failed(&anchor, "told_oauth_off");
    };
    let app = match state.store.oauth_app(&state.key, provider.id) {
        Ok(Some(app)) => app,
        _ => return failed(&anchor, "told_oauth_off"),
    };

    // Signing in again is allowed only into one's own mailbox, and only with the same service.
    let mut hint = None;
    if query.account > 0 {
        let own = state.store.list_accounts(user.id).unwrap_or_default().into_iter().find(|a| a.id == query.account);
        let manages = state.store.may_manage(user.id, query.account).unwrap_or(false);
        match own {
            Some(account) if manages => hint = Some(account.email),
            _ => return failed(&anchor, "settings_no_rights"),
        }
    }

    let (state_word, verifier, challenge) = match (crate::store::outreach::new_token(), oauth::proof()) {
        (Ok(word), Ok((verifier, challenge))) => (word, verifier, challenge),
        _ => return failed(&anchor, "told_oauth_later"),
    };
    let url = match provider.authorize_url(&app, &oauth::redirect_uri(), &state_word, &challenge, hint.as_deref()) {
        Ok(url) => url,
        Err(e) => {
            tracing::warn!("sign-in with {}: URL not built: {e:#}", provider.name);
            return failed(&anchor, "told_oauth_later");
        }
    };
    state.shown.put_grant(
        &state_word,
        Pending {
            user_id: user.id,
            provider: provider.id.to_string(),
            verifier,
            account_id: (query.account > 0).then_some(query.account),
        },
    );
    Redirect::to(&url).into_response()
}

#[derive(Debug, Deserialize)]
pub struct CallbackQuery {
    #[serde(default)]
    pub code: String,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub error: String,
}

/// Meets the person coming back from the service.
pub async fn callback(State(state): State<AppState>, jar: CookieJar, Query(query): Query<CallbackQuery>) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };
    // The departure record is one-time and only one's own.
    let Some(pending) = state.shown.take_grant(&query.state).filter(|pending| pending.user_id == user.id) else {
        return failed("mailboxes", "told_oauth_state");
    };
    let anchor = pending.account_id.map(|id| format!("mbox-{id}")).unwrap_or_else(|| "mailboxes".to_string());
    if !query.error.is_empty() || query.code.is_empty() {
        // The person clicked "cancel", or the service refused by itself.
        tracing::info!("sign-in with {}: access not granted ({})", pending.provider, query.error);
        return failed(&anchor, "told_oauth_denied");
    }
    let Some(provider) = oauth::provider(&pending.provider) else {
        return failed(&anchor, "told_oauth_off");
    };
    let app = match state.store.oauth_app(&state.key, provider.id) {
        Ok(Some(app)) => app,
        _ => return failed(&anchor, "told_oauth_off"),
    };

    match connect(&state, user.id, provider, &app, &pending, &query.code).await {
        Ok(account_id) => {
            let mailbox = state.store.every_account().ok().and_then(|all| all.into_iter().find(|a| a.id == account_id)).map(|a| a.email).unwrap_or_default();
            crate::audit::note(&state.store, Some(&user), "box_added", &mailbox, provider.id);
            back(&format!("mbox-{account_id}"), "oauth_connected")
        }
        Err(e) => {
            tracing::warn!("sign-in with {}: mailbox not connected: {e:#}", provider.name);
            failed(&anchor, &super::explain(&e))
        }
    }
}

/// Exchanges the code for tokens and connects the mailbox (or refreshes the permission of
/// an already connected one). Returns the mailbox number.
async fn connect(
    state: &AppState,
    user_id: i64,
    provider: &'static Provider,
    app: &App,
    pending: &Pending,
    code: &str,
) -> anyhow::Result<i64> {
    let told = crate::i18n::told;
    let tokens = provider.exchange(app, &oauth::redirect_uri(), code, &pending.verifier).await.map_err(|refused| {
        tracing::warn!("sign-in with {}: tokens not issued: {}", provider.name, refused.said());
        match refused {
            // The code was not accepted: it expired while the person was thinking, or was already used.
            Refused::Revoked(_) => anyhow::Error::new(told("told_oauth_state")),
            Refused::Later(_) => anyhow::Error::new(told("told_oauth_later")),
        }
    })?;
    let email = tokens.email.clone().ok_or_else(|| anyhow::Error::new(told("told_oauth_email")))?;
    // Without a long token the mailbox would stop within an hour: the service must give one.
    let refresh = tokens.refresh.clone().ok_or_else(|| anyhow::Error::new(told("told_oauth_refresh")))?;
    let expires_at = chrono::Utc::now().timestamp() + tokens.expires_in;
    let mail = provider.mail();

    let accounts = state.store.list_accounts(user_id)?;
    let known = match pending.account_id {
        // Signing in again must give the same address: otherwise under the name of
        // one mailbox would be another one's mail.
        Some(id) => {
            let account = accounts.iter().find(|a| a.id == id).ok_or_else(|| anyhow::Error::new(told("told_no_mailbox")))?;
            anyhow::ensure!(account.email.eq_ignore_ascii_case(&email), told("told_oauth_other"));
            Some(account.id)
        }
        // The same address is already connected: refresh it instead of creating a second one.
        None => accounts.iter().find(|a| a.user_id == user_id && a.email.eq_ignore_ascii_case(&email)).map(|a| a.id),
    };

    // Before saving, sign in: Gmail may have IMAP turned off, and
    // a Microsoft organisation may forbid mail program sign-in.
    let config = ImapConfig::new(&mail.imap_host, &email, &tokens.access)
        .with_port(mail.imap_port)
        .with_security(mail.imap_security)
        .with_trust(crate::trust::policy(mail.trust.as_deref()))
        .with_bearer(true);
    tokio::time::timeout(std::time::Duration::from_secs(25), ImapConnection::connect(&config))
        .await
        .map_err(|_| anyhow::Error::new(told("told_oauth_imap")))?
        .map_err(|e| {
            tracing::warn!("sign-in with {}: mail server refused {email}: {e:#}", provider.name);
            anyhow::Error::new(told("told_oauth_imap"))
        })?;

    let account_id = match known {
        Some(id) => {
            anyhow::ensure!(state.store.may_manage(user_id, id).unwrap_or(false), told("told_no_mailbox"));
            state.store.set_account_servers(id, &mail)?;
            id
        }
        None => state.store.create_account(
            &state.key,
            &NewAccount {
                user_id,
                label: email.clone(),
                email: email.clone(),
                color: String::new(),
                imap_host: mail.imap_host.clone(),
                imap_port: mail.imap_port,
                imap_security: mail.imap_security,
                imap_user: email.clone(),
                imap_password: String::new(),
                smtp_host: mail.smtp_host.clone(),
                smtp_port: mail.smtp_port,
                smtp_security: mail.smtp_security,
                smtp_user: email.clone(),
                smtp_password: String::new(),
                imap_trust: mail.trust.clone(),
                smtp_trust: mail.trust.clone(),
            },
        )?,
    };
    state.store.save_oauth_tokens(&state.key, account_id, provider.id, &tokens.access, Some(&refresh), expires_at)?;
    // The old connection holds the old token: let the pool open a new one.
    state.imap.forget(account_id).await;
    tracing::info!("sign-in with {}: mailbox {email} connected", provider.name);
    Ok(account_id)
}

#[derive(Debug, Deserialize)]
pub struct AppForm {
    pub action: String,
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub client_id: String,
    #[serde(default)]
    pub client_secret: String,
    #[serde(default)]
    pub tenant: String,
}

/// Service app details are shared by the installation, so the
/// administrator saves them.
pub async fn app(State(state): State<AppState>, jar: CookieJar, axum::Form(form): axum::Form<AppForm>) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };
    if user.role != Role::Admin {
        return failed("grants", "settings_no_rights");
    }
    let Some(provider) = oauth::provider(&form.provider) else {
        return failed("grants", "told_oauth_off");
    };

    let done = match form.action.as_str() {
        "drop" => state.store.drop_oauth_app(provider.id).map(|()| "oauth_app_dropped"),
        _ => {
            // The tenant goes into the service address: only what tenant names
            // and numbers are made of.
            let tenant = form.tenant.trim();
            if !tenant.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-')) || tenant.len() > 80 {
                return failed("grants", "told_oauth_tenant");
            }
            let app = App { client_id: form.client_id, client_secret: form.client_secret, tenant: tenant.to_string() };
            state.store.set_oauth_app(&state.key, provider.id, &app).map(|()| "oauth_app_saved")
        }
    };
    match done {
        Ok(word) => {
            crate::audit::note(&state.store, Some(&user), word, provider.id, "");
            back("grants", word)
        }
        Err(e) => failed("grants", &super::explain(&e)),
    }
}
