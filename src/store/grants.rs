// SPDX-License-Identifier: LicenseRef-mailrust-EE
//! Agent sign-in over OAuth: programs that sign in to mailrust by themselves
//! (claude.ai, ChatGPT, Claude Code, Cursor), their exchange codes and tokens.
//! The conversation with programs is in `crate::mcp::auth`; here is what of it
//! is remembered.
//!
//! The agent itself is ordinary (`store::agents`, kind `oauth`): rights, mailboxes,
//! the email limit and revocation are the same as for an agent with a key. Here is only what
//! it signs in with:
//! - the program (`agent_clients`): registered itself (DCR) or named itself by
//!   the address of its metadata document (CIMD);
//! - the exchange code (`agent_codes`): lives minutes, is good once and
//!   only with the PKCE secret it was issued for;
//! - tokens (`agent_tokens`): a short one for an hour (the agent goes to
//!   `/mcp` with it) and a long one (to exchange for a new pair). On exchange the long one
//!   is replaced with a new one; a replaced one presented again was stolen: the
//!   whole chain is revoked, and the program will have to ask the person again.
//!
//! There are no tokens, codes or secrets in the database: only fingerprints.

use anyhow::Result;
use rusqlite::{OptionalExtension, params};
use sha2::{Digest, Sha256};

use super::Store;
use super::agents::{AGENT, AGENTS_MAX, Agent, Rights, row_to_agent};
use super::apikeys::digest;
use super::outreach::new_token;

/// Token prefixes: they show what it is if a token surfaces somewhere.
pub const ACCESS_PREFIX: &str = "mrt_";
pub const REFRESH_PREFIX: &str = "mrr_";
const CLIENT_PREFIX: &str = "mrc_";
const SECRET_PREFIX: &str = "mrs_";

/// A short token: an hour.
pub const ACCESS_TTL: i64 = 3600;
/// A long one: ninety days from the last exchange.
pub const REFRESH_TTL: i64 = 90 * 86_400;
/// An exchange code: five minutes.
pub const CODE_TTL: i64 = 300;
/// A replaced long token stays good for another minute: the program may not have
/// received the answer to the exchange and asked a second time.
pub const REUSE_GRACE: i64 = 60;
/// How many programs may register from one address per hour.
pub const REGISTER_PER_HOUR: i64 = 20;
/// How many self-registered programs we remember in total.
const CLIENTS_MAX: i64 = 10_000;
/// A program's metadata document (CIMD) is refreshed once a day; if the download fails, the old one
/// is used for a week.
pub const CIMD_FRESH: i64 = 86_400;
pub const CIMD_STALE: i64 = 7 * 86_400;

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// A program that signs in by itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Client {
    pub client_id: String,
    /// `dcr` means it registered itself; `cimd` means a metadata document by address.
    pub kind: String,
    pub name: String,
    pub redirect_uris: Vec<String>,
    /// `none`, `client_secret_post`, `client_secret_basic`.
    pub auth_method: String,
    pub secret_hash: Option<String>,
    pub client_uri: String,
    pub fetched_at: Option<i64>,
}

impl Client {
    /// Whether the presented secret fits. A program without a secret does not need
    /// one either: its exchange is held by PKCE.
    pub fn secret_ok(&self, secret: Option<&str>) -> bool {
        match &self.secret_hash {
            None => true,
            Some(hash) => secret.is_some_and(|secret| digest(secret) == *hash),
        }
    }
}

const CLIENT: &str = "client_id, kind, name, redirect_uris, auth_method, secret_hash, client_uri, fetched_at";

fn row_to_client(row: &rusqlite::Row<'_>) -> rusqlite::Result<Client> {
    let uris: String = row.get(3)?;
    Ok(Client {
        client_id: row.get(0)?,
        kind: row.get(1)?,
        name: row.get(2)?,
        redirect_uris: serde_json::from_str(&uris).unwrap_or_default(),
        auth_method: row.get(4)?,
        secret_hash: row.get(5)?,
        client_uri: row.get(6)?,
        fetched_at: row.get(7)?,
    })
}

/// PKCE: whether the secret presented at exchange fits the fingerprint
/// named at sign-in. Only S256 (RFC 7636).
pub fn pkce_ok(verifier: &str, challenge: &str) -> bool {
    use base64::Engine;
    let sane = (43..=128).contains(&verifier.len())
        && verifier.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~'));
    sane && base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes())) == challenge
}

/// A pair of tokens.
#[derive(Debug, Clone)]
pub struct Tokens {
    pub access: String,
    pub refresh: String,
}

/// How a code exchange ended.
#[derive(Debug)]
pub enum Taken {
    Fresh { agent_id: i64, chain: String },
    /// The code was already exchanged: what was issued with it is revoked.
    Again { agent_id: i64 },
    /// Wrong code, wrong program, expired, wrong secret.
    Bad,
}

/// How a refresh token exchange ended.
#[derive(Debug)]
pub enum Renewed {
    Fresh(Tokens),
    /// One replaced long ago was presented: the chain is revoked.
    Stolen { agent_id: i64 },
    Bad,
}

impl Store {
    /// Registers a program (DCR). Returns it and its secret, if it is
    /// entitled to one, the only time. `None` means too many programs registered
    /// from this address.
    pub fn register_agent_client(
        &self,
        name: &str,
        redirect_uris: &[String],
        auth_method: &str,
        client_uri: &str,
        ip: &str,
    ) -> Result<Option<(Client, Option<String>)>> {
        let at = now();
        let client_id = format!("{CLIENT_PREFIX}{}", new_token()?);
        let secret = if auth_method == "none" { None } else { Some(format!("{SECRET_PREFIX}{}{}", new_token()?, new_token()?)) };
        let client = Client {
            client_id,
            kind: "dcr".into(),
            name: name.trim().chars().take(80).collect(),
            redirect_uris: redirect_uris.to_vec(),
            auth_method: auth_method.into(),
            secret_hash: secret.as_deref().map(digest),
            client_uri: client_uri.into(),
            fetched_at: None,
        };
        let saved = self.with_conn(|conn| {
            // Registered and never signed in during a week: forgotten.
            conn.execute(
                "DELETE FROM agent_clients WHERE kind = 'dcr' AND created_at < ?1 AND last_used_at IS NULL
                   AND client_id NOT IN (SELECT client_id FROM agents WHERE kind = 'oauth')",
                params![at - 7 * 86_400],
            )?;
            let recent: i64 = conn.query_row(
                "SELECT count(*) FROM agent_clients WHERE kind = 'dcr' AND ip = ?1 AND created_at > ?2",
                params![ip, at - 3600],
                |row| row.get(0),
            )?;
            let total: i64 = conn.query_row("SELECT count(*) FROM agent_clients", [], |row| row.get(0))?;
            if recent >= REGISTER_PER_HOUR || total >= CLIENTS_MAX {
                return Ok(false);
            }
            conn.execute(
                "INSERT INTO agent_clients (client_id, kind, name, redirect_uris, auth_method, secret_hash, client_uri, created_at, ip)
                 VALUES (?1, 'dcr', ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    client.client_id,
                    client.name,
                    serde_json::to_string(&client.redirect_uris)?,
                    client.auth_method,
                    client.secret_hash,
                    client.client_uri,
                    at,
                    ip
                ],
            )?;
            Ok(true)
        })?;
        Ok(saved.then_some((client, secret)))
    }

    /// A program by id.
    pub fn agent_client(&self, client_id: &str) -> Result<Option<Client>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(&format!("SELECT {CLIENT} FROM agent_clients WHERE client_id = ?1"), params![client_id], row_to_client)
                .optional()?)
        })
    }

    /// Remembers a downloaded program metadata document (CIMD), new or refreshed.
    pub fn remember_agent_client(&self, client: &Client) -> Result<()> {
        let at = now();
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO agent_clients (client_id, kind, name, redirect_uris, auth_method, client_uri, created_at, fetched_at)
                 VALUES (?1, 'cimd', ?2, ?3, 'none', ?4, ?5, ?5)
                 ON CONFLICT (client_id) DO UPDATE SET name = excluded.name, redirect_uris = excluded.redirect_uris,
                   client_uri = excluded.client_uri, fetched_at = excluded.fetched_at
                 WHERE agent_clients.kind = 'cimd'",
                params![client.client_id, client.name, serde_json::to_string(&client.redirect_uris)?, client.client_uri, at],
            )?;
            Ok(())
        })
    }

    fn touch_agent_client(&self, client_id: &str) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute("UPDATE agent_clients SET last_used_at = ?1 WHERE client_id = ?2", params![now(), client_id])?;
            Ok(())
        })
    }

    /// The person's live agent that signed in through this program.
    pub fn oauth_agent(&self, user_id: i64, client_id: &str) -> Result<Option<Agent>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    &format!(
                        "SELECT {AGENT} FROM agents WHERE user_id = ?1 AND kind = 'oauth' AND client_id = ?2
                           AND revoked_at IS NULL AND (expires_at IS NULL OR expires_at > ?3) ORDER BY id DESC LIMIT 1"
                    ),
                    params![user_id, client_id, now()],
                    row_to_agent,
                )
                .optional()?)
        })
    }

    /// Creates an agent that signs in by itself. It has no key, only tokens.
    pub fn create_oauth_agent(&self, user_id: i64, name: &str, rights: &Rights, expires_at: Option<i64>, client_id: &str) -> Result<i64> {
        let name = name.trim();
        anyhow::ensure!(!name.is_empty(), crate::i18n::told("told_agent_name"));
        anyhow::ensure!(self.agents_of(user_id)?.iter().filter(|a| a.revoked_at.is_none()).count() < AGENTS_MAX, crate::i18n::told("told_agents_full"));
        let rights = serde_json::to_string(&rights.clone().tidy())?;
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO agents (user_id, name, kind, key_hash, key_hint, client_id, rights, created_at, expires_at)
                 VALUES (?1, ?2, 'oauth', NULL, '', ?3, ?4, ?5, ?6)",
                params![user_id, name.chars().take(80).collect::<String>(), client_id, rights, now(), expires_at],
            )?;
            Ok(conn.last_insert_rowid())
        })
    }

    /// The person allowed access to the same program again: the name, rights and lifetime
    /// are those chosen now.
    pub fn renew_oauth_agent(&self, user_id: i64, id: i64, name: &str, rights: &Rights, expires_at: Option<i64>) -> Result<bool> {
        let name = name.trim();
        anyhow::ensure!(!name.is_empty(), crate::i18n::told("told_agent_name"));
        let rights = serde_json::to_string(&rights.clone().tidy())?;
        self.with_conn(|conn| {
            Ok(conn.execute(
                "UPDATE agents SET name = ?1, rights = ?2, expires_at = ?3
                 WHERE id = ?4 AND user_id = ?5 AND kind = 'oauth' AND revoked_at IS NULL",
                params![name.chars().take(80).collect::<String>(), rights, expires_at, id, user_id],
            )? > 0)
        })
    }

    /// Whether the agent is alive: not revoked, not expired, its person can sign in.
    fn agent_alive(&self, id: i64) -> Result<bool> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT 1 FROM agents WHERE id = ?1 AND revoked_at IS NULL AND (expires_at IS NULL OR expires_at > ?2)
                       AND user_id IN (SELECT id FROM users WHERE is_active = 1)",
                    params![id, now()],
                    |_| Ok(()),
                )
                .optional()?
                .is_some())
        })
    }

    /// Issues an exchange code.
    pub fn issue_agent_code(&self, agent_id: i64, client_id: &str, redirect_uri: &str, challenge: &str) -> Result<String> {
        let at = now();
        let code = new_token()? + &new_token()?;
        self.with_conn(|conn| {
            // Exchanged codes are remembered for a day: a repeat within that day revokes what was issued.
            conn.execute("DELETE FROM agent_codes WHERE expires_at < ?1", params![at - 86_400])?;
            conn.execute(
                "INSERT INTO agent_codes (code_hash, agent_id, client_id, redirect_uri, challenge, created_at, expires_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![digest(&code), agent_id, client_id, redirect_uri, challenge, at, at + CODE_TTL],
            )?;
            Ok(())
        })?;
        Ok(code)
    }

    /// Exchanges a code. It is good once, for the program it was issued to, with
    /// that redirect address and that PKCE secret. A second exchange revokes everything
    /// issued by the first: the code was apparently intercepted.
    pub fn take_agent_code(&self, code: &str, client_id: &str, redirect_uri: Option<&str>, verifier: &str) -> Result<Taken> {
        let at = now();
        let hash = digest(code);
        type Row = (i64, String, String, String, i64, Option<i64>);
        let found: Option<Row> = self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT agent_id, client_id, redirect_uri, challenge, expires_at, used_at FROM agent_codes WHERE code_hash = ?1",
                    params![hash],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?)),
                )
                .optional()?)
        })?;
        let Some((agent_id, owner, uri, challenge, expires_at, used_at)) = found else {
            return Ok(Taken::Bad);
        };
        if used_at.is_some() {
            self.burn_chain(&hash)?;
            return Ok(Taken::Again { agent_id });
        }
        if expires_at <= at || owner != client_id || redirect_uri.is_some_and(|given| given != uri) || !pkce_ok(verifier, &challenge) {
            return Ok(Taken::Bad);
        }
        let claimed = self.with_conn(|conn| {
            Ok(conn.execute("UPDATE agent_codes SET used_at = ?1 WHERE code_hash = ?2 AND used_at IS NULL", params![at, hash])? == 1)
        })?;
        if !claimed {
            // Two tabs (or an interceptor) are exchanging at the same time.
            self.burn_chain(&hash)?;
            return Ok(Taken::Again { agent_id });
        }
        if !self.agent_alive(agent_id)? {
            return Ok(Taken::Bad);
        }
        Ok(Taken::Fresh { agent_id, chain: hash })
    }

    /// Issues a pair of tokens in a chain.
    pub fn issue_agent_tokens(&self, agent_id: i64, client_id: &str, chain: &str) -> Result<Tokens> {
        let at = now();
        let access = format!("{ACCESS_PREFIX}{}{}", new_token()?, new_token()?);
        let refresh = format!("{REFRESH_PREFIX}{}{}", new_token()?, new_token()?);
        self.with_conn(|conn| {
            // Out with the expired. Replaced long ones are remembered for a week: that long
            // we watch for whoever presents a stolen one.
            conn.execute(
                "DELETE FROM agent_tokens WHERE expires_at < ?1 OR rotated_at < ?2",
                params![at - 86_400, at - 7 * 86_400],
            )?;
            for (kind, token, ttl) in [("access", &access, ACCESS_TTL), ("refresh", &refresh, REFRESH_TTL)] {
                conn.execute(
                    "INSERT INTO agent_tokens (agent_id, client_id, kind, token_hash, chain, created_at, expires_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![agent_id, client_id, kind, digest(token), chain, at, at + ttl],
                )?;
            }
            Ok(())
        })?;
        self.touch_agent_client(client_id).ok();
        Ok(Tokens { access, refresh })
    }

    /// A refresh token for a new pair; it is replaced in the process.
    pub fn renew_agent_tokens(&self, refresh: &str, client_id: &str) -> Result<Renewed> {
        if !refresh.starts_with(REFRESH_PREFIX) {
            return Ok(Renewed::Bad);
        }
        let at = now();
        type Row = (i64, i64, String, String, i64, Option<i64>, Option<i64>);
        let found: Option<Row> = self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT id, agent_id, client_id, chain, expires_at, rotated_at, revoked_at FROM agent_tokens
                     WHERE token_hash = ?1 AND kind = 'refresh'",
                    params![digest(refresh)],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?, row.get(6)?)),
                )
                .optional()?)
        })?;
        let Some((id, agent_id, owner, chain, expires_at, rotated_at, revoked_at)) = found else {
            return Ok(Renewed::Bad);
        };
        if owner != client_id || revoked_at.is_some() || expires_at <= at || !self.agent_alive(agent_id)? {
            return Ok(Renewed::Bad);
        }
        match rotated_at {
            Some(when) if at - when > REUSE_GRACE => {
                self.burn_chain(&chain)?;
                return Ok(Renewed::Stolen { agent_id });
            }
            // Just replaced: the program did not get the answer and asks again.
            Some(_) => {}
            None => {
                self.with_conn(|conn| {
                    conn.execute("UPDATE agent_tokens SET rotated_at = ?1 WHERE id = ?2 AND rotated_at IS NULL", params![at, id])?;
                    Ok(())
                })?;
            }
        }
        Ok(Renewed::Fresh(self.issue_agent_tokens(agent_id, client_id, &chain)?))
    }

    /// Revokes the whole token chain.
    fn burn_chain(&self, chain: &str) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute("UPDATE agent_tokens SET revoked_at = ?1 WHERE chain = ?2 AND revoked_at IS NULL", params![now(), chain])?;
            Ok(())
        })
    }

    /// An agent by id, whatever it is: to name it in the log.
    pub fn agent_by_id(&self, id: i64) -> Result<Option<Agent>> {
        self.with_conn(|conn| Ok(conn.query_row(&format!("SELECT {AGENT} FROM agents WHERE id = ?1"), params![id], row_to_agent).optional()?))
    }

    /// An agent by short token: alive, and whose person can sign in.
    pub fn agent_by_access(&self, token: &str) -> Result<Option<Agent>> {
        if !token.starts_with(ACCESS_PREFIX) {
            return Ok(None);
        }
        let at = now();
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    &format!(
                        "SELECT {AGENT} FROM agents
                         WHERE id = (SELECT agent_id FROM agent_tokens WHERE token_hash = ?1 AND kind = 'access'
                                       AND revoked_at IS NULL AND expires_at > ?2)
                           AND revoked_at IS NULL AND (expires_at IS NULL OR expires_at > ?2)
                           AND user_id IN (SELECT id FROM users WHERE is_active = 1)"
                    ),
                    params![digest(token), at],
                    row_to_agent,
                )
                .optional()?)
        })
    }

    /// A program revokes its own token (RFC 7009). A long one together with
    /// the whole chain: the short ones issued with it are no longer needed either.
    pub fn revoke_agent_token(&self, token: &str, client_id: &str) -> Result<()> {
        let found: Option<(String, String, String)> = self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT kind, chain, client_id FROM agent_tokens WHERE token_hash = ?1",
                    params![digest(token)],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()?)
        })?;
        match found {
            Some((kind, chain, owner)) if owner == client_id && kind == "refresh" => self.burn_chain(&chain),
            Some((_, _, owner)) if owner == client_id => self.with_conn(|conn| {
                conn.execute("UPDATE agent_tokens SET revoked_at = ?1 WHERE token_hash = ?2 AND revoked_at IS NULL", params![now(), digest(token)])?;
                Ok(())
            }),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::agents::MailLevel;
    use crate::store::models::Role;

    const VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
    const CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";

    fn setup() -> (Store, i64, i64, Client) {
        let store = Store::open_in_memory().unwrap();
        let derek = store.create_user("derek", "long-enough-pass", Role::Admin).unwrap();
        let (client, secret) = store
            .register_agent_client("Claude", &["https://claude.test/cb".into()], "none", "", "203.0.113.5")
            .unwrap()
            .unwrap();
        assert!(secret.is_none() && client.secret_ok(None), "a program without a secret needs no secret");
        let agent = store.create_oauth_agent(derek, "Claude", &Rights::default(), None, &client.client_id).unwrap();
        (store, derek, agent, client)
    }

    #[test]
    fn pkce_is_s256_only_and_only_its_own_secret() {
        // The example from RFC 7636, appendix B.
        assert!(pkce_ok(VERIFIER, CHALLENGE));
        assert!(!pkce_ok(&VERIFIER.replace('d', "e"), CHALLENGE));
        assert!(!pkce_ok("short", CHALLENGE), "shorter than 43 characters is not a secret");
        assert!(!pkce_ok(CHALLENGE, CHALLENGE), "plain is not accepted");
    }

    #[test]
    fn a_code_is_good_once_and_a_repeat_revokes_what_was_issued() {
        let (store, _, agent, client) = setup();
        let code = store.issue_agent_code(agent, &client.client_id, "https://claude.test/cb", CHALLENGE).unwrap();
        // To another program, with another redirect address, without a secret: no.
        assert!(matches!(store.take_agent_code(&code, "mrc_other", None, VERIFIER).unwrap(), Taken::Bad));
        assert!(matches!(store.take_agent_code(&code, &client.client_id, Some("https://evil.test/cb"), VERIFIER).unwrap(), Taken::Bad));
        assert!(matches!(store.take_agent_code(&code, &client.client_id, None, &VERIFIER.replace('d', "e")).unwrap(), Taken::Bad));
        let Taken::Fresh { agent_id, chain, .. } = store.take_agent_code(&code, &client.client_id, Some("https://claude.test/cb"), VERIFIER).unwrap() else {
            panic!("one's own code with one's own secret is exchanged");
        };
        let tokens = store.issue_agent_tokens(agent_id, &client.client_id, &chain).unwrap();
        assert_eq!(store.agent_by_access(&tokens.access).unwrap().map(|a| a.id), Some(agent));
        // A second exchange of the same code is an interception: what was issued with it is revoked.
        assert!(matches!(store.take_agent_code(&code, &client.client_id, None, VERIFIER).unwrap(), Taken::Again { .. }));
        assert!(store.agent_by_access(&tokens.access).unwrap().is_none());
        assert!(matches!(store.renew_agent_tokens(&tokens.refresh, &client.client_id).unwrap(), Renewed::Bad));
    }

    #[test]
    fn a_long_token_is_replaced_and_a_stolen_one_revokes_the_chain() {
        let (store, _, agent, client) = setup();
        let first = store.issue_agent_tokens(agent, &client.client_id, "chain-1").unwrap();
        let Renewed::Fresh(second) = store.renew_agent_tokens(&first.refresh, &client.client_id).unwrap() else {
            panic!("refresh token exchange");
        };
        // The same one a second time right away: the program did not wait for the answer: it is good.
        assert!(matches!(store.renew_agent_tokens(&first.refresh, &client.client_id).unwrap(), Renewed::Fresh(_)));
        // To another program: no.
        assert!(matches!(store.renew_agent_tokens(&second.refresh, "mrc_other").unwrap(), Renewed::Bad));
        // A replaced one presented an hour later was stolen: the whole chain is revoked.
        store
            .with_conn(|conn| Ok(conn.execute("UPDATE agent_tokens SET rotated_at = rotated_at - 3600 WHERE rotated_at IS NOT NULL", [])?))
            .unwrap();
        assert!(matches!(store.renew_agent_tokens(&first.refresh, &client.client_id).unwrap(), Renewed::Stolen { .. }));
        assert!(store.agent_by_access(&second.access).unwrap().is_none());
        assert!(matches!(store.renew_agent_tokens(&second.refresh, &client.client_id).unwrap(), Renewed::Bad));
    }

    #[test]
    fn agent_revocation_and_program_tokens() {
        let (store, derek, agent, client) = setup();
        let tokens = store.issue_agent_tokens(agent, &client.client_id, "chain-1").unwrap();
        // The program revokes its short one: the long one lives; it revokes the long one: everything is revoked.
        store.revoke_agent_token(&tokens.access, &client.client_id).unwrap();
        assert!(store.agent_by_access(&tokens.access).unwrap().is_none());
        let Renewed::Fresh(next) = store.renew_agent_tokens(&tokens.refresh, &client.client_id).unwrap() else { panic!() };
        store.revoke_agent_token(&next.refresh, "mrc_other").unwrap();
        assert!(store.agent_by_access(&next.access).unwrap().is_some(), "another program does not revoke someone else's token");
        store.revoke_agent_token(&next.refresh, &client.client_id).unwrap();
        assert!(store.agent_by_access(&next.access).unwrap().is_none());
        // An agent revoked by the person signs in neither with the short nor with the long one.
        let fresh = store.issue_agent_tokens(agent, &client.client_id, "chain-2").unwrap();
        assert!(store.revoke_agent(Some(derek), agent).unwrap());
        assert!(store.agent_by_access(&fresh.access).unwrap().is_none());
        assert!(matches!(store.renew_agent_tokens(&fresh.refresh, &client.client_id).unwrap(), Renewed::Bad));
        // Rights are changed by repeated consent: the agent is the same.
        let again = store.create_oauth_agent(derek, "Claude", &Rights::default(), None, &client.client_id).unwrap();
        assert_eq!(store.oauth_agent(derek, &client.client_id).unwrap().map(|a| a.id), Some(again));
        let more = Rights { mail: MailLevel::Send, ..Rights::default() };
        assert!(store.renew_oauth_agent(derek, again, "Claude (work)", &more, None).unwrap());
        let found = store.oauth_agent(derek, &client.client_id).unwrap().unwrap();
        assert_eq!((found.name.as_str(), found.rights.mail, found.kind.as_str()), ("Claude (work)", MailLevel::Send, "oauth"));
    }

    #[test]
    fn registrations_from_one_address_are_counted() {
        let store = Store::open_in_memory().unwrap();
        for _ in 0..REGISTER_PER_HOUR {
            assert!(store.register_agent_client("x", &["https://a.test/cb".into()], "none", "", "198.51.100.7").unwrap().is_some());
        }
        assert!(store.register_agent_client("x", &["https://a.test/cb".into()], "none", "", "198.51.100.7").unwrap().is_none());
        assert!(store.register_agent_client("x", &["https://a.test/cb".into()], "none", "", "198.51.100.8").unwrap().is_some());
        // A program with a secret gets the secret once; the database keeps a fingerprint.
        let (client, secret) = store.register_agent_client("y", &["https://a.test/cb".into()], "client_secret_post", "", "198.51.100.9").unwrap().unwrap();
        let secret = secret.unwrap();
        assert!(client.secret_ok(Some(&secret)) && !client.secret_ok(None) && !client.secret_ok(Some("mrs_wrong")));
        assert_eq!(store.agent_client(&client.client_id).unwrap().unwrap().secret_hash, Some(digest(&secret)));
    }
}
