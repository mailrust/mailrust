// SPDX-License-Identifier: AGPL-3.0-only
//! The assistant: the person's keys, the chosen service and model, ready answers.

use anyhow::Result;
use rusqlite::{OptionalExtension, params};

use super::Store;

/// A person's assistant, as it lies in the database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assistant {
    /// Whose service: `anthropic`, `openai`, …; see `assist::PROVIDERS`.
    pub provider: String,
    /// The key, sealed with the master key.
    pub sealed: Vec<u8>,
    pub model: String,
    /// The address of one's own service; the others' are known in advance.
    pub url: String,
}

impl Store {
    pub(crate) fn user_setting(&self, user_id: i64, key: &str) -> Result<Option<String>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT value FROM settings WHERE user_id = ?1 AND key = ?2",
                    params![user_id, key],
                    |row| row.get(0),
                )
                .optional()?)
        })
    }

    pub(crate) fn set_user_setting(&self, user_id: i64, key: &str, value: Option<&str>) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute("DELETE FROM settings WHERE user_id = ?1 AND key = ?2", params![user_id, key])?;
            if let Some(value) = value {
                conn.execute(
                    "INSERT INTO settings (user_id, key, value) VALUES (?1, ?2, ?3)",
                    params![user_id, key, value],
                )?;
            }
            Ok(())
        })
    }

    /// Active people who have such a setting recorded, for background
    /// work that runs on a schedule rather than on request.
    pub(crate) fn users_with_setting(&self, key: &str) -> Result<Vec<i64>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT s.user_id FROM settings s JOIN users u ON u.id = s.user_id
                 WHERE s.key = ?1 AND u.is_active = 1 ORDER BY s.user_id",
            )?;
            let rows = stmt.query_map(params![key], |row| row.get(0))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// Whether to notify about all emails. By default, no: only about
    /// emails from people, as in Gmail. A newsletter that arrived at three at night
    /// must not wake the phone.
    pub fn notify_all(&self, user_id: i64) -> bool {
        self.user_setting(user_id, "notify_all").ok().flatten().as_deref() == Some("1")
    }

    pub fn set_notify_all(&self, user_id: i64, all: bool) -> Result<()> {
        self.set_user_setting(user_id, "notify_all", all.then_some("1"))
    }

    /// Whether to suggest a continuation while typing. By default, no: every
    /// pause in typing is a request to the service, with the email text and at the person's
    /// expense. People turn it on themselves.
    pub fn assist_next(&self, user_id: i64) -> bool {
        self.user_setting(user_id, "assist_next").ok().flatten().as_deref() == Some("1")
    }

    pub fn set_assist_next(&self, user_id: i64, on: bool) -> Result<()> {
        self.set_user_setting(user_id, "assist_next", on.then_some("1"))
    }

    /// Records one call to the assistant: what about, with which model, how it
    /// ended and how many tokens were spent. Only numbers: neither the question nor
    /// the answer stays in the database.
    pub fn note_assist(&self, user_id: i64, what: &str, model: &str, ok: bool, tokens_in: i64, tokens_out: i64) -> Result<()> {
        let now = chrono::Utc::now().timestamp();
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO assist_usage (user_id, hour, what, model, calls, failed, tokens_in, tokens_out)
                 VALUES (?1, ?2, ?3, ?4, 1, ?5, ?6, ?7)
                 ON CONFLICT (user_id, hour, what, model) DO UPDATE SET
                     calls = calls + 1, failed = failed + excluded.failed,
                     tokens_in = tokens_in + excluded.tokens_in, tokens_out = tokens_out + excluded.tokens_out",
                params![user_id, now - now.rem_euclid(3600), what, model.trim(), i64::from(!ok), tokens_in.max(0), tokens_out.max(0)],
            )?;
            Ok(())
        })
    }

    /// The service the person chose for the assistant, even if there is no key
    /// for it yet. If they have not chosen, the one the assistant started with.
    pub fn assistant_provider(&self, user_id: i64) -> String {
        self.user_setting(user_id, "assist_provider")
            .ok()
            .flatten()
            .filter(|id| crate::assist::provider(id).is_some())
            .unwrap_or_else(|| crate::assist::FIRST.to_string())
    }

    /// The sealed service key, if there is one.
    pub fn assistant_key(&self, user_id: i64, provider: &str) -> Result<Option<Vec<u8>>> {
        Ok(self
            .user_setting(user_id, &format!("assist_key:{provider}"))?
            .and_then(|hex| hex::decode(hex).ok()))
    }

    /// The person's assistant: the service, its key (sealed like mailbox
    /// passwords), the model and the address of one's own service. `None` means the chosen
    /// service has no key: the assistant is off.
    pub fn assistant(&self, user_id: i64) -> Result<Option<Assistant>> {
        let provider = self.assistant_provider(user_id);
        let Some(sealed) = self.assistant_key(user_id, &provider)? else {
            return Ok(None);
        };
        Ok(Some(Assistant {
            model: self.assistant_model(user_id, &provider),
            url: self.assistant_url(user_id),
            provider,
            sealed,
        }))
    }

    /// Whether the assistant is ready to work: the chosen service has both a key and
    /// a model. Without a model the assistant's buttons would only make promises.
    pub fn assistant_ready(&self, user_id: i64) -> bool {
        matches!(self.assistant(user_id), Ok(Some(saved)) if !saved.model.trim().is_empty())
    }

    /// Which services have a key. There can be several keys: a person
    /// tries different models and switches between them.
    pub fn assistant_keys(&self, user_id: i64) -> Vec<String> {
        crate::assist::PROVIDERS
            .iter()
            .filter(|p| matches!(self.assistant_key(user_id, p.id), Ok(Some(_))))
            .map(|p| p.id.to_string())
            .collect()
    }

    /// Which model the person chose for this service. Claude has a default
    /// model; the others are empty until the person chooses.
    pub fn assistant_model(&self, user_id: i64, provider: &str) -> String {
        self.user_setting(user_id, &format!("assist_model:{provider}"))
            .ok()
            .flatten()
            .unwrap_or_else(|| {
                if provider == crate::assist::FIRST { crate::assist::DEFAULT_MODEL.to_string() } else { String::new() }
            })
    }

    /// The address of one's own service.
    pub fn assistant_url(&self, user_id: i64) -> String {
        self.user_setting(user_id, "assist_url").ok().flatten().unwrap_or_default()
    }

    /// The models the service named for the key last time, so as to
    /// offer them in the settings without asking again.
    pub fn assistant_models(&self, user_id: i64, provider: &str) -> Vec<String> {
        self.user_setting(user_id, &format!("assist_models:{provider}"))
            .ok()
            .flatten()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default()
    }

    pub fn set_assistant_models(&self, user_id: i64, provider: &str, models: &[String]) -> Result<()> {
        let value = serde_json::to_string(models)?;
        self.set_user_setting(user_id, &format!("assist_models:{provider}"), Some(&value))
    }

    /// Records the service key (already sealed), the model and the address, and
    /// makes this service the one the assistant uses. `None` instead of
    /// a key keeps the previous key.
    pub fn set_assistant(
        &self,
        user_id: i64,
        provider: &str,
        sealed: Option<&[u8]>,
        model: &str,
        url: Option<&str>,
    ) -> Result<()> {
        if let Some(sealed) = sealed {
            self.set_user_setting(user_id, &format!("assist_key:{provider}"), Some(&hex::encode(sealed)))?;
        }
        self.set_user_setting(user_id, &format!("assist_model:{provider}"), Some(model))?;
        if let Some(url) = url {
            self.set_user_setting(user_id, "assist_url", Some(url))?;
        }
        self.use_assistant(user_id, provider)
    }

    /// Switches the assistant to another service. What is ready (summaries,
    /// translations) stays: it is already written, and whose model wrote it does not matter.
    pub fn use_assistant(&self, user_id: i64, provider: &str) -> Result<()> {
        self.set_user_setting(user_id, "assist_provider", Some(provider))
    }

    /// Removes a service key. If it was the last key, everything the assistant
    /// managed to write goes with it: without a key it is as if it never existed.
    pub fn drop_assistant(&self, user_id: i64, provider: &str) -> Result<()> {
        self.set_user_setting(user_id, &format!("assist_key:{provider}"), None)?;
        self.set_user_setting(user_id, &format!("assist_models:{provider}"), None)?;

        let left = self.assistant_keys(user_id);
        // The key of the service in use was removed: take another one that
        // has a key.
        if self.assistant_provider(user_id) == provider {
            if let Some(next) = left.first() {
                self.use_assistant(user_id, next)?;
            }
        }
        if !left.is_empty() {
            return Ok(());
        }
        self.with_conn(|conn| {
            conn.execute("DELETE FROM briefs WHERE user_id = ?1", params![user_id])?;
            conn.execute("DELETE FROM assist_cache WHERE user_id = ?1", params![user_id])?;
            Ok(())
        })
    }

    /// A ready assistant answer, if it was already computed from the same data.
    ///
    /// `stamp` says what it was computed from: an email was added to the conversation, the language
    /// changed, and the mark is different, so the previous answer does not fit.
    pub fn assist_cached(&self, user_id: i64, kind: &str, ref_id: i64, stamp: &str) -> Result<Option<String>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT text FROM assist_cache
                     WHERE user_id = ?1 AND kind = ?2 AND ref_id = ?3 AND stamp = ?4",
                    params![user_id, kind, ref_id, stamp],
                    |row| row.get(0),
                )
                .optional()?)
        })
    }

    pub fn put_assist_cached(
        &self,
        user_id: i64,
        kind: &str,
        ref_id: i64,
        stamp: &str,
        text: &str,
        model: &str,
    ) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO assist_cache (user_id, kind, ref_id, stamp, text, model, created_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7)
                 ON CONFLICT (user_id, kind, ref_id) DO UPDATE SET
                     stamp = excluded.stamp, text = excluded.text, model = excluded.model,
                     created_at = excluded.created_at",
                params![user_id, kind, ref_id, stamp, text, model, chrono::Utc::now().timestamp()],
            )?;
            Ok(())
        })
    }

    /// Email text from the search index, without going to disk. Needed
    /// where there are many emails and the beginning of each is enough: the daily summary.
    pub fn indexed_text(&self, ids: &[i64]) -> Result<std::collections::HashMap<i64, String>> {
        let mut out = std::collections::HashMap::new();
        if ids.is_empty() {
            return Ok(out);
        }
        let places = vec!["?"; ids.len()].join(",");
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT rowid, body FROM messages_fts WHERE rowid IN ({places})"
            ))?;
            let rows = stmt.query_map(rusqlite::params_from_iter(ids.iter()), |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })?;
            for row in rows {
                let (id, body) = row?;
                out.insert(id, body);
            }
            Ok(out)
        })
    }

    /// A ready summary of an email, if one was already made.
    pub fn brief_of(&self, user_id: i64, message_id: i64) -> Result<Option<String>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT text FROM briefs WHERE user_id = ?1 AND message_id = ?2",
                    params![user_id, message_id],
                    |row| row.get(0),
                )
                .optional()?)
        })
    }

    pub fn put_brief(&self, user_id: i64, message_id: i64, text: &str, model: &str) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO briefs (message_id, user_id, text, model, created_at) VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT (message_id, user_id) DO UPDATE SET
                     text = excluded.text, model = excluded.model, created_at = excluded.created_at",
                params![message_id, user_id, text, model, chrono::Utc::now().timestamp()],
            )?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::models::Role;

    #[test]
    fn each_person_has_their_own_assistant_key_and_model() {
        let store = Store::open_in_memory().unwrap();
        let derek = store.create_user("derek", "long-enough-pass", Role::Admin).unwrap();
        let guest = store.create_user("guest", "long-enough-pass", Role::User).unwrap();

        assert!(store.assistant(derek).unwrap().is_none());
        assert_eq!(store.assistant_provider(derek), "anthropic");
        assert_eq!(store.assistant_model(derek, "anthropic"), crate::assist::DEFAULT_MODEL);
        // Other services have no default model: we do not remember the names.
        assert_eq!(store.assistant_model(derek, "openai"), "");

        store.set_assistant(derek, "anthropic", Some(b"sealed-bytes"), "claude-opus-5-5", None).unwrap();
        let got = store.assistant(derek).unwrap().unwrap();
        assert_eq!((got.provider.as_str(), got.sealed.as_slice(), got.model.as_str()),
                   ("anthropic", b"sealed-bytes".as_slice(), "claude-opus-5-5"));
        // The neighbour has no assistant: the key is not shared.
        assert!(store.assistant(guest).unwrap().is_none());

        // The model can be changed without entering the key again.
        store.set_assistant(derek, "anthropic", None, "claude-haiku-4-5-20251001", None).unwrap();
        let got = store.assistant(derek).unwrap().unwrap();
        assert_eq!((got.sealed.as_slice(), got.model.as_str()), (b"sealed-bytes".as_slice(), "claude-haiku-4-5-20251001"));

        // The key was removed: no assistant, but the chosen model is remembered.
        store.drop_assistant(derek, "anthropic").unwrap();
        assert!(store.assistant(derek).unwrap().is_none());
        assert_eq!(store.assistant_model(derek, "anthropic"), "claude-haiku-4-5-20251001");
    }

    #[test]
    fn keys_of_different_services_lie_side_by_side_and_the_chosen_one_works() {
        let store = Store::open_in_memory().unwrap();
        let derek = store.create_user("derek", "long-enough-pass", Role::Admin).unwrap();

        store.set_assistant(derek, "anthropic", Some(b"claude-key"), "claude-sonnet-5-5", None).unwrap();
        store.set_assistant(derek, "openai", Some(b"gpt-key"), "gpt-x", None).unwrap();
        store.set_assistant(derek, "custom", Some(b""), "local-model", Some("https://llm.example.com/v1")).unwrap();
        assert_eq!(store.assistant_keys(derek), vec!["anthropic", "openai", "custom"]);

        // The last saved one works; only one's own service has an address.
        let got = store.assistant(derek).unwrap().unwrap();
        assert_eq!((got.provider.as_str(), got.model.as_str(), got.url.as_str()),
                   ("custom", "local-model", "https://llm.example.com/v1"));
        assert!(got.sealed.is_empty(), "one's own service may stand without a key");

        // Switched: each has its own key and model.
        store.use_assistant(derek, "openai").unwrap();
        let got = store.assistant(derek).unwrap().unwrap();
        assert_eq!((got.provider.as_str(), got.sealed.as_slice(), got.model.as_str()), ("openai", b"gpt-key".as_slice(), "gpt-x"));

        // The service's model list is remembered until the next key check.
        store.set_assistant_models(derek, "openai", &["gpt-x".into(), "gpt-y".into()]).unwrap();
        assert_eq!(store.assistant_models(derek, "openai"), vec!["gpt-x", "gpt-y"]);
        assert!(store.assistant_models(derek, "gemini").is_empty());

        // A ready answer lies there while at least one key does.
        store.put_assist_cached(derek, "translate", 7, "ru", "translation", "gpt-x").unwrap();
        assert_eq!(store.assist_cached(derek, "translate", 7, "ru").unwrap().as_deref(), Some("translation"));
        // For other data it is no longer the one.
        assert!(store.assist_cached(derek, "translate", 7, "en").unwrap().is_none());

        // The key of the service in use was removed: another one works.
        store.drop_assistant(derek, "openai").unwrap();
        assert_eq!(store.assistant(derek).unwrap().unwrap().provider, "anthropic");
        assert!(store.assistant_models(derek, "openai").is_empty());
        assert!(store.assist_cached(derek, "translate", 7, "ru").unwrap().is_some());

        // The last one was removed: no assistant, and nothing it wrote either.
        store.drop_assistant(derek, "anthropic").unwrap();
        store.drop_assistant(derek, "custom").unwrap();
        assert!(store.assistant(derek).unwrap().is_none());
        assert!(store.assist_cached(derek, "translate", 7, "ru").unwrap().is_none());
    }

    #[test]
    fn a_service_we_do_not_know_is_not_chosen() {
        let store = Store::open_in_memory().unwrap();
        let derek = store.create_user("derek", "long-enough-pass", Role::Admin).unwrap();
        // The database may still hold the name of a service removed from the program.
        store.set_user_setting(derek, "assist_provider", Some("skynet")).unwrap();
        assert_eq!(store.assistant_provider(derek), "anthropic");
    }
}
