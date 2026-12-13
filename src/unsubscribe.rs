// SPDX-License-Identifier: AGPL-3.0-only
//! Unsubscribing from a newsletter.
//!
//! Senders put a `List-Unsubscribe` header in the email, and it comes in
//! three kinds: a mail address, a link to a page, or both. Plus
//! a separate `List-Unsubscribe-Post` header means unsubscribing
//! takes one request, without opening the website.
//!
//! The difference matters for privacy. An email to the unsubscribe address goes from
//! our server and reveals nothing extra. Opening the link in a browser
//! is a visit to someone else's site with all your data: address, time,
//! browser fingerprint. So the order is: first try one
//! request, then an email, and only if there is neither, offer the link,
//! honestly warning where it leads.

use anyhow::{Result, bail};

/// The ways to unsubscribe found in an email.
#[derive(Debug, Clone, Default)]
pub struct Options {
    /// The address to write to, and the email subject.
    pub mailto: Option<(String, String)>,
    /// The unsubscribe page.
    pub url: Option<String>,
    /// The sender promises to unsubscribe on one request (RFC 8058).
    pub one_click: bool,
}

impl Options {
    /// What happens on click: the person must be told in advance.
    pub fn kind(&self) -> &'static str {
        if self.one_click && self.url.is_some() {
            "one-click"
        } else if self.mailto.is_some() {
            "mail"
        } else {
            "link"
        }
    }
}

/// Parses `List-Unsubscribe`.
///
/// Values are listed with commas and wrapped in angle brackets:
/// `<mailto:off@example.com>, <https://example.com/off?id=1>`.
pub fn parse(header: &str, post_header: Option<&str>) -> Options {
    let mut out = Options {
        // Unsubscribe by one request only if the sender explicitly
        // allowed it: a POST to an arbitrary link from an email is a bad idea.
        one_click: post_header
            .map(|v| v.to_ascii_lowercase().contains("one-click"))
            .unwrap_or(false),
        ..Default::default()
    };

    for part in header.split(',') {
        let value = part.trim().trim_start_matches('<').trim_end_matches('>').trim();

        if let Some(rest) = value.strip_prefix("mailto:") {
            let (addr, query) = match rest.split_once('?') {
                Some((addr, query)) => (addr, query),
                None => (rest, ""),
            };

            // The subject is sometimes set in the link itself; if not,
            // the customary "unsubscribe".
            let subject = query
                .split('&')
                .find_map(|pair| pair.strip_prefix("subject="))
                .map(|s| s.replace('+', " "))
                .unwrap_or_else(|| "unsubscribe".into());

            if !addr.is_empty() {
                out.mailto = Some((addr.to_string(), subject));
            }
        } else if value.starts_with("https://") || value.starts_with("http://") {
            out.url = Some(value.to_string());
        }
    }

    out
}

/// One-request unsubscribe by the rules of RFC 8058.
///
/// The request body is fixed by the standard: the sender's server expects it.
pub async fn one_click(url: &str) -> Result<()> {
    if !url.starts_with("https://") {
        bail!("one-request unsubscribe is allowed only over a secure address");
    }
    // The address came from an email, from anyone at all. The request goes from our
    // server, so it must not reach inside our own network; the same is
    // checked on every redirect (see `outbound`).
    crate::outbound::check_url(url)?;

    let client = crate::outbound::client(std::time::Duration::from_secs(10), "mailrust/0.1")?;

    let response = client
        .post(url)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body("List-Unsubscribe=One-Click")
        .send()
        .await?;

    if !response.status().is_success() {
        bail!("the newsletter server answered {}", response.status());
    }

    Ok(())
}
