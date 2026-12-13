// SPDX-License-Identifier: AGPL-3.0-only
//! Passkeys: add them in settings, sign in with them from the sign-in page.
//!
//! The page talks to the device (`navigator.credentials`), the server
//! gives it a challenge and checks the answer. The page asks for the challenge with a request, and
//! sends the answer with a plain form: sign-in ends the same way as a password
//! sign-in, with a jump into the mail with an issued session, without a separate path.

use axum::extract::{Query, State};
use axum::http::{HeaderMap, header};
use axum::response::{IntoResponse, Redirect, Response};
use axum_extra::extract::cookie::CookieJar;
use serde::Deserialize;

use super::{AppState, LangQuery, client_ip, current_user, page_context, resolve_locale};
use crate::passkey::{self, Party};

/// Bytes in the form the page expects.
fn encoded(bytes: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// A challenge for a new key, for a signed-in person. The page takes it to the
/// device: "create a key for this site and this person".
pub async fn start_add(State(state): State<AppState>, jar: CookieJar) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return axum::http::StatusCode::UNAUTHORIZED.into_response();
    };
    let party = Party::ours();
    let Ok((token, challenge)) = state.passkeys.issue(Some(user.id)) else {
        return axum::http::StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let known: Vec<String> = state.store.passkeys(user.id).unwrap_or_default().into_iter().map(|key| key.cred_id).collect();
    let shown = if user.display_name.trim().is_empty() { user.login.clone() } else { user.display_name.clone() };
    axum::Json(serde_json::json!({
        "token": token,
        "challenge": challenge,
        "rp": { "id": party.rp_id, "name": "mailrust" },
        "user": { "id": encoded(passkey::handle_of(user.id).as_bytes()), "name": user.login, "displayName": shown },
        // Which keys we accept, in order of preference.
        "kinds": passkey::KINDS,
        // Keys the person already has: the same device will not be added twice.
        "exclude": known,
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
pub struct ManageForm {
    /// `add` records a new key, `rename` renames, `drop` removes.
    #[serde(default)]
    pub action: String,
    /// The row number, for `rename` and `drop`.
    #[serde(default, deserialize_with = "super::maybe")]
    pub id: Option<i64>,
    #[serde(default)]
    pub name: String,
    // Further: what the device sent when adding.
    #[serde(default)]
    pub token: String,
    #[serde(default)]
    pub cred: String,
    #[serde(default)]
    pub client: String,
    #[serde(default)]
    pub device: String,
    #[serde(default)]
    pub key: String,
    #[serde(default, deserialize_with = "super::or_zero")]
    pub alg: i64,
}

fn back(note: &str, key: &str) -> Response {
    Redirect::to(&format!("/settings?{note}={key}#passkeys")).into_response()
}

/// A person's keys: record a new one, rename, remove.
pub async fn manage(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(query): Query<LangQuery>,
    axum::Form(form): axum::Form<ManageForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };
    let store = &state.store;

    match form.action.as_str() {
        "add" => {
            // The challenge is the one issued to this person, and only once.
            let Some(challenge) = state.passkeys.take(&form.token, Some(user.id)) else {
                return back("failed", "told_passkey_late");
            };
            let checked = (|| -> anyhow::Result<(String, u32)> {
                passkey::check_registration(
                    &Party::ours(),
                    &challenge,
                    &form.cred,
                    &passkey::decode(&form.client)?,
                    &passkey::decode(&form.device)?,
                    &passkey::decode(&form.key)?,
                    form.alg,
                )
            })();
            let (public_key, count) = match checked {
                Ok(found) => found,
                Err(e) => {
                    // Not a warning: a simply failed attempt ends this way too,
                    // and the person need not be told the reason: it
                    // is needed only by whoever investigates.
                    tracing::info!("passkey {} not accepted: {e:#}", user.login);
                    return back("failed", "told_passkey_bad");
                }
            };
            // Without a name, a key is called after the device it was added from:
            // "Chrome · Mac" in the list says more than an empty string.
            let name = if form.name.trim().is_empty() {
                let ctx = page_context(resolve_locale(&jar, &headers, &query), &jar);
                let agent = headers.get(header::USER_AGENT).and_then(|v| v.to_str().ok()).unwrap_or("");
                super::settings::short_agent(agent, &ctx.dict)
            } else {
                form.name.trim().to_string()
            };
            match store.add_passkey(user.id, form.cred.trim().trim_end_matches('='), form.alg, &public_key, count, &name) {
                Ok(_) => {
                    crate::audit::note(store, Some(&user), "passkey_added", &name, "");
                    back("added", "passkey_added")
                }
                Err(e) => back("failed", e.downcast_ref::<crate::i18n::Told>().map(|told| told.0).unwrap_or("told_passkey_bad")),
            }
        }
        "rename" => match store.rename_passkey(user.id, form.id.unwrap_or(0), &form.name) {
            Ok(true) => back("added", "passkey_renamed"),
            _ => back("failed", "told_passkey_none"),
        },
        "drop" => match store.drop_passkey(user.id, form.id.unwrap_or(0)) {
            Ok(Some(gone)) => {
                crate::audit::note(store, Some(&user), "passkey_dropped", &gone.name, "");
                back("added", "passkey_dropped")
            }
            _ => back("failed", "told_passkey_none"),
        },
        _ => Redirect::to("/settings#passkeys").into_response(),
    }
}

/// A challenge for sign-in, for anyone: the key itself will name the person. The page
/// takes it to the device: "sign, if you have a key for this
/// site".
pub async fn start_login(State(state): State<AppState>) -> Response {
    let Ok((token, challenge)) = state.passkeys.issue(None) else {
        return axum::http::StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    axum::Json(serde_json::json!({ "token": token, "challenge": challenge, "rp_id": Party::ours().rp_id })).into_response()
}

#[derive(Debug, Deserialize)]
pub struct LoginForm {
    #[serde(default)]
    pub token: String,
    #[serde(default)]
    pub cred: String,
    #[serde(default)]
    pub client: String,
    #[serde(default)]
    pub device: String,
    #[serde(default)]
    pub signature: String,
    /// Whom the device considers the key's owner, if it named one.
    #[serde(default)]
    pub handle: String,
}

/// The name under which a failed passkey sign-in goes into the log when the person
/// cannot be named yet.
const NOBODY: &str = "passkey";

/// Passkey sign-in: the device's signature under our challenge. If it matches, the same
/// session as after password and code: the device checked the person itself.
pub async fn finish_login(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(query): Query<LangQuery>,
    axum::Form(form): axum::Form<LoginForm>,
) -> Response {
    let locale = resolve_locale(&jar, &headers, &query);
    let ctx = page_context(locale, &jar);
    let word = |key: &str| ctx.dict.get(key).cloned().unwrap_or_default();
    let ip = client_ip(&headers);
    let user_agent = headers.get(header::USER_AGENT).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let store = &state.store;

    // Locked after a run of failures, like password sign-in. Counted only by
    // address, without a name: keys must not share one "name" for everyone,
    // otherwise five strangers' misses would lock passkey sign-in for all.
    if let Ok(left) = store.login_locked(&ip, "") {
        if left > 0 {
            let message = word("login_locked").replace("{n}", &((left / 60) + 1).to_string());
            return super::views::render_login(&state, &ctx, Some(&message));
        }
    }
    let refuse = |who: &str, why: &str| {
        // The reason goes to the server log; the person gets the same words: what
        // exactly did not match is no business of someone guessing.
        tracing::info!("passkey sign-in refused ({who}): {why}");
        store.note_attempt(&ip, "", false).ok();
        crate::audit::note(store, None, "login_failed", "", if who.is_empty() { NOBODY } else { who });
        super::views::render_login(&state, &ctx, Some(&word("passkey_refused")))
    };

    let Some(challenge) = state.passkeys.take(&form.token, None) else {
        return refuse("", "the challenge expired or was already used");
    };
    let Ok(Some(key)) = store.passkey_by_cred(form.cred.trim().trim_end_matches('=')) else {
        return refuse("", "no such key");
    };
    // A disabled person gets no sign-in by key, just as by password.
    let Some(user) = store.list_users().unwrap_or_default().into_iter().find(|user| user.id == key.user_id && user.is_active) else {
        return refuse("", "the key's person is disabled");
    };

    let checked = (|| -> anyhow::Result<u32> {
        // The device names whose key it is itself; if it names someone else, we
        // have different records for them, and such a signature cannot be trusted.
        let handle = passkey::decode(&form.handle).unwrap_or_default();
        anyhow::ensure!(handle.is_empty() || handle == passkey::handle_of(user.id).as_bytes(), "the device names another person as the key's owner");
        passkey::check_assertion(
            &Party::ours(),
            &challenge,
            key.alg,
            &key.public_key,
            key.sign_count,
            &passkey::decode(&form.client)?,
            &passkey::decode(&form.device)?,
            &passkey::decode(&form.signature)?,
        )
    })();
    match checked {
        Ok(count) => {
            if let Err(e) = store.touch_passkey(key.id, count) {
                tracing::warn!("passkey {}: counter not saved: {e:#}", key.id);
            }
            store.note_attempt(&ip, "", true).ok();
            super::open_session(&state, jar, user.id, &user_agent, &ip, "login_passkey")
        }
        Err(e) => refuse(&user.login, &format!("{e:#}")),
    }
}
