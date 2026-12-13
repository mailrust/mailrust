// SPDX-License-Identifier: LicenseRef-mailrust-EE
//! Agent tools: listing and calling.
//!
//! Every tool knows which right it needs (`allowed`). What the agent
//! may not do, it does not even see in `tools/list`; if it calls it anyway (its list
//! is out of date), it gets a refusal in words the model will pass on to the
//! person: what is wrong and where to fix it.

use serde_json::{Value, json};

use super::Caller;
use crate::api::AppState;
use crate::store::agents::Rights;

/// A tool.
pub struct Tool {
    pub name: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    pub input: fn() -> Value,
    pub allowed: fn(&Rights) -> bool,
    /// Only reads, changes nothing.
    pub reads: bool,
    /// May do something that cannot be undone (send an email, delete).
    pub destroys: bool,
}

/// The result: text for the model and the same as data.
pub struct Done {
    pub text: String,
    pub data: Value,
}

impl Done {
    /// The data is also the text: a model reads JSON no worse than prose.
    pub fn data(data: Value) -> Done {
        Done { text: serde_json::to_string_pretty(&data).unwrap_or_default(), data }
    }
}

/// The outcome of a call: done, or a refusal in words for the model.
pub type Outcome = Result<Done, String>;

fn all() -> Vec<Tool> {
    let mut all = super::mail::tools();
    all.extend(super::organizer::tools());
    all.extend(super::campaigns::tools());
    all.extend(super::newsletters::tools());
    all.extend(super::insight::tools());
    all
}

/// The tools an agent with these rights sees, in the same
/// order every time (as the standard asks: easier for the client to remember them).
pub fn listed(rights: &Rights) -> Vec<Value> {
    all()
        .into_iter()
        .filter(|tool| (tool.allowed)(rights))
        .map(|tool| {
            json!({
                "name": tool.name,
                "title": tool.title,
                "description": tool.description,
                "inputSchema": (tool.input)(),
                "annotations": {
                    "title": tool.title,
                    "readOnlyHint": tool.reads,
                    "destructiveHint": tool.destroys,
                    "idempotentHint": tool.reads,
                    "openWorldHint": false,
                },
            })
        })
        .collect()
}

/// Calls a tool. `None` means there is no such tool at all.
pub async fn call(state: &AppState, caller: &Caller, name: &str, args: &Value) -> Option<Value> {
    let tool = all().into_iter().find(|tool| tool.name == name)?;
    let outcome = if !(tool.allowed)(&caller.agent.rights) {
        Err(format!(
            "this agent is not allowed to use {name}; the person can grant it in mailrust → Agents → {}",
            caller.agent.name
        ))
    } else if name.starts_with("mail_") {
        super::mail::call(state, caller, name, args).await
    } else if name.starts_with("contacts_") || name.starts_with("calendar_") || name.starts_with("tasks_") {
        super::organizer::call(state, caller, name, args).await
    } else if name.starts_with("outreach_") {
        super::campaigns::call(state, caller, name, args).await
    } else if name.starts_with("mailings_") {
        super::newsletters::call(state, caller, name, args).await
    } else if name.starts_with("analytics_") || name.starts_with("delivery_") {
        super::insight::call(state, caller, name, args).await
    } else {
        Err(format!("{name} is not available yet"))
    };
    Some(match outcome {
        Ok(done) => json!({
            "content": [{ "type": "text", "text": done.text }],
            "structuredContent": done.data,
            "isError": false,
        }),
        Err(message) => json!({
            "content": [{ "type": "text", "text": message }],
            "isError": true,
        }),
    })
}

// ── Argument parsing ───────────────────────────────────────────────────

/// A string argument; empty if missing.
pub fn text(args: &Value, name: &str) -> String {
    args.get(name).and_then(Value::as_str).map(str::trim).unwrap_or("").to_string()
}

/// A number argument, as a number or a string of digits, however the model feels like.
pub fn number(args: &Value, name: &str) -> Option<i64> {
    let value = args.get(name)?;
    value.as_i64().or_else(|| value.as_f64().map(|f| f as i64)).or_else(|| value.as_str().and_then(|s| s.trim().parse().ok()))
}

/// A yes/no argument; `default` if missing.
pub fn flag(args: &Value, name: &str, default: bool) -> bool {
    match args.get(name) {
        Some(Value::Bool(value)) => *value,
        Some(Value::String(value)) => matches!(value.trim(), "true" | "1" | "yes"),
        _ => default,
    }
}
