// SPDX-License-Identifier: AGPL-3.0-only
//! Preparing an email for display.
//!
//! An email body is someone else's HTML that came from an unknown sender.
//! It cannot be shown as is: it may contain scripts, forms, links to
//! foreign resources and transparent pixels that tell the sender the email
//! was opened. Here it is brought into a safe form.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use mail_parser::{MessageParser, MimeHeaders};

use crate::imap::ImapConfig;
use crate::imap::pool::Session;
use crate::store::Store;
use crate::store::models::MessageFull;

/// An email ready for display.
#[derive(Debug, Clone, Default)]
pub struct RenderedMail {
    /// Cleaned HTML or escaped text.
    pub html: String,
    /// How many external images were blocked. More than zero means we show
    /// the user a line "the sender wanted to know that you opened the email".
    pub blocked_images: usize,
    pub attachments: Vec<Attachment>,
    /// The email came only as text, without an HTML version.
    pub plain_only: bool,
}

#[derive(Debug, Clone)]
pub struct Attachment {
    pub name: String,
    pub mime: String,
    pub size: usize,
    /// How the file can be dangerous, by name and content (`files.rs`).
    pub risk: crate::files::Risk,
}

/// An email file as it stands as a tile under the email and as a chip in the list
/// row: the part number (the file is served by it), name, type and size.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct ListedFile {
    #[serde(rename = "i")]
    pub index: usize,
    #[serde(rename = "n")]
    pub name: String,
    #[serde(rename = "m")]
    pub mime: String,
    #[serde(rename = "s")]
    pub size: usize,
    /// How the file can be dangerous, as a key (`files::Risk::key`). Emails
    /// recorded before the client learned to assess this have no such field;
    /// then the risk is taken by name alone.
    #[serde(rename = "r", default, skip_serializing_if = "String::is_empty")]
    pub risk: String,
}

impl ListedFile {
    /// How the file can be dangerous: what was recorded when the email was parsed, and where
    /// there is no record, what is visible from the name.
    pub fn risk(&self) -> crate::files::Risk {
        if self.risk.is_empty() { crate::files::by_name(&self.name) } else { crate::files::Risk::from_key(&self.risk) }
    }
}

/// The email files shown to the person: everything attached except
/// images the email shows itself in its text. One rule
/// both for the email and for the list: otherwise a chip in the row would lead to a file
/// that is not under the email.
pub fn listed_files(raw: &[u8]) -> Vec<ListedFile> {
    let Some(parsed) = MessageParser::default().parse(raw) else {
        return Vec::new();
    };
    let shown = parsed.body_html(0).map(|html| html.to_ascii_lowercase()).unwrap_or_default();

    parsed
        .attachments()
        .enumerate()
        .filter(|(_, part)| {
            !part.content_id().is_some_and(|id| {
                let id = id.trim_matches(['<', '>']).to_ascii_lowercase();
                !id.is_empty() && shown.contains(&format!("cid:{id}"))
            })
        })
        .map(|(index, part)| ListedFile {
            index,
            name: part.attachment_name().unwrap_or_default().to_string(),
            mime: part
                .content_type()
                .map(|c| format!("{}/{}", c.ctype(), c.subtype().unwrap_or("")))
                .unwrap_or_default(),
            size: part.contents().len(),
            risk: crate::files::by_content(part.attachment_name().unwrap_or_default(), part.contents()).key().to_string(),
        })
        .collect()
}

/// The same as a JSON string: that is how the file list is stored with the email in the index.
pub fn listed_files_json(raw: &[u8]) -> String {
    serde_json::to_string(&listed_files(raw)).unwrap_or_else(|_| "[]".into())
}

/// Where to put downloaded emails.
///
/// The folder is mandatory in the path: a UID is unique only within it, and without
/// the separation emails with the same numbers from different folders are written into one
/// file: an open email shows someone else's content.
pub fn body_dir(data_dir: &Path, account_id: i64, folder_id: i64) -> PathBuf {
    data_dir
        .join("bodies")
        .join(account_id.to_string())
        .join(folder_id.to_string())
}

/// A raw email from the disk cache, if it is there.
///
/// Separate from `load_raw` so that the caller can do without a connection to
/// the server: there is one per mailbox, and waiting for it for a file that is already
/// on disk is pointless.
pub fn cached_raw(message: &MessageFull) -> Option<Vec<u8>> {
    std::fs::read(message.body_path.as_ref()?).ok()
}

/// Serves a raw email: from the disk cache, and if it is not there, pulls it from the server.
///
/// The cache here is the main path, not a fallback: bodies are put on disk already
/// during sync, and opening an email usually does not go beyond the disk.
/// We go to the network only if there is no file: for example, the email came from an old
/// client version that did not save bodies.
pub async fn load_raw(
    store: &Store,
    data_dir: &Path,
    session: &mut Session,
    config: &ImapConfig,
    message: &MessageFull,
) -> Result<Vec<u8>> {
    if let Some(path) = &message.body_path {
        if let Ok(bytes) = std::fs::read(path) {
            return Ok(bytes);
        }
        // The file is gone: no problem, we will download it again now.
        tracing::warn!("cache of email {} is gone, fetching again", message.id);
    }

    let raw = session
        .fetch_raw(config, &message.folder_path, message.uid)
        .await?;

    let raw = raw.with_context(|| format!("the server did not give the email uid {}", message.uid))?;

    let dir = body_dir(data_dir, message.account_id, message.folder_id);
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{}.eml", message.uid));
    std::fs::write(&path, &raw)?;
    store.set_body_path(message.id, &path.to_string_lossy())?;

    Ok(raw)
}

/// Turns a raw email into safe HTML.
///
/// The parsing message comes as a ready string: this module does not know about
/// the interface language and must not.
pub fn render(raw: &[u8], show_images: bool, broken: &str) -> RenderedMail {
    let Some(parsed) = MessageParser::default().parse(raw) else {
        return RenderedMail {
            html: format!("<p class=\"mail-body__error\">{}</p>", escape(broken)),
            ..Default::default()
        };
    };

    let mut out = RenderedMail::default();

    for attachment in parsed.attachments() {
        out.attachments.push(Attachment {
            name: attachment
                .attachment_name()
                // No name means empty: how to call such a file on screen
                // is decided by whoever knows the person's language.
                .unwrap_or_default()
                .to_string(),
            mime: attachment
                .content_type()
                .map(|c| {
                    let sub = c.subtype().unwrap_or("");
                    format!("{}/{}", c.ctype(), sub)
                })
                .unwrap_or_default(),
            size: attachment.contents().len(),
            risk: crate::files::by_content(attachment.attachment_name().unwrap_or_default(), attachment.contents()),
        });
    }

    if let Some(html) = parsed.body_html(0) {
        let (safe, blocked) = sanitize(&html, show_images);
        out.html = safe;
        out.blocked_images = blocked;
        // The email came only as text, and the parser made markup from it.
        out.plain_only = parsed.html_part(0).is_none_or(|part| {
            !matches!(part.body, mail_parser::PartType::Html(_))
        });
    } else {
        // Only text. We escape it and keep the line breaks: otherwise
        // the email collapses into one sheet.
        let text = parsed.body_text(0).unwrap_or_default();
        out.plain_only = true;
        out.html = format!("<pre class=\"mail-body__plain\">{}</pre>", escape(&text));
    }

    out
}

/// A whole attachment: the content and what to call it when saving.
pub struct AttachmentFile {
    pub name: String,
    pub mime: String,
    pub bytes: Vec<u8>,
}

/// Gets an attachment by its number in the email.
///
/// A number, not a name: names in emails repeat, are sometimes empty and come
/// from an outsider: they can be used neither for addressing nor for building a file path.
pub fn attachment_at(raw: &[u8], index: usize) -> Option<AttachmentFile> {
    let parsed = MessageParser::default().parse(raw)?;
    let part = parsed.attachments().nth(index)?;

    let name = part
        .attachment_name()
        .map(sanitize_name)
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| format!("attachment-{}", index + 1));

    let mime = part
        .content_type()
        .map(|c| match c.subtype() {
            Some(sub) => format!("{}/{}", c.ctype(), sub),
            None => c.ctype().to_string(),
        })
        // An unknown type is served as a byte stream: the browser must not decide
        // by itself what to do with someone else's file.
        .unwrap_or_else(|| "application/octet-stream".into());

    Some(AttachmentFile {
        name,
        mime,
        bytes: part.contents().to_vec(),
    })
}

/// The email's calendar part, if there is one.
///
/// An invitation comes either as an `invite.ics` attachment or as a separate
/// `text/calendar` part with no name at all: the second is no less common, and
/// clients that look only for a file with an extension do not see invitations.
pub fn calendar_part(raw: &[u8]) -> Option<Vec<u8>> {
    calendar_part_inner(raw)
}

/// The icon of a reaction email, if the email is one.
///
/// A reaction in mail is an ordinary email with a special part: that is how
/// Gmail invented it, and others send it that way now. The rules are its own: a part of type
/// `text/vnd.google.email-reaction+json`, not as an attachment; it holds exactly
/// `{"version": 1, "emoji": "👍"}` with one icon; and the email replies to
/// exactly one email. If anything does not match, it is an ordinary email, and
/// it must be shown as an email: it has text for that case.
pub fn reaction_of(raw: &[u8]) -> Option<String> {
    let parsed = MessageParser::default().parse(raw)?;

    // A reaction must reply to one email: it is put on that one.
    let parents = parsed.in_reply_to().as_text_list()?;
    if parents.len() != 1 {
        return None;
    }

    let part = parsed.parts.iter().find(|part| {
        let typed = part
            .content_type()
            .map(|c| {
                c.ctype().eq_ignore_ascii_case("text")
                    && c.subtype()
                        .map(|s| s.eq_ignore_ascii_case("vnd.google.email-reaction+json"))
                        .unwrap_or(false)
            })
            .unwrap_or(false);
        let attached = part
            .content_disposition()
            .map(|d| d.ctype().eq_ignore_ascii_case("attachment"))
            .unwrap_or(false);
        typed && !attached
    })?;

    let body: serde_json::Value = serde_json::from_slice(part.contents()).ok()?;
    // The version is exactly the integer 1: the string "1" and the number 1.0 are not our case.
    if body.get("version").and_then(|v| v.as_i64()) != Some(1) {
        return None;
    }
    let emoji = body.get("emoji")?.as_str()?.trim();
    single_emoji(emoji).then(|| emoji.to_string())
}

/// Whether this is one icon.
///
/// A reaction is exactly one emoji, not a word and not three icons in a row: otherwise
/// anything could be sent as a "reaction", and it would stand under the
/// email instead of arriving as an email. One icon is a base to
/// which modifiers (style, skin tone) and other
/// bases through a joiner may be attached: "family" and "flag" are one icon too.
pub fn single_emoji(text: &str) -> bool {
    let chars: Vec<u32> = text.chars().map(|c| c as u32).collect();
    if chars.is_empty() || chars.len() > 12 {
        return false;
    }

    let regional = |c: u32| (0x1F1E6..=0x1F1FF).contains(&c);
    // A country flag is a pair of indicator letters.
    if chars.len() == 2 && regional(chars[0]) && regional(chars[1]) {
        return true;
    }

    let base = |c: u32| {
        !regional(c)
            && matches!(
                c,
                0x00A9 | 0x00AE | 0x203C | 0x2049 | 0x2122 | 0x2139
                    | 0x2194..=0x21AA
                    | 0x231A..=0x23FF
                    | 0x24C2
                    | 0x25AA..=0x25FE
                    | 0x2600..=0x27BF
                    | 0x2934..=0x2935
                    | 0x2B05..=0x2B55
                    | 0x3030 | 0x303D | 0x3297 | 0x3299
                    | 0x1F000..=0x1FAFF
            )
    };
    // What modifies a base and is not an icon itself: "draw
    // as a picture", skin tone, the letters of regional flags.
    let trailer = |c: u32| matches!(c, 0xFE0F | 0x1F3FB..=0x1F3FF | 0xE0020..=0xE007F);

    let mut at = 0;
    loop {
        if at >= chars.len() || !base(chars[at]) {
            return false;
        }
        at += 1;
        while at < chars.len() && trailer(chars[at]) {
            at += 1;
        }
        if at == chars.len() {
            return true;
        }
        // Further on, only a joiner and the next base.
        if chars[at] != 0x200D {
            return false;
        }
        at += 1;
    }
}

fn calendar_part_inner(raw: &[u8]) -> Option<Vec<u8>> {
    let parsed = MessageParser::default().parse(raw)?;

    let is_calendar = |part: &mail_parser::MessagePart<'_>| -> bool {
        let by_type = part
            .content_type()
            .map(|c| {
                c.ctype().eq_ignore_ascii_case("text")
                    && c.subtype()
                        .map(|s| s.eq_ignore_ascii_case("calendar"))
                        .unwrap_or(false)
            })
            .unwrap_or(false);

        let by_name = part
            .attachment_name()
            .map(|n| n.to_ascii_lowercase().ends_with(".ics"))
            .unwrap_or(false);

        by_type || by_name
    };

    parsed
        .parts
        .iter()
        .find(|part| is_calendar(part))
        .map(|part| part.contents().to_vec())
}

/// A file name from an email is an untrusted source. We remove everything that could be used
/// to get out of the folder or forge the response header.
fn sanitize_name(raw: &str) -> String {
    raw.chars()
        .map(|c| match c {
            '/' | '\\' | '\r' | '\n' | '"' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect::<String>()
        .trim()
        .trim_start_matches('.')
        .chars()
        .take(120)
        .collect()
}

/// The email text without markup, for the quote in a reply.
///
/// First we try the text version: the sender wrote it themselves, and it is already
/// laid out for reading. HTML is parsed only if there is no text part:
/// text pulled out of a layout is always worse.
pub fn plain_text(raw: &[u8]) -> String {
    let Some(parsed) = MessageParser::default().parse(raw) else {
        return String::new();
    };

    if let Some(text) = parsed.body_text(0) {
        return text.trim().to_string();
    }

    parsed
        .body_html(0)
        .map(|html| strip_tags(&html))
        .unwrap_or_default()
}

/// A rough conversion of HTML to text: remove tags, expand entities,
/// collapse empty lines. That is enough for a quote.
pub fn strip_tags(html: &str) -> String {
    let mut out = String::with_capacity(html.len() / 2);
    let mut inside = false;

    for ch in html.chars() {
        match ch {
            '<' => inside = true,
            '>' => {
                inside = false;
                out.push(' ');
            }
            c if !inside => out.push(c),
            _ => {}
        }
    }

    let text = out
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"");

    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Cleans an email's HTML.
///
/// The allow list is deliberately narrow. Everything not listed is cut out:
/// scripts, styles, forms, iframes, event handlers. Leaks also went through `style` and
/// `srcset`, so they are not there.
fn sanitize(html: &str, show_images: bool) -> (String, usize) {
    use std::collections::{HashMap, HashSet};

    let mut builder = ammonia::Builder::default();

    builder
        .tags(HashSet::from([
            "p", "br", "div", "span", "a", "b", "strong", "i", "em", "u", "s",
            "h1", "h2", "h3", "h4", "h5", "h6", "ul", "ol", "li", "dl", "dt", "dd",
            "blockquote", "pre", "code", "hr", "table", "thead", "tbody", "tfoot",
            "tr", "td", "th", "caption", "img", "figure", "figcaption", "small", "sup", "sub",
        ]))
        .clean_content_tags(HashSet::from(["script", "style", "head", "title", "form", "iframe"]))
        .generic_attributes(HashSet::from(["dir", "lang", "align"]))
        .tag_attributes(HashMap::from([
            ("a", HashSet::from(["href", "title"])),
            ("img", HashSet::from(["src", "alt", "title", "width", "height"])),
            ("td", HashSet::from(["colspan", "rowspan"])),
            ("th", HashSet::from(["colspan", "rowspan"])),
        ]))
        // Links open in a new tab, and the referrer is cut off: otherwise a foreign
        // site would learn our instance's address.
        .link_rel(Some("noopener noreferrer nofollow"))
        .url_schemes(HashSet::from(["http", "https", "mailto", "tel", "cid"]));

    let cleaned = builder.clean(html).to_string();

    if show_images {
        return (cleaned, 0);
    }

    block_images(&cleaned)
}

/// A laid-out email, ready to go into a window without permissions.
pub struct Framed {
    /// The whole document: the content of the `srcdoc` attribute.
    pub document: String,
    /// How many external images were not loaded.
    pub blocked_images: usize,
}

/// Prepares an email for display in its own layout.
///
/// A newsletter, a receipt, a shop invoice are laid out with tables, colour and
/// sizes. The narrow cleaning we show simple emails with
/// cuts all of that out, and the email falls apart into a column of text with
/// images mixed in. Here the layout is kept, and safety
/// rests not on cutting but on three locks at once:
///
///   * the email is drawn in a window without permissions (`iframe sandbox`): no scripts,
///     no forms, no navigation outside, and its styles do not reach the interface;
///   * inside the window there is its own policy: nothing may go to the network except images,
///     and those only after "show images"; backgrounds from styles are under the same
///     ban, so a tracking pixel will not hide in CSS either;
///   * active content (scripts, forms, nested windows, objects)
///     is cut out here too, before any display.
///
/// `None` means the email is simple: it has no layout of its own, and it reads
/// better in our font and our theme.
pub fn frame(raw: &[u8], message_id: i64, show_images: bool) -> Option<Framed> {
    let parsed = MessageParser::default().parse(raw)?;
    let part = parsed.html_part(0)?;
    let mail_parser::PartType::Html(html) = &part.body else {
        return None;
    };

    if !looks_designed(html) {
        return None;
    }

    let cleaned = sanitize_rich(html);
    let (body, blocked) = if show_images {
        (cleaned, 0)
    } else {
        let (body, in_tags) = block_images(&cleaned);
        let in_styles = remote_urls_in_css(&body);
        (body, in_tags + in_styles)
    };
    let body = link_cids(&body, message_id);

    Some(Framed {
        document: frame_document(&body, show_images),
        blocked_images: blocked,
    })
}

/// Whether the email has its own layout.
///
/// Tables, backgrounds and media queries are signs of an assembled email. An email
/// typed by a person in a mail program does not contain them: it has paragraphs,
/// and it is better off in our layout.
fn looks_designed(html: &str) -> bool {
    let lower = html.to_ascii_lowercase();
    ["<table", "bgcolor=", "<center", "@media"]
        .iter()
        .any(|mark| lower.contains(mark))
}

/// Cleans a laid-out email, keeping the layout.
fn sanitize_rich(html: &str) -> String {
    use std::borrow::Cow;
    use std::collections::{HashMap, HashSet};

    // The cleaning returns only the `body` content, while the email's background and margins are often
    // set exactly on it. We turn it into an ordinary block, and its attributes
    // go through cleaning on a par with the rest.
    let html = swap_tag(&swap_tag(html, "<body", "<div"), "</body", "</div");

    let mut builder = ammonia::Builder::default();
    builder
        .tags(HashSet::from([
            "p", "br", "div", "span", "a", "b", "strong", "i", "em", "u", "s", "strike", "del",
            "ins", "h1", "h2", "h3", "h4", "h5", "h6", "ul", "ol", "li", "dl", "dt", "dd",
            "blockquote", "pre", "code", "hr", "table", "thead", "tbody", "tfoot", "tr", "td",
            "th", "caption", "col", "colgroup", "img", "figure", "figcaption", "small", "big",
            "sup", "sub", "font", "center", "style", "abbr", "address", "cite", "q", "section",
            "article", "header", "footer", "main", "nav", "aside",
        ]))
        // What is cut out together with its content: text from inside these tags would
        // end up as garbage on the page.
        .clean_content_tags(HashSet::from([
            "script", "title", "form", "iframe", "object", "embed", "noscript", "template",
            "svg", "math", "select", "textarea", "button", "audio", "video", "canvas",
        ]))
        .generic_attributes(HashSet::from([
            "style", "class", "dir", "lang", "align", "valign", "bgcolor", "background", "width",
            "height", "border", "cellpadding", "cellspacing", "color", "face", "size", "title",
            "nowrap",
        ]))
        .tag_attributes(HashMap::from([
            ("a", HashSet::from(["href"])),
            ("img", HashSet::from(["src", "alt", "hspace", "vspace"])),
            ("td", HashSet::from(["colspan", "rowspan"])),
            ("th", HashSet::from(["colspan", "rowspan"])),
            ("col", HashSet::from(["span"])),
            ("colgroup", HashSet::from(["span"])),
            ("ol", HashSet::from(["start", "type"])),
            ("ul", HashSet::from(["type"])),
        ]))
        .link_rel(Some("noopener noreferrer nofollow"))
        .url_schemes(HashSet::from(["http", "https", "mailto", "tel", "cid", "data"]))
        .attribute_filter(|element, attribute, value| {
            let low = value.trim_start().to_ascii_lowercase();
            match (element, attribute) {
                // `data:` fits only an image and only as an image:
                // a link with such an address would open someone else's document.
                ("img", "src") if low.starts_with("data:") => {
                    low.starts_with("data:image/").then_some(Cow::Borrowed(value))
                }
                (_, "href") if low.starts_with("data:") || low.starts_with("cid:") => None,
                (_, "src") if low.starts_with("data:") => None,
                // A background attribute is an address too, although the library does not think so.
                (_, "background") => (low.starts_with("http://")
                    || low.starts_with("https://")
                    || low.starts_with("cid:"))
                .then_some(Cow::Borrowed(value)),
                _ => Some(Cow::Borrowed(value)),
            }
        });

    builder.clean(&html).to_string()
}

/// Changes a tag name case-insensitively: `<BODY` → `<div`.
fn swap_tag(html: &str, from: &str, to: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let mut out = String::with_capacity(html.len());
    let mut rest = 0;

    while let Some(pos) = lower[rest..].find(from) {
        let at = rest + pos;
        let after = at + from.len();
        // Only a whole name: `<bodybuilder>` is not a `body` tag.
        let whole = lower[after..]
            .chars()
            .next()
            .is_none_or(|c| c == '>' || c == '/' || c.is_whitespace());
        out.push_str(&html[rest..at]);
        out.push_str(if whole { to } else { &html[at..after] });
        rest = after;
    }

    out.push_str(&html[rest..]);
    out
}

/// How many times the email's styles ask for an image from the network.
fn remote_urls_in_css(html: &str) -> usize {
    let lower = html.to_ascii_lowercase();
    lower
        .match_indices("url(")
        .filter(|(at, _)| {
            let rest = lower[at + 4..].trim_start_matches([' ', '"', '\'', '&']);
            // A quote inside an attribute comes as the `&quot;` entity.
            let rest = rest.strip_prefix("quot;").unwrap_or(rest);
            rest.starts_with("http") || rest.starts_with("//")
        })
        .count()
}

/// Turns links to embedded images (`cid:…`) into addresses at which
/// we serve them ourselves. The browser does not know the `cid:` scheme, and without this, images
/// embedded right in the email were not shown at all.
pub fn link_cids(html: &str, message_id: i64) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = html;

    while let Some(pos) = find_ignore_case(rest, "cid:") {
        let (before, tail) = rest.split_at(pos);
        out.push_str(before);

        // Only what stands at the start of a value counts as a link: right
        // after a quote, a bracket or an equals sign. The word "cid:" in the middle of
        // the email text must not be touched.
        let starts_value = before.ends_with(['"', '\'', '(', '=']) || before.ends_with("&quot;");
        if !starts_value {
            out.push_str(&tail[..4]);
            rest = &tail[4..];
            continue;
        }

        let name = &tail[4..];
        let end = name
            .find(['"', '\'', ')', '>', ' ', '&'])
            .unwrap_or(name.len());
        out.push_str(&format!("/message/{message_id}/cid/{}", encode_path(&name[..end])));
        rest = &name[end..];
    }

    out.push_str(rest);
    out
}

fn find_ignore_case(haystack: &str, needle: &str) -> Option<usize> {
    haystack.to_ascii_lowercase().find(needle)
}

fn encode_path(value: &str) -> String {
    let mut out = String::with_capacity(value.len() * 3);
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'@' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// Builds the document for the email window.
fn frame_document(body: &str, show_images: bool) -> String {
    // Own images (embedded in the email) are always visible: there is no need to
    // go to the sender for them. Foreign ones only with permission.
    let images = if show_images {
        "'self' data: https: http:"
    } else {
        "'self' data:"
    };

    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\">\
         <meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; \
         style-src 'unsafe-inline'; img-src {images}; font-src 'none'; media-src 'none'; \
         form-action 'none'; base-uri 'none'\">\
         <meta name=\"referrer\" content=\"no-referrer\"><base target=\"_blank\">\
         <style>html{{color-scheme:light}}\
         body{{margin:0;padding:0;background:#fff;color:#1a1a1a;\
         font:15px/1.5 -apple-system,\"Segoe UI\",Roboto,Helvetica,Arial,sans-serif;\
         overflow-wrap:break-word}}\
         img{{max-width:100%}}a{{color:#1a55d6}}</style>\
         </head><body>{body}</body></html>"
    )
}

/// An image embedded in the email and named in its markup by `cid:`.
pub fn inline_image(raw: &[u8], cid: &str) -> Option<AttachmentFile> {
    let parsed = MessageParser::default().parse(raw)?;
    let wanted = cid.trim_matches(['<', '>']);

    let part = parsed.parts.iter().find(|part| {
        part.content_id()
            .is_some_and(|id| id.trim_matches(['<', '>']) == wanted)
    })?;

    let mime = part.content_type().map(|c| match c.subtype() {
        Some(sub) => format!("{}/{}", c.ctype(), sub).to_ascii_lowercase(),
        None => c.ctype().to_ascii_lowercase(),
    })?;

    // Only raster images. SVG is a document with scripts inside, and
    // there is no point serving anything else at such an address.
    if !mime.starts_with("image/") || mime.contains("svg") {
        return None;
    }

    Some(AttachmentFile {
        name: String::new(),
        mime,
        bytes: part.contents().to_vec(),
    })
}

/// The numbers of attachments the email shows itself, as an image in the text.
///
/// They have no business in the attachment list: the person already sees them, and a tile
/// "image001.png" under every email with a logo in the signature is noise.
pub fn inline_indexes(raw: &[u8]) -> Vec<usize> {
    let Some(parsed) = MessageParser::default().parse(raw) else {
        return Vec::new();
    };
    let Some(html) = parsed.body_html(0) else {
        return Vec::new();
    };
    let lower = html.to_ascii_lowercase();

    parsed
        .attachments()
        .enumerate()
        .filter(|(_, part)| {
            part.content_id().is_some_and(|id| {
                let id = id.trim_matches(['<', '>']).to_ascii_lowercase();
                !id.is_empty() && lower.contains(&format!("cid:{id}"))
            })
        })
        .map(|(index, _)| index)
        .collect()
}

/// Replaces `src` on images with `data-src`.
///
/// Until the user presses "show images", not a single external request
/// leaves. That is the protection against transparent pixels: the sender learns
/// neither the fact of opening, nor the time, nor the IP.
fn block_images(html: &str) -> (String, usize) {
    let mut out = String::with_capacity(html.len() + 64);
    let mut blocked = 0;
    let mut rest = html;

    while let Some(pos) = rest.find("<img") {
        let (before, tail) = rest.split_at(pos);
        out.push_str(before);

        let Some(end) = tail.find('>') else {
            out.push_str(tail);
            return (out, blocked);
        };

        let (tag, after) = tail.split_at(end + 1);

        // Embedded images (cid: and data:) are inside the email itself and
        // do not go outside: there is no point hiding them.
        let local = ["src=\"cid:", "src='cid:", "src=\"data:", "src='data:", "src=\"/message/"]
            .iter()
            .any(|mark| tag.contains(mark));
        if local {
            out.push_str(tag);
        } else if tag.contains("src=") {
            out.push_str(&tag.replacen("src=", "data-blocked-src=", 1));
            blocked += 1;
        } else {
            out.push_str(tag);
        }

        rest = after;
    }

    out.push_str(rest);
    (out, blocked)
}

pub fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// A human-readable file size.
///
/// The units come from the dictionary: a Russian "KB" in the middle of an English interface
/// looks like a typo, not like care.
pub fn human_size(bytes: usize, dict: &std::collections::HashMap<String, String>) -> String {
    const KB: usize = 1024;
    const MB: usize = KB * 1024;

    let unit = |key: &str, fallback: &str| -> String {
        dict.get(key).cloned().unwrap_or_else(|| fallback.into())
    };

    match bytes {
        0..=1023 => format!("{bytes} {}", unit("size_b", "B")),
        b if b < MB => format!("{:.0} {}", b as f64 / KB as f64, unit("size_kb", "KB")),
        b => format!("{:.1} {}", b as f64 / MB as f64, unit("size_mb", "MB")),
    }
}


/// The address the sender asks to be notified at about reading.
///
/// Empty means they do not ask. There are two headers: mail programs understand the old one,
/// servers the new one, and both occur.
/// To whom the email went as a blind copy, from one's own copy in "Sent".
/// Other people's emails never have this line.
pub fn bcc_line(raw: &[u8]) -> String {
    MessageParser::default()
        .parse_headers(raw)
        .and_then(|parsed| {
            parsed.bcc().map(|list| {
                list.iter()
                    .filter_map(|addr| addr.address().map(str::to_string))
                    .collect::<Vec<_>>()
                    .join(", ")
            })
        })
        .unwrap_or_default()
}

pub fn receipt_address(raw: &[u8]) -> String {
    let Some(parsed) = MessageParser::default().parse(raw) else {
        return String::new();
    };

    for name in ["disposition-notification-to", "return-receipt-to"] {
        if let Some(value) = parsed.header_raw(name) {
            let value = value.trim();
            // We take what is in angle brackets, otherwise the whole string.
            let addr = match (value.find('<'), value.find('>')) {
                (Some(open), Some(close)) if close > open => &value[open + 1..close],
                _ => value,
            };
            if addr.contains('@') {
                return addr.trim().to_string();
            }
        }
    }

    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn letter(html: &str) -> Vec<u8> {
        format!(
            "From: a@example.test\r\nTo: b@example.test\r\nSubject: x\r\nMIME-Version: 1.0\r\n\
             Content-Type: text/html; charset=utf-8\r\n\r\n{html}"
        )
        .into_bytes()
    }

    #[test]
    fn a_simple_email_gets_no_window() {
        let raw = letter("<div dir=\"ltr\">Hi!<br>How are you?</div>");
        assert!(frame(&raw, 1, false).is_none());
    }

    #[test]
    fn a_laid_out_email_keeps_its_layout_and_loses_the_active_parts() {
        let raw = letter(
            "<html><head><title>Advert</title><style>.btn{color:#fff}</style></head>\
             <body bgcolor=\"#f4f4f4\" style=\"margin:0\">\
             <table width=\"600\" cellpadding=\"0\"><tr><td style=\"padding:8px\" class=\"btn\">Price</td></tr></table>\
             <script>alert(1)</script><form action=\"https://evil.test\"><input name=\"p\"></form>\
             <iframe src=\"https://evil.test\"></iframe><a href=\"javascript:alert(1)\" onclick=\"x()\">click</a>\
             </body></html>",
        );
        let doc = frame(&raw, 7, false).expect("the email is laid out").document;

        // The layout is in place: the table, its sizes, inline and block styles, the body background.
        assert!(doc.contains("<table width=\"600\" cellpadding=\"0\">"));
        assert!(doc.contains("style=\"padding:8px\""));
        assert!(doc.contains(".btn{color:#fff}"));
        assert!(doc.contains("bgcolor=\"#f4f4f4\""));

        // Nothing active: no script, no form, no nested window, no handler.
        for bad in ["<script", "alert(1)", "<form", "<input", "<iframe", "onclick", "javascript:", "Advert"] {
            assert!(!doc.contains(bad), "left in the window: {bad}");
        }

        // The window's own policy stands first, before the email content.
        let policy = doc.find("Content-Security-Policy").unwrap();
        assert!(policy < doc.find("<table").unwrap());
        assert!(doc.contains("default-src 'none'"));
    }

    #[test]
    fn foreign_images_wait_for_permission_and_embedded_ones_show_at_once() {
        let raw = letter(
            "<table><tr><td style=\"background:url(https://track.test/p.gif)\">\
             <img src=\"https://cdn.test/logo.png\" width=\"80\"><img src=\"cid:logo@mail\">\
             </td></tr></table>",
        );

        let closed = frame(&raw, 9, false).unwrap();
        assert_eq!(closed.blocked_images, 2, "an image tag and a background in styles");
        assert!(closed.document.contains("data-blocked-src=\"https://cdn.test/logo.png\""));
        assert!(closed.document.contains("src=\"/message/9/cid/logo@mail\""));
        assert!(closed.document.contains("img-src 'self' data:;"));

        let open = frame(&raw, 9, true).unwrap();
        assert_eq!(open.blocked_images, 0);
        assert!(open.document.contains("src=\"https://cdn.test/logo.png\""));
        assert!(open.document.contains("img-src 'self' data: https: http:;"));
    }

    #[test]
    fn a_link_to_an_embedded_image_changes_only_in_an_address() {
        let html = "<p>Number cid: 42 in the text.</p><img src=\"cid:image001.png@01DA$7F\">\
                    <td background=\"cid:bg\" style=\"background:url(cid:bg) no-repeat\">";
        let out = link_cids(html, 3);
        assert!(out.contains("Number cid: 42 in the text."));
        assert!(out.contains("src=\"/message/3/cid/image001.png@01DA%247F\""));
        assert!(out.contains("background=\"/message/3/cid/bg\""));
        assert!(out.contains("url(/message/3/cid/bg) no-repeat"));
    }

    #[test]
    fn an_embedded_image_is_found_by_name_and_only_an_image() {
        let raw = b"From: a@example.test\r\nSubject: x\r\nMIME-Version: 1.0\r\n\
            Content-Type: multipart/related; boundary=\"b\"\r\n\r\n\
            --b\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<img src=\"cid:pic@x\">\r\n\
            --b\r\nContent-Type: image/png\r\nContent-ID: <pic@x>\r\nContent-Transfer-Encoding: base64\r\n\r\niVBORw0KGgo=\r\n\
            --b\r\nContent-Type: text/html\r\nContent-ID: <page@x>\r\n\r\n<script>1</script>\r\n\
            --b--\r\n";

        let image = inline_image(raw, "pic@x").expect("the image is found");
        assert_eq!(image.mime, "image/png");
        assert!(inline_image(raw, "page@x").is_none(), "not an image is not served at this address");
        assert!(inline_image(raw, "no@such").is_none());
        assert_eq!(inline_indexes(raw), vec![0]);
    }

    #[test]
    fn the_body_tag_changes_whole_and_case_insensitively() {
        assert_eq!(swap_tag("<BODY bgcolor=red>x</body>", "<body", "<div"), "<div bgcolor=red>x</body>");
        assert_eq!(swap_tag("<bodybuilder>", "<body", "<div"), "<bodybuilder>");
    }

    /// A reaction email as Gmail sends it: three forms of one email.
    fn reaction_letter(part: &str, head: &str) -> Vec<u8> {
        format!(
            "From: Tom <tom@partner.test>\r\nTo: derek@fornax.test\r\nSubject: Re: Contract\r\n{head}\
             MIME-Version: 1.0\r\nContent-Type: multipart/alternative; boundary=\"b\"\r\n\r\n\
             --b\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n👍\r\n\r\nTom reacted via Gmail\r\n\
             --b\r\n{part}\r\n\
             --b\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<p>👍</p>\r\n--b--\r\n"
        )
        .into_bytes()
    }

    const ONE_PARENT: &str = "In-Reply-To: <ours@fornax.test>\r\n";

    #[test]
    fn a_reaction_is_recognised_by_the_email_part_and_only_by_the_rules() {
        let part = |json: &str| format!("Content-Type: text/vnd.google.email-reaction+json; charset=utf-8\r\n\r\n{json}");

        let good = reaction_letter(&part(r#"{"version": 1, "emoji": "👍"}"#), ONE_PARENT);
        assert_eq!(reaction_of(&good).as_deref(), Some("👍"));
        // The order of fields and extra fields do not get in the way.
        let extra = reaction_letter(&part(r#"{"emoji":"🎉","version":1,"note":"x"}"#), ONE_PARENT);
        assert_eq!(reaction_of(&extra).as_deref(), Some("🎉"));

        // A foreign version, not an icon, emptiness, broken JSON: an ordinary email.
        for bad in [
            r#"{"version": 2, "emoji": "👍"}"#,
            r#"{"version": "1", "emoji": "👍"}"#,
            r#"{"version": 1, "emoji": "thanks"}"#,
            r#"{"version": 1, "emoji": "👍👍"}"#,
            r#"{"version": 1, "emoji": ""}"#,
            r#"{"version": 1}"#,
            r#"{"emoji": "👍"}"#,
            "not json",
        ] {
            assert!(reaction_of(&reaction_letter(&part(bad), ONE_PARENT)).is_none(), "{bad}");
        }

        // A reaction must reply to exactly one email.
        let json = part(r#"{"version": 1, "emoji": "👍"}"#);
        assert!(reaction_of(&reaction_letter(&json, "")).is_none());
        assert!(reaction_of(&reaction_letter(&json, "In-Reply-To: <a@x.test> <b@x.test>\r\n")).is_none());

        // The same part as an attachment is not a reaction: that way it could be slipped in as a file.
        let attached = "Content-Type: text/vnd.google.email-reaction+json\r\nContent-Disposition: attachment; filename=\"r.json\"\r\n\r\n{\"version\": 1, \"emoji\": \"👍\"}";
        assert!(reaction_of(&reaction_letter(attached, ONE_PARENT)).is_none());

        // And an ordinary email does not become a reaction.
        assert!(reaction_of(b"From: a@x.test\r\nIn-Reply-To: <ours@fornax.test>\r\nSubject: x\r\n\r\n\xF0\x9F\x91\x8D").is_none());
    }

    #[test]
    fn one_icon_differs_from_a_word_and_from_several() {
        for one in ["👍", "❤️", "🎉", "✅", "👍🏽", "👨‍👩‍👧", "🇷🇺", "☀️", "™️", "🏴󠁧󠁢󠁥󠁮󠁧󠁿"] {
            assert!(single_emoji(one), "{one} not accepted");
        }
        for not_one in ["", "ok", "👍👍", "👍 ", "a👍", "1️⃣x", "👍🎉", "thanks", "<b>", "‍", "️", "🇷"] {
            assert!(!single_emoji(not_one), "{not_one:?} accepted");
        }
        // A long chain of joiners is no longer an icon but a way to smuggle text.
        assert!(!single_emoji(&"👍\u{200D}".repeat(8)));
    }

    #[test]
    fn email_files_are_listed_without_images_from_the_text() {
        let raw = b"From: a@x.test\r\nSubject: files\r\nMIME-Version: 1.0\r\n\
Content-Type: multipart/mixed; boundary=\"m\"\r\n\r\n\
--m\r\nContent-Type: multipart/related; boundary=\"r\"\r\n\r\n\
--r\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<p>logo <img src=\"cid:logo@x\"></p>\r\n\
--r\r\nContent-Type: image/png\r\nContent-ID: <logo@x>\r\nContent-Disposition: inline; filename=\"logo.png\"\r\n\r\nPNGDATA\r\n\
--r--\r\n\
--m\r\nContent-Type: application/pdf; name=\"invoice.pdf\"\r\nContent-Disposition: attachment; filename=\"invoice.pdf\"\r\n\r\n%PDF-1.4\r\n\
--m--\r\n";
        let files = listed_files(raw);
        assert_eq!(files.len(), 1, "{files:?}");
        assert_eq!((files[0].name.as_str(), files[0].mime.as_str()), ("invoice.pdf", "application/pdf"));
        // The part number is the one by which the file is served: an image from the text
        // takes one, although it is not in the list.
        assert_eq!(files[0].index, 1);

        let json = listed_files_json(raw);
        assert!(json.contains("\"n\":\"invoice.pdf\"") && !json.contains("logo.png"), "{json}");
        // A safe file has nothing recorded about risk: the record does not grow.
        assert!(!json.contains("\"r\""), "{json}");
        assert_eq!(listed_files_json(b"From: a@x.test\r\nSubject: none\r\n\r\ntext"), "[]");
    }

    #[test]
    fn a_file_risk_is_recorded_with_the_email_and_read_from_old_records() {
        // A Windows program under an image name, a program under its own name,
        // a page and an ordinary document.
        let mut program = vec![0u8; 0x80];
        program[..2].copy_from_slice(b"MZ");
        program[0x3C] = 0x40;
        program[0x40..0x44].copy_from_slice(b"PE\0\0");
        let encoded = {
            use base64::Engine as _;
            base64::engine::general_purpose::STANDARD.encode(&program)
        };
        let raw = format!(
            "From: a@x.test\r\nSubject: files\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"m\"\r\n\r\n\
--m\r\nContent-Type: text/plain\r\n\r\nsee attachments\r\n\
--m\r\nContent-Type: image/jpeg; name=\"photo.jpg\"\r\nContent-Disposition: attachment; filename=\"photo.jpg\"\r\nContent-Transfer-Encoding: base64\r\n\r\n{encoded}\r\n\
--m\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=\"setup.exe\"\r\n\r\nnot really\r\n\
--m\r\nContent-Type: text/html\r\nContent-Disposition: attachment; filename=\"login.html\"\r\n\r\n<html></html>\r\n\
--m\r\nContent-Type: application/pdf\r\nContent-Disposition: attachment; filename=\"invoice.pdf\"\r\n\r\n%PDF-1.4\r\n\
--m--\r\n"
        );
        let files = listed_files(raw.as_bytes());
        let risks: Vec<(&str, &str)> = files.iter().map(|file| (file.name.as_str(), file.risk.as_str())).collect();
        assert_eq!(risks, vec![("photo.jpg", "disguised"), ("setup.exe", "program"), ("login.html", "page"), ("invoice.pdf", "")]);
        assert!(files.iter().all(|file| file.risk().key() == file.risk));

        // In an open email: the same, by the same rules.
        let shown = render(raw.as_bytes(), false, "");
        let open: Vec<&str> = shown.attachments.iter().map(|file| file.risk.key()).collect();
        assert_eq!(open, vec!["disguised", "program", "page", ""]);

        // A record made before risk started being recorded has none of it
        // at all: then we judge by name. A program under an image name cannot
        // be recognised that way, one named as a program can.
        let old: Vec<ListedFile> = serde_json::from_str(r#"[{"i":0,"n":"photo.jpg","m":"image/jpeg","s":128},{"i":1,"n":"setup.exe","m":"application/octet-stream","s":10}]"#).unwrap();
        assert_eq!((old[0].risk().key(), old[1].risk().key()), ("", "program"));
        // And back: a record with risk survives saving and reading.
        let back: Vec<ListedFile> = serde_json::from_str(&listed_files_json(raw.as_bytes())).unwrap();
        assert_eq!(back, files);
    }
}
