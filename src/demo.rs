// SPDX-License-Identifier: AGPL-3.0-only
//! Demo: demo.mailrust.com (`MAILRUST_DEMO=1`).
//!
//! The demo is open to everyone, so it works differently from any installation:
//! - sign-in is one button, no password, into the shared demo person;
//! - everything that changes sign-in and access is off (passwords, second step, people,
//!   mailboxes, sessions), and so is everything that reaches other addresses from the server:
//!   webhooks, a custom antivirus, single sign-on, subscribing to other calendars, finding
//!   addresses on websites, link checks, push notifications. The exact list is
//!   `BLOCKED` right here; background passes ask `on()`;
//! - one click cannot erase what all visitors share: mail deleted for good,
//!   the bin, a campaign, a list (`BLOCKED_ACTIONS`);
//! - the assistant runs on the vendor's key with a daily cap: for the whole demo
//!   and for one visitor (`assist_turn`);
//! - no mail leaves the demo: it has its own mail server, and every
//!   night everything goes back to the sample.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

/// Whether this is the demo.
pub fn on() -> bool {
    std::env::var("MAILRUST_DEMO").is_ok_and(|value| matches!(value.trim(), "1" | "true" | "yes"))
}

/// Who visitors sign in as.
pub fn person() -> String {
    std::env::var("MAILRUST_DEMO_USER").ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty()).unwrap_or_else(|| "maya".into())
}

/// What the demo closes: method, path and whether everything below it is closed too.
const BLOCKED: [(&str, &str, bool); 30] = [
    // Sign-in and access: one visitor must not lock the demo for the others.
    ("POST", "/settings/password", false),
    ("POST", "/settings/totp", false),
    ("POST", "/settings/passkey/start", false),
    ("POST", "/settings/passkey", false),
    ("POST", "/settings/sessions", false),
    ("POST", "/settings/person", false),
    ("POST", "/settings/access", false),
    ("POST", "/settings/account", false),
    ("POST", "/settings/accounts", false),
    ("POST", "/settings/account/edit", false),
    ("POST", "/settings/trust", false),
    ("POST", "/settings/oauth", false),
    ("GET", "/oauth/start", false),
    ("POST", "/settings/assistant", false),
    ("POST", "/settings/api", false),
    // From the server outwards: other people's addresses and ports.
    ("POST", "/settings/hooks", false),
    ("POST", "/settings/migrate", false),
    ("POST", "/calendar/feed", false),
    ("POST", "/push/subscribe", false),
    ("POST", "/delivery/link", false),
    ("POST", "/admin/files", false),
    ("POST", "/admin/sso", false),
    // Settings of the whole installation.
    ("POST", "/admin/address", false),
    ("POST", "/admin/keep", false),
    ("POST", "/admin/agents", false),
    ("POST", "/admin/license", false),
    // Heavy: database copies and archive imports.
    ("POST", "/settings/backup", false),
    ("GET", "/backups", true),
    ("POST", "/import.mbox", false),
    ("POST", "/settings/tidy", false),
];

/// Whether a request is closed in the demo.
pub fn blocked(method: &str, path: &str) -> bool {
    on() && BLOCKED.iter().any(|(how, at, deep)| {
        *how == method && (path == *at || (*deep && path.strip_prefix(at).is_some_and(|rest| rest.starts_with('/'))))
    })
}

/// What the demo closes by the form's `action` field: one click removes what all
/// visitors share, and only the nightly rebuild could bring it back.
/// Erasing mail for good, emptying the bin or spam, deleting a campaign
/// or a list. Deleting one item, with undo, is allowed.
const BLOCKED_ACTIONS: [(&str, &[&str]); 3] = [
    ("/messages/action", &["purge", "empty"]),
    ("/outreach/campaign", &["delete"]),
    ("/mailings/list", &["delete"]),
];

/// Whether the middleware has to read the request form.
pub fn watched(method: &str, path: &str) -> bool {
    on() && method == "POST" && BLOCKED_ACTIONS.iter().any(|(at, _)| *at == path)
}

/// Whether a form action is closed in the demo.
pub fn blocked_action(path: &str, action: &str) -> bool {
    on() && BLOCKED_ACTIONS.iter().any(|(at, actions)| *at == path && actions.contains(&action.trim()))
}

/// How many assistant requests per day for the whole demo and for one visitor.
fn limits() -> (u32, u32) {
    let read = |name: &str, default: u32| std::env::var(name).ok().and_then(|v| v.trim().parse().ok()).unwrap_or(default);
    (read("MAILRUST_DEMO_ASSIST_DAY", 300), read("MAILRUST_DEMO_ASSIST_VISITOR", 20))
}

/// Assistant requests counted per day (UTC): in total and by visitor address.
struct Tally {
    day: i64,
    total: u32,
    by_visitor: HashMap<String, u32>,
}

static TALLY: LazyLock<Mutex<Tally>> = LazyLock::new(|| Mutex::new(Tally { day: 0, total: 0, by_visitor: HashMap::new() }));

/// Whether the assistant may be asked once more. Outside the demo: always. Background
/// work (no visitor address) counts towards the total.
pub fn assist_turn(visitor: &str) -> Result<(), &'static str> {
    if !on() {
        return Ok(());
    }
    let (day_limit, visitor_limit) = limits();
    let today = chrono::Utc::now().timestamp() / 86_400;
    let Ok(mut tally) = TALLY.lock() else { return Err(TODAY_SPENT) };
    if tally.day != today {
        *tally = Tally { day: today, total: 0, by_visitor: HashMap::new() };
    }
    if tally.total >= day_limit {
        return Err(TODAY_SPENT);
    }
    if !visitor.is_empty() {
        let mine = tally.by_visitor.entry(visitor.to_string()).or_insert(0);
        if *mine >= visitor_limit {
            return Err(YOURS_SPENT);
        }
        *mine += 1;
    }
    tally.total += 1;
    Ok(())
}

const TODAY_SPENT: &str = "the demo's AI assistant has used up today's limit: it comes back tomorrow. In your own installation the assistant uses your key and has no such limit";
const YOURS_SPENT: &str = "you have used up the demo's AI assistant for today. In your own installation the assistant uses your key and has no such limit";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_is_closed_without_the_flag() {
        // The flag is not set in tests: a regular installation knows nothing about the demo.
        assert!(!on());
        assert!(!blocked("POST", "/settings/password"));
        assert!(!watched("POST", "/messages/action"));
        assert!(!blocked_action("/messages/action", "purge"));
        assert!(assist_turn("203.0.113.7").is_ok());
    }

    #[test]
    fn closed_table_has_no_repeats() {
        let mut seen = std::collections::HashSet::new();
        for (how, at, _) in BLOCKED {
            assert!(matches!(how, "GET" | "POST"), "{how} {at}");
            assert!(at.starts_with('/'), "{at}");
            assert!(seen.insert((how, at)), "twice: {how} {at}");
        }
    }
}
