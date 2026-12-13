// SPDX-License-Identifier: AGPL-3.0-only
//! Bounces and auto-replies: what an incoming email says about the fate of ours.
//!
//! An email sent into nowhere does not vanish silently: the mail server
//! sends a bounce. For a person it is noise, for a campaign the main signal:
//! the address does not exist, we were not let in, the mailbox is full. Three different outcomes, and
//! they must not be confused. An address that does not exist must be forgotten forever; a refusal
//! "you look like spam" is a reason to stop ourselves, and the address has nothing
//! to do with it; a full mailbox will be freed in a week.
//!
//! A bounce comes in two kinds. A proper one is a standard report (RFC 3464):
//! it has a machine part with the address, action and code. An improper one is an email
//! from `MAILER-DAEMON` with a story in words: that is how qmail,
//! old Exim and home-made gateways still write. We parse both.

use mail_parser::{MessageParser, PartType};

/// How delivery ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fate {
    /// The address does not exist: the mailbox does not exist, the domain does not accept mail.
    Hard,
    /// We were not let in: policy, a spam filter, a blacklist. The address is alive.
    Blocked,
    /// Not delivered for a temporary reason, but the server gave up: the mailbox is full,
    /// the other side did not answer within the allotted days.
    Soft,
    /// Not delivered yet, the server keeps trying. This is a warning.
    Delayed,
}

impl Fate {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hard => "hard",
            Self::Blocked => "blocked",
            Self::Soft => "soft",
            Self::Delayed => "delayed",
        }
    }
}

/// A bounce parsed down to what can be taken from it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bounce {
    pub fate: Fate,
    /// Who it was not delivered to. A bounce in words gives all addresses that look like
    /// the recipient: whose it really is, is decided by whoever knows whom they wrote to.
    pub recipients: Vec<String>,
    /// The standard code: `5.1.1`. Empty means the server did not name it.
    pub status: String,
    /// The server's words in one line, as is, in its language.
    pub reason: String,
    /// The `Message-ID` of our email, without angle brackets, if the bounce
    /// quoted it.
    pub original_id: Option<String>,
}

/// Parses an email as a bounce. `None` means it is not a bounce: an ordinary email,
/// an auto-reply or a successful delivery report.
pub fn read(raw: &[u8]) -> Option<Bounce> {
    let parsed = MessageParser::default().parse(raw)?;

    let from = parsed
        .from()
        .and_then(|list| list.first())
        .and_then(|addr| addr.address())
        .unwrap_or_default()
        .to_lowercase();
    let local = from.split('@').next().unwrap_or("");
    let subject = parsed.subject().unwrap_or_default().to_lowercase();

    // We read the headers ourselves, as lines: servers write the `report-type` parameter name
    // in any case, while the parser compares it letter for letter.
    let headers = crate::imap::sync::unfolded_headers(raw);
    let header = |name: &str| {
        headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.trim().to_string())
            .unwrap_or_default()
    };
    let kind = header("Content-Type").to_lowercase();
    let report = kind.contains("multipart/report") && kind.contains("delivery-status");
    let failed_header = header("X-Failed-Recipients");
    let daemon = matches!(local, "mailer-daemon" | "postmaster" | "mailerdaemon")
        && BOUNCE_SUBJECTS.iter().any(|word| subject.contains(word));

    if !report && failed_header.is_empty() && !daemon {
        return None;
    }

    // The text of all parts in a row: different servers declare the machine part
    // differently, and some put its fields right into the text for people.
    let mut text = String::new();
    let mut original_id = None;
    for part in &parsed.parts {
        match &part.body {
            PartType::Text(body) | PartType::Html(body) => {
                text.push_str(body);
                text.push('\n');
            }
            PartType::Binary(bytes) | PartType::InlineBinary(bytes) => {
                // `message/delivery-status` and `text/rfc822-headers` are text,
                // even though the parser does not know them by name.
                if bytes.len() < 64 * 1024 {
                    text.push_str(&String::from_utf8_lossy(bytes));
                    text.push('\n');
                }
            }
            PartType::Message(inner) => {
                original_id = original_id.or_else(|| inner.message_id().map(bare));
            }
            PartType::Multipart(_) => {}
        }
    }

    // A long field of the machine part wraps onto the next lines with
    // indentation, like an email header. We join them before looking for fields:
    // otherwise only the first line of the server's words would remain.
    let mut joined: Vec<String> = Vec::new();
    for line in text.lines() {
        match joined.last_mut() {
            Some(last) if line.starts_with([' ', '\t']) && !line.trim().is_empty() && !last.trim().is_empty() => {
                last.push(' ');
                last.push_str(line.trim());
            }
            _ => joined.push(line.to_string()),
        }
    }

    let field = |name: &str| -> Vec<String> {
        joined
            .iter()
            .filter_map(|line| {
                let (key, value) = line.split_once(':')?;
                key.trim().eq_ignore_ascii_case(name).then(|| value.trim().to_string())
            })
            .collect()
    };

    // A success report ("delivered", "relayed") does not count as a
    // bounce: it is requested by a header, and there is no trouble in it.
    let actions: Vec<String> = field("Action").iter().map(|a| a.to_lowercase()).collect();
    if !actions.is_empty() && actions.iter().all(|a| matches!(a.as_str(), "delivered" | "relayed" | "expanded")) {
        return None;
    }

    let mut recipients: Vec<String> = Vec::new();
    let mut add = |raw: &str| {
        // `rfc822; user@site` is the field's form; the address stands after the semicolon.
        let address = raw.rsplit(';').next().unwrap_or(raw).trim().trim_matches(['<', '>']).to_lowercase();
        if looks_like_address(&address) && !recipients.contains(&address) {
            recipients.push(address);
        }
    };
    for value in field("Final-Recipient").iter().chain(&field("Original-Recipient")) {
        add(value);
    }
    for value in failed_header.split(',') {
        add(value);
    }
    if recipients.is_empty() {
        // A bounce in words: the recipient is named somewhere in the text. We take everything
        // that looks like an address and is not the mail robot itself.
        for word in text.split(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '(' | ')' | '"' | '\'' | ',' | ';')) {
            let word = word.trim_matches(|c: char| matches!(c, '.' | ':' | '[' | ']'));
            let lower = word.to_lowercase();
            if looks_like_address(&lower)
                && !lower.starts_with("mailer-daemon@")
                && !lower.starts_with("postmaster@")
                && !recipients.contains(&lower)
                && recipients.len() < 5
            {
                recipients.push(lower);
            }
        }
    }

    let status = field("Status")
        .into_iter()
        .map(|value| value.split_whitespace().next().unwrap_or("").to_string())
        .find(|value| is_status(value))
        .or_else(|| status_in(&text))
        .unwrap_or_default();

    let reason = field("Diagnostic-Code")
        .into_iter()
        .next()
        .map(|value| value.rsplit_once(';').map(|(_, said)| said.trim().to_string()).unwrap_or(value))
        .filter(|value| !value.is_empty())
        .or_else(|| said_in(&text))
        .unwrap_or_default();
    // The server's words continue on the next lines with indentation.
    let reason = one_line(&reason);

    if original_id.is_none() {
        original_id = field("Message-ID").into_iter().chain(field("Message-Id")).map(|id| bare(&id)).find(|id| id.contains('@'));
    }

    let delayed = !actions.is_empty() && actions.iter().all(|a| a == "delayed");
    let fate = if delayed || (actions.is_empty() && subject.contains("delay") && !subject.contains("fail")) {
        Fate::Delayed
    } else {
        fate_of(&status, &format!("{reason}\n{text}").to_lowercase())
    };

    Some(Bounce { fate, recipients, status, reason, original_id })
}

/// A complaint: the recipient pressed "this is spam", and their mail service told
/// the sender about it with a report (RFC 5965). Such reports come to the address
/// the sender named to the service itself, and if it is one of the client's
/// mailboxes, the complaint finds its email.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Complaint {
    /// The `Message-ID` of the email that was complained about, without angle brackets.
    pub original_id: Option<String>,
    /// Who complained. Services often black out this address.
    pub recipients: Vec<String>,
    /// The email's token, from our own headers in the attached original.
    pub token: Option<String>,
}

/// The header in which mailing and campaign emails carry their token: by
/// it a complaint finds the email even when the service blacked out the address.
pub const TOKEN_HEADER: &str = "X-Mailrust-Id";

/// Parses an email as a complaint. `None` means it is not one.
pub fn read_complaint(raw: &[u8]) -> Option<Complaint> {
    let headers = crate::imap::sync::unfolded_headers(raw);
    let kind = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("Content-Type"))
        .map(|(_, value)| value.to_lowercase())
        .unwrap_or_default();
    if !(kind.contains("multipart/report") && kind.contains("feedback-report")) {
        return None;
    }

    let parsed = MessageParser::default().parse(raw)?;
    let mut text = String::new();
    let mut original_id = None;
    let mut token = None;
    let mut recipients: Vec<String> = Vec::new();

    for part in &parsed.parts {
        match &part.body {
            PartType::Text(body) | PartType::Html(body) => {
                text.push_str(body);
                text.push('\n');
            }
            PartType::Binary(bytes) | PartType::InlineBinary(bytes) => {
                if bytes.len() < 256 * 1024 {
                    text.push_str(&String::from_utf8_lossy(bytes));
                    text.push('\n');
                }
            }
            PartType::Message(inner) => {
                original_id = original_id.or_else(|| inner.message_id().map(bare));
                // The original is attached whole: its headers are read the same way
                // as the report fields: as lines.
                text.push_str(&String::from_utf8_lossy(inner.raw_message()));
                text.push('\n');
            }
            PartType::Multipart(_) => {}
        }
    }

    let mut joined: Vec<String> = Vec::new();
    for line in text.lines() {
        match joined.last_mut() {
            Some(last) if line.starts_with([' ', '\t']) && !line.trim().is_empty() && !last.trim().is_empty() => {
                last.push(' ');
                last.push_str(line.trim());
            }
            _ => joined.push(line.to_string()),
        }
    }
    let field = |name: &str| -> Vec<String> {
        joined
            .iter()
            .filter_map(|line| {
                let (key, value) = line.split_once(':')?;
                key.trim().eq_ignore_ascii_case(name).then(|| value.trim().to_string())
            })
            .collect()
    };

    // "This is not spam" is a report too, but not a complaint.
    if field("Feedback-Type").iter().any(|kind| kind.eq_ignore_ascii_case("not-spam")) {
        return None;
    }

    for value in field("Original-Rcpt-To").iter().chain(&field("Removal-Recipient")) {
        let address = value.rsplit(';').next().unwrap_or(value).trim().trim_matches(['<', '>']).to_lowercase();
        if looks_like_address(&address) && !recipients.contains(&address) {
            recipients.push(address);
        }
    }

    if original_id.is_none() {
        original_id = field("Message-ID").into_iter().map(|id| bare(&id)).find(|id| id.contains('@'));
    }
    token = token.or_else(|| field(TOKEN_HEADER).into_iter().find(|value| is_token(value)));
    if token.is_none() {
        // A fallback path: the token also stands in the unsubscribe link.
        token = field("List-Unsubscribe").iter().find_map(|value| {
            let at = value.find("/u/")?;
            let found: String = value[at + 3..].chars().take_while(|c| c.is_ascii_hexdigit()).collect();
            is_token(&found).then_some(found)
        });
    }

    Some(Complaint { original_id, recipients, token })
}

fn is_token(value: &str) -> bool {
    value.len() == 32 && value.chars().all(|c| c.is_ascii_hexdigit())
}

/// The outcome by the sending server's answer, when it refused at once, at handover
/// of the email, and not with a bounce later. `status` is the enhanced code (`5.1.1`) or
/// empty; `said` is the server's words.
pub fn judge(code: u16, status: &str, said: &str) -> Fate {
    let status = if is_status(status) {
        status.to_string()
    } else {
        status_in(said).unwrap_or_else(|| if (400..500).contains(&code) { "4.0.0".into() } else { String::new() })
    };
    fate_of(&status, &said.to_lowercase())
}

/// Subjects mail robots use to report non-delivery.
const BOUNCE_SUBJECTS: &[&str] = &[
    "undeliver",
    "delivery status",
    "delivery failure",
    "delivery failed",
    "delivery has failed",
    "failure notice",
    "mail delivery",
    "returned mail",
    "returned to sender",
    "could not be delivered",
    "couldn't be delivered",
    "delivery problem",
    "non-delivery",
    "nondeliver",
    "delayed",
    "не доставлено",
    "недостав",
    "не удалось доставить",
    "невозможно доставить",
];

/// The outcome by the server's code and words.
///
/// The code outranks the words: it was invented for machines. But half the servers put
/// a generic `5.0.0`, or nothing at all, and then we read the words.
fn fate_of(status: &str, said: &str) -> Fate {
    let mut parts = status.split('.');
    let (class, subject, detail) = (
        parts.next().unwrap_or(""),
        parts.next().unwrap_or(""),
        parts.next().unwrap_or(""),
    );

    if class == "4" {
        return Fate::Soft;
    }
    if class == "5" {
        match (subject, detail) {
            // 5.1.7 and 5.1.8 are about the sender address: it is us they dislike.
            ("1", "7") | ("1", "8") => return Fate::Blocked,
            ("1", _) => return Fate::Hard,
            ("2", "1") => return Fate::Hard,
            ("2", "2") | ("2", "3") | ("3", _) => return Fate::Soft,
            ("4", "1") | ("4", "4") => return Fate::Hard,
            ("4", _) => return Fate::Soft,
            ("7", _) => return Fate::Blocked,
            _ => {}
        }
    }

    let has = |words: &[&str]| words.iter().any(|word| said.contains(word));
    if has(BLOCKED) {
        Fate::Blocked
    } else if has(HARD) {
        Fate::Hard
    } else {
        // A refusal whose reason is not clear at all. The address does not go to
        // the stop list because of it: better to write once more by hand than to lose
        // a live person forever.
        Fate::Soft
    }
}

const HARD: &[&str] = &[
    "user unknown",
    "unknown user",
    "no such user",
    "no such mailbox",
    "no such recipient",
    "no such address",
    "does not exist",
    "doesn't exist",
    "not exist",
    "mailbox not found",
    "recipient not found",
    "user not found",
    "address not found",
    "invalid recipient",
    "invalid mailbox",
    "unknown recipient",
    "recipient address rejected",
    "no mailbox here",
    "account disabled",
    "account has been disabled",
    "account is disabled",
    "mailbox unavailable",
    "mailbox is disabled",
    "not a valid mailbox",
    "host not found",
    "domain not found",
    "no such domain",
    "nxdomain",
    "unrouteable address",
    "unroutable address",
    "name or service not known",
    "addresses failed",
];

const BLOCKED: &[&str] = &[
    "spam",
    "blacklist",
    "blocklist",
    "block list",
    "blocked using",
    "reputation",
    "rejected due to",
    "policy reasons",
    "policy violation",
    "content rejected",
    "message rejected as",
    "dmarc",
    "not authorized to send",
    "access denied",
    "sender denied",
];

fn looks_like_address(word: &str) -> bool {
    let Some((local, host)) = word.rsplit_once('@') else { return false };
    !local.is_empty()
        && host.contains('.')
        && !host.starts_with('.')
        && !host.ends_with('.')
        && word.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '@' | '.' | '-' | '_' | '+' | '=' | '\'' | '%'))
}

/// A code like `5.1.1`: class 2, 4 or 5 and two parts after it.
fn is_status(word: &str) -> bool {
    let parts: Vec<&str> = word.split('.').collect();
    parts.len() == 3
        && matches!(parts[0], "2" | "4" | "5")
        && parts[1..].iter().all(|p| !p.is_empty() && p.len() <= 3 && p.chars().all(|c| c.is_ascii_digit()))
}

/// A code in text for people: `550 5.1.1 User unknown`.
fn status_in(text: &str) -> Option<String> {
    text.split(|c: char| c.is_whitespace() || matches!(c, '(' | ')' | '[' | ']' | ',' | ';' | '#' | '<' | '>'))
        .map(|word| word.trim_matches(|c: char| matches!(c, ':' | '.')))
        .find(|word| is_status(word) && !word.starts_with('2'))
        .map(str::to_string)
}

/// The line in which the server explains itself: the one starting with the reply code.
fn said_in(text: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .find(|line| {
            let code: String = line.chars().take(3).collect();
            code.len() == 3
                && matches!(code.as_bytes()[0], b'4' | b'5')
                && code.chars().all(|c| c.is_ascii_digit())
                && line[3..].starts_with([' ', '-'])
        })
        .map(str::to_string)
        .or_else(|| {
            // No code: take the line where a refusal is mentioned.
            text.lines().map(str::trim).find(|line| {
                let lower = line.to_lowercase();
                HARD.iter().chain(BLOCKED).any(|word| lower.contains(word))
            }).map(str::to_string)
        })
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(300).collect()
}

fn bare(id: &str) -> String {
    id.trim().trim_matches(['<', '>']).to_string()
}

/// Whether this is an auto-reply: "I am on vacation", "your email was received".
///
/// Headers by the standard (RFC 3834) and by server custom; the subject is for
/// those who set no headers. An auto-reply is not a reply: the person has not read the email
/// yet, and the chain must not stop because of it.
pub fn is_auto_reply(headers: &[(String, String)], subject: &str) -> bool {
    let value = |name: &str| {
        headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.trim().to_ascii_lowercase())
    };
    let has = |name: &str| headers.iter().any(|(n, _)| n.eq_ignore_ascii_case(name));

    if value("auto-submitted").is_some_and(|v| v != "no")
        || value("precedence").is_some_and(|v| v == "auto_reply")
        || has("x-autoreply")
        || has("x-autorespond")
        || has("x-autogenerated")
        || has("x-auto-reply")
    {
        return true;
    }

    let subject = subject.trim().to_lowercase();
    AUTO_SUBJECTS.iter().any(|start| subject.starts_with(start))
}

const AUTO_SUBJECTS: &[&str] = &[
    "automatic reply",
    "auto reply",
    "auto-reply",
    "autoreply",
    "auto:",
    "out of office",
    "out of the office",
    "ooo:",
    "автоответ",
    "автоматический ответ",
    "вне офиса",
    "я в отпуске",
    "automatische antwort",
    "abwesenheit",
    "réponse automatique",
    "respuesta automática",
    "risposta automatica",
];

/// One's own part of an email: what the person wrote themselves, without the quote of our email
/// under it. By this piece we judge what the reply is about.
pub fn own_text(text: &str) -> String {
    let mut out = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        let lower = trimmed.to_lowercase();
        if trimmed.starts_with('>')
            || lower.starts_with("-----original message")
            || lower.starts_with("----- original message")
            || lower.starts_with("-------- пересылаемое")
            || lower.starts_with("-------- исходное")
            || (lower.starts_with("on ") && lower.ends_with("wrote:"))
            || lower.ends_with("пишет:")
            || lower.ends_with("написал:")
            || lower.ends_with("написал(а):")
            || lower.ends_with("a écrit :")
            || lower.ends_with("schrieb:")
            || (lower.starts_with("from:") && out.len() > 0)
            || (lower.starts_with("от:") && out.len() > 0)
        {
            break;
        }
        out.push(line);
    }
    out.join("\n").trim().to_string()
}

/// Whether the person asks not to be written to any more, by their own words in the reply.
///
/// Only a short reply: "unsubscribe me" in two lines is a request, while the same
/// word in a long email about business is most likely about something else.
pub fn asks_out(text: &str) -> bool {
    let own = own_text(text).to_lowercase();
    if own.is_empty() || own.chars().count() > 400 {
        return false;
    }
    OUT_WORDS.iter().any(|word| own.contains(word))
}

const OUT_WORDS: &[&str] = &[
    "unsubscribe",
    "remove me",
    "take me off",
    "stop emailing",
    "stop sending",
    "stop contacting",
    "do not contact",
    "don't contact",
    "do not email",
    "don't email",
    "do not write",
    "opt out",
    "opt-out",
    "отпишите",
    "отписаться",
    "отпишитесь",
    "отписка",
    "не пишите",
    "не писать",
    "удалите меня",
    "удалите мой адрес",
    "уберите меня",
    "исключите меня",
    "не присылайте",
    "прекратите",
    "abmelden",
    "désabonner",
    "darse de baja",
];

#[cfg(test)]
mod tests {
    use super::*;

    /// A Postfix bounce is an exemplary standard report. As lines, as is:
    /// the indentation of a wrapped field is part of the sample.
    const POSTFIX: &str = r#"Return-Path: <>
From: MAILER-DAEMON@mail.fornax.test (Mail Delivery System)
To: derek@fornax.test
Subject: Undelivered Mail Returned to Sender
Message-ID: <20261009.bounce@mail.fornax.test>
MIME-Version: 1.0
Content-Type: multipart/report; report-type=delivery-status;
	boundary="B1.1/mail.fornax.test"

--B1.1/mail.fornax.test
Content-Description: Notification
Content-Type: text/plain; charset=us-ascii

This is the mail system at host mail.fornax.test.

<nobody@gone.test>: host mx.gone.test[203.0.113.9] said: HUMAN-PART

--B1.1/mail.fornax.test
Content-Description: Delivery report
Content-Type: message/delivery-status

Reporting-MTA: dns; mail.fornax.test
Arrival-Date: Fri,  9 Oct 2026 10:00:00 +0300 (MSK)

Final-Recipient: rfc822; nobody@gone.test
Original-Recipient: rfc822;nobody@gone.test
Action: failed
Status: 5.1.1
Remote-MTA: dns; mx.gone.test
Diagnostic-Code: smtp; MACHINE-PART

--B1.1/mail.fornax.test
Content-Description: Undelivered Message
Content-Type: message/rfc822

From: Derek <derek@fornax.test>
To: nobody@gone.test
Subject: Vopros
Message-ID: <11112222-3333@fornax.test>

Hello.

--B1.1/mail.fornax.test--
"#;

    /// A bounce with such server words, the way Postfix writes them: a long
    /// line wrapped with indentation.
    fn postfix(action: &str, status: &str, said: &str) -> String {
        let folded = match said.rsplit_once(' ') {
            Some((head, tail)) if said.len() > 40 => format!("{head}\n    {tail}"),
            _ => said.to_string(),
        };
        POSTFIX
            .replace("HUMAN-PART", &format!("{folded} (in reply to RCPT TO command)"))
            .replace("MACHINE-PART", &folded)
            .replace("Action: failed", &format!("Action: {action}"))
            .replace("Status: 5.1.1", &format!("Status: {status}"))
            .replace('\n', "\r\n")
    }

    const UNKNOWN: &str = "550 5.1.1 <nobody@gone.test>: Recipient address rejected: User unknown in virtual mailbox table";

    #[test]
    fn a_standard_report_is_read_in_full() {
        let raw = postfix("failed", "5.1.1", UNKNOWN);
        // The sample really does wrap: the field takes two lines.
        assert!(raw.contains("virtual mailbox\r\n    table"), "{raw}");

        let bounce = read(raw.as_bytes()).expect("this is a bounce");
        assert_eq!(bounce.fate, Fate::Hard);
        assert_eq!(bounce.recipients, vec!["nobody@gone.test"]);
        assert_eq!(bounce.status, "5.1.1");
        // The server's words in one line, with the wrap joined.
        assert_eq!(bounce.reason, UNKNOWN);
        assert_eq!(bounce.original_id.as_deref(), Some("11112222-3333@fornax.test"));
    }

    /// The same report, but only the email's headers are attached: that is
    /// done when the email is big.
    #[test]
    fn the_email_id_is_taken_from_the_attached_headers_too() {
        let headers_only = postfix("failed", "5.1.1", UNKNOWN)
            .replace("Content-Type: message/rfc822", "Content-Type: text/rfc822-headers")
            .replace("\r\nHello.\r\n", "\r\n");
        let bounce = read(headers_only.as_bytes()).expect("this is a bounce");
        assert_eq!(bounce.original_id.as_deref(), Some("11112222-3333@fornax.test"));
        // The bounce's own id is not taken for our email's id.
        assert_ne!(bounce.original_id.as_deref(), Some("20261009.bounce@mail.fornax.test"));
    }

    #[test]
    fn the_outcome_is_told_by_the_code() {
        let fate = |action: &str, status: &str, said: &str| read(postfix(action, status, said).as_bytes()).map(|b| b.fate);

        // The address does not exist.
        assert_eq!(fate("failed", "5.1.1", "550 5.1.1 user unknown"), Some(Fate::Hard));
        assert_eq!(fate("failed", "5.1.2", "550 5.1.2 bad destination system"), Some(Fate::Hard));
        assert_eq!(fate("failed", "5.2.1", "550 5.2.1 mailbox disabled"), Some(Fate::Hard));
        assert_eq!(fate("failed", "5.4.4", "550 5.4.4 unable to route"), Some(Fate::Hard));
        // We were not let in: the address is not to blame.
        assert_eq!(fate("failed", "5.7.1", "554 5.7.1 blocked using zen.spamhaus.test"), Some(Fate::Blocked));
        assert_eq!(fate("failed", "5.7.26", "550 5.7.26 unauthenticated mail"), Some(Fate::Blocked));
        assert_eq!(fate("failed", "5.1.8", "550 5.1.8 sender address rejected"), Some(Fate::Blocked));
        // Temporary, but the server gave up.
        assert_eq!(fate("failed", "5.2.2", "552 5.2.2 mailbox full"), Some(Fate::Soft));
        assert_eq!(fate("failed", "4.4.7", "delivery time expired"), Some(Fate::Soft));
        // Still trying.
        assert_eq!(fate("delayed", "4.4.1", "connection timed out"), Some(Fate::Delayed));
        // A success report is not a bounce at all.
        assert_eq!(fate("delivered", "2.0.0", "250 ok"), None);
        assert_eq!(fate("relayed", "2.0.0", "250 ok"), None);
    }

    #[test]
    fn without_an_exact_code_the_outcome_is_read_from_the_words() {
        let fate = |said: &str| read(postfix("failed", "5.0.0", said).as_bytes()).map(|b| b.fate);
        assert_eq!(fate("550 No such user here"), Some(Fate::Hard));
        assert_eq!(fate("550 Message rejected as spam by content filter"), Some(Fate::Blocked));
        // "Address rejected", but because of a blacklist: we are to blame, not the address.
        assert_eq!(fate("550 recipient address rejected: listed on blacklist"), Some(Fate::Blocked));
        // The reason is unclear: the address is not buried.
        assert_eq!(fate("554 transaction failed"), Some(Fate::Soft));
    }

    /// A bounce in words, without a machine part: that is how qmail writes.
    #[test]
    fn a_bounce_in_words_is_parsed_too() {
        let raw = "From: MAILER-DAEMON@mx.old.test\r\n\
To: derek@fornax.test\r\n\
Subject: failure notice\r\n\
Content-Type: text/plain\r\n\
\r\n\
Hi. This is the qmail-send program at mx.old.test.\r\n\
I'm afraid I wasn't able to deliver your message to the following addresses.\r\n\
\r\n\
<vasya@old.test>:\r\n\
550 5.1.1 Sorry, no mailbox here by that name.\r\n\
\r\n\
--- Below this line is a copy of the message.\r\n\
\r\n\
Message-ID: <aaaa-bbbb@fornax.test>\r\n\
Subject: Vopros\r\n";
        let bounce = read(raw.as_bytes()).expect("this is a bounce");
        assert_eq!(bounce.fate, Fate::Hard);
        assert!(bounce.recipients.contains(&"vasya@old.test".to_string()), "{:?}", bounce.recipients);
        assert_eq!(bounce.status, "5.1.1");
        assert!(bounce.reason.starts_with("550 5.1.1"), "{}", bounce.reason);
        assert_eq!(bounce.original_id.as_deref(), Some("aaaa-bbbb@fornax.test"));
    }

    /// Exim names the recipient in a header, not in a report.
    #[test]
    fn a_recipient_from_a_header_also_works() {
        let raw = "From: Mail Delivery System <Mailer-Daemon@host.test>\r\n\
To: derek@fornax.test\r\n\
Subject: Mail delivery failed: returning message to sender\r\n\
X-Failed-Recipients: petya@gone.test\r\n\
Auto-Submitted: auto-replied\r\n\
\r\n\
A message that you sent could not be delivered to one or more of its recipients.\r\n\
\r\n\
  petya@gone.test\r\n\
    Unrouteable address\r\n";
        let bounce = read(raw.as_bytes()).expect("this is a bounce");
        assert_eq!(bounce.recipients, vec!["petya@gone.test"]);
        assert_eq!(bounce.fate, Fate::Hard);
    }

    #[test]
    fn an_ordinary_email_and_a_harmless_postmaster_email_are_not_bounces() {
        let plain = "From: Olga <olga@partner.test>\r\nTo: derek@fornax.test\r\nSubject: Re: Vopros\r\n\r\nYes, interesting.\r\n";
        assert_eq!(read(plain.as_bytes()), None);
        // The postmaster writes about business too: a new mailbox greeting does not become
        // a bounce because it was sent by `postmaster@`.
        let hello = "From: postmaster@host.test\r\nTo: derek@fornax.test\r\nSubject: Welcome to your mailbox\r\n\r\nHello.\r\n";
        assert_eq!(read(hello.as_bytes()), None);
    }

    fn headers(lines: &[(&str, &str)]) -> Vec<(String, String)> {
        lines.iter().map(|(n, v)| (n.to_string(), v.to_string())).collect()
    }

    #[test]
    fn an_auto_reply_is_recognised_by_headers_and_by_subject() {
        assert!(is_auto_reply(&headers(&[("Auto-Submitted", "auto-replied")]), "Re: Vopros"));
        assert!(is_auto_reply(&headers(&[("X-Autoreply", "yes")]), "Re: Vopros"));
        assert!(is_auto_reply(&headers(&[("Precedence", "auto_reply")]), "Re: Vopros"));
        // No headers: the subject is what remains.
        assert!(is_auto_reply(&[], "Automatic reply: Vopros"));
        assert!(is_auto_reply(&[], "Автоответ: в отпуске до 20 октября"));
        assert!(is_auto_reply(&[], "Out of Office Re: Vopros"));
        // A live reply is not an auto-reply, even if it has the word "auto".
        assert!(!is_auto_reply(&headers(&[("Auto-Submitted", "no")]), "Re: Vopros"));
        assert!(!is_auto_reply(&[], "Re: auto parts price"));
    }

    #[test]
    fn ones_own_part_of_a_reply_is_separated_from_the_quote() {
        let reply = "Thanks, interesting.\nLet's have a call.\n\nOn Fri, 9 Oct 2026, Derek wrote:\n> Hello!\n> unsubscribe";
        assert_eq!(own_text(reply), "Thanks, interesting.\nLet's have a call.");
        let russian = "Не сейчас.\n\n09.10.2026 10:00, Derek пишет:\n> Здравствуйте";
        assert_eq!(own_text(russian), "Не сейчас.");
    }

    #[test]
    fn a_request_not_to_write_is_recognised_only_in_ones_own_words() {
        assert!(asks_out("Please remove me from your list."));
        assert!(asks_out("Отпишите меня, пожалуйста."));
        assert!(asks_out("STOP emailing me"));
        // The word stands in the quote of our own email: that is not a request.
        assert!(!asks_out("Interesting, tell me more.\n\n> To unsubscribe, press unsubscribe"));
        // An ordinary reply.
        assert!(!asks_out("Yes, send the terms."));
        assert!(!asks_out(""));
    }

    /// A complaint the way mail services send it: a report, fields and the email, either
    /// whole or only its headers.
    fn complaint_of(kind: &str, original: &str) -> String {
        format!(
            "From: feedback@fbl.mail.test\nTo: fbl@fornax.test\nSubject: FW: News\nMessage-ID: <c1@fbl.mail.test>\nMIME-Version: 1.0\n\
             Content-Type: multipart/report; report-type=feedback-report; boundary=\"FF\"\n\n\
             --FF\nContent-Type: text/plain; charset=utf-8\n\nThis is an email abuse report.\n\n\
             --FF\nContent-Type: message/feedback-report\n\nFeedback-Type: {kind}\nUser-Agent: FBL/1.0\nVersion: 1\n\
             Original-Mail-From: <news@fornax.test>\nOriginal-Rcpt-To: <Olga@Partner.test>\nReported-Domain: fornax.test\n\n\
             --FF\n{original}\n--FF--\n"
        )
    }

    #[test]
    fn a_complaint_is_read_both_with_the_email_and_with_headers_only() {
        let token = "0123456789abcdef0123456789abcdef";
        // The original is attached whole: the token comes from our header.
        let whole = complaint_of(
            "abuse",
            &format!("Content-Type: message/rfc822\n\nFrom: news@fornax.test\nTo: olga@partner.test\nSubject: News\nMessage-ID: <m1@fornax.test>\nX-Mailrust-Id: {token}\n\nEmail text.\n"),
        );
        let got = read_complaint(whole.replace('\n', "\r\n").as_bytes()).expect("this is a complaint");
        assert_eq!(got.original_id.as_deref(), Some("m1@fornax.test"));
        assert_eq!(got.recipients, vec!["olga@partner.test".to_string()]);
        assert_eq!(got.token.as_deref(), Some(token));

        // Only headers, ours not among them: the token is taken from the unsubscribe link.
        let headers = complaint_of(
            "abuse",
            &format!("Content-Type: text/rfc822-headers\n\nMessage-ID: <m2@fornax.test>\nList-Unsubscribe: <https://mailrust.com/u/{token}>\nSubject: Novosti\n"),
        );
        let got = read_complaint(headers.as_bytes()).expect("this is a complaint");
        assert_eq!((got.original_id.as_deref(), got.token.as_deref()), (Some("m2@fornax.test"), Some(token)));

        // "This is not spam" is a report, but not a complaint. A bounce and an ordinary email even less so.
        assert_eq!(read_complaint(complaint_of("not-spam", "Content-Type: text/rfc822-headers\n\nMessage-ID: <m3@fornax.test>\n").as_bytes()), None);
        assert_eq!(read_complaint(b"From: a@b.test\nSubject: abuse report\n\nfeedback-report\n"), None);
        // And the other way round: a complaint is not a bounce.
        assert!(read(whole.as_bytes()).is_none());
    }

    #[test]
    fn a_server_refusal_at_handover_is_judged_the_same_way_as_a_bounce() {
        assert_eq!(judge(550, "5.1.1", "User unknown"), Fate::Hard);
        // No code: we read the words.
        assert_eq!(judge(550, "", "No such user here"), Fate::Hard);
        assert_eq!(judge(550, "", "5.7.1 Relay access denied"), Fate::Blocked);
        assert_eq!(judge(554, "5.7.1", "Message rejected as spam"), Fate::Blocked);
        // Temporary stays temporary, whatever the words say.
        assert_eq!(judge(451, "", "user unknown, try later"), Fate::Soft);
        assert_eq!(judge(452, "4.2.2", "Mailbox full"), Fate::Soft);
        // An unclear refusal does not bury the address.
        assert_eq!(judge(550, "", "Rejected"), Fate::Soft);
    }
}
