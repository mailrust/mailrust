// SPDX-License-Identifier: AGPL-3.0-only
//! Secrets shown once.
//!
//! The second-factor key and the backup codes must be shown to the person, and
//! left nowhere else. They used to travel in the page address:
//! `/settings?totp=SECRET`, `/settings?codes=…`. The address stays in the browser
//! history and in the web server's access log, so the secret for the sake of which
//! the second factor is set up lay in plain text in two places.
//!
//! Here it lives in the process memory and is served by the person's id: only the
//! "show" mark goes into the address. After a restart there is nothing to show:
//! setup starts over, and that is right.
//!
//! The third tenant is a postponed action. A person connects a mailbox, and the server
//! presents an unknown self-signed certificate: before giving such a server
//! the password, we must ask. While the person answers, the password and
//! the address wait here too: they do not travel back into the page as a hidden
//! form field.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use crate::autoconfig::{Unknown, Wish};

/// What the person was about to do when the unknown certificate came up.
#[derive(Debug, Clone)]
pub enum Held {
    /// Connect mailboxes.
    Add(Vec<Wish>),
    /// Recheck the certificates of an already connected mailbox.
    Recheck(i64),
    /// Move mail from another server.
    Migrate(Source),
}

/// Where mail is moved from: see `settings::migrate`.
#[derive(Debug, Clone)]
pub struct Source {
    pub account_id: i64,
    pub host: String,
    pub port: u16,
    pub login: String,
    pub password: String,
}

/// A question to the person: whether to trust these certificates.
#[derive(Debug, Clone)]
pub struct Question {
    pub held: Held,
    pub unknown: Vec<Unknown>,
    /// Fingerprints accepted earlier in this same conversation: the question can come in two
    /// rounds, when receiving and sending have different certificates and the second
    /// becomes known only after signing in to the first.
    pub accepted: HashSet<String>,
}

/// How long an unfinished setup lives: the person has time to go for
/// their phone, but one abandoned halfway does not hang forever.
const SETUP_TTL: i64 = 15 * 60;

#[derive(Default)]
pub struct Shown {
    /// The second-factor key, not yet confirmed with a code.
    setup: Mutex<HashMap<i64, (String, i64)>>,
    /// Backup codes, until the first showing.
    codes: Mutex<HashMap<i64, Vec<String>>>,
    /// A certificate question the person has not answered yet.
    questions: Mutex<HashMap<i64, (Question, i64)>>,
    /// A freshly created site key, until the first showing: the database
    /// no longer has it, only a fingerprint.
    keys: Mutex<HashMap<i64, String>>,
    agent_keys: Mutex<HashMap<i64, String>>,
    /// A freshly issued webhook secret, until the first showing. In the database it
    /// lies sealed and never comes back to the page.
    hooks: Mutex<HashMap<i64, String>>,
    /// A freshly issued calendar subscription address, until the first showing:
    /// only a fingerprint of it is left in the database.
    feeds: Mutex<HashMap<i64, String>>,
    /// People who went to Google or Microsoft to grant permission: the word
    /// the service will return the person with → what they left with.
    grants: Mutex<HashMap<String, (super::oauth::Pending, i64)>>,
    /// A freshly made hosting API key, until the first showing.
    hosting_keys: Mutex<HashMap<i64, String>>,
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

impl Shown {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn put_setup(&self, user_id: i64, secret: String) {
        if let Ok(mut map) = self.setup.lock() {
            map.retain(|_, (_, at)| now() - *at < SETUP_TTL);
            map.insert(user_id, (secret, now()));
        }
    }

    /// The key the person is setting up now. Not taken away: the page
    /// may be reloaded, and the code entered on the second try.
    pub fn setup(&self, user_id: i64) -> Option<String> {
        let map = self.setup.lock().ok()?;
        let (secret, at) = map.get(&user_id)?;
        (now() - *at < SETUP_TTL).then(|| secret.clone())
    }

    pub fn clear_setup(&self, user_id: i64) {
        if let Ok(mut map) = self.setup.lock() {
            map.remove(&user_id);
        }
    }

    pub fn put_codes(&self, user_id: i64, codes: Vec<String>) {
        if let Ok(mut map) = self.codes.lock() {
            map.insert(user_id, codes);
        }
    }

    /// Backup codes exactly once: a second showing would be a second place
    /// where they lie.
    pub fn take_codes(&self, user_id: i64) -> Option<Vec<String>> {
        self.codes.lock().ok()?.remove(&user_id)
    }

    pub fn put_key(&self, user_id: i64, secret: String) {
        if let Ok(mut map) = self.keys.lock() {
            map.insert(user_id, secret);
        }
    }

    /// A site key exactly once: there is nowhere else to learn it again.
    pub fn take_key(&self, user_id: i64) -> Option<String> {
        self.keys.lock().ok()?.remove(&user_id)
    }

    pub fn put_hosting_key(&self, user_id: i64, secret: String) {
        if let Ok(mut map) = self.hosting_keys.lock() {
            map.insert(user_id, secret);
        }
    }

    /// The hosting API key exactly once.
    pub fn take_hosting_key(&self, user_id: i64) -> Option<String> {
        self.hosting_keys.lock().ok()?.remove(&user_id)
    }

    pub fn put_agent_key(&self, user_id: i64, secret: String) {
        if let Ok(mut map) = self.agent_keys.lock() {
            map.insert(user_id, secret);
        }
    }

    /// An agent key exactly once.
    pub fn take_agent_key(&self, user_id: i64) -> Option<String> {
        self.agent_keys.lock().ok()?.remove(&user_id)
    }

    pub fn put_hook(&self, user_id: i64, secret: String) {
        if let Ok(mut map) = self.hooks.lock() {
            map.insert(user_id, secret);
        }
    }

    /// A webhook secret exactly once; if lost, a new one is issued.
    pub fn take_hook(&self, user_id: i64) -> Option<String> {
        self.hooks.lock().ok()?.remove(&user_id)
    }

    pub fn put_feed(&self, user_id: i64, address: String) {
        if let Ok(mut map) = self.feeds.lock() {
            map.insert(user_id, address);
        }
    }

    /// A calendar subscription address exactly once; if lost, a new one is issued.
    pub fn take_feed(&self, user_id: i64) -> Option<String> {
        self.feeds.lock().ok()?.remove(&user_id)
    }

    /// The person leaves for the sign-in service. Along the way we sweep out abandoned departures:
    /// the consent page was closed, and the record would stay forever.
    pub fn put_grant(&self, state: &str, pending: super::oauth::Pending) {
        if let Ok(mut map) = self.grants.lock() {
            let at = now();
            map.retain(|_, (_, started)| at - *started < SETUP_TTL);
            map.insert(state.to_string(), (pending, at));
        }
    }

    /// The person is back: the departure record is given out once and only
    /// while fresh. A second visit by the same link finds nothing.
    pub fn take_grant(&self, state: &str) -> Option<super::oauth::Pending> {
        let (pending, started) = self.grants.lock().ok()?.remove(state)?;
        (now() - started < SETUP_TTL).then_some(pending)
    }

    /// Postpones an action until the person answers. A new question displaces the old one:
    /// there is nowhere to answer two at once.
    pub fn put_question(&self, user_id: i64, question: Question) {
        if let Ok(mut map) = self.questions.lock() {
            map.retain(|_, (_, at)| now() - *at < SETUP_TTL);
            map.insert(user_id, (question, now()));
        }
    }

    /// The question currently put to the person, for display. Not taken away:
    /// the page may be reloaded.
    pub fn question(&self, user_id: i64) -> Option<Question> {
        let map = self.questions.lock().ok()?;
        let (question, at) = map.get(&user_id)?;
        (now() - *at < SETUP_TTL).then(|| question.clone())
    }

    /// Takes the question together with the postponed action: the person has answered.
    pub fn take_question(&self, user_id: i64) -> Option<Question> {
        let (question, at) = self.questions.lock().ok()?.remove(&user_id)?;
        (now() - at < SETUP_TTL).then_some(question)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_setup_key_is_seen_only_by_its_owner_and_until_confirmed() {
        let shown = Shown::new();
        shown.put_setup(1, "SECRET".into());
        assert_eq!(shown.setup(1).as_deref(), Some("SECRET"));
        assert_eq!(shown.setup(1).as_deref(), Some("SECRET"), "a page reload does not consume it");
        assert_eq!(shown.setup(2), None);
        shown.clear_setup(1);
        assert_eq!(shown.setup(1), None);
    }

    fn question() -> Question {
        Question {
            held: Held::Recheck(7),
            unknown: Vec::new(),
            accepted: HashSet::new(),
        }
    }

    #[test]
    fn a_certificate_question_waits_for_its_own_persons_answer() {
        let shown = Shown::new();
        shown.put_question(1, question());

        assert!(shown.question(1).is_some());
        assert!(shown.question(1).is_some(), "a page reload does not consume it");
        assert!(shown.question(2).is_none(), "another person's question is not visible");
        assert!(shown.take_question(2).is_none());

        assert!(matches!(shown.take_question(1).map(|q| q.held), Some(Held::Recheck(7))));
        assert!(shown.question(1).is_none(), "after the answer there is nothing to ask");
    }

    #[test]
    fn backup_codes_are_shown_once() {
        let shown = Shown::new();
        shown.put_codes(1, vec!["a".into(), "b".into()]);
        assert_eq!(shown.take_codes(2), None);
        assert_eq!(shown.take_codes(1).map(|c| c.len()), Some(2));
        assert_eq!(shown.take_codes(1), None);
    }
}
