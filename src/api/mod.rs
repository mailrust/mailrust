// SPDX-License-Identifier: AGPL-3.0-only
//! The HTTP layer: pages, sign-in, language choice.
//!
//! Markup is assembled on the server. This is not dogma for its own sake: the email list
//! must appear at once, not after the browser downloads, parses and
//! runs kilobytes of scripts. Interactivity is added on top of ready HTML.

pub mod actions;
pub mod admin;
mod account;
mod agents;
mod consent;
mod docs;
pub mod analytics;
pub mod assist;
pub mod booking;
mod business;
pub mod compose;
pub mod calendar;
pub mod contacts;
pub mod delivery;
mod demo;
mod licenses;
mod polar;
mod export;
mod hosting;
pub mod mailing;
pub mod oauth;
pub mod once;
pub mod outreach;
pub mod passkeys;
pub mod react;
pub mod settings;
mod setup;
pub mod tasks;
pub mod shell;
pub mod sso;
pub mod subs;
pub mod team;
pub mod today;
pub mod undo;
pub mod v1;
pub mod views;
pub(crate) mod www;

use std::sync::Arc;

use anyhow::Result;
use axum::Router;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum_extra::extract::cookie::{Cookie, CookieJar, SameSite};
use minijinja::Environment;
use serde::Deserialize;

use crate::crypto::MasterKey;
use crate::i18n;
use crate::imap::ImapConfig;

use crate::store::Store;
use crate::store::users::User;

const SESSION_COOKIE: &str = "mailrust_session";

/// The styles' content. One source, both for serving and for the fingerprint.
pub(crate) const STYLESHEET: &str = include_str!("../../static/app.css");

/// The whole interface script in one file. There is no code in the page markup:
/// that lets the protection header forbid inline scripts, and
/// an email's markup, however the sender built it, executes nothing.
const SCRIPT: &str = include_str!("../../static/app.js");

/// Fonts are baked into the binary together with the styles.
///
/// Our own typography is half of the interface's character, and taking it from a third-party
/// CDN is not allowed: mail must not tell someone else's server when it is opened.
/// Everything for installing to the home screen. In the binary, like the styles: on
/// installation nothing has to be laid out on disk.
const SERVICE_WORKER: &str = include_str!("../../static/sw.js");
const MANIFEST: &str = include_str!("../../static/manifest.json");
const ICON_192: &[u8] = include_bytes!("../../static/icon-192.png");
const ICON_512: &[u8] = include_bytes!("../../static/icon-512.png");
/// The link picture for social networks and messengers (1200×630).
const OG_IMAGE: &[u8] = include_bytes!("../../static/og.png");
const BADGE: &[u8] = include_bytes!("../../static/badge.png");

/// The tab icon. The main one is vector: it is one for all sizes and changes
/// its colour by itself together with the browser's look. Raster ones are fallbacks, for
/// those that do not understand SVG in a tab, and for `/favicon.ico`, which
/// browsers request by themselves without asking the markup.
const FAVICON_SVG: &str = include_str!("../../static/favicon.svg");
const FAVICON_32: &[u8] = include_bytes!("../../static/favicon-32.png");
const FAVICON_16: &[u8] = include_bytes!("../../static/favicon-16.png");

const FONT_SANS: &[u8] = include_bytes!("../../static/fonts/geist.woff2");
const FONT_MONO: &[u8] = include_bytes!("../../static/fonts/geist-mono.woff2");

/// The styles' fingerprint for an address like `/assets/app.css?v=1a2b3c`.
///
/// Without it the browser keeps an old copy exactly as long as the cache header
/// allows, and edits do not reach the user. The fingerprint changes
/// together with the file, so the cache resets by itself exactly when needed.
pub fn asset_version() -> String {
    use sha2::{Digest, Sha256};
    use std::sync::OnceLock;

    // One fingerprint for the styles and the script: they are edited together and must
    // reach the browser together.
    fn print(css: &str, js: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(css.as_bytes());
        hasher.update(js.as_bytes());
        let digest = hasher.finalize();
        hex::encode(&digest[..6])
    }

    // In development the fingerprint is computed from the files on disk: the address changes
    // with every edit, and the browser does not keep the previous copy.
    if crate::dev::dir().is_some() {
        let css = crate::dev::read("static/app.css").unwrap_or_default();
        let js = crate::dev::read("static/app.js").unwrap_or_default();
        return print(&css, &js);
    }

    static CELL: OnceLock<String> = OnceLock::new();
    CELL.get_or_init(|| print(STYLESHEET, SCRIPT)).clone()
}

/// Page templates: the name and the baked text.
const TEMPLATES: [(&str, &str); 52] = [
    ("layout.html", include_str!("../../templates/layout.html")),
    ("docs/page.html", include_str!("../../templates/docs/page.html")),
    // The product site is only on mailrust.com; see `www`.
    ("site/base.html", include_str!("../../templates/site/base.html")),
    ("site/parts.html", include_str!("../../templates/site/parts.html")),
    ("site/home.html", include_str!("../../templates/site/home.html")),
    ("site/ai-agents.html", include_str!("../../templates/site/ai-agents.html")),
    ("site/hosting.html", include_str!("../../templates/site/hosting.html")),
    ("site/email-marketing.html", include_str!("../../templates/site/email-marketing.html")),
    ("site/install.html", include_str!("../../templates/site/install.html")),
    ("site/security.html", include_str!("../../templates/site/security.html")),
    ("site/email-management.html", include_str!("../../templates/site/email-management.html")),
    ("site/pricing.html", include_str!("../../templates/site/pricing.html")),
    ("site/plans.html", include_str!("../../templates/site/plans.html")),
    ("site/landing.html", include_str!("../../templates/site/landing.html")),
    ("site/checkup.html", include_str!("../../templates/site/checkup.html")),
    ("site/headers.html", include_str!("../../templates/site/headers.html")),
    ("site/account.html", include_str!("../../templates/site/account.html")),
    ("brand_mark.html", include_str!("../../templates/brand_mark.html")),
    ("agents.html", include_str!("../../templates/agents.html")),
    ("business.html", include_str!("../../templates/business.html")),
    ("licenses.html", include_str!("../../templates/licenses.html")),
    ("agent_rights.html", include_str!("../../templates/agent_rights.html")),
    ("consent.html", include_str!("../../templates/consent.html")),
    ("setup.html", include_str!("../../templates/setup.html")),
    ("meet.html", include_str!("../../templates/meet.html")),
    ("icons.html", include_str!("../../templates/icons.html")),
    ("styleguide.html", include_str!("../../templates/styleguide.html")),
    ("error.html", include_str!("../../templates/error.html")),
    ("mailparts.html", include_str!("../../templates/mailparts.html")),
    ("composer.html", include_str!("../../templates/composer.html")),
    ("components.html", include_str!("../../templates/components.html")),
    ("login.html", include_str!("../../templates/login.html")),
    ("calendar.html", include_str!("../../templates/calendar.html")),
    ("contacts.html", include_str!("../../templates/contacts.html")),
    ("tasks.html", include_str!("../../templates/tasks.html")),
    ("home.html", include_str!("../../templates/home.html")),
    ("rail.html", include_str!("../../templates/rail.html")),
    ("mail.html", include_str!("../../templates/mail.html")),
    ("reader.html", include_str!("../../templates/reader.html")),
    ("settings.html", include_str!("../../templates/settings.html")),
    ("admin.html", include_str!("../../templates/admin.html")),
    ("print.html", include_str!("../../templates/print.html")),
    ("today.html", include_str!("../../templates/today.html")),
    ("analytics.html", include_str!("../../templates/analytics.html")),
    ("outreach.html", include_str!("../../templates/outreach.html")),
    ("optout.html", include_str!("../../templates/optout.html")),
    ("delivery.html", include_str!("../../templates/delivery.html")),
    ("mailings.html", include_str!("../../templates/mailings.html")),
    ("issue.html", include_str!("../../templates/issue.html")),
    ("subscribe.html", include_str!("../../templates/subscribe.html")),
    ("subscriptions.html", include_str!("../../templates/subscriptions.html")),
    ("talkitem.html", include_str!("../../templates/talkitem.html")),
];

/// The product's markup.
///
/// The wrapper over the template engine exists for one reason: in development mode
/// templates are read from disk on every render, while in production the baked ones
/// are taken. Page handlers do not see the difference: they still
/// ask for a template by name and render it.
pub struct Templates {
    baked: Environment<'static>,
}

/// A template ready to render.
pub struct Page<'a> {
    name: &'a str,
    owner: &'a Templates,
}

/// A number from the page address that may not be there.
///
/// An empty value is the same as absence. The search form sends all
/// its fields, and unfilled ones arrive empty: `box_id=&days=`. A strict
/// parse answered that with a 400 refusal, and searching from the search line with Enter
/// opened an empty page. An unreadable number also means "not set": the address
/// can be typed by hand, and an error in it is no reason to bring the screen down.
pub(crate) fn maybe<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: std::str::FromStr,
{
    use serde::Deserialize;
    let raw = Option::<String>::deserialize(deserializer)?;
    Ok(raw.and_then(|value| value.trim().parse().ok()))
}

/// The same for a number with a default: empty or unreadable means zero.
pub(crate) fn or_zero<'de, D>(deserializer: D) -> Result<i64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(maybe::<D, i64>(deserializer)?.unwrap_or(0))
}

/// A number with a word in the right form right in the markup:
/// `{{ f.unseen | plural("count_new") }}` → "1 new", "3 new".
///
/// The words are taken from the page dictionary (`t`). Without this the counter in a template
/// was assembled from a number and one form for all: "1 new" in a plural form.
fn plural_filter(state: &minijinja::State, count: i64, base: String) -> String {
    let Some(dict) = state.lookup("t") else {
        return count.to_string();
    };
    let word = |key: &str| {
        dict.get_attr(key)
            .ok()
            .and_then(|value| value.as_str().map(str::to_string))
    };

    let locale = word("locale_code").unwrap_or_else(|| crate::i18n::FALLBACK.to_string());
    let form = crate::i18n::plural_form(&locale, count);

    match word(&format!("{base}_{form}")).or_else(|| word(&format!("{base}_many"))) {
        Some(found) => format!("{count} {found}"),
        None => count.to_string(),
    }
}

/// What the markup uses beyond what is built into the engine. One place for
/// both environments: the baked one and the one read from disk.
fn equip(env: &mut Environment<'_>) {
    env.add_filter("plural", plural_filter);
}

impl Templates {
    fn baked() -> Result<Self> {
        let mut baked = Environment::new();
        equip(&mut baked);
        for (name, source) in TEMPLATES {
            baked.add_template(name, source)?;
        }
        Ok(Self { baked })
    }

    pub fn get_template<'a>(&'a self, name: &'a str) -> Result<Page<'a>, minijinja::Error> {
        // A typo in a name must surface here, not when rendering.
        self.baked.get_template(name)?;
        Ok(Page { name, owner: self })
    }
}

impl Page<'_> {
    pub fn render<S: serde::Serialize>(&self, ctx: S) -> Result<String, minijinja::Error> {
        let Some(dir) = crate::dev::dir() else {
            return self.owner.baked.get_template(self.name)?.render(ctx);
        };

        // Development: the environment is rebuilt from files. Expensive for
        // production and exactly what is needed when laying out: an edit is visible at once.
        let mut fresh = Environment::new();
        equip(&mut fresh);
        for (name, baked) in TEMPLATES {
            let source = std::fs::read_to_string(dir.join("templates").join(name))
                .unwrap_or_else(|_| baked.to_string());
            fresh.add_template_owned(name, source)?;
        }
        fresh.get_template(self.name)?.render(ctx)
    }
}
const LOCALE_COOKIE: &str = "mailrust_locale";

#[derive(Clone)]
pub struct AppState {
    pub store: Store,
    pub key: MasterKey,
    pub templates: Arc<Templates>,
    /// Where to put downloaded email bodies.
    pub data_dir: std::path::PathBuf,
    /// Live connections to mail servers.
    pub imap: crate::imap::pool::ImapPool,
    /// A short memory of how to undo the last action.
    pub undo: std::sync::Arc<undo::UndoStore>,
    /// Secrets shown once: the second-factor key, backup codes.
    pub shown: std::sync::Arc<once::Shown>,
    /// Who is writing a reply to which email now, for shared mailboxes.
    pub presence: std::sync::Arc<team::Presence>,
    /// When the client was started, for the administrator console.
    pub started_at: i64,
    /// Names recorded as own link addresses: a request that came by
    /// such a name is open only to what the email's recipient sees.
    pub links: std::sync::Arc<crate::links::Hosts>,
    /// Passkey challenges: what they are sealed with and which were already answered.
    pub passkeys: std::sync::Arc<crate::passkey::Challenges>,
}

impl AppState {
    /// Mailbox connection settings together with the decrypted password.
    pub fn imap_config(&self, account: &crate::store::users::Account) -> Result<ImapConfig> {
        crate::mailops::imap_config(&self.store, &self.key, account)
    }

    /// A raw email: from disk, and if it is not there, from the server.
    ///
    /// The server connection is taken only when it cannot be done without.
    /// It is one per mailbox, and if we took it in advance, opening an email, a file
    /// from it and a reply to it would wait until sync released
    /// the connection, although the email has long been on disk.
    pub async fn raw_message(
        &self,
        account: &crate::store::users::Account,
        message: &crate::store::models::MessageFull,
    ) -> Result<Vec<u8>> {
        if let Some(raw) = crate::mailview::cached_raw(message) {
            return Ok(raw);
        }

        let config = self.imap_config(account)?;
        let mut session = self.imap.acquire(account.id).await;
        crate::mailview::load_raw(&self.store, &self.data_dir, &mut session, &config, message).await
    }
}

/// `Content-Disposition` for a download. A header allows only ASCII, while names are
/// often in Cyrillic, Greek or anything else, so the name goes twice: a safe ASCII stand-in
/// and the real one in a UTF-8 field browsers understand (RFC 6266).
pub(crate) fn attachment_disposition(name: &str) -> String {
    let ascii: String = name.chars().map(|c| if c.is_ascii_graphic() && c != '"' && c != '\\' { c } else { '_' }).collect();
    format!("attachment; filename=\"{ascii}\"; filename*=UTF-8''{}", urlencode(name))
}

#[cfg(test)]
#[test]
fn a_download_name_in_any_script_makes_a_valid_header() {
    let value = attachment_disposition("Отменено: \"отчёт\" 30.zip");
    assert!(axum::http::HeaderValue::from_str(&value).is_ok(), "{value}");
    assert!(value.starts_with("attachment; filename=\"________:_________30.zip\";"), "{value}");
    assert!(value.contains("filename*=UTF-8''%D0%9E"), "{value}");
}

/// Encodes a value for an address: both for the query string and for a file name
/// in the response header.
///
/// One for all. Earlier each module had its own copy, and they managed to
/// drift apart: four put a plus instead of a space, the fifth `%20`. A plus
/// is understood only by the query string, `%20` by everything, so that one stayed.
pub(crate) fn urlencode(value: &str) -> String {
    let mut out = String::with_capacity(value.len() * 3);
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(byte as char),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// The reverse conversion of `%D0%BF` into letters. It goes by bytes: a string from
/// an address may break off in the middle of a character, and it must not be cut as text.
pub(crate) fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    let digit = |byte: u8| (byte as char).to_digit(16).map(|d| d as u8);

    while at < bytes.len() {
        if bytes[at] == b'%' && at + 2 < bytes.len() {
            if let (Some(high), Some(low)) = (digit(bytes[at + 1]), digit(bytes[at + 2])) {
                out.push(high * 16 + low);
                at += 3;
                continue;
            }
        }
        out.push(bytes[at]);
        at += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Explains to the person what did not work, in their language. See `problem`.
pub fn explain(error: &anyhow::Error) -> String {
    crate::problem::explain(error)
}

/// Everything any template needs: the language, the dictionary, the language list, the look.
#[derive(Clone)]
pub struct PageContext {
    pub locale: &'static str,
    pub dict: std::collections::HashMap<String, String>,
    pub locales: Vec<(&'static str, String)>,
    /// The theme and density, from a cookie; see `shell::look`.
    pub look: shell::Look,
}

pub fn router(
    store: Store,
    key: MasterKey,
    data_dir: std::path::PathBuf,
    imap: crate::imap::pool::ImapPool,
) -> Result<Router> {
    let links = Arc::new(crate::links::Hosts::new(&store));
    let releases = data_dir.join("releases");
    let state = AppState {
        store,
        key,
        templates: Arc::new(Templates::baked()?),
        data_dir,
        imap,
        undo: Arc::new(undo::UndoStore::new()),
        shown: Arc::new(once::Shown::new()),
        presence: Arc::new(team::Presence::new()),
        started_at: chrono::Utc::now().timestamp(),
        links,
        passkeys: Arc::new(crate::passkey::Challenges::new()?),
    };

    Ok(Router::new()
        .route("/", get(index))
        .route("/setup", get(setup::page).post(setup::submit))
        // The demo (demo.mailrust.com): sign-in with one button; see `crate::demo`.
        .route("/demo/enter", get(demo::enter).post(demo::enter))
        // MCP agents; see `crate::mcp`. The key is in a header, not in a cookie.
        .route(
            "/mcp",
            post(crate::mcp::endpoint)
                .get(crate::mcp::other)
                .delete(crate::mcp::other)
                .options(crate::mcp::auth::preflight)
                .layer(axum::extract::DefaultBodyLimit::max(4 * 1024 * 1024)),
        )
        // Agent sign-in over OAuth (claude.ai, ChatGPT…); see `crate::mcp::auth`.
        // The resource description, both at the address with a path (RFC 9728) and without.
        .route("/.well-known/oauth-protected-resource", get(crate::mcp::auth::resource_metadata).options(crate::mcp::auth::preflight))
        .route("/.well-known/oauth-protected-resource/mcp", get(crate::mcp::auth::resource_metadata).options(crate::mcp::auth::preflight))
        .route("/.well-known/oauth-authorization-server", get(crate::mcp::auth::server_metadata).options(crate::mcp::auth::preflight))
        .route("/.well-known/oauth-authorization-server/mcp", get(crate::mcp::auth::server_metadata).options(crate::mcp::auth::preflight))
        .route("/mcp/authorize", get(consent::page).post(consent::decide))
        .route("/mcp/register", post(crate::mcp::auth::register).options(crate::mcp::auth::preflight))
        .route("/mcp/token", post(crate::mcp::auth::token).options(crate::mcp::auth::preflight))
        .route("/mcp/revoke", post(crate::mcp::auth::revoke).options(crate::mcp::auth::preflight))
        // Client releases and the installer, from this same installation, if next to
        // the database there is a `releases` folder. Only mailrust.com has it: the release
        // is put there by the release build. For others it is simply 404.
        .route_service("/install.sh", tower_http::services::ServeFile::new(releases.join("install.sh")))
        .nest_service("/download", tower_http::services::ServeDir::new(&releases).append_index_html_on_directories(false))
        .route("/login", get(views::login_page).post(login_submit))
        .route("/login/code", post(login_code))
        // Passkey sign-in: a challenge to anyone, the answer as a form.
        .route("/login/passkey/start", post(passkeys::start_login))
        .route("/login/passkey", post(passkeys::finish_login))
        // Single sign-on: to the organisation's sign-in service and back.
        .route("/login/sso", get(sso::start))
        .route("/login/sso/callback", get(sso::callback))
        .route("/settings/sso", post(sso::manage))
        .route("/settings/sso/link", get(sso::link))
        .route("/admin/sso", post(sso::admin))
        .route("/logout", post(logout))
        .route("/today", get(today::page))
        .route("/analytics", get(analytics::page))
        .route("/analytics/export", get(analytics::export))
        .route("/analytics/report", post(analytics::report))
        .route("/mail", get(views::mail_page))
        .route("/outreach", get(outreach::page))
        .route("/outreach/campaign", post(outreach::campaign_action))
        .route("/outreach/step", post(outreach::save_step))
        .route("/outreach/prospect", post(outreach::prospect_action))
        .route("/outreach/preview", get(outreach::preview).post(outreach::preview_typed))
        .route("/outreach/test", post(outreach::test))
        .route("/outreach/review", post(outreach::review))
        .route("/outreach/stop", post(outreach::stop_action))
        .route("/outreach/prospects.csv", get(outreach::export))
        // Unsubscribing from campaign emails: the email's recipient comes here, and
        // there is no sign-in here: the email token in the address itself lets them in.
        .route("/u/{token}", get(outreach::leave_ask).post(outreach::leave))
        .route("/delivery", get(delivery::page))
        .route("/delivery/check", post(delivery::check))
        .route("/delivery/probe", post(delivery::probe))
        .route("/delivery/key", post(delivery::key))
        .route("/delivery/link", post(delivery::link))
        .route("/mailings", get(mailing::page))
        .route("/mailings/list", post(mailing::list_action))
        // A list import is thousands of lines in one paste: the common limit of two
        // megabytes would cut it off silently.
        .route(
            "/mailings/subscriber",
            post(mailing::subscriber_action).layer(axum::extract::DefaultBodyLimit::max(24 * 1024 * 1024)),
        )
        .route("/mailings/subscribers.csv", get(mailing::export))
        .route("/mailings/issue", get(mailing::issue_page).post(mailing::issue_action))
        .route("/mailings/preview", post(mailing::preview))
        .route(
            "/mailings/media",
            post(mailing::add_media).layer(axum::extract::DefaultBodyLimit::max(mailing::MEDIA_MAX + 1024 * 1024)),
        )
        // Further on is what a subscriber sees: there is no sign-in here, the token
        // in the address itself lets them in.
        .route("/s/{key}", get(mailing::join_page).post(mailing::join).options(mailing::join_preflight))
        .route("/s/c/{token}", get(mailing::confirm_page).post(mailing::confirm))
        // Checking one's own link address: the client names itself.
        .route("/t/ping", get(delivery::link_ping))
        .route("/t/o/{name}", get(mailing::open_pixel))
        .route("/t/c/{token}/{n}", get(mailing::click))
        .route("/m/{name}", get(mailing::media))
        // The door for sites: a key in a header lets them in, not a cookie.
        .route("/api/v1/send", post(v1::send))
        .route("/api/v1/subscribers", post(v1::subscribe).delete(v1::unsubscribe))
        .route("/api/v1/lists", get(v1::lists))
        .route("/api/v1/campaigns", get(v1::campaigns))
        .route("/api/v1/prospects", get(v1::prospect_get).post(v1::prospects_add))
        .route("/api/v1/prospects/state", post(v1::prospect_state))
        // The hosting API: the host's billing and panel manage customers' mailboxes.
        .route("/api/hosting/v1/mailboxes", get(hosting::list).post(hosting::add))
        .route(
            "/api/hosting/v1/mailboxes/{email}",
            get(hosting::get).patch(hosting::change).delete(hosting::remove),
        )
        .route("/api/hosting/v1/domains", get(hosting::domains))
        .route("/api/hosting/v1/domains/{domain}", axum::routing::delete(hosting::remove_domain))
        .route("/api/hosting/v1/domains/{domain}/server", axum::routing::put(hosting::put_server).delete(hosting::drop_server))
        .route("/api/hosting/v1/usage", get(hosting::usage))
        // Sending and archive uploads go with a separate limit: the common default
        // is two megabytes, and everything bigger was cut off silently.
        .route(
            "/send",
            post(compose::send_submit).layer(axum::extract::DefaultBodyLimit::max(64 * 1024 * 1024)),
        )
        .route("/draft", post(compose::save_draft))
        .route("/draft/delete", post(compose::drop_draft))
        .route("/draft/file/delete", post(compose::drop_draft_file))
        .route(
            "/draft/picture",
            // A margin above the image limit for the form wrapper: a refusal by
            // weight must come in words, not as a broken connection.
            post(compose::add_picture)
                .layer(axum::extract::DefaultBodyLimit::max(compose::PICTURE_MAX + 4 * 1024 * 1024)),
        )
        .route("/draft/picture/{cid}", get(compose::picture))
        .route("/draft/dock", get(compose::dock))
        .route("/message/{id}/react", post(react::react))
        .route("/message/{id}/reactions", get(react::list))
        .route("/settings", get(settings::page))
        .route("/settings/account", post(settings::add))
        .route("/settings/accounts", post(settings::add_bulk))
        .route("/settings/account/edit", post(settings::account_action))
        .route("/settings/trust", post(settings::trust_answer))
        .route("/settings/person", post(settings::add_person))
        .route("/settings/password", post(settings::password))
        .route("/settings/access", post(settings::access))
        .route("/settings/avatar", post(settings::upload_avatar))
        .route("/settings/label", post(settings::label_action))
        .route("/settings/rule", post(settings::rule_action))
        .route("/settings/vacation", post(settings::vacation))
        .route("/settings/warmup", post(settings::warmup))
        .route("/settings/alias", post(settings::alias))
        .route("/settings/sessions", post(settings::revoke_sessions))
        .route("/settings/totp", post(settings::totp))
        .route("/settings/passkey/start", post(passkeys::start_add))
        .route("/settings/passkey", post(passkeys::manage))
        // The administrator console: an installation overview, the log, retention periods.
        .route("/admin", get(admin::page))
        .route("/admin/keep", post(admin::keep))
        .route("/admin/license", post(admin::license))
        // The seller's licenses, only on mailrust.com (see `licenses`).
        .route("/licenses", get(licenses::page).post(licenses::act))
        // The buyer's account, "My licenses", sign-in by a link to email.
        .route("/account", get(account::page).post(account::ask))
        .route("/account/send", post(account::resend))
        // Payments through Polar, only on mailrust.com (see `polar`).
        .route("/buy", get(polar::buy))
        .route("/polar/webhook", post(polar::webhook))
        .route("/license/next", post(polar::next))
        .route("/license/usage", post(polar::usage))
        .route("/trial/key", post(licenses::trial_key))
        .route("/account/billing", get(polar::billing))
        .route("/account/out", post(account::out))
        .route("/account/{token}", get(account::enter))
        .route("/admin/address", post(admin::address))
        .route("/admin/hosting", post(admin::hosting))
        .route(
            "/admin/brand",
            post(admin::brand).layer(axum::extract::DefaultBodyLimit::max(2 * 1024 * 1024)),
        )
        .route("/brand/logo", get(admin::brand_logo))
        .route("/admin/agents", post(admin::agents))
        .route("/admin/files", post(admin::files))
        .route("/admin/audit.csv", get(admin::audit_csv))
        .route("/settings/api", post(settings::api_key))
        .route("/settings/hooks", post(settings::hook))
        .route("/settings/tidy", post(settings::tidy))
        // Signing in to a mailbox without a password: to the service and back.
        .route("/oauth/start", get(oauth::start))
        .route("/oauth/callback", get(oauth::callback))
        .route("/settings/oauth", post(oauth::app))
        .route("/snippets", post(settings::snippet))
        .route("/followups", post(actions::followup))
        .route("/searches", post(actions::saved_search))
        .route("/export.mbox", get(export::mbox))
        .route("/settings/pgp", post(settings::pgp))
        .route("/settings/migrate", post(settings::migrate))
        .route("/settings/backup", post(settings::backup))
        .route("/tasks", get(tasks::page).post(tasks::act))
        .route("/agents", get(agents::page).post(agents::act))
        .route("/tasks/undo", post(tasks::undo))
        .route("/contacts", get(contacts::page))
        .route("/contacts/save", post(contacts::save))
        .route("/contacts/delete", post(contacts::delete))
        .route("/contacts/undo", post(contacts::undo))
        .route("/contacts/shared/save", post(contacts::shared_save))
        .route("/contacts/shared/delete", post(contacts::shared_delete))
        .route("/contacts/share", post(contacts::share))
        .route("/contacts/staff", post(contacts::staff))
        .route("/settings/assistant", post(assist::save))
        .route("/assist/write", post(assist::write))
        .route("/assist/brief", post(assist::brief))
        .route("/assist/ask", post(assist::ask))
        .route("/assist/replies", post(assist::replies))
        .route("/assist/thread", post(assist::thread))
        .route("/assist/translate", post(assist::translate))
        .route("/assist/proof", post(assist::proof))
        .route("/assist/next", post(assist::next))
        .route("/assist/today", post(assist::today))
        .route("/subscriptions", get(subs::page))
        .route("/subscriptions/off", post(subs::off))
        .route("/subscriptions/sweep", post(subs::sweep))
        .route("/subscriptions/block", post(subs::block))
        .route("/contacts.vcf", get(contacts::export))
        .route("/contacts/import", post(contacts::import))
        .route("/contacts/group", post(contacts::group))
        .route("/backups/{name}", get(settings::backup_file))
        .route("/calendar", get(calendar::page))
        .route("/calendar/new", post(calendar::create_meeting))
        .route("/calendar/event", post(calendar::event_action))
        .route("/calendar/feed", post(calendar::feed_action))
        .route("/calendar/booking", post(booking::save))
        // Meeting booking, pages for a guest: without sign-in.
        .route("/meet/{slug}", get(booking::page).post(booking::book))
        .route("/meet/cancel/{token}", get(booking::mine_page).post(booking::cancel))
        // The calendar subscription: the address itself lets in, without a session.
        .route("/cal/{name}", get(calendar::feed))
        .route(
            "/import.mbox",
            post(settings::import_mbox)
                .layer(axum::extract::DefaultBodyLimit::max(512 * 1024 * 1024)),
        )
        .route("/push/key", get(settings::push_key))
        .route("/push/subscribe", post(settings::push_subscribe))
        .route("/folders", post(settings::folder))
        // Without sign-in: the link is the key, and the recipient is a person outside.
        .route("/file/{token}", get(export::shared_file))
        .route("/avatar/{name}", get(settings::avatar))
        .route("/messages/action", post(actions::apply))
        .route("/messages/undo", post(actions::undo))
        .route("/outbox/{id}/cancel", post(compose::cancel_send))
        .route("/outbox/{id}/now", post(compose::send_now))
        .route("/contacts/suggest", get(compose::suggest))
        .route("/news", get(views::news))
        .route("/assets/app.css", get(stylesheet))
        .route("/assets/app.js", get(script))
        // The product site: styles and script, and inner pages are any one-step address
        // that is not among our own (`www::PAGES`; without the site, 404).
        // The documentation is in every installation, without sign-in (see `docs`).
        .route("/docs", get(docs::index))
        .route("/docs/search.json", get(docs::search))
        // For AI agents: what mailrust is, and all the documentation (llmstxt.org).
        .route("/llms.txt", get(docs::llms))
        .route("/llms-full.txt", get(docs::llms_full))
        .route("/docker/{name}", get(www::docker_file))
        .route("/docs/{*path}", get(docs::page))
        // What's new is a documentation page; the release index leads here.
        .route("/changelog", get(|| async { Redirect::permanent("/docs/changelog") }))
        .route("/assets/site.css", get(www::stylesheet))
        .route("/assets/og.png", get(|| async { icon(OG_IMAGE) }))
        .route("/robots.txt", get(www::robots))
        // Google Search Console checks mailrust.com by this file (only with the site on).
        .route("/googlec50a301b14401a3f.html", get(www::google_verify))
        .route("/sitemap.xml", get(www::sitemap))
        .route("/assets/site.js", get(www::script))
        .route("/assets/shots/{name}", get(www::shot))
        .route("/{page}", get(www::inner))
        .route("/alternatives/{page}", get(www::inner))
        .route("/uses/{page}", get(www::inner))
        .route("/tools/{page}", get(www::tool).post(www::headers_tool))
        .route("/styleguide", get(styleguide))
        // The service worker lies in the root on purpose: the browser lets it
        // wake only pages that lie no deeper than itself.
        .route("/sw.js", get(service_worker))
        .route("/manifest.json", get(manifest))
        .route("/favicon.svg", get(|| async {
            (
                [
                    (header::CONTENT_TYPE, "image/svg+xml"),
                    (header::CACHE_CONTROL, "public, max-age=604800"),
                ],
                FAVICON_SVG,
            )
        }))
        // The browser requests this address by itself, even if the markup says
        // nothing about it. We serve png under the ico name: the format is recognised by
        // content, not by extension.
        .route("/favicon.ico", get(|| async { icon(FAVICON_32) }))
        .route("/static/favicon-32.png", get(|| async { icon(FAVICON_32) }))
        .route("/static/favicon-16.png", get(|| async { icon(FAVICON_16) }))
        .route("/static/icon-192.png", get(|| async { icon(ICON_192) }))
        .route("/static/icon-512.png", get(|| async { icon(ICON_512) }))
        .route("/static/badge.png", get(|| async { icon(BADGE) }))
        .route("/assets/geist.woff2", get(font_sans))
        .route("/assets/geist-mono.woff2", get(font_mono))
        .route("/logo/{domain}", get(logo))
        .route("/message/{id}/file/{index}", get(views::attachment))
        .route("/message/{id}/cid/{cid}", get(views::inline_image))
        .route("/message/{id}/raw", get(views::raw_message))
        .route("/message/{id}/print", get(views::print_message))
        .route("/message/{id}/receipt", post(views::send_receipt))
        .route("/message/{id}/note", post(views::set_note))
        // Shared work on a mailbox: the discussion and "who is replying".
        .route("/message/{id}/comment", post(team::comment))
        .route("/message/{id}/presence", get(team::presence).post(team::presence_set))
        .route("/message/{id}/seen", post(views::seen))
        .route("/news/seen", post(views::news_seen))
        .route("/messages/kind", post(actions::sort_senders))
        .route("/messages/mute", post(actions::mute))
        .route("/settings/notify", post(settings::notify))
        .route("/message/{id}/files.zip", get(views::attachments_zip))
        .route("/message/{id}/checks", get(views::file_checks))
        .route("/message/{id}/invite/{decision}", post(views::respond_invite))
        .route("/message/{id}/unsubscribe", post(views::unsubscribe))
        .route("/message/{id}/block", post(actions::block_sender))
        .route("/message/{id}/unblock", post(actions::unblock_sender))
        .fallback(|| async { StatusCode::NOT_FOUND })
        // The Business lock is inside the common wrapper: a refusal gets both the language and
        // the protection headers, like any page.
        .layer(axum::middleware::from_fn_with_state(state.clone(), business::gate))
        // The demo closes its own before the license: what is turned off in the demo is off
        // in any edition.
        .layer(axum::middleware::from_fn_with_state(state.clone(), demo::gate))
        .layer(axum::middleware::from_fn_with_state(state.clone(), around))
        .with_state(state))
}

/// What a page is allowed. One line for the whole product.
///
/// Scripts only our own, from a file: there are no inline ones in the markup at all, and
/// an email's markup, however the sender built it, executes nothing.
/// Inline styles are allowed: an email is shown in its own layout, and all of it
/// is in `style`. Images are open to the outside world: they are held separately
/// in confinement by the email window itself until the person presses "show".
pub(crate) const PAGE_POLICY: &str = "default-src 'self'; script-src 'self'; \
    style-src 'self' 'unsafe-inline'; img-src 'self' data: blob: https: http:; \
    font-src 'self'; connect-src 'self'; frame-src 'self' blob:; object-src 'none'; \
    base-uri 'self'; form-action 'self'; frame-ancestors 'self'; \
    worker-src 'self'; manifest-src 'self'";

/// The wrapper around every request: the time zone, protection headers and
/// human refusal pages.
async fn around(
    State(state): State<AppState>,
    jar: CookieJar,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    // The person's zone; see `when`. The browser reports it in a cookie; everything
    // the handler computes "in local time" will be computed in it.
    let zone = jar
        .get(crate::when::ZONE_COOKIE)
        .and_then(|cookie| crate::when::parse_zone(cookie.value()));

    // A refusal page is drawn only for whoever came for a page: for a script
    // waiting for data, markup instead of a response code would only get in the way.
    let wants_page = request.method() == axum::http::Method::GET
        && request
            .headers()
            .get(header::ACCEPT)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|accept| accept.contains("text/html"));
    let headers = request.headers().clone();

    // The request came by an own link address (`link.fornax.org`), not by
    // the client's address: it is open to what an email's recipient sees, and
    // nothing more. There is no sign-in page under a name foreign to it.
    let by_link = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(crate::links::host_of)
        .is_some_and(|host| state.links.has(&host));
    let shut = by_link && !crate::links::serves(request.uri().path());

    // The person's language; see `i18n::scope`. The same order as for pages:
    // the choice in the address, the saved choice, the browser's wish.
    let asked = request.uri().query().and_then(|query| {
        query
            .split('&')
            .find_map(|pair| pair.strip_prefix("lang="))
            .map(str::to_string)
    });
    let locale = resolve_locale(&jar, &headers, &LangQuery { lang: asked });

    // The client's address, for the action log; see `audit::scope`.
    let mut response = if shut {
        StatusCode::NOT_FOUND.into_response()
    } else {
        crate::audit::scope(
            client_ip(&headers),
            crate::when::scope(zone, crate::i18n::scope(locale, next.run(request))),
        )
        .await
    };

    // A bare refusal (no body and no type) we turn into our own page.
    // A refusal with its own content is not touched: the handler knew what it was serving.
    let status = response.status();
    let bare = !response.headers().contains_key(header::CONTENT_TYPE);
    if wants_page && bare {
        // An address that accepts only form submission is, for someone who opened
        // it in a browser, the same "no such page": the browser showed a bare refusal
        // as its own grey "site unavailable" page.
        let shown = match status {
            StatusCode::METHOD_NOT_ALLOWED => Some(StatusCode::NOT_FOUND),
            StatusCode::NOT_FOUND | StatusCode::FORBIDDEN | StatusCode::INTERNAL_SERVER_ERROR => Some(status),
            _ => None,
        };
        if let Some(status) = shown {
            response = error_page(&state, &jar, &headers, status);
        }
    }

    let out = response.headers_mut();
    let mut set = |name: &'static str, value: &'static str| {
        let name = header::HeaderName::from_static(name);
        // A header the handler set itself is kept: attachment
        // viewing has a stricter policy than the common one.
        if !out.contains_key(&name) {
            out.insert(name, header::HeaderValue::from_static(value));
        }
    };
    set("content-security-policy", PAGE_POLICY);
    set("x-content-type-options", "nosniff");
    set("x-frame-options", "SAMEORIGIN");
    // A link from an email must not tell someone else's site our mail's address.
    set("referrer-policy", "no-referrer");
    set("permissions-policy", "camera=(), microphone=(), geolocation=()");
    // A proxy in front of the installation (Cloudflare) must not rewrite pages:
    // it hides mail addresses in them from bots, while the mail updates the email list
    // by itself, without its decoder, and instead of senders there stood
    // "[email protected]". `no-transform` asks it not to touch the page.
    set("cache-control", "no-transform");
    // Our own HTTPS: the browser remembers that this place is only over it. Behind a proxy this
    // is the proxy's concern: it knows whether the address has HTTPS at all.
    if crate::tls::tls_on() {
        set("strict-transport-security", "max-age=31536000");
    }

    response
}

/// What to compress when serving: pages, styles, scripts, API answers, SVG.
/// Images, archives, database copies and releases are already compressed; compression
/// would delay the event stream (SSE), so it is not compressed either.
pub fn compressible(_: StatusCode, _: axum::http::Version, headers: &HeaderMap, _: &axum::http::Extensions) -> bool {
    let Some(kind) = headers.get(header::CONTENT_TYPE).and_then(|value| value.to_str().ok()) else {
        return false;
    };
    let kind = kind.split(';').next().unwrap_or_default().trim().to_ascii_lowercase();
    match kind.as_str() {
        "text/event-stream" => false,
        "application/json" | "application/javascript" | "application/manifest+json" | "application/xml" | "application/rss+xml"
        | "application/atom+xml" | "image/svg+xml" => true,
        _ => kind.starts_with("text/"),
    }
}

/// A refusal page in the person's language.
fn error_page(state: &AppState, jar: &CookieJar, headers: &HeaderMap, status: StatusCode) -> Response {
    let locale = resolve_locale(jar, headers, &LangQuery::default());
    let ctx = page_context(locale, jar);
    let code = status.as_u16();
    let word = |part: &str| ctx.dict.get(&format!("error_{code}_{part}")).cloned().unwrap_or_default();

    let rendered = state.templates.get_template("error.html").and_then(|template| {
        template.render(minijinja::context! {
            t => ctx.dict.clone(),
            locale => ctx.locale,
            asset_version => asset_version(),
            look => ctx.look,
            code => code,
            title => word("title"),
            text => word("text"),
        })
    });

    match rendered {
        Ok(html) => (status, Html(html)).into_response(),
        // If this did not work either, we serve the bare code: looping on an error
        // while rendering an error is pointless.
        Err(e) => {
            tracing::error!("error page not rendered: {e:#}");
            status.into_response()
        }
    }
}

#[derive(Deserialize, Default)]
pub struct LangQuery {
    pub lang: Option<String>,
}

/// Determines the page language.
///
/// The order is deliberate: an explicit choice in the address overrides everything, then
/// the saved choice, and only then what the browser asks for. That way a person who
/// switched the language once never thinks about it again.
pub fn resolve_locale(jar: &CookieJar, headers: &HeaderMap, query: &LangQuery) -> &'static str {
    let known = |code: &str| -> Option<&'static str> {
        i18n::available()
            .into_iter()
            .find(|(c, _)| *c == code)
            .map(|(c, _)| c)
    };

    if let Some(code) = query.lang.as_deref().and_then(known) {
        return code;
    }
    if let Some(code) = jar.get(LOCALE_COOKIE).and_then(|c| known(c.value())) {
        return code;
    }
    // The demo is in English: the emails, campaigns and mailings in it are English, and
    // a Russian interface on top of them was confusing. Russian is behind the switcher.
    if crate::demo::on() {
        return "en";
    }

    i18n::pick_from_header(
        headers
            .get(header::ACCEPT_LANGUAGE)
            .and_then(|v| v.to_str().ok()),
    )
}

pub fn page_context(locale: &'static str, jar: &CookieJar) -> PageContext {
    PageContext {
        locale,
        dict: i18n::dictionary(locale),
        locales: i18n::available(),
        look: shell::look(jar),
    }
}

/// Remembers the chosen language if it came from the address bar.
pub fn remember_locale(jar: CookieJar, query: &LangQuery, locale: &'static str) -> CookieJar {
    if query.lang.is_none() {
        return jar;
    }
    let mut cookie = Cookie::new(LOCALE_COOKIE, locale.to_string());
    cookie.set_path("/");
    cookie.set_same_site(SameSite::Lax);
    cookie.set_max_age(time::Duration::days(365));
    jar.add(cookie)
}

/// The domain root is the face of the product.
///
/// It is shown to everyone always, including signed-in people: it is the face of the product, not
/// an entrance hall. Mail lives at its own address, sign-in at its own; the home page
/// redirects nowhere and requires nothing.
async fn index(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(query): Query<LangQuery>,
) -> Response {
    // First launch is not done: there is nothing to look at here and nobody to sign in.
    if !setup::done(&state) {
        return Redirect::to("/setup").into_response();
    }
    // On mailrust.com the home page is the product site; in the client, the sign-in sign.
    if www::on() {
        return www::page(&state, &jar, "/");
    }
    // The demo has no sign-in sign: whoever opens its address goes straight into the client.
    if crate::demo::on() {
        return Redirect::to("/demo/enter").into_response();
    }
    let locale = resolve_locale(&jar, &headers, &query);
    let ctx = page_context(locale, &jar);

    let template = match state.templates.get_template("home.html") {
        Ok(t) => t,
        Err(e) => return render_error(e.into()),
    };

    match template.render(minijinja::context! {
        t => ctx.dict.clone(),
        locale => ctx.locale,
        locales => ctx.locales.clone(),
        asset_version => asset_version(),
        look => ctx.look,
    }) {
        Ok(html) => axum::response::Html(html).into_response(),
        Err(e) => render_error(e.into()),
    }
}

/// The real address of whoever came.
///
/// Through Cloudflare and nginx the proxy's address reaches us, not the person's:
/// by it all attempts would merge into one. We trust the headers: nobody but
/// our own proxy knocks here directly.
pub(crate) fn client_ip(headers: &HeaderMap) -> String {
    for name in ["cf-connecting-ip", "x-real-ip", "x-forwarded-for"] {
        if let Some(value) = headers.get(name).and_then(|v| v.to_str().ok()) {
            // In the list the first is the original sender, the rest are proxies.
            let first = value.split(',').next().unwrap_or("").trim();
            if !first.is_empty() {
                return first.to_string();
            }
        }
    }

    String::new()
}

/// Gets the user from the cookie. A database error is treated as "not signed in":
/// letting someone in on a check failure is not allowed.
pub fn current_user(state: &AppState, jar: &CookieJar) -> Option<User> {
    let token = jar.get(SESSION_COOKIE)?.value().to_string();
    state.store.user_by_session(&token).ok().flatten()
}

/// The half-sign-in cookie: the password matched, the code not yet.
const PENDING_COOKIE: &str = "mailrust_pending";

/// Where to return the person after sign-in, if they were sent to sign in by the agent
/// consent screen (`consent`). Only there: the path comes from a cookie that
/// the server set itself, and only `/mcp/authorize?…`.
const NEXT_COOKIE: &str = "mailrust_next";

pub(crate) fn next_cookie(path: &str) -> Cookie<'static> {
    use base64::Engine;
    let mut cookie = Cookie::new(NEXT_COOKIE, base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(path));
    cookie.set_path("/");
    cookie.set_http_only(true);
    cookie.set_same_site(SameSite::Lax);
    cookie.set_secure(!cfg!(debug_assertions));
    cookie.set_max_age(time::Duration::minutes(15));
    cookie
}

fn after_login(jar: &CookieJar) -> Option<String> {
    use base64::Engine;
    let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(jar.get(NEXT_COOKIE)?.value()).ok()?;
    let path = String::from_utf8(raw).ok()?;
    (path.starts_with("/mcp/authorize?") && !path.contains(['\\', '\r', '\n'])).then_some(path)
}

#[derive(Deserialize)]
struct LoginForm {
    login: String,
    password: String,
}

#[derive(Deserialize)]
struct CodeForm {
    code: String,
}

/// Puts a real session and lets in.
///
/// The address is recorded together with the session: in the device list it shows
/// whether a sign-in is one's own or someone else's. Earlier an empty string went here, and the
/// "from" column in the settings stayed empty.
///
/// `how` is how they signed in, as a log word: `login` by password, `login_passkey`
/// by passkey.
fn open_session(state: &AppState, jar: CookieJar, user_id: i64, user_agent: &str, ip: &str, how: &'static str) -> Response {
    let token = match state.store.create_session(user_id, user_agent, ip) {
        Ok(t) => t,
        Err(e) => return render_error(e),
    };
    // The log gets who signed in; they are not yet the request's "current person".
    if let Ok(Some(user)) = state.store.user_by_session(&token) {
        crate::audit::note(&state.store, Some(&user), how, "", "");
    }

    let mut cookie = Cookie::new(SESSION_COOKIE, token);
    cookie.set_path("/");
    cookie.set_http_only(true);
    // Lax, not Strict: with Strict following an external link would throw people out
    // to the sign-in form.
    cookie.set_same_site(SameSite::Lax);
    // Secure only under HTTPS, otherwise local debugging over http would silently
    // stop signing in.
    cookie.set_secure(!cfg!(debug_assertions));

    let to = after_login(&jar).unwrap_or_else(|| "/mail".to_string());
    let mut next = Cookie::from(NEXT_COOKIE);
    next.set_path("/");
    let jar = jar.remove(Cookie::from(PENDING_COOKIE)).remove(next).add(cookie);
    (jar, Redirect::to(&to)).into_response()
}

/// The first sign-in step passed (by password or the sign-in service), but the person
/// has a second one on: no session is issued, we ask for the code. Who they are until the code
/// is remembered by a separate short cookie.
fn ask_code(state: &AppState, jar: CookieJar, ctx: &PageContext, user_id: i64, user_agent: &str) -> Response {
    let token = match state.store.start_totp_login(user_id, user_agent) {
        Ok(t) => t,
        Err(e) => return render_error(e),
    };

    let mut cookie = Cookie::new(PENDING_COOKIE, token);
    cookie.set_path("/");
    cookie.set_http_only(true);
    cookie.set_same_site(SameSite::Lax);
    cookie.set_secure(!cfg!(debug_assertions));

    let mut response = views::render_gate(state, ctx, None, "code");
    let jar = jar.add(cookie);
    let headers = jar.into_response().headers().clone();
    for (name, value) in headers.iter() {
        response.headers_mut().append(name.clone(), value.clone());
    }
    response
}

async fn login_submit(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(query): Query<LangQuery>,
    axum::Form(form): axum::Form<LoginForm>,
) -> Response {
    let locale = resolve_locale(&jar, &headers, &query);

    // Who is knocking. Behind a reverse proxy the real address comes
    // in a header, otherwise all attempts would look like one machine.
    let ip = client_ip(&headers);

    // Locked: we go no further and do not even check the password: the check itself
    // takes time, and passwords could be guessed by that time.
    match state.store.login_locked(&ip, &form.login) {
        Ok(left) if left > 0 => {
            let ctx = page_context(locale, &jar);
            let message = ctx
                .dict
                .get("login_locked")
                .cloned()
                .unwrap_or_default()
                .replace("{n}", &((left / 60) + 1).to_string());
            return views::render_login(&state, &ctx, Some(&message));
        }
        Ok(_) => {}
        Err(e) => tracing::warn!("attempt counter not read: {e:#}"),
    }

    let user_agent = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();

    let mut verdict = state.store.authenticate(&form.login, &form.password);

    // Hosting mode: an address that is not a login of ours signs in with its mailbox,
    // the host's mail server checks the password (see src/hosting.rs).
    let mut server_down = false;
    if matches!(verdict, Ok(None)) && form.login.contains('@') && crate::hosting::setup(&state.store).ready() {
        match crate::hosting::sign_in(&state.store, &state.key, &form.login, &form.password, Some(&ip)).await {
            Ok(crate::hosting::SignIn::Admitted { user_id, account_id, renewed }) => {
                // The pool may hold a connection with the old password.
                if renewed {
                    state.imap.forget(account_id).await;
                }
                verdict = state.store.user_by_id(user_id);
            }
            Ok(crate::hosting::SignIn::Refused) => {}
            Ok(crate::hosting::SignIn::Unreachable) => server_down = true,
            Err(e) => verdict = Err(e),
        }
    }

    // A mail server that did not answer says nothing about the password: such an
    // attempt does not count towards the lock.
    if !server_down {
        state
            .store
            .note_attempt(&ip, &form.login, matches!(verdict, Ok(Some(_))))
            .ok();
    }

    match verdict {
        Ok(Some(user)) => {
            // With a second factor no session is issued: the password is only
            // half of the sign-in, and until the code there is access to nothing.
            match state.store.totp_enabled(user.id) {
                Ok(true) => {
                    let ctx = page_context(locale, &jar);
                    ask_code(&state, jar, &ctx, user.id, &user_agent)
                }
                Ok(false) => open_session(&state, jar, user.id, &user_agent, &ip, "login"),
                Err(e) => render_error(e),
            }
        }

        Ok(None) => {
            // The log gets the name that knocked: the password does not go there.
            crate::audit::note(&state.store, None, "login_failed", "", &form.login);
            let ctx = page_context(locale, &jar);
            let key = if server_down { "login_error_server" } else { "login_error_wrong" };
            let message = ctx.dict.get(key).cloned().unwrap_or_default();
            views::render_login(&state, &ctx, Some(&message))
        }

        Err(e) => render_error(e),
    }
}

/// The second sign-in step: a code from the app or a backup one.
///
/// The error here is always the same and does not say what exactly did not match:
/// a hint "the code is wrong but the password is right" is a hint to whoever
/// is guessing.
async fn login_code(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(query): Query<LangQuery>,
    axum::Form(form): axum::Form<CodeForm>,
) -> Response {
    let locale = resolve_locale(&jar, &headers, &query);
    let ctx = page_context(locale, &jar);

    let fail = |state: &AppState, ctx: &PageContext| {
        let message = ctx.dict.get("totp_error").cloned().unwrap_or_default();
        views::render_gate(state, ctx, Some(&message), "code")
    };

    let Some(token) = jar.get(PENDING_COOKIE).map(|c| c.value().to_string()) else {
        return Redirect::to("/login").into_response();
    };

    let Ok(Some((user_id, user_agent))) = state.store.pending_totp(&token) else {
        return Redirect::to("/login").into_response();
    };

    let secret = match state.store.totp_secret(&state.key, user_id) {
        Ok(Some(s)) => s,
        Ok(None) => return Redirect::to("/login").into_response(),
        Err(e) => return render_error(e),
    };

    let passes = crate::totp::verify(&secret, &form.code, crate::totp::seconds_now())
        || state.store.spend_recovery(user_id, &form.code).unwrap_or(false);

    if !passes {
        return fail(&state, &ctx);
    }

    state.store.finish_totp_login(&token).ok();
    open_session(&state, jar, user_id, &user_agent, &client_ip(&headers), "login")
}

async fn logout(State(state): State<AppState>, jar: CookieJar) -> Response {
    if let Some(user) = current_user(&state, &jar) {
        crate::audit::note(&state.store, Some(&user), "logout", "", "");
    }
    if let Some(cookie) = jar.get(SESSION_COOKIE) {
        state.store.destroy_session(cookie.value()).ok();
    }
    let jar = jar.remove(Cookie::from(SESSION_COOKIE));
    (jar, Redirect::to("/login")).into_response()
}

/// Styles are served from the binary: one file for the whole run, nothing has to
/// be laid out on disk at installation.
async fn stylesheet() -> Response {
    // In development, from disk and without cache: an edit shows on a page reload.
    if let Some(css) = crate::dev::read("static/app.css") {
        return (
            [
                (header::CONTENT_TYPE, "text/css; charset=utf-8"),
                (header::CACHE_CONTROL, "no-store"),
            ],
            css,
        )
            .into_response();
    }

    (
        [
            (header::CONTENT_TYPE, "text/css; charset=utf-8"),
            // A year of life is safe: the address changes together with the content.
            (header::CACHE_CONTROL, "public, max-age=31536000, immutable"),
        ],
        STYLESHEET,
    )
        .into_response()
}

/// The interface script. The same rules as for styles: from the binary, with
/// a fingerprint in the address, and in development from disk.
async fn script() -> Response {
    let kind = (header::CONTENT_TYPE, "application/javascript; charset=utf-8");

    if let Some(js) = crate::dev::read("static/app.js") {
        return ([kind, (header::CACHE_CONTROL, "no-store")], js).into_response();
    }

    (
        [kind, (header::CACHE_CONTROL, "public, max-age=31536000, immutable")],
        SCRIPT,
    )
        .into_response()
}

/// The showcase of the interface bricks: all components in all states on
/// one page. Layout is checked against it, and it also shows what to
/// build a new screen from before writing a new style.
async fn styleguide(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(query): Query<LangQuery>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    let locale = resolve_locale(&jar, &headers, &query);
    let ctx = page_context(locale, &jar);
    let shell = shell::build(&state, &user, &ctx, "styleguide");

    let template = match state.templates.get_template("styleguide.html") {
        Ok(t) => t,
        Err(e) => return render_error(e.into()),
    };

    match template.render(minijinja::context! {
        t => ctx.dict.clone(),
        locale => ctx.locale,
        locales => ctx.locales.clone(),
        asset_version => asset_version(),
        look => shell.look,
        shell => shell,
    }) {
        Ok(html) => Html(html).into_response(),
        Err(e) => render_error(e.into()),
    }
}

async fn service_worker() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "application/javascript; charset=utf-8"),
            // Not cached: the browser checks this file on every start, and
            // a stuck version is fixed only by reinstalling the app.
            (header::CACHE_CONTROL, "no-cache"),
        ],
        SERVICE_WORKER,
    )
}

async fn manifest() -> impl IntoResponse {
    // A host's brand: the installed app is called by the host's name and carries its logo.
    let body = match crate::hosting::brand() {
        Some(brand) => {
            let mut manifest: serde_json::Value = serde_json::from_str(MANIFEST).unwrap_or_default();
            if !brand.name.is_empty() {
                manifest["name"] = brand.name.clone().into();
                manifest["short_name"] = brand.name.clone().into();
            }
            if !brand.logo.is_empty() {
                manifest["icons"] = serde_json::json!([{ "src": crate::hosting::logo_url(&brand), "sizes": "any", "purpose": "any" }]);
            }
            manifest.to_string()
        }
        None => MANIFEST.to_string(),
    };
    (
        [
            (header::CONTENT_TYPE, "application/manifest+json; charset=utf-8"),
            (header::CACHE_CONTROL, "public, max-age=3600"),
        ],
        body,
    )
}

fn icon(bytes: &'static [u8]) -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "image/png"),
            (header::CACHE_CONTROL, "public, max-age=604800"),
        ],
        bytes,
    )
}

/// The logo of the sender's domain. Our server goes for it, the cache lies with us;
/// the details are in `logos`.
async fn logo(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::extract::Path(domain): axum::extract::Path<String>,
) -> Response {
    // Only for signed-in people: otherwise the address turns into an open proxy
    // that could be used to walk other sites in our server's name.
    if current_user(&state, &jar).is_none() {
        return StatusCode::NOT_FOUND.into_response();
    }
    if crate::logos::valid_domain(&domain).is_err() {
        return StatusCode::NOT_FOUND.into_response();
    }

    // Only what already lies on disk. The server goes for an icon itself when
    // an email arrives; at a browser's request, never: otherwise any
    // signed-in person could drive the server to arbitrary sites.
    match crate::logos::stored(&state.data_dir, &domain) {
        Some(bytes) => {
            let mime = crate::logos::content_type(&bytes);
            (
                [
                    (header::CONTENT_TYPE, mime),
                    (header::CACHE_CONTROL, "private, max-age=604800"),
                ],
                bytes,
            )
                .into_response()
        }
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn font_sans() -> impl IntoResponse {
    font(FONT_SANS)
}

async fn font_mono() -> impl IntoResponse {
    font(FONT_MONO)
}

fn font(bytes: &'static [u8]) -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "font/woff2"),
            (header::CACHE_CONTROL, "public, max-age=31536000, immutable"),
        ],
        bytes,
    )
}

/// A handler refusal. The reason goes to the log, the person gets the code: the page
/// around it is drawn by the request wrapper (see `around`), in their language.
pub fn render_error(err: anyhow::Error) -> Response {
    tracing::error!("request failed: {err:#}");
    StatusCode::INTERNAL_SERVER_ERROR.into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_text_is_compressed() {
        let with = |kind: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(header::CONTENT_TYPE, kind.parse().unwrap());
            compressible(StatusCode::OK, axum::http::Version::HTTP_11, &headers, &axum::http::Extensions::new())
        };
        for kind in ["text/html; charset=utf-8", "text/css", "application/javascript; charset=utf-8", "application/json", "image/svg+xml", "text/plain"] {
            assert!(with(kind), "{kind}");
        }
        for kind in ["text/event-stream", "image/png", "font/woff2", "application/gzip", "application/zip", "application/octet-stream", "message/rfc822"] {
            assert!(!with(kind), "{kind}");
        }
        assert!(!compressible(StatusCode::OK, axum::http::Version::HTTP_11, &HeaderMap::new(), &axum::http::Extensions::new()));
    }
}
