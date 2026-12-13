// SPDX-License-Identifier: LicenseRef-mailrust-EE
//! Single sign-on: the identity service settings and the links of people to its
//! accounts.
//!
//! The settings live where the Google and Microsoft app details are, in
//! the installation's shared settings; the app secret is sealed with the master key and
//! never sent back to the page.

use anyhow::Result;
use rusqlite::{OptionalExtension, params};

use super::Store;
use crate::crypto::MasterKey;
use crate::sso::Setup;

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// A person's link to an identity service account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    pub subject: String,
    pub email: String,
    pub linked_at: i64,
    pub last_used_at: Option<i64>,
}

/// What can be shown on screen from the settings. No secret here.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Shown {
    pub issuer: String,
    pub client_id: String,
    pub label: String,
    pub domains: Vec<String>,
    pub join: bool,
    /// Sign-in is fully set up: there is the service address, the app and its secret.
    pub ready: bool,
}

const KEYS: [&str; 6] = ["sso_issuer", "sso_id", "sso_secret", "sso_label", "sso_domains", "sso_join"];

impl Store {
    fn sso_value(&self, key: &str) -> String {
        self.global_setting(key).ok().flatten().unwrap_or_default().trim().to_string()
    }

    /// The settings without the secret, for screens.
    pub fn sso_shown(&self) -> Shown {
        let issuer = self.sso_value("sso_issuer");
        let client_id = self.sso_value("sso_id");
        let ready = !issuer.is_empty() && !client_id.is_empty() && matches!(self.global_setting("sso_secret"), Ok(Some(_)));
        Shown {
            label: Some(self.sso_value("sso_label")).filter(|label| !label.is_empty()).unwrap_or_else(|| label_of(&issuer)),
            domains: crate::sso::clean_domains(&self.sso_value("sso_domains")),
            join: self.sso_value("sso_join") == "1",
            issuer,
            client_id,
            ready,
        }
    }

    /// The full settings, with the secret. `None` means single sign-on is not set up.
    pub fn sso_setup(&self, key: &MasterKey) -> Result<Option<Setup>> {
        let shown = self.sso_shown();
        if !shown.ready {
            return Ok(None);
        }
        let Some(sealed) = self.global_setting("sso_secret")? else {
            return Ok(None);
        };
        let client_secret = key.open_str(&hex::decode(sealed.trim())?)?;
        Ok(Some(Setup { issuer: shown.issuer, client_id: shown.client_id, client_secret, label: shown.label, domains: shown.domains, join: shown.join }))
    }

    /// Saves the settings. An empty secret keeps the old one: the field on
    /// the page is always empty. Returns whether the service changed: then
    /// the earlier links are removed: people's ids are different at the new service.
    pub fn set_sso(&self, key: &MasterKey, setup: &Setup) -> Result<bool> {
        let issuer = crate::sso::clean_issuer(&setup.issuer)?;
        let client_id = setup.client_id.trim();
        anyhow::ensure!(!client_id.is_empty(), crate::i18n::told("told_sso_setup"));
        let secret = setup.client_secret.trim();
        anyhow::ensure!(!secret.is_empty() || matches!(self.global_setting("sso_secret"), Ok(Some(_))), crate::i18n::told("told_sso_setup"));
        // People may be created by address only when it is named whose
        // addresses we trust: otherwise anyone with a sign-in at this service
        // would get an account.
        anyhow::ensure!(!setup.join || !setup.domains.is_empty(), crate::i18n::told("told_sso_join"));

        let changed = {
            let before = self.sso_value("sso_issuer");
            !before.is_empty() && before != issuer
        };
        if !secret.is_empty() {
            self.set_global_setting("sso_secret", Some(&hex::encode(key.seal_str(secret)?)))?;
        }
        self.set_global_setting("sso_issuer", Some(&issuer))?;
        self.set_global_setting("sso_id", Some(client_id))?;
        let label: String = setup.label.trim().chars().take(40).collect();
        self.set_global_setting("sso_label", (!label.is_empty()).then_some(label.as_str()))?;
        let domains = setup.domains.join(",");
        self.set_global_setting("sso_domains", (!domains.is_empty()).then_some(domains.as_str()))?;
        self.set_global_setting("sso_join", setup.join.then_some("1"))?;
        if changed {
            self.with_conn(|conn| Ok(conn.execute("DELETE FROM sso_links", [])?))?;
        }
        Ok(changed)
    }

    /// Removes single sign-on together with the links: signing in through the service is no longer
    /// possible, passwords and passkeys stay.
    pub fn drop_sso(&self) -> Result<()> {
        for name in KEYS {
            self.set_global_setting(name, None)?;
        }
        self.with_conn(|conn| Ok(conn.execute("DELETE FROM sso_links", [])?))?;
        Ok(())
    }

    /// What a person is linked to.
    pub fn sso_link(&self, user_id: i64) -> Result<Option<Link>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row("SELECT subject, email, linked_at, last_used_at FROM sso_links WHERE user_id = ?1", params![user_id], |row| {
                    Ok(Link { subject: row.get(0)?, email: row.get(1)?, linked_at: row.get(2)?, last_used_at: row.get(3)? })
                })
                .optional()?)
        })
    }

    /// Whose id this is at the identity service.
    pub fn sso_owner(&self, subject: &str) -> Result<Option<i64>> {
        self.with_conn(|conn| Ok(conn.query_row("SELECT user_id FROM sso_links WHERE subject = ?1", params![subject], |row| row.get(0)).optional()?))
    }

    /// Links a person to a service account. One service account
    /// is one person: someone else's link cannot be taken over, one's own can be
    /// replaced.
    pub fn link_sso(&self, user_id: i64, subject: &str, email: &str) -> Result<()> {
        anyhow::ensure!(!subject.trim().is_empty(), crate::i18n::told("told_sso_token"));
        self.with_conn(|conn| {
            let taken: Option<i64> = conn.query_row("SELECT user_id FROM sso_links WHERE subject = ?1", params![subject], |row| row.get(0)).optional()?;
            anyhow::ensure!(taken.is_none_or(|owner| owner == user_id), crate::i18n::told("told_sso_taken"));
            conn.execute(
                "INSERT INTO sso_links (user_id, subject, email, linked_at) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (user_id) DO UPDATE SET subject = excluded.subject, email = excluded.email, linked_at = excluded.linked_at, last_used_at = NULL",
                params![user_id, subject, email, now()],
            )?;
            Ok(())
        })
    }

    /// Signed in through the service: remember when.
    pub fn touch_sso(&self, user_id: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute("UPDATE sso_links SET last_used_at = ?1 WHERE user_id = ?2", params![now(), user_id])?;
            Ok(())
        })
    }

    /// How many people are linked, for the console.
    pub fn sso_linked(&self) -> Result<i64> {
        self.with_conn(|conn| Ok(conn.query_row("SELECT count(*) FROM sso_links", [], |row| row.get(0))?))
    }

    /// Unlinks a person. Returns whether they were linked.
    pub fn unlink_sso(&self, user_id: i64) -> Result<bool> {
        self.with_conn(|conn| Ok(conn.execute("DELETE FROM sso_links WHERE user_id = ?1", params![user_id])? == 1))
    }

    /// A person with this sign-in name, regardless of case: the address in
    /// the ID token arrives lowercased, while it could have been saved any way.
    pub fn user_named(&self, login: &str) -> Result<Option<i64>> {
        self.with_conn(|conn| Ok(conn.query_row("SELECT id FROM users WHERE lower(login) = lower(?1)", params![login.trim()], |row| row.get(0)).optional()?))
    }
}

/// What to write on the button if the administrator did not name the service: its name from
/// the address.
fn label_of(issuer: &str) -> String {
    issuer.split_once("://").map(|(_, rest)| rest).unwrap_or(issuer).split('/').next().unwrap_or_default().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::models::Role;

    fn setup() -> Setup {
        Setup {
            issuer: "https://id.corp.example/realms/main/".into(),
            client_id: " mailrust ".into(),
            client_secret: "s3cret".into(),
            label: String::new(),
            domains: vec!["corp.example".into()],
            join: true,
        }
    }

    #[test]
    fn settings_are_kept_without_the_secret_in_view() {
        let store = Store::open_in_memory().unwrap();
        let key = MasterKey::for_tests();
        assert!(!store.sso_shown().ready && store.sso_setup(&key).unwrap().is_none());

        assert!(!store.set_sso(&key, &setup()).unwrap(), "the first setup is not a change of service");
        let shown = store.sso_shown();
        assert_eq!((shown.issuer.as_str(), shown.client_id.as_str(), shown.label.as_str(), shown.join, shown.ready),
                   ("https://id.corp.example/realms/main", "mailrust", "id.corp.example", true, true));
        assert_eq!(shown.domains, vec!["corp.example"]);
        let held = store.sso_setup(&key).unwrap().unwrap();
        assert_eq!((held.client_secret.as_str(), held.issuer.as_str()), ("s3cret", "https://id.corp.example/realms/main"));
        // The secret is sealed in the database.
        let sealed = store.global_setting("sso_secret").unwrap().unwrap();
        assert!(!sealed.contains("s3cret") && hex::decode(&sealed).is_ok());

        // An empty secret on save keeps the old one.
        store.set_sso(&key, &Setup { client_secret: String::new(), label: "Corporate sign-in".into(), ..setup() }).unwrap();
        assert_eq!(store.sso_setup(&key).unwrap().unwrap().client_secret, "s3cret");
        assert_eq!(store.sso_shown().label, "Corporate sign-in");

        // What is not accepted.
        assert!(store.set_sso(&key, &Setup { issuer: "http://id.corp.example".into(), ..setup() }).is_err(), "a service without TLS");
        assert!(store.set_sso(&key, &Setup { client_id: " ".into(), ..setup() }).is_err());
        assert!(store.set_sso(&key, &Setup { domains: Vec::new(), ..setup() }).is_err(), "creating people without named domains");
        assert!(store.set_sso(&key, &Setup { domains: Vec::new(), join: false, ..setup() }).is_ok());
        let fresh = Store::open_in_memory().unwrap();
        assert!(fresh.set_sso(&key, &Setup { client_secret: String::new(), ..setup() }).is_err(), "the first time without a secret");

        store.drop_sso().unwrap();
        assert!(!store.sso_shown().ready && store.sso_shown().issuer.is_empty() && store.global_setting("sso_secret").unwrap().is_none());
    }

    #[test]
    fn one_link_per_person_and_per_service_account() {
        let store = Store::open_in_memory().unwrap();
        let key = MasterKey::for_tests();
        let derek = store.create_user("derek", "long-enough-pass", Role::Admin).unwrap();
        let olga = store.create_user("Olga@Corp.Example", "long-enough-pass", Role::User).unwrap();
        store.set_sso(&key, &setup()).unwrap();

        store.link_sso(derek, "sub-1", "derek@corp.example").unwrap();
        let link = store.sso_link(derek).unwrap().unwrap();
        assert_eq!((link.subject.as_str(), link.email.as_str(), link.last_used_at), ("sub-1", "derek@corp.example", None));
        assert_eq!(store.sso_owner("sub-1").unwrap(), Some(derek));
        assert_eq!(store.sso_owner("sub-9").unwrap(), None);

        // Someone else's service account cannot be taken over; one's own link can be replaced.
        assert!(store.link_sso(olga, "sub-1", "x@corp.example").is_err());
        assert!(store.link_sso(olga, " ", "x@corp.example").is_err());
        store.link_sso(olga, "sub-2", "olga@corp.example").unwrap();
        store.touch_sso(derek).unwrap();
        assert!(store.sso_link(derek).unwrap().unwrap().last_used_at.is_some());
        store.link_sso(derek, "sub-3", "d@corp.example").unwrap();
        assert_eq!((store.sso_owner("sub-1").unwrap(), store.sso_owner("sub-3").unwrap(), store.sso_link(derek).unwrap().unwrap().last_used_at), (None, Some(derek), None));
        store.link_sso(derek, "sub-3", "d@corp.example").unwrap();

        // The sign-in name is looked up regardless of case.
        assert_eq!(store.user_named("olga@corp.example").unwrap(), Some(olga));
        assert_eq!(store.user_named("nobody@corp.example").unwrap(), None);

        assert!(store.unlink_sso(olga).unwrap() && !store.unlink_sso(olga).unwrap());
        assert!(store.sso_owner("sub-2").unwrap().is_none());

        // The service changed: people's ids differ at the new one, the links are removed.
        store.link_sso(olga, "sub-2", "olga@corp.example").unwrap();
        assert!(!store.set_sso(&key, &setup()).unwrap(), "the same service: the links stay");
        assert!(store.sso_link(olga).unwrap().is_some());
        assert!(store.set_sso(&key, &Setup { issuer: "https://login.other.example".into(), ..setup() }).unwrap());
        assert!(store.sso_link(olga).unwrap().is_none() && store.sso_link(derek).unwrap().is_none());

        // The person was deleted: their link is gone; single sign-on removed: nobody's is left.
        store.link_sso(olga, "sub-5", "").unwrap();
        store.link_sso(derek, "sub-6", "").unwrap();
        store.delete_user(olga).unwrap();
        assert!(store.sso_owner("sub-5").unwrap().is_none());
        store.drop_sso().unwrap();
        assert!(store.sso_owner("sub-6").unwrap().is_none());
    }
}
