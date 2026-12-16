// SPDX-License-Identifier: LicenseRef-mailrust-EE
//! Newsletters: how an email is put together.
//!
//! A newsletter issue is assembled from blocks (heading, text, image,
//! button), and the client lays out the markup from them. The reason is
//! not laziness: email markup is a craft of its own. Mail programs do not
//! understand half of what a browser does; an email has to read well in a
//! twenty-year-old Outlook, on a phone and in dark mode. So there is one
//! layout here, tables and inline styles, tested, and the person
//! picks the words.
//!
//! Also here: everything done to an email before it goes to each person:
//! the subscriber's name in place of `{{name}}`, click counting, the unsubscribe line.
//!
//! And the sending itself: who is due the issue, at what speed,
//! what to do when a server refuses, and when to stop on our own.

use std::collections::HashMap;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::bounce::{self, Fate};
use crate::crypto::MasterKey;
use crate::smtp::{Handed, Prepared};
use crate::store::Store;
use crate::store::mailing::{Delivery, Issue, List, Subscriber};
use crate::store::users::Account;

/// A block of an email.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Block {
    Heading {
        text: String,
    },
    /// Text with simple markup: paragraphs split by a blank line, `**bold**`,
    /// `*italic*`, `[words](https://address)`, lines starting with "- " as a list.
    Text {
        text: String,
    },
    Image {
        url: String,
        #[serde(default)]
        alt: String,
        /// Where a click on the image leads; empty means nowhere.
        #[serde(default)]
        link: String,
    },
    Button {
        text: String,
        url: String,
    },
    Divider,
    /// Someone's words set apart: a line from a customer, a reader, a founder.
    Quote {
        text: String,
        /// Whose words; empty means nobody is named.
        #[serde(default)]
        by: String,
    },
    /// Two texts side by side; on a phone the right one goes under the left.
    Columns {
        #[serde(default)]
        left: String,
        #[serde(default)]
        right: String,
    },
    /// An article or a product: a picture, a title, a few words, where it leads.
    Card {
        #[serde(default)]
        url: String,
        #[serde(default)]
        title: String,
        #[serde(default)]
        text: String,
        #[serde(default)]
        link: String,
    },
    /// Where else to find the sender: a line per place, "Name https://address"
    /// or just the address.
    Social {
        text: String,
    },
}

/// The ready layouts an issue can start from, by name.
#[cfg(test)]
pub const STARTERS: [&str; 5] = ["news", "digest", "launch", "welcome", "offer"];

/// A ready layout: blocks with words that say what to write where, in the
/// person's language. Links are left empty: a made-up address would go out
/// if nobody noticed it, an empty one keeps the block out of the email.
pub fn starter(name: &str) -> Option<Vec<Block>> {
    let w = |key: &str| crate::i18n::word(&format!("tpl_{name}_{key}"));
    let heading = |key: &str| Block::Heading { text: w(key) };
    let text = |key: &str| Block::Text { text: w(key) };
    let button = || Block::Button { text: w("button"), url: String::new() };
    let card = |n: u8| Block::Card { url: String::new(), title: w(&format!("card{n}")), text: w(&format!("card{n}_text")), link: String::new() };
    let social = || Block::Social { text: crate::i18n::word("tpl_social") };
    Some(match name {
        "news" => vec![heading("heading"), text("text"), Block::Image { url: String::new(), alt: String::new(), link: String::new() }, text("more"), button(), Block::Divider, social()],
        "digest" => vec![heading("heading"), text("text"), card(1), card(2), card(3), Block::Divider, social()],
        "launch" => vec![heading("heading"), text("text"), Block::Columns { left: w("left"), right: w("right") }, button(), Block::Divider, text("more")],
        "welcome" => vec![heading("heading"), text("text"), Block::Quote { text: w("quote"), by: w("by") }, button(), social()],
        "offer" => vec![heading("heading"), text("text"), button(), Block::Divider, text("more")],
        _ => return None,
    })
}

/// The places of a `Social` block: a name and an address for each line that has
/// an address an email may lead to. Without a name the site's host stands for it.
pub fn social_links(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            let (name, url) = match line.rsplit_once(char::is_whitespace) {
                Some((name, url)) => (name.trim(), url.trim()),
                None => ("", line),
            };
            if !link_ok(url) || url.starts_with("{{") {
                return None;
            }
            let name = if name.is_empty() {
                url.split("://").nth(1).unwrap_or(url).trim_start_matches("www.").split('/').next().unwrap_or(url)
            } else {
                name
            };
            Some((name.to_string(), url.to_string()))
        })
        .collect()
}

/// Two parts side by side that stack on a narrow screen: inline blocks inside
/// a cell with no font size. No media queries: Gmail drops them in many places,
/// and blocks of a fixed maximum width wrap by themselves.
fn side_by_side(left: &str, left_width: u32, right: &str, right_width: u32) -> String {
    format!(
        "<table role=\"presentation\" width=\"100%\" cellpadding=\"0\" cellspacing=\"0\" border=\"0\" style=\"margin:0 0 8px 0;\"><tr>\
         <td style=\"font-size:0;line-height:0;\">\
         <div style=\"display:inline-block;width:100%;max-width:{left_width}px;vertical-align:top;\"><div style=\"padding:0 16px 8px 0;\">{left}</div></div>\
         <div style=\"display:inline-block;width:100%;max-width:{right_width}px;vertical-align:top;\"><div style=\"padding:0 0 8px 0;\">{right}</div></div>\
         </td></tr></table>"
    )
}

/// How many blocks an email can have. A longer email is read as a site, not
/// as an email, and Gmail clips it ("view entire message") after 102 KB.
pub const MAX_BLOCKS: usize = 60;

/// Blocks from the database record. A broken record gives an empty email,
/// not a failure; one bad block does not drag the rest down with it.
pub fn blocks_of(stored: &str) -> Vec<Block> {
    serde_json::from_str::<Vec<serde_json::Value>>(stored)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|block| serde_json::from_value(block).ok())
        .collect()
}

/// The look of a list's emails.
#[derive(Debug, Clone, Default)]
pub struct Look {
    /// Color of buttons and links, `#rrggbb`. Empty or not a color means dark.
    pub accent: String,
    /// Header image; empty means no header.
    pub logo_url: String,
    /// List name: the caption under the header and the image's alt text.
    pub name: String,
    /// Footer: who is writing and why the person gets this.
    pub footer: String,
    /// The unsubscribe line's words in the list's language.
    pub unsubscribe_word: String,
    /// A service email (subscription confirmation): it has no unsubscribe
    /// line, there is nothing to unsubscribe from yet.
    pub service: bool,
}

/// A color from the settings, only if it really is a color: the value goes
/// into the email markup.
fn accent_of(raw: &str) -> &str {
    let raw = raw.trim();
    let hex = raw.strip_prefix('#').unwrap_or("");
    if (hex.len() == 6 || hex.len() == 3) && hex.chars().all(|c| c.is_ascii_hexdigit()) { raw } else { "#111111" }
}

pub fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Whether an address fits a link in an email: only what opens a page
/// or mail. `javascript:` from an email runs nowhere, but it has no
/// business being there either.
pub fn link_ok(url: &str) -> bool {
    let url = url.trim().to_lowercase();
    url.starts_with("https://") || url.starts_with("http://") || url.starts_with("mailto:") || url.starts_with("{{")
}

/// Inline text markup: bold, italic, link. The text is already
/// escaped (`escape`); markup is added on top.
fn inline(text: &str, accent: &str) -> String {
    let mut out = String::with_capacity(text.len() + 32);
    let mut rest = text;

    loop {
        // The nearest of the three markers.
        let link = rest.find('[');
        let bold = rest.find("**");
        let italic = rest.find('*');
        let next = [link, bold, italic].into_iter().flatten().min();
        let Some(at) = next else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..at]);
        let tail = &rest[at..];

        if tail.starts_with('[') {
            // [words](address)
            let parsed = tail.find("](").and_then(|mid| {
                let end = tail[mid + 2..].find(')')?;
                Some((&tail[1..mid], &tail[mid + 2..mid + 2 + end], mid + 2 + end + 1))
            });
            match parsed {
                Some((words, url, used)) if !words.contains('\n') && link_ok(&unescape(url)) => {
                    out.push_str(&format!(
                        "<a href=\"{url}\" style=\"color:{accent};text-decoration:underline;\">{}</a>",
                        inline(words, accent)
                    ));
                    rest = &tail[used..];
                }
                _ => {
                    out.push('[');
                    rest = &tail[1..];
                }
            }
        } else if tail.starts_with("**") {
            match tail[2..].find("**") {
                Some(end) if end > 0 => {
                    out.push_str(&format!("<strong>{}</strong>", inline(&tail[2..2 + end], accent)));
                    rest = &tail[2 + end + 2..];
                }
                _ => {
                    out.push_str("**");
                    rest = &tail[2..];
                }
            }
        } else {
            match tail[1..].find('*') {
                Some(end) if end > 0 && !tail[1..1 + end].contains('\n') => {
                    out.push_str(&format!("<em>{}</em>", inline(&tail[1..1 + end], accent)));
                    rest = &tail[1 + end + 1..];
                }
                _ => {
                    out.push('*');
                    rest = &tail[1..];
                }
            }
        }
    }
    out
}

fn unescape(text: &str) -> String {
    text.replace("&amp;", "&").replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"")
}

const FONT: &str = "-apple-system,BlinkMacSystemFont,'Segoe UI',Roboto,Helvetica,Arial,sans-serif";

/// Paragraphs and lists of a text block, as email markup.
fn paragraphs(text: &str, accent: &str) -> String {
    let mut out = String::new();
    for chunk in text.replace("\r\n", "\n").split("\n\n") {
        let lines: Vec<&str> = chunk.lines().map(str::trim_end).filter(|line| !line.trim().is_empty()).collect();
        if lines.is_empty() {
            continue;
        }
        if lines.iter().all(|line| line.trim_start().starts_with("- ")) {
            out.push_str(&format!("<ul style=\"margin:0 0 16px 0;padding:0 0 0 20px;font-family:{FONT};font-size:16px;line-height:24px;color:#222222;\">"));
            for line in lines {
                out.push_str(&format!("<li style=\"margin:0 0 4px 0;\">{}</li>", inline(&escape(line.trim_start()[2..].trim()), accent)));
            }
            out.push_str("</ul>");
        } else {
            let body = lines.iter().map(|line| inline(&escape(line), accent)).collect::<Vec<_>>().join("<br>");
            out.push_str(&format!(
                "<p style=\"margin:0 0 16px 0;font-family:{FONT};font-size:16px;line-height:24px;color:#222222;\">{body}</p>"
            ));
        }
    }
    out
}

/// Lays out an email from blocks.
///
/// Layout uses tables and inline styles: that way an email looks the
/// same in Gmail, Outlook and on a phone. `{{unsubscribe}}` in the footer
/// marks the unsubscribe link; it is filled in for each subscriber separately.
pub fn render_html(subject: &str, preheader: &str, blocks: &[Block], look: &Look) -> String {
    let accent = accent_of(&look.accent);
    let mut body = String::new();

    for block in blocks.iter().take(MAX_BLOCKS) {
        match block {
            Block::Heading { text } if !text.trim().is_empty() => body.push_str(&format!(
                "<h2 style=\"margin:8px 0 16px 0;font-family:{FONT};font-size:24px;line-height:30px;font-weight:700;color:#111111;\">{}</h2>",
                inline(&escape(text.trim()), accent)
            )),
            Block::Text { text } => body.push_str(&paragraphs(text, accent)),
            Block::Image { url, alt, link } if link_ok(url) => {
                let image = format!(
                    "<img src=\"{}\" alt=\"{}\" width=\"552\" style=\"display:block;width:100%;max-width:552px;height:auto;border:0;\">",
                    escape(url.trim()),
                    escape(alt.trim())
                );
                let inner = if link_ok(link) { format!("<a href=\"{}\">{image}</a>", escape(link.trim())) } else { image };
                body.push_str(&format!("<div style=\"margin:0 0 16px 0;\">{inner}</div>"));
            }
            Block::Button { text, url } if link_ok(url) && !text.trim().is_empty() => body.push_str(&format!(
                "<table role=\"presentation\" cellpadding=\"0\" cellspacing=\"0\" border=\"0\" style=\"margin:8px 0 24px 0;\"><tr>\
                 <td bgcolor=\"{accent}\" style=\"background:{accent};\">\
                 <a href=\"{}\" style=\"display:inline-block;padding:12px 24px;font-family:{FONT};font-size:16px;line-height:20px;font-weight:600;color:#ffffff;text-decoration:none;\">{}</a>\
                 </td></tr></table>",
                escape(url.trim()),
                escape(text.trim())
            )),
            Block::Divider => body.push_str(
                "<table role=\"presentation\" width=\"100%\" cellpadding=\"0\" cellspacing=\"0\" border=\"0\" style=\"margin:8px 0 24px 0;\"><tr>\
                 <td style=\"border-top:1px solid #dddddd;font-size:0;line-height:0;\">&nbsp;</td></tr></table>",
            ),
            Block::Quote { text, by } if !text.trim().is_empty() => {
                let by = if by.trim().is_empty() {
                    String::new()
                } else {
                    format!(
                        "<p style=\"margin:8px 0 0 0;font-family:{FONT};font-size:14px;line-height:20px;color:#777777;\">{}</p>",
                        inline(&escape(by.trim()), accent)
                    )
                };
                let words = text.trim().lines().map(|line| inline(&escape(line), accent)).collect::<Vec<_>>().join("<br>");
                body.push_str(&format!(
                    "<table role=\"presentation\" width=\"100%\" cellpadding=\"0\" cellspacing=\"0\" border=\"0\" style=\"margin:8px 0 24px 0;\"><tr>\
                     <td style=\"border-left:3px solid {accent};padding:4px 0 4px 20px;\">\
                     <p style=\"margin:0;font-family:{FONT};font-size:19px;line-height:28px;color:#111111;\">{words}</p>{by}</td></tr></table>"
                ));
            }
            Block::Columns { left, right } if !(left.trim().is_empty() && right.trim().is_empty()) => {
                body.push_str(&side_by_side(&paragraphs(left, accent), 268, &paragraphs(right, accent), 268));
            }
            Block::Card { url, title, text, link } if !(title.trim().is_empty() && text.trim().is_empty()) => {
                let lead = link_ok(link).then(|| escape(link.trim()));
                let title = if title.trim().is_empty() {
                    String::new()
                } else {
                    let words = escape(title.trim());
                    let words = match &lead {
                        Some(href) => format!("<a href=\"{href}\" style=\"color:{accent};text-decoration:underline;\">{words}</a>"),
                        None => words,
                    };
                    format!("<h3 style=\"margin:0 0 8px 0;font-family:{FONT};font-size:18px;line-height:24px;font-weight:700;color:#111111;\">{words}</h3>")
                };
                // The title and the picture lead where the card leads: a separate
                // "read more" would need words in the list's language.
                let words = format!("{title}{}", paragraphs(text, accent));
                if link_ok(url) {
                    let image = format!(
                        "<img src=\"{}\" alt=\"\" width=\"200\" style=\"display:block;width:100%;max-width:200px;height:auto;border:0;\">",
                        escape(url.trim())
                    );
                    let image = match &lead {
                        Some(href) => format!("<a href=\"{href}\">{image}</a>"),
                        None => image,
                    };
                    body.push_str(&side_by_side(&image, 208, &words, 328));
                } else {
                    body.push_str(&words);
                }
            }
            Block::Social { text } => {
                let links = social_links(text);
                if !links.is_empty() {
                    let row = links
                        .iter()
                        .map(|(name, url)| {
                            format!("<a href=\"{}\" style=\"color:{accent};text-decoration:none;font-weight:600;\">{}</a>", escape(url), escape(name))
                        })
                        .collect::<Vec<_>>()
                        .join("&nbsp;&nbsp;&middot;&nbsp;&nbsp;");
                    body.push_str(&format!(
                        "<p style=\"margin:8px 0 24px 0;font-family:{FONT};font-size:14px;line-height:22px;color:#777777;text-align:center;\">{row}</p>"
                    ));
                }
            }
            _ => {}
        }
    }

    let header = if link_ok(&look.logo_url) {
        format!(
            "<tr><td style=\"padding:24px 24px 0 24px;\"><img src=\"{}\" alt=\"{}\" height=\"40\" style=\"display:block;height:40px;width:auto;border:0;\"></td></tr>",
            escape(look.logo_url.trim()),
            escape(look.name.trim())
        )
    } else {
        String::new()
    };

    let mut footer = String::new();
    for line in look.footer.lines().map(str::trim).filter(|line| !line.is_empty()) {
        footer.push_str(&format!("{}<br>", inline(&escape(line), "#777777")));
    }
    // The unsubscribe line is always in an issue: it cannot be removed from
    // the footer, just as a newsletter cannot be sent without it.
    if !look.service {
        footer.push_str(&format!(
            "<a href=\"{{{{unsubscribe}}}}\" style=\"color:#777777;text-decoration:underline;\">{}</a>",
            escape(if look.unsubscribe_word.trim().is_empty() { "Unsubscribe" } else { look.unsubscribe_word.trim() })
        ));
    }

    format!(
        "<!DOCTYPE html>\n<html lang=\"und\">\n<head>\n<meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
         <meta name=\"color-scheme\" content=\"light\">\n<title>{title}</title>\n</head>\n\
         <body style=\"margin:0;padding:0;background:#f2f2f2;\">\n\
         <div style=\"display:none;max-height:0;overflow:hidden;opacity:0;color:transparent;\">{preheader}</div>\n\
         <table role=\"presentation\" width=\"100%\" cellpadding=\"0\" cellspacing=\"0\" border=\"0\" bgcolor=\"#f2f2f2\" style=\"background:#f2f2f2;\"><tr>\
         <td align=\"center\" style=\"padding:24px 12px;\">\n\
         <table role=\"presentation\" width=\"600\" cellpadding=\"0\" cellspacing=\"0\" border=\"0\" bgcolor=\"#ffffff\" style=\"width:100%;max-width:600px;background:#ffffff;\">\n\
         {header}<tr><td style=\"padding:24px 24px 8px 24px;\">\n{body}\n</td></tr>\n\
         <tr><td style=\"padding:16px 24px 24px 24px;border-top:1px solid #eeeeee;font-family:{FONT};font-size:12px;line-height:18px;color:#777777;\">{footer}</td></tr>\n\
         </table>\n</td></tr></table>\n</body>\n</html>\n",
        title = escape(subject.trim()),
        preheader = escape(preheader.trim()),
    )
}

/// The same email as text: for programs without markup and for spam filters,
/// which do not trust an email without a text part.
pub fn render_text(blocks: &[Block], look: &Look) -> String {
    let mut out: Vec<String> = Vec::new();
    for block in blocks.iter().take(MAX_BLOCKS) {
        match block {
            Block::Heading { text } if !text.trim().is_empty() => {
                let text = plain_inline(text.trim());
                out.push(format!("{}\n{}", text, "=".repeat(text.chars().count().min(60))));
            }
            Block::Text { text } => {
                let text = plain_inline(text.trim());
                if !text.is_empty() {
                    out.push(text);
                }
            }
            Block::Image { alt, link, .. } => {
                let alt = alt.trim();
                match (alt.is_empty(), link_ok(link)) {
                    (false, true) => out.push(format!("[{alt}] {}", link.trim())),
                    (false, false) => out.push(format!("[{alt}]")),
                    (true, true) => out.push(link.trim().to_string()),
                    (true, false) => {}
                }
            }
            Block::Button { text, url } if link_ok(url) && !text.trim().is_empty() => {
                out.push(format!("{}: {}", text.trim(), url.trim()));
            }
            Block::Divider => out.push("----------".to_string()),
            Block::Quote { text, by } if !text.trim().is_empty() => {
                let mut quote = plain_inline(text.trim()).lines().map(|line| format!("> {line}")).collect::<Vec<_>>().join("\n");
                if !by.trim().is_empty() {
                    quote.push_str(&format!("\n  {}", plain_inline(by.trim())));
                }
                out.push(quote);
            }
            Block::Columns { left, right } => {
                for part in [left, right] {
                    let part = plain_inline(part.trim());
                    if !part.is_empty() {
                        out.push(part);
                    }
                }
            }
            Block::Card { title, text, link, .. } => {
                let card: Vec<String> = [plain_inline(title.trim()), plain_inline(text.trim()), if link_ok(link) { link.trim().to_string() } else { String::new() }]
                    .into_iter()
                    .filter(|part| !part.is_empty())
                    .collect();
                if !card.is_empty() {
                    out.push(card.join("\n"));
                }
            }
            Block::Social { text } => {
                let links = social_links(text);
                if !links.is_empty() {
                    out.push(links.iter().map(|(name, url)| format!("{name}: {url}")).collect::<Vec<_>>().join("\n"));
                }
            }
            _ => {}
        }
    }

    let footer: Vec<&str> = look.footer.lines().map(str::trim).filter(|line| !line.is_empty()).collect();
    let word = if look.unsubscribe_word.trim().is_empty() { "Unsubscribe" } else { look.unsubscribe_word.trim() };
    let mut tail = plain_inline(&footer.join("\n"));
    if !look.service {
        if !tail.is_empty() {
            tail.push('\n');
        }
        tail.push_str(&format!("{word}: {{{{unsubscribe}}}}"));
    }
    if !tail.is_empty() {
        out.push(format!("--\n{tail}"));
    }
    out.join("\n\n")
}

/// Inline markup in words: `[words](address)` becomes "words (address)",
/// asterisks removed.
fn plain_inline(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('[') {
        out.push_str(&rest[..at]);
        let tail = &rest[at..];
        let parsed = tail.find("](").and_then(|mid| {
            let end = tail[mid + 2..].find(')')?;
            Some((&tail[1..mid], &tail[mid + 2..mid + 2 + end], mid + 2 + end + 1))
        });
        match parsed {
            Some((words, url, used)) if link_ok(url) => {
                out.push_str(&format!("{words} ({url})"));
                rest = &tail[used..];
            }
            _ => {
                out.push('[');
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
    out.replace("**", "").replace('*', "")
}

// ── Before sending to each person ───────────────────────────────────────

/// What is known about the subscriber, for filling in the email.
pub struct Reader<'a> {
    pub email: &'a str,
    pub name: &'a str,
    pub fields: &'a serde_json::Map<String, serde_json::Value>,
    /// The unsubscribe link of this particular email.
    pub unsubscribe: &'a str,
}

/// Fills in variables: `{{name}}`, `{{name|friend}}`, `{{email}}`,
/// `{{unsubscribe}}` and the subscriber's own fields. Anything missing that
/// has no fallback word becomes empty: a newsletter does not stop because of one
/// subscriber without a name. `quote` is how to neutralise a value: in markup
/// it must not turn into markup.
pub fn personalize(text: &str, reader: &Reader<'_>, quote: fn(&str) -> String) -> String {
    let mut out = String::with_capacity(text.len() + 64);
    let mut rest = text;

    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let tail = &rest[start + 2..];
        let Some(end) = tail.find("}}") else {
            out.push_str("{{");
            rest = tail;
            continue;
        };

        let inside = &tail[..end];
        let (name, fallback) = match inside.split_once('|') {
            Some((name, fallback)) => (name.trim(), fallback.trim()),
            None => (inside.trim(), ""),
        };
        let lower = name.to_lowercase();
        let value = match lower.as_str() {
            "имя" | "name" => reader.name.trim().to_string(),
            "первое_имя" | "first_name" | "firstname" => {
                reader.name.split_whitespace().next().unwrap_or_default().to_string()
            }
            "адрес" | "email" => reader.email.to_string(),
            "отписка" | "unsubscribe" => {
                // The unsubscribe address goes into the link as is: it is ours.
                out.push_str(reader.unsubscribe);
                rest = &tail[end + 2..];
                continue;
            }
            _ => reader
                .fields
                .iter()
                .find(|(key, _)| key.to_lowercase() == lower)
                .map(|(_, value)| match value {
                    serde_json::Value::String(text) => text.trim().to_string(),
                    serde_json::Value::Null => String::new(),
                    other => other.to_string(),
                })
                .unwrap_or_default(),
        };

        out.push_str(&quote(if value.is_empty() { fallback } else { &value }));
        rest = &tail[end + 2..];
    }
    out.push_str(rest);
    out
}

/// The value as is: for the text version of the email and the subject.
pub fn as_is(text: &str) -> String {
    text.to_string()
}

/// The value as part of an address: "Zoë Smith" in a link is
/// `Zo%C3%AB%20Smith`, not two words with a space.
pub fn in_url(text: &str) -> String {
    crate::api::urlencode(text)
}

/// Filling in markup. The place decides how to neutralise a value: in text
/// it must not turn into markup, and in a link or image address it must not
/// break the address.
pub fn personalize_html(html: &str, reader: &Reader<'_>) -> String {
    let mut out = String::with_capacity(html.len() + 128);
    let mut rest = html;

    loop {
        let next = ["href=", "src="].iter().filter_map(|name| rest.find(name).map(|at| at + name.len())).min();
        let Some(from) = next else { break };
        let tail = &rest[from..];
        let quote = tail.chars().next().filter(|c| *c == '"' || *c == '\'');
        let end = quote.and_then(|quote| tail[1..].find(quote));
        let (Some(quote), Some(end)) = (quote, end) else {
            out.push_str(&personalize(&rest[..from], reader, escape));
            rest = tail;
            continue;
        };

        out.push_str(&personalize(&rest[..from], reader, escape));
        out.push(quote);
        out.push_str(&personalize_url(&tail[1..1 + end], reader, true));
        out.push(quote);
        rest = &tail[1 + end + 1..];
    }
    out.push_str(&personalize(rest, reader, escape));
    out
}

/// Filling in an address. A variable at the very start is the whole address:
/// the unsubscribe link or a subscriber's own field holding a link; it goes in
/// as is if it really is an address. Everything further on is a value inside the address: encoded.
/// `markup`: the address sits in markup, and quotes in it would break it.
pub fn personalize_url(url: &str, reader: &Reader<'_>, markup: bool) -> String {
    let Some(close) = url.strip_prefix("{{").and_then(|tail| tail.find("}}")) else {
        return personalize(url, reader, in_url);
    };
    let (head, tail) = url.split_at(close + 4);
    let whole = personalize(head, reader, as_is);
    let whole = if link_ok(&whole) && !whole.starts_with("{{") { whole } else { String::new() };
    let whole = if markup { escape(&whole) } else { whole };
    format!("{whole}{}", personalize(tail, reader, in_url))
}

/// Text from ready-made markup: the text version of an email the person
/// pasted with their own layout. Styles and service parts are dropped, links
/// stay as addresses in brackets, blocks become lines.
pub fn text_of_html(html: &str) -> String {
    let mut out = String::with_capacity(html.len() / 3);
    let mut rest = html;
    // An open link: its address and the place where its words began.
    let mut link: Option<(String, usize)> = None;

    while let Some(at) = rest.find('<') {
        push_words(&mut out, &rest[..at]);
        let tail = &rest[at..];

        if let Some(comment) = tail.strip_prefix("<!--") {
            rest = comment.find("-->").map(|end| &comment[end + 3..]).unwrap_or("");
            continue;
        }
        let Some(end) = tail.find('>') else {
            rest = "";
            break;
        };
        let tag = &tail[1..end];
        let closing = tag.starts_with('/');
        let name: String = tag
            .trim_start_matches('/')
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric())
            .collect::<String>()
            .to_ascii_lowercase();
        rest = &tail[end + 1..];

        match name.as_str() {
            // The content of these tags is not the email's words.
            "head" | "style" | "script" | "title" if !closing => {
                let lower = rest.to_ascii_lowercase();
                rest = lower.find(&format!("</{name}")).and_then(|from| rest[from..].find('>').map(|to| &rest[from + to + 1..])).unwrap_or("");
            }
            "br" => out.push('\n'),
            "hr" => {
                new_line(&mut out);
                out.push_str("----------\n");
            }
            // A paragraph is separated by a blank line, a block by a line break;
            // however many tags open and close in a row, there is one break.
            "p" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "table" | "ul" | "ol" | "blockquote" => {
                new_line(&mut out);
                if !out.is_empty() && !out.ends_with("\n\n") {
                    out.push('\n');
                }
            }
            "div" | "tr" | "section" | "header" | "footer" => new_line(&mut out),
            // Neighbouring cells do not stick together into one word.
            "td" | "th" if closing => {
                if !out.is_empty() && !out.ends_with(char::is_whitespace) {
                    out.push(' ');
                }
            }
            "li" if !closing => {
                new_line(&mut out);
                out.push_str("- ");
            }
            "img" => {
                let alt = attribute(tag, "alt");
                if !alt.trim().is_empty() {
                    out.push_str(&format!("[{}]", decode(alt.trim())));
                }
            }
            "a" if !closing => link = Some((decode(&attribute(tag, "href")), out.len())),
            "a" => {
                if let Some((url, from)) = link.take() {
                    let words = out[from.min(out.len())..].trim().to_string();
                    if link_ok(&url) && words != url {
                        if words.is_empty() {
                            out.push_str(&url);
                        } else {
                            out.push_str(&format!(" ({url})"));
                        }
                    }
                }
            }
            _ => {}
        }
    }
    push_words(&mut out, rest);

    // Lines without trailing spaces and no more than one blank line in a row.
    let mut lines: Vec<&str> = Vec::new();
    for line in out.lines().map(str::trim) {
        if line.is_empty() && lines.last().is_none_or(|last| last.is_empty()) {
            continue;
        }
        lines.push(line);
    }
    lines.join("\n").trim().to_string()
}

/// Starts a new line, unless the text is already at the start of one.
fn new_line(out: &mut String) {
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
}

/// Words between tags: line breaks and indents of the source are not the email's line breaks.
fn push_words(out: &mut String, raw: &str) {
    let words = decode(raw);
    let mut gap = out.ends_with(|c: char| c.is_whitespace()) || out.is_empty();
    for ch in words.chars() {
        if ch.is_whitespace() {
            if !gap {
                out.push(' ');
            }
            gap = true;
        } else {
            out.push(ch);
            gap = false;
        }
    }
}

/// An attribute value of a tag; empty if there is none.
fn attribute(tag: &str, name: &str) -> String {
    let lower = tag.to_ascii_lowercase();
    let mut from = 0;
    while let Some(at) = lower[from..].find(name).map(|at| from + at) {
        let before_ok = at == 0 || lower.as_bytes()[at - 1].is_ascii_whitespace();
        let tail = tag[at + name.len()..].trim_start();
        if before_ok {
            if let Some(value) = tail.strip_prefix('=') {
                let value = value.trim_start();
                return match value.chars().next() {
                    Some(quote @ ('"' | '\'')) => value[1..].split(quote).next().unwrap_or("").to_string(),
                    _ => value.split_whitespace().next().unwrap_or("").to_string(),
                };
            }
        }
        from = at + name.len();
    }
    String::new()
}

/// Markup entities as characters.
fn decode(text: &str) -> String {
    if !text.contains('&') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        let tail = &rest[at..];
        let end = tail.find(';').filter(|end| *end <= 10);
        let known = end.and_then(|end| {
            let name = &tail[1..end];
            let sign = match name {
                "nbsp" => Some(' '),
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "mdash" => Some('—'),
                "ndash" => Some('–'),
                "laquo" => Some('«'),
                "raquo" => Some('»'),
                "hellip" => Some('…'),
                "copy" => Some('©'),
                _ => name
                    .strip_prefix("#x")
                    .or_else(|| name.strip_prefix("#X"))
                    .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                    .or_else(|| name.strip_prefix('#').and_then(|dec| dec.parse().ok()))
                    .and_then(char::from_u32),
            };
            sign.map(|sign| (sign, end))
        });
        match known {
            Some((sign, end)) => {
                out.push(sign);
                rest = &tail[end + 1..];
            }
            None => {
                out.push('&');
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// The email's links in order, without repeats: those leading to pages.
/// The unsubscribe link, mail and anchors are not counted.
pub fn links_in(html: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for (from, to) in anchors(html) {
        let url = unescape(&html[from..to]);
        let lower = url.to_lowercase();
        if (lower.starts_with("https://") || lower.starts_with("http://")) && !out.contains(&url) {
            out.push(url);
        }
    }
    out
}

/// Where link addresses sit in markup: the start and end of the `href` value
/// of each `<a>` tag. Links only: `href` is also on linked stylesheets
/// (`<link>`), and replacing it with a counter would leave the email without
/// fonts and count its very opening as a "click".
fn anchors(html: &str) -> Vec<(usize, usize)> {
    let lower = html.to_ascii_lowercase();
    let mut out = Vec::new();
    let mut at = 0;

    while let Some(open) = lower[at..].find("<a").map(|found| at + found) {
        let after = lower.as_bytes().get(open + 2).copied();
        // `<a` also starts `<abbr>` and `<article>`: a link is the one followed
        // by a space or a line break.
        if !after.is_some_and(|byte| byte.is_ascii_whitespace()) {
            at = open + 2;
            continue;
        }
        let close = lower[open..].find('>').map(|found| open + found).unwrap_or(lower.len());
        let tag = &lower[open..close];
        at = close;

        let Some(name) = tag.find("href=") else { continue };
        let value = open + name + 5;
        let Some(quote) = html[value..].chars().next().filter(|c| *c == '"' || *c == '\'') else { continue };
        let Some(end) = html[value + 1..].find(quote) else { continue };
        out.push((value + 1, value + 1 + end));
    }
    out
}

/// Replaces the email's links with the click counter: `…/t/c/<token>/<number>`.
/// The number is the link's place in `links`; anything not in the list stays as
/// it was.
pub fn count_clicks(html: &str, links: &[String], base: &str, token: &str) -> String {
    let mut out = String::with_capacity(html.len() + links.len() * 48);
    let mut done = 0;
    for (from, to) in anchors(html) {
        let url = unescape(&html[from..to]);
        let Some(n) = links.iter().position(|known| *known == url) else { continue };
        out.push_str(&html[done..from]);
        out.push_str(&format!("{base}/t/c/{token}/{n}"));
        done = to;
    }
    out.push_str(&html[done..]);
    out
}

/// Puts an invisible image at the end of the email: the open counter.
pub fn count_opens(html: &str, base: &str, token: &str) -> String {
    let pixel = format!(
        "<img src=\"{base}/t/o/{token}.gif\" alt=\"\" width=\"1\" height=\"1\" style=\"display:block;width:1px;height:1px;border:0;\">"
    );
    // The tag can be in capitals too: own markup comes from other people's editors.
    match html.to_ascii_lowercase().rfind("</body>") {
        Some(at) => format!("{}{pixel}{}", &html[..at], &html[at..]),
        None => format!("{html}{pixel}"),
    }
}

/// Own markup: pasted ready-made, not assembled from blocks. The unsubscribe
/// line is mandatory in the email: if the person did not put `{{unsubscribe}}`
/// in themselves, it is appended at the end.
pub fn own_html(html: &str, look: &Look) -> String {
    let lower = html.to_lowercase();
    if lower.contains("{{отписка}}") || lower.contains("{{unsubscribe}}") {
        return html.to_string();
    }
    let word = if look.unsubscribe_word.trim().is_empty() { "Unsubscribe" } else { look.unsubscribe_word.trim() };
    let line = format!(
        "<p style=\"margin:24px 0 0 0;font-family:{FONT};font-size:12px;line-height:18px;color:#777777;text-align:center;\">\
         <a href=\"{{{{unsubscribe}}}}\" style=\"color:#777777;\">{}</a></p>",
        escape(word)
    );
    match lower.rfind("</body>") {
        Some(at) => format!("{}{line}{}", &html[..at], &html[at..]),
        None => format!("{html}{line}"),
    }
}

// ── Selecting subscribers ───────────────────────────────────────────────

/// Who in the list gets the issue.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Segment {
    /// Tags: a subscriber fits if they have at least one. Empty means everyone.
    #[serde(default)]
    pub tags: Vec<String>,
    /// Only those who opened or clicked within this many days. Zero means everyone.
    #[serde(default)]
    pub active_days: i64,
    /// The opposite: only those who opened nothing within this many days; they
    /// get the "are you still with us?" email. Zero means everyone.
    #[serde(default)]
    pub quiet_days: i64,
}

impl Segment {
    pub fn parse(stored: &str) -> Self {
        serde_json::from_str(stored).unwrap_or_default()
    }
}

/// Tags from what the person typed: separated by spaces or commas, without
/// hashes, lowercase. In the database they are a string padded with spaces,
/// " client art ", so a tag search does not confuse "art" with "artist".
pub fn tags_of(raw: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for word in raw.split(|c: char| c.is_whitespace() || c == ',' || c == ';') {
        let tag: String = word.trim().trim_start_matches('#').to_lowercase().chars().take(40).collect();
        if !tag.is_empty() && !out.contains(&tag) && out.len() < 30 {
            out.push(tag);
        }
    }
    out
}

pub fn tags_stored(tags: &[String]) -> String {
    if tags.is_empty() { " ".to_string() } else { format!(" {} ", tags.join(" ")) }
}

// ── The issue email ─────────────────────────────────────────────────────

/// A word in the list's language: background work has no interface language,
/// and a subscriber is addressed in the language the list was set up in.
pub fn list_word(list: &List, key: &str) -> String {
    crate::i18n::dictionary(&list.lang).get(key).cloned().unwrap_or_default()
}

pub fn look_of(list: &List) -> Look {
    Look {
        accent: list.accent.clone(),
        logo_url: list.logo_url.clone(),
        name: list.name.clone(),
        footer: list.footer.clone(),
        unsubscribe_word: list_word(list, "mailing_unsubscribe"),
        service: false,
    }
}

/// The issue email, built once for everyone: markup and text with places
/// to fill in, and links in order; their numbers are in the click
/// counter.
#[derive(Debug, Clone)]
pub struct Draft {
    pub html: String,
    pub text: String,
    pub links: Vec<String>,
}

pub fn draft_of(issue: &Issue, list: &List) -> Draft {
    let look = look_of(list);
    let (html, text) = if !issue.own_markup() {
        let blocks = blocks_of(&issue.blocks);
        (render_html(&issue.subject, &issue.preheader, &blocks, &look), render_text(&blocks, &look))
    } else {
        let html = own_html(&issue.html, &look);
        let mut text = text_of_html(&issue.html);
        if !text.to_lowercase().contains("{{отписка}}") && !text.to_lowercase().contains("{{unsubscribe}}") {
            text.push_str(&format!("\n\n--\n{}: {{{{unsubscribe}}}}", look.unsubscribe_word));
        }
        (html, text)
    };
    let links = links_in(&html);
    Draft { html, text, links }
}

/// Whether the email has anything to send: a subject and at least one word.
pub fn is_empty(issue: &Issue) -> bool {
    if issue.own_markup() {
        return text_of_html(&issue.html).trim().is_empty();
    }
    !blocks_of(&issue.blocks).iter().any(|block| match block {
        Block::Heading { text } | Block::Text { text } => !text.trim().is_empty(),
        Block::Image { url, .. } => link_ok(url),
        Block::Button { text, url } => !text.trim().is_empty() && link_ok(url),
        Block::Divider => false,
        Block::Quote { text, .. } | Block::Social { text } => !text.trim().is_empty(),
        Block::Columns { left, right } => !(left.trim().is_empty() && right.trim().is_empty()),
        Block::Card { title, text, .. } => !(title.trim().is_empty() && text.trim().is_empty()),
    })
}

/// The unsubscribe address for the email with this token.
pub fn unsubscribe_url(token: &str) -> String {
    crate::outreach::unsubscribe_url(token)
}

/// A finished email for one person.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Letter {
    pub subject: String,
    pub html: String,
    pub text: String,
}

/// The issue email for a subscriber. `token` is their delivery's token; without it
/// (a test email to yourself) there are no counters, and the unsubscribe link leads
/// to a demo page. `base` is the address the email's links go
/// through: the sender domain's own address or the client's shared address
/// (`links::base_for`).
pub fn letter_for(issue: &Issue, draft: &Draft, subscriber: &Subscriber, token: Option<&str>, base: &str) -> Letter {
    let fields = subscriber.fields();
    let unsubscribe = format!("{base}/u/{}", token.unwrap_or("test"));
    let reader = Reader { email: &subscriber.email, name: &subscriber.name, fields: &fields, unsubscribe: &unsubscribe };

    // Issue images live on the client and are written into the email with its
    // address. With an own link address they go through it too: an email with
    // links on one name and images on another gives away the shared address
    // just as links would.
    let public = crate::outreach::public_base();
    let mut html = if base == public { draft.html.clone() } else { draft.html.replace(&format!("{public}/m/"), &format!("{base}/m/")) };

    // The click counter goes in before filling in: a link with a variable,
    // `…?id={{id}}`, is counted under its own number, and the variable
    // is filled in at click time.
    if let Some(token) = token {
        if issue.track_clicks {
            html = count_clicks(&html, &draft.links, base, token);
        }
    }
    let mut html = personalize_html(&html, &reader);
    if let Some(token) = token {
        if issue.track_opens {
            html = count_opens(&html, base, token);
        }
    }

    Letter {
        subject: tidy_subject(&personalize(&issue.subject, &reader, as_is)),
        html,
        text: personalize(&draft.text, &reader, as_is),
    }
}

/// The subject after filling in: without double spaces or a space before
/// punctuation, traces of an empty value ("Hi, !").
fn tidy_subject(subject: &str) -> String {
    let mut out = subject.split_whitespace().collect::<Vec<_>>().join(" ");
    for sign in [",", ".", "!", "?", ":", ";"] {
        out = out.replace(&format!(" {sign}"), sign);
    }
    out.replace(",!", "!").replace(",?", "?").replace(",.", ".").trim().to_string()
}

/// Whose name the list's email is sent under.
fn from_name(list: &List, account: &Account) -> String {
    if list.from_name.trim().is_empty() { account.label.clone() } else { list.from_name.trim().to_string() }
}

/// Assembles the issue email into bytes, with the headers by which mail
/// services recognise a newsletter and offer one-click unsubscribe.
pub fn prepare(
    issue: &Issue,
    list: &List,
    account: &Account,
    draft: &Draft,
    subscriber: &Subscriber,
    token: Option<&str>,
    base: &str,
) -> Result<Prepared> {
    let letter = letter_for(issue, draft, subscriber, token, base);
    let domain = account.email.rsplit('@').next().unwrap_or("localhost");

    let mut marks: Vec<(&'static str, String)> = Vec::new();
    if let Some(token) = token {
        // One-click unsubscribe (RFC 8058): Gmail and Yahoo do not accept list
        // email without these two headers.
        marks.push(("List-Unsubscribe", format!("<{base}/u/{token}>")));
        marks.push(("List-Unsubscribe-Post", "List-Unsubscribe=One-Click".to_string()));
        marks.push((bounce::TOKEN_HEADER, token.to_string()));
        // Gmail sorts complaints by issue using this header.
        let stream: String = list.key.chars().take(12).collect();
        marks.push(("Feedback-ID", format!("{}:{}:news:{stream}", issue.id, list.id)));
    }
    marks.push(("List-Id", format!("<{}.{domain}>", list.key)));
    // "Bulk": autoresponders do not reply to such an email.
    marks.push(("Precedence", "bulk".to_string()));
    if let Some(reply_to) = crate::store::mailing::clean_email(&list.reply_to) {
        marks.push(("Reply-To", format!("<{reply_to}>")));
    }

    crate::smtp::build(&crate::smtp::Outgoing {
        from_name: from_name(list, account),
        from_addr: account.email.clone(),
        to: vec![subscriber.email.clone()],
        subject: letter.subject,
        text: letter.text,
        html: letter.html,
        marks,
        ..Default::default()
    })
    .context("the email could not be assembled")
}

// ── Subscription ────────────────────────────────────────────────────────

/// How often a confirmation email goes to one address.
const CONFIRM_GAP: i64 = 10 * 60;

/// What to tell a person who left their address in the form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Asked {
    /// "Check your mail": the subscription waits for confirmation.
    Check,
    /// "You are subscribed".
    In,
}

/// Subscription from a form. The answer depends only on how the list is set
/// up, not on what is really going on with the address: the "thank you" page
/// does not reveal whether someone else's address is subscribed or in the stop list.
pub fn subscribe(store: &Store, list: &List, new: &crate::store::mailing::NewSubscriber) -> Result<Asked> {
    subscribe_as(store, list, new, "form")?;
    Ok(if list.confirm { Asked::Check } else { Asked::In })
}

/// The same, but with an honest result: for the owner's own site, which came
/// with a key and has the right to know what happened to the address. `source`
/// is how the person came: from a form (`form`) or sent by the site (`api`).
pub fn subscribe_as(
    store: &Store,
    list: &List,
    new: &crate::store::mailing::NewSubscriber,
    source: &str,
) -> Result<crate::store::mailing::Joined> {
    use crate::store::mailing::Joined;

    let joined = store.join(list, new, source)?;
    match &joined {
        Joined::New(subscriber) | Joined::Back(subscriber) | Joined::Pending(subscriber) if subscriber.status == "pending" => {
            if let Err(e) = send_confirmation(store, list, subscriber) {
                tracing::warn!("newsletters: confirmation for {} not queued: {e:#}", subscriber.email);
            }
            // A repeated request for the same address is not news.
            if !matches!(joined, Joined::Pending(_)) {
                crate::hooks::subscriber(store, list, subscriber, "subscriber.joined");
            }
        }
        // Subscribed at once, without confirmation: the series starts now.
        Joined::New(subscriber) | Joined::Back(subscriber) => {
            start_series(store, list, subscriber.id)?;
            crate::hooks::subscriber(store, list, subscriber, "subscriber.confirmed");
        }
        _ => {}
    }
    Ok(joined)
}

/// Queues a confirmation email. `false` means not queued: it went to this
/// address just now or too many times already.
pub fn send_confirmation(store: &Store, list: &List, subscriber: &Subscriber) -> Result<bool> {
    let now = chrono::Utc::now().timestamp();
    if subscriber.confirm_count >= crate::store::mailing::MAX_CONFIRMS
        || subscriber.confirm_sent_at.is_some_and(|at| now - at < CONFIRM_GAP)
    {
        return Ok(false);
    }
    let account = list
        .account_id
        .and_then(|id| store.all_accounts().ok()?.into_iter().find(|account| account.id == id))
        .context("the list has no mailbox to send from")?;

    let prepared = confirmation(list, &account, subscriber, &crate::links::base_for(store, &account.email))?;
    let queued = store.enqueue_mail(&crate::store::outbox::NewQueued {
        user_id: list.user_id,
        account_id: account.id,
        subject: list_word(list, "mailing_confirm_subject").replace("{list}", &list.name),
        recipients: prepared.recipients.clone(),
        raw: prepared.raw,
        message_id: prepared.message_id,
        send_at: now,
    })?;
    // A service email: goes without a copy in "Sent" and without a record in
    // "Outbox" after sending.
    store.set_mail_kind(queued, "service")?;
    store.note_confirm_sent(subscriber.id)?;
    Ok(true)
}

/// The confirmation email: one button and words saying that without it nothing
/// will come. The button goes through the same address as the list's email links.
pub fn confirmation(list: &List, account: &Account, subscriber: &Subscriber, base: &str) -> Result<Prepared> {
    let url = format!("{base}/s/c/{}", subscriber.token);
    let subject = list_word(list, "mailing_confirm_subject").replace("{list}", &list.name);
    let blocks = vec![
        Block::Heading { text: list_word(list, "mailing_confirm_title") },
        Block::Text { text: list_word(list, "mailing_confirm_text").replace("{list}", &list.name) },
        Block::Button { text: list_word(list, "mailing_confirm_button"), url },
        Block::Text { text: list_word(list, "mailing_confirm_ignore") },
    ];
    let look = Look { service: true, ..look_of(list) };

    crate::smtp::build(&crate::smtp::Outgoing {
        from_name: from_name(list, account),
        from_addr: account.email.clone(),
        to: vec![subscriber.email.clone()],
        subject: subject.clone(),
        text: render_text(&blocks, &look),
        html: render_html(&subject, "", &blocks, &look),
        marks: vec![
            ("Auto-Submitted", "auto-generated".to_string()),
            ("X-Auto-Response-Suppress", "All".to_string()),
        ],
        ..Default::default()
    })
    .context("the confirmation email could not be assembled")
}

/// A click on an email link: where to send it. `None` means there is no such link.
pub fn click(store: &Store, token: &str, n: i64) -> Result<Option<String>> {
    let Some((url, subscriber)) = store.note_click(token, n)? else {
        return Ok(None);
    };
    if let Ok(Some(list)) = store.mailing_list(subscriber.list_id) {
        crate::outreach::on_subscriber(store, &list, &subscriber, Some(&url));
    }
    let fields = subscriber.fields();
    let unsubscribe = unsubscribe_url(token);
    let reader = Reader { email: &subscriber.email, name: &subscriber.name, fields: &fields, unsubscribe: &unsubscribe };
    let url = personalize_url(&url, &reader, false);
    let lower = url.to_lowercase();
    Ok((lower.starts_with("https://") || lower.starts_with("http://")).then_some(url))
}

// ── Sending ─────────────────────────────────────────────────────────────

/// How many emails of one issue go out per pass, at most. A pass
/// holds the connection to the sending server, and it must not be long.
pub const BATCH: i64 = 40;

/// How many seconds of idle time an issue may "catch up" in one batch: a server
/// that was silent for a minute should not get everything piled up at once.
const BURST: f64 = 20.0;

/// The issue's pace: how many emails may be sent by this minute.
///
/// Emails go out not "one every twelve seconds" but by count:
/// each pass adds to the count as much as has accrued at the issue's
/// speed, and the whole part of the count goes out. That way three hundred an
/// hour is three hundred, not two hundred forty because a pass happens every
/// five seconds.
#[derive(Debug, Clone, Copy, Default)]
pub struct Pace {
    credit: f64,
    at_ms: i64,
}

impl Pace {
    pub fn take(&mut self, per_hour: i64, now_ms: i64) -> i64 {
        let per_hour = per_hour.max(1) as f64;
        if self.at_ms == 0 {
            // The first email goes out at once: no point waiting for it.
            self.credit = 1.0;
        } else {
            self.credit += (now_ms - self.at_ms).max(0) as f64 * per_hour / 3_600_000.0;
        }
        self.at_ms = now_ms;
        self.credit = self.credit.min((per_hour * BURST / 3600.0).max(1.0));

        let whole = self.credit.floor();
        self.credit -= whole;
        (whole as i64).min(BATCH)
    }

    /// What was taken but not needed goes back: there were no recipients or
    /// the server could not be reached.
    pub fn give_back(&mut self, count: i64) {
        self.credit += count.max(0) as f64;
    }
}

/// What an issue remembers between passes.
#[derive(Debug, Clone, Default)]
pub struct Run {
    pub pace: Pace,
    /// How many emails in a row the server refused for a reason not about the recipient.
    refused: u32,
    /// Since when the server has been unreachable.
    down_since: Option<i64>,
}

/// How many refusals in a row are no longer chance but trouble with the server.
const REFUSED_IN_A_ROW: u32 = 10;

/// How many seconds the server may be unreachable before the issue stops.
const DOWN_FOR: i64 = 10 * 60;

/// The bounce share at which an issue stops on its own, and the number of
/// emails from which the share means something.
const BOUNCE_STOP: i64 = 8;
const BOUNCE_FLOOR: i64 = 50;

/// Complaints: three per thousand is the threshold past which Gmail starts
/// cutting the sender. One or two complaints are still chance, whatever the share.
const COMPLAINT_STOP_PER_MILLE: i64 = 3;
const COMPLAINT_FLOOR: i64 = 100;
const COMPLAINT_MIN: i64 = 3;

/// How many temporary failures in a row make an address unusable.
const SOFT_LIMIT: i64 = 3;

/// An issue that stopped on its own: the person needs to be told.
#[derive(Debug, Clone)]
pub struct Halted {
    pub issue: Issue,
    pub list: List,
}

fn halt(store: &Store, issue: &Issue, list: &List, why: &str) -> Result<Option<Halted>> {
    if !store.pause_issue(issue.id, why)? {
        return Ok(None);
    }
    tracing::warn!("newsletters: issue '{}' stopped itself: {why}", issue.subject);
    Ok(store.issue(issue.id)?.map(|issue| Halted { issue, list: list.clone() }))
}

/// Whether it is time for the issue to stop: emails bounce or get
/// complaints. Returns the issue if it stopped right now.
pub fn check_trouble(store: &Store, issue_id: i64) -> Result<Option<Halted>> {
    let Some(issue) = store.issue(issue_id)? else {
        return Ok(None);
    };
    if issue.in_series() {
        return check_series_trouble(store, &issue);
    }
    if issue.status != "sending" {
        return Ok(None);
    }
    let Some(list) = store.mailing_list(issue.list_id)? else {
        return Ok(None);
    };

    let stats = store.issue_stats(issue.id)?;
    // Bounces are counted against everyone the email was offered to: someone
    // the server rejected at once is not among the "sent", yet it is
    // a bounce.
    let tried = stats.sent + stats.refused;
    if tried >= BOUNCE_FLOOR && stats.bounced * 100 >= BOUNCE_STOP * tried {
        return halt(store, &issue, &list, &format!("bounces:{}:{tried}", stats.bounced));
    }
    if stats.sent >= COMPLAINT_FLOOR
        && stats.complained >= COMPLAINT_MIN
        && stats.complained * 1000 >= COMPLAINT_STOP_PER_MILLE * stats.sent
    {
        return halt(store, &issue, &list, &format!("complaints:{}:{}", stats.complained, stats.sent));
    }
    Ok(None)
}

/// The window in which we count a series' trouble. An issue goes out at once,
/// and its count is the count of one send; a series runs for months, and a hundred
/// bounces in a year mean nothing, while a hundred in a day means a dirty list got imported.
const SERIES_WINDOW: i64 = 24 * 3600;

/// The series stops on its own and remembers why. Returns its email and
/// list if it stopped right now.
fn halt_series(store: &Store, issue: &Issue, list: &List, why: &str) -> Result<Option<Halted>> {
    if !store.halt_series(list.id, why)? {
        return Ok(None);
    }
    tracing::warn!("newsletters: series of list '{}' stopped itself: {why}", list.name);
    Ok(store.mailing_list(list.id)?.map(|list| Halted { issue: issue.clone(), list }))
}

/// Whether a list's series should stop: the same thresholds as an issue, but
/// by emails over the last day and not earlier than it was last turned on:
/// fixed the list, turned it on again, and the count starts from scratch.
fn check_series_trouble(store: &Store, issue: &Issue) -> Result<Option<Halted>> {
    let Some(list) = store.mailing_list(issue.list_id)? else {
        return Ok(None);
    };
    if !list.series {
        return Ok(None);
    }
    let since = list.series_at.max(chrono::Utc::now().timestamp() - SERIES_WINDOW);
    let (tried, bounced, sent, complained) = store.series_window(list.id, since)?;
    if tried >= BOUNCE_FLOOR && bounced * 100 >= BOUNCE_STOP * tried {
        return halt_series(store, issue, &list, &format!("bounces:{bounced}:{tried}"));
    }
    if sent >= COMPLAINT_FLOOR && complained >= COMPLAINT_MIN && complained * 1000 >= COMPLAINT_STOP_PER_MILLE * sent {
        return halt_series(store, issue, &list, &format!("complaints:{complained}:{sent}"));
    }
    Ok(None)
}

/// Collects the issue's next emails: opens deliveries, skips addresses from
/// the stop list. Returns emails ready to hand to the server.
pub fn collect(
    store: &Store,
    issue: &Issue,
    list: &List,
    account: &Account,
    draft: &Draft,
    limit: i64,
) -> Result<Vec<(Delivery, Prepared)>> {
    let now = chrono::Utc::now().timestamp();
    let base = crate::links::base_for(store, &account.email);
    let mut ready = Vec::new();

    for (subscriber, _) in store.next_recipients(issue, now, limit)? {
        let delivery = store.open_delivery(issue.id, &subscriber, account.id)?;

        // The owner's stop list covers everything they send, newsletters included.
        if store.suppressed(list.user_id, &subscriber.email)?.is_some() {
            store.delivery_failed(delivery.id, "suppressed")?;
            continue;
        }
        match prepare(issue, list, account, draft, &subscriber, Some(&delivery.token), &base) {
            Ok(prepared) => {
                store.set_delivery_message(delivery.id, &prepared.message_id)?;
                ready.push((delivery, prepared));
            }
            Err(e) => store.delivery_failed(delivery.id, &format!("{e:#}"))?,
        }
    }
    Ok(ready)
}

/// How handing over one email ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Settled {
    Sent,
    /// The address does not exist: the subscriber is out.
    Bounced,
    /// The server did not take the email; we will try later.
    Later,
    /// Attempts ran out: the email is recorded as not sent.
    Lost,
    /// The email was not reached: it goes on the next pass.
    Skipped,
}

/// Records the server's answer for one email.
pub fn settle(store: &Store, list: &List, delivery: &Delivery, handed: &Handed) -> Result<Settled> {
    match handed {
        Handed::Accepted => {
            store.delivery_sent(delivery.id)?;
            Ok(Settled::Sent)
        }
        Handed::Skipped => Ok(Settled::Skipped),
        Handed::Refused { code, status, said } => {
            let words = format!("{code} {status} {said}").split_whitespace().collect::<Vec<_>>().join(" ");
            // The server rejected the recipient itself: a bounce, just an immediate one.
            if (500..600).contains(code) && bounce::judge(*code, status, said) == Fate::Hard {
                store.delivery_failed(delivery.id, &words)?;
                store.delivery_bounced(delivery.id, Fate::Hard.as_str())?;
                store.subscriber_bounced(delivery.subscriber_id)?;
                store.suppress(list.user_id, &delivery.to_addr, "bounced", &words)?;
                return Ok(Settled::Bounced);
            }
            // Everything else is about us or the connection: the server's limit,
            // its policy, a dropped link. The subscriber is not at fault; the email waits.
            let wait = 300 * (delivery.attempts + 1);
            Ok(if store.delivery_retry(delivery.id, &words, wait)? { Settled::Lost } else { Settled::Later })
        }
    }
}

/// One newsletter pass: start the issues whose time has come and send the
/// next emails of those going out. Returns how many emails went out and
/// the issues that stopped on their own.
pub async fn pass(store: &Store, key: &MasterKey, runs: &mut HashMap<i64, Run>) -> Result<(usize, Vec<Halted>)> {
    let now = chrono::Utc::now().timestamp();
    let mut sent = 0usize;
    let mut halted = Vec::new();

    for issue in store.issues_due(now)? {
        let Some(list) = store.mailing_list(issue.list_id)? else { continue };
        let draft = draft_of(&issue, &list);
        let total = store.audience(list.id, &issue.segment())?;
        if store.start_issue(issue.id, now, total, &draft.links)? {
            tracing::info!("newsletters: issue '{}' started, recipients: {total}", issue.subject);
        }
    }

    let sending = store.issues_sending()?;
    // Memory of issues no longer going out is not needed.
    runs.retain(|id, _| sending.iter().any(|issue| issue.id == *id));
    if sending.is_empty() {
        return Ok((sent, halted));
    }
    let accounts = store.all_accounts()?;

    for issue in sending {
        let Some(list) = store.mailing_list(issue.list_id)? else { continue };
        let Some(account) = list.account_id.and_then(|id| accounts.iter().find(|account| account.id == id)) else {
            halted.extend(halt(store, &issue, &list, "no_box")?);
            continue;
        };

        let run = runs.entry(issue.id).or_default();
        let room = run.pace.take(issue.per_hour, chrono::Utc::now().timestamp_millis());
        if room == 0 {
            continue;
        }
        // Hosting mode: a customer's mailbox sends no more than its emails for the day;
        // the issue goes on tomorrow from where it stopped.
        let room = match crate::hosting::sends_left(store, account.id) {
            Some(left) if left < room => {
                run.pace.give_back(room - left);
                if left == 0 {
                    continue;
                }
                left
            }
            _ => room,
        };

        // Links are those recorded at launch: clicks go by their numbers,
        // and they cannot be renumbered on the fly.
        let mut draft = draft_of(&issue, &list);
        draft.links = store.issue_links(issue.id)?;

        let ready = collect(store, &issue, &list, account, &draft, room)?;
        if ready.is_empty() {
            run.pace.give_back(room);
            if store.remaining(&issue)? == 0 && store.finish_issue(issue.id)? {
                tracing::info!("newsletters: issue '{}' sent", issue.subject);
            }
            continue;
        }

        let letters: Vec<&Prepared> = ready.iter().map(|(_, prepared)| prepared).collect();
        // Mailbox settings cannot be read: the same trouble as an unreachable
        // server. Emails wait rather than get lost, and the pass moves on to
        // other issues.
        let delivered = match crate::mailops::smtp_config(store, key, account) {
            Ok(config) => crate::smtp::send_series(&config, &account.email, &letters).await,
            Err(e) => Err(e),
        };
        let handed = match delivered {
            Ok(handed) => {
                run.down_since = None;
                crate::hosting::spent(store, account.id, handed.iter().filter(|h| matches!(h, Handed::Accepted)).count());
                handed
            }
            Err(e) => {
                // The server was not reached: emails are untouched and will go
                // when it is back. If it is not back in the allowed time, we tell the person.
                run.pace.give_back(room);
                let since = *run.down_since.get_or_insert(now);
                tracing::warn!("newsletters: SMTP server {} unreachable: {e:#}", account.smtp_host);
                if now - since >= DOWN_FOR {
                    let said: String = format!("{e:#}").chars().take(200).collect();
                    halted.extend(halt(store, &issue, &list, &format!("down:{said}"))?);
                }
                continue;
            }
        };

        let mut last_refusal = String::new();
        for ((delivery, _), outcome) in ready.iter().zip(&handed) {
            match settle(store, &list, delivery, outcome)? {
                Settled::Sent => {
                    sent += 1;
                    run.refused = 0;
                }
                Settled::Later | Settled::Lost => {
                    run.refused += 1;
                    if let Handed::Refused { code, status, said } = outcome {
                        last_refusal = format!("{code} {status} {said}").split_whitespace().collect::<Vec<_>>().join(" ");
                    }
                }
                // A refusal about the recipient is not trouble with the server.
                Settled::Bounced | Settled::Skipped => {}
            }
        }

        if run.refused >= REFUSED_IN_A_ROW {
            let said: String = last_refusal.chars().take(200).collect();
            halted.extend(halt(store, &issue, &list, &format!("server:{said}"))?);
            continue;
        }
        if let Some(stopped) = check_trouble(store, issue.id)? {
            halted.push(stopped);
            continue;
        }
        if store.remaining(&issue)? == 0 && store.finish_issue(issue.id)? {
            tracing::info!("newsletters: issue '{}' sent", issue.subject);
        }
    }

    Ok((sent, halted))
}

// ── Email series ────────────────────────────────────────────────────────

/// How many subscribers a series processes per pass without emails: those
/// for whom it has ended.
const SERIES_BATCH: i64 = 200;

/// After how many seconds we retry a series email the server did not take.
const SERIES_RETRY: i64 = 600;

/// How long a subscriber waits whose email is not written yet or has nothing to send from.
const SERIES_HOLD: i64 = 3600;

/// What a row of another service's export says about the person, for moving a list in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Moved {
    /// Subscribed there: subscribed here.
    Keep,
    /// Unsubscribed or complained there: never written to here either.
    Left,
    /// Their address bounced there: not worth a try.
    Bounced,
}

/// Columns of other services that say whether a person is still subscribed: Mailchimp
/// (`UNSUB_TIME`, `CLEAN_TIME`), Brevo (`EMAIL_BLACKLISTED`), Kit, MailerLite, listmonk,
/// Sendy, ActiveCampaign, Klaviyo and others (`status`, `state`, `unsubscribed`…).
/// Brevo names its column differently in the file, the API and the screen
/// ("Email blacklisted", "Marketing emails"), so all of them are here.
const STATUS_COLUMNS: &[&str] = &[
    "status", "subscription status", "member status", "email status", "state", "subscriber status", "consent", "email consent",
    "marketing emails", "marketing email", "email marketing", "subscription",
];
const LEFT_FLAGS: &[&str] = &[
    "unsubscribed", "unsub time", "email blacklisted", "blacklisted", "email blocklisted", "blocklisted", "globally unsubscribed",
    "opt out", "optout", "email opt out", "do not email",
];
const BOUNCED_FLAGS: &[&str] = &["clean time", "bounced"];
/// Bookkeeping of the old service that means nothing here (Mailchimp's own columns).
const SERVICE_COLUMNS: &[&str] = &[
    "member rating", "optin time", "optin ip", "confirm time", "confirm ip", "latitude", "longitude", "gmtoff", "dstoff",
    "timezone", "cc", "region", "last changed", "leid", "euid", "notes",
];

fn yes(value: &str) -> bool {
    let value = value.trim().to_lowercase();
    !value.is_empty() && !matches!(value.as_str(), "0" | "false" | "no" | "n" | "nein" | "нет" | "null" | "none")
}

/// Reads and removes the status columns of another service's export: whether the
/// person is still subscribed there. A file without such columns is all `Keep`.
pub fn moved_status(fields: &mut serde_json::Map<String, serde_json::Value>) -> Moved {
    let mut moved = Moved::Keep;
    let keys: Vec<String> = fields.keys().cloned().collect();
    for key in keys {
        let name = key.trim().to_lowercase().replace(['_', '-'], " ");
        let value = fields.get(&key).and_then(serde_json::Value::as_str).unwrap_or_default().trim().to_lowercase().replace(['_', '-'], " ");
        let said = if STATUS_COLUMNS.contains(&name.as_str()) {
            match value.as_str() {
                "unsubscribed" | "unsubscribe" | "cancelled" | "canceled" | "complained" | "complaint" | "spam" | "blocklisted"
                | "blacklisted" | "blocked" | "suppressed" | "opted out" | "optout" | "never subscribed" | "revoked"
                // No consent to marketing there (Mailchimp's "transactional", Kit's "inactive"): none here either.
                | "transactional" | "non subscribed" | "inactive" => Some(Moved::Left),
                "cleaned" | "bounced" | "hard bounce" | "hardbounce" | "invalid" | "undeliverable" => Some(Moved::Bounced),
                "" | "subscribed" | "subscribe" | "active" | "confirmed" | "pending" | "unconfirmed" | "enabled" | "opted in"
                | "optin" | "single opt in" | "double opt in" => Some(Moved::Keep),
                // "State: Texas", "Subscription: Pro": the person's own field, kept as it is.
                _ => None,
            }
        } else if LEFT_FLAGS.contains(&name.as_str()) {
            Some(if yes(&value) { Moved::Left } else { Moved::Keep })
        } else if BOUNCED_FLAGS.contains(&name.as_str()) {
            Some(if yes(&value) { Moved::Bounced } else { Moved::Keep })
        } else if SERVICE_COLUMNS.contains(&name.as_str()) {
            Some(Moved::Keep)
        } else {
            None
        };
        if let Some(said) = said {
            fields.remove(&key);
            // Leaving outweighs bouncing, and either outweighs "subscribed".
            moved = match (moved, said) {
                (Moved::Left, _) | (_, Moved::Left) => Moved::Left,
                (Moved::Bounced, _) | (_, Moved::Bounced) => Moved::Bounced,
                _ => Moved::Keep,
            };
        }
    }
    moved
}

/// A subscriber's record changed (tags, fields): sequences that start on a tag may
/// take them now. A no-op for someone not subscribed.
pub fn subscriber_changed(store: &Store, subscriber_id: i64) {
    if let Ok(Some(subscriber)) = store.subscriber(subscriber_id)
        && let Ok(Some(list)) = store.mailing_list(subscriber.list_id)
    {
        crate::outreach::on_subscriber(store, &list, &subscriber, None);
    }
}

/// A subscriber became subscribed: the list's series starts for them if
/// it is on and has emails. `false` means it did not start: off,
/// empty, or they have already gone through it.
pub fn start_series(store: &Store, list: &List, subscriber_id: i64) -> Result<bool> {
    // Becoming subscribed is also what sequences may start on.
    if let Ok(Some(subscriber)) = store.subscriber(subscriber_id) {
        crate::outreach::on_subscriber(store, list, &subscriber, None);
    }
    if !list.series {
        return Ok(false);
    }
    let Some(first) = store.series_steps(list.id)?.into_iter().next() else {
        return Ok(false);
    };
    store.start_series_run(subscriber_id, chrono::Utc::now().timestamp() + first.delay_hours * 3600)
}

/// A series email, ready to hand to the server.
pub struct SeriesLetter {
    pub subscriber_id: i64,
    /// How many series emails the subscriber got before this one.
    pub step_done: i64,
    pub list_id: i64,
    pub account_id: i64,
    pub delivery: Delivery,
    pub prepared: Prepared,
}

/// Collects series emails that are due. Anyone whose email cannot be
/// assembled is moved on right here: the series has ended, the email is not
/// written yet, the address is in the stop list.
///
/// The queue is processed per email, and each email has its own pace, the same
/// count as an issue. Someone who subscribed themselves gets their email at
/// once: in normal life the pace goes unnoticed. It shows when thousands of
/// addresses are imported at once with the "start series" box ticked: emails go
/// out bit by bit, not in a burst for which mail services cut the sender.
///
/// `clock_ms` is the pace clock; a separate value so tests can
/// move it.
pub fn series_collect(store: &Store, accounts: &[Account], runs: &mut HashMap<i64, Run>, clock_ms: i64) -> Result<Vec<SeriesLetter>> {
    let now = chrono::Utc::now().timestamp();
    let mut out = Vec::new();

    for list_id in store.series_lists()? {
        let Some(list) = store.mailing_list(list_id)? else { continue };
        let chain = store.series_steps(list.id)?;
        // They waited for an email no longer in the series: for them it has ended.
        for subscriber in store.series_due(list.id, chain.len() as i64, true, now, SERIES_BATCH)? {
            store.series_finish(subscriber.id)?;
        }
        let account = list.account_id.and_then(|id| accounts.iter().find(|account| account.id == id));

        for issue in &chain {
            let step_done = issue.step - 1;
            // The email is not written yet: the person may have added it and gone
            // off for the text. We wait rather than send an empty one or skip ahead.
            // The same when the list has nothing to send from.
            let (Some(account), false) = (account, issue.subject.trim().is_empty() || is_empty(issue)) else {
                // A write only when there is someone to move: an unfinished
                // email may sit in a series for weeks, and touching the database
                // on every pass for it is pointless.
                if !store.series_due(list.id, step_done, false, now, 1)?.is_empty() {
                    store.series_hold(list.id, step_done, now, now + SERIES_HOLD)?;
                }
                continue;
            };

            let room = runs.entry(issue.id).or_default().pace.take(issue.per_hour, clock_ms);
            if room == 0 {
                continue;
            }

            let mut draft: Option<Draft> = None;
            let mut used = 0;
            for subscriber in store.series_due(list.id, step_done, false, now, room)? {
                // Left the list: the series has ended for them. And the owner's
                // stop list covers everything they send: the series does not
                // go further to such an address either.
                if subscriber.status != "active" || store.suppressed(list.user_id, &subscriber.email)?.is_some() {
                    store.series_finish(subscriber.id)?;
                    continue;
                }

                let delivery = store.open_delivery(issue.id, &subscriber, account.id)?;
                // The email already went out: between handing it to the server
                // and the record the client managed to crash. We do not send it twice.
                if delivery.sent_at.is_some() || delivery.failed.is_some() {
                    series_next(store, &chain, subscriber.id, step_done, now)?;
                    continue;
                }

                let draft = match &mut draft {
                    Some(draft) => draft,
                    empty => {
                        let mut fresh = draft_of(issue, &list);
                        fresh.links = store.add_issue_links(issue.id, &fresh.links)?;
                        empty.insert(fresh)
                    }
                };
                let base = crate::links::base_for(store, &account.email);
                match prepare(issue, &list, account, draft, &subscriber, Some(&delivery.token), &base) {
                    Ok(prepared) => {
                        store.set_delivery_message(delivery.id, &prepared.message_id)?;
                        out.push(SeriesLetter {
                            subscriber_id: subscriber.id,
                            step_done,
                            list_id: list.id,
                            account_id: account.id,
                            delivery,
                            prepared,
                        });
                        used += 1;
                    }
                    Err(e) => {
                        store.delivery_failed(delivery.id, &format!("{e:#}"))?;
                        series_next(store, &chain, subscriber.id, step_done, now)?;
                    }
                }
            }
            // Taken by pace but not needed: back into the count. Most
            // often nobody is waiting for emails, and the count just sits at
            // its limit until the first subscriber.
            if used < room {
                runs.entry(issue.id).or_default().pace.give_back(room - used);
            }
        }
    }
    Ok(out)
}

/// The next email is done: the next one's due date counts from this minute.
fn series_next(store: &Store, chain: &[Issue], subscriber_id: i64, step_done: i64, now: i64) -> Result<()> {
    let next = chain.iter().find(|issue| issue.step == step_done + 2);
    store.series_advance(subscriber_id, step_done + 1, next.map(|issue| now + issue.delay_hours * 3600))
}

/// Records the server's answer for a series email and moves the subscriber on.
pub fn series_settle(store: &Store, letter: &SeriesLetter, handed: &Handed) -> Result<Settled> {
    let now = chrono::Utc::now().timestamp();
    let Some(list) = store.mailing_list(letter.list_id)? else {
        return Ok(Settled::Skipped);
    };
    let settled = settle(store, &list, &letter.delivery, handed)?;
    match settled {
        // Sent, or will never be sent: either way, move on.
        Settled::Sent | Settled::Lost => {
            series_next(store, &store.series_steps(list.id)?, letter.subscriber_id, letter.step_done, now)?;
        }
        // The address does not exist: the series ends.
        Settled::Bounced => store.series_finish(letter.subscriber_id)?,
        Settled::Later => store.series_postpone(letter.subscriber_id, now + SERIES_RETRY)?,
        Settled::Skipped => {}
    }
    Ok(settled)
}

/// Processes the server's answers for a batch of series emails: moves
/// subscribers and checks whether the series should stop. The brakes are the
/// same as an issue's: the server refuses email after email, or emails bounce
/// and get complaints. Returns how many emails went out and the series that stopped on their own.
pub fn series_settle_batch(
    store: &Store,
    runs: &mut HashMap<i64, Run>,
    letters: &[&SeriesLetter],
    handed: &[Handed],
) -> Result<(usize, Vec<Halted>)> {
    let mut sent = 0usize;
    let mut halted = Vec::new();
    let mut last_refusal = String::new();
    let mut steps: Vec<i64> = Vec::new();

    for (letter, outcome) in letters.iter().zip(handed) {
        let issue_id = letter.delivery.issue_id;
        if !steps.contains(&issue_id) {
            steps.push(issue_id);
        }
        let run = runs.entry(issue_id).or_default();
        match series_settle(store, letter, outcome)? {
            Settled::Sent => {
                sent += 1;
                run.refused = 0;
            }
            Settled::Later | Settled::Lost => {
                run.refused += 1;
                if let Handed::Refused { code, status, said } = outcome {
                    last_refusal = format!("{code} {status} {said}").split_whitespace().collect::<Vec<_>>().join(" ");
                }
            }
            // A refusal about the recipient is not trouble with the server.
            Settled::Bounced | Settled::Skipped => {}
        }
    }

    for issue_id in steps {
        let Some(issue) = store.issue(issue_id)? else { continue };
        let Some(list) = store.mailing_list(issue.list_id)? else { continue };
        let refused = runs.get(&issue_id).map_or(0, |run| run.refused);
        let stopped = if refused >= REFUSED_IN_A_ROW {
            let said: String = last_refusal.chars().take(200).collect();
            halt_series(store, &issue, &list, &format!("server:{said}"))?
        } else {
            check_series_trouble(store, &issue)?
        };
        if let Some(stopped) = stopped {
            // A stopped series starts its refusal count over.
            if let Some(run) = runs.get_mut(&issue_id) {
                run.refused = 0;
            }
            halted.push(stopped);
        }
    }
    Ok((sent, halted))
}

/// A series pass: everyone who is due gets their next email.
/// Returns how many emails went out and the series that stopped on their own.
pub async fn series_pass(store: &Store, key: &MasterKey, runs: &mut HashMap<i64, Run>) -> Result<(usize, Vec<Halted>)> {
    let now = chrono::Utc::now().timestamp();
    let (mut sent, mut halted) = (0usize, Vec::new());
    // The usual state is no series at all: one short query.
    if store.series_lists()?.is_empty() {
        return Ok((sent, halted));
    }
    let accounts = store.all_accounts()?;
    let letters = series_collect(store, &accounts, runs, chrono::Utc::now().timestamp_millis())?;

    let mut boxes: Vec<i64> = Vec::new();
    for letter in &letters {
        if !boxes.contains(&letter.account_id) {
            boxes.push(letter.account_id);
        }
    }
    for account_id in boxes {
        let Some(account) = accounts.iter().find(|account| account.id == account_id) else { continue };
        let group: Vec<&SeriesLetter> = letters.iter().filter(|letter| letter.account_id == account_id).collect();
        // Hosting mode: a customer's mailbox that used up its day sends the series
        // tomorrow.
        if !crate::hosting::may_send(store, account_id) {
            for letter in &group {
                store.series_postpone(letter.subscriber_id, crate::hosting::tomorrow())?;
                runs.entry(letter.delivery.issue_id).or_default().pace.give_back(1);
            }
            continue;
        }
        let prepared: Vec<&Prepared> = group.iter().map(|letter| &letter.prepared).collect();

        let delivered = match crate::mailops::smtp_config(store, key, account) {
            Ok(config) => crate::smtp::send_series(&config, &account.email, &prepared).await,
            Err(e) => Err(e),
        };
        match delivered {
            Ok(handed) => {
                crate::hosting::spent(store, account_id, handed.iter().filter(|h| matches!(h, Handed::Accepted)).count());
                let (gone, stopped) = series_settle_batch(store, runs, &group, &handed)?;
                sent += gone;
                halted.extend(stopped);
            }
            // The server was not reached: emails are untouched. Subscribers wait
            // and try later, not on every pass: knocking on a server that is
            // down every three seconds is pointless.
            Err(e) => {
                tracing::warn!("newsletters: series emails not sent, SMTP server {} unreachable: {e:#}", account.smtp_host);
                for letter in &group {
                    store.series_postpone(letter.subscriber_id, now + SERIES_RETRY)?;
                    runs.entry(letter.delivery.issue_id).or_default().pace.give_back(1);
                }
            }
        }
    }
    Ok((sent, halted))
}

// ── What came back ──────────────────────────────────────────────────────

/// Tells the list owner's webhooks what happened to a subscriber. The
/// subscriber is read again: the event carries the state they ended up in.
pub fn tell_hooks(store: &Store, subscriber_id: i64, event: &str) {
    let Ok(Some(person)) = store.subscriber(subscriber_id) else { return };
    let Ok(Some(list)) = store.mailing_list(person.list_id) else { return };
    crate::hooks::subscriber(store, &list, &person, event);
}

/// What a bounce meant for the newsletter.
#[derive(Debug)]
pub enum Returned {
    /// Not our email.
    NotOurs,
    /// Ours, but there is nothing to count: a deferral or a repeat already counted.
    Known,
    /// Counted; if an issue stopped because of it, here it is.
    Counted(Option<Halted>),
}

/// The newsletter email a bounce or complaint is about.
fn delivery_of(store: &Store, account_id: i64, original_id: Option<&String>, recipients: &[String]) -> Result<Option<Delivery>> {
    if let Some(id) = original_id {
        if let Some(found) = store.delivery_by_message(std::slice::from_ref(id))? {
            return Ok(Some(found));
        }
    }
    let month_ago = chrono::Utc::now().timestamp() - 30 * 86400;
    for address in recipients {
        if let Some(found) = store.last_delivery_to(account_id, address, month_ago)? {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

/// A bounce on a newsletter email.
pub fn on_bounce(store: &Store, account_id: i64, bounce: &bounce::Bounce) -> Result<Returned> {
    let Some(delivery) = delivery_of(store, account_id, bounce.original_id.as_ref(), &bounce.recipients)? else {
        // Not a newsletter email: possibly an email a site sent with a key.
        return on_site_bounce(store, account_id, bounce);
    };
    if bounce.fate == Fate::Delayed || !store.delivery_bounced(delivery.id, bounce.fate.as_str())? {
        return Ok(Returned::Known);
    }

    let detail = [bounce.status.as_str(), bounce.reason.as_str()]
        .iter()
        .filter(|part| !part.is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join(" · ");

    match bounce.fate {
        // The address does not exist: the subscriber is out, and the address goes
        // into the owner's stop list: no other list or campaign will write to it again.
        Fate::Hard => {
            store.subscriber_bounced(delivery.subscriber_id)?;
            if let Some(list) = store.subscriber(delivery.subscriber_id)?.and_then(|s| store.mailing_list(s.list_id).ok().flatten()) {
                store.suppress(list.user_id, &delivery.to_addr, "bounced", &detail)?;
            }
            tell_hooks(store, delivery.subscriber_id, "subscriber.bounced");
        }
        // The mailbox is full, the other side's server is down: once is no reason,
        // several times in a row and the address is unusable.
        Fate::Soft => {
            if store.bump_soft_bounce(delivery.subscriber_id)? >= SOFT_LIMIT {
                store.subscriber_bounced(delivery.subscriber_id)?;
                tell_hooks(store, delivery.subscriber_id, "subscriber.bounced");
            }
        }
        // "You look like spam" is about us, not about the address.
        Fate::Blocked | Fate::Delayed => {}
    }

    tracing::info!("newsletters: bounce from {} ({})", delivery.to_addr, bounce.fate.as_str());
    Ok(Returned::Counted(check_trouble(store, delivery.issue_id)?))
}

/// A bounce on an email a site sent with a key. If the address does not exist,
/// it goes into the key owner's stop list, and the site is not allowed to write
/// to it again: emails to nowhere hurt the reputation of that same domain.
fn on_site_bounce(store: &Store, account_id: i64, bounce: &bounce::Bounce) -> Result<Returned> {
    let mut send = match &bounce.original_id {
        Some(id) => store.api_send_by_message(id)?,
        None => None,
    };
    if send.is_none() {
        let month_ago = chrono::Utc::now().timestamp() - 30 * 86400;
        for address in &bounce.recipients {
            send = store.last_api_send_to(account_id, address, month_ago)?;
            if send.is_some() {
                break;
            }
        }
    }
    let Some(send) = send else {
        return Ok(Returned::NotOurs);
    };
    if bounce.fate == Fate::Delayed || !store.api_send_bounced(send.id, bounce.fate.as_str())? {
        return Ok(Returned::Known);
    }
    let detail = [bounce.status.as_str(), bounce.reason.as_str()].iter().filter(|part| !part.is_empty()).copied().collect::<Vec<_>>().join(" · ");
    if bounce.fate == Fate::Hard {
        store.suppress(send.user_id, &send.to_addr, "bounced", &detail)?;
    }
    // To the site: what happened to its email; the bounce kind as the first
    // word, then what the other side's server said.
    crate::hooks::email(store, &send, "email.bounced", format!("{} {detail}", bounce.fate.as_str()).trim());
    tracing::info!("website mail: bounce from {} ({})", send.to_addr, bounce.fate.as_str());
    Ok(Returned::Counted(None))
}

/// A complaint on a newsletter email. We never write to the complainer again,
/// from anywhere: the address goes into the owner's stop list.
pub fn on_complaint(store: &Store, account_id: i64, complaint: &bounce::Complaint) -> Result<Returned> {
    let by_token = match &complaint.token {
        Some(token) => store.delivery_by_token(token)?,
        None => None,
    };
    let delivery = match by_token {
        Some(found) => Some(found),
        None => delivery_of(store, account_id, complaint.original_id.as_ref(), &complaint.recipients)?,
    };
    let Some(delivery) = delivery else {
        return Ok(Returned::NotOurs);
    };
    if !store.delivery_complained(delivery.id)? {
        return Ok(Returned::Known);
    }
    if let Some(list) = store.subscriber(delivery.subscriber_id)?.and_then(|s| store.mailing_list(s.list_id).ok().flatten()) {
        store.suppress(list.user_id, &delivery.to_addr, "complained", &list.name)?;
    }
    tell_hooks(store, delivery.subscriber_id, "subscriber.complained");
    tracing::warn!("newsletters: complaint from {}", delivery.to_addr);
    Ok(Returned::Counted(check_trouble(store, delivery.issue_id)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn look() -> Look {
        Look {
            accent: "#0a7d32".into(),
            logo_url: String::new(),
            name: "Fornax news".into(),
            footer: "Fornax Ltd, 1 Main Street, Springfield\nYou subscribed at [fornax.test](https://fornax.test)".into(),
            unsubscribe_word: "Unsubscribe".into(),
            service: false,
        }
    }

    fn sample() -> Vec<Block> {
        vec![
            Block::Heading { text: "Fresh report <VIN>".into() },
            Block::Text { text: "Hi, {{name|friend}}!\n\nWe have **updated** the report, *details* [on the site](https://fornax.test/news?a=1&b=2).\n\n- one\n- two".into() },
            Block::Image { url: "https://fornax.test/pic.png".into(), alt: "Chart of \"prices\"".into(), link: "https://fornax.test/chart".into() },
            Block::Button { text: "Open report".into(), url: "https://fornax.test/report".into() },
            Block::Divider,
        ]
    }

    #[test]
    fn email_is_laid_out_from_blocks_and_runs_nothing() {
        let html = render_html("Subject <b>", "The short version", &sample(), &look());

        // The person's words are neutralised: a tag in the heading stays text.
        assert!(html.contains("Fresh report &lt;VIN&gt;"), "{html}");
        assert!(html.contains("<title>Subject &lt;b&gt;</title>"));
        // Inline markup (bold, italic, link) turns into tags.
        assert!(html.contains("<strong>updated</strong>") && html.contains("<em>details</em>"));
        assert!(html.contains("<a href=\"https://fornax.test/news?a=1&amp;b=2\" style=\"color:#0a7d32"), "{html}");
        // Paragraphs and a list.
        assert!(html.contains("<li style=\"margin:0 0 4px 0;\">one</li>") && html.contains("<li style=\"margin:0 0 4px 0;\">two</li>"));
        // An image with a link and a caption; quotes in the caption do not break the markup.
        assert!(html.contains("<a href=\"https://fornax.test/chart\"><img src=\"https://fornax.test/pic.png\" alt=\"Chart of &quot;prices&quot;\""));
        // A button in the list's color.
        assert!(html.contains("bgcolor=\"#0a7d32\"") && html.contains(">Open report</a>"));
        // The footer and the mandatory unsubscribe line, with a place for the link.
        assert!(html.contains("Fornax Ltd, 1 Main Street") && html.contains("<a href=\"{{unsubscribe}}\""));
        assert!(html.contains(">Unsubscribe</a>"));
        assert!(html.contains("The short version"));
        // A variable in the text survives until filling in.
        assert!(html.contains("Hi, {{name|friend}}!"));
    }

    #[test]
    fn quote_columns_card_and_social_are_laid_out_safely() {
        let blocks = vec![
            Block::Quote { text: "Saved us <two> days".into(), by: "Olga, **Fornax**".into() },
            Block::Columns { left: "Left side".into(), right: "- one\n- two".into() },
            Block::Card { url: "https://fornax.test/p.png".into(), title: "New report".into(), text: "What changed".into(), link: "https://fornax.test/r".into() },
            Block::Card { url: "javascript:x".into(), title: "No picture".into(), text: String::new(), link: "javascript:y".into() },
            Block::Social { text: "X https://x.com/fornax\nhttps://www.instagram.com/fornax/\nBad javascript:alert(1)\n{{unsubscribe}}".into() },
            Block::Quote { text: "  ".into(), by: "nobody".into() },
        ];
        let html = render_html("S", "", &blocks, &look());
        // A quote: escaped words, the line in the list's color, whose words under it.
        assert!(html.contains("Saved us &lt;two&gt; days") && html.contains("border-left:3px solid #0a7d32"), "{html}");
        assert!(html.contains("Olga, <strong>Fornax</strong>"));
        // Columns stack by themselves: inline blocks of a fixed maximum width.
        assert_eq!(html.matches("display:inline-block;width:100%;max-width:268px").count(), 2);
        assert!(html.contains("<li style=\"margin:0 0 4px 0;\">two</li>"));
        // A card: the picture and the title lead to the link; a bad picture and link are dropped.
        assert!(html.contains("<a href=\"https://fornax.test/r\"><img src=\"https://fornax.test/p.png\""));
        assert!(html.contains(">New report</a></h3>") && html.contains(">No picture</h3>"));
        assert!(!html.contains("javascript:"), "{html}");
        // Social: a named place, a bare address named by its host, nothing else.
        assert!(html.contains(">X</a>") && html.contains(">instagram.com</a>") && !html.contains(">Bad</a>"));
        assert!(!html.contains("nobody"), "an empty quote is not drawn");

        let text = render_text(&blocks, &look());
        assert!(text.contains("> Saved us <two> days\n  Olga, Fornax"), "{text}");
        assert!(text.contains("New report\nWhat changed\nhttps://fornax.test/r"));
        assert!(text.contains("X: https://x.com/fornax\ninstagram.com: https://www.instagram.com/fornax/"));
    }

    #[test]
    fn every_ready_layout_has_its_words_in_every_language_and_no_made_up_links() {
        for (locale, _) in crate::i18n::available() {
            let dict = crate::i18n::dictionary(locale);
            for name in STARTERS {
                assert!(dict.get(&format!("mailing_tpl_{name}")).is_some_and(|w| !w.is_empty()), "{locale}: mailing_tpl_{name}");
                let blocks = starter(name).unwrap();
                let words = serde_json::to_string(&blocks).unwrap();
                for key in words.split('"').filter(|part| part.starts_with("tpl_")) {
                    panic!("{locale}: {name} has an unfilled word {key}");
                }
                for block in &blocks {
                    match block {
                        Block::Button { url, .. } | Block::Image { url, .. } => assert!(url.is_empty(), "{name}: no made-up address"),
                        Block::Card { url, link, .. } => assert!(url.is_empty() && link.is_empty()),
                        _ => {}
                    }
                }
            }
            // The keys themselves, in this language: an empty word would leave a hole in the layout.
            for name in STARTERS {
                let keys: Vec<String> = dict.keys().filter(|k| k.starts_with(&format!("tpl_{name}_"))).cloned().collect();
                assert!(keys.len() >= 3, "{locale}: {name} has words");
                assert!(keys.iter().all(|k| !dict[k].trim().is_empty()), "{locale}: {name}");
            }
        }
        assert!(starter("nothing").is_none());
    }

    #[test]
    fn bad_blocks_do_not_get_into_the_email() {
        let blocks = vec![
            Block::Image { url: "javascript:alert(1)".into(), alt: "x".into(), link: String::new() },
            Block::Button { text: "Press me".into(), url: "javascript:alert(1)".into() },
            Block::Button { text: "  ".into(), url: "https://fornax.test".into() },
            Block::Heading { text: "   ".into() },
            Block::Text { text: "[link](javascript:alert(1)) and [honest](https://fornax.test)".into() },
        ];
        let html = render_html("Subject", "", &blocks, &Look::default());
        assert!(!html.contains("href=\"javascript:") && !html.contains("src=\"javascript:"), "{html}");
        assert!(!html.contains("<h2") && !html.contains("<img") && !html.contains("Press me"));
        // A bad link stays what the person typed: text.
        assert!(html.contains("[link](javascript:alert(1))"), "{html}");
        assert!(html.contains("<a href=\"https://fornax.test\""));
        // A color from the settings: only a color.
        let odd = Look { accent: "red;background:url(x)".into(), ..Default::default() };
        let html = render_html("Subject", "", &[Block::Button { text: "Ok".into(), url: "https://fornax.test".into() }], &odd);
        assert!(html.contains("bgcolor=\"#111111\"") && !html.contains("url(x)"));
    }

    #[test]
    fn text_version_carries_the_same_words_and_links() {
        let text = render_text(&sample(), &look());
        assert!(text.starts_with("Fresh report <VIN>\n=================="), "{text}");
        assert!(text.contains("We have updated the report, details on the site (https://fornax.test/news?a=1&b=2)."), "{text}");
        assert!(text.contains("- one\n- two"));
        assert!(text.contains("[Chart of \"prices\"] https://fornax.test/chart"));
        assert!(text.contains("Open report: https://fornax.test/report"));
        assert!(text.contains("You subscribed at fornax.test (https://fornax.test)\nUnsubscribe: {{unsubscribe}}"), "{text}");
    }

    #[test]
    fn variables_fill_in_per_person() {
        let fields: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(r#"{"City": "Springfield", "discount": 15}"#).unwrap();
        let olga = Reader { email: "olga@partner.test", name: "Olga <Smith>", fields: &fields, unsubscribe: "https://m.test/u/abc" };

        let html = personalize("Hi, {{name|friend}} from {{city}}! Discount {{DISCOUNT}}%. <a href=\"{{отписка}}\">x</a> {{no such thing|n/a}} {{empty}}", &olga, escape);
        assert_eq!(html, "Hi, Olga &lt;Smith&gt; from Springfield! Discount 15%. <a href=\"https://m.test/u/abc\">x</a> n/a ");

        // In text the value goes as is.
        let text = personalize("{{first_name}}, your address is {{email}}", &olga, as_is);
        assert_eq!(text, "Olga, your address is olga@partner.test");

        // No name: the fallback word; no fallback: empty, not a failure. Russian aliases work the same.
        let empty = serde_json::Map::new();
        let nobody = Reader { email: "x@y.test", name: "", fields: &empty, unsubscribe: "" };
        assert_eq!(personalize("Hi, {{имя|friend}}! {{name}}", &nobody, escape), "Hi, friend! ");
        // Unclosed braces are just text.
        assert_eq!(personalize("price {{ and that is all", &nobody, escape), "price {{ and that is all");
    }

    #[test]
    fn links_are_counted_by_number_and_unsubscribe_and_mail_are_left_alone() {
        let html = render_html("Subject", "", &sample(), &look());
        let links = links_in(&html);
        assert_eq!(
            links,
            vec![
                "https://fornax.test/news?a=1&b=2".to_string(),
                "https://fornax.test/chart".to_string(),
                "https://fornax.test/report".to_string(),
                "https://fornax.test".to_string(),
            ]
        );

        let counted = count_clicks(&html, &links, "https://m.test", "tok123");
        assert!(counted.contains("href=\"https://m.test/t/c/tok123/0\"") && counted.contains("href=\"https://m.test/t/c/tok123/2\""));
        assert!(!counted.contains("href=\"https://fornax.test/report\""));
        // The unsubscribe link's place stays the unsubscribe link's place.
        assert!(counted.contains("href=\"{{unsubscribe}}\""));
        // A foreign link, not from the list, stays as it was; so does mail.
        let other = count_clicks("<a href='mailto:a@b.test'>m</a> <a href=\"https://else.test\">e</a>", &links, "https://m.test", "t");
        assert_eq!(other, "<a href='mailto:a@b.test'>m</a> <a href=\"https://else.test\">e</a>");

        // Linked stylesheets, `<abbr>` and other things with `href` or starting with "a" are not links.
        let page = "<link rel=\"stylesheet\" href=\"https://fornax.test\"><abbr href=\"https://fornax.test\">x</abbr>\
                    <A\n  class=\"b\" HREF=\"https://fornax.test\">site</A><a name=\"top\">anchor</a>";
        assert_eq!(links_in(page), vec!["https://fornax.test".to_string()]);
        assert_eq!(
            count_clicks(page, &links, "https://m.test", "t"),
            "<link rel=\"stylesheet\" href=\"https://fornax.test\"><abbr href=\"https://fornax.test\">x</abbr>\
             <A\n  class=\"b\" HREF=\"https://m.test/t/c/t/3\">site</A><a name=\"top\">anchor</a>"
        );
        assert!(count_opens("<HTML><BODY><p>x</p></BODY></HTML>", "https://m.test", "t").ends_with("border:0;\"></BODY></HTML>"));

        let opened = count_opens("<html><body><p>x</p></body></html>", "https://m.test", "tok123");
        assert!(opened.ends_with("<img src=\"https://m.test/t/o/tok123.gif\" alt=\"\" width=\"1\" height=\"1\" style=\"display:block;width:1px;height:1px;border:0;\"></body></html>"));
        assert!(count_opens("<p>x</p>", "https://m.test", "t").starts_with("<p>x</p><img "));
    }

    #[test]
    fn own_markup_gets_an_unsubscribe_line_if_it_has_none() {
        let with = "<html><body><a href=\"{{unsubscribe}}\">out</a></body></html>";
        assert_eq!(own_html(with, &look()), with);
        let without = own_html("<html><body><p>Hello</p></body></html>", &look());
        assert!(without.contains("<a href=\"{{unsubscribe}}\"") && without.contains(">Unsubscribe</a></p></body></html>"), "{without}");
        assert!(own_html("<p>Hello</p>", &look()).starts_with("<p>Hello</p><p style="));
    }

    #[test]
    fn tags_and_segment_are_read_from_the_record() {
        assert_eq!(tags_of(" Client, #WHOLESALE;client  new "), vec!["client", "wholesale", "new"]);
        assert_eq!(tags_stored(&tags_of("client wholesale")), " client wholesale ");
        assert_eq!(tags_stored(&[]), " ");
        assert_eq!(Segment::parse("{\"tags\":[\"wholesale\"],\"active_days\":90}"), Segment { tags: vec!["wholesale".into()], active_days: 90, quiet_days: 0 });
        // A broken record means "everyone", not a failure.
        assert_eq!(Segment::parse("garbage"), Segment::default());
        assert_eq!(blocks_of("garbage"), Vec::<Block>::new());
        let stored = serde_json::to_string(&sample()).unwrap();
        assert_eq!(blocks_of(&stored), sample());
    }

    // ── Email, pace, sending ────────────────────────────────────────────

    use crate::store::mailing::{Imported, IssueEdit, ListEdit, NewSubscriber};
    use crate::store::models::{Role, Security};
    use crate::store::users::NewAccount;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";
    /// The client's shared address: links go through it until there is an own one.
    const MAIN: &str = "https://mailrust.com";

    /// An in-memory stand: a person, a mailbox and a list that can be sent to.
    struct Stand {
        store: Store,
        user: i64,
        account: Account,
        list: List,
    }

    fn stand() -> Stand {
        let store = Store::open_in_memory().unwrap();
        let user = store.create_user("derek", "long-enough-pass", Role::Admin).unwrap();
        let id = store
            .create_account(
                &MasterKey::for_tests(),
                &NewAccount {
                    user_id: user,
                    label: "Fornax".into(),
                    email: "news@fornax.test".into(),
                    color: "#000000".into(),
                    imap_host: "127.0.0.1".into(),
                    imap_port: 993,
                    imap_security: Security::Tls,
                    imap_user: "news@fornax.test".into(),
                    imap_password: "p".into(),
                    smtp_host: "127.0.0.1".into(),
                    smtp_port: 465,
                    smtp_security: Security::Tls,
                    smtp_user: "news@fornax.test".into(),
                    smtp_password: "p".into(),
                    imap_trust: None,
                    smtp_trust: None,
                },
            )
            .unwrap();
        let account = store.all_accounts().unwrap().into_iter().find(|a| a.id == id).unwrap();
        let list_id = store.create_list(user, "Fornax news", Some(id), "en").unwrap();
        store
            .update_list(
                user,
                list_id,
                &ListEdit {
                    name: "Fornax news".into(),
                    account_id: Some(id),
                    footer: "Fornax Ltd, Springfield".into(),
                    reply_to: "hello@fornax.test".into(),
                    confirm: true,
                    lang: "en".into(),
                    open: true,
                    ..Default::default()
                },
            )
            .unwrap();
        let list = store.mailing_list(list_id).unwrap().unwrap();
        Stand { store, user, account, list }
    }

    impl Stand {
        fn person(&self, email: &str, name: &str) -> Subscriber {
            let new = NewSubscriber { email: email.into(), name: name.into(), ..Default::default() };
            match self.store.import_subscriber(&self.list, &new, "import").unwrap() {
                Imported::New(id) => self.store.subscriber(id).unwrap().unwrap(),
                other => panic!("not imported: {other:?}"),
            }
        }

        /// An issue from blocks that is already going out.
        fn issue(&self, subject: &str, blocks: &[Block]) -> Issue {
            let id = self.store.create_issue(self.list.id).unwrap();
            let edit = IssueEdit {
                subject: subject.into(),
                blocks: serde_json::to_string(blocks).unwrap(),
                mode: "blocks".into(),
                segment: "{}".into(),
                per_hour: 3600,
                track_opens: true,
                track_clicks: true,
                ..Default::default()
            };
            self.store.save_issue(id, &edit).unwrap();
            self.store.schedule_issue(id, None).unwrap();
            let issue = self.store.issue(id).unwrap().unwrap();
            let draft = draft_of(&issue, &self.list);
            let total = self.store.audience(self.list.id, &issue.segment()).unwrap();
            assert!(self.store.start_issue(id, chrono::Utc::now().timestamp() + 1, total, &draft.links).unwrap());
            self.store.issue(id).unwrap().unwrap()
        }

        fn status(&self, subscriber: &Subscriber) -> String {
            self.store.subscriber(subscriber.id).unwrap().unwrap().status
        }
    }

    fn letter_blocks() -> Vec<Block> {
        vec![
            Block::Heading { text: "Hi, {{name|friend}}!".into() },
            Block::Text { text: "Your [report](https://fornax.test/r?u={{email}}&n={{name}}) is ready. Also the [site](https://fornax.test).".into() },
            Block::Button { text: "Open".into(), url: "https://fornax.test/open".into() },
        ]
    }

    #[test]
    fn subscriber_email_carries_their_name_counters_and_unsubscribe() {
        let stand = stand();
        let olga = stand.person("olga@partner.test", "Olga <V>");
        let issue = stand.issue("{{name|Friend}}, news", &letter_blocks());
        let mut draft = draft_of(&issue, &stand.list);
        draft.links = stand.store.issue_links(issue.id).unwrap();
        // A link with a variable is counted under its own number, as written.
        assert_eq!(
            draft.links,
            vec!["https://fornax.test/r?u={{email}}&n={{name}}".to_string(), "https://fornax.test".to_string(), "https://fornax.test/open".to_string()]
        );

        let letter = letter_for(&issue, &draft, &olga, Some(TOKEN), MAIN);
        assert_eq!(letter.subject, "Olga <V>, news");
        // In the markup text the name is neutralised.
        assert!(letter.html.contains("Hi, Olga &lt;V&gt;!"), "{}", letter.html);
        // All three links go through the counter, under their own numbers.
        for n in 0..3 {
            assert!(letter.html.contains(&format!("href=\"https://mailrust.com/t/c/{TOKEN}/{n}\"")), "no link {n}: {}", letter.html);
        }
        assert!(!letter.html.contains("href=\"https://fornax.test"));
        // The unsubscribe is its own, the open counter is at the very end.
        assert!(letter.html.contains(&format!("href=\"https://mailrust.com/u/{TOKEN}\"")));
        assert!(letter.html.contains(&format!("src=\"https://mailrust.com/t/o/{TOKEN}.gif\"")));
        assert!(!letter.html.contains("{{"), "placeholders left in the email: {}", letter.html);
        // The text version: the same words, links as is.
        assert!(letter.text.contains("Hi, Olga <V>!") && letter.text.contains(&format!("Unsubscribe: https://mailrust.com/u/{TOKEN}")), "{}", letter.text);

        // A click: variables go into the address here, and encoded, not as is.
        let delivery = stand.store.open_delivery(issue.id, &olga, stand.account.id).unwrap();
        let target = click(&stand.store, &delivery.token, 0).unwrap().unwrap();
        assert_eq!(target, "https://fornax.test/r?u=olga%40partner.test&n=Olga%20%3CV%3E");
        assert_eq!(click(&stand.store, &delivery.token, 7).unwrap(), None);

        // A test email to yourself: no counters and no one else's unsubscribe.
        let test = letter_for(&issue, &draft, &olga, None, MAIN);
        assert!(!test.html.contains("/t/c/") && !test.html.contains("/t/o/"));
        assert!(test.html.contains("href=\"https://fornax.test/r?u=olga%40partner.test&amp;n=Olga%20%3CV%3E\""), "{}", test.html);
        assert!(test.html.contains("href=\"https://mailrust.com/u/test\""));

        // No name: the fallback word, and the subject does not start with a comma.
        let nobody = stand.person("x@site.test", "");
        let plain = letter_for(&issue, &draft, &nobody, None, MAIN);
        assert_eq!(plain.subject, "Friend, news");
        assert!(plain.html.contains("Hi, friend!"));
    }

    #[test]
    fn with_own_link_address_the_issue_goes_through_it() {
        const OWN: &str = "https://link.fornax.test";
        let stand = stand();
        let olga = stand.person("olga@partner.test", "Olga");
        let mut blocks = letter_blocks();
        // The issue image lives on the client and is written with its address.
        blocks.push(Block::Image { url: format!("{MAIN}/m/0123456789abcdef.png"), alt: "Diagram".into(), link: String::new() });
        let issue = stand.issue("News", &blocks);
        let mut draft = draft_of(&issue, &stand.list);
        draft.links = stand.store.issue_links(issue.id).unwrap();

        let letter = letter_for(&issue, &draft, &olga, Some(TOKEN), OWN);
        for n in 0..3 {
            assert!(letter.html.contains(&format!("href=\"{OWN}/t/c/{TOKEN}/{n}\"")), "no link {n}: {}", letter.html);
        }
        assert!(letter.html.contains(&format!("href=\"{OWN}/u/{TOKEN}\"")) && letter.html.contains(&format!("src=\"{OWN}/t/o/{TOKEN}.gif\"")), "{}", letter.html);
        assert!(letter.html.contains(&format!("src=\"{OWN}/m/0123456789abcdef.png\"")), "the image stayed on the shared address: {}", letter.html);
        assert!(letter.text.contains(&format!("Unsubscribe: {OWN}/u/{TOKEN}")), "{}", letter.text);
        assert!(!letter.html.contains("mailrust.com") && !letter.text.contains("mailrust.com"), "the shared address stayed in the email");

        // The unsubscribe header uses the same address; so does the confirmation email.
        let prepared = prepare(&issue, &stand.list, &stand.account, &draft, &olga, Some(TOKEN), OWN).unwrap();
        let raw = String::from_utf8_lossy(&prepared.raw).into_owned();
        assert!(raw.contains(&format!("List-Unsubscribe: <{OWN}/u/{TOKEN}>")), "{raw}");
        let confirm = confirmation(&stand.list, &stand.account, &olga, OWN).unwrap();
        let parsed = mail_parser::MessageParser::default().parse(&confirm.raw[..]).unwrap();
        let html = parsed.body_html(0).unwrap().into_owned();
        assert!(html.contains(&format!("{OWN}/s/c/{}", olga.token)) && !html.contains("mailrust.com"), "{html}");

        // With the shared address the image stays where it was.
        let plain = letter_for(&issue, &draft, &olga, Some(TOKEN), MAIN);
        assert!(plain.html.contains(&format!("src=\"{MAIN}/m/0123456789abcdef.png\"")));
    }

    #[test]
    fn email_goes_out_with_newsletter_headers() {
        let stand = stand();
        let olga = stand.person("olga@partner.test", "Olga");
        let issue = stand.issue("News", &letter_blocks());
        let draft = draft_of(&issue, &stand.list);

        let prepared = prepare(&issue, &stand.list, &stand.account, &draft, &olga, Some(TOKEN), MAIN).unwrap();
        let raw = String::from_utf8_lossy(&prepared.raw).into_owned();
        assert_eq!(prepared.recipients, vec!["olga@partner.test".to_string()]);
        for line in [
            format!("List-Unsubscribe: <https://mailrust.com/u/{TOKEN}>"),
            "List-Unsubscribe-Post: List-Unsubscribe=One-Click".to_string(),
            format!("X-Mailrust-Id: {TOKEN}"),
            format!("List-Id: <{}.fornax.test>", stand.list.key),
            "Precedence: bulk".to_string(),
            "Reply-To: <hello@fornax.test>".to_string(),
        ] {
            assert!(raw.contains(&line), "no header '{line}':\n{raw}");
        }
        assert!(raw.contains(&format!("Feedback-ID: {}:{}:news:", issue.id, stand.list.id)));
        // The email comes in two forms: text and markup.
        assert!(raw.contains("text/plain") && raw.contains("text/html"));

        // A test email to yourself carries no unsubscribe headers: there is nobody to unsubscribe.
        let test = prepare(&issue, &stand.list, &stand.account, &draft, &olga, None, MAIN).unwrap();
        let raw = String::from_utf8_lossy(&test.raw).into_owned();
        assert!(!raw.contains("List-Unsubscribe") && !raw.contains("X-Mailrust-Id"));
    }

    #[test]
    fn own_markup_goes_as_is_with_a_text_version() {
        let stand = stand();
        let olga = stand.person("olga@partner.test", "Olga");
        let id = stand.store.create_issue(stand.list.id).unwrap();
        let html = "<html><head><style>p{color:red}</style><title>t</title></head><body>\n<!-- header -->\n<h1>Hi,&nbsp;{{name}}</h1>\n\
                    <p>Read the <a href=\"https://fornax.test/n?id=5\">news</a><br>and write back.</p><ul><li>one</li><li>two</li></ul>\n\
                    <img src=\"https://fornax.test/p.png\" alt=\"Chart\"></body></html>";
        stand
            .store
            .save_issue(id, &IssueEdit { subject: "Subject".into(), html: html.into(), mode: "html".into(), per_hour: 60, track_clicks: true, ..Default::default() })
            .unwrap();
        let issue = stand.store.issue(id).unwrap().unwrap();
        assert!(issue.own_markup() && !is_empty(&issue));

        let draft = draft_of(&issue, &stand.list);
        assert_eq!(draft.links, vec!["https://fornax.test/n?id=5".to_string()]);
        // The markup had no unsubscribe line: it is appended.
        assert!(draft.html.contains("<a href=\"{{unsubscribe}}\"") && draft.html.contains(">Unsubscribe</a>"));
        // The text: without styles, the page title and comments; the link as an address.
        assert_eq!(
            draft.text,
            "Hi, {{name}}\n\nRead the news (https://fornax.test/n?id=5)\nand write back.\n\n- one\n- two\n\n[Chart]\n\n--\nUnsubscribe: {{unsubscribe}}"
        );
        let letter = letter_for(&issue, &draft, &olga, Some(TOKEN), MAIN);
        assert!(letter.html.contains("<h1>Hi,&nbsp;Olga</h1>") && letter.html.contains(&format!("/t/c/{TOKEN}/0")));
        // An email image is not a link: the counter does not touch its address.
        assert!(letter.html.contains("src=\"https://fornax.test/p.png\""));

        // The build mode is the chosen one: blocks stay with the issue but do not go out.
        let mut blocks = issue.clone();
        blocks.mode = "blocks".into();
        assert!(is_empty(&blocks), "no blocks: the email is empty, even though markup is there");
    }

    #[test]
    fn filling_in_an_address_and_markup_text_differs() {
        let fields: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(r#"{"page": "https://fornax.test/x?a=1&b=2", "code": "A B/1", "evil": "javascript:alert(1)"}"#).unwrap();
        let reader = Reader { email: "o'k@p.test", name: "\"Ollie\" & Co", fields: &fields, unsubscribe: "https://m.test/u/abc" };

        let html = personalize_html(
            "<p>{{name}}</p><a href=\"{{page}}\">1</a><a href='https://s.test/?c={{code}}&amp;e={{email}}'>2</a>\
             <a href=\"{{evil}}\">3</a><a href=\"{{unsubscribe}}\">4</a><img src=\"https://s.test/{{code}}.png\">",
            &reader,
        );
        assert_eq!(
            html,
            "<p>&quot;Ollie&quot; &amp; Co</p><a href=\"https://fornax.test/x?a=1&amp;b=2\">1</a>\
             <a href='https://s.test/?c=A%20B%2F1&amp;e=o%27k%40p.test'>2</a><a href=\"\">3</a>\
             <a href=\"https://m.test/u/abc\">4</a><img src=\"https://s.test/A%20B%2F1.png\">"
        );
        // An unclosed address quote breaks nothing.
        assert_eq!(personalize_html("<a href=\"x>{{name}}", &reader), "<a href=\"x>&quot;Ollie&quot; &amp; Co");
    }

    #[test]
    fn issue_pace_holds_speed_and_does_not_catch_up_idle_time() {
        // Three hundred sixty an hour: one email every ten seconds.
        let mut pace = Pace::default();
        assert_eq!(pace.take(360, 1_000_000), 1, "the first email goes out at once");
        assert_eq!(pace.take(360, 1_003_000), 0);
        assert_eq!(pace.take(360, 1_006_000), 0);
        assert_eq!(pace.take(360, 1_009_000), 0);
        assert_eq!(pace.take(360, 1_012_000), 1);

        // Over an hour of passes every three seconds, exactly the due amount goes out.
        let mut pace = Pace::default();
        let total: i64 = (0..1200).map(|tick| pace.take(360, 5_000_000 + tick * 3_000)).sum();
        assert!((359..=361).contains(&total), "{total} went out in an hour");

        // Ten minutes of idle time do not turn into sixty emails at once.
        let mut pace = Pace::default();
        pace.take(360, 1_000_000);
        assert_eq!(pace.take(360, 1_600_000), 2);
        // A fast issue: a batch per pass, but no more than due.
        let mut pace = Pace::default();
        pace.take(20_000, 1_000_000);
        assert_eq!(pace.take(20_000, 1_003_000), 16);
        assert_eq!(pace.take(200_000, 1_006_000), BATCH);
        // What was taken and not needed comes back.
        let mut pace = Pace::default();
        assert_eq!(pace.take(360, 1_000_000), 1);
        pace.give_back(1);
        assert_eq!(pace.take(360, 1_000_500), 1);
    }

    fn refused(code: u16, status: &str, said: &str) -> Handed {
        Handed::Refused { code, status: status.into(), said: said.into() }
    }

    #[test]
    fn issue_collects_emails_and_handles_server_answers() {
        let stand = stand();
        let ok = stand.person("ok@site.test", "Ivan");
        let gone = stand.person("gone@site.test", "");
        let busy = stand.person("busy@site.test", "");
        let stopped = stand.person("stopped@site.test", "");
        let issue = stand.issue("News", &letter_blocks());
        // The address got into the stop list after the import: say, it unsubscribed from a campaign.
        stand.store.suppress(stand.user, "stopped@site.test", "unsubscribed", "").unwrap();

        let draft = draft_of(&issue, &stand.list);
        let ready = collect(&stand.store, &issue, &stand.list, &stand.account, &draft, 10).unwrap();
        assert_eq!(ready.iter().map(|(d, _)| d.to_addr.as_str()).collect::<Vec<_>>(), vec!["ok@site.test", "gone@site.test", "busy@site.test"]);
        // The Message-ID is recorded before sending: a bounce finds its email by it.
        assert!(ready.iter().all(|(d, p)| stand.store.delivery_by_message(std::slice::from_ref(&p.message_id)).unwrap().map(|f| f.id) == Some(d.id)));
        assert_eq!(stand.store.issue_failures(issue.id, 5).unwrap(), vec![("stopped@site.test".to_string(), "suppressed".to_string())]);

        assert_eq!(settle(&stand.store, &stand.list, &ready[0].0, &Handed::Accepted).unwrap(), Settled::Sent);
        // "No such mailbox" is an immediate bounce: the subscriber is out, the address is in the stop list.
        assert_eq!(settle(&stand.store, &stand.list, &ready[1].0, &refused(550, "5.1.1", "User unknown")).unwrap(), Settled::Bounced);
        assert_eq!(stand.status(&gone), "bounced");
        assert_eq!(stand.store.suppressed(stand.user, "gone@site.test").unwrap().as_deref(), Some("bounced"));
        // The server is busy: the email waits; the subscriber is not at fault.
        assert_eq!(settle(&stand.store, &stand.list, &ready[2].0, &refused(451, "4.7.1", "Try again later")).unwrap(), Settled::Later);
        assert_eq!(stand.status(&busy), "active");
        assert_eq!((stand.status(&ok), stand.status(&stopped)), ("active".into(), "active".into()));

        // Nobody to take on the next pass: one is waiting for its time.
        assert!(collect(&stand.store, &issue, &stand.list, &stand.account, &draft, 10).unwrap().is_empty());
        assert_eq!(stand.store.remaining(&issue).unwrap(), 1);

        // A refusal not about the recipient does not bury the email: attempts, then "not sent".
        let waiting = stand.store.delivery_by_token(&ready[2].0.token).unwrap().unwrap();
        assert_eq!(settle(&stand.store, &stand.list, &waiting, &refused(554, "5.7.1", "Relay access denied")).unwrap(), Settled::Later);
        assert_eq!(settle(&stand.store, &stand.list, &waiting, &refused(0, "", "connection reset")).unwrap(), Settled::Later);
        assert_eq!(settle(&stand.store, &stand.list, &waiting, &refused(451, "", "busy")).unwrap(), Settled::Lost);
        assert_eq!(stand.status(&busy), "active");
        assert_eq!(settle(&stand.store, &stand.list, &waiting, &Handed::Skipped).unwrap(), Settled::Skipped);

        assert_eq!(stand.store.remaining(&issue).unwrap(), 0);
        let stats = stand.store.issue_stats(issue.id).unwrap();
        assert_eq!((stats.queued, stats.sent, stats.failed, stats.bounced), (4, 1, 3, 1));
    }

    /// An issue to this many subscribers, each email "sent".
    fn sent_to(stand: &Stand, count: usize) -> (Issue, Vec<Delivery>) {
        let people: Vec<Subscriber> = (0..count).map(|n| stand.person(&format!("p{n}@site.test"), "")).collect();
        let issue = stand.issue("News", &letter_blocks());
        let deliveries = people
            .iter()
            .enumerate()
            .map(|(n, person)| {
                let delivery = stand.store.open_delivery(issue.id, person, stand.account.id).unwrap();
                stand.store.set_delivery_message(delivery.id, &format!("m{n}@fornax.test")).unwrap();
                stand.store.delivery_sent(delivery.id).unwrap();
                stand.store.delivery_by_token(&delivery.token).unwrap().unwrap()
            })
            .collect();
        (issue, deliveries)
    }

    fn bounce(fate: Fate, to: &str, original: Option<&str>) -> bounce::Bounce {
        bounce::Bounce {
            fate,
            recipients: vec![to.to_string()],
            status: "5.0.0".into(),
            reason: "said the server".into(),
            original_id: original.map(str::to_string),
        }
    }

    #[test]
    fn bounce_finds_the_newsletter_email_and_acts_on_the_outcome() {
        let stand = stand();
        let (issue, sent) = sent_to(&stand, 6);
        let who = |n: usize| stand.store.subscriber(sent[n].subscriber_id).unwrap().unwrap();

        // The address does not exist, found by Message-ID: the subscriber is out, the address is in the stop list.
        assert!(matches!(on_bounce(&stand.store, stand.account.id, &bounce(Fate::Hard, "p0@site.test", Some("m0@fornax.test"))).unwrap(), Returned::Counted(None)));
        assert_eq!(who(0).status, "bounced");
        assert_eq!(stand.store.suppressed(stand.user, "p0@site.test").unwrap().as_deref(), Some("bounced"));
        // The same bounce a second time is no longer an event.
        assert!(matches!(on_bounce(&stand.store, stand.account.id, &bounce(Fate::Hard, "p0@site.test", Some("m0@fornax.test"))).unwrap(), Returned::Known));

        // The bounce gave no Message-ID: found by address and mailbox.
        assert!(matches!(on_bounce(&stand.store, stand.account.id, &bounce(Fate::Blocked, "P1@site.test", None)).unwrap(), Returned::Counted(None)));
        assert_eq!(who(1).status, "active", "a 'you look like spam' refusal does not bury the address");
        assert!(matches!(on_bounce(&stand.store, stand.account.id + 50, &bounce(Fate::Hard, "p2@site.test", None)).unwrap(), Returned::NotOurs), "another mailbox: not our email");

        // The server is still trying: we decide nothing.
        assert!(matches!(on_bounce(&stand.store, stand.account.id, &bounce(Fate::Delayed, "p2@site.test", Some("m2@fornax.test"))).unwrap(), Returned::Known));
        assert_eq!(stand.store.issue_stats(issue.id).unwrap().bounced, 2);

        // A full mailbox: once is no reason, three times in a row and the address is unusable.
        assert!(matches!(on_bounce(&stand.store, stand.account.id, &bounce(Fate::Soft, "p3@site.test", Some("m3@fornax.test"))).unwrap(), Returned::Counted(None)));
        assert_eq!((who(3).status.as_str(), who(3).soft_bounces), ("active", 1));
        stand.store.bump_soft_bounce(sent[3].subscriber_id).unwrap();
        let (next, again) = {
            let other = stand.issue("Another issue", &letter_blocks());
            let delivery = stand.store.open_delivery(other.id, &who(3), stand.account.id).unwrap();
            stand.store.set_delivery_message(delivery.id, "second@fornax.test").unwrap();
            stand.store.delivery_sent(delivery.id).unwrap();
            (other, bounce(Fate::Soft, "p3@site.test", Some("second@fornax.test")))
        };
        assert!(matches!(on_bounce(&stand.store, stand.account.id, &again).unwrap(), Returned::Counted(None)));
        assert_eq!(who(3).status, "bounced");
        assert_eq!(stand.store.suppressed(stand.user, "p3@site.test").unwrap(), None, "temporary trouble does not add to the stop list");
        assert_eq!(stand.store.issue_stats(next.id).unwrap().bounced, 1);

        // There was no email at all.
        assert!(matches!(on_bounce(&stand.store, stand.account.id, &bounce(Fate::Hard, "stranger@else.test", Some("no@else.test"))).unwrap(), Returned::NotOurs));
    }

    #[test]
    fn complaint_removes_the_address_everywhere() {
        let stand = stand();
        let (issue, sent) = sent_to(&stand, 3);

        // By the email's token: the service scrubbed both the address and the Message-ID from the report.
        let by_token = bounce::Complaint { original_id: None, recipients: Vec::new(), token: Some(sent[0].token.clone()) };
        assert!(matches!(on_complaint(&stand.store, stand.account.id, &by_token).unwrap(), Returned::Counted(None)));
        assert_eq!(stand.store.subscriber(sent[0].subscriber_id).unwrap().unwrap().status, "complained");
        assert_eq!(stand.store.suppressed(stand.user, "p0@site.test").unwrap().as_deref(), Some("complained"));
        assert!(matches!(on_complaint(&stand.store, stand.account.id, &by_token).unwrap(), Returned::Known));

        // By Message-ID.
        let by_id = bounce::Complaint { original_id: Some("m1@fornax.test".into()), recipients: Vec::new(), token: None };
        assert!(matches!(on_complaint(&stand.store, stand.account.id, &by_id).unwrap(), Returned::Counted(None)));
        // Not our email.
        let foreign = bounce::Complaint { original_id: Some("x@else.test".into()), recipients: vec!["who@else.test".into()], token: Some("f".repeat(32)) };
        assert!(matches!(on_complaint(&stand.store, stand.account.id, &foreign).unwrap(), Returned::NotOurs));

        assert_eq!(stand.store.issue_stats(issue.id).unwrap().complained, 2);
        // The complainer does not come back through the subscription form.
        let again = NewSubscriber { email: "p0@site.test".into(), ..Default::default() };
        assert_eq!(subscribe(&stand.store, &stand.list, &again).unwrap(), Asked::Check, "the same answer everyone gets");
        assert_eq!(stand.store.subscriber(sent[0].subscriber_id).unwrap().unwrap().status, "complained");
    }

    #[test]
    fn issue_stops_itself_when_emails_bounce_or_get_complaints() {
        let first = stand();
        let stand = &first;
        let (issue, sent) = sent_to(stand, 60);

        // Four bounces out of sixty: no trouble yet.
        for delivery in &sent[..4] {
            stand.store.delivery_bounced(delivery.id, "hard").unwrap();
        }
        assert!(check_trouble(&stand.store, issue.id).unwrap().is_none());
        // The fifth is eight percent: stop, and the reason is stated.
        let last = bounce(Fate::Hard, "p4@site.test", Some("m4@fornax.test"));
        let Returned::Counted(Some(halted)) = on_bounce(&stand.store, stand.account.id, &last).unwrap() else { panic!("the issue must stop") };
        assert_eq!((halted.issue.status.as_str(), halted.issue.paused_why.as_str()), ("paused", "bounces:5:60"));
        assert_eq!(halted.list.id, stand.list.id);
        // A stopped issue does not stop a second time.
        assert!(check_trouble(&stand.store, issue.id).unwrap().is_none());

        // Complaints: one per hundred is chance, three is the threshold.
        let other = self::stand();
        let (issue, sent) = sent_to(&other, 120);
        for delivery in &sent[..2] {
            other.store.delivery_complained(delivery.id).unwrap();
        }
        assert!(check_trouble(&other.store, issue.id).unwrap().is_none());
        other.store.delivery_complained(sent[2].id).unwrap();
        let halted = check_trouble(&other.store, issue.id).unwrap().expect("the issue must stop");
        assert_eq!(halted.issue.paused_why, "complaints:3:120");

        // The server rejected recipients at once, on hand-over: there are no "sent"
        // at all, and all are bounces. The issue must stop here too.
        let dirty = self::stand();
        let people: Vec<Subscriber> = (0..50).map(|n| dirty.person(&format!("r{n}@site.test"), "")).collect();
        let issue = dirty.issue("News", &letter_blocks());
        for person in &people {
            let delivery = dirty.store.open_delivery(issue.id, person, dirty.account.id).unwrap();
            assert_eq!(settle(&dirty.store, &dirty.list, &delivery, &refused(550, "5.1.1", "User unknown")).unwrap(), Settled::Bounced);
        }
        let stats = dirty.store.issue_stats(issue.id).unwrap();
        assert_eq!((stats.sent, stats.refused, stats.bounced), (0, 50, 50));
        assert_eq!(check_trouble(&dirty.store, issue.id).unwrap().expect("the issue must stop").issue.paused_why, "bounces:50:50");

        // On a small number of emails the share means nothing.
        let small = self::stand();
        let (issue, sent) = sent_to(&small, 10);
        for delivery in &sent[..5] {
            small.store.delivery_bounced(delivery.id, "hard").unwrap();
        }
        assert!(check_trouble(&small.store, issue.id).unwrap().is_none());
    }

    #[test]
    fn newsletter_emails_count_toward_the_domain_on_the_deliverability_screen() {
        let stand = stand();
        let (issue, sent) = sent_to(&stand, 4);
        stand.store.delivery_bounced(sent[0].id, "hard").unwrap();
        // An email not sent because of the stop list was never sent: it does not count.
        let skipped = stand.person("skip@site.test", "");
        let delivery = stand.store.open_delivery(issue.id, &skipped, stand.account.id).unwrap();
        stand.store.delivery_failed(delivery.id, "suppressed").unwrap();

        assert_eq!(stand.store.domain_sends(stand.user, "fornax.test", 0).unwrap(), (4, 1));
        assert_eq!(stand.store.domain_sends(stand.user, "else.test", 0).unwrap(), (0, 0));
        // Other people's emails from the same domain are not shown to the person.
        let other = stand.store.create_user("other", "long-enough-pass", Role::User).unwrap();
        assert_eq!(stand.store.domain_sends(other, "fornax.test", 0).unwrap(), (0, 0));
    }

    #[test]
    fn form_subscription_sends_one_confirmation_and_reveals_no_secrets() {
        let stand = stand();
        let new = NewSubscriber { email: "ivan@site.test".into(), name: "Ivan".into(), ip: "203.0.113.9".into(), ..Default::default() };

        assert_eq!(subscribe(&stand.store, &stand.list, &new).unwrap(), Asked::Check);
        let queue = stand.store.list_queue(stand.user).unwrap();
        assert_eq!(queue.len(), 1);
        assert_eq!((queue[0].kind.as_str(), queue[0].recipients.clone()), ("service", vec!["ivan@site.test".to_string()]));
        assert_eq!(queue[0].subject, "Confirm your subscription: Fornax news");

        let ivan = stand.store.list_subscribers(stand.list.id, "pending", "", "", 5, 0).unwrap().pop().unwrap();
        let parsed = mail_parser::MessageParser::default().parse(&queue[0].raw).unwrap();
        let (html, text) = (parsed.body_html(0).unwrap().into_owned(), parsed.body_text(0).unwrap().into_owned());
        let link = format!("https://mailrust.com/s/c/{}", ivan.token);
        assert!(html.contains(&format!("href=\"{link}\"")) && text.contains(&link), "{text}");
        // A service email: there is nothing to unsubscribe from yet.
        assert!(!html.contains("{unsubscribe}") && !html.to_lowercase().contains("unsubscribe") && !text.contains("{{"), "{text}");
        assert!(text.contains("Fornax Ltd, Springfield"), "the list footer is here too: {text}");
        assert!(String::from_utf8_lossy(&queue[0].raw).contains("Auto-Submitted: auto-generated"));

        // The form a second time in a row: no second email, so it cannot flood someone else's mailbox.
        assert_eq!(subscribe(&stand.store, &stand.list, &new).unwrap(), Asked::Check);
        assert_eq!(stand.store.list_queue(stand.user).unwrap().len(), 1);
        // Time is up: the confirmation goes again; after five, never again.
        stand.store.with_conn(|conn| Ok(conn.execute("UPDATE subscribers SET confirm_sent_at = 1", [])?)).unwrap();
        assert_eq!(subscribe(&stand.store, &stand.list, &new).unwrap(), Asked::Check);
        assert_eq!(stand.store.list_queue(stand.user).unwrap().len(), 2);
        stand.store.with_conn(|conn| Ok(conn.execute("UPDATE subscribers SET confirm_sent_at = 1, confirm_count = 5", [])?)).unwrap();
        subscribe(&stand.store, &stand.list, &new).unwrap();
        assert_eq!(stand.store.list_queue(stand.user).unwrap().len(), 2);

        // A subscribed address and one in the stop list get the same answer as everyone.
        stand.store.confirm_subscriber(&ivan.token).unwrap();
        assert_eq!(subscribe(&stand.store, &stand.list, &new).unwrap(), Asked::Check);
        stand.store.suppress(stand.user, "blocked@site.test", "manual", "").unwrap();
        let blocked = NewSubscriber { email: "blocked@site.test".into(), ..Default::default() };
        assert_eq!(subscribe(&stand.store, &stand.list, &blocked).unwrap(), Asked::Check);
        assert_eq!(stand.store.list_queue(stand.user).unwrap().len(), 2, "no confirmation goes to the stop list");

        // A list without confirmation: subscribed at once, no emails.
        let mut open = stand.list.clone();
        open.confirm = false;
        let anna = NewSubscriber { email: "anna@site.test".into(), ..Default::default() };
        assert_eq!(subscribe(&stand.store, &open, &anna).unwrap(), Asked::In);
        assert_eq!(stand.store.list_queue(stand.user).unwrap().len(), 2);
    }

    #[test]
    fn text_from_markup_reads_like_an_email() {
        assert_eq!(text_of_html("<p>One</p><p>Two<br/>three</p>"), "One\n\nTwo\nthree");
        assert_eq!(text_of_html("<div>  many \n   spaces  </div><div>line</div>"), "many spaces\nline");
        assert_eq!(text_of_html("<a href=\"https://a.test\">https://a.test</a> and <a href='https://b.test'></a>"), "https://a.test and https://b.test");
        assert_eq!(text_of_html("<a href=\"javascript:x\">press</a> &amp; &#228;&#xF6; &copy; &unknown; a&b"), "press & äö © &unknown; a&b");
        assert_eq!(text_of_html("<script>alert(1)</script>before<style>x{}</style>after<hr>bottom"), "beforeafter\n----------\nbottom");
        assert_eq!(text_of_html("<table><tr><td>left</td><td>right</td></tr><tr><td>second</td></tr></table>"), "left right\nsecond");
        assert_eq!(text_of_html("no tags <"), "no tags");
        assert_eq!(text_of_html(""), "");
    }

    // ── Email series ────────────────────────────────────────────────────

    /// A stand with a series turned on and two written emails: the first
    /// at once, the second a day later.
    fn with_series() -> (Stand, Vec<Issue>) {
        let mut stand = stand();
        for subject in ["Welcome, {{name|friend}}", "How it all works"] {
            let id = stand.store.add_series_step(stand.list.id).unwrap();
            let edit = IssueEdit {
                subject: subject.into(),
                blocks: serde_json::to_string(&letter_blocks()).unwrap(),
                mode: "blocks".into(),
                track_opens: true,
                track_clicks: true,
                per_hour: crate::store::mailing::SERIES_PER_HOUR,
                delay_hours: stand.store.issue(id).unwrap().unwrap().delay_hours,
                ..Default::default()
            };
            stand.store.save_issue(id, &edit).unwrap();
        }
        stand.store.set_series(stand.user, stand.list.id, true).unwrap();
        stand.list = stand.store.mailing_list(stand.list.id).unwrap().unwrap();
        let steps = stand.store.series_steps(stand.list.id).unwrap();
        (stand, steps)
    }

    /// Series emails that are due. The pace count starts from scratch
    /// each time: the first email goes out at once, and tests with a single
    /// subscriber have nothing to wait for.
    fn series_letters(stand: &Stand, accounts: &[Account]) -> Vec<SeriesLetter> {
        series_collect(&stand.store, accounts, &mut HashMap::new(), 1).unwrap()
    }

    fn run_of(stand: &Stand, subscriber: i64) -> Option<(i64, Option<i64>)> {
        stand
            .store
            .with_conn(|conn| {
                use rusqlite::OptionalExtension;
                Ok(conn
                    .query_row("SELECT step_done, next_at FROM series_runs WHERE subscriber_id = ?1", [subscriber], |row| {
                        Ok((row.get(0)?, row.get(1)?))
                    })
                    .optional()?)
            })
            .unwrap()
    }

    fn due_now(stand: &Stand) {
        stand.store.with_conn(|conn| Ok(conn.execute("UPDATE series_runs SET next_at = 1 WHERE next_at IS NOT NULL", [])?)).unwrap();
    }

    #[test]
    fn series_goes_to_each_person_on_their_own_schedule() {
        let (stand, steps) = with_series();
        let accounts = stand.store.all_accounts().unwrap();
        let now = chrono::Utc::now().timestamp();

        // The series does not start by itself for someone the owner imported, only for someone who subscribed.
        let old = stand.person("old@site.test", "Longtime");
        assert_eq!(run_of(&stand, old.id), None);
        // Subscription with confirmation: no series until confirmed.
        let new = NewSubscriber { email: "ivan@site.test".into(), name: "Ivan".into(), ..Default::default() };
        assert_eq!(subscribe(&stand.store, &stand.list, &new).unwrap(), Asked::Check);
        let ivan = stand.store.list_subscribers(stand.list.id, "pending", "", "", 5, 0).unwrap().pop().unwrap();
        assert_eq!(run_of(&stand, ivan.id), None);
        assert!(series_letters(&stand, &accounts).is_empty());

        // Confirmed: the first email goes out at once, with their name.
        stand.store.confirm_subscriber(&ivan.token).unwrap();
        assert!(start_series(&stand.store, &stand.list, ivan.id).unwrap());
        assert!(!start_series(&stand.store, &stand.list, ivan.id).unwrap(), "starts once");
        let letters = series_letters(&stand, &accounts);
        assert_eq!(letters.len(), 1);
        let first = &letters[0];
        assert_eq!((first.subscriber_id, first.step_done, first.delivery.issue_id), (ivan.id, 0, steps[0].id));
        let subject = mail_parser::MessageParser::default().parse(&first.prepared.raw).unwrap().subject().unwrap().to_string();
        assert_eq!(subject, "Welcome, Ivan");
        // A series email is a newsletter email: with its own unsubscribe and counters.
        let raw = String::from_utf8_lossy(&first.prepared.raw).into_owned();
        assert!(raw.contains(&format!("List-Unsubscribe: <https://mailrust.com/u/{}>", first.delivery.token)), "{raw}");
        assert_eq!(stand.store.issue_links(steps[0].id).unwrap().len(), 3, "the email's links are recorded on the first send");

        assert_eq!(series_settle(&stand.store, first, &Handed::Accepted).unwrap(), Settled::Sent);
        let (done, next) = run_of(&stand, ivan.id).unwrap();
        assert_eq!(done, 1);
        assert!((next.unwrap() - (now + 24 * 3600)).abs() < 5, "the second email comes a day after the first");
        // The second does not go before its time.
        assert!(series_letters(&stand, &accounts).is_empty());

        // Its time has come: the second email, and the series ends with it.
        due_now(&stand);
        let letters = series_letters(&stand, &accounts);
        assert_eq!((letters.len(), letters[0].delivery.issue_id, letters[0].step_done), (1, steps[1].id, 1));
        series_settle(&stand.store, &letters[0], &Handed::Accepted).unwrap();
        assert_eq!(run_of(&stand, ivan.id), Some((2, None)));
        assert_eq!(stand.store.series_counts(stand.list.id).unwrap(), (0, 1));
        assert_eq!(stand.status(&ivan), "active");
        assert_eq!(stand.store.issue_stats(steps[0].id).unwrap().sent + stand.store.issue_stats(steps[1].id).unwrap().sent, 2);
        due_now(&stand);
        assert!(series_letters(&stand, &accounts).is_empty(), "someone who finished the series does not get it again");
    }

    #[test]
    fn series_skips_unfinished_emails_and_people_it_must_not_write_to() {
        let (stand, steps) = with_series();
        let accounts = stand.store.all_accounts().unwrap();
        let now = chrono::Utc::now().timestamp();
        let mut open = stand.list.clone();
        open.confirm = false;
        let join = |email: &str| {
            assert_eq!(subscribe(&stand.store, &open, &NewSubscriber { email: email.into(), ..Default::default() }).unwrap(), Asked::In);
            stand.store.list_subscribers(open.id, "", email, "", 1, 0).unwrap().pop().unwrap()
        };

        // Without confirmation: subscribed at once, and the series started at once.
        let anna = join("anna@site.test");
        assert_eq!(run_of(&stand, anna.id).map(|(done, next)| (done, next.is_some())), Some((0, true)));

        // The server is busy: we will try the email later, the subscriber stays put.
        let letters = series_letters(&stand, &accounts);
        assert_eq!(series_settle(&stand.store, &letters[0], &refused(451, "4.7.1", "Try later")).unwrap(), Settled::Later);
        let (done, next) = run_of(&stand, anna.id).unwrap();
        assert!(done == 0 && (next.unwrap() - (now + SERIES_RETRY)).abs() < 5);
        // The address does not exist: the series ends, the subscriber is out.
        due_now(&stand);
        let letters = series_letters(&stand, &accounts);
        assert_eq!(series_settle(&stand.store, &letters[0], &refused(550, "5.1.1", "User unknown")).unwrap(), Settled::Bounced);
        assert_eq!((run_of(&stand, anna.id), stand.status(&anna).as_str()), (Some((0, None)), "bounced"));

        // The address got into the stop list: the series ends for them, no email.
        let petr = join("petr@site.test");
        stand.store.suppress(stand.user, "petr@site.test", "manual", "").unwrap();
        assert!(series_letters(&stand, &accounts).is_empty());
        assert_eq!(run_of(&stand, petr.id), Some((0, None)));

        // Unsubscribed before the email came: the series has ended for them,
        // there is no email, and they are no longer in the queue.
        let lena = join("lena@site.test");
        stand.store.retire_subscriber(lena.id).unwrap();
        assert!(series_letters(&stand, &accounts).is_empty());
        assert_eq!(run_of(&stand, lena.id), Some((0, None)));

        // The email is not written yet: the subscriber waits on it rather than getting an empty one.
        stand.store.save_issue(steps[0].id, &IssueEdit { subject: String::new(), blocks: "[]".into(), ..Default::default() }).unwrap();
        let vera = join("vera@site.test");
        assert!(series_letters(&stand, &accounts).is_empty());
        let (done, next) = run_of(&stand, vera.id).unwrap();
        assert!(done == 0 && next.unwrap() > now + 3000, "we wait an hour and look again");

        // The series was turned off: nobody gets anything, everyone's count is intact.
        stand.store.set_series(stand.user, open.id, false).unwrap();
        due_now(&stand);
        assert!(series_letters(&stand, &accounts).is_empty());
        assert_eq!(run_of(&stand, vera.id).map(|(done, _)| done), Some(0));
        // And it does not start for new people.
        let off = stand.store.mailing_list(open.id).unwrap().unwrap();
        let late = stand.person("late@site.test", "");
        assert!(!start_series(&stand.store, &off, late.id).unwrap());
    }

    /// Subscribes many people at once, like an import with the "start series" box ticked.
    fn crowd(stand: &Stand, count: usize, domain: &str) -> Vec<Subscriber> {
        (0..count)
            .map(|n| {
                let person = stand.person(&format!("p{n:03}@{domain}"), "");
                assert!(start_series(&stand.store, &stand.list, person.id).unwrap());
                person
            })
            .collect()
    }

    /// Hands the collected emails to a "server": to addresses of the named domain
    /// it answers "no such mailbox", the rest it takes.
    fn hand_over(stand: &Stand, runs: &mut HashMap<i64, Run>, letters: &[SeriesLetter], dead: &str) -> (usize, Vec<Halted>) {
        let handed: Vec<Handed> = letters
            .iter()
            .map(|letter| if letter.delivery.to_addr.ends_with(dead) { refused(550, "5.1.1", "User unknown") } else { Handed::Accepted })
            .collect();
        series_settle_batch(&stand.store, runs, &letters.iter().collect::<Vec<_>>(), &handed).unwrap()
    }

    #[test]
    fn series_goes_to_a_bulk_import_by_pace_not_in_a_burst() {
        let (stand, steps) = with_series();
        let accounts = stand.store.all_accounts().unwrap();
        let people = crowd(&stand, 10, "site.test");
        // The clock is read after everyone is queued: each one's due time is their
        // second, and a clock read earlier, on a second boundary, "did not see"
        // half the queue.
        let now = chrono::Utc::now().timestamp();
        let waiting = |at: i64| stand.store.series_due(stand.list.id, 0, false, at, 100).unwrap().len();
        assert_eq!(waiting(now), 10);

        // Six hundred an hour: an email every six seconds. The first goes out at once.
        let mut runs = HashMap::new();
        let mut clock = 1_000_000;
        let mut gone = 0;
        let pass = |runs: &mut HashMap<i64, Run>, clock: i64| {
            let letters = series_collect(&stand.store, &accounts, runs, clock).unwrap();
            assert!(letters.iter().all(|letter| letter.delivery.issue_id == steps[0].id));
            hand_over(&stand, runs, &letters, "@nowhere.test").0
        };
        assert_eq!(pass(&mut runs, clock), 1, "the first email goes out at once");
        assert_eq!(pass(&mut runs, clock), 0, "the second, not in the same second");
        clock += 6_000;
        assert_eq!(pass(&mut runs, clock), 1, "six seconds later, the next one");
        gone += 2;
        // Idle time does not pile up without limit: after a minute of silence, not ten
        // emails at once, but as many as accrue in twenty seconds.
        clock += 60_000;
        assert_eq!(pass(&mut runs, clock), 3);
        gone += 3;
        assert_eq!(waiting(now + 5), 10 - gone);

        // Taken by pace but not needed goes back into the count: an address
        // from the stop list gets no email and takes nobody's place.
        stand.store.suppress(stand.user, &people[5].email, "manual", "").unwrap();
        clock += 6_000;
        assert_eq!(pass(&mut runs, clock), 0, "the queue reached the stop-listed address");
        assert_eq!(run_of(&stand, people[5].id), Some((0, None)));
        assert_eq!(pass(&mut runs, clock), 1, "its place went to the next one");

        // Each email has its own pace: the second email does not wait for the first;
        // while the first was going out, it accrued enough for three emails.
        due_now(&stand);
        let letters = series_collect(&stand.store, &accounts, &mut runs, clock).unwrap();
        assert_eq!(letters.iter().filter(|letter| letter.delivery.issue_id == steps[1].id).count(), 3);
        assert_eq!(letters.iter().filter(|letter| letter.delivery.issue_id == steps[0].id).count(), 0, "while the first has used up its count");
    }

    #[test]
    fn series_stops_itself_when_emails_bounce() {
        let (stand, steps) = with_series();
        let accounts = stand.store.all_accounts().unwrap();
        let now = chrono::Utc::now().timestamp();
        // A pace so as not to wait: emails go in batches of forty.
        let fast = IssueEdit {
            subject: "Welcome".into(),
            blocks: serde_json::to_string(&letter_blocks()).unwrap(),
            mode: "blocks".into(),
            per_hour: 3_600_000,
            ..Default::default()
        };
        stand.store.save_issue(steps[0].id, &fast).unwrap();
        stand.store.with_conn(|conn| Ok(conn.execute("UPDATE lists SET series_at = ?1 WHERE id = ?2", [now - 100, stand.list.id])?)).unwrap();

        // A dirty list got imported: ten addresses out of a hundred do not exist.
        crowd(&stand, 10, "dead.test");
        crowd(&stand, 90, "site.test");
        let mut runs = HashMap::new();
        let mut clock = 1_000_000;
        let pass = |runs: &mut HashMap<i64, Run>, clock: i64| {
            let letters = series_collect(&stand.store, &accounts, runs, clock).unwrap();
            let (sent, halted) = hand_over(&stand, runs, &letters, "@dead.test");
            (letters.len(), sent, halted)
        };

        // The first email, then a batch: forty-one emails is not a count yet,
        // even though ten of them bounced.
        let (tried, sent, halted) = pass(&mut runs, clock);
        assert_eq!((tried, sent, halted.len()), (1, 0, 0));
        clock += 60_000;
        let (tried, sent, halted) = pass(&mut runs, clock);
        assert_eq!((tried, sent, halted.len()), (40, 31, 0));
        assert!(stand.store.mailing_list(stand.list.id).unwrap().unwrap().series);

        // The second batch, and there is a count: ten bounces on eighty-one
        // emails. The series stops and remembers why.
        clock += 60_000;
        let (tried, sent, halted) = pass(&mut runs, clock);
        assert_eq!((tried, sent, halted.len()), (40, 40, 1));
        let stopped = &halted[0];
        assert_eq!((stopped.list.series, stopped.list.series_why.as_str(), stopped.issue.id), (false, "bounces:10:81", steps[0].id));

        // Those the queue did not reach get no email and lose no place.
        clock += 60_000;
        assert_eq!(pass(&mut runs, clock).0, 0);
        let waiting: i64 = stand
            .store
            .with_conn(|conn| Ok(conn.query_row("SELECT count(*) FROM series_runs WHERE step_done = 0 AND next_at IS NOT NULL", [], |row| row.get(0))?))
            .unwrap();
        assert_eq!(waiting, 19);
        // The bounced addresses are in the owner's stop list, the subscribers are out.
        assert_eq!(stand.store.list_stats(stand.list.id).unwrap().bounced, 10);

        // Turned on again in the same minute without fixing anything: the old
        // count is in place, and the very first batch stops the series again…
        stand.store.with_conn(|conn| Ok(conn.execute("UPDATE lists SET series = 1, series_why = '' WHERE id = ?1", [stand.list.id])?)).unwrap();
        clock += 60_000;
        let (tried, _, halted) = pass(&mut runs, clock);
        assert_eq!((tried, halted.len()), (19, 1));
        assert_eq!(halted[0].list.series_why, "bounces:10:100");

        // …while a real turn-on is a new starting point: emails sent before
        // it do not count.
        stand
            .store
            .with_conn(|conn| Ok(conn.execute("UPDATE deliveries SET sent_at = sent_at - 60, bounced_at = bounced_at - 60, queued_at = queued_at - 60", [])?))
            .unwrap();
        stand.store.set_series(stand.user, stand.list.id, true).unwrap();
        assert!(check_trouble(&stand.store, steps[0].id).unwrap().is_none());
        assert!(stand.store.mailing_list(stand.list.id).unwrap().unwrap().series);
        // And old trouble is no trouble: a day later the same emails do not count.
        stand.store.with_conn(|conn| Ok(conn.execute("UPDATE lists SET series_at = 0", [])?)).unwrap();
        assert!(check_trouble(&stand.store, steps[0].id).unwrap().is_some(), "within a day they count");
        stand.store.set_series(stand.user, stand.list.id, true).unwrap();
        stand.store.with_conn(|conn| Ok(conn.execute("UPDATE lists SET series_at = 0", [])?)).unwrap();
        stand
            .store
            .with_conn(|conn| Ok(conn.execute("UPDATE deliveries SET sent_at = sent_at - 90000, bounced_at = bounced_at - 90000, queued_at = queued_at - 90000", [])?))
            .unwrap();
        assert!(check_trouble(&stand.store, steps[0].id).unwrap().is_none());
    }

    #[test]
    fn series_stops_when_the_server_refuses_email_after_email() {
        let (stand, steps) = with_series();
        let accounts = stand.store.all_accounts().unwrap();
        let fast = IssueEdit {
            subject: "Welcome".into(),
            blocks: serde_json::to_string(&letter_blocks()).unwrap(),
            mode: "blocks".into(),
            per_hour: 3_600_000,
            ..Default::default()
        };
        stand.store.save_issue(steps[0].id, &fast).unwrap();
        crowd(&stand, 30, "site.test");

        let mut runs = HashMap::new();
        let first = series_collect(&stand.store, &accounts, &mut runs, 1_000_000).unwrap();
        let letters = series_collect(&stand.store, &accounts, &mut runs, 1_060_000).unwrap();
        assert_eq!((first.len(), letters.len()), (1, 30), "an email not handed over is collected again");
        let refs: Vec<&SeriesLetter> = letters.iter().collect();

        // Nine refusals "not about the recipient": no trouble yet…
        let policy = refused(554, "5.7.1", "Sender blocked by policy");
        let nine = vec![policy.clone(); 9];
        let (sent, halted) = series_settle_batch(&stand.store, &mut runs, &refs[..9], &nine).unwrap();
        assert_eq!((sent, halted.len()), (0, 0));
        // …and one accepted email resets the count.
        let (sent, halted) = series_settle_batch(&stand.store, &mut runs, &refs[9..10], &[Handed::Accepted]).unwrap();
        assert_eq!((sent, halted.len()), (1, 0));
        // Ten in a row: the series stops and remembers the server's words.
        let ten = vec![policy; 10];
        let (sent, halted) = series_settle_batch(&stand.store, &mut runs, &refs[10..20], &ten).unwrap();
        assert_eq!((sent, halted.len()), (0, 1));
        assert_eq!(halted[0].list.series_why, "server:554 5.7.1 Sender blocked by policy");
        assert!(!stand.store.mailing_list(stand.list.id).unwrap().unwrap().series);
        // Subscribers whose email the server did not take stay in their place.
        assert_eq!(run_of(&stand, letters[15].subscriber_id).map(|(done, next)| (done, next.is_some())), Some((0, true)));
    }

    #[test]
    fn removed_series_email_goes_to_nobody() {
        let (stand, steps) = with_series();
        let accounts = stand.store.all_accounts().unwrap();
        let mut open = stand.list.clone();
        open.confirm = false;
        subscribe(&stand.store, &open, &NewSubscriber { email: "a@site.test".into(), ..Default::default() }).unwrap();
        let reader = stand.store.list_subscribers(open.id, "", "a@site.test", "", 1, 0).unwrap().pop().unwrap();
        let letters = series_letters(&stand, &accounts);
        series_settle(&stand.store, &letters[0], &Handed::Accepted).unwrap();
        assert_eq!(run_of(&stand, reader.id).map(|(done, next)| (done, next.is_some())), Some((1, true)));

        // The second email was removed while they waited for it: nothing left to wait for.
        assert!(stand.store.drop_series_step(steps[1].id).unwrap());
        due_now(&stand);
        assert!(series_letters(&stand, &accounts).is_empty());
        assert_eq!(run_of(&stand, reader.id), Some((1, None)), "the series has ended for them");
        assert_eq!(stand.store.series_counts(stand.list.id).unwrap(), (0, 1));
        // And a new email added later does not go to them: they finished the series.
        let third = stand.store.add_series_step(stand.list.id).unwrap();
        let edit = IssueEdit {
            subject: "Later".into(),
            blocks: serde_json::to_string(&letter_blocks()).unwrap(),
            mode: "blocks".into(),
            per_hour: 600,
            ..Default::default()
        };
        stand.store.save_issue(third, &edit).unwrap();
        due_now(&stand);
        assert!(series_letters(&stand, &accounts).is_empty());
    }

    #[test]
    fn editing_a_series_email_does_not_shift_links_of_sent_emails() {
        let (stand, steps) = with_series();
        let accounts = stand.store.all_accounts().unwrap();
        let mut open = stand.list.clone();
        open.confirm = false;
        subscribe(&stand.store, &open, &NewSubscriber { email: "a@site.test".into(), ..Default::default() }).unwrap();
        let letters = series_letters(&stand, &accounts);
        let old_token = letters[0].delivery.token.clone();
        series_settle(&stand.store, &letters[0], &Handed::Accepted).unwrap();

        // The email was rewritten: the old links are gone, there is one new one.
        let blocks = vec![Block::Button { text: "New".into(), url: "https://fornax.test/new".into() }];
        let edit = IssueEdit { subject: "Welcome".into(), blocks: serde_json::to_string(&blocks).unwrap(), track_clicks: true, ..Default::default() };
        stand.store.save_issue(steps[0].id, &edit).unwrap();
        subscribe(&stand.store, &open, &NewSubscriber { email: "b@site.test".into(), ..Default::default() }).unwrap();
        let letters = series_letters(&stand, &accounts);
        let html = mail_parser::MessageParser::default().parse(&letters[0].prepared.raw).unwrap().body_html(0).unwrap().into_owned();
        // The new link got the next number, not someone else's.
        assert!(html.contains(&format!("/t/c/{}/3\"", letters[0].delivery.token)), "{html}");
        // A click from the old email goes where it went.
        assert_eq!(click(&stand.store, &old_token, 2).unwrap().as_deref(), Some("https://fornax.test/open"));
        assert_eq!(click(&stand.store, &letters[0].delivery.token, 3).unwrap().as_deref(), Some("https://fornax.test/new"));
    }

    #[test]
    fn a_sequence_takes_subscribers_on_joining_a_tag_or_a_click_once_each() {
        let stand = stand();
        let store = &stand.store;
        let joined = store.create_campaign(stand.user, "Welcome", "", "plain", "en", "", "").unwrap();
        let tagged = store.create_campaign(stand.user, "Pricing", "", "plain", "en", "", "").unwrap();
        let clicked = store.create_campaign(stand.user, "Demo", "", "plain", "en", "", "").unwrap();
        let campaign = |id| store.campaign(id).unwrap().unwrap();
        assert!(store.add_campaign_start(&campaign(joined), stand.list.id, "joined", "ignored").unwrap());
        assert!(!store.add_campaign_start(&campaign(joined), stand.list.id, "joined", "").unwrap(), "the same start once");
        assert!(store.add_campaign_start(&campaign(tagged), stand.list.id, "tag", "Pricing").unwrap());
        assert!(store.add_campaign_start(&campaign(clicked), stand.list.id, "clicked", "/demo").unwrap());
        assert!(!store.add_campaign_start(&campaign(tagged), stand.list.id, "tag", "  ").unwrap(), "a tag start needs a tag");

        // Someone else's list never feeds a sequence.
        let stranger = store.create_user("ivy", "long-enough-pass", Role::User).unwrap();
        let theirs = store.create_list(stranger, "Theirs", None, "en").unwrap();
        assert!(!store.add_campaign_start(&campaign(joined), theirs, "joined", "").unwrap());

        let people = |id| store.list_prospects(id, "all", "", 100).unwrap().into_iter().map(|p| p.email).collect::<Vec<_>>();
        let ann = stand.person("ann@buyer.test", "Ann");
        start_series(store, &stand.list, ann.id).unwrap();
        assert_eq!((people(joined), people(tagged), people(clicked)), (vec!["ann@buyer.test".to_string()], vec![], vec![]));
        start_series(store, &stand.list, ann.id).unwrap();
        assert_eq!(people(joined).len(), 1, "a second event finds her there already");

        store.edit_subscriber(ann.id, "Ann", &serde_json::Map::new(), &["pricing".to_string()]).unwrap();
        subscriber_changed(store, ann.id);
        assert_eq!(people(tagged), vec!["ann@buyer.test".to_string()], "the tag, whatever its case");

        let ann = store.subscriber(ann.id).unwrap().unwrap();
        assert_eq!(crate::outreach::on_subscriber(store, &stand.list, &ann, Some("https://fornax.test/blog")), 0);
        assert_eq!(crate::outreach::on_subscriber(store, &stand.list, &ann, Some("https://fornax.test/Demo?utm=x")), 1);
        assert_eq!(people(clicked), vec!["ann@buyer.test".to_string()]);

        // Someone who left the list is not taken in.
        let bob = stand.person("bob@buyer.test", "Bob");
        store.retire_subscriber(bob.id).unwrap();
        let bob = store.subscriber(bob.id).unwrap().unwrap();
        assert_eq!(crate::outreach::on_subscriber(store, &stand.list, &bob, Some("https://fornax.test/demo")), 0);
    }

    #[test]
    fn exports_of_other_services_say_who_is_still_subscribed() {
        let status = |csv: &str| {
            let (people, _) = crate::outreach::read_people(csv, 100);
            people.into_iter().map(|person| {
                let mut fields = person.vars;
                (person.email, person.name, moved_status(&mut fields), fields.keys().cloned().collect::<Vec<_>>())
            }).collect::<Vec<_>>()
        };
        // Mailchimp: separate files, the unsubscribed one carries UNSUB_TIME.
        let mailchimp = status("Email Address,First Name,Last Name,MEMBER_RATING,OPTIN_TIME,UNSUB_TIME,TAGS,City\n\
            ann@a.test,Ann,Lee,2,2024-01-01,,\"vip\",Oslo\n\
            bob@b.test,Bob,,1,2024-01-01,2025-02-02 10:00:00,,Rome\n");
        assert_eq!((mailchimp[0].1.as_str(), mailchimp[0].2), ("Ann Lee", Moved::Keep));
        assert_eq!(mailchimp[0].3, vec!["City".to_string(), "TAGS".to_string()], "the old service's bookkeeping is dropped");
        assert_eq!(mailchimp[1].2, Moved::Left);
        // Brevo: semicolons, capitals, a blacklist flag.
        let brevo = status("EMAIL;FIRSTNAME;LASTNAME;EMAIL_BLACKLISTED\nc@c.test;Cy;Day;No\nd@d.test;Di;Eve;Yes\n");
        assert_eq!((brevo[0].1.as_str(), brevo[0].2, brevo[1].2), ("Cy Day", Moved::Keep, Moved::Left));
        let fields = status("email,state,subscription\nm@m.test,Texas,Pro\n");
        assert_eq!((fields[0].2, fields[0].3.clone()), (Moved::Keep, vec!["state".to_string(), "subscription".to_string()]),
                   "a column named like a status but holding the person's own value stays a field");
        let screen = status("Email,Marketing emails\nk@k.test,Subscribed\nl@l.test,Blocklisted\n");
        assert_eq!((screen[0].2, screen[1].2), (Moved::Keep, Moved::Left), "Brevo's screen export says it in words");
        // Kit, MailerLite, listmonk, Sendy: a status column with their own words.
        let kit = status("email,first_name,status\ne@e.test,Ed,active\nf@f.test,Fay,cancelled\ng@g.test,Gil,bounced\nh@h.test,Hal,complained\n");
        assert_eq!(kit.iter().map(|row| row.2).collect::<Vec<_>>(), vec![Moved::Keep, Moved::Left, Moved::Bounced, Moved::Left]);
        // Mailchimp's cleaned file: CLEAN_TIME.
        let cleaned = status("Email Address,CLEAN_TIME\ni@i.test,2025-01-01\n");
        assert_eq!(cleaned[0].2, Moved::Bounced);
        // A plain list says nothing: everyone stays.
        let plain = status("email;name;city\nj@j.test;Jo;Kyiv\n");
        assert_eq!((plain[0].2, plain[0].3.clone()), (Moved::Keep, vec!["city".to_string()]));
    }
}
