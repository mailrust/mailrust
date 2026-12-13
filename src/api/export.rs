// SPDX-License-Identifier: AGPL-3.0-only
//! Exporting mail to mbox.
//!
//! The right to leave is part of the right to own. A client from which you cannot take
//! your mail in one file holds you not by convenience but by the
//! impossibility of leaving; that is exactly what is wrong with other people's mail services.
//!
//! The format is mboxrd: Thunderbird, mutt, Apple Mail and any three-line
//! script read it. It is streamed: a mailbox of ten thousand emails is
//! gigabytes, and they must not be gathered in memory.

use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use axum_extra::extract::cookie::CookieJar;
use futures::stream;
use serde::Deserialize;

use super::{AppState, current_user};

#[derive(Deserialize, Default)]
pub struct ExportQuery {
    /// Which folder to export. Empty means all emails of all accessible mailboxes.
    #[serde(default)]
    pub folder: Option<String>,
    #[serde(default, deserialize_with = "super::maybe")]
    pub account_id: Option<i64>,
}

pub async fn mbox(
    State(state): State<AppState>,
    jar: CookieJar,
    Query(query): Query<ExportQuery>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    let role = query.folder.as_deref().and_then(parse_role);
    let ids = match state.store.export_ids(user.id, role, query.account_id) {
        Ok(ids) => ids,
        Err(e) => return super::render_error(e),
    };

    if ids.is_empty() {
        // Nothing to export: send the person back to where they clicked,
        // with an explanation: a bare line of text on an empty page tells
        // them nothing.
        return axum::response::Redirect::to(&format!(
            "/settings?failed={}#export",
            super::urlencode(&crate::i18n::word("export_empty"))
        ))
        .into_response();
    }

    tracing::info!("mbox export: {} emails", ids.len());

    let name = format!(
        "mailrust-{}.mbox",
        query.folder.as_deref().unwrap_or("all")
    );

    // A stream of one email per step: at any moment memory holds one
    // email, not the whole mailbox.
    let store = state.store.clone();
    let body = stream::unfold(ids.into_iter(), move |mut rest| {
        let store = store.clone();
        async move {
            loop {
                let id = rest.next()?;

                // Emails without a downloaded body are skipped silently: going to the server
                // for each of them in the middle of an export would stretch it to
                // hours and hang the connection. Bodies settle on disk anyway
                // during sync.
                let Ok(Some(path)) = store.body_path(id) else {
                    continue;
                };
                let Ok(raw) = std::fs::read(&path) else {
                    continue;
                };

                let from = store.export_envelope(id).unwrap_or_default();
                return Some((Ok::<_, std::io::Error>(entry(&from, &raw)), rest));
            }
        }
    });

    (
        [
            (header::CONTENT_TYPE, "application/mbox".to_string()),
            (
                header::CONTENT_DISPOSITION,
                super::attachment_disposition(&name),
            ),
        ],
        Body::from_stream(body),
    )
        .into_response()
}

/// One mbox entry: the separator, the escaped email, an empty line.
fn entry(from: &(String, i64), raw: &[u8]) -> Vec<u8> {
    let (addr, when) = from;
    let stamp = chrono::DateTime::from_timestamp(*when, 0)
        .unwrap_or_default()
        .format("%a %b %e %T %Y");

    let addr = if addr.is_empty() { "unknown" } else { addr.as_str() };

    let mut out = format!("From {addr} {stamp}\n").into_bytes();
    escape_from_lines(raw, &mut out);
    out.extend_from_slice(b"\n");
    out
}

/// Escapes lines that start with "From ".
///
/// Without it, an email with such a line in its text would cut the file
/// in two: the reader would take it for the start of the next email. The mboxrd rule
/// is to add ">" to existing ">From" lines as well.
fn escape_from_lines(raw: &[u8], out: &mut Vec<u8>) {
    let mut at_line_start = true;
    let mut index = 0usize;

    while index < raw.len() {
        if at_line_start {
            let rest = &raw[index..];
            let mut arrows = 0usize;
            while rest.get(arrows) == Some(&b'>') {
                arrows += 1;
            }
            if rest[arrows..].starts_with(b"From ") {
                out.push(b'>');
            }
        }

        let byte = raw[index];
        out.push(byte);
        at_line_start = byte == b'\n';
        index += 1;
    }

    if !raw.ends_with(b"\n") {
        out.push(b'\n');
    }
}

fn parse_role(raw: &str) -> Option<crate::store::models::FolderRole> {
    use crate::store::models::FolderRole;
    match raw {
        "inbox" => Some(FolderRole::Inbox),
        "sent" => Some(FolderRole::Sent),
        "archive" => Some(FolderRole::Archive),
        "junk" => Some(FolderRole::Junk),
        "trash" => Some(FolderRole::Trash),
        "drafts" => Some(FolderRole::Drafts),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_from_line_in_the_body_does_not_tear_the_file() {
        let mut out = Vec::new();
        escape_from_lines(b"Subject: hi\n\nFrom now on we agree\n>From before\n", &mut out);
        let text = String::from_utf8(out).unwrap();

        assert!(text.contains("\n>From now on"), "{text}");
        assert!(text.contains("\n>>From before"), "{text}");
        // The "From:" header with a colon is not a separator, it is left alone.
        assert!(!text.contains(">Subject"));
    }

    #[test]
    fn an_entry_starts_with_the_separator_and_ends_with_an_empty_line() {
        let entry = entry(&("kto@example.com".into(), 1_700_000_000), b"Subject: x\n\nbody\n");
        let text = String::from_utf8(entry).unwrap();

        assert!(text.starts_with("From kto@example.com "), "{text}");
        assert!(text.ends_with("body\n\n"), "{text}");
    }
}

/// Whether this is a real email separator.
///
/// One "From " at the start of a line is not enough: an ordinary
/// phrase in an email's text starts exactly so, and the first such paragraph would cut the email
/// in the middle. Escaping on export does not always save us: half
/// of the mail programs do not do it.
///
/// So we look at the whole shape of the line: `From <sender> <weekday>
/// <month> <day> <time> <year>`. That is how a separator is written, and how a live phrase
/// almost never is.
fn looks_like_separator(line: &[u8]) -> bool {
    if !line.starts_with(b"From ") {
        return false;
    }

    let text = String::from_utf8_lossy(line);
    let parts: Vec<&str> = text.split_whitespace().collect();

    // "From", the sender and a date of five parts.
    if parts.len() < 7 {
        return false;
    }

    const DAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];

    let has_day = parts.iter().any(|p| DAYS.contains(p));
    let has_month = parts.iter().any(|p| MONTHS.contains(p));
    let has_time = parts.iter().any(|p| {
        p.len() == 8 && p.chars().filter(|c| *c == ':').count() == 2
    });

    has_day && has_month && has_time
}

/// Splits an mbox into emails.
///
/// The file is concatenated emails separated by a `From ` line at the start of
/// a line. Lines inside an email that started the same way were
/// covered with `>` on export: here we bring them back, otherwise the email text
/// slowly gets corrupted.
pub fn split_mbox(raw: &[u8]) -> Vec<Vec<u8>> {
    let mut letters: Vec<Vec<u8>> = Vec::new();
    let mut current: Vec<u8> = Vec::new();
    let mut started = false;

    for line in raw.split_inclusive(|b| *b == b'\n') {
        let is_separator = looks_like_separator(line);

        if is_separator {
            if started && !current.is_empty() {
                letters.push(std::mem::take(&mut current));
            }
            started = true;
            continue;
        }

        if !started {
            continue;
        }

        // Removing the cover: `>From ` → `From `, `>>From ` → `>From `.
        let mut arrows = 0usize;
        while line.get(arrows) == Some(&b'>') {
            arrows += 1;
        }
        if arrows > 0 && line[arrows..].starts_with(b"From ") {
            current.extend_from_slice(&line[1..]);
        } else {
            current.extend_from_slice(line);
        }
    }

    if !current.is_empty() {
        letters.push(current);
    }

    // Empty emails are dropped: an extra separator at the end of the file produces them.
    letters.retain(|letter| letter.iter().any(|b| !b.is_ascii_whitespace()));
    letters
}

#[cfg(test)]
mod import_tests {
    use super::*;

    #[test]
    fn splits_the_file_into_emails_and_removes_the_cover() {
        let file = b"From kto@example.com Mon Aug 11 10:00:00 2026\n\
Subject: first\n\n\
>From now on we agree\n\
>>From before\n\n\
From other@example.com Mon Aug 11 11:00:00 2026\n\
Subject: second\n\nbody\n";

        let letters = split_mbox(file);
        assert_eq!(letters.len(), 2);

        let first = String::from_utf8(letters[0].clone()).unwrap();
        assert!(first.contains("Subject: first"));
        // The cover is removed by exactly one character: the text is back as it was.
        assert!(first.contains("\nFrom now on we agree"), "{first}");
        assert!(first.contains("\n>From before"), "{first}");

        let second = String::from_utf8(letters[1].clone()).unwrap();
        assert!(second.contains("Subject: second"));
    }

    #[test]
    fn a_from_phrase_in_the_body_does_not_start_a_new_email() {
        // This is how clients that do not cover such lines send it: the body
        // starts with "From ...", and naive parsing cut the email in two.
        let file = b"From archive@example.com Tue Nov 14 22:13:20 2023\n\
Subject: letter\n\
Content-Type: text/plain\n\n\
From the archive we learned a lot.\n\
Second line.\n";

        let letters = split_mbox(file);
        assert_eq!(letters.len(), 1, "the email was cut into pieces");

        let text = String::from_utf8(letters[0].clone()).unwrap();
        assert!(text.contains("From the archive we learned"), "{text}");
        assert!(text.contains("Second line"), "{text}");
    }

    #[test]
    fn what_is_exported_reads_back() {
        // What we export ourselves must be parsed by our own
        // parser: otherwise export is a one-way road.
        let mut file = entry(&("a@example.com".into(), 1_700_000_000), b"Subject: x\n\nFrom the start\n");
        file.extend(entry(&("b@example.com".into(), 1_700_000_100), b"Subject: y\n\nbody\n"));

        let letters = split_mbox(&file);
        assert_eq!(letters.len(), 2);
        assert!(String::from_utf8(letters[0].clone()).unwrap().contains("\nFrom the start"));
    }
}

/// A file shared by link.
///
/// Without sign-in: the link is the key, and the recipient is a person outside who
/// has no account here and should not have one.
pub async fn shared_file(
    State(state): State<AppState>,
    axum::extract::Path(token): axum::extract::Path<String>,
) -> Response {
    let Ok(Some(share)) = state.store.share_by_token(&token) else {
        // The same answer for a missing link and an expired one:
        // the difference would hint that something was once there.
        return StatusCode::NOT_FOUND.into_response();
    };

    let Ok(bytes) = std::fs::read(&share.path) else {
        return StatusCode::NOT_FOUND.into_response();
    };

    state.store.count_download(share.id).ok();

    (
        [
            (header::CONTENT_TYPE, share.mime.clone()),
            (
                header::CONTENT_DISPOSITION,
                super::attachment_disposition(&share.name),
            ),
        ],
        bytes,
    )
        .into_response()
}
