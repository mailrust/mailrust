// SPDX-License-Identifier: LicenseRef-mailrust-EE
//! Outreach for the agent: campaigns, prospects, their states, the sequence, launch.
//!
//! Campaigns are those the person sees: their own and shared (`store::outreach::Seen`).
//! Team rights apply to the agent too: someone allowed to view
//! only views; sequence emails, launch and pause belong to the owner.

use serde_json::{Value, json};

use super::Caller;
use super::tools::{Done, Outcome, Tool, number, text};
use crate::api::AppState;
use crate::store::agents::OutreachLevel;
use crate::store::outreach::{Campaign, Prospect, Rights as Role, Seen};

const PAGE: i64 = 50;
const PAGE_MAX: i64 = 200;
const BATCH: usize = 100;

fn iso(at: Option<i64>) -> Value {
    at.and_then(|at| chrono::DateTime::from_timestamp(at, 0)).map(|at| json!(at.to_rfc3339())).unwrap_or(Value::Null)
}

/// The campaign number is a shared argument of every outreach tool.
fn campaign_arg() -> Value {
    json!({ "type": "integer", "description": "Campaign id from outreach_campaigns" })
}

pub fn tools() -> Vec<Tool> {
    vec![
        Tool {
            name: "outreach_campaigns",
            title: "Outreach campaigns",
            description: "Cold outreach campaigns the person can see: id, name, goal, status, how many prospects in each state, and whether the person owns it or works in someone else's.",
            input: || json!({ "type": "object", "additionalProperties": false }),
            allowed: |rights| rights.outreach >= OutreachLevel::Read,
            reads: true,
            destroys: false,
        },
        Tool {
            name: "outreach_campaign",
            title: "Outreach campaign",
            description: "One campaign: its email sequence (steps with delays, subjects and texts), funnel stages with counts, and prospects by state.",
            input: || json!({ "type": "object", "properties": { "campaign": campaign_arg() }, "required": ["campaign"], "additionalProperties": false }),
            allowed: |rights| rights.outreach >= OutreachLevel::Read,
            reads: true,
            destroys: false,
        },
        Tool {
            name: "outreach_prospects",
            title: "Campaign prospects",
            description: "Prospects of a campaign, optionally only in one state (waiting, writing, replied, hold, later, lost, or stage1…stageN) or matching a word in address, site or name.",
            input: || {
                json!({
                    "type": "object",
                    "properties": {
                        "campaign": campaign_arg(),
                        "state": { "type": "string", "description": "waiting, writing, replied, hold, later, lost, stage1…; empty — all" },
                        "query": { "type": "string", "description": "Only prospects whose address, site or name contains this" },
                        "limit": { "type": "integer", "minimum": 1, "maximum": PAGE_MAX, "default": PAGE, "description": "How many to return" }
                    },
                    "required": ["campaign"],
                    "additionalProperties": false
                })
            },
            allowed: |rights| rights.outreach >= OutreachLevel::Read,
            reads: true,
            destroys: false,
        },
        Tool {
            name: "outreach_add",
            title: "Add prospects",
            description: "Add up to 100 prospects to a campaign: email and/or site, name, and fields used as {{variables}} in the emails. \
Someone already in the campaign is updated, not duplicated; addresses on the stop list are not added. New prospects get emails by the campaign's own rules.",
            input: || {
                json!({
                    "type": "object",
                    "properties": {
                        "campaign": campaign_arg(),
                        "prospects": {
                            "type": "array", "minItems": 1, "maxItems": BATCH, "description": "The people to add, up to 100",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "email": { "type": "string", "description": "The address; an email or a site is needed" },
                                    "name": { "type": "string", "description": "The person's name" },
                                    "site": { "type": "string", "description": "The site; without an email the campaign looks for an address on it" },
                                    "fields": { "type": "object", "additionalProperties": { "type": "string" }, "description": "Values for {{variables}} in the emails" }
                                }
                            }
                        }
                    },
                    "required": ["campaign", "prospects"],
                    "additionalProperties": false
                })
            },
            allowed: |rights| rights.outreach >= OutreachLevel::Work,
            reads: false,
            destroys: false,
        },
        Tool {
            name: "outreach_update",
            title: "Update a prospect",
            description: "Record what happened with a prospect: replied, agreed, lost (with a reason), stop (never write again), later (come back in N days); \
and/or move to a funnel stage, set the deal value.",
            input: || {
                json!({
                    "type": "object",
                    "properties": {
                        "campaign": campaign_arg(),
                        "email": { "type": "string", "description": "Prospect address (or site)" },
                        "state": { "type": "string", "enum": ["replied", "agreed", "lost", "stop", "later"], "description": "What happened: replied, agreed (won), lost, stop (never write again), later (come back in some days)" },
                        "reason": { "type": "string", "description": "For lost: one of the campaign's reasons, e.g. price, timing, competitor, declined" },
                        "days": { "type": "integer", "minimum": 1, "maximum": 730, "description": "For later" },
                        "stage": { "type": "integer", "minimum": 1, "description": "Funnel stage number" },
                        "value": { "type": "integer", "minimum": 0, "description": "Deal value in the campaign currency" }
                    },
                    "required": ["campaign", "email"],
                    "additionalProperties": false
                })
            },
            allowed: |rights| rights.outreach >= OutreachLevel::Work,
            reads: false,
            destroys: false,
        },
        Tool {
            name: "outreach_step",
            title: "Edit a sequence step",
            description: "Write or change one email of the campaign's sequence: position (1 = first email), delay in days after the previous one, subject (empty = reply in the same thread) and text. \
Use {{name|there}}, {{company}}, {{site}} and other prospect fields. Only the campaign owner can do this.",
            input: || {
                json!({
                    "type": "object",
                    "properties": {
                        "campaign": campaign_arg(),
                        "position": { "type": "integer", "minimum": 1, "maximum": 8, "description": "Which email of the sequence: 1 is the first" },
                        "delay_days": { "type": "integer", "minimum": 0, "maximum": 90, "description": "Days after the previous email" },
                        "subject": { "type": "string", "description": "Empty: a reply in the same thread" },
                        "body": { "type": "string", "description": "The email text, with {{variables}}" }
                    },
                    "required": ["campaign", "position", "body"],
                    "additionalProperties": false
                })
            },
            allowed: |rights| rights.outreach >= OutreachLevel::Manage,
            reads: false,
            destroys: false,
        },
        Tool {
            name: "outreach_control",
            title: "Start or pause a campaign",
            description: "Start a campaign (after the same pre-launch check a person gets: blockers stop it) or pause it. Starting sends real emails to real people. Only the campaign owner can do this.",
            input: || {
                json!({
                    "type": "object",
                    "properties": { "campaign": campaign_arg(), "action": { "type": "string", "enum": ["start", "pause"], "description": "start sends real emails after the pre-launch check; pause stops sending" } },
                    "required": ["campaign", "action"],
                    "additionalProperties": false
                })
            },
            allowed: |rights| rights.outreach >= OutreachLevel::Manage,
            reads: false,
            destroys: true,
        },
    ]
}

pub async fn call(state: &AppState, caller: &Caller, name: &str, args: &Value) -> Outcome {
    match name {
        "outreach_campaigns" => campaigns(state, caller),
        "outreach_campaign" => campaign(state, caller, args),
        "outreach_prospects" => prospects(state, caller, args),
        "outreach_add" => add(state, caller, args),
        "outreach_update" => update(state, caller, args),
        "outreach_step" => step(state, caller, args),
        "outreach_control" => control(state, caller, args),
        _ => Err(format!("unknown tool: {name}")),
    }
}

/// The campaign, if the person can see it.
fn seen(state: &AppState, caller: &Caller, args: &Value) -> Result<Seen, String> {
    let id = number(args, "campaign").ok_or("campaign is required")?;
    state.store.campaign_for(caller.user.id, id).map_err(|e| e.to_string())?.ok_or_else(|| format!("no campaign {id} for this person; see outreach_campaigns"))
}

fn role_key(role: Role) -> &'static str {
    match role {
        Role::Owner => "owner",
        Role::Work => "works_in",
        Role::View => "views",
    }
}

fn prospect_json(campaign: &Campaign, p: &Prospect) -> Value {
    json!({
        "id": p.id, "email": p.email, "name": p.name, "site": p.domain, "company": p.company,
        "state": p.status, "reason": p.why, "step": p.step_done,
        "stage": p.stage, "stage_name": campaign.stage_name(p.stage).unwrap_or_default(), "value": p.value,
        "reply": p.reply_kind, "reply_brief": p.reply_brief, "replied_at": iso(p.reply_at), "next_at": iso(p.next_at),
        "fields": p.fields(),
    })
}

fn campaigns(state: &AppState, caller: &Caller) -> Outcome {
    let list = state.store.campaigns_for(caller.user.id).map_err(|e| e.to_string())?;
    let campaigns: Vec<Value> = list
        .iter()
        .map(|seen| {
            let c = &seen.campaign;
            let counts: serde_json::Map<String, Value> = state.store.campaign_stats(c.id).unwrap_or_default().into_iter().map(|(status, n)| (status, json!(n))).collect();
            json!({ "id": c.id, "name": c.name, "goal": c.goal, "status": c.status, "role": role_key(seen.role), "owner": seen.owner, "prospects": counts })
        })
        .collect();
    Ok(Done::data(json!({ "campaigns": campaigns })))
}

fn campaign(state: &AppState, caller: &Caller, args: &Value) -> Outcome {
    let seen = seen(state, caller, args)?;
    let c = &seen.campaign;
    let steps: Vec<Value> = state
        .store
        .campaign_steps(c.id)
        .unwrap_or_default()
        .iter()
        .map(|s| json!({ "position": s.position, "delay_days": s.delay_days, "kind": if s.kind.is_empty() { "email" } else { s.kind.as_str() }, "subject": s.subject, "body": s.body, "send_if": s.send_if }))
        .collect();
    let comeback = state.store.comeback_step(c.id).ok().flatten().filter(|s| !s.body.trim().is_empty()).map(|s| json!({ "delay_days": s.delay_days, "body": s.body }));
    let stages: Vec<Value> = state
        .store
        .stage_counts(c.id)
        .unwrap_or_default()
        .into_iter()
        .map(|(stage, count, value)| json!({ "stage": stage, "name": c.stage_name(stage).unwrap_or_default(), "prospects": count, "value": value }))
        .collect();
    let counts: serde_json::Map<String, Value> = state.store.campaign_stats(c.id).unwrap_or_default().into_iter().map(|(status, n)| (status, json!(n))).collect();
    Ok(Done::data(json!({
        "id": c.id, "name": c.name, "goal": c.goal, "status": c.status, "role": role_key(seen.role),
        "language": c.lang, "currency": c.currency, "stage_names": c.stages,
        "steps": steps, "comeback": comeback, "stages": stages, "prospects": counts,
    })))
}

fn prospects(state: &AppState, caller: &Caller, args: &Value) -> Outcome {
    let seen = seen(state, caller, args)?;
    let show = text(args, "state");
    let query = text(args, "query");
    let limit = number(args, "limit").unwrap_or(PAGE).clamp(1, PAGE_MAX);
    let list = state.store.list_prospects(seen.campaign.id, &show, &query, limit).map_err(|e| e.to_string())?;
    let total = state.store.count_prospects(seen.campaign.id, &show, &query).unwrap_or(list.len() as i64);
    Ok(Done::data(json!({ "total": total, "prospects": list.iter().map(|p| prospect_json(&seen.campaign, p)).collect::<Vec<_>>() })))
}

/// Prospects can be managed by the owner and those allowed to work.
fn working(seen: &Seen) -> Result<(), String> {
    if seen.role.may_work() { Ok(()) } else { Err("the person can only view this campaign, not change it".into()) }
}

fn add(state: &AppState, caller: &Caller, args: &Value) -> Outcome {
    use crate::store::outreach::{Added, Lead};
    let seen = seen(state, caller, args)?;
    working(&seen)?;
    let items: Vec<&serde_json::Map<String, Value>> = match args.get("prospects") {
        Some(Value::Array(list)) => list.iter().filter_map(Value::as_object).collect(),
        _ => return Err("prospects must be a list of objects".into()),
    };
    if items.is_empty() || items.len() > BATCH {
        return Err(format!("send 1 to {BATCH} prospects at a time"));
    }
    let (mut added, mut updated, mut same, mut stopped, mut invalid) = (0, 0, 0, 0, 0);
    for item in items {
        let get = |name: &str| item.get(name).and_then(Value::as_str).unwrap_or("").trim().to_string();
        let email = get("email").to_lowercase();
        let site = get("site");
        if email.is_empty() && site.is_empty() || (!email.is_empty() && !email.contains('@')) {
            invalid += 1;
            continue;
        }
        let vars: serde_json::Map<String, Value> = item
            .get("fields")
            .and_then(Value::as_object)
            .map(|fields| fields.iter().map(|(k, v)| (k.clone(), json!(v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string())))).collect())
            .unwrap_or_default();
        let lead = Lead { email, domain: site, name: get("name"), vars };
        match state.store.add_prospect(&seen.campaign, &lead) {
            Ok(Added::New(_)) => added += 1,
            Ok(Added::Updated(_)) => updated += 1,
            Ok(Added::Same(_)) => same += 1,
            Ok(Added::Stopped) => stopped += 1,
            Err(_) => invalid += 1,
        }
    }
    crate::audit::note(&state.store, Some(&caller.user), "agent_outreach", &seen.campaign.name, &format!("{} · +{added}", caller.agent.name));
    Ok(Done::data(json!({ "campaign": seen.campaign.id, "added": added, "updated": updated, "same": same, "stopped": stopped, "invalid": invalid })))
}

fn update(state: &AppState, caller: &Caller, args: &Value) -> Outcome {
    let seen = seen(state, caller, args)?;
    working(&seen)?;
    let campaign = &seen.campaign;
    let store = &state.store;
    let contact = text(args, "email");
    let prospect = store
        .prospect_by_contact(campaign.id, &contact.to_lowercase(), &contact)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("no prospect \"{contact}\" in this campaign"))?;
    let now = chrono::Utc::now().timestamp();
    let wanted = text(args, "state");
    match wanted.as_str() {
        "" => {}
        "replied" => {
            if prospect.step_done == 0 || !matches!(prospect.status.as_str(), "writing" | "hold" | "later") {
                return Err("replied does not apply: nothing was sent yet, or the conversation is already with a person".into());
            }
            store.mark_replied(prospect.id, None, now).map_err(|e| e.to_string())?;
            for colleague in store.hold_colleagues(prospect.id).unwrap_or_default() {
                store.log_event(colleague, "colleague", &prospect.email).ok();
            }
        }
        "agreed" => store.set_prospect_state(prospect.id, "agreed", "").map_err(|e| e.to_string())?,
        "lost" => {
            let reason = text(args, "reason");
            let why = crate::store::outreach::LOST_WHY.iter().copied().find(|known| *known == reason).unwrap_or("declined");
            store.set_prospect_state(prospect.id, "lost", why).map_err(|e| e.to_string())?;
        }
        "stop" => {
            if prospect.email.is_empty() {
                return Err("this prospect has no address to stop".into());
            }
            store.suppress(campaign.user_id, &prospect.email, "manual", &campaign.name).map_err(|e| e.to_string())?;
            store.stop_prospects(campaign.user_id, &prospect.email, "suppressed").map_err(|e| e.to_string())?;
            store.set_prospect_state(prospect.id, "lost", "suppressed").map_err(|e| e.to_string())?;
        }
        "later" => {
            if prospect.step_done == 0 {
                return Err("later does not apply: nothing was sent yet".into());
            }
            let days = number(args, "days").unwrap_or(crate::store::outreach::LATER_DAYS).clamp(1, crate::store::outreach::MAX_LATER_DAYS);
            store.set_prospect_later(prospect.id, now + days * 86_400).map_err(|e| e.to_string())?;
            store.log_event(prospect.id, "later", &(now + days * 86_400).to_string()).ok();
        }
        other => return Err(format!("unknown state \"{other}\"; one of: replied, agreed, lost, stop, later")),
    }
    if let Some(stage) = number(args, "stage") {
        store.set_prospect_stage(prospect.id, stage).map_err(|e| e.to_string())?;
    }
    if let Some(value) = number(args, "value").filter(|value| *value >= 0) {
        store.set_prospect_value(prospect.id, value).map_err(|e| e.to_string())?;
    }
    store.log_event(prospect.id, "agent", &format!("{} {wanted}", caller.agent.name)).ok();
    crate::audit::note(&state.store, Some(&caller.user), "agent_outreach", &campaign.name, &format!("{} · {} {wanted}", caller.agent.name, prospect.email));
    let now = store.prospect(prospect.id).ok().flatten().unwrap_or(prospect);
    Ok(Done::data(json!({ "prospect": prospect_json(campaign, &now) })))
}

/// Emails, launch and pause belong to the campaign owner only.
fn owned(seen: &Seen) -> Result<(), String> {
    if seen.role == Role::Owner { Ok(()) } else { Err("only the campaign owner can change its emails or start and pause it".into()) }
}

fn step(state: &AppState, caller: &Caller, args: &Value) -> Outcome {
    use crate::store::outreach::Step;
    let seen = seen(state, caller, args)?;
    owned(&seen)?;
    let position = number(args, "position").ok_or("position is required")?.clamp(1, 8);
    let existing = state.store.campaign_steps(seen.campaign.id).unwrap_or_default();
    if position as usize > existing.len() + 1 {
        return Err(format!("the sequence has {} emails: add position {} first", existing.len(), existing.len() + 1));
    }
    let before = existing.iter().find(|s| s.position == position).cloned().unwrap_or_default();
    let body = text(args, "body");
    if body.is_empty() {
        return Err("body is required".into());
    }
    let step = Step {
        position,
        delay_days: number(args, "delay_days").unwrap_or(if position == 1 { 0 } else { before.delay_days.max(3) }).clamp(0, 90),
        subject: if args.get("subject").is_some() { text(args, "subject") } else { before.subject.clone() },
        body,
        same_thread: position == 1 || before.same_thread || before.subject.is_empty(),
        ..before
    };
    state.store.save_step(seen.campaign.id, &step).map_err(|e| crate::api::explain(&e))?;
    crate::audit::note(&state.store, Some(&caller.user), "agent_outreach", &seen.campaign.name, &format!("{} · step {position}", caller.agent.name));
    Ok(Done::data(json!({ "campaign": seen.campaign.id, "position": position, "saved": true })))
}

fn control(state: &AppState, caller: &Caller, args: &Value) -> Outcome {
    let seen = seen(state, caller, args)?;
    owned(&seen)?;
    let campaign = &seen.campaign;
    let action = text(args, "action");
    let status = match action.as_str() {
        "pause" => "paused",
        "start" => {
            let steps = crate::outreach::chain(state.store.campaign_steps(campaign.id).unwrap_or_default());
            if steps.is_empty() {
                return Err("the campaign has no emails yet; write them with outreach_step".into());
            }
            if campaign.from_accounts.is_empty() {
                return Err("the campaign has no mailbox to send from; the person sets it in mailrust".into());
            }
            let comeback = state.store.comeback_step(campaign.id).ok().flatten();
            let people = state.store.prospects_active(campaign.id, 5000).unwrap_or_default();
            let blockers: Vec<String> = crate::precheck::check(campaign, &steps, comeback.as_ref(), &people)
                .into_iter()
                .filter(|finding| finding.level == crate::precheck::Level::Bad)
                .map(|finding| format!("step {}: {} {}", finding.step, finding.key, finding.detail).trim().to_string())
                .collect();
            if !blockers.is_empty() {
                return Err(format!("the pre-launch check stops the campaign: {}", blockers.join("; ")));
            }
            "running"
        }
        other => return Err(format!("unknown action \"{other}\"; start or pause")),
    };
    state.store.set_campaign_status(caller.user.id, campaign.id, status).map_err(|e| crate::api::explain(&e))?;
    crate::audit::note(&state.store, Some(&caller.user), if status == "running" { "campaign_started" } else { "campaign_stopped" }, &campaign.name, &caller.agent.name);
    Ok(Done::data(json!({ "campaign": campaign.id, "status": status })))
}
