// SPDX-License-Identifier: AGPL-3.0-only
//! Sending an email.
//!
//! There are two separate things here, and they must not be confused. The first is assembling the email:
//! headers, encodings, body. The second is handing it over to the server. They are separated
//! because an assembled email is needed twice: it leaves over SMTP and, byte for byte,
//! goes into "Sent" through IMAP APPEND. If assembly lived
//! inside sending, the folder would hold a second, slightly different copy of the email,
//! with another Message-ID and another date.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use mail_builder::MessageBuilder;
use mail_builder::headers::address::Address;
use mail_send::{Credentials, SmtpClientBuilder};
use tokio::io::{AsyncRead, AsyncWrite};

use crate::imap::tls;
use crate::store::models::Security;

/// A refusal the person will see when sending an email.
///
/// A separate type, not a string: the reason is shown in the editor in the interface
/// language, and written to the log as is. While reasons were strings,
/// the English interface answered in Russian that the recipient address does not look like an address.
#[derive(Debug, Clone, thiserror::Error)]
pub enum SendError {
    #[error("the sender address does not look like an address: {0}")]
    BadFrom(String),
    #[error("the recipient address does not look like an address: {0}")]
    BadAddress(String),
    #[error("no recipient is specified")]
    Nobody,
    #[error("the sender mailbox was not found")]
    NoAccount,
    #[error("no right to send from this mailbox")]
    NoRights,
    #[error("no own key for {0}: nothing to sign with")]
    NoOwnKey(String),
    #[error("no public key for {0}")]
    NoKey(String),
    #[error("the sending time is not set or has already passed")]
    When,
    #[error("the attachments weigh more than allowed")]
    HeavyFiles,
    #[error("an attachment could not be read in full")]
    FileRead,
    #[error("attachments cannot be encrypted: they would leave in the clear")]
    EncryptedFiles,
    #[error("images from the text do not go with a signed or encrypted email")]
    PlainPictures,
}

impl SendError {
    /// The reason in the interface language. The dictionary key is `send_error_*`,
    /// the detail (an address) is put in place of `{x}`.
    pub fn localized(&self, dict: &std::collections::HashMap<String, String>) -> String {
        let (key, detail) = match self {
            Self::BadFrom(addr) => ("send_error_from", addr.as_str()),
            Self::BadAddress(addr) => ("send_error_address", addr.as_str()),
            Self::Nobody => ("send_error_nobody", ""),
            Self::NoAccount => ("send_error_account", ""),
            Self::NoRights => ("send_error_rights", ""),
            Self::NoOwnKey(addr) => ("send_error_no_own_key", addr.as_str()),
            Self::NoKey(addr) => ("send_error_no_key", addr.as_str()),
            Self::When => ("send_error_when", ""),
            Self::HeavyFiles => ("send_error_heavy", ""),
            Self::FileRead => ("send_error_file", ""),
            Self::EncryptedFiles => ("send_error_encrypted_files", ""),
            Self::PlainPictures => ("send_error_plain_pictures", ""),
        };

        match dict.get(key) {
            Some(text) => text.replace("{x}", detail),
            // The dictionary lags behind: we show it as in the log: better a reason
            // in the wrong language than an empty string.
            None => self.to_string(),
        }
    }
}

/// Where and how to hand over the email.
#[derive(Debug, Clone)]
pub struct SmtpConfig {
    pub host: String,
    pub port: u16,
    pub security: Security,
    pub user: String,
    /// The password, or, when signing in by permission, the service's short-lived key.
    pub password: String,
    pub trust: tls::TrustPolicy,
    /// Sign-in by permission (`XOAUTH2`), not by password. See `oauth.rs`.
    pub bearer: bool,
}

/// An email as the person typed it.
#[derive(Debug, Clone, Default)]
pub struct Outgoing {
    pub from_name: String,
    pub from_addr: String,
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
    pub subject: String,
    pub text: String,
    /// The same thought as markup. Empty means the email leaves as text only.
    pub html: String,
    /// The `Message-ID` of the email we are replying to.
    pub in_reply_to: Option<String>,
    /// The chain of previous `Message-ID`s: mail clients assemble the thread by it.
    pub references: Option<String>,
    /// Attached files.
    pub attachments: Vec<OutgoingFile>,
    /// Ask for a read receipt.
    ///
    /// Exactly ask: the recipient's mail program may not
    /// ask them at all, and most do exactly that. Promising "I will know
    /// whether the email was read" is not possible here.
    pub want_receipt: bool,
    /// The email was written not by a person but by an auto-responder.
    ///
    /// It is marked with a header by which other auto-responders and mailings
    /// understand: this needs no reply. Without it two auto-responders,
    /// on meeting, write to each other endlessly.
    pub auto_reply: bool,
    /// Our own headers beyond the usual ones: marks by which we later recognise
    /// our own email: "forwarded by a rule".
    pub marks: Vec<(&'static str, String)>,
    /// Images standing in the email text itself: the markup refers to them
    /// by `cid:`, and they travel together with it, not as an attachment list.
    pub inline: Vec<InlineFile>,
    /// A reaction email: an icon used to reply to an email instead of words.
    /// The format is the one Gmail understands: a separate email part with
    /// `{"emoji":"👍","version":1}`, and the text and markup are for programs
    /// that do not know it.
    pub reaction: Option<String>,
}

/// An image in the email text.
#[derive(Debug, Clone)]
pub struct InlineFile {
    /// The name the markup refers to it by: `<img src="cid:…">`.
    pub cid: String,
    pub mime: String,
    pub bytes: Vec<u8>,
}

/// The type of the reaction email part, as Gmail declared it.
pub const REACTION_TYPE: &str = "text/vnd.google.email-reaction+json";

/// A file that goes together with the email.
#[derive(Debug, Clone)]
pub struct OutgoingFile {
    pub name: String,
    pub mime: String,
    pub bytes: Vec<u8>,
}

/// An email ready to send.
pub struct Prepared {
    /// The whole email itself, as it will go to the server.
    pub raw: Vec<u8>,
    pub message_id: String,
    /// All envelope recipients: to + cc + bcc.
    pub recipients: Vec<String>,
}

/// Parses what the person typed in the "To" field.
///
/// People separate addresses with anything: a comma, a semicolon, a line
/// break. Requiring one separator is pointless: it is easier to accept any.
///
/// An address with a name ("Ivan Petrov <ivan@example.com>", as it is copied from
/// another email) also fits: we take what is in angle brackets.
pub fn parse_addresses(input: &str) -> Vec<String> {
    // A comma inside quotes and brackets does not split recipients:
    // "\"Petrov, Ivan\" <ivan@example.com>" is one person.
    let mut parts = Vec::new();
    let mut now = String::new();
    let (mut quoted, mut angle) = (false, false);
    for ch in input.chars() {
        match ch {
            '"' => quoted = !quoted,
            '<' if !quoted => angle = true,
            '>' if !quoted => angle = false,
            _ => {}
        }
        if matches!(ch, ',' | ';' | '\n' | '\r') && !quoted && !angle {
            parts.push(std::mem::take(&mut now));
        } else {
            now.push(ch);
        }
    }
    parts.push(now);

    parts
        .iter()
        .map(|part| {
            let part = part.trim();
            match (part.rfind('<'), part.rfind('>')) {
                (Some(open), Some(close)) if open < close => part[open + 1..close].trim().to_string(),
                _ => part.trim_matches(['<', '>']).trim().to_string(),
            }
        })
        .filter(|part| !part.is_empty())
        .collect()
}

/// Whether this looks like a mail address.
///
/// A full check by RFC 5322 is not done here: it rejects addresses
/// that actually work. The task is simpler: not to let into the envelope what
/// would break the protocol or inject an extra line into a header.
fn valid_address(addr: &str) -> bool {
    let mut parts = addr.split('@');
    let (Some(local), Some(domain), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };

    !local.is_empty()
        && !domain.is_empty()
        && domain.contains('.')
        && !addr.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// A header value, in one line.
///
/// The library writes a Latin subject as is, together with line breaks,
/// and everything after a line break the mail server reads as
/// the next header, and after an empty line as the email text. Yet the subject is
/// assembled from foreign words: a site from the buyer's name, a mailing from
/// the subscriber's name. That way someone who subscribed under a two-line name would get
/// an email with our signature and their own text. So every control
/// character in a header becomes a space.
fn one_line(value: &str) -> String {
    let flat: String = value.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    flat.split(' ').filter(|word| !word.is_empty()).collect::<Vec<_>>().join(" ")
}

/// Assembles an email into bytes.
pub fn build(mail: &Outgoing) -> Result<Prepared> {
    if !valid_address(&mail.from_addr) {
        bail!(SendError::BadFrom(mail.from_addr.clone()));
    }

    let mut recipients = Vec::new();
    for addr in mail.to.iter().chain(&mail.cc).chain(&mail.bcc) {
        if !valid_address(addr) {
            bail!(SendError::BadAddress(addr.clone()));
        }
        if !recipients.contains(addr) {
            recipients.push(addr.clone());
        }
    }
    if recipients.is_empty() {
        bail!(SendError::Nobody);
    }

    // We make the Message-ID ourselves instead of leaving it to the library: we need it even before
    // sending: the email is found by it in "Sent" later, and it also
    // goes into the References of a reply to our reply.
    let domain = mail
        .from_addr
        .rsplit('@')
        .next()
        .filter(|d| !d.is_empty())
        .unwrap_or("localhost");
    let message_id = format!("{}@{}", uuid::Uuid::new_v4(), domain);

    let mut builder = MessageBuilder::new()
        .message_id(message_id.clone())
        .from(named(&mail.from_name, &mail.from_addr))
        .to(list(&mail.to))
        .subject(one_line(&mail.subject));

    // The email leaves in two forms at once: markup and text. That way it is read
    // both in a mail program with images and in a text client, and
    // spam filters do not consider the absence of a text part suspicious.
    //
    // Images in the text and a reaction need their own email structure:
    // the library will not assemble it by itself: an image must lie next to
    // the markup that refers to it (otherwise mail programs
    // show it as an attachment), and a reaction as a separate form of the same email.
    let custom = !mail.inline.is_empty() || mail.reaction.is_some();
    if custom {
        builder = builder.body(own_body(mail));
    } else if mail.html.trim().is_empty() {
        builder = builder.text_body(mail.text.as_str());
    } else {
        builder = builder
            .text_body(mail.text.as_str())
            .html_body(mail.html.as_str());
    }

    for (name, value) in &mail.marks {
        builder = builder.header(*name, mail_builder::headers::raw::Raw::new(one_line(value)));
    }

    // The receipt request. We put two headers at once: mail programs understand
    // the old one, mail servers the new one, and different pairs read
    // different ones.
    if mail.want_receipt {
        let me = named(&mail.from_name, &mail.from_addr);
        builder = builder
            .header("Disposition-Notification-To", me.clone())
            .header("Return-Receipt-To", me);
    }

    if mail.auto_reply {
        builder = builder
            .header("Auto-Submitted", mail_builder::headers::raw::Raw::new("auto-replied"))
            // The same in the language of Microsoft's servers.
            .header("X-Auto-Response-Suppress", mail_builder::headers::raw::Raw::new("All"));
    }

    if !mail.cc.is_empty() {
        builder = builder.cc(list(&mail.cc));
    }
    // Bcc is not written into headers: otherwise a blind copy stops being blind.
    // These addresses live only in the SMTP envelope.

    // The library places the angle brackets itself. If they are left in
    // the value, the header gets `<<id>>`: formally that is another
    // identifier, and mail clients stop assembling the conversation.
    if let Some(parent) = &mail.in_reply_to {
        builder = builder.in_reply_to(bare_id(parent));
    }
    if let Some(refs) = &mail.references {
        let chain: Vec<String> = refs
            .split_whitespace()
            .map(bare_id)
            .filter(|id| !id.is_empty())
            .collect();
        if !chain.is_empty() {
            builder = builder.references(chain);
        }
    }

    // Attachments already carry their own email structure; see above.
    if !custom {
        for file in &mail.attachments {
            builder = builder.attachment(file.mime.as_str(), file.name.as_str(), file.bytes.clone());
        }
    }

    let raw = builder.write_to_vec().context("cannot assemble the email")?;

    Ok(Prepared {
        raw,
        message_id,
        recipients,
    })
}

/// To whom the email goes as a blind copy.
///
/// They are not in the email itself: that is why the copy is blind. They live in the envelope:
/// they get the email but are named neither in "To" nor in "Cc".
pub fn hidden_recipients(raw: &[u8], recipients: &[String]) -> Vec<String> {
    let named: Vec<String> = mail_parser::MessageParser::default()
        .parse_headers(raw)
        .map(|parsed| {
            [parsed.to(), parsed.cc()]
                .into_iter()
                .flatten()
                .flat_map(|list| list.iter())
                .filter_map(|addr| addr.address().map(|a| a.to_lowercase()))
                .collect()
        })
        .unwrap_or_default();

    recipients
        .iter()
        .filter(|addr| !named.contains(&addr.to_lowercase()))
        .cloned()
        .collect()
}

/// A copy of the email for one's own "Sent" folder: the same email, but with
/// a "blind copy" line.
///
/// This line does not go to recipients, but the sender needs it: otherwise a week
/// later one cannot remember whom the email went to blindly: the sent email says
/// not a word about it. All mail programs do this.
pub fn sent_copy(raw: &[u8], recipients: &[String]) -> Vec<u8> {
    let hidden = hidden_recipients(raw, recipients);
    if hidden.is_empty() {
        return raw.to_vec();
    }

    let mut copy = format!("Bcc: {}\r\n", hidden.join(", ")).into_bytes();
    copy.extend_from_slice(raw);
    copy
}

/// The email without the "blind copy" line: when one's own copy from "Sent"
/// goes to someone as an attachment: this list is not meant for other eyes.
pub fn without_bcc(raw: &[u8]) -> Vec<u8> {
    let head_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|at| at + 2)
        .unwrap_or(raw.len());
    let (head, rest) = raw.split_at(head_end);

    let mut out = Vec::with_capacity(raw.len());
    let mut skipping = false;
    for line in head.split_inclusive(|byte| *byte == b'\n') {
        // A header continuation starts with a space and shares its fate.
        let continues = line.first().is_some_and(|b| *b == b' ' || *b == b'\t');
        if !continues {
            skipping = line.len() >= 4 && line[..4].eq_ignore_ascii_case(b"bcc:");
        }
        if !skipping {
            out.extend_from_slice(line);
        }
    }
    out.extend_from_slice(rest);
    out
}

/// Assembles a read receipt.
///
/// It has its own form set by the standard: a two-part `multipart/report`:
/// a line for a person and a summary for a machine. It is by this form that the sender's
/// mail program recognises the receipt and marks the original email "read".
/// An ordinary email with an attached file it will not accept as a
/// receipt: it will show it as an email with an obscure attachment.
pub fn build_receipt(mail: &Outgoing, report: &str) -> Result<Prepared> {
    use mail_builder::headers::content_type::ContentType;
    use mail_builder::mime::MimePart;

    if !valid_address(&mail.from_addr) {
        bail!(SendError::BadFrom(mail.from_addr.clone()));
    }
    let Some(to) = mail.to.first().filter(|addr| valid_address(addr)) else {
        bail!(SendError::Nobody);
    };

    let domain = mail
        .from_addr
        .rsplit('@')
        .next()
        .filter(|d| !d.is_empty())
        .unwrap_or("localhost");
    let message_id = format!("{}@{}", uuid::Uuid::new_v4(), domain);

    let body = MimePart::new(
        ContentType::new("multipart/report").attribute("report-type", "disposition-notification"),
        vec![
            MimePart::new("text/plain", mail.text.as_str()),
            MimePart::new("message/disposition-notification", report),
        ],
    );

    let mut builder = MessageBuilder::new()
        .message_id(message_id.clone())
        .from(named(&mail.from_name, &mail.from_addr))
        .to(list(std::slice::from_ref(to)))
        .subject(one_line(&mail.subject))
        // A receipt is an automatic email: an auto-responder on the other side
        // must not reply to it.
        .header("Auto-Submitted", mail_builder::headers::raw::Raw::new("auto-replied"))
        .body(body);

    if let Some(parent) = &mail.in_reply_to {
        builder = builder.in_reply_to(bare_id(parent)).references(vec![bare_id(parent)]);
    }

    let raw = builder.write_to_vec().context("cannot assemble the read receipt")?;

    Ok(Prepared {
        raw,
        message_id,
        recipients: vec![to.clone()],
    })
}

/// Assembles an unfinished email, for the "Drafts" folder on the server.
///
/// There are two differences from a finished email. There may be no recipients at all:
/// a draft is a draft because the address is not typed yet, and `build`
/// rightly rejects that. And a marker header: by it we later find
/// the previous copy of the same draft and remove it, so that the folder does not
/// fill up with edit history.
/// An email body assembled by hand: when the text has images in it
/// or the email carries a reaction.
fn own_body(mail: &Outgoing) -> mail_builder::mime::MimePart<'_> {
    use mail_builder::mime::MimePart;

    let mut views = vec![MimePart::new("text/plain", mail.text.as_str())];
    if let Some(emoji) = &mail.reaction {
        // Between the text and the markup: a program that does not know this form
        // will take the last one it understands: the markup.
        views.push(MimePart::new(
            REACTION_TYPE,
            serde_json::json!({ "emoji": emoji, "version": 1 }).to_string(),
        ));
    }
    if !mail.html.trim().is_empty() {
        let html = MimePart::new("text/html", mail.html.as_str());
        views.push(if mail.inline.is_empty() {
            html
        } else {
            let mut related = vec![html];
            for file in &mail.inline {
                related.push(
                    MimePart::new(file.mime.as_str(), file.bytes.clone())
                        .inline()
                        .cid(file.cid.as_str()),
                );
            }
            MimePart::new("multipart/related", related)
        });
    }

    let body = MimePart::new("multipart/alternative", views);
    if mail.attachments.is_empty() {
        return body;
    }
    let mut parts = vec![body];
    for file in &mail.attachments {
        parts.push(MimePart::new(file.mime.as_str(), file.bytes.clone()).attachment(file.name.as_str()));
    }
    MimePart::new("multipart/mixed", parts)
}

pub fn build_draft(mail: &Outgoing, tag: &str) -> Result<Vec<u8>> {
    let mut builder = MessageBuilder::new()
        .message_id(format!("{}@{}", uuid::Uuid::new_v4(), "mailrust"))
        .from(named(&mail.from_name, &mail.from_addr))
        .subject(one_line(&mail.subject))
        .header("X-Mailrust-Draft", mail_builder::headers::raw::Raw::new(one_line(tag)));

    if !mail.to.is_empty() {
        builder = builder.to(list(&mail.to));
    }
    // The receipt request. We put two headers at once: mail programs understand
    // the old one, mail servers the new one, and different pairs read
    // different ones.
    if mail.want_receipt {
        let me = named(&mail.from_name, &mail.from_addr);
        builder = builder
            .header("Disposition-Notification-To", me.clone())
            .header("Return-Receipt-To", me);
    }

    if !mail.cc.is_empty() {
        builder = builder.cc(list(&mail.cc));
    }

    builder = if !mail.inline.is_empty() {
        builder.body(own_body(mail))
    } else if mail.html.trim().is_empty() {
        builder.text_body(mail.text.as_str())
    } else {
        builder
            .text_body(mail.text.as_str())
            .html_body(mail.html.as_str())
    };

    if let Some(parent) = &mail.in_reply_to {
        builder = builder.in_reply_to(bare_id(parent));
    }

    builder.write_to_vec().context("cannot assemble the draft")
}

/// Assembles an email with a service header.
///
/// Warm-up needs it: by this header the email is recognised on the other side and
/// processed by a robot, not a person.
pub fn build_tagged(mail: &Outgoing, header: &str, value: &str) -> Result<Vec<u8>> {
    let domain = mail
        .from_addr
        .rsplit('@')
        .next()
        .filter(|d| !d.is_empty())
        .unwrap_or("localhost");

    let mut builder = MessageBuilder::new()
        .message_id(format!("{}@{}", uuid::Uuid::new_v4(), domain))
        .from(named(&mail.from_name, &mail.from_addr))
        .to(list(&mail.to))
        .subject(one_line(&mail.subject))
        .text_body(mail.text.as_str())
        // A value with the "mailrust" mark: the email is searched for by it on
        // the server with one query.
        .header(header, mail_builder::headers::raw::Raw::new(one_line(&format!("mailrust {value}"))));

    // A reply goes into the same thread as the email being replied to.
    if let Some(parent) = mail.in_reply_to.as_deref().filter(|id| !id.trim().is_empty()) {
        builder = builder.in_reply_to(bare_id(parent));
    }
    if let Some(chain) = mail.references.as_deref().filter(|ids| !ids.trim().is_empty()) {
        builder = builder.references(
            chain.split_whitespace().map(bare_id).collect::<Vec<_>>(),
        );
    }

    builder.write_to_vec().context("cannot assemble the warm-up email")
}

/// Assembles an email the client writes to the person itself: the weekly report.
///
/// It is not sent anywhere: it is put straight into the mailbox, so both
/// the sender and the recipient in it are the mailbox itself. By `Auto-Submitted` the email
/// is seen as written by a robot (and lands in "Notifications"), by
/// `X-Mailrust-Notice`, which one exactly.
pub fn build_notice(from_name: &str, address: &str, subject: &str, text: &str, html: &str, tag: &str) -> Result<Vec<u8>> {
    use mail_builder::headers::raw::Raw;

    let domain = address.rsplit('@').next().filter(|domain| !domain.is_empty()).unwrap_or("localhost");
    MessageBuilder::new()
        .message_id(format!("{}@{}", uuid::Uuid::new_v4(), domain))
        .from(named(from_name, address))
        .to(Address::new_address(None::<&str>, address))
        .subject(one_line(subject))
        .text_body(text)
        .html_body(html)
        .header("Auto-Submitted", Raw::new("auto-generated"))
        .header("X-Mailrust-Notice", Raw::new(one_line(tag)))
        .write_to_vec()
        .context("cannot assemble the client's email")
}

/// Sends an already assembled email.
pub async fn send(config: &SmtpConfig, from: &str, prepared: &Prepared) -> Result<()> {
    send_raw(config, from, &prepared.recipients, &prepared.raw).await
}

/// Sends an email assembled some time earlier.
///
/// The send queue needs it: an email goes into it as ready bytes and leaves
/// a few seconds or a day later. Rebuilding it before sending
/// is not allowed: something other than what the person saw on screen would leave.
pub async fn send_raw(
    config: &SmtpConfig,
    from: &str,
    recipients: &[String],
    raw: &[u8],
) -> Result<()> {
    use mail_send::smtp::message::Message;

    anyhow::ensure!(!recipients.is_empty(), "no recipient is specified");

    let (builder, _observed) = client_for(config, SEND_TIMEOUT)?;
    let message = Message::new(from.to_string(), recipients.to_vec(), raw.to_vec());

    match config.security {
        Security::Tls | Security::Starttls => {
            let mut client = builder.connect().await.map_err(|e| refusal(e, config))?;
            deliver(&mut client, message).await
        }
        Security::None => {
            let mut client = builder.connect_plain().await.map_err(|e| refusal(e, config))?;
            deliver(&mut client, message).await
        }
    }
}

/// How handing over one email from a series ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Handed {
    Accepted,
    /// The server answered with a refusal: the code, the enhanced code (`5.1.1`; empty if
    /// the server did not name it) and its words. A zero code means there was no answer:
    /// the connection broke on this email.
    Refused { code: u16, status: String, said: String },
    /// It did not get to the email: the connection broke earlier.
    Skipped,
}

/// Hands over a series of emails over one connection: that is how mailing issues leave.
///
/// Opening a connection for each of a thousand emails means greeting a thousand times,
/// encrypting and signing in; sending servers throttle for that
/// sooner than for the emails themselves. A refusal of one email does not break the series:
/// "no such mailbox" is an answer about the recipient, not about us.
///
/// An error means the server cannot be reached at all: then not a single email
/// was touched.
pub async fn send_series(config: &SmtpConfig, from: &str, letters: &[&Prepared]) -> Result<Vec<Handed>> {
    let mut out = vec![Handed::Skipped; letters.len()];
    if letters.is_empty() {
        return Ok(out);
    }

    let (builder, _observed) = client_for(config, SEND_TIMEOUT)?;
    match config.security {
        Security::Tls | Security::Starttls => {
            let mut client = builder.connect().await.map_err(|e| refusal(e, config))?;
            hand_series(&mut client, from, letters, &mut out).await;
            client.quit().await.ok();
        }
        Security::None => {
            let mut client = builder.connect_plain().await.map_err(|e| refusal(e, config))?;
            hand_series(&mut client, from, letters, &mut out).await;
            client.quit().await.ok();
        }
    }
    Ok(out)
}

async fn hand_series<T: AsyncRead + AsyncWrite + Unpin>(
    client: &mut mail_send::SmtpClient<T>,
    from: &str,
    letters: &[&Prepared],
    out: &mut [Handed],
) {
    use mail_send::smtp::message::Message;

    for (at, letter) in letters.iter().enumerate() {
        let message = Message::new(from.to_string(), letter.recipients.clone(), letter.raw.clone());
        match client.send(message).await {
            Ok(()) => out[at] = Handed::Accepted,
            Err(mail_send::Error::UnexpectedReply(reply)) => {
                let status = if reply.esc[0] == 0 { String::new() } else { format!("{}.{}.{}", reply.esc[0], reply.esc[1], reply.esc[2]) };
                out[at] = Handed::Refused { code: reply.code, status, said: reply.message.trim().to_string() };
                // A refusal leaves the email handover started: without a reset the server
                // will not accept the next one. If the reset failed, the connection is done.
                if client.rset().await.is_err() {
                    break;
                }
            }
            Err(e) => {
                out[at] = Handed::Refused { code: 0, status: String::new(), said: e.to_string() };
                break;
            }
        }
    }
}

/// How long we wait for the sending server at each step.
///
/// The library's default limit is an hour per command: a silent
/// server would hold the send queue hour after hour. Ten minutes is what
/// mail standards give a server to think after receiving the email body
/// (it checks it for spam during that time); waiting longer is pointless.
const SEND_TIMEOUT: Duration = Duration::from_secs(600);

/// Checking sign-in and getting acquainted needs much less.
const CHECK_TIMEOUT: Duration = Duration::from_secs(15);

/// Builds a client for the mailbox settings.
///
/// The connector is our own: the same as IMAP's, with the trust policy and
/// fingerprints. mail-send has its own too, but it knows exactly two
/// modes: check everything or check nothing.
fn client_for(
    config: &SmtpConfig,
    timeout: Duration,
) -> Result<(SmtpClientBuilder<String>, std::sync::Arc<std::sync::Mutex<tls::ObservedCert>>)> {
    // Getting acquainted accepts any certificate: the password never goes over it.
    anyhow::ensure!(
        config.trust != tls::TrustPolicy::Observe || config.password.is_empty(),
        "signing in over a connection with an unchecked certificate is forbidden"
    );

    let (connector, observed) = tls::connector(config.trust.clone())?;

    let mut builder = SmtpClientBuilder::new(config.host.clone(), config.port)
        .map_err(|e| anyhow::anyhow!("cannot build the SMTP client: {e}"))?;
    builder.tls_connector = connector;
    builder.timeout = timeout;
    if !config.password.is_empty() {
        builder.credentials = Some(if config.bearer {
            Credentials::XOauth2 { username: config.user.clone(), secret: config.password.clone() }
        } else {
            Credentials::Plain { username: config.user.clone(), secret: config.password.clone() }
        });
    }
    // On 465 encryption from the first byte, on 587 an upgrade by STARTTLS.
    builder.tls_implicit = matches!(config.security, Security::Tls);

    Ok((builder, observed))
}

/// A refusal of the sending server, with what lies at its root.
///
/// A TLS error is brought out as is: by it the layers above understand that the problem is in
/// the certificate, not in the network or the password.
fn refusal(error: mail_send::Error, config: &SmtpConfig) -> anyhow::Error {
    let place = format!("cannot connect to SMTP {}:{}", config.host, config.port);
    match error {
        mail_send::Error::Tls(tls_error) => anyhow::Error::new(*tls_error).context(place),
        mail_send::Error::Io(io_error) => anyhow::Error::new(io_error).context(place),
        mail_send::Error::Timeout => anyhow::Error::new(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "timed out",
        ))
        .context(place),
        other => anyhow::anyhow!("{other}").context(place),
    }
}

/// Checks that the sending server lets in with this login and password.
///
/// No email is sent: signed in, and said goodbye. Needed when connecting
/// a mailbox: without this check wrong sending settings surface only on
/// the first email that does not leave.
pub async fn check(config: &SmtpConfig) -> Result<()> {
    let (builder, _observed) = client_for(config, CHECK_TIMEOUT)?;

    match config.security {
        Security::Tls | Security::Starttls => {
            let client = builder.connect().await.map_err(|e| refusal(e, config))?;
            client.quit().await.ok();
        }
        Security::None => {
            let client = builder.connect_plain().await.map_err(|e| refusal(e, config))?;
            client.quit().await.ok();
        }
    }

    Ok(())
}

/// Gets acquainted with the sending server: a handshake without signing in.
///
/// `None` means a connection without encryption: there is no certificate at all.
pub async fn observe(host: &str, port: u16, security: Security) -> Result<Option<tls::ObservedCert>> {
    if security == Security::None {
        return Ok(None);
    }

    let config = SmtpConfig {
        host: host.to_string(),
        port,
        security,
        user: String::new(),
        password: String::new(),
        trust: tls::TrustPolicy::Observe,
        bearer: false,
    };
    let (builder, observed) = client_for(&config, CHECK_TIMEOUT)?;

    let outcome = builder.connect().await;
    let seen = observed.lock().ok().map(|seen| seen.clone());

    match (outcome, seen) {
        (Ok(client), seen) => {
            client.quit().await.ok();
            Ok(seen)
        }
        // The handshake happened, and then the server misunderstood something: for
        // getting acquainted that is enough: we have already seen the certificate.
        (Err(_), Some(seen)) if seen.fingerprint.is_some() => Ok(Some(seen)),
        (Err(e), _) => Err(refusal(e, &config)),
    }
}

/// The handover itself. Extracted because the stream type of an encrypted
/// and a plain connection differs, while what is done with them afterwards is the same.
async fn deliver<T: AsyncRead + AsyncWrite + Unpin>(
    client: &mut mail_send::SmtpClient<T>,
    message: mail_send::smtp::message::Message<'_>,
) -> Result<()> {
    client
        .send(message)
        .await
        .map_err(|e| anyhow::anyhow!("the server did not accept the email: {e}"))
}

/// An email id without angle brackets, in the form the assembler expects it.
fn bare_id(raw: &str) -> String {
    raw.trim().trim_matches(['<', '>']).to_string()
}

fn named<'a>(name: &'a str, addr: &'a str) -> Address<'a> {
    if name.trim().is_empty() {
        Address::new_address(None::<&str>, addr)
    } else {
        Address::new_address(Some(name), addr)
    }
}

fn list(addrs: &[String]) -> Address<'_> {
    Address::new_list(
        addrs
            .iter()
            .map(|a| Address::new_address(None::<&str>, a.as_str()))
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use mail_parser::MimeHeaders;

    fn text_of(prepared: &Prepared) -> String {
        String::from_utf8_lossy(&prepared.raw).into_owned()
    }

    #[test]
    fn a_read_receipt_is_assembled_by_the_standard() {
        let mail = Outgoing {
            from_name: "Derek".into(),
            from_addr: "derek@fornax.test".into(),
            to: vec!["olga@partner.test".into()],
            subject: "Read: Invoice".into(),
            text: "The email Invoice was read.".into(),
            in_reply_to: Some("<abc@partner.test>".into()),
            ..Default::default()
        };
        let report = "Reporting-UA: mailrust\r\nFinal-Recipient: rfc822;derek@fornax.test\r\n\
                      Original-Message-ID: <abc@partner.test>\r\n\
                      Disposition: manual-action/MDN-sent-manually; displayed\r\n";

        let prepared = build_receipt(&mail, report).unwrap();
        let raw = text_of(&prepared);
        let parsed = mail_parser::MessageParser::default().parse(&prepared.raw).unwrap();

        // The form by which a mail program recognises a receipt.
        let kind = parsed.content_type().unwrap();
        assert_eq!(kind.ctype(), "multipart");
        assert_eq!(kind.subtype(), Some("report"));
        assert_eq!(kind.attribute("report-type"), Some("disposition-notification"));

        // Both parts are in place: a line for a person and a summary for a machine.
        assert!(raw.contains("message/disposition-notification"));
        assert!(raw.contains("Disposition: manual-action/MDN-sent-manually; displayed"));
        assert!(raw.contains("Original-Message-ID: <abc@partner.test>"));
        assert_eq!(parsed.body_text(0).unwrap().trim(), "The email Invoice was read.");

        assert_eq!(prepared.recipients, ["olga@partner.test"]);
        assert_eq!(parsed.in_reply_to().as_text(), Some("abc@partner.test"));
        assert!(raw.contains("Auto-Submitted: auto-replied"));
    }

    #[test]
    fn a_blind_copy_travels_in_the_envelope_and_does_not_get_into_headers() {
        let mail = Outgoing {
            from_addr: "derek@fornax.test".into(),
            to: vec!["olga@partner.test".into()],
            cc: vec!["max@partner.test".into()],
            bcc: vec!["boss@partner.test".into(), "olga@partner.test".into()],
            subject: "Subject".into(),
            text: "Text".into(),
            ..Default::default()
        };

        let prepared = build(&mail).unwrap();
        let raw = text_of(&prepared);

        assert!(!raw.contains("boss@partner.test"), "the blind copy is visible in the email");
        // An address repeated in two fields is one recipient, not two emails.
        assert_eq!(prepared.recipients.iter().filter(|a| *a == "olga@partner.test").count(), 1);
        assert!(prepared.recipients.contains(&"boss@partner.test".to_string()));
    }

    /// A site assembles an email subject from foreign words ("Order from {name}"), and
    /// a mailing from the subscriber's name. A line break in it must not
    /// become either a header or the start of the text.
    #[test]
    fn a_line_break_in_the_subject_injects_neither_headers_nor_text() {
        let mail = Outgoing {
            from_name: "Shop\r\nX-Evil: 1".into(),
            from_addr: "shop@fornax.test".into(),
            to: vec!["olga@partner.test".into()],
            subject: "Order\r\nBcc: thief@evil.test\r\nX-Evil: 2\r\n\r\nPay to another account".into(),
            text: "The real text".into(),
            marks: vec![("Reply-To", "<help@fornax.test>\r\nX-Evil: 3".into())],
            ..Default::default()
        };
        for raw in [
            build(&mail).unwrap().raw,
            build_receipt(&mail, "Final-Recipient: rfc822; shop@fornax.test\r\n").unwrap().raw,
            build_draft(&mail, "t1").unwrap(),
            build_tagged(&mail, "X-Mailrust-Probe", "t1").unwrap(),
        ] {
            let parsed = mail_parser::MessageParser::default().parse(&raw).unwrap();
            let names: Vec<String> = parsed.headers().iter().map(|h| h.name().to_lowercase()).collect();
            assert!(!names.iter().any(|name| name == "bcc" || name == "x-evil"), "a foreign header in the email: {names:?}");
            assert_eq!(parsed.subject(), Some("Order Bcc: thief@evil.test X-Evil: 2 Pay to another account"));
            let text = parsed.body_text(0).unwrap_or_default();
            assert!(!text.contains("Pay to another account"), "the subject got into the email text: {text}");
        }
        let prepared = build(&mail).unwrap();
        assert_eq!(prepared.recipients, ["olga@partner.test"], "the recipient is only the named one");
    }

    #[test]
    fn ones_own_copy_remembers_blind_recipients_and_a_shared_one_does_not() {
        let mail = Outgoing {
            from_addr: "derek@fornax.test".into(),
            to: vec!["olga@partner.test".into()],
            cc: vec!["Max@partner.test".into()],
            bcc: vec!["boss@partner.test".into(), "audit@partner.test".into()],
            subject: "Subject".into(),
            text: "Text".into(),
            ..Default::default()
        };
        let prepared = build(&mail).unwrap();

        assert_eq!(
            hidden_recipients(&prepared.raw, &prepared.recipients),
            ["boss@partner.test", "audit@partner.test"]
        );

        let copy = sent_copy(&prepared.raw, &prepared.recipients);
        let parsed = mail_parser::MessageParser::default().parse(&copy).unwrap();
        let hidden: Vec<&str> = parsed.bcc().unwrap().iter().filter_map(|a| a.address()).collect();
        assert_eq!(hidden, ["boss@partner.test", "audit@partner.test"]);
        assert_eq!(parsed.subject(), Some("Subject"), "the email under the new line is intact");

        // Sent outside as an attachment, the copy goes without this line.
        let clean = without_bcc(&copy);
        assert_eq!(clean, prepared.raw);

        // Without blind recipients the copy is the same email, byte for byte.
        let plain = build(&Outgoing { bcc: Vec::new(), ..mail }).unwrap();
        assert_eq!(sent_copy(&plain.raw, &plain.recipients), plain.raw);
    }

    #[test]
    fn the_blind_copy_line_is_cut_out_together_with_its_continuation() {
        // A line in the email body that looks like a header stays as it is.
        let raw = b"From: a@x.test\r\nBcc: one@x.test,\r\n two@x.test\r\nSubject: s\r\n\r\nBcc: in the body\r\n";
        assert_eq!(
            String::from_utf8(without_bcc(raw)).unwrap(),
            "From: a@x.test\r\nSubject: s\r\n\r\nBcc: in the body\r\n"
        );
    }

    #[test]
    fn an_email_without_a_recipient_and_with_a_crooked_address_is_not_assembled() {
        let nobody = Outgoing { from_addr: "derek@fornax.test".into(), ..Default::default() };
        assert!(build(&nobody).is_err());

        let broken = Outgoing {
            from_addr: "derek@fornax.test".into(),
            to: vec!["olga@partner.test\r\nBcc: spy@evil.test".into()],
            ..Default::default()
        };
        assert!(build(&broken).is_err(), "a line break in an address is header injection");
    }

    #[test]
    fn addresses_are_parsed_with_names_and_any_separators() {
        assert_eq!(parse_addresses("a@x.test, b@y.test;c@z.test\nd@w.test"), vec!["a@x.test", "b@y.test", "c@z.test", "d@w.test"]);
        // An address with a name, as it is copied from another email.
        assert_eq!(parse_addresses("Ivan Petrov <ivan@x.test>"), vec!["ivan@x.test"]);
        // A comma in a name does not split recipients.
        assert_eq!(
            parse_addresses("\"Petrov, Ivan\" <ivan@x.test>, Olga <olga@y.test>; <tom@z.test>"),
            vec!["ivan@x.test", "olga@y.test", "tom@z.test"]
        );
        assert_eq!(parse_addresses("  ,; \n"), Vec::<String>::new());
        // What is not an address stays as it is: the email assembly will refuse it.
        assert_eq!(parse_addresses("not an address"), vec!["not an address"]);
    }

    fn kinds(parsed: &mail_parser::Message<'_>) -> Vec<String> {
        parsed
            .parts
            .iter()
            .map(|part| {
                part.content_type()
                    .map(|c| format!("{}/{}", c.ctype(), c.subtype().unwrap_or_default()))
                    .unwrap_or_default()
            })
            .collect()
    }

    #[test]
    fn an_image_from_the_text_travels_next_to_the_markup_not_as_an_attachment() {
        let mail = Outgoing {
            from_addr: "derek@fornax.test".into(),
            to: vec!["olga@partner.test".into()],
            subject: "Chart".into(),
            text: "See the chart:".into(),
            html: "<p>See the chart: <img src=\"cid:pic1@mailrust\"></p>".into(),
            inline: vec![InlineFile { cid: "pic1@mailrust".into(), mime: "image/png".into(), bytes: vec![0x89, b'P', b'N', b'G'] }],
            attachments: vec![OutgoingFile { name: "estimate.pdf".into(), mime: "application/pdf".into(), bytes: b"%PDF".to_vec() }],
            ..Default::default()
        };
        let prepared = build(&mail).unwrap();
        let parsed = mail_parser::MessageParser::default().parse(&prepared.raw).unwrap();
        assert_eq!(
            kinds(&parsed),
            vec!["multipart/mixed", "multipart/alternative", "text/plain", "multipart/related", "text/html", "image/png", "application/pdf"]
        );
        let picture = parsed.parts.iter().find(|p| p.content_type().is_some_and(|c| c.ctype() == "image")).unwrap();
        assert_eq!(picture.content_id(), Some("pic1@mailrust"));
        assert!(picture.content_disposition().is_some_and(|d| d.ctype() == "inline"));
        assert_eq!(picture.contents(), &[0x89, b'P', b'N', b'G']);
        // The attachment stayed an attachment and stands once in the file list.
        assert_eq!(parsed.attachments().filter(|p| p.attachment_name() == Some("estimate.pdf")).count(), 1);

        // Without attachments, without the outer wrapper.
        let prepared = build(&Outgoing { attachments: Vec::new(), ..mail.clone() }).unwrap();
        let parsed = mail_parser::MessageParser::default().parse(&prepared.raw).unwrap();
        assert_eq!(kinds(&parsed), vec!["multipart/alternative", "text/plain", "multipart/related", "text/html", "image/png"]);

        // The draft copy on the server carries the image the same way.
        let draft = build_draft(&mail, "7").unwrap();
        let parsed = mail_parser::MessageParser::default().parse(&draft).unwrap();
        assert!(kinds(&parsed).contains(&"multipart/related".to_string()) && kinds(&parsed).contains(&"image/png".to_string()));
    }

    #[test]
    fn a_reaction_is_assembled_the_way_gmail_expects_it() {
        let mail = Outgoing {
            from_addr: "derek@fornax.test".into(),
            to: vec!["tom@partner.test".into()],
            subject: "Re: Contract".into(),
            text: "👍\n\nDenis reacted".into(),
            html: "<p>👍</p>".into(),
            in_reply_to: Some("ours@partner.test".into()),
            reaction: Some("👍".into()),
            ..Default::default()
        };
        let prepared = build(&mail).unwrap();
        let parsed = mail_parser::MessageParser::default().parse(&prepared.raw).unwrap();
        // The reaction part is between the text and the markup.
        assert_eq!(
            kinds(&parsed),
            vec!["multipart/alternative", "text/plain", "text/vnd.google.email-reaction+json", "text/html"]
        );
        let body: serde_json::Value = serde_json::from_slice(parsed.parts[2].contents()).unwrap();
        assert_eq!(body, serde_json::json!({ "emoji": "👍", "version": 1 }));
        // And an email we assembled ourselves we also recognise as a reaction.
        assert_eq!(crate::mailview::reaction_of(&prepared.raw).as_deref(), Some("👍"));
        assert!(text_of(&prepared).contains("In-Reply-To: <ours@partner.test>"));
    }
}
