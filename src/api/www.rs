// SPDX-License-Identifier: AGPL-3.0-only
//! The product site, mailrust.com: home, AI agents, Install, Security,
//! Hosting, Changelog.
//!
//! Only on the vendor's installation (`MAILRUST_WWW=1`): a customer's
//! installation has none of these pages (404), and `/` shows the sign-in sign.
//! Templates are `templates/site/*`, words `locales/site/en.json` (the site is
//! English only for now; a language is added with one more dictionary), styles are the
//! product token block from `app.css` with `static/site.css` on top: colour,
//! font and spacing are the same for the site and the product.

use std::sync::OnceLock;

use axum::extract::{OriginalUri, Path, State};
use axum::http::{StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum_extra::extract::cookie::CookieJar;
use chrono::Datelike;
use serde_json::Value;

use super::{AppState, render_error};

const WORDS: &str = include_str!("../../locales/site/en.json");
const SITE_CSS: &str = include_str!("../../static/site.css");
const SITE_JS: &str = include_str!("../../static/site.js");
const DOCKERFILE: &str = include_str!("../../docker/Dockerfile");
const COMPOSE: &str = include_str!("../../docker/compose.yaml");

/// Product screens for the site (`static/shots`, 1600×1000 WebP in both themes): the
/// product as it is, taken from the public demo, so no one's real mail is in them.
const SHOTS: [(&str, &[u8]); 112] = [
    ("mail-light", include_bytes!("../../static/shots/mail-light.webp")),
    ("mail-dark", include_bytes!("../../static/shots/mail-dark.webp")),
    ("today-light", include_bytes!("../../static/shots/today-light.webp")),
    ("today-dark", include_bytes!("../../static/shots/today-dark.webp")),
    ("seq-light", include_bytes!("../../static/shots/seq-light.webp")),
    ("seq-dark", include_bytes!("../../static/shots/seq-dark.webp")),
    ("news-light", include_bytes!("../../static/shots/news-light.webp")),
    ("news-dark", include_bytes!("../../static/shots/news-dark.webp")),
    ("issue-light", include_bytes!("../../static/shots/issue-light.webp")),
    ("issue-dark", include_bytes!("../../static/shots/issue-dark.webp")),
    ("agents-light", include_bytes!("../../static/shots/agents-light.webp")),
    ("agents-dark", include_bytes!("../../static/shots/agents-dark.webp")),
    ("delivery-light", include_bytes!("../../static/shots/delivery-light.webp")),
    ("delivery-dark", include_bytes!("../../static/shots/delivery-dark.webp")),
    ("stats-light", include_bytes!("../../static/shots/stats-light.webp")),
    ("stats-dark", include_bytes!("../../static/shots/stats-dark.webp")),
    ("agent-connect-dark", include_bytes!("../../static/shots/agent-connect-dark.webp")),
    ("agent-connect-light", include_bytes!("../../static/shots/agent-connect-light.webp")),
    ("agent-list-dark", include_bytes!("../../static/shots/agent-list-dark.webp")),
    ("agent-list-light", include_bytes!("../../static/shots/agent-list-light.webp")),
    ("agent-new-dark", include_bytes!("../../static/shots/agent-new-dark.webp")),
    ("agent-new-light", include_bytes!("../../static/shots/agent-new-light.webp")),
    ("agent-policy-dark", include_bytes!("../../static/shots/agent-policy-dark.webp")),
    ("agent-policy-light", include_bytes!("../../static/shots/agent-policy-light.webp")),
    ("audit-dark", include_bytes!("../../static/shots/audit-dark.webp")),
    ("audit-light", include_bytes!("../../static/shots/audit-light.webp")),
    ("booking-dark", include_bytes!("../../static/shots/booking-dark.webp")),
    ("booking-light", include_bytes!("../../static/shots/booking-light.webp")),
    ("boxes-dark", include_bytes!("../../static/shots/boxes-dark.webp")),
    ("boxes-light", include_bytes!("../../static/shots/boxes-light.webp")),
    ("brand-dark", include_bytes!("../../static/shots/brand-dark.webp")),
    ("brand-light", include_bytes!("../../static/shots/brand-light.webp")),
    ("calendar-dark", include_bytes!("../../static/shots/calendar-dark.webp")),
    ("calendar-light", include_bytes!("../../static/shots/calendar-light.webp")),
    ("compose-dark", include_bytes!("../../static/shots/compose-dark.webp")),
    ("compose-light", include_bytes!("../../static/shots/compose-light.webp")),
    ("contacts-dark", include_bytes!("../../static/shots/contacts-dark.webp")),
    ("contacts-light", include_bytes!("../../static/shots/contacts-light.webp")),
    ("issue-result-dark", include_bytes!("../../static/shots/issue-result-dark.webp")),
    ("issue-result-light", include_bytes!("../../static/shots/issue-result-light.webp")),
    ("news-stats-dark", include_bytes!("../../static/shots/news-stats-dark.webp")),
    ("news-stats-light", include_bytes!("../../static/shots/news-stats-light.webp")),
    ("prospects-dark", include_bytes!("../../static/shots/prospects-dark.webp")),
    ("prospects-light", include_bytes!("../../static/shots/prospects-light.webp")),
    ("seq-stats-dark", include_bytes!("../../static/shots/seq-stats-dark.webp")),
    ("seq-stats-light", include_bytes!("../../static/shots/seq-stats-light.webp")),
    ("shared-dark", include_bytes!("../../static/shots/shared-dark.webp")),
    ("shared-light", include_bytes!("../../static/shots/shared-light.webp")),
    ("signup-dark", include_bytes!("../../static/shots/signup-dark.webp")),
    ("signup-light", include_bytes!("../../static/shots/signup-light.webp")),
    ("subscribers-dark", include_bytes!("../../static/shots/subscribers-dark.webp")),
    ("subscribers-light", include_bytes!("../../static/shots/subscribers-light.webp")),
    ("team-dark", include_bytes!("../../static/shots/team-dark.webp")),
    ("team-light", include_bytes!("../../static/shots/team-light.webp")),
    ("thread-dark", include_bytes!("../../static/shots/thread-dark.webp")),
    ("thread-light", include_bytes!("../../static/shots/thread-light.webp")),
    ("tool-all-dark", include_bytes!("../../static/shots/tool-all-dark.webp")),
    ("tool-all-light", include_bytes!("../../static/shots/tool-all-light.webp")),
    ("tool-bimi-dark", include_bytes!("../../static/shots/tool-bimi-dark.webp")),
    ("tool-bimi-light", include_bytes!("../../static/shots/tool-bimi-light.webp")),
    ("tool-blacklist-dark", include_bytes!("../../static/shots/tool-blacklist-dark.webp")),
    ("tool-blacklist-light", include_bytes!("../../static/shots/tool-blacklist-light.webp")),
    ("tool-dkim-dark", include_bytes!("../../static/shots/tool-dkim-dark.webp")),
    ("tool-dkim-light", include_bytes!("../../static/shots/tool-dkim-light.webp")),
    ("tool-dmarc-dark", include_bytes!("../../static/shots/tool-dmarc-dark.webp")),
    ("tool-dmarc-light", include_bytes!("../../static/shots/tool-dmarc-light.webp")),
    ("tool-headers-dark", include_bytes!("../../static/shots/tool-headers-dark.webp")),
    ("tool-headers-light", include_bytes!("../../static/shots/tool-headers-light.webp")),
    ("tool-mx-dark", include_bytes!("../../static/shots/tool-mx-dark.webp")),
    ("tool-mx-light", include_bytes!("../../static/shots/tool-mx-light.webp")),
    ("tool-ptr-dark", include_bytes!("../../static/shots/tool-ptr-dark.webp")),
    ("tool-ptr-light", include_bytes!("../../static/shots/tool-ptr-light.webp")),
    ("tool-spf-dark", include_bytes!("../../static/shots/tool-spf-dark.webp")),
    ("tool-spf-light", include_bytes!("../../static/shots/tool-spf-light.webp")),
    ("access-dark", include_bytes!("../../static/shots/access-dark.webp")),
    ("access-light", include_bytes!("../../static/shots/access-light.webp")),
    ("assist-brief-dark", include_bytes!("../../static/shots/assist-brief-dark.webp")),
    ("assist-brief-light", include_bytes!("../../static/shots/assist-brief-light.webp")),
    ("assist-replies-dark", include_bytes!("../../static/shots/assist-replies-dark.webp")),
    ("assist-replies-light", include_bytes!("../../static/shots/assist-replies-light.webp")),
    ("blocklists-dark", include_bytes!("../../static/shots/blocklists-dark.webp")),
    ("blocklists-light", include_bytes!("../../static/shots/blocklists-light.webp")),
    ("box-dark", include_bytes!("../../static/shots/box-dark.webp")),
    ("box-light", include_bytes!("../../static/shots/box-light.webp")),
    ("campaign-dark", include_bytes!("../../static/shots/campaign-dark.webp")),
    ("campaign-light", include_bytes!("../../static/shots/campaign-light.webp")),
    ("categories-dark", include_bytes!("../../static/shots/categories-dark.webp")),
    ("categories-light", include_bytes!("../../static/shots/categories-light.webp")),
    ("invite-dark", include_bytes!("../../static/shots/invite-dark.webp")),
    ("invite-light", include_bytes!("../../static/shots/invite-light.webp")),
    ("issue-phone-dark", include_bytes!("../../static/shots/issue-phone-dark.webp")),
    ("issue-phone-light", include_bytes!("../../static/shots/issue-phone-light.webp")),
    ("issues-dark", include_bytes!("../../static/shots/issues-dark.webp")),
    ("issues-light", include_bytes!("../../static/shots/issues-light.webp")),
    ("rules-dark", include_bytes!("../../static/shots/rules-dark.webp")),
    ("rules-light", include_bytes!("../../static/shots/rules-light.webp")),
    ("search-dark", include_bytes!("../../static/shots/search-dark.webp")),
    ("search-light", include_bytes!("../../static/shots/search-light.webp")),
    ("settings-dark", include_bytes!("../../static/shots/settings-dark.webp")),
    ("settings-light", include_bytes!("../../static/shots/settings-light.webp")),
    ("shortcuts-dark", include_bytes!("../../static/shots/shortcuts-dark.webp")),
    ("shortcuts-light", include_bytes!("../../static/shots/shortcuts-light.webp")),
    ("steps-dark", include_bytes!("../../static/shots/steps-dark.webp")),
    ("steps-light", include_bytes!("../../static/shots/steps-light.webp")),
    ("tagged-dark", include_bytes!("../../static/shots/tagged-dark.webp")),
    ("tagged-light", include_bytes!("../../static/shots/tagged-light.webp")),
    ("tasks-dark", include_bytes!("../../static/shots/tasks-dark.webp")),
    ("tasks-light", include_bytes!("../../static/shots/tasks-light.webp")),
    ("thread-note-dark", include_bytes!("../../static/shots/thread-note-dark.webp")),
    ("thread-note-light", include_bytes!("../../static/shots/thread-note-light.webp")),
    ("unified-dark", include_bytes!("../../static/shots/unified-dark.webp")),
    ("unified-light", include_bytes!("../../static/shots/unified-light.webp")),
];

/// Pages: address, template and the prefix of the title and description keys
/// (`ag` → `ag_meta_title`, `ag_meta_description`); the home page uses the shared ones.
const PAGES: [(&str, &str, &str); 8] = [
    ("/", "site/home.html", ""),
    ("/ai-agents", "site/ai-agents.html", "ag"),
    ("/self-hosted-email-marketing", "site/email-marketing.html", "em"),
    ("/hosting", "site/hosting.html", "ho"),
    ("/install", "site/install.html", "in"),
    ("/security", "site/security.html", "se"),
    ("/email-management-software", "site/email-management.html", "mg"),
    ("/pricing", "site/pricing.html", "pr"),
];

/// Whether the site is on for this installation.
pub fn on() -> bool {
    std::env::var("MAILRUST_WWW").is_ok_and(|value| matches!(value.trim(), "1" | "true" | "yes"))
}

fn words() -> Value {
    if let Some(text) = crate::dev::read("locales/site/en.json") {
        return serde_json::from_str(&text).unwrap_or(Value::Null);
    }
    static CELL: OnceLock<Value> = OnceLock::new();
    CELL.get_or_init(|| serde_json::from_str(WORDS).expect("locales/site/en.json is not JSON")).clone()
}

/// The product token block (`:root` and the theme choice): the start of the site styles.
fn tokens(app_css: &str) -> &str {
    const END: &str = ":root[data-theme=\"light\"] { color-scheme: light; }";
    let start = app_css.find("\n:root {").map_or(0, |at| at + 1);
    let end = app_css.find(END).map_or(start, |at| at + END.len());
    &app_css[start..end]
}

/// The product scrollbar: the site and the documentation scroll the same way
/// as the mail, and the rule lives in one place, `app.css`.
fn scrollbar(app_css: &str) -> &str {
    let Some(start) = app_css.find("/* Scrollbar.") else { return "" };
    let rest = &app_css[start..];
    let end = rest.find("::-webkit-scrollbar-corner").and_then(|at| rest[at..].find('}').map(|close| at + close + 1));
    &rest[..end.unwrap_or(0)]
}

fn stylesheet_text() -> String {
    if let (Some(app), Some(site)) = (crate::dev::read("static/app.css"), crate::dev::read("static/site.css")) {
        return format!("{}\n\n{}\n\n{site}", tokens(&app), scrollbar(&app));
    }
    static CELL: OnceLock<String> = OnceLock::new();
    CELL.get_or_init(|| format!("{}\n\n{}\n\n{SITE_CSS}", tokens(super::STYLESHEET), scrollbar(super::STYLESHEET))).clone()
}

fn script_text() -> String {
    crate::dev::read("static/site.js").unwrap_or_else(|| SITE_JS.to_string())
}

/// A fingerprint of the site styles and script in the URL, so the browser takes the new ones.
pub(crate) fn version() -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(stylesheet_text().as_bytes());
    hasher.update(script_text().as_bytes());
    hex::encode(&hasher.finalize()[..6])
}

fn asset(body: String, kind: &'static str) -> Response {
    let cache = if crate::dev::dir().is_some() { "no-store" } else { "public, max-age=31536000, immutable" };
    ([(header::CONTENT_TYPE, kind), (header::CACHE_CONTROL, cache)], body).into_response()
}

// The site styles and script are needed by the documentation too: it exists in every
// installation, so they are always served, not only on mailrust.com.
pub async fn stylesheet() -> Response {
    asset(stylesheet_text(), "text/css; charset=utf-8")
}

pub async fn script() -> Response {
    asset(script_text(), "application/javascript; charset=utf-8")
}

/// Site counters: Google Analytics and Yandex Metrica. The ids come from the
/// mailrust.com service settings (`MAILRUST_WWW_GA`, `MAILRUST_WWW_METRIKA`) and only
/// with the site: the mail, customers' installations and their documentation have no counters.
#[derive(Default)]
pub(crate) struct Counters {
    pub ga: String,
    pub ym: String,
}

pub(crate) fn counters() -> Counters {
    if !on() {
        return Counters::default();
    }
    let var = |name: &str| std::env::var(name).unwrap_or_default().trim().to_string();
    let ga = var("MAILRUST_WWW_GA");
    let ym = var("MAILRUST_WWW_METRIKA");
    Counters {
        // The id goes into markup and into the script URL: only in its own shape.
        ga: if ga.starts_with("G-") && ga.len() <= 24 && ga[2..].chars().all(|c| c.is_ascii_alphanumeric()) { ga } else { String::new() },
        ym: if (5..=12).contains(&ym.len()) && ym.chars().all(|c| c.is_ascii_digit()) { ym } else { String::new() },
    }
}

/// A site page's policy: the shared one, plus the counters' addresses when they are on. Only
/// those: the rest of the world is as closed to site pages as to the mail.
pub(crate) fn policy(counters: &Counters) -> Option<String> {
    if counters.ga.is_empty() && counters.ym.is_empty() {
        return None;
    }
    let (mut scripts, mut connects, mut frames) = (String::new(), String::new(), String::new());
    if !counters.ga.is_empty() {
        scripts.push_str(" https://www.googletagmanager.com");
        connects.push_str(" https://*.google-analytics.com https://*.analytics.google.com https://www.googletagmanager.com https://stats.g.doubleclick.net");
    }
    if !counters.ym.is_empty() {
        scripts.push_str(" https://mc.yandex.ru https://mc.yandex.com https://yastatic.net");
        connects.push_str(" https://mc.yandex.ru https://mc.yandex.com wss://mc.yandex.ru wss://mc.yandex.com");
        frames.push_str(" https://mc.yandex.ru https://mc.yandex.com");
    }
    Some(
        super::PAGE_POLICY
            .replacen("script-src 'self';", &format!("script-src 'self'{scripts};"), 1)
            .replacen("connect-src 'self';", &format!("connect-src 'self'{connects};"), 1)
            .replacen("frame-src 'self' blob:;", &format!("frame-src 'self' blob:{frames};"), 1),
    )
}

/// A site or documentation page response: markup and its policy.
pub(crate) fn respond(html: String, counters: &Counters) -> Response {
    let mut response = Html(html).into_response();
    if let Some(policy) = policy(counters)
        && let Ok(value) = header::HeaderValue::from_str(&policy)
    {
        response.headers_mut().insert(header::CONTENT_SECURITY_POLICY, value);
    }
    response
}

/// The page theme: the person's choice (the product cookie), or empty, as in the system.
pub(crate) fn theme(jar: &CookieJar) -> &'static str {
    match jar.get("mailrust_theme").map(|cookie| cookie.value()) {
        Some("light") => "light",
        Some("dark") => "dark",
        _ => "",
    }
}

/// A site page by address. The theme is the person's choice (the product cookie); no
/// choice means as in the system (no attribute, the styles decide).
pub fn page(state: &AppState, jar: &CookieJar, path: &str) -> Response {
    page_with(state, jar, path, minijinja::Value::UNDEFINED)
}

/// A site page with the answer of a free check (`check`, the tools' pages).
fn page_with(state: &AppState, jar: &CookieJar, path: &str, check: minijinja::Value) -> Response {
    let w = words();
    // A page of its own template, or a search landing page made of words alone
    // (`landings` in the words, by address; `templates/site/landing.html`).
    let landing = w["landings"].get(path).cloned().unwrap_or(Value::Null);
    let (template, key) = match PAGES.iter().find(|(at, _, _)| *at == path) {
        Some((_, template, key)) => (*template, *key),
        None if landing.is_object() => ("site/landing.html", ""),
        None => return StatusCode::NOT_FOUND.into_response(),
    };
    let theme = theme(jar);
    let counters = counters();
    let text = |suffix: &str| {
        if landing.is_object() {
            return landing[suffix].as_str().unwrap_or_default().to_string();
        }
        if key.is_empty() { String::new() } else { w[format!("{key}_{suffix}")].as_str().unwrap_or_default().to_string() }
    };
    let base = crate::site::base();
    let rendered = state.templates.get_template(template).and_then(|page| {
        page.render(minijinja::context! {
            w => minijinja::Value::from_serialize(&w),
            canonical => format!("{base}{path}"),
            og_image => format!("{base}/assets/og.png"),
            theme => theme,
            ga => counters.ga.clone(),
            ym => counters.ym.clone(),
            asset => version(),
            year => chrono::Utc::now().year(),
            page_title => text("meta_title"),
            page_description => text("meta_description"),
            price => minijinja::Value::from_serialize(crate::polar::price_steps()),
            price_json => crate::polar::price_steps().to_string(),
            landing => minijinja::Value::from_serialize(&landing),
            check => check,
            // Hosting partners sign up and pay online once their product is on sale in Polar.
            partner => path == "/hosting" && crate::polar::on_sale(crate::polar::HOSTING),
        })
    });
    match rendered {
        Ok(html) => respond(html, &counters),
        Err(e) => render_error(e.into()),
    }
}

/// The addresses of the landing pages, in the order of the words.
fn landing_paths() -> Vec<String> {
    words()["landings"].as_object().map(|pages| pages.keys().cloned().collect()).unwrap_or_default()
}

/// A site page that is not in `PAGES` (the customer account): the same frame, its own
/// data (`extra`), the title from the words `<template name>_meta_*`.
pub(crate) fn show(state: &AppState, jar: &CookieJar, template: &str, extra: minijinja::Value) -> Response {
    let w = words();
    let counters = counters();
    let key = template.trim_start_matches("site/").trim_end_matches(".html");
    let text = |suffix: &str| w[format!("{key}_meta_{suffix}")].as_str().unwrap_or_default().to_string();
    let base = crate::site::base();
    let rendered = state.templates.get_template(template).and_then(|page| {
        page.render(minijinja::context! {
            w => minijinja::Value::from_serialize(&w),
            canonical => format!("{base}/{key}"),
            og_image => format!("{base}/assets/og.png"),
            theme => theme(jar),
            ga => counters.ga.clone(),
            ym => counters.ym.clone(),
            asset => version(),
            year => chrono::Utc::now().year(),
            page_title => text("title"),
            page_description => text("description"),
            ..extra
        })
    });
    match rendered {
        Ok(html) => respond(html, &counters),
        Err(e) => render_error(e.into()),
    }
}

/// The Docker image: Dockerfile and compose.yaml are downloaded by a command from
/// the documentation, and a Docker build takes the Dockerfile right from the URL.
pub async fn docker_file(Path(name): Path<String>) -> Response {
    if !on() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let (path, baked) = match name.as_str() {
        "Dockerfile" => ("docker/Dockerfile", DOCKERFILE),
        "compose.yaml" => ("docker/compose.yaml", COMPOSE),
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    let body = crate::dev::read(path).unwrap_or_else(|| baked.to_string());
    ([(header::CONTENT_TYPE, "text/plain; charset=utf-8"), (header::CACHE_CONTROL, "public, max-age=300")], body).into_response()
}

/// A product screen of the site (`/assets/shots/mail-dark.webp`). Only with the site on:
/// a customer's installation has no site, so nothing to show them.
pub async fn shot(Path(name): Path<String>) -> Response {
    if !on() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let found = name.strip_suffix(".webp").and_then(|stem| SHOTS.iter().find(|(at, _)| *at == stem));
    match found {
        Some((_, bytes)) => ([(header::CONTENT_TYPE, "image/webp"), (header::CACHE_CONTROL, "public, max-age=604800")], *bytes).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// Inner site pages (`/ai-agents`, `/install`…).
/// `robots.txt`. The product site is open to search engines, except the mail sign-in and
/// the account page; any other installation is someone's mail: closed entirely.
pub async fn robots() -> Response {
    let text = robots_text(on(), &crate::site::base());
    ([(header::CONTENT_TYPE, "text/plain; charset=utf-8"), (header::CACHE_CONTROL, "public, max-age=3600")], text).into_response()
}

/// The Search Console ownership file for mailrust.com; elsewhere "no such page".
pub async fn google_verify() -> Response {
    if !on() {
        return StatusCode::NOT_FOUND.into_response();
    }
    ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], "google-site-verification: googlec50a301b14401a3f.html").into_response()
}

fn robots_text(site: bool, base: &str) -> String {
    if site {
        format!("User-agent: *\nDisallow: /login\nDisallow: /mail\nDisallow: /account\nDisallow: /api/\nDisallow: /mcp\n\nSitemap: {base}/sitemap.xml\n")
    } else {
        "User-agent: *\nDisallow: /\n".to_string()
    }
}

/// `sitemap.xml`: the site pages and all the documentation. Only on the product site.
pub async fn sitemap() -> Response {
    if !on() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let base = crate::site::base();
    let mut out = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">\n");
    for path in PAGES.iter().map(|(at, _, _)| at.to_string()).chain(landing_paths()).chain(super::docs::urls()) {
        out.push_str(&format!("  <url><loc>{base}{path}</loc></url>\n"));
    }
    out.push_str("</urlset>\n");
    ([(header::CONTENT_TYPE, "application/xml; charset=utf-8"), (header::CACHE_CONTROL, "public, max-age=3600")], out).into_response()
}

/// What a visitor asked a free check about (`/tools/spf-checker?domain=…`).
#[derive(serde::Deserialize, Default)]
pub struct Ask {
    #[serde(default)]
    domain: String,
    #[serde(default)]
    selector: String,
}

/// Checks running at once: each is a few dozen `dig` calls, and the site has other work.
static CHECKS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(3);

/// A free check's page (`/tools/<name>`): the page from the words, and when a domain was
/// asked about, the answer. The landing's `tool` says what the check is about: spf, dkim,
/// dmarc, bimi, mx, ptr, blacklist or all; the blacklists are asked only on the last two.
/// The header analyzer (`headers`) takes pasted text by POST instead: `headers_tool`.
pub async fn tool(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: axum::http::HeaderMap,
    OriginalUri(uri): OriginalUri,
    axum::extract::Query(ask): axum::extract::Query<Ask>,
) -> Response {
    if !on() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let path = uri.path().to_string();
    let Some(focus) = words()["landings"][&path]["tool"].as_str().map(str::to_string) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let typed = ask.domain.trim().chars().take(300).collect::<String>();
    let selector_typed = ask.selector.trim().chars().take(80).collect::<String>();
    let answer = if typed.is_empty() || focus == "headers" { CheckAnswer::default() } else { run_check(&typed, &selector_typed, &focus, &super::client_ip(&headers)).await };
    let check = minijinja::context! {
        domain => typed,
        selector => selector_typed,
        error => answer.error,
        report => answer.report.map(|report| minijinja::Value::from_serialize(&report)),
    };
    page_with(&state, &jar, &path, check)
}

/// What a visitor pasted into the email header analyzer.
#[derive(serde::Deserialize, Default)]
pub struct Pasted {
    #[serde(default)]
    headers: String,
}

/// The email header analyzer's answer: the pasted headers read on the spot. Nothing is
/// looked up, so there is no limit to count; nothing is kept or logged.
pub async fn headers_tool(
    State(state): State<AppState>,
    jar: CookieJar,
    OriginalUri(uri): OriginalUri,
    axum::extract::Form(pasted): axum::extract::Form<Pasted>,
) -> Response {
    if !on() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let path = uri.path().to_string();
    if words()["landings"][&path]["tool"].as_str() != Some("headers") {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    let text: String = pasted.headers.chars().take(crate::headers::MAX_LEN).collect();
    let analysis = (!text.trim().is_empty()).then(|| crate::headers::analyze(&text));
    let check = minijinja::context! {
        pasted => text,
        error => if analysis.is_none() { "headers" } else { "" },
        analysis => analysis.map(|a| minijinja::Value::from_serialize(&a)),
    };
    page_with(&state, &jar, &path, check)
}

#[derive(Default)]
struct CheckAnswer {
    /// The words key of why there is no report (`checkup_err_<error>`).
    error: &'static str,
    report: Option<crate::checkup::Report>,
}

async fn run_check(typed: &str, selector: &str, focus: &str, visitor: &str) -> CheckAnswer {
    use crate::checkup;
    let fail = |error| CheckAnswer { error, report: None };
    if focus == "ptr" {
        let target = match checkup::ptr_target(typed) {
            Ok(target) => target,
            Err(why) => return fail(if why == "private" { "private" } else { "target" }),
        };
        let key = match &target {
            checkup::PtrTarget::Ip(ip) => ip.clone(),
            checkup::PtrTarget::Domain(domain) => domain.clone(),
        };
        if let Some(report) = checkup::kept(&key, checkup::PTR, false) {
            return CheckAnswer { error: "", report: Some(report) };
        }
        match checkup::allow(visitor) {
            Ok(()) => {}
            Err(checkup::Refusal::Visitor) => return fail("visitor"),
            Err(checkup::Refusal::Site) => return fail("site"),
        }
        let Ok(_turn) = CHECKS.acquire().await else { return fail("site") };
        return match tokio::task::spawn_blocking(move || checkup::check_ptr(&target)).await {
            Ok(report) => {
                checkup::keep(&report);
                CheckAnswer { error: "", report: Some(report) }
            }
            Err(_) => fail("site"),
        };
    }
    let Some(domain) = checkup::clean(typed) else { return fail("domain") };
    let selector = match (focus, selector.is_empty()) {
        ("dkim", false) => match checkup::clean_selector(selector) {
            Some(selector) => selector,
            None => return fail("selector"),
        },
        _ => String::new(),
    };
    let deep = matches!(focus, "blacklist" | "all");
    let mut report = match checkup::kept(&domain, &selector, deep) {
        Some(report) => report,
        None => {
            match checkup::allow(visitor) {
                Ok(()) => {}
                Err(checkup::Refusal::Visitor) => return fail("visitor"),
                Err(checkup::Refusal::Site) => return fail("site"),
            }
            let Ok(_turn) = CHECKS.acquire().await else { return fail("site") };
            let (d, s) = (domain.clone(), selector.clone());
            match tokio::task::spawn_blocking(move || checkup::check(&d, &s, deep)).await {
                Ok(report) => {
                    checkup::keep(&report);
                    report
                }
                Err(_) => return fail("site"),
            }
        }
    };
    // The page's own subject first; the order by severity stays inside each part.
    let prefix = match focus {
        "blacklist" => "lists",
        "all" => "",
        other => other,
    };
    report.findings.sort_by_key(|finding| !finding.code.starts_with(prefix));
    // BIMI is optional: only its own page and the full check speak of it.
    if !matches!(focus, "bimi" | "all") {
        report.findings.retain(|finding| !finding.code.starts_with("bimi_"));
        let count = |level: &str| report.findings.iter().filter(|f| f.level == level).count();
        report.counts = (count("ok"), count("warn"), count("bad"));
    }
    CheckAnswer { error: "", report: Some(report) }
}

pub async fn inner(State(state): State<AppState>, jar: CookieJar, OriginalUri(uri): OriginalUri) -> Response {
    if !on() {
        return StatusCode::NOT_FOUND.into_response();
    }
    page(&state, &jar, uri.path())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counters_open_only_their_own_addresses() {
        assert_eq!(policy(&Counters::default()), None);
        let both = policy(&Counters { ga: "G-ABC123".into(), ym: "12345678".into() }).unwrap();
        assert!(both.contains("script-src 'self' https://www.googletagmanager.com https://mc.yandex.ru"), "{both}");
        assert!(both.contains("connect-src 'self' https://*.google-analytics.com") && both.contains("frame-src 'self' blob: https://mc.yandex.ru"), "{both}");
        assert!(both.contains("object-src 'none'") && both.contains("default-src 'self'"), "{both}");
        let only_ym = policy(&Counters { ga: String::new(), ym: "12345678".into() }).unwrap();
        assert!(!only_ym.contains("google") && only_ym.contains("mc.yandex.com"), "{only_ym}");
    }

    #[test]
    fn site_tokens_come_from_the_product_styles() {
        let block = tokens(super::super::STYLESHEET);
        assert!(block.starts_with(":root {") && block.contains("--ink:") && block.ends_with("color-scheme: light; }"), "{}", &block[..40.min(block.len())]);
        assert!(block.len() < 8000, "something extra got into the tokens: {} bytes", block.len());
    }

    #[test]
    fn site_scrollbar_comes_from_the_product_styles() {
        let block = scrollbar(super::super::STYLESHEET);
        assert!(block.starts_with("/* Scrollbar.") && block.contains("::-webkit-scrollbar-thumb {") && block.ends_with('}'), "{block}");
        assert!(block.len() < 1200, "something extra got into the scrollbar: {} bytes", block.len());
        assert!(stylesheet_text().contains("::-webkit-scrollbar-corner"));
    }

    #[test]
    fn another_installation_is_closed_to_search_engines() {
        assert_eq!(robots_text(false, "https://mail.example.com"), "User-agent: *\nDisallow: /\n");
        let site = robots_text(true, "https://mailrust.com");
        assert!(site.contains("Disallow: /mail\n") && site.ends_with("Sitemap: https://mailrust.com/sitemap.xml\n"), "{site}");
        assert!(!site.contains("Disallow: /\n"), "{site}");
    }

    #[test]
    fn every_screen_the_site_shows_is_in_the_binary() {
        let w: Value = serde_json::from_str(WORDS).unwrap();
        let mut names = vec!["mail".to_string()];
        names.extend(w["inst_tools"].as_array().unwrap().iter().map(|tool| tool["shot"].as_str().unwrap().to_string()));
        for page in w["landings"].as_object().unwrap().values() {
            for section in page["sections"].as_array().unwrap().iter().filter(|section| section["type"] == "shot") {
                names.push(section["shot"].as_str().unwrap().to_string());
            }
        }
        for name in names {
            for theme in ["light", "dark"] {
                let stem = format!("{name}-{theme}");
                let bytes = SHOTS.iter().find(|(at, _)| *at == stem).map(|(_, bytes)| *bytes).unwrap_or_else(|| panic!("no screen {stem}"));
                assert!(bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP", "{stem} is not WebP");
            }
        }
    }

    #[test]
    fn site_words_exist_for_every_page() {
        let w: Value = serde_json::from_str(WORDS).unwrap();
        for (_, _, key) in PAGES {
            if !key.is_empty() {
                assert!(w[format!("{key}_meta_title")].is_string() && w[format!("{key}_meta_description")].is_string(), "{key}");
            }
        }
        assert!(!WORDS.contains('—'), "an em dash in the site texts");
        for code in crate::checkup::CODES {
            assert!(w["checkup"][code].as_array().is_some_and(|t| t.len() == 2), "checkup words: {code}");
        }
        for code in crate::headers::CODES {
            assert!(w["headers"][code].as_array().is_some_and(|t| t.len() == 2), "header analyzer words: {code}");
        }
        for error in ["domain", "selector", "visitor", "site", "private", "target", "headers"] {
            assert!(w["checkup_err"][error].is_string(), "checkup error words: {error}");
        }
        // Every landing page has its title, description, heading and sections, and an
        // address the router reaches (one step, or under /alternatives or /uses).
        for (path, page) in w["landings"].as_object().unwrap() {
            for field in ["meta_title", "meta_description", "n", "label", "kicker", "lead"] {
                assert!(page[field].is_string(), "{path}: {field}");
            }
            assert!(page["title"].is_array() && page["sections"].is_array() && page["cta"].as_array().is_some_and(|c| c.len() == 3 || c.len() == 5), "{path}");
            // A cta of five also leads somewhere of the site's own: an address and its words.
            if let Some(go) = page["cta"].get(3) {
                assert!(go.as_str().is_some_and(|a| a.starts_with('/')) && page["cta"][4].is_string(), "{path}: cta");
            }
            let rest = path.strip_prefix('/').unwrap();
            let reached = !rest.contains('/') || ["alternatives/", "uses/", "tools/"].iter().any(|at| rest.strip_prefix(at).is_some_and(|tail| !tail.is_empty() && !tail.contains('/')));
            assert!(reached, "{path}: no route");
            // A page under /tools is a check: it says which one, and the words for every
            // verdict the check can give exist.
            if rest.starts_with("tools/") {
                assert!(["spf", "dkim", "dmarc", "bimi", "mx", "ptr", "headers", "blacklist", "all"].contains(&page["tool"].as_str().unwrap_or_default()), "{path}: tool");
            }
            assert!(!PAGES.iter().any(|(at, _, _)| at == path), "{path} is also a page of its own");
        }
    }
}
