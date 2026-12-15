// SPDX-License-Identifier: AGPL-3.0-only
//! Pages: the sign-in form and the mail screen.

use axum::extract::{Query, State};
use axum::http::HeaderMap;
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum_extra::extract::cookie::CookieJar;
use serde::{Deserialize, Serialize};

use super::{
    AppState, LangQuery, PageContext, asset_version, compose, current_user, page_context,
    remember_locale, render_error, resolve_locale, urlencode,
};
use crate::i18n;


/// What we show in the list. The folders differ, but there is one selection for all: otherwise
/// each screen would have to be assembled separately.
#[derive(Debug, Clone, PartialEq, Eq)]
enum View {
    Inbox,
    Flagged,
    /// Unfinished emails: they are ours, not the server's.
    Drafts,
    /// Snoozed: they exist, but are not shown until their time.
    Snoozed,
    /// Sent emails we are waiting for a reply to.
    Waiting,
    /// Shared mailbox conversations assigned to the person themselves.
    Assigned,
    /// The send queue: emails that have not left yet.
    Outbox,
    /// A label. Not a folder: the email stays where it lay.
    Label(i64),
    /// A custom folder on the server: one the person created themselves.
    UserFolder(i64),
    Folder(crate::store::models::FolderRole),
}

impl View {
    fn parse(raw: Option<&str>) -> Self {
        use crate::store::models::FolderRole;
        let raw = raw.unwrap_or("");

        if let Some(id) = raw.strip_prefix("label:").and_then(|v| v.parse().ok()) {
            return Self::Label(id);
        }

        if let Some(id) = raw.strip_prefix("box:").and_then(|v| v.parse().ok()) {
            return Self::UserFolder(id);
        }

        match raw {
            "flagged" => Self::Flagged,
            "sent" => Self::Folder(FolderRole::Sent),
            "drafts" => Self::Drafts,
            "snoozed" => Self::Snoozed,
            "waiting" => Self::Waiting,
            "assigned" => Self::Assigned,
            "outbox" => Self::Outbox,
            "junk" => Self::Folder(FolderRole::Junk),
            "trash" => Self::Folder(FolderRole::Trash),
            "archive" => Self::Folder(FolderRole::Archive),
            _ => Self::Inbox,
        }
    }

    /// The column heading key: the same as in the folder name on the left.
    fn title_key(&self) -> &'static str {
        use crate::store::models::FolderRole;
        match self {
            Self::Inbox => "folder_inbox",
            Self::Flagged => "folder_flagged",
            Self::Drafts => "folder_drafts",
            Self::Snoozed => "folder_snoozed",
            Self::Waiting => "folder_waiting",
            Self::Assigned => "folder_assigned",
            Self::Outbox => "folder_outbox",
            // A label's heading is its own name, substituted separately.
            Self::Label(_) => "folder_label",
            // A custom folder's name is also substituted separately.
            Self::UserFolder(_) => "folder_label",
            Self::Folder(FolderRole::Sent) => "folder_sent",
            Self::Folder(FolderRole::Drafts) => "folder_drafts",
            Self::Folder(FolderRole::Junk) => "folder_junk",
            Self::Folder(FolderRole::Trash) => "folder_trash",
            Self::Folder(FolderRole::Archive) => "folder_archive",
            Self::Folder(FolderRole::Inbox) => "folder_inbox",
        }
    }
}

/// Whether a value from the address looks like a mail address. In the "To" field it
/// goes as is, so we let through only what looks like an address:
/// a link with substituted text must not fill the email with whatever.
fn looks_like_recipient(raw: &str) -> bool {
    let raw = raw.trim();
    raw.len() <= 254
        && raw.split_once('@').is_some_and(|(user, domain)| {
            !user.is_empty() && domain.contains('.') && !domain.starts_with('.') && !domain.ends_with('.')
        })
        && !raw.chars().any(|c| c.is_whitespace() || c.is_control() || matches!(c, '<' | '>' | ',' | ';' | '"'))
}

/// How many emails per page.
///
/// A hundred is about two screens of scrolling on an ordinary monitor: the list
/// stays surveyable, and there are not so many pages that they need
/// separate navigation.
const PAGE_SIZE: i64 = 100;

/// The heading for an email without a subject.
fn no_subject_of(dict: &std::collections::HashMap<String, String>) -> String {
    dict.get("no_subject").cloned().unwrap_or_else(|| "—".into())
}


#[derive(Serialize)]
struct MessageRow {
    id: i64,
    subject: String,
    sender: String,
    /// The sender address, for "find emails from them" in the row menu.
    from_addr: String,
    preview: String,
    when: String,
    when_full: String,
    unread: bool,
    /// Starred.
    flagged: bool,
    /// The email has already been replied to.
    answered: bool,
    has_attachments: bool,
    /// How many emails are in the conversation. One means an ordinary email, no badge.
    thread_size: i64,
    /// The mailbox tone: a number from the palette. By it the unified list shows
    /// which mailbox the email came to; only the styles know the colour itself.
    tone: i64,
    account_label: String,
    /// The email's labels: those the person put on it.
    labels: Vec<RowLabel>,
    /// Until when the email is snoozed. Empty means not snoozed.
    snoozed: String,
    /// The email's files as chips right in the row: the first few, as in
    /// Gmail. An invoice can be opened without opening the email.
    files: Vec<RowFile>,
    /// How many files did not fit in the row.
    files_more: usize,
    /// A shared mailbox: who the conversation is assigned to. Empty means nobody.
    assignee: String,
    /// Assigned to the person themselves.
    mine: bool,
    /// How many notes are in its discussion within the team.
    notes: i64,
}

/// A file in a list row.
#[derive(Serialize)]
struct RowFile {
    /// The email part number: the file is served by it.
    index: usize,
    name: String,
    /// What can be shown right here: `image`, `pdf`, `text`. Empty means
    /// save only.
    preview: String,
    /// How the file can be dangerous, as a key; empty means it cannot.
    risk: String,
    /// The same in words, as a hint at the chip.
    risk_word: String,
}

/// Words about a file's risk: `risk_<key>`.
fn risk_word(risk: crate::files::Risk, dict: &std::collections::HashMap<String, String>) -> String {
    if risk == crate::files::Risk::None {
        return String::new();
    }
    dict.get(&format!("risk_{}", risk.key())).cloned().unwrap_or_default()
}

/// How many files we show in a list row.
const ROW_FILES: usize = 3;

/// The email's files for a list row, from what is recorded in the index.
fn row_files(
    listed: Option<&str>,
    dict: &std::collections::HashMap<String, String>,
) -> (Vec<RowFile>, usize) {
    let all: Vec<crate::mailview::ListedFile> = listed
        .and_then(|raw| serde_json::from_str(raw).ok())
        .unwrap_or_default();
    let more = all.len().saturating_sub(ROW_FILES);
    let shown = all
        .into_iter()
        .take(ROW_FILES)
        .map(|file| {
            let risk = file.risk();
            RowFile {
                // Dangerous ones are not shown in place: they are only saved, and
                // that after a question.
                preview: if risk == crate::files::Risk::None { preview_kind(&file.name, &file.mime).to_string() } else { String::new() },
                name: attachment_title(&file.name, &file.mime, file.index, dict),
                index: file.index,
                risk: risk.key().to_string(),
                risk_word: risk_word(risk, dict),
            }
        })
        .collect();
    (shown, more)
}

/// A label in a list row: only what is drawn.
#[derive(Serialize, Clone)]
struct RowLabel {
    id: i64,
    name: String,
    tone: i64,
}

/// An email in the send queue.
#[derive(Serialize)]
struct OutboxRow {
    id: i64,
    subject: String,
    recipients: String,
    when: String,
    /// `waiting`, `sending` or `failed`.
    status: String,
    error: String,
    /// The email waits for its hour, not for the next seconds.
    scheduled: bool,
}

/// The emails of one day. The list is split into days because in mail time is
/// the main coordinate: "when it arrived" a person remembers better than "from whom".
/// The day heading sticks on scrolling and works as a mark on a scale.
#[derive(Serialize)]
struct DayGroup {
    /// "Today", "Yesterday", "Monday, 5 October". Empty means the list is not
    /// split by days, and there is no heading.
    label: String,
    rows: Vec<MessageRow>,
}


#[derive(Deserialize, Default)]
pub struct MailQuery {
    #[serde(default)]
    pub q: String,
    #[serde(default)]
    pub lang: Option<String>,
    /// Which email is open in the right column.
    #[serde(default, deserialize_with = "super::maybe")]
    pub id: Option<i64>,
    /// The user pressed "show images" for this email.
    #[serde(default, deserialize_with = "super::maybe")]
    pub images: Option<u8>,
    /// Show a laid-out email without its layout, in our font.
    #[serde(default, deserialize_with = "super::maybe")]
    pub plain: Option<u8>,
    /// The email editor is open: `new`, `reply`, `reply-all`, `forward`.
    #[serde(default)]
    pub compose: Option<String>,
    /// Whom a new email is to, when writing starts from the address book. Not
    /// `to`: that name is taken by the "to" search field.
    #[serde(default)]
    pub rcpt: String,
    /// The sending error text: it comes back with a redirect after a failure.
    #[serde(default)]
    pub error: Option<String>,
    /// The email has just left.
    #[serde(default, deserialize_with = "super::maybe")]
    pub sent: Option<u8>,
    /// The undo key of the last action: the "bring back" bar is drawn by it.
    #[serde(default)]
    pub undo: Option<String>,
    /// How the undo ended: `1` brought back, `0` the time ran out.
    #[serde(default)]
    pub undone: Option<String>,
    /// On how many emails the last action did not go through.
    #[serde(default, deserialize_with = "super::maybe")]
    pub fail: Option<i64>,
    /// How many emails could not be assigned: there is nobody to assign to in their mailbox.
    #[serde(default, deserialize_with = "super::maybe")]
    pub lone: Option<i64>,
    /// A refusal we have words for, as a dictionary key.
    #[serde(default)]
    pub told: Option<String>,
    /// What came of the task for an email, also as a key (`task_added`).
    #[serde(default)]
    pub task: Option<String>,
    /// The result of unsubscribing from a newsletter: `1` worked, `0` did not.
    #[serde(default)]
    pub unsub: Option<String>,
    /// The result of answering an invitation.
    #[serde(default)]
    pub rsvp: Option<String>,
    /// Which folder we show: `flagged`, `sent`, `drafts`, `junk`, `trash`,
    /// `archive`. Empty means the unified inbox.
    #[serde(default)]
    pub folder: Option<String>,
    /// The inbox tab: `news` newsletters, `auto` notifications, `all`
    /// everything. Empty means "Primary".
    #[serde(default)]
    pub cat: Option<String>,
    /// What to order the list by: date, sender, size, subject.
    #[serde(default)]
    pub sort: Option<String>,
    /// Advanced search fields. Empty ones do not get into the query.
    #[serde(default)]
    pub from: String,
    #[serde(default)]
    pub to: String,
    #[serde(default)]
    pub subj: String,
    #[serde(default, deserialize_with = "super::maybe")]
    pub att: Option<u8>,
    #[serde(default, deserialize_with = "super::maybe")]
    pub unseen: Option<u8>,
    #[serde(default, deserialize_with = "super::maybe")]
    pub box_id: Option<i64>,
    /// Over how many days to search: 1, 7, 30, 365.
    #[serde(default, deserialize_with = "super::maybe")]
    pub days: Option<i64>,
    /// Which list page we show. The first is one.
    #[serde(default, deserialize_with = "super::maybe")]
    pub page: Option<i64>,
    /// The queue id of the email that has just left: while it
    /// waits, it can be brought back.
    #[serde(default, deserialize_with = "super::maybe")]
    pub queued: Option<i64>,
    /// Undo was too late: the email has already left.
    #[serde(default, deserialize_with = "super::maybe")]
    pub late: Option<u8>,
    /// An action "on all" did not go through: there turned out to be too many emails.
    #[serde(default, deserialize_with = "super::maybe")]
    pub many: Option<u8>,
    /// The conversation is no longer ignored.
    #[serde(default)]
    pub muted: Option<String>,
    /// One piece of the page is requested: `reader` means only the reading column.
    ///
    /// Opening an email should not cost a whole page: the list, the mailboxes and
    /// the header are already drawn and do not change, while the server may stand on another
    /// continent, where every extra round trip is a quarter of a second of waiting.
    #[serde(default)]
    pub partial: Option<String>,
}

/// An open email for the template.
#[derive(Serialize)]
struct OpenMail {
    id: i64,
    subject: String,
    sender: String,
    sender_initial: String,
    avatar_tone: i64,
    from_addr: String,
    /// The sender address in a form fit for a link: "find in contacts",
    /// "rule for the sender".
    from_link: String,
    /// Which inbox tab this sender's emails lie in, taking into account
    /// the person's word about them.
    kind: String,
    /// The sender can be blocked: it is not one's own address.
    can_block: bool,
    /// They are already blocked: their emails go to spam.
    blocked: bool,
    reply_to_addr: String,
    to_line: String,
    cc_line: String,
    /// The blind copy. Only one's own emails in "Sent" have it.
    bcc_line: String,
    when_full: String,
    size: String,
    tone: i64,
    account_label: String,
    /// The email is flagged.
    flagged: bool,
    /// The email lies in spam: instead of "spam" we offer "not spam".
    in_junk: bool,
    /// The sender's domain, if its icon already lies with us.
    logo_domain: String,
    /// The authenticity checks passed: the sender is who they claimed to be.
    verified: bool,
    /// The check failed: the email is signed not by the one in whose name it came.
    suspicious: bool,
    /// The whole laid-out email: the content of the window without permissions. Empty means
    /// the email is simple and is shown in our layout from `html`.
    frame: String,
    /// The email has its own layout, which means the view can be switched.
    designed: bool,
    /// The person asked to show it without the layout.
    plain: bool,
    html: String,
    blocked_images: usize,
    show_images: bool,
    attachments: Vec<OpenAttachment>,
    /// An antivirus is connected: about files it has not seen yet, the page
    /// will ask by itself, without holding up the email.
    antivirus: bool,
    /// There are dangerous files: "download all" will ask first too.
    files_risky: bool,
    spf: Option<String>,
    dkim: Option<String>,
    dmarc: Option<String>,
    /// The sender asks for an unsubscribe: we show a button instead of looking for a link in the text.
    unsubscribe: bool,
    /// How exactly we unsubscribe: `one-click`, `mail` or `link`.
    unsubscribe_kind: String,
    /// The unsubscribe page address: only for the case when there is no other way.
    unsubscribe_url: String,
    /// `Reply-To` does not match `From`: a common sign of forgery.
    reply_to_mismatch: bool,
    /// The email this panel belongs to: the buttons above the conversation and
    /// the reply buttons under it refer to it. The other emails of the feed are read-only.
    current: bool,
    /// The email came unread: the page will tell the server that it
    /// was shown.
    fresh: bool,
    /// Where the email lies, if not where it usually belongs: `trash` or
    /// `junk`. In the conversation feed such an email is marked.
    place: String,
    /// The conversation is ignored: its new emails do not land in the inbox.
    muted: bool,
    /// A meeting invitation, if it came as an attachment.
    invite: Option<InviteCard>,
    /// Labels put on the email.
    labels: Vec<RowLabel>,
    /// Until when the email is snoozed.
    snoozed: String,
    /// The encryption state: empty for an ordinary email, otherwise "locked"
    /// or "decrypted with your key".
    encryption: String,
    /// Whom the sender asks to be told about reading. Empty means they do not ask.
    receipt_to: String,
    /// One's own note on the email.
    note: String,
    /// The assistant's summary of the email, if one was made already.
    brief: String,
    /// Reaction icons under the email.
    reactions: Vec<crate::store::reactions::Reaction>,
    /// A reaction can be put on the email: it is from a person, came to us
    /// openly, and it has few recipients.
    can_react: bool,
}

/// A meeting invitation: what is shown as a card above the email.
#[derive(Serialize)]
struct InviteCard {
    summary: String,
    when: String,
    location: String,
    organizer: String,
    description: String,
    /// The meeting was cancelled: there is nothing to answer any more.
    cancelled: bool,
}

/// An email in the conversation feed. Collapsed, as a "who, start, when" line;
/// expanded, in full. A long conversation hides its middle: under
/// a "N more emails" stack lie lines marked `tucked`.
#[derive(Serialize)]
struct TalkItem {
    id: i64,
    sender: String,
    initial: String,
    tone: i64,
    when: String,
    preview: String,
    unread: bool,
    /// This is the panel's email; see `OpenMail::current`.
    current: bool,
    /// Hidden under the stack until it is expanded.
    tucked: bool,
    /// A stack stands before this line: how many emails it hides.
    stack: usize,
    /// The whole email. `None` means collapsed.
    mail: Option<minijinja::Value>,
}

/// How many unread emails of a conversation we expand at once. More is
/// no longer "what is new" but the whole conversation at once: every email is read
/// from disk and cleaned.
const TALK_OPEN: usize = 5;
/// More than this many collapsed in a row, and the middle goes under a stack.
const TALK_FOLD: usize = 4;

/// What stands in the panel on the right: the panel's email, its conversation feed and
/// the editor, if someone writes in it.
#[derive(Default)]
struct Panel {
    /// The panel's email, for the buttons above the feed.
    open: Option<minijinja::Value>,
    talk: Vec<TalkItem>,
    composer: Option<compose::Composer>,
    /// The editor stands under the email being replied to, not instead of it.
    inline: bool,
    /// The panel's email id: where to return after closing the reply. Needed even
    /// when the email itself is not in the answer (only the editor was asked for).
    letter: Option<i64>,
}

#[derive(Serialize)]
struct OpenAttachment {
    index: usize,
    name: String,
    mime: String,
    size: String,
    /// A short type label: PDF, DOCX, PNG. From the file name, not from the MIME type:
    /// in emails it is all too often `application/octet-stream`.
    kind: String,
    /// What can be shown right here: `image`, `pdf`, `text`.
    /// Empty means download only.
    preview: String,
    /// How the file can be dangerous, as a key; empty means it cannot.
    risk: String,
    /// The same in words, as a line on the tile.
    risk_word: String,
    /// What to ask before giving out the file.
    risk_ask: String,
    /// Cannot be downloaded: the administrator banned programs from emails.
    blocked: bool,
    /// What the antivirus said, if it has spoken already: `clean`, `infected`, `big`.
    check: String,
    /// The name of what was found, for an infected one.
    virus: String,
}

/// A name for an attachment that has none.
///
/// Parts of service emails come without names: non-delivery reports, server
/// answers. "unnamed" on a card says nothing; the file type says
/// at least what is inside.
fn attachment_title(
    name: &str,
    mime: &str,
    index: usize,
    dict: &std::collections::HashMap<String, String>,
) -> String {
    let name = name.trim();
    if !name.is_empty() {
        return name.to_string();
    }

    let word = |key: &str| dict.get(key).cloned().unwrap_or_else(|| key.to_string());

    let kind = match mime.split(';').next().unwrap_or("").trim() {
        "message/delivery-status" => word("att_delivery"),
        "message/rfc822" => word("att_message"),
        "text/plain" => word("att_text"),
        "text/html" => word("att_page"),
        "application/pdf" => word("att_pdf"),
        other if other.starts_with("image/") => word("att_image"),
        // An unknown type is shown as is: it still says more
        // than the word "file".
        other if !other.is_empty() => other.to_string(),
        _ => word("att_file"),
    };

    format!("{kind} {}", index + 1)
}

pub async fn login_page(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(query): Query<LangQuery>,
) -> Response {
    if current_user(&state, &jar).is_some() {
        return Redirect::to("/mail").into_response();
    }
    // There is nobody in the installation yet: there is nobody to sign in: first launch comes first.
    if state.store.count_users().is_ok_and(|count| count == 0) {
        return Redirect::to("/setup").into_response();
    }

    let locale = resolve_locale(&jar, &headers, &query);
    let ctx = page_context(locale, &jar);
    let jar = remember_locale(jar, &query, locale);

    (jar, render_login(&state, &ctx, None)).into_response()
}

pub fn render_login(state: &AppState, ctx: &PageContext, error: Option<&str>) -> Response {
    render_gate(state, ctx, error, "password")
}

/// The same sign-in screen, but at the code entry step.
pub fn render_gate(
    state: &AppState,
    ctx: &PageContext,
    error: Option<&str>,
    step: &str,
) -> Response {
    let template = match state.templates.get_template("login.html") {
        Ok(t) => t,
        Err(e) => return render_error(e.into()),
    };

    let rendered = template.render(minijinja::context! {
        t => ctx.dict.clone(),
        locale => ctx.locale,
        locales => ctx.locales.clone(),
        asset_version => asset_version(),
        look => ctx.look,
        error => error,
        step => step,
        demo => crate::demo::on(),
        // Hosting mode: people sign in with their mailbox address and its password.
        mailbox => crate::hosting::setup(&state.store).ready(),
        // Single sign-on is set up: the page has a button with the service name.
        sso => Some(state.store.sso_shown()).filter(|shown| shown.ready).map(|shown| shown.label),
    });

    match rendered {
        Ok(html) => Html(html).into_response(),
        Err(e) => render_error(e.into()),
    }
}

pub async fn mail_page(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(query): Query<MailQuery>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    let lang_query = LangQuery {
        lang: query.lang.clone(),
    };
    let locale = resolve_locale(&jar, &headers, &lang_query);
    let ctx = page_context(locale, &jar);
    let jar = remember_locale(jar, &lang_query, locale);

    // One email card: the conversation feed asks for it when the person
    // expands a collapsed email. Neither a list nor a panel around it.
    if query.partial.as_deref() == Some("card") {
        let Some(id) = query.id else {
            return axum::http::StatusCode::NOT_FOUND.into_response();
        };
        let look = Reading {
            images: query.images == Some(1),
            plain: query.plain == Some(1),
            peek: headers.contains_key(PEEK_HEADER),
        };
        return match load_open_mail(&state, &user, id, look, &ctx.dict).await {
            Ok(Some(mail)) => match build_card(&state, &user, &query, &ctx, mail) {
                Ok(html) => (jar, Html(html)).into_response(),
                Err(e) => render_error(e),
            },
            Ok(None) => axum::http::StatusCode::NOT_FOUND.into_response(),
            Err(e) => {
                tracing::warn!("email {id} not opened: {e:#}");
                axum::http::StatusCode::NOT_FOUND.into_response()
            }
        };
    }

    let mut panel = Panel::default();

    // The editor. A new email takes the whole panel; a reply and a forward
    // stand under the email being replied to, as in Gmail: the email
    // stays before one's eyes while the reply is written.
    let mode = query.compose.as_deref().and_then(compose::Mode::parse);
    if let Some(mode) = mode {
        match compose::prepare(&state, &user, mode, query.id, query.box_id, &ctx.dict).await {
            Ok(mut form) => {
                form.error = query.error.clone().filter(|e| !e.trim().is_empty());
                // The email was started from the address book: the recipient is already known.
                // Only for a new email and only while the field is empty:
                // a reply and a draft have their own recipient.
                if mode == compose::Mode::New && form.to.is_empty() && looks_like_recipient(&query.rcpt) {
                    form.to = query.rcpt.trim().to_string();
                }
                form.name_people(&state, &user);
                panel.composer = Some(form);
            }
            Err(e) => return render_error(e),
        }
    }

    // Which email to show in the panel: the one named in the address, or the one
    // being replied to. A draft has its own id in the address,
    // and the email it replies to is recorded in it.
    let letter = match (&panel.composer, mode) {
        (None, _) => query.id,
        (Some(_), Some(compose::Mode::New)) => None,
        (Some(form), Some(compose::Mode::Draft)) => Some(form.reply_id).filter(|id| *id > 0),
        (Some(_), _) => query.id,
    };

    // Only the editor is asked for: the email is already on screen, and there is no point
    // assembling it again: it is enough to know that it exists and is accessible.
    let only_composer = query.partial.as_deref() == Some("composer");
    if let (Some(id), true) = (letter, only_composer) {
        if state.store.get_message(user.id, id).ok().flatten().is_some() {
            panel.inline = panel.composer.is_some();
            panel.letter = Some(id);
        }
    }

    // The email loads before the page is assembled: it may need to go
    // to IMAP, and it is the only part of the screen that waits for the network.
    if let Some(id) = letter.filter(|_| !only_composer) {
        let look = Reading {
            images: query.images == Some(1),
            plain: query.plain == Some(1),
            // The page requested the email in advance, while the person only
            // moved the cursor to it. It may never have to be shown.
            peek: headers.contains_key(PEEK_HEADER),
        };
        match load_open_mail(&state, &user, id, look, &ctx.dict).await {
            Ok(Some(mail)) => {
                let (open, talk) = load_talk(&state, &user, mail, look, &ctx.dict).await;
                panel.open = Some(open);
                panel.talk = talk;
                panel.inline = panel.composer.is_some();
                panel.letter = Some(id);
            }
            Ok(None) => {}
            Err(e) => tracing::warn!("email {id} not opened: {e:#}"),
        }
    }

    match query.partial.as_deref() {
        // Only the panel: the email or the editor.
        Some("reader") => match build_reader(&state, &user, &query, &ctx, panel) {
            Ok(html) => (jar, Html(html)).into_response(),
            Err(e) => render_error(e),
        },
        // Only the reply editor: the email being replied to already stands
        // in the panel, and there is no point redrawing it for the form under it.
        Some("composer") => match build_reader(&state, &user, &query, &ctx, panel) {
            Ok(html) => (jar, Html(html)).into_response(),
            Err(e) => render_error(e),
        },
        _ => match build_mail_page(&state, &user, &query, &ctx, panel) {
            Ok(html) => (jar, Html(html)).into_response(),
            Err(e) => render_error(e),
        },
    }
}

/// What of an attachment can be shown right in the email.
///
/// The type is taken from the file name: in emails the MIME type is all too often
/// `application/octet-stream`, and it cannot be trusted. The list is short
/// on purpose: we show only what the browser will surely draw by itself
/// without launching a third-party program.
fn preview_kind(name: &str, mime: &str) -> &'static str {
    let ext = name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();

    match ext.as_str() {
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "svg" => "image",
        "pdf" => "pdf",
        "txt" | "log" | "csv" | "md" => "text",
        _ if mime.starts_with("image/") => "image",
        _ if mime == "application/pdf" => "pdf",
        _ => "",
    }
}

/// An image embedded in the email itself: the markup names it by `cid:`, and
/// we serve it at our own address: the browser does not know the `cid:` scheme.
pub async fn inline_image(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::extract::Path((id, cid)): axum::extract::Path<(i64, String)>,
) -> Response {
    let not_found = || axum::http::StatusCode::NOT_FOUND.into_response();

    let Some(user) = current_user(&state, &jar) else {
        return not_found();
    };
    let Ok(Some(message)) = state.store.get_message(user.id, id) else {
        return not_found();
    };
    let Ok(accounts) = state.store.list_accounts(user.id) else {
        return not_found();
    };
    let Some(account) = accounts.iter().find(|a| a.id == message.account_id) else {
        return not_found();
    };
    let Ok(raw) = state.raw_message(account, &message).await else {
        return not_found();
    };

    match crate::mailview::inline_image(&raw, &cid) {
        Some(file) => (
            [
                (axum::http::header::CONTENT_TYPE, file.mime),
                // The email does not change: the image need not be requested again.
                (
                    axum::http::header::CACHE_CONTROL,
                    "private, max-age=86400".to_string(),
                ),
                (
                    axum::http::header::CONTENT_SECURITY_POLICY,
                    "sandbox; default-src 'none'".to_string(),
                ),
            ],
            file.bytes,
        )
            .into_response(),
        None => not_found(),
    }
}

/// How to serve an attachment: show it here or save it to disk.
#[derive(Deserialize, Default)]
pub struct FileQuery {
    /// `1` means show in the browser, otherwise download.
    #[serde(default, deserialize_with = "super::maybe")]
    pub view: Option<u8>,
}

/// Serves an email attachment, for download or for viewing.
pub async fn attachment(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::extract::Path((id, index)): axum::extract::Path<(i64, usize)>,
    Query(params): Query<FileQuery>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    let loaded = load_attachment(&state, &user, id, index).await;

    // Before giving out a file, two questions: is downloading this
    // forbidden, and what does the antivirus think of it. The email tile will say the same
    // in words in advance; here is the bolt for the case of a direct link.
    if let Ok(Some(file)) = &loaded {
        if let Some(refusal) = file_refusal(&state, id, index, file).await {
            return refusal;
        }
    }

    match loaded {
        // Viewing without downloading. The type is our own, not from the email: a foreign
        // `text/html` in this window would run as a page of our own
        // domain, with all rights to the session cookie.
        Ok(Some(file)) if params.view == Some(1) => {
            let kind = preview_kind(&file.name, &file.mime);
            let mime = match kind {
                "image" if file.mime.starts_with("image/") && !file.mime.contains("svg") => {
                    file.mime.clone()
                }
                // SVG is a document with scripts inside, so we do not
                // show it but serve it as a file.
                "pdf" => "application/pdf".to_string(),
                "text" => "text/plain; charset=utf-8".to_string(),
                _ => "application/octet-stream".to_string(),
            };

            (
                [
                    (axum::http::header::CONTENT_TYPE, mime),
                    (
                        axum::http::header::CONTENT_DISPOSITION,
                        "inline".to_string(),
                    ),
                    // A sandbox in case the type lied after all: nothing
                    // in this response may execute or go to
                    // the network.
                    (
                        axum::http::header::CONTENT_SECURITY_POLICY,
                        "sandbox; default-src 'none'; img-src 'self' data:; style-src 'unsafe-inline'"
                            .to_string(),
                    ),
                    (
                        axum::http::header::HeaderName::from_static("x-content-type-options"),
                        "nosniff".to_string(),
                    ),
                ],
                file.bytes,
            )
                .into_response()
        }

        Ok(Some(file)) => {
            // A file name is sometimes non-Latin, while a header allows only
            // ASCII. So the name goes twice: as a safe placeholder and
            // as a separate UTF-8 field that browsers understand.
            let ascii: String = file
                .name
                .chars()
                .map(|c| if c.is_ascii_graphic() && c != '"' { c } else { '_' })
                .collect();
            let encoded = urlencode(&file.name);

            (
                [
                    (axum::http::header::CONTENT_TYPE, file.mime),
                    (
                        axum::http::header::CONTENT_DISPOSITION,
                        format!("attachment; filename=\"{ascii}\"; filename*=UTF-8''{encoded}"),
                    ),
                ],
                file.bytes,
            )
                .into_response()
        }
        Ok(None) => axum::http::StatusCode::NOT_FOUND.into_response(),
        Err(e) => {
            tracing::warn!("attachment {index} of email {id} not served: {e:#}");
            axum::http::StatusCode::NOT_FOUND.into_response()
        }
    }
}

/// A refusal to give out a file, as a page with words saying why. `None` means it may be
/// given out.
async fn file_refusal(state: &AppState, id: i64, index: usize, file: &crate::mailview::AttachmentFile) -> Option<Response> {
    let refuse = |text: String| {
        Some(
            (
                axum::http::StatusCode::FORBIDDEN,
                [(axum::http::header::CONTENT_TYPE, "text/plain; charset=utf-8")],
                text,
            )
                .into_response(),
        )
    };

    if state.store.files_blocked() && crate::files::by_content(&file.name, &file.bytes).runs() {
        return refuse(crate::i18n::word("told_file_blocked"));
    }
    match file_verdict(state, id, index, &file.bytes).await {
        Some(check) if check.verdict == "infected" => refuse(crate::i18n::word("told_file_infected").replace("{virus}", &check.name)),
        _ => None,
    }
}

/// What the antivirus thinks of an email file: from what is remembered, and if it has
/// not seen it yet, we ask now and remember. `None` means there is no antivirus
/// or it did not answer: then there is simply nothing to say about the file.
async fn file_verdict(state: &AppState, id: i64, index: usize, bytes: &[u8]) -> Option<crate::store::files::Check> {
    let address = state.store.clamd();
    if address.is_empty() {
        return None;
    }
    if let Some(known) = state.store.file_checks(id).ok()?.into_iter().find(|check| check.index == index) {
        return Some(known);
    }

    let address = crate::clam::parse_address(&address).ok()?;
    let (verdict, name) = match crate::clam::scan(&address, bytes).await {
        Ok(crate::clam::Verdict::Clean) => ("clean", String::new()),
        Ok(crate::clam::Verdict::Infected(name)) => ("infected", name),
        Ok(crate::clam::Verdict::TooBig) => ("big", String::new()),
        Err(e) => {
            // The antivirus did not answer: the file stays unchecked, but not
            // locked: a fallen service must not take people's mail away.
            tracing::warn!("antivirus did not check file {index} of email {id}: {e:#}");
            return None;
        }
    };
    if let Err(e) = state.store.note_file_check(id, index, verdict, &name) {
        tracing::warn!("verdict on file {index} of email {id} not saved: {e:#}");
    }
    if verdict == "infected" {
        tracing::warn!("antivirus found {name} in file {index} of email {id}");
    }
    Some(crate::store::files::Check { index, verdict: verdict.to_string(), name })
}

/// What the antivirus thinks of the email's files, as data, for the open
/// page: it asks about this by itself so that the email does not wait for the check.
pub async fn file_checks(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::extract::Path(id): axum::extract::Path<i64>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return axum::http::StatusCode::UNAUTHORIZED.into_response();
    };
    let Ok(Some(message)) = state.store.get_message(user.id, id) else {
        return axum::http::StatusCode::NOT_FOUND.into_response();
    };
    if state.store.clamd().is_empty() {
        return axum::Json(serde_json::json!({ "av": false, "files": [] })).into_response();
    }
    let accounts = state.store.list_accounts(user.id).unwrap_or_default();
    let Some(account) = accounts.iter().find(|a| a.id == message.account_id) else {
        return axum::http::StatusCode::NOT_FOUND.into_response();
    };
    let Ok(raw) = state.raw_message(account, &message).await else {
        return axum::http::StatusCode::NOT_FOUND.into_response();
    };

    let mut files = Vec::new();
    for listed in crate::mailview::listed_files(&raw) {
        let Some(file) = crate::mailview::attachment_at(&raw, listed.index) else {
            continue;
        };
        if let Some(check) = file_verdict(&state, id, listed.index, &file.bytes).await {
            files.push(serde_json::json!({ "index": check.index, "verdict": check.verdict, "name": check.name }));
        }
    }
    axum::Json(serde_json::json!({ "av": true, "files": files })).into_response()
}

async fn load_attachment(
    state: &AppState,
    user: &crate::store::users::User,
    id: i64,
    index: usize,
) -> anyhow::Result<Option<crate::mailview::AttachmentFile>> {
    let Some(message) = state.store.get_message(user.id, id)? else {
        return Ok(None);
    };

    let accounts = state.store.list_accounts(user.id)?;
    let Some(account) = accounts.iter().find(|a| a.id == message.account_id) else {
        return Ok(None);
    };

    let raw = state.raw_message(account, &message).await?;

    Ok(crate::mailview::attachment_at(&raw, index))
}

/// Unsubscribe from a newsletter.
///
/// The order is thought through: first we try one request, then an email to the unsubscribe
/// address. The server performs both ways, and nothing goes outside except
/// the fact of unsubscribing itself. A link in the browser is opened by the person themselves if
/// there is no other way, and they know they are going to someone else's site.
pub async fn unsubscribe(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::extract::Path(id): axum::extract::Path<i64>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    let back = format!("/mail?id={id}");

    match do_unsubscribe(&state, &user, id).await {
        Ok(true) => Redirect::to(&format!("{back}&unsub=1")).into_response(),
        Ok(false) => Redirect::to(&format!("{back}&unsub=0")).into_response(),
        Err(e) => {
            tracing::warn!("unsubscribe from email {id} failed: {e:#}");
            Redirect::to(&format!("{back}&unsub=0")).into_response()
        }
    }
}

/// Unsubscribes by email: `true` means the request left, `false` means this email
/// cannot be used to unsubscribe (no header, or the path is only through the site).
pub(crate) async fn do_unsubscribe(
    state: &AppState,
    user: &crate::store::users::User,
    id: i64,
) -> anyhow::Result<bool> {
    let Some(message) = state.store.get_message(user.id, id)? else {
        return Ok(false);
    };
    let Some(header) = message.list_unsubscribe.clone() else {
        return Ok(false);
    };

    // Unsubscribing is an action on behalf of the mailbox (a request or an email leaves from its
    // address). Someone the mailbox is open to only for reading is not entitled to it.
    anyhow::ensure!(
        state.store.may_write(user.id, message.account_id)?,
        crate::i18n::told("told_no_rights")
    );

    // The one-click header is not stored in the index: we read it from the email
    // itself, it lies on disk anyway.
    let post_header = read_post_header(state, user, &message).await;
    let options = crate::unsubscribe::parse(&header, post_header.as_deref());

    if options.one_click {
        if let Some(url) = &options.url {
            crate::unsubscribe::one_click(url).await?;
            tracing::info!("one-click unsubscribe: {url}");
            return Ok(true);
        }
    }

    if let Some((addr, subject)) = &options.mailto {
        let accounts = state.store.list_accounts(user.id)?;
        let Some(account) = accounts.iter().find(|a| a.id == message.account_id) else {
            return Ok(false);
        };

        let outgoing = crate::smtp::Outgoing {
            from_addr: account.email.clone(),
            to: vec![addr.clone()],
            subject: subject.clone(),
            text: "unsubscribe".into(),
            ..Default::default()
        };

        let prepared = crate::smtp::build(&outgoing)?;
        let config = crate::mailops::smtp_config(&state.store, &state.key, account)?;

        crate::smtp::send(&config, &account.email, &prepared).await?;
        crate::hosting::spent(&state.store, account.id, 1);
        tracing::info!("unsubscribe by email to {addr}");
        return Ok(true);
    }

    Ok(false)
}

/// The `List-Unsubscribe-Post` header from a raw email.
async fn read_post_header(
    state: &AppState,
    user: &crate::store::users::User,
    message: &crate::store::models::MessageFull,
) -> Option<String> {
    let accounts = state.store.list_accounts(user.id).ok()?;
    let account = accounts.iter().find(|a| a.id == message.account_id)?;

    let raw = state.raw_message(account, message).await.ok()?;

    let text = String::from_utf8_lossy(&raw);
    text.lines()
        // Only the headers: they end with the first empty line. The same
        // line in the email body is just text, and it gives no permission to unsubscribe
        // with one request.
        .take_while(|line| !line.is_empty())
        .find(|line| line.to_ascii_lowercase().starts_with("list-unsubscribe-post:"))
        .and_then(|line| line.split_once(':'))
        .map(|(_, value)| value.trim().to_string())
}

/// The email as is, with all its headers.
///
/// Needed when an email behaves strangely: the headers show which
/// servers it went through and who signed it. Gmail shows this, and rightly
/// so: without it a forgery cannot be figured out.
pub async fn raw_message(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::extract::Path(id): axum::extract::Path<i64>,
    Query(params): Query<FileQuery>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    let Ok(Some(message)) = state.store.get_message(user.id, id) else {
        return axum::http::StatusCode::NOT_FOUND.into_response();
    };

    let accounts = match state.store.list_accounts(user.id) {
        Ok(list) => list,
        Err(_) => return axum::http::StatusCode::NOT_FOUND.into_response(),
    };
    let Some(account) = accounts.iter().find(|a| a.id == message.account_id) else {
        return axum::http::StatusCode::NOT_FOUND.into_response();
    };

    match state.raw_message(account, &message).await {
        // Viewing in the browser as plain text; saving as a `.eml` file
        // that any mail program will open.
        Ok(raw) if params.view == Some(1) => (
            [(axum::http::header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            raw,
        )
            .into_response(),

        Ok(raw) => {
            let name = compose::eml_name(&message.subject);
            let ascii: String = name
                .chars()
                .map(|c| if c.is_ascii_graphic() && c != '"' { c } else { '_' })
                .collect();
            let encoded = urlencode(&name);

            (
                [
                    (axum::http::header::CONTENT_TYPE, "message/rfc822".to_string()),
                    (
                        axum::http::header::CONTENT_DISPOSITION,
                        format!("attachment; filename=\"{ascii}\"; filename*=UTF-8''{encoded}"),
                    ),
                ],
                raw,
            )
                .into_response()
        }

        Err(e) => {
            tracing::warn!("source of email {id} not served: {e:#}");
            axum::http::StatusCode::NOT_FOUND.into_response()
        }
    }
}

/// The email print page.
///
/// Separate and bare: there is no point printing the whole interface, and print styles
/// on top of three columns are an attempt to hide what should not be on paper.
/// Here there is only the email, its headers and its attachments as a list.
pub async fn print_message(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
    axum::extract::Path(id): axum::extract::Path<i64>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    let locale = resolve_locale(&jar, &headers, &LangQuery::default());
    let ctx = page_context(locale, &jar);

    // Images are shown when printing: the person has already opened the email and decided to
    // print it, and a page with holes instead of images is spoiled paper.
    let look = Reading { images: true, plain: false, peek: false };
    let open = match load_open_mail(&state, &user, id, look, &ctx.dict).await {
        Ok(Some(mail)) => mail,
        Ok(None) => return axum::http::StatusCode::NOT_FOUND.into_response(),
        Err(e) => return render_error(e),
    };

    let template = match state.templates.get_template("print.html") {
        Ok(t) => t,
        Err(e) => return render_error(e.into()),
    };

    match template.render(minijinja::context! {
        t => ctx.dict.clone(),
        locale => ctx.locale,
        asset_version => asset_version(),
        open => open,
    }) {
        Ok(html) => Html(html).into_response(),
        Err(e) => render_error(e.into()),
    }
}

/// An answer to an invitation: "yes", "maybe", "no".
///
/// The answer goes as an email to the organizer and carries a `text/calendar` attachment with
/// the decision: by it the calendar on the other side moves the status itself. Without
/// the attachment it would be just an "ok" email that changes nothing.
pub async fn respond_invite(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
    axum::extract::Path((id, decision)): axum::extract::Path<(i64, String)>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    let locale = resolve_locale(&jar, &headers, &LangQuery::default());
    let ctx = page_context(locale, &jar);
    let back = format!("/mail?id={id}");

    let Some(decision) = crate::ics::Decision::parse(&decision) else {
        return Redirect::to(&back).into_response();
    };

    match send_invite_reply(&state, &user, id, decision, &ctx.dict).await {
        Ok(true) => Redirect::to(&format!("{back}&rsvp=1")).into_response(),
        Ok(false) => Redirect::to(&format!("{back}&rsvp=0")).into_response(),
        Err(e) => {
            tracing::warn!("invitation reply not sent: {e:#}");
            Redirect::to(&format!("{back}&rsvp=0")).into_response()
        }
    }
}

async fn send_invite_reply(
    state: &AppState,
    user: &crate::store::users::User,
    id: i64,
    decision: crate::ics::Decision,
    dict: &std::collections::HashMap<String, String>,
) -> anyhow::Result<bool> {
    let Some(message) = state.store.get_message(user.id, id)? else {
        return Ok(false);
    };

    let accounts = state.store.list_accounts(user.id)?;
    let Some(account) = accounts.iter().find(|a| a.id == message.account_id) else {
        return Ok(false);
    };

    // The answer goes out in the mailbox's name: the right to send from it is needed.
    anyhow::ensure!(
        state.store.may_write(user.id, account.id)?,
        crate::i18n::told("told_no_rights")
    );

    let raw = state.raw_message(account, &message).await?;

    let Some(invite) = crate::mailview::calendar_part(&raw).and_then(|b| crate::ics::parse(&b))
    else {
        return Ok(false);
    };

    // The organizer may not have listed themselves in the invitation: then we answer
    // whoever sent the email.
    let to = if invite.organizer.trim().is_empty() {
        message.from_addr.clone()
    } else {
        invite.organizer.clone()
    };

    let word = dict
        .get(decision.key())
        .cloned()
        .unwrap_or_else(|| decision.key().to_string());
    let subject = format!("{word}: {}", invite.summary);
    let body = crate::ics::reply(&invite, &account.email, decision);

    let outgoing = crate::smtp::Outgoing {
        from_name: account.label.clone(),
        from_addr: account.email.clone(),
        to: vec![to],
        subject: subject.clone(),
        text: format!("{word}\n\n{}", invite.summary),
        attachments: vec![crate::smtp::OutgoingFile {
            name: "reply.ics".into(),
            // The method in the type is mandatory: without it the calendar on the other side
            // treats the attachment as just a file and does not move the status.
            mime: "text/calendar; method=REPLY; charset=utf-8".into(),
            bytes: body.into_bytes(),
        }],
        in_reply_to: message.message_id.clone(),
        ..Default::default()
    };

    let prepared = crate::smtp::build(&outgoing)?;

    // Through the same queue as ordinary emails: one sending path, one
    // place to fix if the server refuses.
    state.store.enqueue_mail(&crate::store::outbox::NewQueued {
        user_id: user.id,
        account_id: account.id,
        subject,
        recipients: prepared.recipients.clone(),
        raw: prepared.raw.clone(),
        message_id: prepared.message_id.clone(),
        // An invitation answer has no need for an "undo" delay: it is
        // not an email being written, but one click.
        send_at: chrono::Utc::now().timestamp(),
    })?;

    // The same answer is marked in the calendar: otherwise the grid shows the meeting
    // as if it had not been answered, while the person has just answered.
    state
        .store
        .set_event_answer(user.id, &invite.uid, decision.short())
        .ok();

    Ok(true)
}

/// What is new since the last check, for browser notifications.
///
/// We return JSON instead of keeping an open stream: the page asks once
/// every half minute, and a permanent connection for this is an extra cost on both
/// sides.
pub async fn news(
    State(state): State<AppState>,
    jar: CookieJar,
    Query(query): Query<NewsQuery>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return axum::http::StatusCode::UNAUTHORIZED.into_response();
    };

    let since = query.after.unwrap_or_else(|| chrono::Utc::now().timestamp());

    // Two different questions. "Has the list changed": yes for any email
    // that appeared in the index: it must be shown. "What to notify about": only
    // fresh mail: an archive moved from an old server is also new in the index,
    // but there is no point popping it up before the person.
    let now = chrono::Utc::now().timestamp();
    let changed = state
        .store
        .fresh_since(user.id, since, 0, 1, false)
        .map(|list| !list.is_empty())
        .unwrap_or(false)
        // A shared mailbox: someone took, released or discussed an email: the list rows
        // and the "Assigned to me" counter are no longer the same.
        || state.presence.stirred_since(user.id, since);
    // What the team told the person: assigned an email, called into a discussion.
    // The words are a dictionary key: the page will say them in its language. Which
    // lines it has already heard, the page names by the number of the last one.
    let (said, heard) = state.presence.notices_after(user.id, query.said);
    let team: Vec<serde_json::Value> = said
        .into_iter()
        .map(|notice| serde_json::json!({ "word": notice.word, "id": notice.message_id, "subject": notice.subject }))
        .collect();

    // Notifying is by the person's choice: about everything or only about emails from people.
    let people_only = !state.store.notify_all(user.id);
    let fresh = match state.store.fresh_since(
        user.id,
        since,
        now - crate::store::models::FRESH_MAIL_SECS,
        5,
        people_only,
    ) {
        Ok(list) => list,
        Err(e) => {
            tracing::warn!("new emails not collected: {e:#}");
            return axum::Json(serde_json::json!({ "now": now })).into_response();
        }
    };

    // The number in the tab title is the same as at "Inbox" in the panel.
    let unread: i64 = state
        .store
        .unread_by_account(user.id, super::shell::look(&jar).tabbed())
        .map(|list| list.iter().map(|(_, c)| *c).sum())
        .unwrap_or(0);

    let items: Vec<serde_json::Value> = fresh
        .iter()
        .map(|m| {
            serde_json::json!({
                "id": m.id,
                "sender": if m.from_name.is_empty() { m.from_addr.clone() } else { m.from_name.clone() },
                "subject": m.subject,
            })
        })
        .collect();

    axum::Json(serde_json::json!({
        "now": now,
        "unread": unread,
        "changed": changed,
        "fresh": items,
        "team": team,
        "said": heard,
    }))
    .into_response()
}

#[derive(Deserialize, Default)]
pub struct NewsQuery {
    /// The moment of the previous check in unix seconds.
    #[serde(default, deserialize_with = "super::maybe")]
    pub after: Option<i64>,
    /// The number of the last line from the team the page has already heard.
    #[serde(default, deserialize_with = "super::maybe")]
    pub said: Option<i64>,
}

/// One email card, for the conversation feed: a collapsed email expanded
/// in place. The same piece of template that draws the whole feed.
fn build_card(
    state: &AppState,
    user: &crate::store::users::User,
    query: &MailQuery,
    ctx: &PageContext,
    mail: OpenMail,
) -> anyhow::Result<String> {
    let place = Place { query };
    let item = TalkItem {
        id: mail.id,
        sender: mail.sender.clone(),
        initial: mail.sender_initial.clone(),
        tone: mail.avatar_tone,
        when: mail.when_full.clone(),
        preview: String::new(),
        unread: false,
        current: false,
        tucked: false,
        stack: 0,
        mail: Some(minijinja::Value::from_serialize(&mail)),
    };
    let template = state.templates.get_template("talkitem.html")?;
    Ok(template.render(minijinja::context! {
        t => ctx.dict.clone(),
        look => ctx.look,
        here => place.url(&[]),
        here_open => place.url_open(&[]),
        item => item,
        assist_on => state.store.assistant_ready(user.id),
        // Whether to suggest a continuation while typing: the person turns it on themselves.
        assist_next => state.store.assistant_ready(user.id) && state.store.assist_next(user.id),
    })?)
}

/// Assembles only the reading column: the same template as inside the page.
fn build_reader(
    state: &AppState,
    user: &crate::store::users::User,
    query: &MailQuery,
    ctx: &PageContext,
    panel: Panel,
) -> anyhow::Result<String> {
    let place = Place { query };
    let view = View::parse(query.folder.as_deref());

    let template = state.templates.get_template("reader.html")?;
    Ok(template.render(minijinja::context! {
        t => ctx.dict.clone(),
        locale => ctx.locale,
        // The email panel size: the "expand" button is drawn by it.
        look => ctx.look,
        query => query.q.clone(),
        searching => place.searching(),
        // Where "close" leads: to the same list the email was opened from.
        here => place.url(&[]),
        here_open => place.url_open(&[]),
        in_trash => matches!(view, View::Folder(crate::store::models::FolderRole::Trash)),
        open => panel.open,
        talk => panel.talk,
        composer => panel.composer,
        // The editor stands under the email, not instead of it.
        composer_inline => panel.inline,
        // Only the reply form is asked for, without the panel around it.
        only_composer => query.partial.as_deref() == Some("composer"),
        letter_id => panel.letter,
        // Shared work on the email: who took it, what the team said.
        team => super::team::view(state, user, panel.letter, ctx),
        // The person's tasks for this email.
        tasks => super::tasks::of_letter(state, user, panel.letter, ctx),
        snippets => snippet_list(state, user.id),
        // Whether the assistant is connected: without a key its buttons lead to the settings.
        assist_on => state.store.assistant_ready(user.id),
        // Whether to suggest a continuation while typing: the person turns it on themselves.
        assist_next => state.store.assistant_ready(user.id) && state.store.assist_next(user.id),
        sent => query.sent == Some(1),
        unsub => query.unsub.clone().unwrap_or_default(),
        rsvp => query.rsvp.clone().unwrap_or_default(),
        // The "label" and "move to folder" menus above the email: the same as above the list.
        labels => state.store.list_labels(user.id)?.into_iter().map(|l| minijinja::context! {
            id => l.id,
            name => l.name,
            tone => super::shell::tone_of(l.id),
        }).collect::<Vec<_>>(),
        folders => state
            .store
            .custom_folders(user.id)
            .unwrap_or_default()
            .into_iter()
            .map(|(id, name, _)| minijinja::context! { id => id, name => name })
            .collect::<Vec<_>>(),
    })?)
}

/// Marks an email "read" on the server without holding up the display.
fn push_seen(
    state: &AppState,
    account: &crate::store::users::Account,
    message: &crate::store::models::MessageFull,
) {
    let Ok(config) = state.imap_config(account) else {
        return;
    };
    let pool = state.imap.clone();
    let (account_id, path, uid) = (account.id, message.folder_path.clone(), message.uid);

    tokio::spawn(async move {
        let mut session = pool.acquire(account_id).await;
        if let Err(e) = session.set_flags(&config, &path, &[uid], "\\Seen", true).await {
            tracing::warn!("read flag not sent to the server: {e:#}");
        }
    });
}

/// The header with which the page marks a request "in advance".
///
/// The script requests an email and sections when the cursor has just approached
/// a row: by the click the answer is ready. But moving the cursor is not
/// reading: earlier such a request marked the email read just like a real
/// opening, and mail got "read" by mouse movements over the list.
const PEEK_HEADER: &str = "x-mailrust-peek";

/// How the person asked to show the email.
#[derive(Clone, Copy)]
struct Reading {
    /// Load images from other servers.
    images: bool,
    /// Without the email's layout, in our font.
    plain: bool,
    /// The email is assembled in advance and has not been shown yet: it is not marked
    /// read. When the page really shows it, it will say so
    /// itself; see `seen`.
    peek: bool,
}

/// The page showed the "mailrust was updated" note: it is not shown again.
pub async fn news_seen(State(state): State<AppState>, jar: CookieJar) -> Response {
    use axum::http::StatusCode;
    let Some(user) = current_user(&state, &jar) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    crate::update::news_seen(&state.store, user.id);
    StatusCode::NO_CONTENT.into_response()
}

/// The email was shown to the person: we mark it read: in the index at once, on
/// the server in the background.
///
/// A separate request, because the page gets the email itself in advance
/// (see `PEEK_HEADER`), and only it knows the moment of showing. The answer is empty:
/// the page needs nothing from it.
pub async fn seen(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::extract::Path(id): axum::extract::Path<i64>,
) -> Response {
    use axum::http::StatusCode;

    let Some(user) = current_user(&state, &jar) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let Ok(Some(message)) = state.store.get_message(user.id, id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if message.flags.is_seen() {
        return StatusCode::NO_CONTENT.into_response();
    }

    let accounts = state.store.list_accounts(user.id).unwrap_or_default();
    let Some(account) = accounts.iter().find(|a| a.id == message.account_id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    // Someone the mailbox is open to only for reading does not "read" emails.
    if state.store.may_write(user.id, account.id).unwrap_or(false) {
        state.store.mark_seen(message.id).ok();
        push_seen(&state, account, &message);
    }
    StatusCode::NO_CONTENT.into_response()
}

/// Prepares an email for display: pulls the body, cleans the HTML, collects the attachments.
async fn load_open_mail(
    state: &AppState,
    user: &crate::store::users::User,
    id: i64,
    look: Reading,
    dict: &std::collections::HashMap<String, String>,
) -> anyhow::Result<Option<OpenMail>> {
    let show_images = look.images;
    use crate::mailview;

    let Some(message) = state.store.get_message(user.id, id)? else {
        return Ok(None);
    };

    let accounts = state.store.list_accounts(user.id)?;
    let account = accounts
        .iter()
        .find(|a| a.id == message.account_id)
        .ok_or_else(|| anyhow::Error::new(crate::i18n::told("told_no_mailbox")))?;

    let raw = state.raw_message(account, &message).await?;
    let mut rendered = mailview::render(
        &raw,
        show_images,
        &dict.get("letter_broken").cloned().unwrap_or_default(),
    );

    // The email's files: what the antivirus has already said about them, whether it is connected
    // at all (then the page will ask about unchecked ones) and whether the
    // administrator has banned downloading programs.
    let checks = state.store.file_checks(message.id).unwrap_or_default();
    let block_programs = state.store.files_blocked();
    let antivirus = !state.store.clamd().is_empty();

    // An encrypted email. We read it with our own keys: there may be
    // several, including an old one the email was encrypted with.
    // The cipher is looked for in the raw email, not in the ready markup: the markup has already
    // gone through cleaning and line breaks, and the key block falls apart in it.
    let mut encryption = String::new();
    // We look for the block in the parsed body, not in the raw email: the body arrives
    // encoded, and in raw form "BEGIN PGP" is simply not there.
    let raw_text = mailview::plain_text(&raw);

    // The public keys we know: the signature is verified with them.
    // Verifying "with anything at all" is pointless: a signature of unknown origin
    // is no better than its absence.
    let known: Vec<(String, String)> = state
        .store
        .list_pgp_keys(user.id)?
        .into_iter()
        .map(|k| (k.email, k.public_key))
        .collect();

    // A signed and an encrypted email look the same from outside: both
    // have one and the same wrapper. So we go by the content: first
    // we try to read it as signed, then as a cipher.
    let signed_by = |who: Option<String>| match who {
        // The signature matched: we say whose exactly. Without a name the word
        // "signed" means nothing.
        Some(who) => format!(
            "{} {who}",
            dict.get("pgp_signed_ok").cloned().unwrap_or_default()
        ),
        // There is a signature, but it matches no known key: either
        // we do not have the key, or it is a forgery. Keeping quiet is not allowed.
        None => dict.get("pgp_signed_bad").cloned().unwrap_or_default(),
    };

    if crate::pgp::looks_signed(&raw_text) {
        if let Some((text, who)) = crate::pgp::open_signed(&raw_text, &known) {
            rendered.html = crate::api::compose::to_html(&text);
            encryption = signed_by(who);
        }
    } else if crate::pgp::looks_encrypted(&raw_text) {
        let mut opened = false;

        for secret in state.store.own_secrets(&state.key, user.id)? {
            if let Ok(text) = crate::pgp::decrypt(&raw_text, &secret) {
                rendered.html = crate::api::compose::to_html(&text);
                encryption = dict.get("pgp_opened").cloned().unwrap_or_default();
                opened = true;
                break;
            }
        }

        // It did not decrypt: perhaps it is not a cipher at all but a signature:
        // their wrapper is shared.
        if !opened {
            match crate::pgp::open_signed(&raw_text, &known) {
                Some((text, who)) => {
                    rendered.html = crate::api::compose::to_html(&text);
                    encryption = signed_by(who);
                }
                None => encryption = dict.get("pgp_locked").cloned().unwrap_or_default(),
            }
        }
    }

    // A meeting invitation lies as an attachment, and without parsing it looks like
    // an obscure `invite.ics` file. We parse it and show it as a card.
    let invite = mailview::calendar_part(&raw)
        .and_then(|bytes| crate::ics::parse(&bytes))
        .map(|inv| InviteCard {
            when: inv.when(&i18n::months_full(dict)),
            summary: if inv.summary.trim().is_empty() {
                message.subject.clone()
            } else {
                inv.summary.clone()
            },
            location: inv.location.clone(),
            organizer: inv.organizer.clone(),
            description: inv.description.clone(),
            cancelled: inv.cancelled(),
        });

    // Opened means read. In the index we mark it at once, while to the server
    // the flag goes in the background: there is no point waiting for the server's answer to show the email.
    // Earlier it did not go at all, and an email read here stayed
    // new on the phone.
    //
    // Someone the mailbox is open to only for reading does not "read" emails:
    // otherwise the mailbox owner would stop seeing their new mail.
    //
    // And not when the email is only being prepared for display (`peek`).
    if !look.peek && !message.flags.is_seen() && state.store.may_write(user.id, account.id).unwrap_or(false) {
        state.store.mark_seen(message.id).ok();
        push_seen(state, account, &message);
    }

    // A laid-out email is shown in its own layout, in a window without permissions.
    // A decrypted and a signed one need no window: we have just assembled their text
    // ourselves, and it is not in the email's markup.
    let framed = if encryption.is_empty() {
        mailview::frame(&raw, message.id, show_images)
    } else {
        None
    };
    let designed = framed.is_some();
    let framed = if look.plain { None } else { framed };
    let inline = mailview::inline_indexes(&raw);

    let sender = if message.from_name.is_empty() {
        message.from_addr.clone()
    } else {
        message.from_name.clone()
    };

    // Verified means DMARC matched or the signature of the sender's own domain
    // is valid (`pass` for a signature is recorded only for such; see
    // the verdict parsing). SPF alone is not enough: it checks the envelope, not what
    // the person sees.
    let verified = message.dmarc_result.as_deref() == Some("pass")
        || message.dkim_result.as_deref() == Some("pass");

    let folder_role = state
        .store
        .list_folders(account.id)
        .unwrap_or_default()
        .iter()
        .find(|f| f.id == message.folder_id)
        .and_then(|f| f.role);

    // One's own addresses: by them it is visible whose icons stand under the email and whether
    // one's own can be put.
    let own = super::react::own_addresses(state, user, &accounts);

    Ok(Some(OpenMail {
        id: message.id,
        subject: if message.subject.trim().is_empty() {
            no_subject_of(dict)
        } else {
            message.subject.clone()
        },
        sender_initial: first_letter(&sender),
        avatar_tone: super::shell::tone_of_text(&message.from_addr),
        sender,
        from_link: urlencode(message.from_addr.trim()),
        kind: state
            .store
            .sender_kind(user.id, &message.from_addr)
            .ok()
            .flatten()
            .map(|kind| kind.as_str().to_string())
            .unwrap_or_else(|| message.kind.clone()),
        can_block: super::actions::blockable(state, user, &message.from_addr),
        blocked: state.store.block_rule(user.id, &message.from_addr).ok().flatten().is_some(),
        from_addr: message.from_addr.clone(),
        reply_to_addr: message.reply_to_addr.clone(),
        to_line: message.to_addrs.join(", "),
        cc_line: message.cc_addrs.join(", "),
        bcc_line: mailview::bcc_line(&raw),
        when_full: crate::when::full(message.received_at, dict),
        size: mailview::human_size(message.size as usize, dict),
        tone: super::shell::tone_of(account.id),
        account_label: account.label.clone(),
        flagged: message.flags.has(crate::store::models::Flags::FLAGGED),
        in_junk: folder_role == Some(crate::store::models::FolderRole::Junk),
        // The site icon only for a verified sender. For an email that
        // merely calls itself a bank, the bank's logo next to the name would give
        // exactly the trust it is after.
        logo_domain: crate::logos::domain_of(&message.from_addr)
            .filter(|_| verified)
            .filter(|d| crate::logos::cached(&state.data_dir, d) == Some(true))
            .unwrap_or_default(),
        verified,
        // Suspicious when the check actually failed. A missing
        // signature is not considered suspicious: half the world writes that way.
        suspicious: message.dmarc_result.as_deref() == Some("fail")
            || message.dkim_result.as_deref() == Some("fail")
            || message.spf_result.as_deref() == Some("fail"),
        frame: framed.as_ref().map(|f| f.document.clone()).unwrap_or_default(),
        // Whether the view can be switched: the email has a layout, the only question is
        // whether it is shown now.
        designed,
        plain: look.plain,
        html: mailview::link_cids(&rendered.html, message.id),
        blocked_images: framed
            .as_ref()
            .map(|f| f.blocked_images)
            .unwrap_or(rendered.blocked_images),
        show_images,
        attachments: rendered
            .attachments
            .iter()
            .enumerate()
            // An image the email shows itself is extra in the attachment list.
            // The numbers stay the same: the file is served by
            // them.
            .filter(|(index, _)| !inline.contains(index))
            .map(|(index, a)| {
                let check = checks.iter().find(|check| check.index == index);
                OpenAttachment {
                    index,
                    kind: file_kind(&a.name, dict),
                    // Dangerous ones are not shown in place: they are only saved.
                    preview: if a.risk == crate::files::Risk::None { preview_kind(&a.name, &a.mime).to_string() } else { String::new() },
                    name: attachment_title(&a.name, &a.mime, index, dict),
                    mime: a.mime.clone(),
                    size: mailview::human_size(a.size, dict),
                    risk: a.risk.key().to_string(),
                    risk_word: risk_word(a.risk, dict),
                    risk_ask: if a.risk == crate::files::Risk::None { String::new() } else { dict.get(&format!("risk_ask_{}", a.risk.key())).cloned().unwrap_or_default() },
                    blocked: block_programs && a.risk.runs(),
                    check: check.map(|check| check.verdict.clone()).unwrap_or_default(),
                    virus: check.map(|check| check.name.clone()).unwrap_or_default(),
                }
            })
            .collect(),
        antivirus,
        files_risky: rendered.attachments.iter().enumerate().any(|(index, a)| !inline.contains(&index) && a.risk != crate::files::Risk::None),
        spf: message.spf_result.clone(),
        dkim: message.dkim_result.clone(),
        dmarc: message.dmarc_result.clone(),
        unsubscribe: message.list_unsubscribe.is_some(),
        unsubscribe_kind: message
            .list_unsubscribe
            .as_deref()
            .map(|h| crate::unsubscribe::parse(h, None).kind().to_string())
            .unwrap_or_default(),
        unsubscribe_url: message
            .list_unsubscribe
            .as_deref()
            .and_then(|h| crate::unsubscribe::parse(h, None).url)
            .unwrap_or_default(),
        // A mismatch between From and Reply-To is not a crime by itself (that is how
        // newsletters work), but it is worth showing.
        reply_to_mismatch: !message.reply_to_addr.is_empty()
            && message.reply_to_addr != message.from_addr,
        // The panel's email is set by whoever assembles the feed.
        current: false,
        fresh: !message.flags.is_seen(),
        place: match folder_role {
            Some(crate::store::models::FolderRole::Trash) => "trash".into(),
            Some(crate::store::models::FolderRole::Junk) => "junk".into(),
            _ => String::new(),
        },
        muted: state
            .store
            .is_muted(user.id, message.thread_id.unwrap_or(message.id))
            .unwrap_or(false),
        invite,
        encryption,
        // The sender asks to be told about reading. The person decides: answering
        // silently for them means telling about them what they did not say.
        receipt_to: crate::mailview::receipt_address(&raw),
        // The note lives with us: it is about what the person intends to do,
        // and the other participants of the conversation have no need to know it.
        note: state.store.note_of(user.id, message.id).unwrap_or_default(),
        brief: state.store.brief_of(user.id, message.id).ok().flatten().unwrap_or_default(),
        reactions: state
            .store
            .reactions_of(&[message.id], &own)
            .ok()
            .and_then(|mut found| found.remove(&message.id))
            .unwrap_or_default(),
        can_react: super::react::refusal(&message, &own).is_none()
            && state.store.may_write(user.id, account.id).unwrap_or(false),
        labels: labels_of(&message.keywords, &state.store.list_labels(user.id)?),
        snoozed: message
            .snoozed_until
            .map(|at| crate::when::soon(at, dict))
            .unwrap_or_default(),
    }))
}

/// Assembles the conversation feed around the panel's email.
///
/// A conversation is read whole, as in Gmail: emails in order, old ones
/// on top. The panel's email and what the person has not read yet are expanded;
/// the rest is collapsed into a line and expands with a click. The middle of a long
/// conversation goes under a stack: otherwise one would have to scroll
/// through twenty lines to the needed email.
async fn load_talk(
    state: &AppState,
    user: &crate::store::users::User,
    mut current: OpenMail,
    look: Reading,
    dict: &std::collections::HashMap<String, String>,
) -> (minijinja::Value, Vec<TalkItem>) {
    current.current = true;
    let current_id = current.id;
    let thread = state
        .store
        .get_message(user.id, current_id)
        .ok()
        .flatten()
        .and_then(|m| m.thread_id);
    let open = minijinja::Value::from_serialize(&current);

    let mates = match thread {
        Some(thread_id) => state.store.thread_messages(user.id, thread_id, 0).unwrap_or_default(),
        None => Vec::new(),
    };

    let folded = |m: &crate::store::models::MessageSummary| {
        let sender = if m.from_name.is_empty() { m.from_addr.clone() } else { m.from_name.clone() };
        TalkItem {
            id: m.id,
            initial: first_letter(&sender),
            tone: super::shell::tone_of_text(&m.from_addr),
            sender,
            when: crate::when::brief(m.received_at, dict),
            // For an encrypted email the preview is the cipher block, that is,
            // nothing. Instead we say directly that the email is locked.
            preview: if crate::pgp::looks_signed(&m.preview) {
                crate::pgp::strip_signature(&m.preview)
            } else if crate::pgp::looks_encrypted(&m.preview) {
                dict.get("pgp_preview").cloned().unwrap_or_default()
            } else {
                m.preview.clone()
            },
            unread: !m.flags.is_seen(),
            current: false,
            tucked: false,
            stack: 0,
            mail: None,
        }
    };

    // An email without a conversation (or the thread is not stitched yet): a feed of it alone.
    if !mates.iter().any(|m| m.id == current_id) {
        let mut only = TalkItem {
            id: current_id,
            sender: current.sender.clone(),
            initial: current.sender_initial.clone(),
            tone: current.avatar_tone,
            when: current.when_full.clone(),
            preview: String::new(),
            unread: false,
            current: true,
            tucked: false,
            stack: 0,
            mail: None,
        };
        only.mail = Some(open.clone());
        return (open, vec![only]);
    }

    let mut talk: Vec<TalkItem> = Vec::with_capacity(mates.len());
    let mut budget = TALK_OPEN;
    for mate in &mates {
        let mut item = folded(mate);
        if mate.id == current_id {
            item.current = true;
            item.unread = false;
            item.mail = Some(open.clone());
        } else if !mate.flags.is_seen() && budget > 0 {
            // Unread ones are expanded at once. Images from other servers and
            // the "no layout" view the person turned on for the panel's email, not
            // for the neighbours.
            budget -= 1;
            let reading = Reading { images: false, plain: false, peek: look.peek };
            if let Ok(Some(mail)) = load_open_mail(state, user, mate.id, reading, dict).await {
                item.mail = Some(minijinja::Value::from_serialize(&mail));
            }
        }
        talk.push(item);
    }

    // The stack: in each run of collapsed ones the first and the last
    // lines stay, the rest hides behind "N more".
    let mut at = 0;
    while at < talk.len() {
        if talk[at].mail.is_some() {
            at += 1;
            continue;
        }
        let mut end = at;
        while end < talk.len() && talk[end].mail.is_none() {
            end += 1;
        }
        if end - at > TALK_FOLD {
            for item in &mut talk[at + 1..end - 1] {
                item.tucked = true;
            }
            talk[at + 1].stack = end - at - 2;
        }
        at = end;
    }

    (open, talk)
}

/// Where the person is now: the folder, search, refinements, order, page: everything
/// that stands in the list address.
///
/// Needed so that links on the screen lead "from here". Earlier the address was assembled
/// in the template piece by piece, and pieces got lost: an open email forgot the folder,
/// the next page forgot the order, and after closing an email the person ended up in the
/// inbox, wherever they came from.
struct Place<'a> {
    query: &'a MailQuery,
}

impl Place<'_> {
    fn pairs(&self) -> Vec<(&'static str, String)> {
        let q = self.query;
        let flag = |on: Option<u8>| if on == Some(1) { "1".to_string() } else { String::new() };
        let number = |n: Option<i64>| n.map(|n| n.to_string()).unwrap_or_default();

        [
            ("folder", q.folder.clone().unwrap_or_default()),
            ("cat", q.cat.clone().unwrap_or_default()),
            ("q", q.q.clone()),
            ("from", q.from.clone()),
            ("to", q.to.clone()),
            ("subj", q.subj.clone()),
            ("days", number(q.days)),
            ("box_id", number(q.box_id)),
            ("unseen", flag(q.unseen)),
            ("att", flag(q.att)),
            ("sort", q.sort.clone().unwrap_or_default()),
            ("page", number(q.page.filter(|p| *p > 1))),
        ]
        .into_iter()
        .filter(|(_, value)| !value.trim().is_empty())
        .collect()
    }

    /// The list address with some conditions replaced: `Some` sets a value,
    /// `None` removes it. Changing any condition goes back to the first page.
    fn url(&self, change: &[(&'static str, Option<&str>)]) -> String {
        let mut pairs = self.pairs();

        if !change.is_empty() && !change.iter().any(|(key, _)| *key == "page") {
            pairs.retain(|(key, _)| *key != "page");
        }
        for (key, value) in change {
            pairs.retain(|(k, _)| k != key);
            if let Some(value) = value.filter(|v| !v.is_empty()) {
                pairs.push((key, value.to_string()));
            }
        }

        if pairs.is_empty() {
            return "/mail".into();
        }
        let tail: Vec<String> = pairs
            .iter()
            .map(|(key, value)| format!("{key}={}", urlencode(value)))
            .collect();
        format!("/mail?{}", tail.join("&"))
    }

    /// The same address with an open tail, to append one more condition:
    /// "/mail?folder=sent&" or "/mail?".
    fn url_open(&self, change: &[(&'static str, Option<&str>)]) -> String {
        let url = self.url(change);
        if url.contains('?') { format!("{url}&") } else { format!("{url}?") }
    }

    /// A search is on: words typed or email fields filled in. "Unread",
    /// "with files" and mailbox choice do not count as search: they are refinements, they
    /// narrow what is already shown and do not change the folder.
    fn searching(&self) -> bool {
        let q = self.query;
        !q.q.trim().is_empty()
            || !q.from.trim().is_empty()
            || !q.to.trim().is_empty()
            || !q.subj.trim().is_empty()
            || q.days.is_some()
    }
}


/// Which emails the list shows by these conditions: the place, refinements and
/// order. One place for the page and for actions "on everything here":
/// otherwise "mark all read" would mark something other than what the person sees.
///
/// `tabbed` means the inbox is split into tabs by email kind (the person's
/// setting): then in the inbox we show one tab, not everything.
fn list_of(
    view: &View,
    query: &MailQuery,
    label_keyword: Option<String>,
    tabbed: bool,
) -> crate::store::messages::ListQuery {
    use crate::kind::Kind;
    use crate::store::messages::{ListQuery, Scope, Sort};

    ListQuery {
        // Tabs split only the inbox: in the archive, sent and under
        // a label emails lie by purpose, not by kind.
        category: match (view, tabbed, query.cat.as_deref()) {
            (View::Inbox, true, Some("all")) => None,
            (View::Inbox, true, cat) => Some(cat.and_then(Kind::parse).unwrap_or(Kind::People)),
            _ => None,
        },
        scope: match view {
            View::Flagged => Scope::Flagged,
            View::Snoozed => Scope::Snoozed,
            View::Assigned => Scope::Assigned,
            // A nonexistent label must not show all mail: a flag
            // no email has gives an empty list.
            View::Label(_) => Scope::Label(label_keyword.unwrap_or_else(|| "mrL-none".into())),
            View::UserFolder(id) => Scope::Folder(*id),
            View::Folder(role) => Scope::Role(*role),
            View::Inbox | View::Drafts | View::Outbox | View::Waiting => Scope::Inbox,
        },
        account_id: query.box_id,
        only_accounts: Vec::new(),
        unread_only: query.unseen == Some(1),
        has_attachment: query.att == Some(1),
        sort: Sort::parse(query.sort.as_deref().unwrap_or("")),
    }
}

/// What the list shows at its address: the place with refinements, and
/// the search, if one is on.
///
/// One place both for the page and for actions on the whole list. Search refinements
/// come in two ways: as panel fields and as words in the line itself
/// (`from:olga has:attachment`): what is typed in the line wins.
struct Listing {
    list: crate::store::messages::ListQuery,
    search: Option<crate::store::messages::SearchQuery>,
    /// The search goes not where it was started: over all mail or in a place
    /// named in words (`in:sent`, `label:…`).
    elsewhere: bool,
}

fn listing(
    view: &View,
    query: &MailQuery,
    labels: &[crate::store::labels::Label],
    tabbed: bool,
) -> Listing {
    use crate::query::Place as Where;
    use crate::store::messages::{Scope, SearchQuery};
    use crate::store::models::FolderRole;

    let label_keyword = match view {
        View::Label(id) => labels.iter().find(|l| l.id == *id).map(|l| l.keyword.clone()),
        _ => None,
    };
    let mut list = list_of(view, query, label_keyword, tabbed);

    if !(Place { query }).searching() {
        return Listing { list, search: None, elsewhere: false };
    }

    // Search goes over all mail, wherever it was started from: a person looks for
    // an email, not for the folder it lies in. The exceptions are places
    // the "all mail" search does not look into or that are themselves
    // a selection: trash, spam, a label and a custom folder. There we search inside.
    let stays = matches!(
        list.scope,
        Scope::Role(FolderRole::Trash) | Scope::Role(FolderRole::Junk) | Scope::Label(_) | Scope::Folder(_)
    );
    let mut elsewhere = !stays;
    if !stays {
        list.scope = Scope::Everywhere;
    }
    // People look for an email, not a tab: everything found is shown.
    list.category = None;

    let now = chrono::Utc::now().timestamp();
    let asked = crate::query::parse(&query.q, now);

    // A place and a label named in words outrank where the search started.
    if let Some(named) = asked.place {
        list.scope = match named {
            Where::Inbox => Scope::Inbox,
            Where::Sent => Scope::Role(FolderRole::Sent),
            Where::Drafts => Scope::Role(FolderRole::Drafts),
            Where::Trash => Scope::Role(FolderRole::Trash),
            Where::Junk => Scope::Role(FolderRole::Junk),
            Where::Archive => Scope::Role(FolderRole::Archive),
            Where::Anywhere => Scope::Anywhere,
        };
        elsewhere = true;
    }
    if !asked.label.trim().is_empty() {
        let name = asked.label.trim().to_lowercase();
        // A nonexistent label gives an empty answer, not all mail.
        list.scope = Scope::Label(
            labels
                .iter()
                .find(|l| l.name.to_lowercase() == name)
                .map(|l| l.keyword.clone())
                .unwrap_or_else(|| "mrL-none".into()),
        );
        elsewhere = true;
    }
    if asked.has_attachment {
        list.has_attachment = true;
    }
    if asked.read == Some(false) {
        list.unread_only = true;
    }

    let or_field = |typed: &str, field: &str| {
        if typed.trim().is_empty() { field.to_string() } else { typed.to_string() }
    };
    let search = SearchQuery {
        from: or_field(&asked.from, &query.from),
        to: or_field(&asked.to, &query.to),
        cc: asked.cc.clone(),
        subject: or_field(&asked.subject, &query.subj),
        filename: asked.filename.clone(),
        since: asked.since.or(query.days.map(|d| now - d * 86400)),
        until: asked.until,
        larger: asked.larger,
        smaller: asked.smaller,
        flagged: asked.flagged,
        read_only: asked.read == Some(true),
        muted: asked.muted,
        exclude: asked.exclude.clone(),
        words: asked.words,
        list: list.clone(),
    };

    Listing { list, search: Some(search), elsewhere }
}

/// How many emails we allow to be touched by one action "on the whole list".
/// More is no longer sorting mail but moving an archive, and it must not be done
/// with one request from a browser.
pub const EVERYTHING_MAX: i64 = 20_000;

/// The ids of all emails of the list standing at the address, for the action "on
/// all N", not on those ticked on the page. `None` means these are not emails from
/// the server: drafts, the queue, waits.
pub fn everything(
    state: &AppState,
    user: &crate::store::users::User,
    back: &str,
    tabbed: bool,
) -> Option<Vec<i64>> {
    let query = query_of(back)?;
    let view = View::parse(query.folder.as_deref());
    if matches!(view, View::Drafts | View::Outbox | View::Waiting) && !(Place { query: &query }).searching() {
        return None;
    }
    let labels = state.store.list_labels(user.id).ok()?;
    let found = listing(&view, &query, &labels, tabbed);
    match &found.search {
        Some(search) => state.store.search_ids(user.id, search, EVERYTHING_MAX + 1).ok(),
        None => state.store.list_ids(user.id, &found.list, EVERYTHING_MAX + 1).ok(),
    }
}

/// The list conditions by its address: what the form sent as "where to
/// return".
fn query_of(back: &str) -> Option<MailQuery> {
    let uri: axum::http::Uri = back.parse().ok()?;
    axum::extract::Query::<MailQuery>::try_from_uri(&uri).ok().map(|q| q.0)
}

/// The selection of the list standing at the address, for "mark all read".
///
/// `None` means it is not a list of emails from the server: a search is on (what was found is not a place,
/// and the person does not see "all" of it whole) or our own
/// records are shown: drafts, the queue, waits.
pub fn whole_list(
    state: &AppState,
    user: &crate::store::users::User,
    back: &str,
    tabbed: bool,
) -> Option<crate::store::messages::ListQuery> {
    let query = query_of(back)?;
    let view = View::parse(query.folder.as_deref());

    if (Place { query: &query }).searching() || matches!(view, View::Drafts | View::Outbox | View::Waiting) {
        return None;
    }

    let label_keyword = match &view {
        View::Label(id) => state
            .store
            .get_label(user.id, *id)
            .ok()
            .flatten()
            .map(|label| label.keyword),
        _ => None,
    };

    Some(list_of(&view, &query, label_keyword, tabbed))
}

/// Whether the list at this address folds a conversation into one row. Then
/// an action on a row is an action on the whole conversation.
pub fn folds(state: &AppState, user: &crate::store::users::User, back: &str, tabbed: bool) -> bool {
    whole_list(state, user, back, tabbed).is_some_and(|list| list.folds_threads())
}

/// The email's neighbour in the list standing at the address: the next one, and for the last one
/// the previous one. Needed to open the neighbour after an email is dealt with.
///
/// `None` means the email is not on this list page (opened by a direct link)
/// or it is alone in the list.
pub fn neighbour(
    state: &AppState,
    user: &crate::store::users::User,
    back: &str,
    id: i64,
    tabbed: bool,
) -> Option<i64> {
    let list = whole_list(state, user, back, tabbed)?;
    let page = query_of(back)?.page.unwrap_or(1).max(1);
    let rows = state.store.list(user.id, &list, PAGE_SIZE, (page - 1) * PAGE_SIZE).ok()?;

    let at = rows.iter().position(|row| row.id == id)?;
    rows.get(at + 1)
        .or_else(|| at.checked_sub(1).and_then(|before| rows.get(before)))
        .map(|row| row.id)
}

/// What can be emptied entirely at this address: the trash or spam, and
/// only them. The mailbox comes second, if the list is narrowed to one.
pub fn bin_of(back: &str) -> Option<(crate::store::models::FolderRole, Option<i64>)> {
    use crate::store::models::FolderRole;

    let query = query_of(back)?;
    match View::parse(query.folder.as_deref()) {
        View::Folder(role @ (FolderRole::Trash | FolderRole::Junk)) => Some((role, query.box_id)),
        _ => None,
    }
}

fn build_mail_page(
    state: &AppState,
    user: &crate::store::users::User,
    query: &MailQuery,
    ctx: &PageContext,
    panel: Panel,
) -> anyhow::Result<String> {
    use crate::store::messages::{Scope, Sort};
    use crate::store::models::FolderRole;

    let dict = &ctx.dict;
    let view = View::parse(query.folder.as_deref());
    let place = Place { query };
    let searching = place.searching();

    let labels = state.store.list_labels(user.id)?;

    let sort = Sort::parse(query.sort.as_deref().unwrap_or(""));

    // The place, refinements and search come from one place with the actions "on the whole
    // list": otherwise an action would touch something other than what the person sees.
    let Listing { list, search, elsewhere } = listing(&view, query, &labels, ctx.look.tabbed());

    // Inbox tabs and their numbers: how much unread each has.
    let tabbed = matches!(view, View::Inbox) && ctx.look.tabbed() && !searching;
    let kinds: Vec<minijinja::Value> = if tabbed {
        let unread = state.store.unread_by_kind(user.id, &list).unwrap_or_default();
        let shown = list.category.map(|kind| kind.as_str()).unwrap_or("all");
        [("people", None), ("news", Some("news")), ("auto", Some("auto")), ("all", Some("all"))]
            .into_iter()
            .map(|(key, cat)| minijinja::context! {
                key => key,
                label => dict.get(&format!("kind_{key}")).cloned().unwrap_or_default(),
                href => place.url(&[("cat", cat)]),
                on => key == shown,
                unread => unread.iter().find(|(kind, _)| kind == key).map(|(_, count)| *count).unwrap_or(0),
            })
            .collect()
    } else {
        Vec::new()
    };

    // Drafts, the queue and waits are not emails from the server but our records:
    // they have their own lists, and the common selection has nothing to do with them.
    let special = matches!(view, View::Drafts | View::Outbox | View::Waiting) && !searching;

    let drafts = if matches!(view, View::Drafts) && !searching {
        state.store.list_drafts(user.id)?
    } else {
        Vec::new()
    };

    // Pages. Two hundred emails in one piece is both a long query and a list
    // one cannot return to the same place in.
    let page = query.page.unwrap_or(1).max(1);
    let offset = (page - 1) * PAGE_SIZE;

    let messages = if special {
        Vec::new()
    } else if let Some(search) = &search {
        state.store.search_advanced(user.id, search, PAGE_SIZE, offset)?
    } else {
        state.store.list(user.id, &list, PAGE_SIZE, offset)?
    };

    // The send queue lives in its own list: these are not emails from mail but our
    // own, not yet sent.
    let outbox: Vec<OutboxRow> = if matches!(view, View::Outbox) {
        state
            .store
            .list_outbox(user.id)?
            .into_iter()
            .map(|mail| OutboxRow {
                id: mail.id,
                subject: if mail.subject.trim().is_empty() {
                    no_subject_of(dict)
                } else {
                    mail.subject.clone()
                },
                recipients: mail.recipients.join(", "),
                when: crate::when::soon(mail.send_at, dict),
                // Waiting longer than a minute is "send later", not a pause
                // for undo; for a person these are different things.
                scheduled: mail.send_at > chrono::Utc::now().timestamp() + 60,
                status: mail.status.clone(),
                error: mail
                    .last_error
                    .as_deref()
                    .map(|e| crate::problem::unpack(e, ctx.locale, dict))
                    .unwrap_or_default(),
            })
            .collect()
    } else {
        Vec::new()
    };

    // Those awaiting a reply are their own list too: not emails from mail but our
    // sent ones together with the date by which we expect a reply.
    let waiting: Vec<minijinja::Value> = if matches!(view, View::Waiting) {
        state
            .store
            .open_followups(user.id)?
            .into_iter()
            .map(|f| {
                minijinja::context! {
                    id => f.id,
                    subject => if f.subject.trim().is_empty() {
                        no_subject_of(dict)
                    } else {
                        f.subject.clone()
                    },
                    to => f.to_addr,
                    sent => crate::when::date_short(f.sent_at, dict),
                    due => crate::when::date_short(f.due_at, dict),
                    overdue => f.overdue,
                }
            })
            // Next come emails simply met with long silence: nobody asked
            // to be reminded of them, but it is exactly them the "Today" screen counts as
            // "silence in reply", and the link from there must lead to them.
            .chain(
                state
                    .store
                    .waiting_answer(user.id, 3, 30, 100)?
                    .into_iter()
                    .map(|w| {
                        minijinja::context! {
                            message => w.id,
                            subject => if w.subject.trim().is_empty() {
                                no_subject_of(dict)
                            } else {
                                w.subject.clone()
                            },
                            to => w.to,
                            sent => crate::when::date_short(w.sent_at, dict),
                            days_line => i18n::plural(dict, "count_days", w.days),
                            silent => true,
                        }
                    }),
            )
            .collect()
    } else {
        Vec::new()
    };

    // Search goes over what is downloaded to disk. If a mailbox was connected
    // recently, the old mail is not downloaded yet, and the person looks for an email that
    // is on the server but not with us. This must be said, not kept quiet:
    // "nothing found" here does not mean what it seems.
    let server_hint = if searching && messages.is_empty() {
        state
            .store
            .undownloaded_count(user.id)
            .ok()
            .filter(|left| *left > 0)
    } else {
        None
    };

    // Which panel item is open. A search over all mail opens none:
    // highlighting "Inbox" would lie about where it was found.
    let active = if searching && elsewhere {
        "search".to_string()
    } else {
        match &view {
            View::Inbox => match query.box_id {
                Some(id) => format!("account:{id}"),
                None => "inbox".into(),
            },
            View::Flagged => "flagged".into(),
            View::Snoozed => "snoozed".into(),
            View::Assigned => "assigned".into(),
            View::Drafts => "drafts".into(),
            View::Outbox => "outbox".into(),
            View::Waiting => "waiting".into(),
            View::Label(id) => format!("label:{id}"),
            View::UserFolder(id) => format!("folder:{id}"),
            View::Folder(role) => role.as_str().to_string(),
        }
    };

    let shell = super::shell::build(state, user, ctx, &active);

    let thread_sizes = state.store.thread_sizes(&messages)?;
    // Shared work: who the page's conversations are assigned to and where they are discussed.
    // For someone who works alone there is nothing to ask.
    let threads: Vec<i64> = if shell.team { messages.iter().map(|m| m.thread_id.unwrap_or(m.id)).collect() } else { Vec::new() };
    let assignees = state.store.assignees(&threads).unwrap_or_default();
    let notes = state.store.comment_counts(&threads).unwrap_or_default();


    // The list is split by days only when it is ordered by date: in
    // a list "by sender" day headings would stand every other row. Snoozed ones
    // have their own order: by the return time.
    let by_days = sort == Sort::Date && list.scope != Scope::Snoozed;

    let rows: Vec<MessageRow> = messages
        .iter()
        .map(|m| {
            let sender = if m.from_name.is_empty() {
                m.from_addr.clone()
            } else {
                m.from_name.clone()
            };
            let account = shell.accounts.iter().find(|a| a.id == m.account_id);
            let (files, files_more) = row_files(m.files.as_deref(), dict);

            MessageRow {
                files,
                files_more,
                from_addr: m.from_addr.clone(),
                id: m.id,
                subject: if m.subject.trim().is_empty() {
                    no_subject_of(dict)
                } else {
                    m.subject.clone()
                },
                sender,
                // For an encrypted email the preview is the cipher block, that is,
                // nothing. Instead we say directly that the email is locked.
                preview: if crate::pgp::looks_signed(&m.preview) {
                    crate::pgp::strip_signature(&m.preview)
                } else if crate::pgp::looks_encrypted(&m.preview) {
                    dict.get("pgp_preview").cloned().unwrap_or_default()
                } else {
                    m.preview.clone()
                },
                // Under a day heading, only hours and minutes: a date on every
                // row would be a repeat. Without headings, the full date.
                when: if by_days {
                    crate::when::clock(m.list_at)
                } else {
                    crate::when::brief(m.list_at, dict)
                },
                when_full: crate::when::full(m.received_at, dict),
                unread: !m.flags.is_seen(),
                flagged: m.flags.has(crate::store::models::Flags::FLAGGED),
                answered: m.flags.has(crate::store::models::Flags::ANSWERED),
                labels: labels_of(&m.keywords, &labels),
                snoozed: m
                    .snoozed_until
                    .map(|at| crate::when::soon(at, dict))
                    .unwrap_or_default(),
                has_attachments: m.has_attachments,
                thread_size: m
                    .thread_id
                    .and_then(|t| thread_sizes.iter().find(|(id, _)| *id == t))
                    .map(|(_, count)| *count)
                    .unwrap_or(1),
                tone: account.map(|a| a.tone).unwrap_or(0),
                account_label: account.map(|a| a.short.clone()).unwrap_or_default(),
                assignee: assignees.get(&m.thread_id.unwrap_or(m.id)).map(|(_, login)| login.clone()).unwrap_or_default(),
                mine: assignees.get(&m.thread_id.unwrap_or(m.id)).is_some_and(|(id, _)| *id == user.id),
                notes: notes.get(&m.thread_id.unwrap_or(m.id)).copied().unwrap_or(0),
            }
        })
        .collect();

    let groups: Vec<DayGroup> = if !drafts.is_empty() {
        // Drafts look like an ordinary email list: for the person there should
        // be no difference where exactly the unfinished is stored.
        vec![DayGroup {
            label: String::new(),
            rows: drafts
                .iter()
                .map(|d| MessageRow {
                    from_addr: String::new(),
                    id: d.id,
                    subject: if d.subject.trim().is_empty() {
                        no_subject_of(dict)
                    } else {
                        d.subject.clone()
                    },
                    sender: if d.to.trim().is_empty() {
                        dict.get("draft_no_recipient").cloned().unwrap_or_default()
                    } else {
                        d.to.clone()
                    },
                    // The first line of what the person wrote themselves. The signature
                    // does not count: an empty draft would otherwise show "--".
                    preview: d
                        .body
                        .lines()
                        .take_while(|l| l.trim_end() != "--")
                        .find(|l| !l.trim().is_empty())
                        .unwrap_or_default()
                        .to_string(),
                    when: crate::when::brief(d.updated_at, dict),
                    when_full: crate::when::full(d.updated_at, dict),
                    unread: false,
                    flagged: false,
                    answered: false,
                    labels: Vec::new(),
                    snoozed: String::new(),
                    files: Vec::new(),
                    files_more: 0,
                    assignee: String::new(),
                    mine: false,
                    notes: 0,
                    has_attachments: false,
                    thread_size: 1,
                    tone: d.account_id.map(super::shell::tone_of).unwrap_or(0),
                    account_label: shell
                        .accounts
                        .iter()
                        .find(|a| Some(a.id) == d.account_id)
                        .map(|a| a.short.clone())
                        .unwrap_or_default(),
                })
                .collect(),
        }]
    } else if by_days {
        group_by_day(&messages, rows, dict)
    } else if rows.is_empty() {
        Vec::new()
    } else {
        vec![DayGroup { label: String::new(), rows }]
    };

    // How many rows there are in this selection in total: both for the number in the header and to
    // know whether there is a next page.
    let total: i64 = if let Some(search) = &search {
        // The full count is a second pass over the index. We do it only when
        // what was found did not fit on the page: then the number is needed both by the header
        // and by the "select all" line.
        if messages.len() as i64 == PAGE_SIZE || offset > 0 {
            state.store.search_count(user.id, search).unwrap_or(offset + messages.len() as i64)
        } else {
            messages.len() as i64
        }
    } else {
        match &view {
            View::Drafts => drafts.len() as i64,
            View::Outbox => outbox.len() as i64,
            View::Waiting => waiting.len() as i64,
            _ => state.store.count(user.id, &list)?,
        }
    };

    let pages = pages_of(total);

    // The number in the header is how many there are in this selection in total, not how many fit on
    // the page.
    let count_line = i18n::plural(dict, "count_messages", total);

    // How many emails an action "on all" will touch: emails, not rows:
    // a collapsed conversation counts as all its emails. The "select
    // all" line is needed only when not everything fit on the page.
    let everything = if special {
        0
    } else if search.is_some() {
        total
    } else if pages_of(total) > 1 {
        state.store.count_letters(user.id, &list, EVERYTHING_MAX + 1).unwrap_or(total)
    } else {
        0
    };
    let everything = if everything > messages.len() as i64 { everything } else { 0 };

    // Unread ones are counted by the same selection as on screen: otherwise
    // "Sent" would report the unread in the inbox.
    let unread_here = if special || searching {
        0
    } else {
        state.store.count_unread(user.id, &list).unwrap_or(0)
    };

    let title = if searching {
        dict.get("list_found").cloned().unwrap_or_default()
    } else {
        match &view {
            View::Inbox => query
                .box_id
                .and_then(|id| shell.accounts.iter().find(|a| a.id == id))
                .map(|a| a.label.clone())
                .unwrap_or_else(|| dict.get(view.title_key()).cloned().unwrap_or_default()),
            View::Label(id) => labels
                .iter()
                .find(|l| l.id == *id)
                .map(|l| l.name.clone())
                .unwrap_or_default(),
            View::UserFolder(id) => state
                .store
                .folder_of(user.id, *id)?
                .map(|(_, _, name)| name)
                .unwrap_or_default(),
            _ => dict.get(view.title_key()).cloned().unwrap_or_default(),
        }
    };

    // Refinements above the list: three mutually exclusive states.
    let filter = if query.unseen == Some(1) {
        "unread"
    } else if query.att == Some(1) {
        "files"
    } else {
        "all"
    };

    let sort_key = match sort {
        Sort::Date => "date",
        Sort::Sender => "from",
        Sort::Subject => "subject",
        Sort::Size => "size",
    };

    // The mailbox at a row is written when there are several and the list is not narrowed to one.
    let multibox = shell.accounts.len() > 1 && query.box_id.is_none();

    // The "label" and "move to folder" menus, both above the list and above an open email.
    let label_rows: Vec<minijinja::Value> = shell
        .labels
        .iter()
        .map(|l| minijinja::context! { id => l.id, name => l.name.clone(), tone => l.tone })
        .collect();
    let folder_rows: Vec<minijinja::Value> = shell
        .folders
        .iter()
        .map(|f| minijinja::context! { id => f.id, name => f.name.clone() })
        .collect();

    let template = state.templates.get_template("mail.html")?;
    Ok(template.render(minijinja::context! {
        t => dict.clone(),
        locale => ctx.locale,
        locales => ctx.locales.clone(),
        asset_version => asset_version(),
        look => ctx.look,

        title => title,
        count_line => count_line,
        unread_here => unread_here,
        // What kind of list this is: ordinary, the queue, waits or drafts.
        kind => match (&view, searching) {
            (View::Outbox, false) => "outbox",
            (View::Waiting, false) => "waiting",
            (View::Drafts, false) => "drafts",
            _ => "list",
        },
        folder => query.folder.clone().unwrap_or_default(),
        in_trash => matches!(view, View::Folder(FolderRole::Trash)),
        in_junk => matches!(view, View::Folder(FolderRole::Junk)),
        // Whether there is anything to empty: an "empty" button above an empty trash is noise.
        // During a search it is not there either: it would erase everything, not what was found.
        can_empty => !searching
            && total > 0
            && matches!(view, View::Folder(FolderRole::Trash) | View::Folder(FolderRole::Junk)),
        in_archive => matches!(view, View::Folder(FolderRole::Archive)),
        in_snoozed => matches!(view, View::Snoozed),

        groups => groups,
        multibox => multibox,

        query => query.q.clone(),
        searching => searching,
        adv => minijinja::context! {
            from => query.from.clone(),
            to => query.to.clone(),
            subj => query.subj.clone(),
            att => query.att == Some(1),
            unseen => query.unseen == Some(1),
            box_id => query.box_id,
            days => query.days,
        },
        server_hint => server_hint,

        // Links "from here": refinements, order, pages, opening an email.
        here => place.url(&[]),
        here_open => place.url_open(&[]),
        filter => filter,
        kinds => kinds,
        link_all => place.url(&[("unseen", None), ("att", None)]),
        link_unread => place.url(&[("unseen", Some("1")), ("att", None)]),
        link_files => place.url(&[("att", Some("1")), ("unseen", None)]),
        sort => sort_key,
        sorts => ["date", "from", "subject", "size"]
            .iter()
            .map(|key| minijinja::context! {
                key => key,
                href => place.url(&[("sort", if *key == "date" { None } else { Some(*key) })]),
                on => *key == sort_key,
            })
            .collect::<Vec<_>>(),
        page => page,
        pages => pages,
        // "Select all N emails": how many there are beyond the page.
        everything => everything,
        // The count does not go beyond the limit (see `count_letters`): "20000+ emails".
        everything_line => if everything > EVERYTHING_MAX {
            i18n::plural(dict, "count_messages", EVERYTHING_MAX).replacen(&EVERYTHING_MAX.to_string(), &format!("{EVERYTHING_MAX}+"), 1)
        } else {
            i18n::plural(dict, "count_messages", everything)
        },
        everything_max => EVERYTHING_MAX,
        has_prev => page > 1,
        has_next => page < pages,
        page_base => place.url_open(&[("page", None)]),

        labels => label_rows,
        folders => folder_rows,

        // Undo of the last action: lives a couple of minutes and only for whoever
        // did it.
        revert => query
            .undo
            .as_deref()
            .and_then(|token| state.undo.offer(user.id, token))
            .map(|offer| minijinja::context! {
                token => offer.token,
                label => dict
                    .get(&offer.label_key)
                    .cloned()
                    .unwrap_or_else(|| offer.label_key.clone()),
                count => offer.count,
            }),
        undone => query.undone.clone().unwrap_or_default(),
        outbox => outbox,
        waiting => waiting,
        // An email that can still be brought back, and how many seconds are left
        // for it. Already left or cancelled: there is no line at all.
        //
        // More than half a minute is no longer "undo send" but an email
        // scheduled for its hour: a countdown to tomorrow is not needed on screen.
        queued => query.queued.and_then(|id| {
            let left = state.store.mail_wait(user.id, id).ok().flatten()?;
            (1..=30).contains(&left).then(|| minijinja::context! { id => id, left => left })
        }),
        late => query.late == Some(1),
        fail => query.fail.filter(|n| *n > 0),
        lone => query.lone.filter(|n| *n > 0),
        // Only our own refusal keys: for someone else's word from the address the page
        // says nothing.
        told => query.told.as_deref().filter(|key| key.starts_with("told_")).and_then(|key| ctx.dict.get(key).cloned()),
        task_said => query.task.as_deref().filter(|key| key.starts_with("task_")).and_then(|key| ctx.dict.get(key).cloned()),
        many => query.many == Some(1),
        muted => query.muted.clone().unwrap_or_default(),

        // Which list row is open: the panel's email, also when a reply is being
        // written to it.
        open_id => panel
            .talk
            .iter()
            .find(|item| item.current)
            .map(|item| item.id)
            .or(query.id.filter(|_| panel.composer.is_none())),
        open => panel.open,
        talk => panel.talk,
        composer => panel.composer,
        composer_inline => panel.inline,
        letter_id => panel.letter,
        team => super::team::view(state, user, panel.letter, ctx),
        // The person's tasks for this email.
        tasks => super::tasks::of_letter(state, user, panel.letter, ctx),
        snippets => snippet_list(state, user.id),
        // Whether the assistant is connected: without a key its buttons lead to the settings.
        assist_on => state.store.assistant_ready(user.id),
        // Whether to suggest a continuation while typing: the person turns it on themselves.
        assist_next => state.store.assistant_ready(user.id) && state.store.assist_next(user.id),
        sent => query.sent == Some(1),
        unsub => query.unsub.clone().unwrap_or_default(),
        rsvp => query.rsvp.clone().unwrap_or_default(),

        shell => shell,
    })?)
}

/// How many pages this many rows take.
fn pages_of(total: i64) -> i64 {
    ((total + PAGE_SIZE - 1) / PAGE_SIZE).max(1)
}

/// The email's labels, from its IMAP flags.
///
/// Foreign flags (set by other mail programs and by the server itself) do not get
/// into the list: showing `$MDNSent` as a label means turning a useful
/// column into a junk one.
fn labels_of(keywords: &str, known: &[crate::store::labels::Label]) -> Vec<RowLabel> {
    keywords
        .split_whitespace()
        .filter_map(crate::store::labels::label_id_of)
        .filter_map(|id| known.iter().find(|l| l.id == id))
        .map(|l| RowLabel {
            id: l.id,
            name: l.name.clone(),
            tone: super::shell::tone_of(l.id),
        })
        .collect()
}


/// A short file type label for an attachment card.
fn file_kind(name: &str, dict: &std::collections::HashMap<String, String>) -> String {
    name.rsplit_once('.')
        .map(|(_, ext)| ext.to_uppercase())
        .filter(|ext| ext.len() <= 4 && ext.chars().all(|c| c.is_ascii_alphanumeric()))
        .unwrap_or_else(|| {
            dict.get("att_generic")
                .cloned()
                .unwrap_or_else(|| "FILE".into())
                .to_uppercase()
        })
}

/// The first letter for a placeholder avatar. Works with non-Latin letters too.
pub(super) fn first_letter(name: &str) -> String {
    name.trim()
        .chars()
        .find(|c| c.is_alphanumeric())
        .map(|c| c.to_uppercase().to_string())
        .unwrap_or_else(|| "?".into())
}


/// Splits ready rows by day, keeping the order.
///
/// Groups are built by the original emails, not by the formatted rows:
/// the real date is needed, while only the time is left of it in the row.
fn group_by_day(
    messages: &[crate::store::models::MessageSummary],
    rows: Vec<MessageRow>,
    dict: &std::collections::HashMap<String, String>,
) -> Vec<DayGroup> {
    let mut groups: Vec<DayGroup> = Vec::new();

    for (message, row) in messages.iter().zip(rows) {
        // We count by the same time the list is sorted by:
        // an email back from snooze stands on top and must land
        // in today's group, not in the one where it arrived half a year ago.
        let label = crate::when::day_label(message.list_at, dict);
        match groups.last_mut() {
            Some(group) if group.label == label => group.rows.push(row),
            _ => groups.push(DayGroup { label, rows: vec![row] }),
        }
    }

    groups
}


/// Templates for the editor panel.
///
/// A read error here must not prevent writing an email: without templates
/// the editor works, but with a fallen page it does not.
fn snippet_list(state: &AppState, user_id: i64) -> Vec<minijinja::Value> {
    state
        .store
        .list_snippets(user_id)
        .unwrap_or_default()
        .into_iter()
        .map(|s| minijinja::context! { id => s.id, title => s.title, uses => s.uses })
        .collect()
}

/// Tell the sender that the email was read.
///
/// Only on a press. Answering automatically is not allowed: it is a message about
/// the person (when they opened the email), and deciding for them whether to tell
/// about it is not our right.
pub async fn send_receipt(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::extract::Path(id): axum::extract::Path<i64>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    match confirm_read(&state, &user, id).await {
        Ok(()) => Redirect::to(&format!("/mail?id={id}&receipt=1")).into_response(),
        Err(e) => {
            tracing::warn!("read receipt not sent: {e:#}");
            Redirect::to(&format!("/mail?id={id}")).into_response()
        }
    }
}

async fn confirm_read(
    state: &AppState,
    user: &crate::store::users::User,
    id: i64,
) -> anyhow::Result<()> {
    let Some(message) = state.store.get_message(user.id, id)? else {
        anyhow::bail!(crate::i18n::told("told_no_message"));
    };

    let account = state
        .store
        .list_accounts(user.id)?
        .into_iter()
        .find(|a| a.id == message.account_id)
        .ok_or_else(|| anyhow::Error::new(crate::i18n::told("told_no_mailbox")))?;

    // The receipt goes out in the mailbox's name: the right to send from it is needed.
    anyhow::ensure!(
        state.store.may_write(user.id, account.id)?,
        crate::i18n::told("told_no_rights")
    );

    let raw = state.raw_message(&account, &message).await?;

    let to = crate::mailview::receipt_address(&raw);
    anyhow::ensure!(!to.is_empty(), crate::i18n::told("told_no_receipt_asked"));

    // A receipt by the standard consists of two parts: a human line and
    // a machine summary. Without the second the sender's mail program would take
    // it for an ordinary email.
    let report = format!(
        "Reporting-UA: mailrust\r\n\
         Final-Recipient: rfc822;{}\r\n\
         Original-Message-ID: <{}>\r\n\
         Disposition: manual-action/MDN-sent-manually; displayed\r\n",
        account.email,
        message.message_id.clone().unwrap_or_default()
    );

    let outgoing = crate::smtp::Outgoing {
        from_name: account.label.clone(),
        from_addr: account.email.clone(),
        to: vec![to],
        // The receipt's words are in the reader's language: they are not written into the code.
        // The start of the subject is also known by the "silence in reply" selection: it skips
        // such emails; when changing the word in the dictionary, fix it too.
        subject: format!("{} {}", crate::i18n::word("receipt_subject"), message.subject),
        text: crate::i18n::word("receipt_body").replace("{x}", &message.subject),
        in_reply_to: message.message_id.clone(),
        ..Default::default()
    };

    let prepared = crate::smtp::build_receipt(&outgoing, &report)?;

    state.store.enqueue_mail(&crate::store::outbox::NewQueued {
        user_id: user.id,
        account_id: account.id,
        subject: outgoing.subject.clone(),
        recipients: prepared.recipients.clone(),
        raw: prepared.raw.clone(),
        message_id: prepared.message_id.clone(),
        send_at: chrono::Utc::now().timestamp(),
    })?;

    Ok(())
}

/// A note on an email.
#[derive(Debug, serde::Deserialize)]
pub struct NoteForm {
    pub note: String,
    /// Where to return: the same list with the same open email. Earlier
    /// saving a note in the archive threw the person into the inbox.
    #[serde(default)]
    pub back: String,
}

pub async fn set_note(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::extract::Path(id): axum::extract::Path<i64>,
    axum::Form(form): axum::Form<NoteForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    match state.store.set_note(user.id, id, &form.note) {
        Ok(()) => {
            let back = super::actions::safe_back(&form.back).unwrap_or_else(|| format!("/mail?id={id}"));
            Redirect::to(&back).into_response()
        }
        Err(e) => render_error(e),
    }
}

/// All of an email's attachments as one archive.
///
/// When there are eight files, downloading one by one is eight clicks and eight
/// "where to save" questions.
pub async fn attachments_zip(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::extract::Path(id): axum::extract::Path<i64>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    match pack_attachments(&state, &user, id).await {
        Ok(Some((name, bytes))) => (
            [
                (axum::http::header::CONTENT_TYPE, "application/zip".to_string()),
                (
                    axum::http::header::CONTENT_DISPOSITION,
                    super::attachment_disposition(&name),
                ),
            ],
            bytes,
        )
            .into_response(),
        Ok(None) => axum::http::StatusCode::NOT_FOUND.into_response(),
        Err(e) => render_error(e),
    }
}

async fn pack_attachments(
    state: &AppState,
    user: &crate::store::users::User,
    id: i64,
) -> anyhow::Result<Option<(String, Vec<u8>)>> {
    let Some(message) = state.store.get_message(user.id, id)? else {
        return Ok(None);
    };

    let account = state
        .store
        .list_accounts(user.id)?
        .into_iter()
        .find(|a| a.id == message.account_id)
        .ok_or_else(|| anyhow::Error::new(crate::i18n::told("told_no_mailbox")))?;

    let raw = state.raw_message(&account, &message).await?;

    let rendered = crate::mailview::render(&raw, false, "");
    if rendered.attachments.is_empty() {
        return Ok(None);
    }

    // What of the email's files must not be given out is decided before the archive is built:
    // the antivirus check waits for an answer, while the archive builder cannot wait.
    let mut refused = Vec::new();
    for index in 0..rendered.attachments.len() {
        if let Some(file) = crate::mailview::attachment_at(&raw, index) {
            if file_refusal(state, id, index, &file).await.is_some() {
                refused.push(index);
            }
        }
    }
    anyhow::ensure!(refused.len() < rendered.attachments.len(), crate::i18n::told("told_files_refused"));

    let mut buffer = std::io::Cursor::new(Vec::new());
    {
        let mut zip = zip::ZipWriter::new(&mut buffer);
        let options: zip::write::FileOptions<()> =
            zip::write::FileOptions::default().compression_method(zip::CompressionMethod::Deflated);

        for (index, attachment) in rendered.attachments.iter().enumerate() {
            let Some(file) = crate::mailview::attachment_at(&raw, index) else {
                continue;
            };
            // Only what would be given out one by one goes into the archive: the ban on
            // programs and the antivirus verdict cannot be bypassed with an archive.
            if refused.contains(&index) {
                continue;
            }

            // Names inside the archive are made unique: two files with one
            // name are common in correspondence, and the second would overwrite the first.
            let name = if rendered
                .attachments
                .iter()
                .enumerate()
                .any(|(other, a)| other < index && a.name == attachment.name)
            {
                format!("{}-{}", index + 1, file.name)
            } else {
                file.name.clone()
            };

            use std::io::Write as _;
            zip.start_file(name, options)?;
            zip.write_all(&file.bytes)?;
        }

        zip.finish()?;
    }

    let subject = if message.subject.trim().is_empty() {
        format!("mailrust-{id}")
    } else {
        message
            .subject
            .chars()
            .map(|c| if "\\/:*?\"<>|".contains(c) { '-' } else { c })
            .take(60)
            .collect()
    };

    Ok(Some((format!("{subject}.zip"), buffer.into_inner())))
}
