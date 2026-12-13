// SPDX-License-Identifier: LicenseRef-mailrust-EE
//! Mail for the agent: mailboxes, search, an email, a thread.
//!
//! The agent sees only the mailboxes it was allowed into (`Rights::boxes`), and
//! only what the person sees: both search and reading use the same
//! queries as the person, with the same access condition.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::Caller;
use super::tools::{Done, Outcome, Tool, flag, number, text};
use crate::api::AppState;
use crate::store::agents::MailLevel;
use crate::store::messages::{ListQuery, Scope, SearchQuery};
use crate::store::models::{Flags, FolderRole};
use crate::store::users::Account;

/// How many emails we return at once and how many characters of text, by default and
/// at most: a model cannot cope with a megabyte email, and room in its
/// memory is expensive.
const PAGE: i64 = 20;
const PAGE_MAX: i64 = 50;
const TEXT: usize = 20_000;
const TEXT_MAX: usize = 100_000;
const THREAD_TEXT: usize = 4_000;
const THREAD_MAX: usize = 30;

pub fn tools() -> Vec<Tool> {
    vec![
        Tool {
            name: "mail_boxes",
            title: "Mailboxes",
            description: "List the mailboxes this agent may use: id, address, name, the person's access, and folders.",
            input: || json!({ "type": "object", "additionalProperties": false }),
            allowed: |rights| rights.mail >= MailLevel::Read,
            reads: true,
            destroys: false,
        },
        Tool {
            name: "mail_search",
            title: "Search mail",
            description: "Search messages, newest first. `query` takes words and Gmail-like operators: from:, to:, cc:, subject:, \
has:attachment, is:unread, is:read, is:flagged, newer_than:7d, older_than:1m, after:2026-01-31, before:2026-02-28, in:sent. \
Without a query it lists the latest messages. Returns ids for mail_read and mail_thread.",
            input: || {
                json!({
                    "type": "object",
                    "properties": {
                        "query": { "type": "string", "description": "Words and operators, e.g. \"invoice from:olga newer_than:30d\"" },
                        "box": { "type": "string", "description": "Only this mailbox: its address or id (see mail_boxes)" },
                        "folder": { "type": "string", "enum": ["all", "inbox", "sent", "archive", "drafts", "spam", "trash", "flagged", "anywhere"],
                                    "description": "Where to look; all = everything except spam, trash and drafts (default)" },
                        "unread": { "type": "boolean", "description": "Only unread messages" },
                        "limit": { "type": "integer", "minimum": 1, "maximum": PAGE_MAX, "default": PAGE, "description": "How many to return" },
                        "offset": { "type": "integer", "minimum": 0, "default": 0, "description": "Skip this many, to page through results" }
                    },
                    "additionalProperties": false
                })
            },
            allowed: |rights| rights.mail >= MailLevel::Read,
            reads: true,
            destroys: false,
        },
        Tool {
            name: "mail_read",
            title: "Read a message",
            description: "Open one message by id: sender, recipients, date, subject, plain text and the list of attachments. \
Reading does not mark it as read unless mark_read is true (needs the organize right).",
            input: || {
                json!({
                    "type": "object",
                    "properties": {
                        "id": { "type": "integer", "description": "Message id from mail_search" },
                        "mark_read": { "type": "boolean", "default": false, "description": "Also mark it as read; needs the organize right" },
                        "max_chars": { "type": "integer", "minimum": 200, "maximum": TEXT_MAX, "default": TEXT, "description": "Cut the text at this many characters" }
                    },
                    "required": ["id"],
                    "additionalProperties": false
                })
            },
            allowed: |rights| rights.mail >= MailLevel::Read,
            reads: true,
            destroys: false,
        },
        Tool {
            name: "mail_update",
            title: "Organize messages",
            description: "Archive, trash, mark spam or not spam, return to the inbox, mark read or unread, flag or unflag, add or remove a label, or move to a folder. Several message ids at once; for move, all must be in one mailbox.",
            input: || {
                json!({
                    "type": "object",
                    "properties": {
                        "ids": { "type": "array", "items": { "type": "integer" }, "minItems": 1, "maxItems": 500, "description": "Message ids from mail_search" },
                        "action": { "type": "string", "enum": ["archive", "trash", "spam", "not_spam", "inbox", "read", "unread", "flag", "unflag", "label", "unlabel", "move"], "description": "What to do with the messages" },
                        "label": { "type": "string", "description": "Label name, for label and unlabel" },
                        "folder": { "type": "string", "description": "Folder name or role (archive, inbox…), for move" }
                    },
                    "required": ["ids", "action"],
                    "additionalProperties": false
                })
            },
            allowed: |rights| rights.mail >= MailLevel::Organize,
            reads: false,
            destroys: false,
        },
        Tool {
            name: "mail_draft",
            title: "Write a draft",
            description: "Save an email as a draft in the mailbox: the person finds it in Drafts and sends it themselves. To reply, pass reply_to with the message id: recipient, subject and threading are filled in. The mailbox signature is added unless signature is false.",
            input: || outgoing_schema("Saved as a draft; nothing is sent."),
            allowed: |rights| rights.mail >= MailLevel::Draft,
            reads: false,
            destroys: false,
        },
        Tool {
            name: "mail_send",
            title: "Send an email",
            description: "Send an email. Unless this agent may send on its own, the email waits for the person's approval in mailrust (the result says so) — tell the person. Counts against the agent's daily limit. To reply, pass reply_to with the message id.",
            input: || outgoing_schema("Sent, or queued for the person's approval."),
            allowed: |rights| rights.mail >= MailLevel::Send,
            reads: false,
            destroys: true,
        },
        Tool {
            name: "mail_thread",
            title: "Read a conversation",
            description: "The whole conversation a message belongs to, oldest first, each message without the quoted text of earlier ones.",
            input: || {
                json!({
                    "type": "object",
                    "properties": {
                        "id": { "type": "integer", "description": "Any message id of the conversation" },
                        "max_chars": { "type": "integer", "minimum": 200, "maximum": TEXT_MAX, "default": THREAD_TEXT, "description": "Per message" }
                    },
                    "required": ["id"],
                    "additionalProperties": false
                })
            },
            allowed: |rights| rights.mail >= MailLevel::Read,
            reads: true,
            destroys: false,
        },
    ]
}

pub async fn call(state: &AppState, caller: &Caller, name: &str, args: &Value) -> Outcome {
    match name {
        "mail_boxes" => boxes(state, caller),
        "mail_search" => search(state, caller, args),
        "mail_read" => read(state, caller, args).await,
        "mail_thread" => thread(state, caller, args).await,
        "mail_update" => update(state, caller, args).await,
        "mail_draft" => draft(state, caller, args),
        "mail_send" => send(state, caller, args).await,
        _ => Err(format!("unknown tool: {name}")),
    }
}

fn outgoing_schema(about: &str) -> Value {
    json!({
        "type": "object",
        "description": about,
        "properties": {
            "box": { "type": "string", "description": "From which mailbox: address or id (see mail_boxes). When replying, the mailbox of the message." },
            "to": { "type": "string", "description": "Recipients, comma-separated. When replying, defaults to the sender of the message." },
            "cc": { "type": "string", "description": "Copy recipients, comma-separated" },
            "bcc": { "type": "string", "description": "Blind copy recipients, comma-separated" },
            "subject": { "type": "string", "description": "When replying, defaults to Re: and the subject of the message." },
            "text": { "type": "string", "description": "Plain-text body" },
            "reply_to": { "type": "integer", "description": "Id of the message this answers" },
            "signature": { "type": "boolean", "default": true, "description": "Add the mailbox signature" }
        },
        "required": ["text"],
        "additionalProperties": false
    })
}

/// The agent's email: from which mailbox, to whom, about what. It is also what waits for
/// the person's approval (`store::agents::AgentSend::payload`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Outgoing {
    pub account_id: i64,
    pub to: String,
    #[serde(default)]
    pub cc: String,
    #[serde(default)]
    pub bcc: String,
    #[serde(default)]
    pub subject: String,
    pub text: String,
    #[serde(default)]
    pub reply_id: i64,
    #[serde(default)]
    pub in_reply_to: String,
    #[serde(default)]
    pub references: String,
}

impl Outgoing {
    /// To whom and about what, in one line for the list.
    pub fn summary(&self) -> String {
        let subject = if self.subject.trim().is_empty() { "—" } else { self.subject.trim() };
        format!("{} · {subject}", self.to.trim())
    }

    fn form(&self) -> crate::api::compose::SendForm {
        crate::api::compose::SendForm {
            account_id: self.account_id,
            to: self.to.clone(),
            cc: self.cc.clone(),
            bcc: self.bcc.clone(),
            subject: self.subject.clone(),
            text: self.text.clone(),
            reply_id: self.reply_id,
            in_reply_to: self.in_reply_to.clone(),
            references: self.references.clone(),
            ..Default::default()
        }
    }

    /// Sends it through the same queue as an email from the editor. Returns the queue number.
    pub async fn send(&self, state: &AppState, user: &crate::store::users::User) -> anyhow::Result<i64> {
        crate::api::compose::deliver_for_agent(state, user, &self.form()).await
    }
}

/// An email from arguments: mailbox, recipients, subject, text; a reply carries the thread.
fn outgoing(state: &AppState, caller: &Caller, args: &Value) -> Result<(Outgoing, Account), String> {
    let reply_id = number(args, "reply_to").unwrap_or(0);
    let replied = if reply_id > 0 { Some(message_for(state, caller, reply_id)?) } else { None };
    let named = text(args, "box");
    let account = if !named.is_empty() {
        box_named(state, caller, &named)?
    } else if let Some((_, account)) = &replied {
        account.clone()
    } else {
        let boxes = boxes_of(state, caller)?;
        match boxes.len() {
            1 => boxes.into_iter().next().ok_or("no mailbox")?,
            0 => return Err("this agent has no mailboxes".into()),
            _ => return Err("name the mailbox to send from with box (see mail_boxes)".into()),
        }
    };
    if !state.store.may_write(caller.user.id, account.id).unwrap_or(false) {
        return Err(format!("the person can only read {}, not write from it", account.email));
    }
    let body = text(args, "text");
    if body.is_empty() {
        return Err("text is required".into());
    }
    let mut out = Outgoing { account_id: account.id, to: text(args, "to"), cc: text(args, "cc"), bcc: text(args, "bcc"), subject: text(args, "subject"), text: body, ..Default::default() };
    if let Some((message, _)) = &replied {
        out.reply_id = message.id;
        if out.to.is_empty() {
            out.to = if message.reply_to_addr.trim().is_empty() { message.from_addr.clone() } else { message.reply_to_addr.clone() };
        }
        if out.subject.is_empty() {
            let lower = message.subject.trim().to_lowercase();
            out.subject = if lower.starts_with("re:") { message.subject.trim().to_string() } else { format!("Re: {}", message.subject.trim()) };
        }
        if let Some(id) = &message.message_id {
            out.in_reply_to = id.clone();
            out.references = match &message.refs {
                Some(refs) if !refs.trim().is_empty() => format!("{} {id}", refs.trim()),
                _ => id.clone(),
            };
        }
    }
    if out.to.trim().is_empty() {
        return Err("to is required".into());
    }
    // The signature, as in an email from the editor: after the "-- " line.
    if flag(args, "signature", true) && !account.signature.trim().is_empty() {
        out.text = format!("{}\n\n-- \n{}", out.text.trim_end(), account.signature.trim());
    }
    Ok((out, account))
}

fn draft(state: &AppState, caller: &Caller, args: &Value) -> Outcome {
    let (out, account) = outgoing(state, caller, args)?;
    let draft = crate::store::drafts::Draft {
        account_id: Some(account.id),
        to: out.to.clone(),
        cc: out.cc.clone(),
        bcc: out.bcc.clone(),
        subject: out.subject.clone(),
        body: out.text.clone(),
        in_reply_to: (!out.in_reply_to.is_empty()).then(|| out.in_reply_to.clone()),
        refs: (!out.references.is_empty()).then(|| out.references.clone()),
        ..Default::default()
    };
    let id = state.store.save_draft(caller.user.id, &draft).map_err(|e| e.to_string())?;
    crate::audit::note(&state.store, Some(&caller.user), "agent_drafted", &out.summary(), &caller.agent.name);
    Ok(Done::data(json!({
        "status": "draft_saved",
        "draft": id,
        "box": account.email,
        "link": format!("{}/mail?compose=draft&id={id}", crate::site::base()),
    })))
}

/// Whether the agent may send without the person's approval: it is allowed to,
/// and the installation allows it at all (the administrator console).
pub fn sends_alone(state: &AppState, caller: &Caller) -> bool {
    !caller.agent.rights.approve && state.store.global_setting(super::DIRECT_KEY).ok().flatten().as_deref() == Some("1")
}

async fn send(state: &AppState, caller: &Caller, args: &Value) -> Outcome {
    let (out, account) = outgoing(state, caller, args)?;
    let payload = serde_json::to_string(&out).map_err(|e| e.to_string())?;
    let alone = sends_alone(state, caller);
    let Some(id) = state.store.add_agent_send(&caller.agent, "mail", Some(account.id), &out.summary(), &payload, alone).map_err(|e| e.to_string())? else {
        return Err(format!(
            "the daily limit of this agent is reached ({} emails in 24 hours); the person can raise it in mailrust → Agents",
            caller.agent.rights.daily_sends
        ));
    };
    if !alone {
        crate::audit::note(&state.store, Some(&caller.user), "agent_waiting", &out.summary(), &caller.agent.name);
        return Ok(Done::data(json!({
            "status": "waiting_for_approval",
            "id": id,
            "box": account.email,
            "message": "The email is queued: the person approves or rejects it in mailrust. It has not been sent yet.",
            "link": format!("{}/agents#waiting", crate::site::base()),
        })));
    }
    match out.send(state, &caller.user).await {
        Ok(queued) => {
            state.store.note_agent_send(id, &format!("queued {queued}")).ok();
            crate::audit::note(&state.store, Some(&caller.user), "agent_sent", &out.summary(), &caller.agent.name);
            Ok(Done::data(json!({ "status": "sent", "id": id, "queued": queued, "box": account.email })))
        }
        Err(e) => {
            // Not sent: does not count towards the day.
            state.store.fail_agent_send(id, &e.to_string()).ok();
            Err(format!("the email was not sent: {e}"))
        }
    }
}

async fn update(state: &AppState, caller: &Caller, args: &Value) -> Outcome {
    use crate::api::actions::Action;
    let ids: Vec<i64> = match args.get("ids") {
        Some(Value::Array(list)) => list.iter().filter_map(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))).collect(),
        _ => number(args, "id").into_iter().collect(),
    };
    if ids.is_empty() {
        return Err("ids is required".into());
    }
    if ids.len() > 500 {
        return Err("at most 500 messages at once".into());
    }
    let mut accounts = Vec::new();
    for id in &ids {
        let (_, account) = message_for(state, caller, *id)?;
        if !state.store.may_write(caller.user.id, account.id).unwrap_or(false) {
            return Err(format!("the person can only read {}; message {id} cannot be changed", account.email));
        }
        if !accounts.iter().any(|a: &Account| a.id == account.id) {
            accounts.push(account);
        }
    }
    let wanted = text(args, "action");
    let action = match wanted.as_str() {
        "archive" => Action::Archive,
        "trash" => Action::Trash,
        "spam" => Action::Spam,
        "not_spam" => Action::NotSpam,
        "inbox" => Action::Inbox,
        "read" => Action::Read,
        "unread" => Action::Unread,
        "flag" => Action::Flag,
        "unflag" => Action::Unflag,
        "label" | "unlabel" => {
            let name = text(args, "label").to_lowercase();
            let labels = state.store.list_labels(caller.user.id).map_err(|e| e.to_string())?;
            let label = labels.iter().find(|label| label.name.to_lowercase() == name).ok_or_else(|| {
                format!("no label \"{name}\"; existing: {}", labels.iter().map(|l| l.name.as_str()).collect::<Vec<_>>().join(", "))
            })?;
            if wanted == "label" { Action::Label(label.id) } else { Action::Unlabel(label.id) }
        }
        "move" => {
            let [account] = accounts.as_slice() else {
                return Err("for move, all messages must be in one mailbox".into());
            };
            let name = text(args, "folder").to_lowercase();
            let folders = state.store.list_folders(account.id).map_err(|e| e.to_string())?;
            let folder = folders
                .iter()
                .find(|f| f.path.to_lowercase() == name || f.role.is_some_and(|role| role.as_str() == name))
                .ok_or_else(|| format!("no folder \"{name}\" in {}; see mail_boxes", account.email))?;
            Action::MoveTo(folder.id)
        }
        other => return Err(format!("unknown action \"{other}\"")),
    };
    let (failed, _) = crate::api::actions::carry_out(state, &caller.user, &action, &ids).await;
    let done = ids.len().saturating_sub(failed);
    crate::audit::note(&state.store, Some(&caller.user), "agent_organized", &format!("{wanted} × {done}"), &caller.agent.name);
    Ok(Done::data(json!({ "action": wanted, "done": done, "failed": failed })))
}

/// The mailboxes the agent may use, out of those the person sees.
pub fn boxes_of(state: &AppState, caller: &Caller) -> Result<Vec<Account>, String> {
    let accounts = state.store.list_accounts(caller.user.id).map_err(|e| e.to_string())?;
    Ok(accounts.into_iter().filter(|account| caller.agent.rights.box_allowed(account.id)).collect())
}

/// A mailbox by address or number, out of those allowed to the agent.
fn box_named(state: &AppState, caller: &Caller, named: &str) -> Result<Account, String> {
    let named = named.trim().to_lowercase();
    boxes_of(state, caller)?
        .into_iter()
        .find(|account| account.email.to_lowercase() == named || account.id.to_string() == named)
        .ok_or_else(|| format!("no mailbox \"{named}\" for this agent; see mail_boxes"))
}

/// Folder names of the allowed mailboxes: number → (mailbox address, folder name).
fn places(state: &AppState, accounts: &[Account]) -> HashMap<i64, (String, String)> {
    let mut out = HashMap::new();
    for account in accounts {
        for folder in state.store.list_folders(account.id).unwrap_or_default() {
            let name = folder.role.map(|role| role.as_str().to_string()).unwrap_or_else(|| folder.path.clone());
            out.insert(folder.id, (account.email.clone(), name));
        }
    }
    out
}

/// The email's time in ISO 8601, UTC: easier for a model than "yesterday, 14:05".
fn iso(at: i64) -> String {
    chrono::DateTime::from_timestamp(at, 0).map(|moment| moment.to_rfc3339()).unwrap_or_default()
}

fn person(name: &str, address: &str) -> String {
    if name.trim().is_empty() { address.to_string() } else { format!("{} <{address}>", name.trim()) }
}

/// Text cut to a number of characters, saying that it was cut.
fn clipped(text: &str, max: usize) -> (String, bool) {
    if text.chars().count() <= max {
        return (text.to_string(), false);
    }
    (text.chars().take(max).collect::<String>() + "\n[… the rest is cut; ask with a larger max_chars]", true)
}

fn boxes(state: &AppState, caller: &Caller) -> Outcome {
    let accounts = boxes_of(state, caller)?;
    let listed: Vec<Value> = accounts
        .iter()
        .map(|account| {
            let folders: Vec<Value> = state
                .store
                .list_folders(account.id)
                .unwrap_or_default()
                .iter()
                .map(|folder| json!({ "name": folder.path, "role": folder.role.map(|role| role.as_str()) }))
                .collect();
            json!({
                "id": account.id,
                "address": account.email,
                "name": account.label,
                "access": state.store.access_level(caller.user.id, account.id).ok().flatten().unwrap_or_default(),
                "shared": account.user_id != caller.user.id,
                "folders": folders,
            })
        })
        .collect();
    Ok(Done::data(json!({ "boxes": listed })))
}

fn search(state: &AppState, caller: &Caller, args: &Value) -> Outcome {
    let accounts = boxes_of(state, caller)?;
    if accounts.is_empty() {
        return Ok(Done::data(json!({ "messages": [], "note": "this agent has no mailboxes" })));
    }
    let now = chrono::Utc::now().timestamp();
    let asked = crate::query::parse(&text(args, "query"), now);

    let mut list = ListQuery { scope: Scope::Everywhere, ..Default::default() };
    // A place from the argument beats a place named in words in the string.
    let folder = text(args, "folder");
    list.scope = match folder.as_str() {
        "inbox" => Scope::Inbox,
        "sent" => Scope::Role(FolderRole::Sent),
        "archive" => Scope::Role(FolderRole::Archive),
        "drafts" => Scope::Role(FolderRole::Drafts),
        "spam" => Scope::Role(FolderRole::Junk),
        "trash" => Scope::Role(FolderRole::Trash),
        "flagged" => Scope::Flagged,
        "anywhere" => Scope::Anywhere,
        "" | "all" => match asked.place {
            Some(crate::query::Place::Inbox) => Scope::Inbox,
            Some(crate::query::Place::Sent) => Scope::Role(FolderRole::Sent),
            Some(crate::query::Place::Drafts) => Scope::Role(FolderRole::Drafts),
            Some(crate::query::Place::Trash) => Scope::Role(FolderRole::Trash),
            Some(crate::query::Place::Junk) => Scope::Role(FolderRole::Junk),
            Some(crate::query::Place::Archive) => Scope::Role(FolderRole::Archive),
            Some(crate::query::Place::Anywhere) => Scope::Anywhere,
            None => Scope::Everywhere,
        },
        other => return Err(format!("unknown folder \"{other}\"; use one of: all, inbox, sent, archive, drafts, spam, trash, flagged, anywhere")),
    };
    let named = text(args, "box");
    if !named.is_empty() {
        list.account_id = Some(box_named(state, caller, &named)?.id);
    } else if !caller.agent.rights.boxes.is_empty() {
        list.only_accounts = accounts.iter().map(|account| account.id).collect();
    }
    list.unread_only = flag(args, "unread", false) || asked.read == Some(false);
    list.has_attachment = asked.has_attachment;

    let query = SearchQuery {
        words: asked.words,
        exclude: asked.exclude,
        from: asked.from,
        to: asked.to,
        cc: asked.cc,
        subject: asked.subject,
        filename: asked.filename,
        since: asked.since,
        until: asked.until,
        larger: asked.larger,
        smaller: asked.smaller,
        flagged: asked.flagged,
        read_only: asked.read == Some(true),
        muted: asked.muted,
        list,
    };
    let limit = number(args, "limit").unwrap_or(PAGE).clamp(1, PAGE_MAX);
    let offset = number(args, "offset").unwrap_or(0).max(0);
    let found = state.store.search_advanced(caller.user.id, &query, limit, offset).map_err(|e| e.to_string())?;
    let total = state.store.search_count(caller.user.id, &query).unwrap_or(found.len() as i64);
    let places = places(state, &accounts);

    let messages: Vec<Value> = found
        .iter()
        .map(|m| {
            let (address, folder) = places.get(&m.folder_id).cloned().unwrap_or_default();
            json!({
                "id": m.id,
                "box": address,
                "folder": folder,
                "date": iso(m.received_at),
                "from": person(&m.from_name, &m.from_addr),
                "subject": m.subject,
                "snippet": m.preview.chars().take(200).collect::<String>(),
                "unread": m.flags.0 & Flags::SEEN == 0,
                "flagged": m.flags.0 & Flags::FLAGGED != 0,
                "attachments": m.has_attachments,
                "thread": m.thread_id,
            })
        })
        .collect();
    let more = offset + (messages.len() as i64) < total;
    Ok(Done::data(json!({ "total": total, "offset": offset, "more": more, "messages": messages })))
}

/// Whether the agent can see an email, without its content.
pub fn message_visible(state: &AppState, caller: &Caller, id: i64) -> Result<(), String> {
    message_for(state, caller, id).map(|_| ())
}

/// The email, if the agent may see it: the person sees it and the mailbox is allowed.
fn message_for(state: &AppState, caller: &Caller, id: i64) -> Result<(crate::store::models::MessageFull, Account), String> {
    let missing = || format!("no message {id} for this agent");
    let message = state.store.get_message(caller.user.id, id).map_err(|e| e.to_string())?.ok_or_else(missing)?;
    let account = boxes_of(state, caller)?.into_iter().find(|account| account.id == message.account_id).ok_or_else(missing)?;
    Ok((message, account))
}

async fn read(state: &AppState, caller: &Caller, args: &Value) -> Outcome {
    let id = number(args, "id").ok_or("id is required")?;
    let (message, account) = message_for(state, caller, id)?;
    let raw = state.raw_message(&account, &message).await.map_err(|e| format!("the message could not be loaded from the mail server: {e}"))?;
    let max = number(args, "max_chars").map(|n| n.clamp(200, TEXT_MAX as i64) as usize).unwrap_or(TEXT);
    let (body, cut) = clipped(&crate::mailview::plain_text(&raw), max);
    let files: Vec<Value> = crate::mailview::listed_files(&raw)
        .iter()
        .map(|file| json!({ "index": file.index, "name": file.name, "type": file.mime, "size": file.size }))
        .collect();
    let folder = places(state, std::slice::from_ref(&account)).get(&message.folder_id).map(|(_, name)| name.clone()).unwrap_or_default();

    let mut marked = false;
    if flag(args, "mark_read", false) && message.flags.0 & Flags::SEEN == 0 {
        if caller.agent.rights.mail >= MailLevel::Organize && state.store.may_write(caller.user.id, account.id).unwrap_or(false) {
            crate::api::actions::carry_out(state, &caller.user, &crate::api::actions::Action::Read, &[id]).await;
            marked = true;
        }
    }

    Ok(Done::data(json!({
        "id": message.id,
        "box": account.email,
        "folder": folder,
        "date": iso(message.received_at),
        "from": person(&message.from_name, &message.from_addr),
        "reply_to": message.reply_to_addr,
        "to": message.to_addrs,
        "cc": message.cc_addrs,
        "subject": message.subject,
        "text": body,
        "text_cut": cut,
        "attachments": files,
        "thread": message.thread_id,
        "unread": message.flags.0 & Flags::SEEN == 0 && !marked,
        "flagged": message.flags.0 & Flags::FLAGGED != 0,
    })))
}

async fn thread(state: &AppState, caller: &Caller, args: &Value) -> Outcome {
    let id = number(args, "id").ok_or("id is required")?;
    let (first, _) = message_for(state, caller, id)?;
    let max = number(args, "max_chars").map(|n| n.clamp(200, TEXT_MAX as i64) as usize).unwrap_or(THREAD_TEXT);
    let ids: Vec<i64> = match first.thread_id {
        Some(thread_id) => {
            let mut ids: Vec<i64> = state.store.thread_messages(caller.user.id, thread_id, -1).map_err(|e| e.to_string())?.iter().map(|m| m.id).collect();
            if !ids.contains(&id) {
                ids.push(id);
            }
            ids
        }
        None => vec![id],
    };
    let skipped = ids.len().saturating_sub(THREAD_MAX);
    let mut messages = Vec::new();
    // The freshest matter more: in a long thread the old ones are dropped.
    for message_id in ids.into_iter().skip(skipped) {
        let Ok((message, account)) = message_for(state, caller, message_id) else { continue };
        let Ok(raw) = state.raw_message(&account, &message).await else { continue };
        let (own, cut) = clipped(&crate::bounce::own_text(&crate::mailview::plain_text(&raw)), max);
        messages.push(json!({
            "id": message.id,
            "box": account.email,
            "date": iso(message.received_at),
            "from": person(&message.from_name, &message.from_addr),
            "to": message.to_addrs,
            "cc": message.cc_addrs,
            "subject": message.subject,
            "text": own,
            "text_cut": cut,
        }));
    }
    messages.sort_by(|a, b| a["date"].as_str().cmp(&b["date"].as_str()));
    Ok(Done::data(json!({ "thread": first.thread_id, "skipped_older": skipped, "messages": messages })))
}
