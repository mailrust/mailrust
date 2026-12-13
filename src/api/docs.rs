// SPDX-License-Identifier: AGPL-3.0-only
//! Documentation: `/docs` in every installation, without sign-in.
//!
//! Pages are Markdown in `docs/en/` (baked into the binary), sections and order are in
//! `docs/en/nav.json`: the only place the structure is defined. A page's
//! title is its `# …`, the description its first paragraph. `##` and `###` headings
//! get anchors and go into "On this page"; search runs on
//! `/docs/search.json` right in the browser, without the server.
//!
//! ⚠️ A new file in `docs/` is baked in when this module is built: if the build did not
//! see it, touch this file. With `MAILRUST_DEV_DIR` the pages are
//! read from disk on every request.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use axum::extract::{Path, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum_extra::extract::cookie::CookieJar;
use pulldown_cmark::{CowStr, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use serde::Deserialize;
use serde_json::json;

use super::{AppState, render_error};

#[derive(rust_embed::RustEmbed)]
#[folder = "docs/"]
struct Files;

/// A section: its name and pages: the address (without `/docs/`) and the label in the tree.
#[derive(Debug, Clone, Default, Deserialize)]
struct Section {
    title: String,
    pages: Vec<(String, String)>,
}

#[derive(Debug, Clone)]
struct Page {
    slug: String,
    title: String,
    description: String,
    section: String,
    html: String,
    toc: Vec<(u8, String, String)>,
    text: String,
}

struct Docs {
    sections: Vec<Section>,
    pages: HashMap<String, Page>,
    order: Vec<String>,
}

fn read(path: &str) -> Option<String> {
    crate::dev::read(&format!("docs/{path}")).or_else(|| Files::get(path).map(|file| String::from_utf8_lossy(&file.data).into_owned()))
}

fn file_of(slug: &str) -> String {
    if slug.is_empty() { "en/index.md".to_string() } else { format!("en/{slug}.md") }
}

fn build() -> Docs {
    let sections: Vec<Section> = read("en/nav.json").and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default();
    let mut pages = HashMap::new();
    let mut order = Vec::new();
    for section in &sections {
        for (slug, _) in &section.pages {
            match read(&file_of(slug)) {
                Some(md) => {
                    pages.insert(slug.clone(), render(slug, &md, &section.title));
                    order.push(slug.clone());
                }
                None => tracing::warn!("docs: nav.json lists '{slug}', but file {} is missing", file_of(slug)),
            }
        }
    }
    Docs { sections, pages, order }
}

fn docs() -> Arc<Docs> {
    if crate::dev::dir().is_some() {
        return Arc::new(build());
    }
    static CELL: OnceLock<Arc<Docs>> = OnceLock::new();
    CELL.get_or_init(|| Arc::new(build())).clone()
}

/// A heading anchor: lowercase Latin letters, digits and hyphens.
fn anchor(text: &str) -> String {
    let mut out = String::new();
    for ch in text.trim().to_lowercase().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    out.trim_end_matches('-').to_string()
}

/// Markdown → page markup, table of contents, search text.
fn render(slug: &str, md: &str, section: &str) -> Page {
    let options = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let events: Vec<Event> = Parser::new_ext(md, options).collect();
    let (mut title, mut description, mut text) = (String::new(), String::new(), String::new());
    let mut toc = Vec::new();
    let mut taken: HashMap<String, usize> = HashMap::new();
    let mut out: Vec<Event> = Vec::with_capacity(events.len());
    let mut i = 0;
    while i < events.len() {
        match &events[i] {
            Event::Start(Tag::Heading { level, .. }) => {
                let level = *level;
                let mut end = i + 1;
                let mut plain = String::new();
                while end < events.len() && !matches!(events[end], Event::End(TagEnd::Heading(_))) {
                    if let Event::Text(part) | Event::Code(part) = &events[end] {
                        plain.push_str(part);
                    }
                    end += 1;
                }
                // The first `#` is the page title: it goes in the header, not in the text.
                if level == HeadingLevel::H1 && title.is_empty() {
                    title = plain;
                    i = end + 1;
                    continue;
                }
                let base = anchor(&plain);
                let n = taken.entry(base.clone()).or_insert(0);
                *n += 1;
                let id = if *n == 1 { base } else { format!("{base}-{n}") };
                if matches!(level, HeadingLevel::H2 | HeadingLevel::H3) {
                    toc.push((if level == HeadingLevel::H2 { 2 } else { 3 }, id.clone(), plain.clone()));
                }
                text.push_str(&plain);
                text.push(' ');
                out.push(Event::Start(Tag::Heading { level, id: Some(CowStr::from(id)), classes: Vec::new(), attrs: Vec::new() }));
                out.extend(events[i + 1..=end.min(events.len() - 1)].iter().cloned());
                i = end + 1;
                continue;
            }
            Event::Start(Tag::Paragraph) if description.is_empty() => {
                let mut end = i + 1;
                while end < events.len() && !matches!(events[end], Event::End(TagEnd::Paragraph)) {
                    if let Event::Text(part) | Event::Code(part) = &events[end] {
                        description.push_str(part);
                    }
                    end += 1;
                }
            }
            Event::Text(part) | Event::Code(part) => {
                text.push_str(part);
                text.push(' ');
            }
            _ => {}
        }
        out.push(events[i].clone());
        i += 1;
    }
    let mut html = String::new();
    pulldown_cmark::html::push_html(&mut html, out.into_iter());
    Page {
        slug: slug.to_string(),
        title,
        description: description.chars().take(200).collect(),
        section: section.to_string(),
        html,
        toc,
        text: text.split_whitespace().collect::<Vec<_>>().join(" "),
    }
}

/// Addresses of all documentation pages in tree order (for sitemap.xml).
pub(super) fn urls() -> Vec<String> {
    docs().order.iter().map(|slug| url(slug)).collect()
}

fn url(slug: &str) -> String {
    if slug.is_empty() { "/docs".to_string() } else { format!("/docs/{slug}") }
}

fn words() -> serde_json::Value {
    let text = crate::dev::read("locales/site/en.json").unwrap_or_else(|| include_str!("../../locales/site/en.json").to_string());
    serde_json::from_str(&text).unwrap_or(serde_json::Value::Null)
}

fn show(state: &AppState, jar: &CookieJar, slug: &str) -> Response {
    let docs = docs();
    let Some(page) = docs.pages.get(slug) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let at = docs.order.iter().position(|s| s == slug).unwrap_or(0);
    let link = |slug: &String| docs.pages.get(slug).map(|p| minijinja::context! { url => url(slug), title => p.title.clone() });
    let previous = at.checked_sub(1).and_then(|n| docs.order.get(n)).and_then(link);
    let next = docs.order.get(at + 1).and_then(link);
    let nav: Vec<minijinja::Value> = docs
        .sections
        .iter()
        .map(|section| {
            minijinja::context! {
                title => section.title.clone(),
                pages => section.pages.iter().filter(|(s, _)| docs.pages.contains_key(s)).map(|(s, label)| minijinja::context! {
                    url => url(s), title => label.clone(), on => s == slug,
                }).collect::<Vec<_>>(),
            }
        })
        .collect();
    let counters = super::www::counters();
    let rendered = state.templates.get_template("docs/page.html").and_then(|template| {
        template.render(minijinja::context! {
            w => minijinja::Value::from_serialize(words()),
            theme => super::www::theme(jar),
            ga => counters.ga.clone(),
            ym => counters.ym.clone(),
            site => super::www::on(),
            canonical => format!("{}{}", crate::site::base(), url(&page.slug)),
            og_image => format!("{}/assets/og.png", crate::site::base()),
            asset => super::www::version(),
            year => { use chrono::Datelike; chrono::Utc::now().year() },
            page => minijinja::context! {
                url => url(&page.slug), title => page.title.clone(), description => page.description.clone(),
                section => page.section.clone(), html => page.html.clone(),
                toc => page.toc.iter().map(|(level, id, text)| minijinja::context! { level => level, id => id, text => text }).collect::<Vec<_>>(),
            },
            nav => nav,
            previous => previous,
            next => next,
        })
    });
    match rendered {
        Ok(html) => super::www::respond(html, &counters),
        Err(e) => render_error(e.into()),
    }
}

pub async fn index(State(state): State<AppState>, jar: CookieJar) -> Response {
    show(&state, &jar, "")
}

pub async fn page(State(state): State<AppState>, jar: CookieJar, Path(path): Path<String>) -> Response {
    // The same page as source, for agents: Markdown is easier for them than markup.
    if let Some(slug) = path.strip_suffix(".md") {
        let slug = if slug == "index" { "" } else { slug };
        return match docs().pages.contains_key(slug).then(|| read(&file_of(slug))).flatten() {
            Some(md) => ([(header::CONTENT_TYPE, "text/markdown; charset=utf-8"), (header::CACHE_CONTROL, "public, max-age=300")], md).into_response(),
            None => StatusCode::NOT_FOUND.into_response(),
        };
    }
    show(&state, &jar, path.trim_end_matches('/'))
}

/// `llms.txt`: what mailrust is and where things are in the documentation, for AI agents
/// (llmstxt.org). Only on the product site: the addresses in it are mailrust.com.
pub async fn llms() -> Response {
    if !super::www::on() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let base = crate::site::base();
    let docs = docs();
    let mut out = format!(
        "# mailrust\n\n\
         > mailrust is a self-hosted email client for teams: a fast inbox for every mailbox you have, with newsletters, follow-up \
         sequences for your leads and customers and deliverability tools built in. One binary on your server. AI agents (Claude, ChatGPT, Cursor) \
         work in it over MCP, within the rights the person gives them.\n\n\
         Install on a Linux x86_64 server with systemd: `curl -fsSL {base}/install.sh | sh` (behind a web server, listens on 127.0.0.1:8420) \
         or `curl -fsSL {base}/install.sh | sh -s -- --domain mail.example.com --email you@example.com` (HTTPS by itself). \
         An agent installing it for a person should follow {base}/docs/getting-started/agent-install.md.\n\n\
         The mail client is free. Newsletters, follow-up sequences, deliverability, AI agents, single sign-on and the audit log are mailrust Business: \
         {base}/docs/admin/license.md. A live demo: https://demo.mailrust.com.\n"
    );
    for section in &docs.sections {
        out.push_str(&format!("\n## {}\n\n", section.title));
        for (slug, label) in &section.pages {
            if let Some(page) = docs.pages.get(slug) {
                let file = if slug.is_empty() { "index".to_string() } else { slug.clone() };
                out.push_str(&format!("- [{label}]({base}/docs/{file}.md): {}\n", page.description));
            }
        }
    }
    out.push_str(&format!("\n## Optional\n\n- [All documentation in one file]({base}/llms-full.txt)\n"));
    ([(header::CONTENT_TYPE, "text/plain; charset=utf-8"), (header::CACHE_CONTROL, "public, max-age=300")], out).into_response()
}

/// `llms-full.txt`: all documentation in one file, in tree order.
pub async fn llms_full() -> Response {
    if !super::www::on() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let base = crate::site::base();
    let docs = docs();
    let mut out = String::new();
    for slug in &docs.order {
        if let Some(md) = read(&file_of(slug)) {
            out.push_str(&format!("<!-- {base}{} -->\n\n{}\n\n---\n\n", url(slug), md.trim()));
        }
    }
    ([(header::CONTENT_TYPE, "text/plain; charset=utf-8"), (header::CACHE_CONTROL, "public, max-age=300")], out).into_response()
}

/// Everything the documentation search looks through, in one file.
pub async fn search() -> Response {
    let docs = docs();
    let items: Vec<serde_json::Value> = docs
        .order
        .iter()
        .filter_map(|slug| docs.pages.get(slug))
        .map(|page| {
            json!({
                "url": url(&page.slug),
                "title": page.title,
                "section": page.section,
                "headings": page.toc.iter().map(|(_, id, text)| json!([id, text])).collect::<Vec<_>>(),
                "text": page.text,
            })
        })
        .collect();
    ([(header::CACHE_CONTROL, "public, max-age=300")], axum::Json(items)).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_tree_page_exists_and_every_file_is_in_the_tree() {
        let docs = build();
        let listed: Vec<String> = docs.sections.iter().flat_map(|s| s.pages.iter().map(|(slug, _)| file_of(slug))).collect();
        for slug in docs.sections.iter().flat_map(|s| s.pages.iter().map(|(slug, _)| slug)) {
            let page = docs.pages.get(slug).unwrap_or_else(|| panic!("nav.json lists '{slug}', but there is no file"));
            assert!(!page.title.is_empty(), "'{slug}' has no `#` title");
            assert!(!page.description.is_empty(), "'{slug}' has no first paragraph");
        }
        for file in Files::iter() {
            if file.ends_with(".md") {
                assert!(listed.iter().any(|l| *l == file), "{file} is not in nav.json");
            }
        }
    }

    #[test]
    fn documentation_links_lead_to_its_pages() {
        let docs = build();
        for page in docs.pages.values() {
            for (at, _) in page.html.match_indices("href=\"/docs") {
                let rest = &page.html[at + 6..];
                let target = &rest[..rest.find('"').unwrap()];
                let slug = target.trim_start_matches("/docs").trim_start_matches('/');
                let slug = slug.split('#').next().unwrap_or_default();
                assert!(docs.pages.contains_key(slug), "'{}' links to a missing {target}", page.slug);
            }
        }
    }

    #[test]
    fn anchors_and_table_of_contents() {
        let page = render("x", "# Title\n\nFirst para.\n\n## Install it\n\ntext\n\n### `--domain` flag\n\n## Install it\n", "S");
        assert_eq!(page.title, "Title");
        assert_eq!(page.description, "First para.");
        let ids: Vec<&str> = page.toc.iter().map(|(_, id, _)| id.as_str()).collect();
        assert_eq!(ids, vec!["install-it", "domain-flag", "install-it-2"]);
        assert!(page.html.contains("<h2 id=\"install-it\">") && !page.html.contains("<h1"));
    }
}
