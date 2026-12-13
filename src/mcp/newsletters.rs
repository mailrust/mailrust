// SPDX-License-Identifier: LicenseRef-mailrust-EE
//! Newsletters for the agent: lists, subscribers, issues.
//!
//! An agent can subscribe someone only the way the website form would:
//! with confirmation by email if the list requires it; the agent does not bypass
//! the subscriber's consent. The agent prepares an issue as a draft; sending it to the
//! whole list is done by a person from their own screen.

use serde_json::{Value, json};

use super::Caller;
use super::tools::{Done, Outcome, Tool, number, text};
use crate::api::AppState;
use crate::store::agents::MailingsLevel;
use crate::store::mailing::List;

fn iso(at: Option<i64>) -> Value {
    at.and_then(|at| chrono::DateTime::from_timestamp(at, 0)).map(|at| json!(at.to_rfc3339())).unwrap_or(Value::Null)
}

fn list_arg() -> Value {
    json!({ "type": "string", "description": "List id or key from mailings_lists" })
}

pub fn tools() -> Vec<Tool> {
    vec![
        Tool {
            name: "mailings_lists",
            title: "Newsletter lists",
            description: "The person's newsletter lists: id, key, name, how many are subscribed, pending, unsubscribed, and whether joining needs email confirmation.",
            input: || json!({ "type": "object", "additionalProperties": false }),
            allowed: |rights| rights.mailings >= MailingsLevel::Read,
            reads: true,
            destroys: false,
        },
        Tool {
            name: "mailings_subscribers",
            title: "Subscribers",
            description: "Subscribers of a list: address, name, status, tags, fields; optionally only one status (active, pending, left, bounced) or matching a word.",
            input: || {
                json!({
                    "type": "object",
                    "properties": {
                        "list": list_arg(),
                        "status": { "type": "string", "description": "active, pending, left, bounced; empty — all" },
                        "query": { "type": "string", "description": "Only subscribers whose address or name contains this" },
                        "limit": { "type": "integer", "minimum": 1, "maximum": 200, "default": 50, "description": "How many to return" }
                    },
                    "required": ["list"],
                    "additionalProperties": false
                })
            },
            allowed: |rights| rights.mailings >= MailingsLevel::Read,
            reads: true,
            destroys: false,
        },
        Tool {
            name: "mailings_issues",
            title: "Newsletter issues",
            description: "Issues of a list with their numbers: sent, opened, clicked, unsubscribed, bounced.",
            input: || json!({ "type": "object", "properties": { "list": list_arg() }, "required": ["list"], "additionalProperties": false }),
            allowed: |rights| rights.mailings >= MailingsLevel::Read,
            reads: true,
            destroys: false,
        },
        Tool {
            name: "mailings_subscribe",
            title: "Subscribe a person",
            description: "Subscribe an address to a list the way the list's own form would: if the list needs confirmation, the person gets a confirmation email first.",
            input: || {
                json!({
                    "type": "object",
                    "properties": {
                        "list": list_arg(),
                        "email": { "type": "string", "description": "The address to subscribe" },
                        "name": { "type": "string", "description": "The person's name, used as {{name}} in emails" },
                        "tags": { "type": "array", "items": { "type": "string" }, "description": "Tags that later decide who gets an issue" }
                    },
                    "required": ["list", "email"],
                    "additionalProperties": false
                })
            },
            allowed: |rights| rights.mailings >= MailingsLevel::Subscribers,
            reads: false,
            destroys: false,
        },
        Tool {
            name: "mailings_unsubscribe",
            title: "Unsubscribe a person",
            description: "Unsubscribe an address from a list.",
            input: || json!({ "type": "object", "properties": { "list": list_arg(), "email": { "type": "string", "description": "The address to unsubscribe" } }, "required": ["list", "email"], "additionalProperties": false }),
            allowed: |rights| rights.mailings >= MailingsLevel::Subscribers,
            reads: false,
            destroys: false,
        },
        Tool {
            name: "mailings_issue_draft",
            title: "Prepare an issue",
            description: "Prepare a newsletter issue as a draft from blocks — heading, text (blank lines between paragraphs, **bold**, [words](https://link)), button, image, \
card (an article or product: image, title, text, link), columns (two texts side by side), quote (words and whose), social (a line per place: name and address), divider. \
The person reviews and sends it from mailrust; nothing is sent now.",
            input: || {
                json!({
                    "type": "object",
                    "properties": {
                        "list": list_arg(),
                        "subject": { "type": "string", "description": "The issue's subject" },
                        "preheader": { "type": "string", "description": "The line mail apps show after the subject" },
                        "blocks": {
                            "type": "array", "maxItems": 60, "description": "The email from top to bottom, up to 60 blocks",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "kind": { "type": "string", "enum": ["heading", "text", "button", "image", "card", "columns", "quote", "social", "divider"], "description": "What the block is" },
                                    "text": { "type": "string", "description": "Heading or paragraph text, the button label, a card's or a quote's words, or the social lines" },
                                    "url": { "type": "string", "description": "For a button: where it leads; for an image or a card: the image address" },
                                    "alt": { "type": "string", "description": "For an image: what it shows" },
                                    "link": { "type": "string", "description": "For an image or a card: where a click leads (optional)" },
                                    "title": { "type": "string", "description": "For a card: its title" },
                                    "by": { "type": "string", "description": "For a quote: whose words (optional)" },
                                    "left": { "type": "string", "description": "For columns: the left text" },
                                    "right": { "type": "string", "description": "For columns: the right text" }
                                },
                                "required": ["kind"]
                            }
                        }
                    },
                    "required": ["list", "subject", "blocks"],
                    "additionalProperties": false
                })
            },
            allowed: |rights| rights.mailings >= MailingsLevel::Issues,
            reads: false,
            destroys: false,
        },
    ]
}

pub async fn call(state: &AppState, caller: &Caller, name: &str, args: &Value) -> Outcome {
    match name {
        "mailings_lists" => lists(state, caller),
        "mailings_subscribers" => subscribers(state, caller, args),
        "mailings_issues" => issues(state, caller, args),
        "mailings_subscribe" => subscribe(state, caller, args),
        "mailings_unsubscribe" => unsubscribe(state, caller, args),
        "mailings_issue_draft" => draft(state, caller, args),
        _ => Err(format!("unknown tool: {name}")),
    }
}

/// A list of the person's, by number or key.
fn list_named(state: &AppState, caller: &Caller, args: &Value) -> Result<List, String> {
    let named = match args.get("list") {
        Some(Value::Number(n)) => n.to_string(),
        _ => text(args, "list"),
    };
    let lists = state.store.lists_of(caller.user.id).map_err(|e| e.to_string())?;
    lists.into_iter().find(|list| list.key == named || list.id.to_string() == named).ok_or_else(|| format!("no list \"{named}\"; see mailings_lists"))
}

fn lists(state: &AppState, caller: &Caller) -> Outcome {
    let lists = state.store.lists_of(caller.user.id).map_err(|e| e.to_string())?;
    let listed: Vec<Value> = lists
        .iter()
        .map(|list| {
            let stats = state.store.list_stats(list.id).unwrap_or_default();
            json!({
                "id": list.id, "key": list.key, "name": list.name, "confirm": list.confirm,
                "active": stats.active, "pending": stats.pending, "unsubscribed": stats.unsubscribed,
                "bounced": stats.bounced, "joined_30d": stats.joined, "left_30d": stats.left,
            })
        })
        .collect();
    Ok(Done::data(json!({ "lists": listed })))
}

fn subscribers(state: &AppState, caller: &Caller, args: &Value) -> Outcome {
    let list = list_named(state, caller, args)?;
    let limit = number(args, "limit").unwrap_or(50).clamp(1, 200);
    let found = state.store.list_subscribers(list.id, &text(args, "status"), &text(args, "query"), "", limit, 0).map_err(|e| e.to_string())?;
    let listed: Vec<Value> = found
        .iter()
        .map(|s| {
            json!({
                "email": s.email, "name": s.name, "status": s.status, "source": s.source,
                "tags": s.tags.split_whitespace().collect::<Vec<_>>(),
                "fields": serde_json::from_str::<Value>(&s.fields).unwrap_or(Value::Null),
                "joined": iso(Some(s.created_at)), "confirmed": iso(s.confirmed_at), "left": iso(s.left_at),
            })
        })
        .collect();
    Ok(Done::data(json!({ "list": list.key, "subscribers": listed })))
}

fn issues(state: &AppState, caller: &Caller, args: &Value) -> Outcome {
    let list = list_named(state, caller, args)?;
    let found = state.store.issues_of(list.id).map_err(|e| e.to_string())?;
    let listed: Vec<Value> = found
        .iter()
        .map(|(issue, stats)| {
            json!({
                "id": issue.id, "subject": issue.subject, "status": issue.status, "series_step": issue.step,
                "created": iso(Some(issue.created_at)), "started": iso(issue.started_at), "finished": iso(issue.finished_at),
                "sent": stats.sent, "opened": stats.opened, "clicked": stats.clicked, "unsubscribed": stats.left,
                "bounced": stats.bounced, "complained": stats.complained, "failed": stats.failed,
            })
        })
        .collect();
    Ok(Done::data(json!({ "list": list.key, "issues": listed })))
}

fn subscribe(state: &AppState, caller: &Caller, args: &Value) -> Outcome {
    use crate::store::mailing::{Joined, NewSubscriber};
    let list = list_named(state, caller, args)?;
    let tags: Vec<String> = args
        .get("tags")
        .and_then(Value::as_array)
        .map(|tags| tags.iter().filter_map(Value::as_str).map(|t| t.trim().to_lowercase()).filter(|t| !t.is_empty()).take(20).collect())
        .unwrap_or_default();
    let new = NewSubscriber { email: text(args, "email"), name: text(args, "name").chars().take(200).collect(), tags, ..Default::default() };
    if crate::store::mailing::clean_email(&new.email).is_none() {
        return Err("email is not an address".into());
    }
    let status = match crate::mailing::subscribe_as(&state.store, &list, &new, "agent").map_err(|e| e.to_string())? {
        Joined::New(s) | Joined::Back(s) => {
            if s.status == "pending" { "pending_confirmation" } else { "active" }
        }
        Joined::Pending(_) => "pending_confirmation",
        Joined::Active => "already_active",
        Joined::Stopped => "stopped",
    };
    crate::audit::note(&state.store, Some(&caller.user), "agent_mailings", &list.name, &format!("{} · + {}", caller.agent.name, new.email));
    Ok(Done::data(json!({ "list": list.key, "email": new.email, "status": status })))
}

fn unsubscribe(state: &AppState, caller: &Caller, args: &Value) -> Outcome {
    let list = list_named(state, caller, args)?;
    let email = text(args, "email");
    let status = match state.store.subscriber_in(list.id, &email).map_err(|e| e.to_string())? {
        Some(s) if matches!(s.status.as_str(), "active" | "pending") => {
            state.store.retire_subscriber(s.id).map_err(|e| e.to_string())?;
            crate::mailing::tell_hooks(&state.store, s.id, "subscriber.unsubscribed");
            "unsubscribed"
        }
        Some(_) => "already_gone",
        None => "not_on_list",
    };
    crate::audit::note(&state.store, Some(&caller.user), "agent_mailings", &list.name, &format!("{} · − {email}", caller.agent.name));
    Ok(Done::data(json!({ "list": list.key, "email": email, "status": status })))
}

fn draft(state: &AppState, caller: &Caller, args: &Value) -> Outcome {
    use crate::store::mailing::IssueEdit;
    let list = list_named(state, caller, args)?;
    let subject = text(args, "subject");
    if subject.is_empty() {
        return Err("subject is required".into());
    }
    let raw = args.get("blocks").cloned().unwrap_or_else(|| json!([]));
    let blocks = crate::api::mailing::clean_blocks(&raw.to_string());
    if blocks.is_empty() {
        return Err("blocks are required: at least one heading or text".into());
    }
    let id = state.store.create_issue(list.id).map_err(|e| e.to_string())?;
    let edit = IssueEdit {
        subject: subject.chars().take(300).collect(),
        preheader: text(args, "preheader").chars().take(300).collect(),
        blocks: serde_json::to_string(&blocks).unwrap_or_else(|_| "[]".into()),
        mode: "blocks".into(),
        segment: "{}".into(),
        per_hour: 300,
        track_opens: true,
        track_clicks: true,
        ..Default::default()
    };
    state.store.save_issue(id, &edit).map_err(|e| e.to_string())?;
    crate::audit::note(&state.store, Some(&caller.user), "agent_mailings", &list.name, &format!("{} · {subject}", caller.agent.name));
    Ok(Done::data(json!({
        "status": "draft_saved",
        "issue": id,
        "list": list.key,
        "message": "The issue is a draft: the person reviews and sends it from mailrust.",
        "link": format!("{}/mailings/issue?id={id}", crate::site::base()),
    })))
}
