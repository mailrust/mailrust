// SPDX-License-Identifier: AGPL-3.0-only
//! Undoing the last action: on emails, on the address book.
//!
//! Making a mistake in mail is ordinary: you tick the wrong row, press "to
//! trash" on a batch of thirty emails, send a needed one to the archive. It can be brought back
//! by hand, but by then the person no longer remembers what exactly
//! flew away.
//!
//! So where an action can be brought back, we do not ask "are you sure?" but
//! act at once and give time to change one's mind: a question before every deletion
//! stops being read by the third time, while an "undo" button after it
//! is needed exactly when there was a mistake.
//!
//! Undo here is not an "operation log" but a short promise: for a few
//! seconds after the action we remember how things were and can repeat it
//! in reverse. That is why it lives in the process memory, not in the database:
//!
//! - the record is needed for tens of seconds, not days; in the database it would be garbage
//!   that someone would later have to clean out;
//! - after a restart there is nothing left to undo: there is no "undo" bar
//!   on screen anyway;
//! - the reverse action is performed by the same executor as the direct one,
//!   so keeping the pair "what to do" and "with what" is enough.
//!
//! What cannot be undone is not promised: `purge` erases the email on the
//! server for good, and offering "undo" after it would be a deception.

use std::collections::HashMap;
use std::sync::Mutex;

use super::actions::Action;

/// How long the undo option lives. The bar itself hangs on screen for about
/// as long: the promise and its deadline must match.
const TTL_SECONDS: i64 = 120;

/// We do not keep more than this in memory. Undo is one step back, not
/// history: if many records piled up, the old ones are no use to anybody.
const MAX_ENTRIES: usize = 64;

/// What exactly to do to bring things back as they were.
#[derive(Debug)]
pub enum Revert {
    /// Emails: pairs of "the reverse action, and on which emails". There may be
    /// several pairs: emails come from different folders, and each must be returned
    /// to its own.
    Mail(Vec<(Action, Vec<i64>)>),
    /// People removed from the address book: the record id and whether it was
    /// collected from correspondence. The second must be remembered: on removal,
    /// the record is made "collected", and without this mark the returned
    /// contact would lose the protection of a name typed by hand.
    People(Vec<(i64, bool)>),
    /// A deleted contact group: the name and the members.
    Group { name: String, emails: Vec<String> },
    /// Records removed from the shared directory, as they were.
    Shared(Vec<crate::store::directory::Entry>),
    /// Removed tasks, as they were.
    Tasks(Vec<crate::store::tasks::Task>),
    /// Senders moved to another inbox tab: the address and what
    /// the person had said about it before (`None` means nothing, the guess
    /// from the email applied).
    Kinds(Vec<(String, Option<crate::kind::Kind>)>),
    /// Conversations that were set to be ignored, and how to bring their emails back
    /// to where ignoring took them from.
    Mute(Vec<i64>, Vec<(Action, Vec<i64>)>),
}

impl Revert {
    fn is_empty(&self) -> bool {
        match self {
            Self::Mail(ops) => ops.is_empty(),
            Self::People(list) => list.is_empty(),
            Self::Group { name, .. } => name.trim().is_empty(),
            Self::Shared(list) => list.is_empty(),
            Self::Tasks(list) => list.is_empty(),
            Self::Kinds(list) => list.is_empty(),
            Self::Mute(threads, _) => threads.is_empty(),
        }
    }
}

/// One undoable action.
struct Entry {
    user_id: i64,
    what: Revert,
    /// The dictionary key for a label like "Moved to archive".
    label_key: String,
    /// How many emails or people it touched: the number in the label.
    count: usize,
    created_at: i64,
}

/// The memory of undoable actions.
#[derive(Default)]
pub struct UndoStore {
    entries: Mutex<HashMap<String, Entry>>,
}

/// What the interface needs to draw the undo bar.
pub struct Offer {
    pub token: String,
    pub label_key: String,
    pub count: usize,
}

impl UndoStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Remembers the reverse action and returns a key for the link.
    pub fn remember(
        &self,
        user_id: i64,
        label_key: &str,
        count: usize,
        what: Revert,
    ) -> Option<String> {
        if what.is_empty() || count == 0 {
            return None;
        }

        let token = new_token();
        let now = now();

        let mut guard = self.entries.lock().ok()?;
        guard.retain(|_, e| now - e.created_at < TTL_SECONDS);
        if guard.len() >= MAX_ENTRIES {
            // Throw out the oldest: its deadline is closest to the end anyway.
            if let Some(oldest) = guard
                .iter()
                .min_by_key(|(_, e)| e.created_at)
                .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest);
            }
        }

        guard.insert(
            token.clone(),
            Entry {
                user_id,
                what,
                label_key: label_key.to_string(),
                count,
                created_at: now,
            },
        );
        Some(token)
    }

    /// What to show on screen. The record stays: the person may
    /// open the list, look, and only then press "undo".
    pub fn offer(&self, user_id: i64, token: &str) -> Option<Offer> {
        let guard = self.entries.lock().ok()?;
        let entry = guard.get(token)?;
        if entry.user_id != user_id || now() - entry.created_at >= TTL_SECONDS {
            return None;
        }
        Some(Offer {
            token: token.to_string(),
            label_key: entry.label_key.clone(),
            count: entry.count,
        })
    }

    /// Takes the reverse action. A second time with the same key will not work:
    /// a repeated undo would return the emails to where they were just
    /// taken from.
    ///
    /// `mine` says whether this is a kind of action the asker can bring back:
    /// email undo is performed by mail, contact undo by the book. A foreign kind
    /// stays untouched and waits for its own executor.
    pub fn take(&self, user_id: i64, token: &str, mine: fn(&Revert) -> bool) -> Option<Revert> {
        let mut guard = self.entries.lock().ok()?;
        let entry = guard.get(token)?;

        // A foreign record is not touched at all, not even thrown away. Otherwise
        // an outside request with a guessed key would erase the person's
        // chance to bring emails back without undoing anything.
        if entry.user_id != user_id {
            return None;
        }

        // A stale one is forgotten: it no longer means anything.
        if now() - entry.created_at >= TTL_SECONDS {
            guard.remove(token);
            return None;
        }

        if !mine(&entry.what) {
            return None;
        }

        guard.remove(token).map(|e| e.what)
    }
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or_default()
}

/// The undo key. It lies in the page address, so we take random
/// bytes from the system, not a counter: someone else's key must not be guessable.
fn new_token() -> String {
    let mut raw = [0u8; 12];
    if getrandom::fill(&mut raw).is_err() {
        // No randomness: let the key at least not repeat.
        let stamp = now().to_be_bytes();
        raw[..8].copy_from_slice(&stamp);
    }
    hex::encode(raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn undo_is_taken_once_and_only_by_its_owner() {
        let store = UndoStore::new();
        let token = store
            .remember(1, "undo_archived", 3, Revert::Mail(vec![(Action::Unread, vec![7, 8, 9])]))
            .expect("key issued");

        // Another user neither sees nor takes it.
        assert!(store.offer(2, &token).is_none());
        assert!(store.take(2, &token, is_mail).is_none());

        let offer = store.offer(1, &token).expect("the owner sees the offer");
        assert_eq!(offer.count, 3);

        let Some(Revert::Mail(ops)) = store.take(1, &token, is_mail) else {
            panic!("the owner takes the action");
        };
        assert_eq!(ops.len(), 1);
        // Again, there is nothing left: the emails came back, and returning them
        // a second time would carry them away again.
        assert!(store.take(1, &token, is_mail).is_none());
    }

    #[test]
    fn an_empty_action_gets_no_key() {
        let store = UndoStore::new();
        assert!(store.remember(1, "undo_archived", 0, Revert::Mail(vec![])).is_none());
        assert!(store.remember(1, "book_removed", 2, Revert::People(vec![])).is_none());
        assert!(store.remember(1, "book_removed", 0, Revert::People(vec![(4, true)])).is_none());
    }

    #[test]
    fn a_foreign_kind_of_action_is_not_taken_and_not_lost() {
        let store = UndoStore::new();
        let token = store
            .remember(1, "book_removed", 2, Revert::People(vec![(4, true), (9, false)]))
            .expect("key issued");

        // Mail asked for the address book's key: it has nothing to bring it back with, and
        // the record must wait for whoever can.
        assert!(store.take(1, &token, is_mail).is_none());

        let Some(Revert::People(list)) = store.take(1, &token, |what| matches!(what, Revert::People(_))) else {
            panic!("the book takes its own");
        };
        // The "collected from correspondence" mark travels together with the id.
        assert_eq!(list, vec![(4, true), (9, false)]);
    }

    fn is_mail(what: &Revert) -> bool {
        matches!(what, Revert::Mail(_))
    }
}
