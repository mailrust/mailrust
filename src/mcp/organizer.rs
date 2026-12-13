// SPDX-License-Identifier: LicenseRef-mailrust-EE
//! Contacts, calendar and tasks for the agent.

use serde_json::{Value, json};

use super::Caller;
use super::tools::{Done, Outcome, Tool, flag, number, text};
use crate::api::AppState;
use crate::store::agents::Plain;

const PAGE: i64 = 25;
const PAGE_MAX: i64 = 100;

fn iso(at: i64) -> String {
    chrono::DateTime::from_timestamp(at, 0).map(|moment| moment.to_rfc3339()).unwrap_or_default()
}

/// Time from ISO 8601: with a zone as is, without a zone as UTC; a bare date means
/// its noon (a task "by Friday" needs no hour, and midnight UTC in another
/// zone would land on the previous day).
fn moment(raw: &str) -> Option<i64> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    if let Ok(at) = chrono::DateTime::parse_from_rfc3339(raw) {
        return Some(at.timestamp());
    }
    for format in ["%Y-%m-%dT%H:%M:%S", "%Y-%m-%dT%H:%M", "%Y-%m-%d %H:%M"] {
        if let Ok(at) = chrono::NaiveDateTime::parse_from_str(raw, format) {
            return Some(at.and_utc().timestamp());
        }
    }
    chrono::NaiveDate::parse_from_str(raw, "%Y-%m-%d").ok().and_then(|day| day.and_hms_opt(12, 0, 0)).map(|at| at.and_utc().timestamp())
}

pub fn tools() -> Vec<Tool> {
    vec![
        Tool {
            name: "contacts_search",
            title: "Search contacts",
            description: "Find people in the address book by name, address or company. Without a query, the people written to most often.",
            input: || {
                json!({
                    "type": "object",
                    "properties": {
                        "query": { "type": "string", "description": "A part of the name, the address or the company" },
                        "limit": { "type": "integer", "minimum": 1, "maximum": PAGE_MAX, "default": PAGE, "description": "How many to return" }
                    },
                    "additionalProperties": false
                })
            },
            allowed: |rights| rights.contacts >= Plain::Read,
            reads: true,
            destroys: false,
        },
        Tool {
            name: "contacts_save",
            title: "Save a contact",
            description: "Add a person to the address book or change one: name, company and notes for an email address.",
            input: || {
                json!({
                    "type": "object",
                    "properties": {
                        "email": { "type": "string", "description": "The person's address; the contact is found or created by it" },
                        "name": { "type": "string", "description": "The person's name" },
                        "company": { "type": "string", "description": "Where they work" },
                        "notes": { "type": "string", "description": "A note about them" }
                    },
                    "required": ["email"],
                    "additionalProperties": false
                })
            },
            allowed: |rights| rights.contacts >= Plain::Write,
            reads: false,
            destroys: false,
        },
        Tool {
            name: "calendar_events",
            title: "Calendar events",
            description: "Events between two moments (ISO 8601). By default, the next 14 days.",
            input: || {
                json!({
                    "type": "object",
                    "properties": {
                        "from": { "type": "string", "description": "ISO 8601, e.g. 2026-10-20 or 2026-10-20T09:00:00+03:00" },
                        "to": { "type": "string", "description": "ISO 8601, the end of the period" }
                    },
                    "additionalProperties": false
                })
            },
            allowed: |rights| rights.calendar >= Plain::Read,
            reads: true,
            destroys: false,
        },
        Tool {
            name: "calendar_add",
            title: "Add an event",
            description: "Put an event in the person's own calendar. No one is invited: to invite people, write to them with mail_send.",
            input: || {
                json!({
                    "type": "object",
                    "properties": {
                        "title": { "type": "string", "description": "What the event is" },
                        "start": { "type": "string", "description": "ISO 8601 with time zone, e.g. 2026-10-20T15:00:00+03:00" },
                        "minutes": { "type": "integer", "minimum": 5, "maximum": 1440, "default": 30, "description": "How long it lasts" },
                        "location": { "type": "string", "description": "Where: an address or a call link" }
                    },
                    "required": ["title", "start"],
                    "additionalProperties": false
                })
            },
            allowed: |rights| rights.calendar >= Plain::Write,
            reads: false,
            destroys: false,
        },
        Tool {
            name: "tasks_list",
            title: "Tasks",
            description: "The person's tasks: open by default, or done. Each with its due time and the email it came from, if any.",
            input: || {
                json!({
                    "type": "object",
                    "properties": {
                        "done": { "type": "boolean", "default": false, "description": "true: done tasks instead of open ones" },
                        "limit": { "type": "integer", "minimum": 1, "maximum": PAGE_MAX, "default": 50, "description": "How many to return" }
                    },
                    "additionalProperties": false
                })
            },
            allowed: |rights| rights.tasks >= Plain::Read,
            reads: true,
            destroys: false,
        },
        Tool {
            name: "tasks_add",
            title: "Add a task",
            description: "Add a task, optionally due at a moment and tied to an email (message id): the task then leads back to it.",
            input: || {
                json!({
                    "type": "object",
                    "properties": {
                        "title": { "type": "string", "description": "What to do" },
                        "due": { "type": "string", "description": "ISO 8601 date or moment" },
                        "notes": { "type": "string", "description": "Details for the task" },
                        "message": { "type": "integer", "description": "Message id the task comes from" }
                    },
                    "required": ["title"],
                    "additionalProperties": false
                })
            },
            allowed: |rights| rights.tasks >= Plain::Write,
            reads: false,
            destroys: false,
        },
        Tool {
            name: "tasks_update",
            title: "Change a task",
            description: "Mark a task done or not done, or change its title, due time or notes.",
            input: || {
                json!({
                    "type": "object",
                    "properties": {
                        "id": { "type": "integer", "description": "Task id from tasks_list" },
                        "done": { "type": "boolean", "description": "Mark it done or open again" },
                        "title": { "type": "string", "description": "A new title" },
                        "due": { "type": "string", "description": "ISO 8601; empty string removes the due time" },
                        "notes": { "type": "string", "description": "New details for the task" }
                    },
                    "required": ["id"],
                    "additionalProperties": false
                })
            },
            allowed: |rights| rights.tasks >= Plain::Write,
            reads: false,
            destroys: false,
        },
    ]
}

pub async fn call(state: &AppState, caller: &Caller, name: &str, args: &Value) -> Outcome {
    match name {
        "contacts_search" => contacts(state, caller, args),
        "contacts_save" => save_contact(state, caller, args),
        "calendar_events" => events(state, caller, args),
        "calendar_add" => add_event(state, caller, args),
        "tasks_list" => tasks(state, caller, args),
        "tasks_add" => add_task(state, caller, args),
        "tasks_update" => update_task(state, caller, args),
        _ => Err(format!("unknown tool: {name}")),
    }
}

fn contacts(state: &AppState, caller: &Caller, args: &Value) -> Outcome {
    use crate::store::contacts::{BookQuery, Order};
    let words = text(args, "query");
    let query = BookQuery { order: if words.is_empty() { Order::Often } else { Order::Name }, words, ..Default::default() };
    let limit = number(args, "limit").unwrap_or(PAGE).clamp(1, PAGE_MAX);
    let people = state.store.list_people(caller.user.id, &query, limit, 0).map_err(|e| e.to_string())?;
    let listed: Vec<Value> = people
        .iter()
        .map(|p| {
            json!({
                "email": p.email, "name": p.name, "company": p.company, "notes": p.notes,
                "written_to": p.sent, "received_from": p.received,
                "last_seen": p.last_seen_at.map(iso),
            })
        })
        .collect();
    Ok(Done::data(json!({ "contacts": listed })))
}

fn save_contact(state: &AppState, caller: &Caller, args: &Value) -> Outcome {
    use crate::store::contacts::BookQuery;
    let email = text(args, "email").to_lowercase();
    // The address exists: edit its record instead of creating a second one.
    let known = state
        .store
        .list_people(caller.user.id, &BookQuery { words: email.clone(), ..Default::default() }, 50, 0)
        .unwrap_or_default()
        .into_iter()
        .find(|p| p.email.eq_ignore_ascii_case(&email));
    let keep = |field: &str, before: Option<&str>| {
        if args.get(field).is_some() { text(args, field) } else { before.unwrap_or_default().to_string() }
    };
    let name = keep("name", known.as_ref().map(|p| p.name.as_str()));
    let company = keep("company", known.as_ref().map(|p| p.company.as_str()));
    let notes = keep("notes", known.as_ref().map(|p| p.notes.as_str()));
    let id = state.store.save_person(caller.user.id, known.as_ref().map(|p| p.id), &email, &name, &company, &notes).map_err(|e| crate::api::explain(&e))?;
    crate::audit::note(&state.store, Some(&caller.user), "agent_organizer", &email, &caller.agent.name);
    Ok(Done::data(json!({ "saved": id, "email": email, "updated": known.is_some() })))
}

fn events(state: &AppState, caller: &Caller, args: &Value) -> Outcome {
    let now = chrono::Utc::now().timestamp();
    let from = moment(&text(args, "from")).unwrap_or(now);
    let to = moment(&text(args, "to")).unwrap_or(from + 14 * 86_400);
    if to <= from || to - from > 366 * 86_400 {
        return Err("give from before to, at most a year apart".into());
    }
    let list = state.store.events_between(caller.user.id, from, to).map_err(|e| e.to_string())?;
    let events: Vec<Value> = list
        .iter()
        .map(|e| {
            json!({
                "id": e.id, "title": e.summary, "start": iso(e.starts_at), "end": e.ends_at.map(iso),
                "location": e.location, "organizer": e.organizer, "answer": e.answer, "cancelled": e.cancelled,
                "repeats": !e.rrule.is_empty(),
            })
        })
        .collect();
    Ok(Done::data(json!({ "from": iso(from), "to": iso(to), "events": events })))
}

fn add_event(state: &AppState, caller: &Caller, args: &Value) -> Outcome {
    let title = text(args, "title");
    if title.is_empty() {
        return Err("title is required".into());
    }
    let start = moment(&text(args, "start")).ok_or("start must be ISO 8601, e.g. 2026-10-20T15:00:00+03:00")?;
    let minutes = number(args, "minutes").unwrap_or(30).clamp(5, 1440);
    let organizer = super::mail::boxes_of(state, caller).ok().and_then(|boxes| boxes.into_iter().next()).map(|a| a.email).unwrap_or_default();
    let uid = format!("{}@mailrust", uuid::Uuid::new_v4());
    let invite = crate::ics::Invite {
        summary: title.clone(),
        location: text(args, "location"),
        organizer,
        starts_at: Some(start),
        ends_at: Some(start + minutes * 60),
        method: "REQUEST".into(),
        uid: uid.clone(),
        ..Default::default()
    };
    state.store.upsert_event(caller.user.id, None, &invite).map_err(|e| e.to_string())?;
    state.store.set_event_answer(caller.user.id, &uid, "yes").ok();
    let id = state.store.event_id_by_uid(caller.user.id, &uid).ok().flatten();
    crate::audit::note(&state.store, Some(&caller.user), "agent_organizer", &title, &caller.agent.name);
    Ok(Done::data(json!({ "added": id, "title": title, "start": iso(start), "end": iso(start + minutes * 60) })))
}

fn task_json(task: &crate::store::tasks::Task) -> Value {
    json!({
        "id": task.id, "title": task.title, "notes": task.notes,
        "due": task.due_at.map(iso), "done": task.done_at.is_some(), "done_at": task.done_at.map(iso),
        "from_email": task.message_id, "subject": task.subject, "sender": task.sender,
    })
}

fn tasks(state: &AppState, caller: &Caller, args: &Value) -> Outcome {
    let limit = number(args, "limit").unwrap_or(50).clamp(1, PAGE_MAX);
    let list = state.store.tasks(caller.user.id, flag(args, "done", false), limit).map_err(|e| e.to_string())?;
    Ok(Done::data(json!({ "tasks": list.iter().map(task_json).collect::<Vec<_>>() })))
}

fn add_task(state: &AppState, caller: &Caller, args: &Value) -> Outcome {
    let title = text(args, "title");
    if title.is_empty() {
        return Err("title is required".into());
    }
    let due = match text(args, "due").as_str() {
        "" => None,
        raw => Some(moment(raw).ok_or("due must be ISO 8601")?),
    };
    // Only an email the agent can see.
    let source = match number(args, "message") {
        Some(id) => {
            super::mail::message_visible(state, caller, id)?;
            state.store.task_source(caller.user.id, id).map_err(|e| e.to_string())?
        }
        None => None,
    };
    let id = state.store.add_task(caller.user.id, &title, due, source.as_ref()).map_err(|e| crate::api::explain(&e))?;
    let notes = text(args, "notes");
    if !notes.is_empty() {
        state.store.edit_task(caller.user.id, id, &title, &notes, due).ok();
    }
    crate::audit::note(&state.store, Some(&caller.user), "agent_organizer", &title, &caller.agent.name);
    let task = state.store.task(caller.user.id, id).ok().flatten();
    Ok(Done::data(json!({ "added": task.as_ref().map(task_json) })))
}

fn update_task(state: &AppState, caller: &Caller, args: &Value) -> Outcome {
    let id = number(args, "id").ok_or("id is required")?;
    let task = state.store.task(caller.user.id, id).map_err(|e| e.to_string())?.ok_or_else(|| format!("no task {id}"))?;
    if args.get("title").is_some() || args.get("due").is_some() || args.get("notes").is_some() {
        let title = if args.get("title").is_some() { text(args, "title") } else { task.title.clone() };
        let notes = if args.get("notes").is_some() { text(args, "notes") } else { task.notes.clone() };
        let due = if args.get("due").is_some() {
            match text(args, "due").as_str() {
                "" => None,
                raw => Some(moment(raw).ok_or("due must be ISO 8601")?),
            }
        } else {
            task.due_at
        };
        if title.is_empty() {
            return Err("title cannot be empty".into());
        }
        state.store.edit_task(caller.user.id, id, &title, &notes, due).map_err(|e| e.to_string())?;
    }
    if let Some(done) = args.get("done").and_then(Value::as_bool) {
        state.store.set_task_done(caller.user.id, id, done).map_err(|e| e.to_string())?;
        // A sequence step's task is done: the sequence moves on, as from the button.
        if done {
            if let Some(prospect) = task.prospect_id {
                crate::outreach::step_done(&state.store, prospect, false).ok();
            }
        }
    }
    crate::audit::note(&state.store, Some(&caller.user), "agent_organizer", &task.title, &caller.agent.name);
    let task = state.store.task(caller.user.id, id).ok().flatten();
    Ok(Done::data(json!({ "task": task.as_ref().map(task_json) })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn time_reads_the_way_models_write_it() {
        assert_eq!(moment("2026-10-20T15:00:00+03:00"), Some(1_792_497_600));
        assert_eq!(moment("2026-10-20T12:00:00Z"), Some(1_792_497_600));
        assert_eq!(moment("2026-10-20 12:00"), Some(1_792_497_600));
        assert_eq!(moment("2026-10-20"), Some(1_792_497_600), "a bare date means its noon");
        assert_eq!(moment("tomorrow"), None);
        assert_eq!(moment(""), None);
    }
}
