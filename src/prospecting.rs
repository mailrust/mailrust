// SPDX-License-Identifier: LicenseRef-mailrust-EE
//! Finding contacts and checking placed links.
//!
//! Both tasks are about other people's sites, and the server does both, not the browser: in
//! the browser a foreign domain gives us nothing, and walking a hundred sites
//! from the person's machine is pointless anyway.
//!
//! The limits are thought through: a short timeout, a page size limit, our own
//! header with an address by which we can be recognised and asked to stop.
//! A robot pretending to be a person is a different profession.

use std::time::Duration;

use anyhow::{Context, Result};

/// How long we wait for a foreign site. Holding longer makes no sense: in this time
/// all live ones answer, and dead ones will not answer in a minute either.
const TIMEOUT: Duration = Duration::from_secs(12);

/// How much we read from a page. Contacts and links live in the markup, not in
/// the megabytes of scripts under it.
const MAX_BYTES: usize = 512 * 1024;

/// How we introduce ourselves to other sites.
const AGENT: &str = "mailrust-outreach/1.0 (+https://mailrust.com/robot)";

/// The client for walking other sites. It does not go into our own network, even
/// if a name or a redirect leads there; see `outbound`.
fn client() -> Result<reqwest::Client> {
    crate::outbound::client(TIMEOUT, AGENT).context("cannot build the client for walking sites")
}

/// The page does not exist: the server answered "not found" or "gone".
///
/// It differs from other troubles (the server is down, refused, timed out) in
/// that it is not a failure but an answer. For a placed link it means "the link
/// is gone", and the person must learn about it at once, not after
/// the check "will try later" for the hundredth time.
#[derive(Debug)]
pub struct Gone(pub String);

impl std::fmt::Display for Gone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Gone {}

/// A site page on the stand is a file, not the network.
///
/// The stand does not go outside: its recipients are made up and have no real sites.
/// Yet the check needs the robot to find an address, a link or
/// text for the assistant on the "site". So on the stand sites lie in a folder
/// (`MAILRUST_STAND_SITES`): `<domain>/index.html`, `<domain>/contact.html`.
/// In production there is no variable, and nobody comes here.
fn stand_page(url: &str) -> Option<Result<String>> {
    let dir = std::env::var("MAILRUST_STAND_SITES").ok().filter(|dir| !dir.trim().is_empty())?;
    let rest = url.strip_prefix("https://")?;
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let path = path.split(['?', '#']).next().unwrap_or("").trim_matches('/');
    // The name comes from the recipient list: it does not lead outside the folder.
    if host.is_empty() || host.contains("..") || path.contains("..") {
        return Some(Err(Gone(format!("{url} answered 404")).into()));
    }
    let name = if path.is_empty() { "index".to_string() } else { path.replace('/', "_") };
    let file = std::path::Path::new(&dir).join(host).join(format!("{name}.html"));
    Some(std::fs::read_to_string(file).map_err(|_| Gone(format!("{url} answered 404")).into()))
}

/// Fetches a page and returns the markup cut down to a reasonable size.
async fn fetch(client: &reqwest::Client, url: &str) -> Result<String> {
    if let Some(page) = stand_page(url) {
        return page;
    }
    crate::outbound::check_url(url)?;
    let response = client.get(url).send().await?;
    if matches!(response.status().as_u16(), 404 | 410) {
        return Err(Gone(format!("{} answered {}", url, response.status().as_u16())).into());
    }
    if !response.status().is_success() {
        anyhow::bail!("{} answered {}", url, response.status());
    }

    let bytes = response.bytes().await?;
    let cut = bytes.len().min(MAX_BYTES);
    Ok(String::from_utf8_lossy(&bytes[..cut]).to_string())
}

/// A found contact.
#[derive(Debug, Clone)]
pub struct Contact {
    pub email: String,
    /// Where it was taken from: visible in the log so it can be checked by hand.
    pub source: String,
}

/// Looks for a contact address on a site.
///
/// The walking order goes from likely to general: contact pages, then
/// the home page. What is found is filtered: foreign domains, images with an extension
/// after `@`, service addresses like `noreply` are thrown away.
pub async fn find_contact(domain: &str) -> Result<Option<Contact>> {
    let client = client()?;
    let domain = domain.trim().to_lowercase();

    // The order matters: on a contact page the address is usually the right one, while
    // on the home page a generic `info@` turns up more often.
    let paths = [
        "/contact", "/contacts", "/contact-us", "/about", "/about-us",
        "/kontakty", "/kontakt", "/o-nas", "/write-for-us", "/",
    ];

    let mut fallback: Option<Contact> = None;

    for path in paths {
        let url = format!("https://{domain}{path}");
        let Ok(html) = fetch(&client, &url).await else {
            continue;
        };

        for email in emails_in(&html, &domain) {
            let contact = Contact {
                email: email.clone(),
                source: url.clone(),
            };

            // An editor's personal address is better than a shared mailbox: it gets
            // replies more often. The shared one is kept in reserve if there is nothing else.
            if is_role_address(&email) {
                fallback.get_or_insert(contact);
            } else {
                return Ok(Some(contact));
            }
        }
    }

    Ok(fallback)
}

/// Pulls addresses out of markup.
///
/// We take both plain text and `mailto:`. Foreign domains are thrown away: the address
/// of a third-party service in the footer is not the site's contact.
fn emails_in(html: &str, domain: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    let text = html.replace("&#64;", "@").replace("[at]", "@").replace(" (at) ", "@");

    for chunk in text.split(|c: char| {
        !(c.is_ascii_alphanumeric() || c == '@' || c == '.' || c == '-' || c == '_' || c == '+')
    }) {
        let candidate = chunk.trim_matches(['.', '-', '_']).to_lowercase();

        let Some((user, host)) = candidate.split_once('@') else {
            continue;
        };
        if user.is_empty() || !host.contains('.') {
            continue;
        }

        // An address of the same site or its subdomain is our case.
        let same = host == domain
            || host.ends_with(&format!(".{domain}"))
            || domain.ends_with(&format!(".{host}"));
        if !same {
            continue;
        }

        // Images and files that ended up in the text next to an at sign.
        if [".png", ".jpg", ".jpeg", ".gif", ".webp", ".svg", ".css", ".js"]
            .iter()
            .any(|ext| candidate.ends_with(ext))
        {
            continue;
        }

        // Mailboxes that say themselves that no reply is expected.
        if ["noreply", "no-reply", "donotreply", "postmaster", "abuse", "mailer-daemon"]
            .iter()
            .any(|bad| user.contains(bad))
        {
            continue;
        }

        if !found.contains(&candidate) {
            found.push(candidate);
        }
    }

    found
}

/// What is visible on a site's home page: notes for the assistant that
/// writes the email's first line: the title, the description, the first section
/// headings and the start of the text. Not the whole page: the essence of a site fits on
/// a screen, and paying for a summary of the menu and footer is pointless.
pub async fn site_notes(domain: &str) -> Result<String> {
    let client = client()?;
    let domain = domain.trim().to_lowercase();
    let html = fetch(&client, &format!("https://{domain}/")).await?;
    Ok(notes_of(&html))
}

/// A page digest: what a person uses to understand in ten seconds what kind of
/// site it is.
fn notes_of(html: &str) -> String {
    // We change the case of Latin letters without touching the string length: positions in `lower`
    // and in `html` must match.
    let lower = html.to_ascii_lowercase();

    let between = |open: &str, close: &str, from: usize| -> Option<(String, usize)> {
        let start = from + lower[from..].find(open)?;
        let inner = start + lower[start..].find('>')? + 1;
        let end = inner + lower[inner..].find(close)?;
        Some((clean(&html[inner..end]), end + close.len()))
    };

    let mut out = Vec::new();

    if let Some((title, _)) = between("<title", "</title>", 0) {
        if !title.is_empty() {
            out.push(format!("Title: {}", cut(&title, 200)));
        }
    }

    // The description is in `<meta name="description">` or in `og:description`.
    let mut at = 0;
    while let Some(pos) = lower[at..].find("<meta") {
        let start = at + pos;
        let Some(close) = lower[start..].find('>') else { break };
        let tag = &html[start..start + close];
        let tag_lower = &lower[start..start + close];
        at = start + close + 1;
        if tag_lower.contains("name=\"description\"")
            || tag_lower.contains("name='description'")
            || tag_lower.contains("property=\"og:description\"")
        {
            if let Some(text) = attribute(tag, tag_lower, "content").filter(|text| !text.is_empty()) {
                out.push(format!("Description: {}", cut(&text, 300)));
                break;
            }
        }
    }

    let mut headings: Vec<String> = Vec::new();
    for tag in ["h1", "h2", "h3"] {
        let mut from = 0;
        while headings.len() < 8 {
            let Some((text, next)) = between(&format!("<{tag}"), &format!("</{tag}>"), from) else { break };
            from = next;
            if !text.is_empty() && !headings.contains(&text) {
                headings.push(cut(&text, 120));
            }
        }
    }
    if !headings.is_empty() {
        out.push(format!("Headings: {}", headings.join(" | ")));
    }

    // The start of the text, without scripts and styles: there are no words in them.
    let mut body = String::with_capacity(html.len().min(64 * 1024));
    let mut from = lower.find("<body").unwrap_or(0);
    loop {
        let next = ["<script", "<style", "<noscript", "<svg"]
            .iter()
            .filter_map(|open| lower[from..].find(open).map(|pos| (from + pos, &open[1..])))
            .min_by_key(|(pos, _)| *pos);
        let Some((start, name)) = next else {
            body.push_str(&html[from..]);
            break;
        };
        body.push_str(&html[from..start]);
        // Further on, from the place after the whole closing tag.
        let Some(end) = lower[start..].find(&format!("</{name}")) else { break };
        let close = start + end;
        from = close + lower[close..].find('>').map(|pos| pos + 1).unwrap_or(lower.len() - close);
        if body.len() > 32 * 1024 {
            break;
        }
    }
    let text = clean(&body);
    if !text.is_empty() {
        out.push(format!("Text: {}", cut(&text, 900)));
    }

    out.join("\n")
}

/// The value of a tag attribute: `content="…"`.
fn attribute(tag: &str, tag_lower: &str, name: &str) -> Option<String> {
    let start = tag_lower.find(&format!("{name}="))? + name.len() + 1;
    let quote = tag[start..].chars().next()?;
    if quote != '"' && quote != '\'' {
        return None;
    }
    let rest = &tag[start + 1..];
    Some(clean(&rest[..rest.find(quote)?]))
}

/// Text from a piece of markup: without tags, with entities expanded.
fn clean(html: &str) -> String {
    strip_tags(html)
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&laquo;", "«")
        .replace("&raquo;", "»")
        .replace("&mdash;", "—")
        .replace("&ndash;", "–")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn cut(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

/// A shared department mailbox, not a person's.
fn is_role_address(email: &str) -> bool {
    let user = email.split('@').next().unwrap_or("");
    [
        "info", "office", "hello", "support", "sales", "admin", "contact",
        "team", "press", "mail", "help", "pr",
    ]
    .iter()
    .any(|role| user == *role || user.starts_with(&format!("{role}.")))
}

/// What was found on the placement page.
#[derive(Debug, Clone, Default)]
pub struct LinkCheck {
    pub found: bool,
    /// The `rel` value of the found link: `nofollow` here is half the trouble,
    /// but it must be known before you pay.
    pub rel: String,
    pub anchor: String,
    /// The page is gone: what the server answered. So the link is gone too.
    pub gone: Option<String>,
}

/// Checks whether the page has a link to our address.
///
/// This is what no outreach mail service does: they know that
/// the email left, but not how it all ended. For link building exactly this
/// is the result of the work.
pub async fn check_link(page_url: &str, target: &str) -> Result<LinkCheck> {
    let client = client()?;
    let html = match fetch(&client, page_url).await {
        Ok(html) => html,
        // The page was removed: that is the result of the check, not its failure.
        Err(e) => match e.downcast::<Gone>() {
            Ok(gone) => return Ok(LinkCheck { gone: Some(gone.0), ..LinkCheck::default() }),
            Err(e) => return Err(e),
        },
    };

    // We compare by the target's domain, not by the exact address: the link may have
    // been put on another page of the same site, and that is a result too.
    let target_domain = crate::store::outreach::clean_domain(target);
    if target_domain.is_empty() {
        anyhow::bail!("cannot tell what link to look for");
    }

    let lower = html.to_lowercase();
    let mut rest = lower.as_str();
    let mut offset = 0usize;

    while let Some(pos) = rest.find("<a ") {
        let start = offset + pos;
        let tail = &lower[start..];

        let Some(close) = tail.find('>') else { break };
        let tag = &tail[..close];

        if tag.contains(&target_domain) {
            // The link text, up to the closing tag. The anchor matters: a link with
            // the anchor "here" and a link with a keyword are worth different amounts.
            let after = &html[start + close + 1..];
            let anchor = after
                .find("</a>")
                .map(|end| strip_tags(&after[..end]))
                .unwrap_or_default();

            let rel = tag
                .split("rel=")
                .nth(1)
                .map(|v| {
                    v.trim_start_matches(['"', '\'', '='])
                        .split(['"', '\'', '>', ' '])
                        .next()
                        .unwrap_or("")
                        .to_string()
                })
                .unwrap_or_default();

            return Ok(LinkCheck {
                found: true,
                rel,
                anchor: anchor.trim().chars().take(120).collect(),
                gone: None,
            });
        }

        offset = start + close + 1;
        rest = &lower[offset..];
    }

    Ok(LinkCheck::default())
}

fn strip_tags(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut inside = false;
    for ch in html.chars() {
        match ch {
            '<' => inside = true,
            '>' => inside = false,
            c if !inside => out.push(c),
            _ => {}
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn takes_an_address_of_the_same_domain_and_drops_foreign_ones() {
        let html = r#"
            <a href="mailto:editor@example.com">Write to us</a>
            <span>partner@othersite.ru</span>
            <img src="logo@2x.png">
            <p>noreply@example.com</p>
        "#;
        let found = emails_in(html, "example.com");
        assert_eq!(found, vec!["editor@example.com"]);
    }

    #[test]
    fn site_notes_take_the_essence_not_the_scripts() {
        let html = r#"<!doctype html><html><head>
            <TITLE>Blog &amp; Co: notes on oils</TITLE>
            <meta charset="utf-8">
            <meta name="description" content="We write about motor oils and approvals">
            <style>body { color: red }</style>
            </head><body>
            <script>var secret = "not for the email";</script>
            <h1>How to read <em>approvals</em></h1>
            <h2>Fresh review: 5W-30 against 0W-20</h2>
            <p>We test oils in our own lab.</p>
            </body></html>"#;
        let notes = notes_of(html);
        assert!(notes.contains("Title: Blog & Co: notes on oils"), "{notes}");
        assert!(notes.contains("Description: We write about motor oils and approvals"), "{notes}");
        assert!(notes.contains("Headings: How to read approvals | Fresh review: 5W-30 against 0W-20"), "{notes}");
        assert!(notes.contains("test oils in our own lab"), "{notes}");
        // Scripts and styles do not get into the notes.
        assert!(!notes.contains("secret") && !notes.contains("color: red"), "{notes}");
        // An empty page gives empty notes, not a panic.
        assert_eq!(notes_of(""), "");
        assert_eq!(notes_of("<html><body><script>x"), "");
    }

    #[test]
    fn a_shared_mailbox_differs_from_a_personal_one() {
        assert!(is_role_address("info@site.com"));
        assert!(!is_role_address("a.petrov@site.com"));
    }

    #[test]
    fn the_domain_is_extracted_from_any_entry() {
        use crate::store::outreach::clean_domain;
        assert_eq!(clean_domain("https://www.Fornax.org/blog?x=1"), "fornax.org");
        assert_eq!(clean_domain("fornax.org"), "fornax.org");
    }
}
