// SPDX-License-Identifier: LicenseRef-mailrust-EE
//! Numbers for the agent: analytics by tab and the health of sending domains.

use serde_json::{Value, json};

use super::Caller;
use super::tools::{Done, Outcome, Tool, flag, number, text};
use crate::api::AppState;

pub fn tools() -> Vec<Tool> {
    vec![
        Tool {
            name: "analytics_report",
            title: "Analytics",
            description: "Numbers for a period, the same as the Analytics screen: mail (received, answered, response time), team (shared mailboxes), \
outreach (sent, replies, meetings, deals), mailings (sent, opens, clicks, unsubscribes), delivery, sites (API emails), assist (AI usage). \
Each figure comes with the previous period of the same length.",
            input: || {
                json!({
                    "type": "object",
                    "properties": {
                        "section": { "type": "string", "enum": ["mail", "team", "outreach", "mailings", "delivery", "sites", "assist"], "default": "mail", "description": "Which part of the Analytics screen" },
                        "days": { "type": "integer", "enum": [7, 30, 90, 365], "default": 30, "description": "Length of the period, in days, ending today" }
                    },
                    "additionalProperties": false
                })
            },
            allowed: |rights| rights.analytics,
            reads: true,
            destroys: false,
        },
        Tool {
            name: "delivery_status",
            title: "Deliverability",
            description: "The state of the person's sending domains: MX, SPF, DKIM, DMARC, MTA-STS, TLS-RPT, BIMI and blacklist listings. \
Set check to true to check a domain again now (takes a few seconds).",
            input: || {
                json!({
                    "type": "object",
                    "properties": {
                        "domain": { "type": "string", "description": "Only this domain" },
                        "check": { "type": "boolean", "default": false, "description": "Check the domain again now instead of returning the last check" }
                    },
                    "additionalProperties": false
                })
            },
            allowed: |rights| rights.delivery,
            reads: true,
            destroys: false,
        },
    ]
}

pub async fn call(state: &AppState, caller: &Caller, name: &str, args: &Value) -> Outcome {
    match name {
        "analytics_report" => analytics(state, caller, args).await,
        "delivery_status" => delivery(state, caller, args).await,
        _ => Err(format!("unknown tool: {name}")),
    }
}

async fn analytics(state: &AppState, caller: &Caller, args: &Value) -> Outcome {
    let section = match text(args, "section").as_str() {
        "" => "mail".to_string(),
        other => other.to_string(),
    };
    let Some(tab) = crate::api::analytics::TABS.iter().copied().find(|tab| *tab == section) else {
        return Err(format!("unknown section \"{section}\"; one of: {}", crate::api::analytics::TABS.join(", ")));
    };
    let days = match number(args, "days").unwrap_or(30) {
        7 => 7,
        90 => 90,
        365 => 365,
        _ => 30,
    };
    let report = crate::api::analytics::report_json(state, caller.user.id, tab, days, "en").await.map_err(|e| e.to_string())?;
    Ok(Done::data(report))
}

async fn delivery(state: &AppState, caller: &Caller, args: &Value) -> Outcome {
    let boxes = super::mail::boxes_of(state, caller)?;
    let mut domains = crate::delivery::sending_domains(&boxes);
    let only = text(args, "domain").to_lowercase();
    if !only.is_empty() {
        domains.retain(|(domain, _)| *domain == only);
        if domains.is_empty() {
            return Err(format!("{only} is not a sending domain of this agent's mailboxes"));
        }
    }
    let mut out = Vec::new();
    for (domain, hosts) in domains {
        let health = if flag(args, "check", false) {
            crate::delivery::check_domain(&state.store, &domain, hosts).await.ok()
        } else {
            crate::delivery::known(&state.store, &domain)
        };
        out.push(match health {
            Some(health) => serde_json::to_value(&health).unwrap_or(Value::Null),
            None => json!({ "domain": domain, "checked_at": Value::Null, "note": "not checked yet; call again with check: true" }),
        });
    }
    Ok(Done::data(json!({ "domains": out })))
}
