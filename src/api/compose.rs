// SPDX-License-Identifier: AGPL-3.0-only
//! Writing and sending an email.
//!
//! The form lives in the same right column where an email is read, and opens
//! with an ordinary link with the `compose` parameter. This is not saving on scripts:
//! the form's address can be copied, the "back" button works, and a reply draft
//! is not lost to an accidental page reload.

use anyhow::Result;
use axum::extract::State;
use axum::response::{IntoResponse, Redirect, Response};
use axum_extra::extract::cookie::CookieJar;
use chrono::TimeZone;

use crate::when::Local;
use serde::{Deserialize, Serialize};

use super::{AppState, current_user, urlencode};
use crate::mailview;
use crate::smtp;
use crate::store::users::{Account, User};

/// What the person is writing now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    New,
    Reply,
    ReplyAll,
    Forward,
    /// Forwarding an email whole, as an attachment.
    ///
    /// An ordinary forward inserts the text into a new email and loses everything
    /// else: headers, signatures, attachments. When an email is forwarded
    /// so that someone can deal with it, exactly the email is needed, not its retelling.
    ForwardRaw,
    /// Continuing a previously saved draft.
    Draft,
}

impl Mode {
    pub fn parse(raw: &str) -> Option<Self> {
        Some(match raw {
            "new" => Self::New,
            "reply" => Self::Reply,
            "reply-all" => Self::ReplyAll,
            "forward" => Self::Forward,
            "forward-raw" => Self::ForwardRaw,
            "draft" => Self::Draft,
            _ => return None,
        })
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::New => "new",
            Self::Reply => "reply",
            Self::ReplyAll => "reply-all",
            Self::Forward => "forward",
            Self::ForwardRaw => "forward-raw",
            Self::Draft => "draft",
        }
    }
}

/// A filled-in form for the template.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Composer {
    pub mode: String,
    pub title: String,
    pub account_id: i64,
    pub from_options: Vec<FromOption>,
    pub to: String,
    pub cc: String,
    pub bcc: String,
    pub subject: String,
    pub text: String,
    /// The same email as markup, for the editor with formatting.
    pub html: String,
    pub in_reply_to: String,
    pub references: String,
    /// Whether to show the "cc" fields expanded: they are already filled in.
    pub show_cc: bool,
    /// The original email had attachments, while we forward only text so far.
    pub warn_attachments: bool,
    /// The draft id: zero means the email has never been saved.
    pub draft_id: i64,
    pub error: Option<String>,
    /// The email that will go as an attachment. Zero means an ordinary email.
    pub attach_message: i64,
    /// The email whose attachments must be attached to this one. An ordinary
    /// forward needs it: the files lie on the server, and the browser will not carry them
    /// through the form: it gives only what the person chose themselves.
    pub carry_files: i64,
    /// What to call this email on the attachment card.
    pub attach_name: String,
    /// Whether there is the recipient's public key: it decides whether to show
    /// the encryption toggle.
    pub can_encrypt: bool,
    /// Whether there is one's own key: then the email can be signed.
    pub can_sign: bool,
    /// The alias the email was written on behalf of, from the draft.
    pub from_alias: String,
    /// Files waiting together with the draft: the name and size in words.
    pub kept_files: Vec<KeptFile>,
    /// The email options as they were left in the draft.
    pub receipt: bool,
    pub encrypt: bool,
    pub sign: bool,
    pub await_days: i64,
    /// The email we are replying to (zero means it is not a reply). By it
    /// "send and archive" knows what to file away.
    pub reply_id: i64,
    /// Replying to all, while the person themselves is not among the email's recipients:
    /// it came as a blind copy or through someone else's list. Replying to all
    /// would show the recipients someone they were not shown: this must be
    /// said before sending.
    pub hidden_copy: bool,
    /// Recipient names from the address book, `{"address": "name"}`: the fields
    /// hold only addresses, while a person is recognised on a chip by name.
    pub names: String,
}

impl Composer {
    /// Labels recipients with names from the book: one's own, and whom it does not
    /// know, from the shared directory. One's own book outranks it: a person in it
    /// was named the way it suits oneself.
    pub fn name_people(&mut self, state: &AppState, user: &User) {
        let emails: Vec<String> = [&self.to, &self.cc, &self.bcc]
            .into_iter()
            .flat_map(|line| smtp::parse_addresses(line))
            .collect();
        let mut names: std::collections::BTreeMap<String, String> =
            state.store.shared_names(&user.space, &emails).unwrap_or_default().into_iter().collect();
        names.extend(state.store.contact_names(user.id, &emails).unwrap_or_default());
        self.names = if names.is_empty() {
            String::new()
        } else {
            serde_json::to_string(&names).unwrap_or_default()
        };
    }
}

/// A draft file in the editor.
#[derive(Debug, Clone, Serialize)]
pub struct KeptFile {
    pub id: i64,
    pub name: String,
    pub size: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct FromOption {
    pub id: i64,
    pub email: String,
    pub label: String,
    /// The alias, if it is one: the email will leave from this address, while the connection
    /// stays the same.
    pub alias: String,
    /// This mailbox's signature. Change the sender, and the signature changes too:
    /// an email from one domain must not leave with another domain's signature.
    pub signature: String,
}

/// Prepares the form: empty or with a quote of the original email.
pub async fn prepare(
    state: &AppState,
    user: &User,
    mode: Mode,
    source_id: Option<i64>,
    // The mailbox currently open in the list. A new email from there is written on
    // its behalf.
    open_box: Option<i64>,
    dict: &std::collections::HashMap<String, String>,
) -> Result<Composer> {
    let accounts = state.store.list_accounts(user.id)?;
    let aliases = state.store.list_aliases(user.id).unwrap_or_default();

    // The sender may be the mailbox itself or any of its aliases. For
    // the server it is the same connection, for the recipient different addresses.
    let mut from_options: Vec<FromOption> = Vec::new();
    for a in &accounts {
        from_options.push(FromOption {
            id: a.id,
            email: a.email.clone(),
            label: a.label.clone(),
            alias: String::new(),
            signature: a.signature.clone(),
        });

        for alias in aliases.iter().filter(|al| al.account_id == a.id) {
            from_options.push(FromOption {
                id: a.id,
                email: alias.email.clone(),
                label: if alias.name.is_empty() { alias.email.clone() } else { alias.name.clone() },
                alias: alias.email.clone(),
                signature: a.signature.clone(),
            });
        }
    }

    // Whom to write a new email from. First, the mailbox that is open now:
    // a person looks at one mailbox's mail and writes from it. Otherwise, the one
    // set as main in the settings. Earlier the first mailbox in order was always taken,
    // and an email from anywhere tended to leave from it.
    let usable = |id: i64| accounts.iter().any(|a| a.id == id)
        && state.store.may_write(user.id, id).unwrap_or(false);
    let default_account = open_box
        .filter(|id| usable(*id))
        .or_else(|| state.store.default_account(user.id).ok().flatten().filter(|id| usable(*id)))
        .or_else(|| accounts.iter().map(|a| a.id).find(|id| usable(*id)))
        .or_else(|| accounts.first().map(|a| a.id))
        .unwrap_or(0);

    let mut form = Composer {
        mode: mode.as_str().to_string(),
        title: text(dict, "compose_new"),
        account_id: default_account,
        from_options,
        ..Default::default()
    };

    // The signature is put at once and separated with a line of two hyphens: that way
    // mail programs on the other side recognise it and do not drag it into the quote
    // when replying.
    let plain_signature = |account_id: i64| -> String {
        accounts
            .iter()
            .find(|a| a.id == account_id)
            .map(|a| a.signature.clone())
            .unwrap_or_default()
    };
    let signature_of = |account_id: i64| -> String {
        Some(plain_signature(account_id))
            .filter(|s| !s.trim().is_empty())
            .map(|s| format!("\n\n-- \n{s}"))
            .unwrap_or_default()
    };

    form.text = signature_of(form.account_id);
    form.html = format!("{EMPTY_LINE}{}", signature_block(&plain_signature(form.account_id)));

    // A draft opens in the same editor: the `draft` mode, a record id
    // instead of an email id.
    if mode == Mode::Draft {
        if let Some(saved) = source_id.and_then(|id| state.store.get_draft(user.id, id).ok()).flatten() {
            form.title = text(dict, "compose_draft");
            form.draft_id = saved.id;
            form.account_id = saved.account_id.unwrap_or(form.account_id);
            form.to = saved.to;
            form.cc = saved.cc;
            form.bcc = saved.bcc;
            form.show_cc = !form.cc.is_empty() || !form.bcc.is_empty();
            form.subject = saved.subject;
            // The markup is taken as saved, not assembled from the text again:
            // bold, lists and links would otherwise be lost on every visit.
            form.html = if saved.body_html.trim().is_empty() {
                to_html(&saved.body)
            } else {
                saved.body_html.clone()
            };
            form.text = saved.body;
            form.in_reply_to = saved.in_reply_to.unwrap_or_default();
            form.references = saved.refs.unwrap_or_default();

            // Everything that goes with the email besides the text: from which address, with
            // which files and checkboxes. Earlier this lived only in the form
            // and was lost as soon as it was closed.
            // The alias may have been deleted while the draft lay. Then the email
            // is written from the mailbox itself, and the editor shows that instead of
            // keeping an address the email will not leave from anyway.
            form.from_alias = Some(saved.extras.from_alias)
                .filter(|alias| {
                    form.from_options
                        .iter()
                        .any(|option| option.id == form.account_id && option.alias == *alias)
                })
                .unwrap_or_default();
            form.carry_files = saved.extras.carry_files;
            form.attach_message = saved.extras.attach_message;
            form.receipt = saved.extras.receipt;
            form.encrypt = saved.extras.encrypt;
            form.sign = saved.extras.sign;
            form.await_days = saved.extras.await_days;
            form.reply_id = saved.extras.reply_id;
            if form.attach_message > 0 {
                form.attach_name = state
                    .store
                    .get_message(user.id, form.attach_message)
                    .ok()
                    .flatten()
                    .map(|m| m.subject)
                    .unwrap_or_default();
            }
            form.kept_files = state
                .store
                .draft_files(user.id, saved.id)
                .unwrap_or_default()
                .into_iter()
                .map(|file| KeptFile {
                    id: file.id,
                    name: file.name,
                    size: mailview::human_size(file.size as usize, dict),
                })
                .collect();
        }
        form.can_encrypt = has_key_for(state, user, &form.to);
        form.can_sign = has_own_key(state, user);
        return Ok(form);
    }

    let (Some(id), true) = (source_id, mode != Mode::New) else {
        // A new email from a clean slate: there is no recipient yet, and we judge the keys
        // by whether they were set up at all.
        form.can_encrypt = has_key_for(state, user, &form.to);
        form.can_sign = has_own_key(state, user);
        return Ok(form);
    };

    let Some(message) = state.store.get_message(user.id, id)? else {
        return Ok(form);
    };

    // We reply from the mailbox the email came to, otherwise the reply would leave
    // from a foreign address, and the correspondent would not connect it with the conversation.
    form.account_id = message.account_id;

    // The original email's attachments travel on together with the text: a forward
    // that loses files is not a forward. Earlier there was a
    // warning "attachments are not forwarded" here; there is nothing to warn
    // about any more.
    if mode == Mode::Forward && message.has_attachments {
        form.carry_files = message.id;
    }

    let sender = if message.from_name.is_empty() {
        message.from_addr.clone()
    } else {
        message.from_name.clone()
    };
    // The date in the words of the language the person writes in.
    let when = crate::when::full(message.received_at, dict);

    let body = quoted_body(state, &accounts, &message).await;

    match mode {
        Mode::Reply | Mode::ReplyAll => {
            form.title = text(dict, "compose_reply");
            // The sender sets Reply-To exactly so that the reply goes
            // there, not to the sending address.
            form.to = if message.reply_to_addr.is_empty() {
                message.from_addr.clone()
            } else {
                message.reply_to_addr.clone()
            };

            form.reply_id = message.id;

            if mode == Mode::ReplyAll {
                // One's own addresses, both mailboxes and aliases: the email could have come
                // to any of them.
                let own: Vec<String> = accounts
                    .iter()
                    .map(|a| a.email.to_lowercase())
                    .chain(
                        state
                            .store
                            .list_aliases(user.id)
                            .unwrap_or_default()
                            .into_iter()
                            .map(|alias| alias.email.to_lowercase()),
                    )
                    .collect();
                // The person is neither in "To" nor in "Cc": the email came
                // to them as a blind copy. In one's own "Sent" this says
                // nothing: there are no recipients there for another reason.
                form.hidden_copy = !own.contains(&message.from_addr.to_lowercase())
                    && !message
                        .to_addrs
                        .iter()
                        .chain(&message.cc_addrs)
                        .any(|addr| own.contains(&addr.to_lowercase()));
                let others: Vec<String> = message
                    .to_addrs
                    .iter()
                    .chain(&message.cc_addrs)
                    .filter(|addr| {
                        let low = addr.to_lowercase();
                        !own.contains(&low) && !low.eq_ignore_ascii_case(&form.to)
                    })
                    .cloned()
                    .collect();
                form.cc = others.join(", ");
                form.show_cc = !form.cc.is_empty();
            }

            form.subject = prefixed(&message.subject, "Re:");
            let intro = text(dict, "compose_quote_intro")
                .replace("{date}", &when)
                .replace("{name}", &sender);
            form.text = format!(
                "{}\n\n{}\n{}",
                signature_of(form.account_id),
                intro,
                quote(&body)
            );
            // In the editor a quote is a real quote, a block with a line
            // on the left, not lines with angle marks: it is visible as someone else's text,
            // a reply can be written into it, and the mail program on the other side
            // will fold it, as it should.
            form.html = format!(
                "{EMPTY_LINE}{}<p>{}</p><blockquote>{}</blockquote>",
                signature_block(&plain_signature(form.account_id)),
                mailview::escape(&intro),
                to_html(&body)
            );
        }

        // A forward as an attachment: the email leaves whole, as a separate file.
        // The text in the body is only a cover note; a quote here would be
        // a repeat of what is attached anyway.
        Mode::ForwardRaw => {
            form.title = text(dict, "compose_forward_raw");
            form.subject = prefixed(&message.subject, "Fwd:");
            form.attach_message = message.id;
            form.attach_name = eml_name(&message.subject);
            form.text = signature_of(form.account_id);
            form.html = format!("{EMPTY_LINE}{}", signature_block(&plain_signature(form.account_id)));
        }

        Mode::Forward => {
            form.title = text(dict, "compose_forward");
            form.subject = prefixed(&message.subject, "Fwd:");
            form.text = format!(
                "{}\n\n---------- {} ----------\n{}: {} <{}>\n{}: {}\n{}: {}\n{}: {}\n\n{}",
                signature_of(form.account_id),
                text(dict, "compose_forward_header"),
                text(dict, "compose_from"),
                sender,
                message.from_addr,
                text(dict, "compose_date"),
                when,
                text(dict, "compose_subject"),
                message.subject,
                text(dict, "compose_to"),
                message.to_addrs.join(", "),
                body
            );
            let header = format!(
                "---------- {} ----------\n{}: {} <{}>\n{}: {}\n{}: {}\n{}: {}",
                text(dict, "compose_forward_header"),
                text(dict, "compose_from"),
                sender,
                message.from_addr,
                text(dict, "compose_date"),
                when,
                text(dict, "compose_subject"),
                message.subject,
                text(dict, "compose_to"),
                message.to_addrs.join(", "),
            );
            form.html = format!(
                "{EMPTY_LINE}{}{}{}",
                signature_block(&plain_signature(form.account_id)),
                to_html(&header),
                to_html(&body)
            );
        }

        Mode::New | Mode::Draft => {}
    }

    form.in_reply_to = message.message_id.clone().unwrap_or_default();
    form.references = match (&message.refs, &message.message_id) {
        (Some(refs), Some(id)) => format!("{refs} <{id}>"),
        (None, Some(id)) => format!("<{id}>"),
        (Some(refs), None) => refs.clone(),
        (None, None) => String::new(),
    };

    form.can_encrypt = has_key_for(state, user, &form.to);
    form.can_sign = has_own_key(state, user);

    Ok(form)
}

/// An empty line at the start of the email: the place where the person will start typing.
const EMPTY_LINE: &str = "<p><br></p>";

/// The signature as a block the script can find and replace when the sender
/// changes. The block is always there, even empty: the new sender
/// may have a signature, and it needs a place.
fn signature_block(signature: &str) -> String {
    if signature.trim().is_empty() {
        return "<div data-signature></div>".to_string();
    }
    format!(
        "<div data-signature>-- <br>{}</div>",
        mailview::escape(signature.trim()).replace('\n', "<br>")
    )
}

/// Whether we have at least one key of our own: then the email can be signed.
fn has_own_key(state: &AppState, user: &User) -> bool {
    state
        .store
        .list_pgp_keys(user.id)
        .map(|keys| keys.iter().any(|k| k.own))
        .unwrap_or(false)
}

/// Whether we have the recipient's public key.
///
/// It decides whether to show the encryption toggle: a button
/// that always answers "I can't" is worse than its absence.
fn has_key_for(state: &AppState, user: &User, to: &str) -> bool {
    let addrs = smtp::parse_addresses(to);

    // A new email: there is no recipient yet, and nothing to judge. We show it if
    // keys were set up at all, otherwise the toggle has nothing to back it.
    if addrs.is_empty() {
        return state
            .store
            .list_pgp_keys(user.id)
            .map(|keys| !keys.is_empty())
            .unwrap_or(false);
    }

    // A reply: we encrypt only if every recipient has a key. One
    // without a key is enough for the email to leave in the clear, while the person would
    // be sure of the opposite.
    addrs.iter().all(|addr| {
        state
            .store
            .public_key_for(user.id, addr)
            .ok()
            .flatten()
            .is_some()
    })
}

/// Simple markup from text: paragraphs and line breaks.
///
/// Needed so that the editor opens with the same content as before:
/// the quote, the signature, the forward header. Nothing clever is required here:
/// the person will write the rest themselves.
pub fn to_html(text: &str) -> String {
    if text.trim().is_empty() {
        return String::new();
    }

    text.split("\n\n")
        .map(|block| {
            let safe = block
                .replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;")
                .replace('\n', "<br>");
            format!("<p>{safe}</p>")
        })
        .collect::<Vec<_>>()
        .join("")
}

/// Gets the original email's text. If there is no body either in the cache or on the server,
/// one can still reply, just without a quote.
async fn quoted_body(
    state: &AppState,
    accounts: &[Account],
    message: &crate::store::models::MessageFull,
) -> String {
    let Some(account) = accounts.iter().find(|a| a.id == message.account_id) else {
        return String::new();
    };

    match state.raw_message(account, message).await {
        Ok(raw) => mailview::plain_text(&raw),
        Err(e) => {
            tracing::warn!("quote: email {} not loaded: {e:#}", message.id);
            String::new()
        }
    }
}

/// A file name for an email that goes as an attachment or is saved.
///
/// From the subject: a person recognises the file `Invoice No. 12.eml`, but not `message-4821.eml`.
/// Everything that could spoil a file name or a response header is cut out.
pub fn eml_name(subject: &str) -> String {
    let clean: String = subject
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '"' | '*' | '?' | '<' | '>' | '|' => '-',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect();

    let trimmed: String = clean.trim().chars().take(80).collect();
    let base = trimmed.trim();

    if base.is_empty() {
        "letter.eml".to_string()
    } else {
        format!("{base}.eml")
    }
}

/// Adds "Re:" or "Fwd:" if it is not there yet.
pub(crate) fn prefixed(subject: &str, prefix: &str) -> String {
    let trimmed = subject.trim();
    if trimmed
        .to_lowercase()
        .starts_with(&prefix.to_lowercase())
    {
        return trimmed.to_string();
    }
    format!("{prefix} {trimmed}")
}

/// An email quote: each line with "> ".
fn quote(body: &str) -> String {
    body.lines()
        .map(|line| {
            if line.is_empty() {
                ">".to_string()
            } else {
                format!("> {line}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn text(dict: &std::collections::HashMap<String, String>, key: &str) -> String {
    dict.get(key).cloned().unwrap_or_else(|| key.to_string())
}

impl SendForm {
    /// What goes with the email besides addresses and text, for the draft.
    fn extras(&self) -> crate::store::drafts::Extras {
        crate::store::drafts::Extras {
            from_alias: self.from_alias.trim().to_string(),
            carry_files: self.carry_files,
            attach_message: self.attach_message,
            await_days: self.await_days,
            receipt: self.receipt == "on",
            encrypt: self.encrypt == "on",
            sign: self.sign == "on",
            reply_id: self.reply_id,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct SendForm {
    /// The email we are replying to.
    #[serde(default)]
    pub reply_id: i64,
    /// What to do with it after sending: `archive` files it away.
    #[serde(default)]
    pub then: String,
    pub account_id: i64,
    #[serde(default)]
    pub to: String,
    #[serde(default)]
    pub cc: String,
    #[serde(default)]
    pub bcc: String,
    #[serde(default)]
    pub subject: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub html: String,
    #[serde(default)]
    pub in_reply_to: String,
    #[serde(default)]
    pub references: String,
    /// The search line the person started writing from: after sending
    /// we return them there, not to the general list.
    #[serde(default)]
    pub q: String,
    /// The draft this email grew from.
    #[serde(default)]
    pub draft_id: i64,
    /// The email that goes as an attachment.
    #[serde(default)]
    pub attach_message: i64,
    /// The email whose attachments must be attached.
    #[serde(default)]
    pub carry_files: i64,
    /// The sender address, if an alias was chosen.
    #[serde(default)]
    pub from_alias: String,
    /// When to send: `2026-08-12T09:00`. Taken into account only if the email
    /// was sent with the "Schedule" button.
    #[serde(default)]
    pub send_at: String,
    /// "Schedule" was pressed, not "Send".
    #[serde(default)]
    pub later: String,
    /// In how many days to remind if there is no reply. Zero means do not wait.
    #[serde(default)]
    pub await_days: i64,
    /// Encrypt the email with the recipient's key.
    #[serde(default)]
    pub encrypt: String,
    /// Sign the email with one's own key.
    #[serde(default)]
    pub sign: String,
    /// Ask for a read receipt.
    #[serde(default)]
    pub receipt: String,
}

/// How much the attached files weigh in total. More, and mail servers will
/// refuse anyway, and it is better to say so at once than after a minute of uploading.
const MAX_ATTACHMENTS: usize = 20 * 1024 * 1024;

/// Sending. The form comes with its own POST, the session in a `SameSite=Lax` cookie,
/// so someone else's site cannot make this request on the user's behalf.
///
/// We parse it by hand in parts: an email may carry files, while the ordinary
/// form parser works only with text.
pub async fn send_submit(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: axum::http::HeaderMap,
    mut multipart: axum::extract::Multipart,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    // The language is needed for one thing: the person reads the refusal reason in their own.
    let dict = crate::i18n::dictionary(super::resolve_locale(&jar, &headers, &super::LangQuery::default()));

    let mut form = SendForm::default();
    let mut files: Vec<smtp::OutgoingFile> = Vec::new();
    let mut total = 0usize;
    // Trouble with an attachment. The email is not sent, but it is not lost either;
    // see `back_to_editor`.
    let mut trouble: Option<smtp::SendError> = None;

    while let Ok(Some(field)) = multipart.next_field().await {
        let name = field.name().unwrap_or("").to_string();
        let file_name = field.file_name().map(str::to_string);
        let mime = field
            .content_type()
            .unwrap_or("application/octet-stream")
            .to_string();

        // A part with a file name is a file. Empty ones are skipped: the browser sends
        // an empty part even when nothing was chosen.
        if let Some(file_name) = file_name {
            // A read error is not swallowed: a silently skipped file is
            // an email that left without an attachment, which the person will learn from
            // the recipient. Better to refuse out loud.
            let bytes = match field.bytes().await {
                Ok(bytes) => bytes,
                Err(e) => {
                    tracing::warn!("attachment not read: {e}");
                    trouble = Some(smtp::SendError::FileRead);
                    continue;
                }
            };
            if bytes.is_empty() || file_name.trim().is_empty() {
                continue;
            }

            total += bytes.len();
            if total > MAX_ATTACHMENTS {
                // We read the form to the end instead of breaking off: the email fields
                // come mixed with files, and it is for them that everything is read:
                // what was typed must be saved, not lost together with the file.
                trouble = Some(smtp::SendError::HeavyFiles);
                continue;
            }

            files.push(smtp::OutgoingFile {
                name: file_name,
                mime,
                bytes: bytes.to_vec(),
            });
            continue;
        }

        let Ok(value) = field.text().await else { continue };
        match name.as_str() {
            "account_id" => form.account_id = value.trim().parse().unwrap_or(0),
            "to" => form.to = value,
            "cc" => form.cc = value,
            "bcc" => form.bcc = value,
            "subject" => form.subject = value,
            "text" => form.text = value,
            "html" => form.html = value,
            "in_reply_to" => form.in_reply_to = value,
            "references" => form.references = value,
            "draft_id" => form.draft_id = value.trim().parse().unwrap_or(0),
            "attach_message" => form.attach_message = value.trim().parse().unwrap_or(0),
            "carry_files" => form.carry_files = value.trim().parse().unwrap_or(0),
            "from_alias" => form.from_alias = value,
            "send_at" => form.send_at = value,
            "later" => form.later = value,
            "await_days" => form.await_days = value.trim().parse().unwrap_or(0),
            "encrypt" => form.encrypt = value,
            "sign" => form.sign = value,
            "receipt" => form.receipt = value,
            "q" => form.q = value,
            "reply_id" => form.reply_id = value.trim().parse().unwrap_or(0),
            "then" => form.then = value,
            _ => {}
        }
    }

    // First everything typed and attached goes into the draft, and only
    // then is the email assembled. Whatever happens next, it will not
    // be lost: a refusal returns to the editor with the same files, and undoing
    // the send opens this same draft, not what could be dug
    // back out of the assembled email.
    let draft_id = stash(&state, &user, &form, &files);

    if let Some(error) = trouble {
        return back_to_editor(draft_id, &error.localized(&dict));
    }

    // What leaves is what lies in the draft: both attached now and waiting since
    // last time.
    let files = match draft_id {
        Some(id) => match state.store.draft_file_bodies(user.id, id) {
            Ok(kept) => kept
                .into_iter()
                .map(|file| smtp::OutgoingFile {
                    name: file.name,
                    mime: file.mime,
                    bytes: file.bytes,
                })
                .collect(),
            Err(e) => {
                tracing::error!("files of draft {id} not read: {e:#}");
                return back_to_editor(draft_id, &smtp::SendError::FileRead.localized(&dict));
            }
        },
        // The draft was not saved: we send what came with the form.
        None => files,
    };

    if files.iter().map(|file| file.bytes.len()).sum::<usize>() > MAX_ATTACHMENTS {
        return back_to_editor(draft_id, &smtp::SendError::HeavyFiles.localized(&dict));
    }

    // The antivirus, if connected, also looks at what leaves: an infected
    // file from our address is our reputation and someone else's trouble. If the antivirus
    // did not answer, the email leaves: a fallen service does not stop mail.
    if let Some((name, virus)) = infected_among(&state, &files).await {
        let said = dict.get("told_send_infected").cloned().unwrap_or_default().replace("{file}", &name).replace("{virus}", &virus);
        return back_to_editor(draft_id, &said);
    }

    // How long the email waits before sending is the person's choice (settings →
    // interface): "undo" hangs on screen the same number of seconds.
    let grace = super::shell::look(&jar).grace_secs();

    match deliver(&state, &user, &form, files, draft_id, grace).await {
        Ok(Queued { id, scheduled }) => {
            // The draft waits together with the email: if the email leaves, it disappears
            // too; if the send is undone, it comes back to the editor whole. It is not
            // visible in the draft list during this time, and its copy on the
            // mail server should be removed already now.
            if let Some(draft_id) = draft_id {
                state.store.bury_draft_copy(user.id, draft_id).ok();
                if let Err(e) = state.store.hold_draft(user.id, id, draft_id) {
                    tracing::warn!("draft {draft_id} not linked to email {id}: {e:#}");
                    state.store.delete_draft(user.id, draft_id).ok();
                }
            }
            // "Send and archive": replied, and the email being replied to
            // is dealt with. We remove it with the same action as
            // the "archive" button, with its own undo.
            let filed = if form.then == "archive" && form.reply_id > 0 {
                let (_, undo) = super::actions::carry_out(
                    &state,
                    &user,
                    &super::actions::Action::Archive,
                    &[form.reply_id],
                )
                .await;
                undo.map(|token| format!("&undo={token}")).unwrap_or_default()
            } else {
                String::new()
            };

            if scheduled {
                // A scheduled email has no need for undo within seconds: it lies
                // in the queue until its hour, and it is visible there.
                Redirect::to(&format!("/mail?folder=outbox{filed}")).into_response()
            } else {
                // The queue id is needed by the page: while the email waits, it
                // can be brought back with one button.
                Redirect::to(&format!("/mail?queued={id}{filed}")).into_response()
            }
        }
        Err(e) => {
            // Our own reason we say in the person's language; a foreign one exactly
            // as the server said it: "could not send" without a reason is
            // an email typed a second time with the same result.
            //
            // A typo in an address is not a server breakage, and in the log its place is
            // among ordinary events, not among errors: otherwise a real
            // error could not be seen among them.
            let reason = match e.downcast_ref::<smtp::SendError>() {
                Some(known) => {
                    tracing::info!("email not accepted for sending: {e:#}");
                    known.localized(&dict)
                }
                None => {
                    tracing::error!("email not sent: {e:#}");
                    super::explain(&e)
                }
            };
            back_to_editor(draft_id, &reason)
        }
    }
}

/// Puts the email into the draft whole: the text, options and files attached
/// now. Returns the draft id.
///
/// The files go exactly here, not "attach again": the browser does not allow filling
/// a file field on the person's behalf, and earlier an email that did not leave because of a typo in
/// an address returned to the editor without attachments.
fn stash(state: &AppState, user: &User, form: &SendForm, files: &[smtp::OutgoingFile]) -> Option<i64> {
    let draft = crate::store::drafts::Draft {
        id: form.draft_id,
        // The mailbox only one's own: someone else's id in the form would mean writing
        // a draft into someone else's mail on the server.
        account_id: (form.account_id > 0
            && state.store.may_write(user.id, form.account_id).unwrap_or(false))
        .then_some(form.account_id),
        to: form.to.clone(),
        cc: form.cc.clone(),
        bcc: form.bcc.clone(),
        subject: form.subject.clone(),
        body: form.text.clone(),
        body_html: clean_letter(&form.html),
        in_reply_to: none_if_empty(&form.in_reply_to),
        refs: none_if_empty(&form.references),
        updated_at: 0,
        extras: form.extras(),
    };

    let id = match state.store.save_draft(user.id, &draft) {
        Ok(id) => id,
        Err(e) => {
            tracing::warn!("email not saved as a draft before sending: {e:#}");
            return None;
        }
    };

    for file in files {
        if let Err(e) = state
            .store
            .add_draft_file(user.id, id, &file.name, &file.mime, &file.bytes)
        {
            tracing::warn!("file '{}' not added to draft {id}: {e:#}", file.name);
        }
    }

    Some(id)
}

/// Returns the person to the editor, to the draft with what they typed and
/// attached, and with the reason the email did not leave.
fn back_to_editor(draft_id: Option<i64>, reason: &str) -> Response {
    let reason = urlencode(reason);
    match draft_id {
        Some(id) => Redirect::to(&format!("/mail?compose=draft&id={id}&error={reason}")).into_response(),
        None => Redirect::to(&format!("/mail?compose=new&error={reason}")).into_response(),
    }
}

/// An agent's email (see `crate::mcp`) goes into the same send queue as
/// an email from the editor: with the same mailbox, rights and address checks. Without
/// "undo" within seconds: the person has already confirmed the email themselves, or the agent
/// is allowed to send without that. Returns the queue id.
pub(crate) async fn deliver_for_agent(state: &AppState, user: &User, form: &SendForm) -> Result<i64> {
    Ok(deliver(state, user, form, Vec::new(), None, 0).await?.id)
}

/// An email in the queue: its id and whether it left "for later".
struct Queued {
    id: i64,
    scheduled: bool,
}

#[derive(Debug, Deserialize)]
pub struct DropFileForm {
    #[serde(default)]
    pub file_id: i64,
}

/// Removes a file from a draft: the cross on the file in the editor.
pub async fn drop_draft_file(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::Form(form): axum::Form<DropFileForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return axum::http::StatusCode::UNAUTHORIZED.into_response();
    };

    match state.store.delete_draft_file(user.id, form.file_id) {
        Ok(()) => axum::http::StatusCode::NO_CONTENT.into_response(),
        Err(e) => {
            tracing::warn!("file {} not removed from draft: {e:#}", form.file_id);
            axum::http::StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct DropDraftForm {
    #[serde(default)]
    pub draft_id: i64,
}

/// Deletes a draft for good: the trash button in the editor.
///
/// "Close" does not do this: a closed email stays in drafts.
pub async fn drop_draft(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::Form(form): axum::Form<DropDraftForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    if form.draft_id > 0 {
        if let Err(e) = state.store.delete_draft(user.id, form.draft_id) {
            tracing::warn!("draft {} not deleted: {e:#}", form.draft_id);
        }
    }
    Redirect::to("/mail?folder=drafts").into_response()
}

/// Queues an email for sending.
///
/// `grace` is the pause before sending in seconds, that very "undo". By
/// default ten: less and there is no time to notice a mistake, more and
/// one starts doubting whether the email left at all. Some need five,
/// some thirty, so the period is chosen in the settings. The countdown is visible
/// on screen, and waiting does not look like a freeze.
async fn deliver(
    state: &AppState,
    user: &User,
    form: &SendForm,
    mut files: Vec<smtp::OutgoingFile>,
    draft_id: Option<i64>,
    grace: i64,
) -> Result<Queued> {
    let accounts = state.store.list_accounts(user.id)?;
    // The mailbox is looked up among one's own. Someone else's id in the form will not let one send in someone else's
    // name: the list is limited to the session owner.
    let account = accounts
        .iter()
        .find(|a| a.id == form.account_id)
        .ok_or(smtp::SendError::NoAccount)?;

    // Not everyone with access to a mailbox can send emails:
    // the "read" level does not give that.
    anyhow::ensure!(
        state.store.may_write(user.id, account.id)?,
        smtp::SendError::NoRights
    );

    // A forward as an attachment: the original email leaves whole, as a separate file.
    // We take it from disk instead of rebuilding it: exactly what arrived must go as an attachment,
    // together with headers and signatures.
    if form.attach_message > 0 {
        match load_eml(state, user, form.attach_message).await {
            Ok(Some(file)) => files.push(file),
            Ok(None) => tracing::warn!("email {} to attach not found", form.attach_message),
            Err(e) => tracing::warn!("email {} not attached: {e:#}", form.attach_message),
        }
    }

    // The forwarded email's attachments. We get them from disk and attach them as
    // our own: for the recipient they are ordinary files, not a link to someone else's email.
    if form.carry_files > 0 {
        match load_attachments(state, user, form.carry_files).await {
            Ok(list) if !list.is_empty() => {
                tracing::info!("forwarding attachments: {}", list.len());
                files.extend(list);
            }
            Ok(_) => {}
            Err(e) => tracing::warn!("attachments of email {} not forwarded: {e:#}", form.carry_files),
        }
    }

    // The sender name is shown only if it is meaningful: a signature like
    // "mailrust@mailrust.com <mailrust@mailrust.com>" is of no use to anyone.
    // An alias replaces the sender's address and name. We check it against the database:
    // a foreign address in the form would otherwise allow writing in anyone's name.
    let alias = if form.from_alias.trim().is_empty() {
        None
    } else {
        state
            .store
            .alias_by_email(account.id, form.from_alias.trim())?
    };

    let from_addr = alias
        .as_ref()
        .map(|a| a.email.clone())
        .unwrap_or_else(|| account.email.clone());

    let from_name = match &alias {
        Some(a) if !a.name.is_empty() => a.name.clone(),
        Some(_) => String::new(),
        None if account.label.eq_ignore_ascii_case(&account.email) => String::new(),
        None => account.label.clone(),
    };

    let clean = clean_letter(&form.html);
    // Text images lie with the draft; they go into the email as part
    // of the markup. One's own files and images together must not outweigh what
    // the mail server will accept.
    let kept = match draft_id {
        Some(id) if clean.contains("<img") => state.store.draft_pictures(user.id, id)?,
        _ => Vec::new(),
    };
    let (html, inline) = inline_pictures(&kept, &clean);
    if !inline.is_empty() {
        let weight = inline.iter().map(|file| file.bytes.len()).sum::<usize>()
            + files.iter().map(|file| file.bytes.len()).sum::<usize>();
        anyhow::ensure!(weight <= MAX_ATTACHMENTS, smtp::SendError::HeavyFiles);
    }

    let outgoing = smtp::Outgoing {
        from_name,
        from_addr: from_addr.clone(),
        to: smtp::parse_addresses(&form.to),
        cc: smtp::parse_addresses(&form.cc),
        bcc: smtp::parse_addresses(&form.bcc),
        subject: form.subject.trim().to_string(),
        // The markup is cleaned before sending: it came from the browser, and
        // the browser is foreign input, even when it is our own.
        html: style_quotes(&html),
        inline,
        // The text version is made from the ALREADY cleaned markup. Otherwise it would
        // get the content of cut-out tags: a script disappears from the email
        // visually, but its code goes to the recipient as plain text. Along the way
        // the quote gets its ">" marks in it: what the browser sent
        // is just visible text, and the quote in it does not differ from the reply.
        // The sent text is taken only when there is no markup at all.
        text: if clean.trim().is_empty() {
            form.text.clone()
        } else {
            html_to_text(&clean)
        },
        in_reply_to: none_if_empty(&form.in_reply_to),
        references: none_if_empty(&form.references),
        attachments: files,
        auto_reply: false,
        want_receipt: form.receipt == "on",
        ..Default::default()
    };

    // Encryption. The recipient's key is mandatory: an email nobody can
    // decrypt is pointless to send, and silently sending it in the clear is
    // the worst thing one can do here. Hence a refusal with an explanation.
    let want_encrypt = form.encrypt == "on";
    let want_sign = form.sign == "on";

    // The email text is encrypted, while files would travel next to it in the clear, and the person
    // who chose "encrypt" would be sure of the opposite. We refuse
    // out loud: that is more honest than half the protection.
    if want_encrypt && !outgoing.attachments.is_empty() {
        anyhow::bail!(smtp::SendError::EncryptedFiles);
    }
    // A signed and encrypted email leaves as plain text: images
    // from the text will not get into it. Losing them silently is not allowed: the person
    // wrote "see the screenshot below".
    if (want_encrypt || want_sign) && !outgoing.inline.is_empty() {
        anyhow::bail!(smtp::SendError::PlainPictures);
    }

    let outgoing = if want_encrypt || want_sign {
        // One's own key is needed by both actions: by the signature to sign,
        // by the cipher so that the author can read their own email.
        let own = state.store.own_pgp_key(&state.key, user.id, &from_addr)?;

        if want_sign && own.is_none() {
            anyhow::bail!(smtp::SendError::NoOwnKey(from_addr.clone()));
        }

        let mut keys = Vec::new();
        if want_encrypt {
            for addr in outgoing.to.iter().chain(&outgoing.cc).chain(&outgoing.bcc) {
                match state.store.public_key_for(user.id, addr)? {
                    Some(key) => keys.push(key),
                    None => anyhow::bail!(smtp::SendError::NoKey(addr.clone())),
                }
            }
        }

        let armored = match (want_encrypt, want_sign, &own) {
            // The signature goes inside the cipher, not outside: from outside it would be
            // visible who writes to whom, and that is half of what we hide.
            (true, true, Some((public, secret))) => {
                crate::pgp::encrypt_signed(&outgoing.text, &keys, Some(public), secret)?
            }
            (true, false, own) => crate::pgp::encrypt(
                &outgoing.text,
                &keys,
                own.as_ref().map(|(public, _)| public.as_str()),
            )?,
            (false, true, Some((_, secret))) => crate::pgp::sign(&outgoing.text, secret)?,
            _ => outgoing.text.clone(),
        };

        smtp::Outgoing {
            // There is no markup here: the text is signed and encrypted, while
            // a separate HTML version in the clear would undo it all.
            html: String::new(),
            text: armored,
            inline: Vec::new(),
            ..outgoing
        }
    } else {
        outgoing
    };

    // Big attachments do not go in the email: mail servers cut emails
    // at twenty-five megabytes, and such a file does not reach the recipient,
    // usually silently. We keep the file with us and put a link into the email.
    let outgoing = offload_big_files(state, user, outgoing)?;

    let prepared = smtp::build(&outgoing)?;

    // When to send. "Send" means now, whatever stands in the time
    // field; and even this "now" is delayed by a few seconds: while
    // the email is in the queue, it can be brought back. The time is taken into account only
    // when "Schedule" is pressed, and then it must be in the future:
    // an email scheduled for yesterday would leave immediately, and the person would not understand
    // why.
    let scheduled = form.later == "1";
    let send_at = if scheduled {
        parse_when(&form.send_at).ok_or(smtp::SendError::When)?
    } else {
        chrono::Utc::now().timestamp() + grace
    };

    let id = state.store.enqueue_mail(&crate::store::outbox::NewQueued {
        user_id: user.id,
        account_id: account.id,
        subject: outgoing.subject.clone(),
        recipients: prepared.recipients.clone(),
        raw: prepared.raw.clone(),
        message_id: prepared.message_id.clone(),
        send_at,
    })?;

    // Waiting for a reply. The period counts from sending, not from queueing:
    // an email scheduled for Monday is waited for from Monday.
    if form.await_days > 0 {
        let due = send_at + form.await_days.clamp(1, 60) * 86_400;
        for addr in prepared.recipients.iter() {
            state
                .store
                .add_followup(
                    user.id,
                    account.id,
                    &prepared.message_id,
                    addr,
                    &outgoing.subject,
                    due,
                )
                .ok();
        }
    }

    // Whom we write to is whom we remember. This is the only address book source
    // that works by itself: nobody will fill it in by hand.
    for addr in prepared.recipients.iter() {
        state.store.remember_outgoing(user.id, addr, "").ok();
    }

    tracing::info!(
        "email {} queued from {} to {} (sending at {})",
        prepared.message_id,
        account.email,
        prepared.recipients.join(", "),
        send_at
    );

    Ok(Queued { id, scheduled })
}

/// The time from the "send later" field.
///
/// A past time is rejected: an email scheduled for yesterday would leave
/// immediately, and the person would not understand why.
fn parse_when(raw: &str) -> Option<i64> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }

    let naive = chrono::NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M").ok()?;
    let at = Local.from_local_datetime(&naive).single()?;
    let ts = at.timestamp();

    (ts > chrono::Utc::now().timestamp()).then_some(ts)
}

/// Gets all of an email's attachments, for forwarding.
async fn load_attachments(
    state: &AppState,
    user: &User,
    id: i64,
) -> Result<Vec<smtp::OutgoingFile>> {
    let Some(message) = state.store.get_message(user.id, id)? else {
        return Ok(Vec::new());
    };

    let accounts = state.store.list_accounts(user.id)?;
    let Some(account) = accounts.iter().find(|a| a.id == message.account_id) else {
        return Ok(Vec::new());
    };

    let raw = state.raw_message(account, &message).await?;

    let rendered = mailview::render(&raw, true, "");
    let mut files = Vec::new();

    for index in 0..rendered.attachments.len() {
        if let Some(file) = mailview::attachment_at(&raw, index) {
            files.push(smtp::OutgoingFile {
                name: file.name,
                mime: file.mime,
                bytes: file.bytes,
            });
        }
    }

    Ok(files)
}

/// Prepares an email for sending as an attachment.
async fn load_eml(
    state: &AppState,
    user: &User,
    id: i64,
) -> Result<Option<smtp::OutgoingFile>> {
    let Some(message) = state.store.get_message(user.id, id)? else {
        return Ok(None);
    };

    let accounts = state.store.list_accounts(user.id)?;
    let Some(account) = accounts.iter().find(|a| a.id == message.account_id) else {
        return Ok(None);
    };

    let raw = state.raw_message(account, &message).await?;

    Ok(Some(smtp::OutgoingFile {
        name: eml_name(&message.subject),
        // Not `application/octet-stream`: with this type mail programs on
        // the other side will not understand there is an email in the attachment and will not open it
        // as an email.
        mime: "message/rfc822".into(),
        // One's own copy from "Sent" carries the list of blind recipients:
        // it is not meant for other eyes.
        bytes: smtp::without_bcc(&raw),
    }))
}

/// Leaves only safe markup in the email.
pub(crate) fn clean_html(html: &str) -> String {
    cleaned(html, false)
}

/// The same for an email from the editor: it may have images in it. Such an image
/// has one address, ours, where it lies with the draft; a foreign
/// address in an email is a beacon by which the image's sender sees the recipient,
/// and it does not leave the editor.
pub(crate) fn clean_letter(html: &str) -> String {
    cleaned(html, true)
}

/// The start of the address of an image lying with a draft.
pub(crate) const PICTURE_PATH: &str = "/draft/picture/";

/// The image name from its address, if the address is ours.
fn picture_name(src: &str) -> Option<&str> {
    let name = src.strip_prefix(PICTURE_PATH)?;
    (name.len() == 32 && name.bytes().all(|b| b.is_ascii_hexdigit())).then_some(name)
}

fn cleaned(html: &str, pictures: bool) -> String {
    use std::borrow::Cow;
    use std::collections::{HashMap, HashSet};

    if html.trim().is_empty() {
        return String::new();
    }

    let mut tags = HashSet::from([
        "p", "br", "b", "strong", "i", "em", "u", "s", "ul", "ol", "li",
        "blockquote", "a", "div", "span",
    ]);
    let mut attributes = HashMap::from([
        ("a", HashSet::from(["href", "title"])),
        // The signature block mark: by it a reopened draft knows
        // where the signature is and can change it together with the sender.
        ("div", HashSet::from(["data-signature"])),
    ]);
    if pictures {
        tags.insert("img");
        attributes.insert("img", HashSet::from(["src", "alt", "width", "height"]));
    }

    let clean = ammonia::Builder::default()
        .tags(tags)
        .tag_attributes(attributes)
        .url_schemes(HashSet::from(["http", "https", "mailto"]))
        .attribute_filter(|element, attribute, value| match (element, attribute) {
            ("img", "src") => picture_name(value).map(|_| Cow::Borrowed(value)),
            // Angle brackets in an image caption would confuse whoever later
            // looks for the end of a tag in the markup.
            ("img", "alt") => Some(Cow::Owned(value.replace(['<', '>'], " "))),
            ("img", "width" | "height") => (!value.is_empty()
                && value.len() <= 4
                && value.bytes().all(|b| b.is_ascii_digit()))
            .then_some(Cow::Borrowed(value)),
            _ => Some(Cow::Borrowed(value)),
        })
        .clean(html)
        .to_string();

    if pictures { keep_images(&clean, |tag| tag.contains(" src=\"").then(|| tag.to_string())) } else { clean }
}

/// Goes over the markup's images: each is either replaced with what
/// `each` returned, or removed.
fn keep_images(html: &str, mut each: impl FnMut(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(at) = rest.find("<img") {
        out.push_str(&rest[..at]);
        let end = rest[at..].find('>').map(|e| at + e + 1).unwrap_or(rest.len());
        if let Some(tag) = each(&rest[at..end]) {
            out.push_str(&tag);
        }
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

/// Prepares text images for sending: the markup gets `cid:` links, and
/// the images themselves a place inside the email.
///
/// In the editor an image is shown from our address; this address tells the recipient
/// nothing. An image that is not with the draft is removed from
/// the email: an empty frame in an email is worse than its absence.
pub(crate) fn inline_pictures(
    kept: &[crate::store::drafts::DraftPicture],
    html: &str,
) -> (String, Vec<smtp::InlineFile>) {
    if !html.contains("<img") {
        return (html.to_string(), Vec::new());
    }

    let mut used: Vec<smtp::InlineFile> = Vec::new();
    let html = keep_images(html, |tag| {
        let name = tag
            .split_once(&format!(" src=\"{PICTURE_PATH}"))
            .and_then(|(_, tail)| tail.split('"').next())?;
        let picture = kept.iter().find(|p| p.cid == name)?;
        // The name in an email has the form "something@somewhere": the standard requires it,
        // and without it some mail programs do not find the image.
        let cid = format!("{}@mailrust", picture.cid);
        if !used.iter().any(|file| file.cid == cid) {
            used.push(smtp::InlineFile {
                cid: cid.clone(),
                mime: picture.mime.clone(),
                bytes: picture.bytes.clone(),
            });
        }
        Some(
            tag.replacen(&format!("{PICTURE_PATH}{name}"), &format!("cid:{cid}"), 1)
                // The recipient does not have our styles: without this a wide image
                // would stretch their window.
                .replacen("<img", "<img style=\"max-width:100%;height:auto\"", 1),
        )
    });
    (html, used)
}

/// The limit for one image in the text. More is already a file, not
/// an illustration: such an email takes a minute to open.
pub const PICTURE_MAX: usize = 8 * 1024 * 1024;

/// The image type by its first bytes, not by the browser's word: what is named
/// an image may not be one, and we will show what we saved.
pub(crate) fn picture_kind(bytes: &[u8]) -> Option<&'static str> {
    match bytes {
        [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, ..] => Some("image/png"),
        [0xFF, 0xD8, 0xFF, ..] => Some("image/jpeg"),
        [b'G', b'I', b'F', b'8', b'7' | b'9', b'a', ..] => Some("image/gif"),
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => Some("image/webp"),
        _ => None,
    }
}

/// An image for the email text: we put it with the draft and answer with the address
/// at which the editor will show it.
pub async fn add_picture(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: axum::http::HeaderMap,
    mut multipart: axum::extract::Multipart,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return axum::http::StatusCode::UNAUTHORIZED.into_response();
    };
    let dict = crate::i18n::dictionary(super::resolve_locale(&jar, &headers, &super::LangQuery::default()));
    let fail = |key: &str| {
        axum::Json(serde_json::json!({ "ok": false, "error": text(&dict, key) })).into_response()
    };

    let mut draft_id = 0i64;
    let mut picture: Option<(String, Vec<u8>)> = None;
    while let Ok(Some(field)) = multipart.next_field().await {
        match field.name().unwrap_or("") {
            "draft_id" => {
                draft_id = field.text().await.ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0);
            }
            "file" => {
                let name = field.file_name().unwrap_or("image").to_string();
                match field.bytes().await {
                    Ok(bytes) => picture = Some((name, bytes.to_vec())),
                    Err(_) => return fail("picture_failed"),
                }
            }
            _ => {}
        }
    }

    let Some((name, bytes)) = picture else { return fail("picture_failed") };
    let Some(mime) = picture_kind(&bytes) else { return fail("picture_not_image") };
    if bytes.len() > PICTURE_MAX {
        return fail("picture_heavy");
    }
    let weight = state.store.draft_weight(user.id, draft_id).unwrap_or(0) as usize;
    if weight + bytes.len() > MAX_ATTACHMENTS {
        return fail("send_error_heavy");
    }

    match state.store.add_draft_picture(user.id, draft_id, &name, mime, &bytes) {
        Ok(cid) => axum::Json(serde_json::json!({ "ok": true, "url": format!("{PICTURE_PATH}{cid}") })).into_response(),
        Err(e) => {
            tracing::warn!("image not added to draft {draft_id}: {e:#}");
            fail("picture_failed")
        }
    }
}

/// Minimised emails: which of the named drafts are still alive and how to
/// label them in the strip.
///
/// The ids are remembered by the page, not the server: minimising an email is one
/// window's business. But the email may have been sent or deleted from another device, and
/// a chip with no email behind it is a deception; so the strip asks every time
/// what from its list still exists.
#[derive(Debug, Deserialize)]
pub struct DockQuery {
    #[serde(default)]
    pub ids: String,
}

pub async fn dock(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: axum::http::HeaderMap,
    axum::extract::Query(query): axum::extract::Query<DockQuery>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return axum::http::StatusCode::UNAUTHORIZED.into_response();
    };
    let dict = crate::i18n::dictionary(super::resolve_locale(&jar, &headers, &super::LangQuery::default()));

    let asked: Vec<i64> = query
        .ids
        .split(',')
        .filter_map(|raw| raw.trim().parse().ok())
        .take(12)
        .collect();
    let drafts = if asked.is_empty() {
        Vec::new()
    } else {
        state.store.list_drafts(user.id).unwrap_or_default()
    };

    // In the order the emails were minimised.
    let items: Vec<serde_json::Value> = asked
        .iter()
        .filter_map(|id| drafts.iter().find(|draft| draft.id == *id))
        .map(|draft| {
            let title = if !draft.subject.trim().is_empty() {
                draft.subject.trim().to_string()
            } else {
                smtp::parse_addresses(&draft.to)
                    .into_iter()
                    .next()
                    .unwrap_or_else(|| text(&dict, "compose_new"))
            };
            serde_json::json!({ "id": draft.id, "title": title })
        })
        .collect();

    axum::Json(items).into_response()
}

/// An image from the draft text, for the editor. Only one's own.
pub async fn picture(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::extract::Path(cid): axum::extract::Path<String>,
) -> Response {
    use axum::http::header;

    let Some(user) = current_user(&state, &jar) else {
        return axum::http::StatusCode::UNAUTHORIZED.into_response();
    };
    match state.store.draft_picture(user.id, &cid) {
        Ok(Some(picture)) => (
            [
                (header::CONTENT_TYPE, picture.mime),
                // The name is random, and the same thing is always under it.
                (header::CACHE_CONTROL, "private, max-age=31536000, immutable".to_string()),
            ],
            picture.bytes,
        )
            .into_response(),
        _ => axum::http::StatusCode::NOT_FOUND.into_response(),
    }
}

/// Styles quotes in an email that goes outside.
///
/// In the editor a quote is drawn by our styles, while the recipient does not have them: a bare
/// `blockquote` there is just an indent, and where the reply ends and the quote begins
/// cannot be seen. A line on the left written right into the tag survives any
/// mail program.
pub(crate) fn style_quotes(html: &str) -> String {
    html.replace(
        "<blockquote>",
        "<blockquote style=\"margin:0 0 0 .8ex;border-left:1px solid #ccc;padding-left:1ex\">",
    )
}

/// The email's text version: it will be seen by those who have markup turned off.
/// Sending only HTML is a sure way into spam.
///
/// The boundaries of paragraphs and list items turn into line breaks: without
/// this the text sticks together into one sheet, and the email is impossible to read.
pub(crate) fn html_to_text(html: &str) -> String {
    // A quote in text is lines with a ">" mark. We find it as a block, convert it
    // to text separately and put the marks; a nested quote gets two.
    let lower = html.to_ascii_lowercase();
    if let Some(open) = lower.find("<blockquote") {
        if let Some(body_from) = lower[open..].find('>').map(|at| open + at + 1) {
            let (mut depth, mut at, mut close) = (1usize, body_from, None);
            while depth > 0 {
                let next_open = lower[at..].find("<blockquote").map(|p| at + p);
                let next_close = lower[at..].find("</blockquote>").map(|p| at + p);
                match (next_open, next_close) {
                    (Some(o), Some(c)) if o < c => {
                        depth += 1;
                        at = o + 11;
                    }
                    (_, Some(c)) => {
                        depth -= 1;
                        at = c + 13;
                        close = Some(c);
                    }
                    // An unclosed quote: we consider it to run to the end.
                    _ => break,
                }
            }
            let body_to = if depth == 0 { close.unwrap_or(html.len()) } else { html.len() };
            let rest_from = if depth == 0 { (body_to + 13).min(html.len()) } else { html.len() };

            let quoted = html_to_text(&html[body_from..body_to])
                .lines()
                .map(|line| if line.is_empty() { ">".to_string() } else { format!("> {line}") })
                .collect::<Vec<_>>()
                .join("\n");

            let before = html_to_text(&html[..open]);
            let after = html_to_text(&html[rest_from..]);
            return [before, quoted, after]
                .into_iter()
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join("\n\n");
        }
    }

    let with_breaks = html
        .replace("</p>", "</p>\n\n")
        .replace("<br>", "\n")
        .replace("<br/>", "\n")
        .replace("<br />", "\n")
        .replace("</li>", "</li>\n")
        .replace("<li>", "<li>• ")
        .replace("</div>", "</div>\n");

    let mut out = String::with_capacity(with_breaks.len());
    let mut inside = false;

    for ch in with_breaks.chars() {
        match ch {
            '<' => inside = true,
            '>' => inside = false,
            c if !inside => out.push(c),
            _ => {}
        }
    }

    let text = out
        .replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&amp;", "&");

    // We collapse extra empty lines left from nested tags.
    let mut lines: Vec<String> = Vec::new();
    for line in text.lines() {
        // The signature line is two hyphens and a space: exactly by the trailing space
        // mail programs recognise the signature and do not drag it into the quote.
        let line = if line.trim() == "--" { "-- ".to_string() } else { line.trim().to_string() };
        if line.is_empty() && lines.last().map(|l: &String| l.is_empty()).unwrap_or(true) {
            continue;
        }
        lines.push(line);
    }

    lines.join("\n").trim_matches('\n').to_string()
}

fn none_if_empty(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Draft autosave.
///
/// The editor sends the content here while the person types. The answer is only
/// the record id: from then on the same record is edited instead of a new one being created on
/// every key press. A save error is returned as a code, without details:
/// it is a background operation, and its text must not be dumped on top of the email being typed.
#[derive(Debug, Deserialize)]
pub struct DraftForm {
    #[serde(default)]
    pub draft_id: i64,
    #[serde(default)]
    pub account_id: i64,
    #[serde(default)]
    pub to: String,
    #[serde(default)]
    pub cc: String,
    #[serde(default)]
    pub bcc: String,
    #[serde(default)]
    pub subject: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub html: String,
    #[serde(default)]
    pub in_reply_to: String,
    #[serde(default)]
    pub references: String,
    /// Everything that goes with the email besides the text, with the same names as in
    /// the send form.
    #[serde(default)]
    pub from_alias: String,
    #[serde(default)]
    pub carry_files: String,
    #[serde(default)]
    pub attach_message: String,
    #[serde(default)]
    pub await_days: String,
    #[serde(default)]
    pub receipt: String,
    #[serde(default)]
    pub encrypt: String,
    #[serde(default)]
    pub sign: String,
    #[serde(default)]
    pub reply_id: String,
    /// Create a draft, even an empty one: an image is about to be attached to it, or
    /// it is being minimised into the strip: both need an id.
    #[serde(default)]
    pub keep: String,
}

impl DraftForm {
    fn extras(&self) -> crate::store::drafts::Extras {
        let number = |raw: &str| raw.trim().parse::<i64>().unwrap_or(0);
        crate::store::drafts::Extras {
            from_alias: self.from_alias.trim().to_string(),
            carry_files: number(&self.carry_files),
            attach_message: number(&self.attach_message),
            await_days: number(&self.await_days),
            receipt: self.receipt == "on",
            encrypt: self.encrypt == "on",
            sign: self.sign == "on",
            reply_id: number(&self.reply_id),
        }
    }
}

/// Undo the send.
///
/// The email is not thrown away: it comes back to the editor exactly as it was.
/// The person pressed "undo" because they want to fix something, not because
/// they changed their mind about writing.
pub async fn cancel_send(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::extract::Path(id): axum::extract::Path<i64>,
    axum::extract::Query(also): axum::extract::Query<CancelQuery>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    match state.store.cancel_mail(user.id, id) {
        Ok(Some(mail)) => {
            // The email went "and archive": the reply is undone, which means the email
            // being replied to is not dealt with either. We put it back in place.
            if !also.undo.is_empty() {
                super::actions::revert_mail(&state, &user, &also.undo).await;
            }

            // The email did not leave: there is no point waiting for a reply to it.
            if let Err(e) = state.store.drop_followups(user.id, &mail.message_id) {
                tracing::warn!("awaited reply of the cancelled email not cleared: {e:#}");
            }

            // A reaction and a rule email were not written by the editor: there is no point returning them
            // to it: they simply no longer exist. The reaction icon is removed from
            // one's own email: it was put there in advance.
            if !mail.kind.is_empty() {
                if mail.kind == "reaction" {
                    forget_reaction(&state, &user, &mail);
                }
                // The campaign email did not leave, and the campaign must know:
                // otherwise the recipient would count as having received the email.
                if mail.kind == "campaign" {
                    if let Err(e) = crate::outreach::on_cancelled(&state.store, mail.id) {
                        tracing::warn!("outreach: email cancellation not recorded: {e:#}");
                    }
                }
                return Redirect::to("/mail?folder=outbox").into_response();
            }

            // This email's draft was waiting for exactly this case: it is intact,
            // with addresses, blind copy, files and checkboxes.
            if let Some(draft_id) = mail.draft_id {
                if state.store.touch_draft(user.id, draft_id).unwrap_or(false) {
                    return Redirect::to(&format!("/mail?compose=draft&id={draft_id}")).into_response();
                }
            }

            // An email without a draft was not queued by the editor
            // (an invitation, a read receipt). We parse the email itself
            // back into the form fields.
            let draft = draft_from_raw(&mail);
            match state.store.save_draft(user.id, &draft) {
                Ok(draft_id) => {
                    Redirect::to(&format!("/mail?compose=draft&id={draft_id}")).into_response()
                }
                Err(e) => {
                    tracing::warn!("cancelled email not saved as a draft: {e:#}");
                    Redirect::to("/mail?folder=outbox").into_response()
                }
            }
        }
        Ok(None) => Redirect::to("/mail?folder=outbox&late=1").into_response(),
        Err(e) => {
            tracing::warn!("send cancellation failed: {e:#}");
            Redirect::to("/mail?folder=outbox").into_response()
        }
    }
}

/// Removes the icon that was put under the email together with queueing
/// the reaction: its sending was undone.
fn forget_reaction(state: &AppState, user: &User, mail: &crate::store::outbox::Queued) {
    use mail_parser::MessageParser;

    let Some(emoji) = mailview::reaction_of(&mail.raw) else { return };
    let parent = MessageParser::default()
        .parse(&mail.raw)
        .and_then(|m| m.in_reply_to().as_text_list().and_then(|list| list.first().map(|s| s.to_string())));
    let accounts = state.store.list_accounts(user.id).unwrap_or_default();
    let (Some(parent), Some(account)) = (parent, accounts.iter().find(|a| a.id == mail.account_id)) else {
        return;
    };
    if let Err(e) = state.store.drop_reaction(account.id, &parent, &emoji, &account.email) {
        tracing::warn!("mark of the cancelled reaction not removed: {e:#}");
    }
}

/// What to undo together with the send: the undo key for the move to the archive.
#[derive(serde::Deserialize, Default)]
pub struct CancelQuery {
    #[serde(default)]
    pub undo: String,
}

/// Send a scheduled email immediately.
pub async fn send_now(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::extract::Path(id): axum::extract::Path<i64>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    if let Err(e) = state.store.send_now(user.id, id) {
        tracing::warn!("email {id} not sent immediately: {e:#}");
    }
    Redirect::to("/mail?folder=outbox").into_response()
}

/// Assembles a draft from an email taken off sending.
fn draft_from_raw(mail: &crate::store::outbox::Queued) -> crate::store::drafts::Draft {
    use mail_parser::MessageParser;

    let parsed = MessageParser::default().parse(&mail.raw);

    let addresses = |list: Option<&mail_parser::Address<'_>>| -> String {
        list.map(|l| {
            l.iter()
                .filter_map(|a| a.address().map(|s| s.to_string()))
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default()
    };

    let body = parsed
        .as_ref()
        .and_then(|m| m.body_text(0))
        .map(|t| t.to_string())
        .unwrap_or_default();

    let to = parsed
        .as_ref()
        .map(|m| addresses(m.to()))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| mail.recipients.join(", "));
    let cc = parsed.as_ref().map(|m| addresses(m.cc())).unwrap_or_default();
    let bcc = smtp::hidden_recipients(&mail.raw, &mail.recipients).join(", ");

    crate::store::drafts::Draft {
        id: 0,
        account_id: Some(mail.account_id),
        to,
        cc,
        bcc,
        subject: mail.subject.clone(),
        // Markup from an email goes into the editor only cleaned, like
        // everything that gets into it. We assembled the queued email, but
        // it could have been assembled from someone else's: a rule forwards someone else's layout.
        body_html: clean_html(
            &parsed
                .as_ref()
                .and_then(|m| m.body_html(0))
                .map(|t| t.to_string())
                .unwrap_or_default(),
        ),
        body,
        in_reply_to: parsed
            .as_ref()
            .and_then(|m| m.in_reply_to().as_text_list())
            .and_then(|list| list.first().map(|s| s.to_string())),
        refs: parsed
            .as_ref()
            .and_then(|m| m.references().as_text_list())
            .map(|list| list.join(" ")),
        updated_at: 0,
        extras: Default::default(),
    }
}

/// Address suggestions for the "To", "Cc", "Bcc" fields.
///
/// The first infected file among the attached ones: its name and what was found in it.
/// `None` means there are no infected ones, or the antivirus is not connected or did not answer.
async fn infected_among(state: &AppState, files: &[smtp::OutgoingFile]) -> Option<(String, String)> {
    let address = state.store.clamd();
    if address.is_empty() || files.is_empty() {
        return None;
    }
    let address = crate::clam::parse_address(&address).ok()?;
    for file in files {
        match crate::clam::scan(&address, &file.bytes).await {
            Ok(crate::clam::Verdict::Infected(virus)) => {
                tracing::warn!("antivirus found {virus} in attached file '{}', email not sent", file.name);
                return Some((file.name.clone(), virus));
            }
            Ok(_) => {}
            Err(e) => {
                tracing::warn!("antivirus did not check the attached file: {e:#}");
                return None;
            }
        }
    }
    None
}

/// We return JSON: this is the only place where the page asks the server
/// while typing, and there is no point driving a whole page for ten lines.
#[derive(Debug, Deserialize)]
pub struct SuggestQuery {
    #[serde(default)]
    pub q: String,
}

/// How many people a suggestion holds at most: the list under the address field
/// is read by eye, and the ninth line in it no longer helps.
const PEOPLE_HINTS: usize = 8;

pub async fn suggest(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::extract::Query(query): axum::extract::Query<SuggestQuery>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return axum::http::StatusCode::UNAUTHORIZED.into_response();
    };

    // An empty query gives no suggestions: a list of all contacts in a row is not
    // a suggestion but an address book export.
    if query.q.trim().len() < 2 {
        return axum::Json(serde_json::json!([])).into_response();
    }

    // Groups first: a group name is typed to substitute everyone
    // at once, and it must not drown among people with similar names.
    // Earlier groups could be created, but they did not get into an email in any way.
    let needle = query.q.trim().to_lowercase();
    let mut items: Vec<serde_json::Value> = state
        .store
        .list_groups(user.id)
        .unwrap_or_default()
        .into_iter()
        .filter(|g| !g.emails.is_empty() && g.name.to_lowercase().contains(&needle))
        .take(3)
        .map(|g| {
            serde_json::json!({
                "email": g.emails.join(", "),
                "name": g.name,
                "note": crate::i18n::count("count_addresses", g.emails.len() as i64),
            })
        })
        .collect();

    match state.store.suggest_contacts(user.id, &query.q, PEOPLE_HINTS as i64) {
        Ok(list) => {
            // The shared directory goes after one's own book and only with what it
            // lacks: a person knows their own better. But the name from the directory is taken
            // for one's own address too, if one's own book does not know it.
            let shared = state.store.suggest_shared(user.id, &query.q, PEOPLE_HINTS * 2).unwrap_or_default();
            let mut seen = std::collections::HashSet::new();
            let mut people = 0;
            for c in list {
                let low = c.email.to_lowercase();
                let name = if c.name.trim().is_empty() {
                    shared.iter().find(|entry| entry.email == low).map(|entry| entry.name.clone()).unwrap_or_default()
                } else {
                    c.name
                };
                seen.insert(low);
                people += 1;
                items.push(serde_json::json!({ "email": c.email, "name": name }));
            }
            for entry in shared {
                if people >= PEOPLE_HINTS {
                    break;
                }
                if !seen.insert(entry.email.clone()) {
                    continue;
                }
                people += 1;
                // Where a suggestion comes from, in a word: the person did not record an address from
                // the shared book themselves and has the right to know why it is here.
                let mark = crate::i18n::word(match entry.kind {
                    crate::store::directory::Kind::Staff => "book_mark_staff",
                    crate::store::directory::Kind::Mailbox => "book_mark_mailbox",
                    crate::store::directory::Kind::Shared => "book_mark_shared",
                });
                items.push(serde_json::json!({ "email": entry.email, "name": entry.name, "mark": mark }));
            }
            axum::Json(items).into_response()
        }
        Err(e) => {
            tracing::warn!("address suggestions not built: {e:#}");
            axum::Json(serde_json::json!([])).into_response()
        }
    }
}

pub async fn save_draft(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::Form(form): axum::Form<DraftForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return axum::http::StatusCode::UNAUTHORIZED.into_response();
    };

    // An empty draft is not created: opened the editor, changed one's mind, closed it,
    // and there must be no trace left in "Drafts". The signature does not count
    // as text: the editor opens with it already, and earlier one opening
    // of the window left a "no recipient, no subject" draft.
    let signature = state
        .store
        .list_accounts(user.id)
        .ok()
        .and_then(|list| list.into_iter().find(|a| a.id == form.account_id))
        .map(|a| a.signature)
        .unwrap_or_default();
    let empty = form.to.trim().is_empty()
        && form.cc.trim().is_empty()
        && form.bcc.trim().is_empty()
        && form.subject.trim().is_empty()
        && only_signature(&form.text, &signature)
        // An email of one image is not empty, although there are no words in it.
        && !form.html.contains("<img");

    if empty && form.keep != "1" {
        if form.draft_id > 0 {
            state.store.delete_draft(user.id, form.draft_id).ok();
        }
        return axum::Json(serde_json::json!({ "id": 0 })).into_response();
    }

    let extras = form.extras();
    let draft = crate::store::drafts::Draft {
        id: form.draft_id,
        // The mailbox only one's own. The id comes from the form, and someone else's id
        // would mean that background work puts this draft into someone else's
        // mailbox on the server.
        account_id: (form.account_id > 0
            && state.store.may_write(user.id, form.account_id).unwrap_or(false))
        .then_some(form.account_id),
        to: form.to,
        cc: form.cc,
        bcc: form.bcc,
        subject: form.subject,
        body: form.text,
        // The markup is cleaned already here: a draft is stored for months, and
        // there is no reason to put uncleaned browser input into the database.
        body_html: clean_letter(&form.html),
        in_reply_to: none_if_empty(&form.in_reply_to),
        refs: none_if_empty(&form.references),
        updated_at: 0,
        extras,
    };

    match state.store.save_draft(user.id, &draft) {
        Ok(id) => axum::Json(serde_json::json!({ "id": id })).into_response(),
        Err(e) => {
            tracing::warn!("draft not saved: {e:#}");
            axum::http::StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}


/// Whether the text has anything besides the signature.
///
/// We compare regardless of spaces and line breaks: the text comes from
/// the editor with markup, and it has as many empty lines as the browser
/// decided.
pub(crate) fn only_signature(text: &str, signature: &str) -> bool {
    let squeeze = |raw: &str| raw.split_whitespace().collect::<Vec<_>>().join(" ");

    let body = squeeze(text);
    if body.is_empty() {
        return true;
    }

    let signature = squeeze(signature);
    if signature.is_empty() {
        return false;
    }

    // The signature is separated by a line of two hyphens: it is not the email text either.
    let rest = body.strip_prefix("--").map(str::trim_start).unwrap_or(&body);
    rest == signature
}

/// The threshold after which a file goes as a link.
///
/// Fifteen megabytes: an email with an attachment swells by about a third when encoded,
/// and a twenty-megabyte file already hits the usual
/// twenty-five limit.
const BIG_FILE: usize = 15 * 1024 * 1024;

/// Replaces big attachments with links.
fn offload_big_files(
    state: &AppState,
    user: &User,
    outgoing: smtp::Outgoing,
) -> anyhow::Result<smtp::Outgoing> {
    if !outgoing.attachments.iter().any(|f| f.bytes.len() > BIG_FILE) {
        return Ok(outgoing);
    }

    let dir = state.data_dir.join("shared");
    std::fs::create_dir_all(&dir)?;

    let mut kept = Vec::new();
    let mut links = Vec::new();

    for file in outgoing.attachments {
        if file.bytes.len() <= BIG_FILE {
            kept.push(file);
            continue;
        }

        let token = state.store.add_share(
            user.id,
            &file.name,
            &file.mime,
            file.bytes.len() as i64,
            "",
        )?;

        let path = dir.join(&token);
        std::fs::write(&path, &file.bytes)?;
        state.store.set_share_path(&token, &path.to_string_lossy())?;

        links.push((file.name.clone(), token, file.bytes.len()));
    }

    // Links are added both to the text and to the markup: the email may be read in
    // any form, and a lost link means a lost file.
    let mut text = outgoing.text.clone();
    let mut html = outgoing.html.clone();

    for (name, token, size) in &links {
        let url = format!("https://mailrust.com/file/{token}");
        let size = crate::mailview::human_size(*size, &std::collections::HashMap::new());

        text.push_str(&format!("\n\n{name} ({size}): {url}"));
        if !html.is_empty() {
            html.push_str(&format!(
                "<p><a href=\"{url}\">{}</a> ({size})</p>",
                crate::mailview::escape(name)
            ));
        }
    }

    Ok(smtp::Outgoing {
        attachments: kept,
        text,
        html,
        ..outgoing
    })
}

#[cfg(test)]
mod quote_tests {
    use super::*;

    #[test]
    fn a_signature_alone_does_not_count_as_email_text() {
        let signature = "Jane Doe\nexample.com · VIN reports";

        assert!(only_signature("", signature));
        assert!(only_signature("\n\n-- \nJane Doe\nexample.com · VIN reports\n", signature));
        // The browser gives the same text with different empty lines.
        assert!(only_signature("--\n\nJane Doe\n\nexample.com · VIN reports", signature));

        assert!(!only_signature("Hi!\n\n-- \nJane Doe\nexample.com · VIN reports", signature));
        assert!(!only_signature("-- \nJane Doe", signature), "the signature was edited: that is already text");
        // Without a mailbox signature any text is text.
        assert!(!only_signature("-- ", ""));
        assert!(only_signature("   \n ", ""));
    }

    #[test]
    fn a_quote_in_text_gets_marks() {
        let html = "<p>Thanks, got it.</p><div data-signature>-- <br>Jane</div>\
                    <p>7 Oct 2026, Olga wrote:</p>\
                    <blockquote><p>Jane, good afternoon!</p><p>The batch has arrived.</p></blockquote>";
        assert_eq!(
            html_to_text(html),
            "Thanks, got it.\n\n-- \nJane\n7 Oct 2026, Olga wrote:\n\n> Jane, good afternoon!\n>\n> The batch has arrived."
        );
    }

    #[test]
    fn a_nested_quote_gets_two_marks() {
        let html = "<p>Reply</p><blockquote><p>First</p><blockquote><p>Second</p></blockquote></blockquote><p>Tail</p>";
        assert_eq!(html_to_text(html), "Reply\n\n> First\n>\n> > Second\n\nTail");
    }

    #[test]
    fn an_unclosed_quote_does_not_break_parsing() {
        assert_eq!(html_to_text("<p>A</p><blockquote><p>B"), "A\n\n> B");
    }

    #[test]
    fn the_signature_goes_as_a_block_and_is_escaped() {
        assert_eq!(signature_block(""), "<div data-signature></div>");
        assert_eq!(
            signature_block("Jane <Doe>\nExample Co"),
            "<div data-signature>-- <br>Jane &lt;Doe&gt;<br>Example Co</div>"
        );
    }

    #[test]
    fn the_signature_mark_survives_cleaning_and_foreign_things_do_not() {
        let clean = clean_html("<div data-signature onclick=\"x()\">-- <br>Jane</div><script>1</script>");
        assert_eq!(clean, "<div data-signature=\"\">-- <br>Jane</div>");
    }

    #[test]
    fn a_quote_goes_outside_with_a_line() {
        let out = style_quotes("<p>a</p><blockquote><p>b</p></blockquote>");
        assert!(out.contains("<blockquote style=\"margin:0 0 0 .8ex;border-left:1px solid #ccc;padding-left:1ex\">"));
    }

    const OURS: &str = "/draft/picture/0123456789abcdef0123456789abcdef";

    #[test]
    fn only_our_own_image_stays_in_the_email() {
        let html = format!(
            "<p>chart <img src=\"{OURS}\" alt=\"a<b>c\" width=\"640\" height=\"auto\" onerror=\"x()\" style=\"x\"></p>\
             <p><img src=\"https://evil.test/pixel.png\"></p>\
             <p><img src=\"/draft/picture/short\"></p>\
             <p><img src=\"/draft/picture/0123456789abcdef0123456789abcdeg\"></p>\
             <p><img src=\"/message/5/file/0\"></p>\
             <p><img src=\"data:image/png;base64,AAAA\"></p><p><img></p>"
        );
        let clean = clean_letter(&html);
        assert_eq!(clean.matches("<img").count(), 1, "{clean}");
        assert!(clean.contains(&format!("src=\"{OURS}\"")) && clean.contains("width=\"640\""), "{clean}");
        // A non-numeric height, the handler and the style go away; brackets from the caption too.
        assert!(!clean.contains("height") && !clean.contains("onerror") && !clean.contains("style"), "{clean}");
        assert!(clean.contains("alt=\"a b c\""), "{clean}");

        // Where images have no place (templates, the auto-reply) there are none at all.
        assert!(!clean_html(&html).contains("<img"));
        assert_eq!(clean_letter("  "), "");
    }

    #[test]
    fn text_images_leave_under_their_own_names() {
        let kept = vec![
            crate::store::drafts::DraftPicture { cid: "0123456789abcdef0123456789abcdef".into(), mime: "image/png".into(), bytes: vec![1, 2, 3] },
            crate::store::drafts::DraftPicture { cid: "ffffffffffffffffffffffffffffffff".into(), mime: "image/jpeg".into(), bytes: vec![9] },
        ];
        let html = format!(
            "<p>once <img src=\"{OURS}\" alt=\"x\" width=\"640\"> and once more <img src=\"{OURS}\"></p>\
             <p><img src=\"/draft/picture/00000000000000000000000000000000\"></p><p>text</p>"
        );
        let (out, inline) = inline_pictures(&kept, &html);

        // One image standing twice leaves as one file; one lying with
        // the draft but removed from the text does not leave at all.
        assert_eq!(inline.len(), 1);
        assert_eq!((inline[0].cid.as_str(), inline[0].mime.as_str(), inline[0].bytes.as_slice()),
                   ("0123456789abcdef0123456789abcdef@mailrust", "image/png", [1u8, 2, 3].as_slice()));
        assert_eq!(out.matches("src=\"cid:0123456789abcdef0123456789abcdef@mailrust\"").count(), 2, "{out}");
        // An image that is not with the draft does not stay in the email, and neither does our address.
        assert!(!out.contains("/draft/picture/") && out.matches("<img").count() == 2, "{out}");
        assert!(out.contains("max-width:100%") && out.contains("<p>text</p>"), "{out}");

        // Without images the markup is not touched.
        let (same, none) = inline_pictures(&kept, "<p>just text</p>");
        assert!(none.is_empty() && same == "<p>just text</p>");
        // No draft means no images: no empty frames stay in the email.
        let (bare, none) = inline_pictures(&[], &html);
        assert!(none.is_empty() && !bare.contains("<img"), "{bare}");
    }

    #[test]
    fn an_image_is_recognised_by_its_first_bytes() {
        assert_eq!(picture_kind(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0]), Some("image/png"));
        assert_eq!(picture_kind(&[0xFF, 0xD8, 0xFF, 0xE0, 0, 0]), Some("image/jpeg"));
        assert_eq!(picture_kind(b"GIF89a....."), Some("image/gif"));
        assert_eq!(picture_kind(b"GIF87a....."), Some("image/gif"));
        assert_eq!(picture_kind(b"RIFF\x10\x00\x00\x00WEBPVP8 "), Some("image/webp"));
        // The name and the type named by the browser do not matter: only the content.
        assert_eq!(picture_kind(b"<svg xmlns=\"http://www.w3.org/2000/svg\" onload=\"x()\"></svg>"), None);
        assert_eq!(picture_kind(b"<html><script>alert(1)</script>"), None);
        assert_eq!(picture_kind(b"RIFF\x10\x00\x00\x00WAVEfmt "), None);
        assert_eq!(picture_kind(b""), None);
    }

    #[test]
    fn an_image_address_is_ours_only_in_full() {
        assert_eq!(picture_name(OURS), Some("0123456789abcdef0123456789abcdef"));
        for bad in [
            "/draft/picture/",
            "/draft/picture/0123",
            "/draft/picture/0123456789abcdef0123456789abcdef/../../etc",
            "/draft/picture/0123456789abcdef0123456789abcdeF?x=1",
            "https://mailrust.com/draft/picture/0123456789abcdef0123456789abcdef",
            "//evil.test/draft/picture/0123456789abcdef0123456789abcdef",
        ] {
            assert!(picture_name(bad).is_none(), "{bad}");
        }
    }
}
