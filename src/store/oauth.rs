// SPDX-License-Identifier: AGPL-3.0-only
//! Passwordless sign-in tokens and the details of the apps they are issued to.
//!
//! The long token is the same as a mailbox password, only revocable: it is stored
//! sealed, never handed out, never written to logs. The short one sits
//! in place of the mailbox password (`accounts.imap_secret`, `smtp_secret`), and everything
//! that connects to the server takes it from where it used to take the password.

use anyhow::Result;
use rusqlite::{OptionalExtension, params};

use super::Store;
use crate::crypto::MasterKey;

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// An app registered with the service: permission is asked on its behalf.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct App {
    pub client_id: String,
    pub client_secret: String,
    /// The Microsoft tenant: `common` means any accounts, otherwise the id
    /// or name of the organisation's tenant. Not used for Google.
    pub tenant: String,
}

/// What is known about a mailbox's permission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grant {
    pub account_id: i64,
    pub provider: String,
    pub expires_at: i64,
    /// Why the token did not refresh; empty means it refreshes.
    pub failed: String,
}

impl Store {
    // ── Apps ──────────────────────────────────────────────────────

    /// The service app's details. `None` means sign-in through it is not set up.
    pub fn oauth_app(&self, key: &MasterKey, provider: &str) -> Result<Option<App>> {
        let Some(client_id) = self.global_setting(&format!("oauth_id:{provider}"))?.filter(|id| !id.trim().is_empty()) else {
            return Ok(None);
        };
        let Some(sealed) = self.global_setting(&format!("oauth_secret:{provider}"))? else {
            return Ok(None);
        };
        let client_secret = key.open_str(&hex::decode(sealed.trim())?)?;
        let tenant = self.global_setting(&format!("oauth_tenant:{provider}"))?.unwrap_or_default();
        Ok(Some(App { client_id, client_secret, tenant }))
    }

    /// Whether sign-in through the service is set up, without decrypting the secret.
    pub fn oauth_ready(&self, provider: &str) -> bool {
        matches!(self.global_setting(&format!("oauth_id:{provider}")), Ok(Some(id)) if !id.trim().is_empty())
            && matches!(self.global_setting(&format!("oauth_secret:{provider}")), Ok(Some(_)))
    }

    /// The app id and tenant: what can be shown on
    /// screen. The secret is never sent back to the page.
    pub fn oauth_app_shown(&self, provider: &str) -> (String, String) {
        (
            self.global_setting(&format!("oauth_id:{provider}")).ok().flatten().unwrap_or_default(),
            self.global_setting(&format!("oauth_tenant:{provider}")).ok().flatten().unwrap_or_default(),
        )
    }

    /// Saves the app's details. An empty secret keeps the old one:
    /// the field on the page is always empty, and saving the id must not
    /// erase the secret.
    pub fn set_oauth_app(&self, key: &MasterKey, provider: &str, app: &App) -> Result<()> {
        let client_id = app.client_id.trim();
        anyhow::ensure!(!client_id.is_empty(), crate::i18n::told("told_oauth_app"));
        let secret = app.client_secret.trim();
        if secret.is_empty() {
            anyhow::ensure!(
                self.global_setting(&format!("oauth_secret:{provider}"))?.is_some(),
                crate::i18n::told("told_oauth_app")
            );
        } else {
            self.set_global_setting(&format!("oauth_secret:{provider}"), Some(&hex::encode(key.seal_str(secret)?)))?;
        }
        self.set_global_setting(&format!("oauth_id:{provider}"), Some(client_id))?;
        let tenant = app.tenant.trim();
        self.set_global_setting(&format!("oauth_tenant:{provider}"), (!tenant.is_empty()).then_some(tenant))?;
        Ok(())
    }

    /// Removes the app: new mailboxes cannot be connected through the service, and the tokens
    /// of already connected ones stop refreshing.
    pub fn drop_oauth_app(&self, provider: &str) -> Result<()> {
        for name in ["oauth_id", "oauth_secret", "oauth_tenant"] {
            self.set_global_setting(&format!("{name}:{provider}"), None)?;
        }
        Ok(())
    }

    // ── Mailbox tokens ─────────────────────────────────────────────────────

    /// Saves a mailbox's tokens: the short one in place of the password, the long one and the expiry
    /// next to it. There may be no long one: the service does not send it every time,
    /// then the old one stays.
    pub fn save_oauth_tokens(
        &self,
        key: &MasterKey,
        account_id: i64,
        provider: &str,
        access: &str,
        refresh: Option<&str>,
        expires_at: i64,
    ) -> Result<()> {
        let access = key.seal_str(access)?;
        let refresh = refresh.filter(|token| !token.is_empty()).map(|token| key.seal_str(token)).transpose()?;
        self.with_conn(|conn| {
            let tx = conn.unchecked_transaction()?;
            tx.execute(
                "UPDATE accounts SET imap_secret = ?2, smtp_secret = ?2, auth = ?3, last_error = NULL WHERE id = ?1",
                params![account_id, access, provider],
            )?;
            match refresh {
                Some(refresh) => {
                    tx.execute(
                        "INSERT INTO oauth_tokens (account_id, provider, refresh, expires_at, failed, updated_at)
                         VALUES (?1, ?2, ?3, ?4, '', ?5)
                         ON CONFLICT (account_id) DO UPDATE SET provider = excluded.provider, refresh = excluded.refresh,
                             expires_at = excluded.expires_at, failed = '', updated_at = excluded.updated_at",
                        params![account_id, provider, refresh, expires_at, now()],
                    )?;
                }
                None => {
                    let known = tx.execute(
                        "UPDATE oauth_tokens SET expires_at = ?2, failed = '', updated_at = ?3 WHERE account_id = ?1",
                        params![account_id, expires_at, now()],
                    )?;
                    anyhow::ensure!(known == 1, "the service sent no long token, and there is no old one");
                }
            }
            tx.commit()?;
            Ok(())
        })
    }

    /// Mailboxes whose short token ends before the given minute: service,
    /// mailbox and long token. Those who have to sign in again are not here:
    /// there is no point knocking with a revoked token.
    pub fn oauth_due(&self, key: &MasterKey, before: i64) -> Result<Vec<(i64, String, String)>> {
        let rows: Vec<(i64, String, Vec<u8>)> = self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT account_id, provider, refresh FROM oauth_tokens WHERE failed = '' AND expires_at < ?1 ORDER BY expires_at",
            )?;
            let rows = stmt.query_map(params![before], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })?;
        rows.into_iter().map(|(id, provider, sealed)| Ok((id, provider, key.open_str(&sealed)?))).collect()
    }

    /// Refreshing the token failed for good: the permission was revoked.
    pub fn oauth_failed(&self, account_id: i64, why: &str) -> Result<()> {
        let why: String = why.chars().take(300).collect();
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE oauth_tokens SET failed = ?2, updated_at = ?3 WHERE account_id = ?1",
                params![account_id, if why.is_empty() { "revoked" } else { why.as_str() }, now()],
            )?;
            Ok(())
        })
    }

    /// A mailbox's permission; `None` means the mailbox signs in with a password.
    pub fn oauth_grant(&self, account_id: i64) -> Result<Option<Grant>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT account_id, provider, expires_at, failed FROM oauth_tokens WHERE account_id = ?1",
                    params![account_id],
                    |row| Ok(Grant { account_id: row.get(0)?, provider: row.get(1)?, expires_at: row.get(2)?, failed: row.get(3)? }),
                )
                .optional()?)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::models::{Role, Security};
    use crate::store::users::NewAccount;

    fn stand() -> (Store, MasterKey, i64, i64) {
        let store = Store::open_in_memory().unwrap();
        let key = MasterKey::for_tests();
        let user = store.create_user("derek", "long-enough-pass", Role::Admin).unwrap();
        let account = store
            .create_account(
                &key,
                &NewAccount {
                    user_id: user,
                    label: "Gmail".into(),
                    email: "derek@gmail.test".into(),
                    color: "#000000".into(),
                    imap_host: "imap.gmail.test".into(),
                    imap_port: 993,
                    imap_security: Security::Tls,
                    imap_user: "derek@gmail.test".into(),
                    imap_password: String::new(),
                    smtp_host: "smtp.gmail.test".into(),
                    smtp_port: 465,
                    smtp_security: Security::Tls,
                    smtp_user: "derek@gmail.test".into(),
                    smtp_password: String::new(),
                    imap_trust: None,
                    smtp_trust: None,
                },
            )
            .unwrap();
        (store, key, user, account)
    }

    #[test]
    fn a_service_app_is_stored_with_a_sealed_secret() {
        let (store, key, _, _) = stand();
        assert!(store.oauth_app(&key, "google").unwrap().is_none());
        assert!(!store.oauth_ready("google"));

        // An app cannot be created without a secret.
        let bare = App { client_id: "id-1".into(), ..Default::default() };
        assert!(store.set_oauth_app(&key, "google", &bare).is_err());
        assert!(store.set_oauth_app(&key, "google", &App { client_secret: "s".into(), ..Default::default() }).is_err());

        let app = App { client_id: " id-1 ".into(), client_secret: " secret-1 ".into(), tenant: String::new() };
        store.set_oauth_app(&key, "google", &app).unwrap();
        assert!(store.oauth_ready("google") && !store.oauth_ready("microsoft"));
        assert_eq!(store.oauth_app(&key, "google").unwrap(), Some(App { client_id: "id-1".into(), client_secret: "secret-1".into(), tenant: String::new() }));
        // The secret is not stored in the database as plain text.
        let stored = store.global_setting("oauth_secret:google").unwrap().unwrap();
        assert!(!stored.contains("secret-1"));

        // Saving without a secret changes the id and tenant, the secret stays.
        store.set_oauth_app(&key, "google", &App { client_id: "id-2".into(), client_secret: String::new(), tenant: "contoso".into() }).unwrap();
        let again = store.oauth_app(&key, "google").unwrap().unwrap();
        assert_eq!((again.client_id.as_str(), again.client_secret.as_str(), again.tenant.as_str()), ("id-2", "secret-1", "contoso"));
        assert_eq!(store.oauth_app_shown("google"), ("id-2".to_string(), "contoso".to_string()));

        store.drop_oauth_app("google").unwrap();
        assert!(store.oauth_app(&key, "google").unwrap().is_none() && !store.oauth_ready("google"));
    }

    #[test]
    fn mailbox_tokens_short_in_place_of_the_password_long_next_to_it() {
        let (store, key, _, account) = stand();
        let at = now();
        assert!(store.oauth_grant(account).unwrap().is_none());
        // The first time without a long token there is nothing to save.
        assert!(store.save_oauth_tokens(&key, account, "google", "access-1", None, at + 3600).is_err());

        store.save_oauth_tokens(&key, account, "google", "access-1", Some("refresh-1"), at + 3600).unwrap();
        assert_eq!(store.imap_password(&key, account).unwrap(), "access-1");
        assert_eq!(store.smtp_password(&key, account).unwrap(), "access-1");
        let grant = store.oauth_grant(account).unwrap().unwrap();
        assert_eq!((grant.provider.as_str(), grant.expires_at, grant.failed.as_str()), ("google", at + 3600, ""));
        let box_ = store.all_accounts().unwrap().pop().unwrap();
        assert_eq!(box_.auth, "google");

        // Time to refresh: when less than the given time is left before expiry.
        assert!(store.oauth_due(&key, at + 600).unwrap().is_empty());
        assert_eq!(store.oauth_due(&key, at + 4000).unwrap(), vec![(account, "google".to_string(), "refresh-1".to_string())]);

        // Refreshed: the service sent only a short one: the long one stays.
        store.save_oauth_tokens(&key, account, "google", "access-2", None, at + 7200).unwrap();
        assert_eq!(store.imap_password(&key, account).unwrap(), "access-2");
        assert_eq!(store.oauth_due(&key, at + 9000).unwrap()[0].2, "refresh-1");
        // It sent a long one too (Microsoft does): it replaces the old one.
        store.save_oauth_tokens(&key, account, "google", "access-3", Some("refresh-2"), at + 7200).unwrap();
        assert_eq!(store.oauth_due(&key, at + 9000).unwrap()[0].2, "refresh-2");

        // The permission was revoked: no more knocking until the person signs in again.
        store.oauth_failed(account, "invalid_grant: Token has been expired or revoked.").unwrap();
        assert!(store.oauth_due(&key, at + 9000).unwrap().is_empty());
        assert!(store.oauth_grant(account).unwrap().unwrap().failed.starts_with("invalid_grant"));
        store.save_oauth_tokens(&key, account, "google", "access-4", Some("refresh-3"), at + 3600).unwrap();
        assert_eq!(store.oauth_grant(account).unwrap().unwrap().failed, "");

        // No token is stored in the database as plain text.
        let leaked: i64 = store
            .with_conn(|conn| {
                Ok(conn.query_row(
                    "SELECT (SELECT count(*) FROM oauth_tokens WHERE cast(refresh AS TEXT) LIKE '%refresh-%')
                          + (SELECT count(*) FROM accounts WHERE cast(imap_secret AS TEXT) LIKE '%access-%')",
                    [],
                    |row| row.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(leaked, 0);
    }
}
