// SPDX-License-Identifier: AGPL-3.0-only
//! Signing in to a mailbox without a password: OAuth 2.0 for Gmail and Microsoft 365.
//!
//! Both services closed password sign-in for mail programs: Google left
//! "app passwords" only for those with a second factor turned on, Microsoft
//! switched basic authentication off entirely. Instead there is permission: the person signs in at
//! the service, it asks "allow this program to read and send
//! mail?" and gives the program keys. The password never reaches us, and
//! the person can revoke the permission at the service at any minute.
//!
//! There are two keys. The short one lives about an hour: it is used to sign in to the mail server
//! (the `XOAUTH2` method). The long one serves one purpose: getting a new short one.
//! If the person revoked the permission, the long one stops working, and the mailbox asks
//! to sign in again.
//!
//! To ask for permission, the program must be registered at the service
//! as an "application": its id and secret are entered by the administrator.
//! Each installation has its own: there are no shared ones here and there cannot be:
//! an application secret in open source stops being a secret.

use anyhow::{Context, Result};
use base64::Engine;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::store::models::Security;
use crate::store::oauth::App;

/// A service that lets in by permission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Provider {
    pub id: &'static str,
    pub name: &'static str,
    auth_url: &'static str,
    token_url: &'static str,
    /// What we ask to allow. All of mail: for both services that is one
    /// permission to read and one to send; `openid email` is so that
    /// the service names the mailbox address itself instead of the person typing it.
    scope: &'static str,
    imap: (&'static str, u16, Security),
    smtp: (&'static str, u16, Security),
}

pub const PROVIDERS: [Provider; 2] = [
    Provider {
        id: "google",
        name: "Google",
        auth_url: "https://accounts.google.com/o/oauth2/v2/auth",
        token_url: "https://oauth2.googleapis.com/token",
        scope: "https://mail.google.com/ openid email",
        imap: ("imap.gmail.com", 993, Security::Tls),
        smtp: ("smtp.gmail.com", 465, Security::Tls),
    },
    Provider {
        id: "microsoft",
        name: "Microsoft",
        auth_url: "https://login.microsoftonline.com/{tenant}/oauth2/v2.0/authorize",
        token_url: "https://login.microsoftonline.com/{tenant}/oauth2/v2.0/token",
        scope: "offline_access openid email https://outlook.office.com/IMAP.AccessAsUser.All https://outlook.office.com/SMTP.Send",
        imap: ("outlook.office365.com", 993, Security::Tls),
        smtp: ("smtp.office365.com", 587, Security::Starttls),
    },
];

pub fn provider(id: &str) -> Option<&'static Provider> {
    PROVIDERS.iter().find(|provider| provider.id == id)
}

/// The address of the stand's stub, if we are on the stand. Then both services are it:
/// checks go neither to Google nor to Microsoft.
fn stand() -> Option<String> {
    std::env::var("MAILRUST_OAUTH_URL")
        .ok()
        .map(|url| url.trim().trim_end_matches('/').to_string())
        .filter(|url| !url.is_empty())
}

/// The service's mail servers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailServers {
    pub imap_host: String,
    pub imap_port: u16,
    pub imap_security: Security,
    pub smtp_host: String,
    pub smtp_port: u16,
    pub smtp_security: Security,
    /// The pinned certificate fingerprint, only on the stand: real
    /// services' certificates are checked the usual way.
    pub trust: Option<String>,
}

impl Provider {
    fn endpoint(&self, real: &str, name: &str, app: &App) -> String {
        match stand() {
            Some(base) => format!("{base}/{}/{name}", self.id),
            None => {
                let tenant = app.tenant.trim();
                real.replace("{tenant}", if tenant.is_empty() { "common" } else { tenant })
            }
        }
    }

    /// Where and how to connect to this service's mail.
    ///
    /// On the stand the mail is our own (`MAILRUST_OAUTH_MAIL` =
    /// `address:incoming port:outgoing port:certificate fingerprint`).
    pub fn mail(&self) -> MailServers {
        let real = MailServers {
            imap_host: self.imap.0.to_string(),
            imap_port: self.imap.1,
            imap_security: self.imap.2,
            smtp_host: self.smtp.0.to_string(),
            smtp_port: self.smtp.1,
            smtp_security: self.smtp.2,
            trust: None,
        };
        let Ok(raw) = std::env::var("MAILRUST_OAUTH_MAIL") else {
            return real;
        };
        let parts: Vec<&str> = raw.trim().split(':').collect();
        match (parts.first(), parts.get(1).and_then(|p| p.parse().ok()), parts.get(2).and_then(|p| p.parse().ok())) {
            (Some(host), Some(imap_port), Some(smtp_port)) if !host.is_empty() => MailServers {
                imap_host: host.to_string(),
                imap_port,
                imap_security: Security::Tls,
                smtp_host: host.to_string(),
                smtp_port,
                smtp_security: Security::Tls,
                trust: parts.get(3).map(|print| print.trim().to_lowercase()).filter(|print| !print.is_empty()),
            },
            _ => real,
        }
    }

    /// The address of the service page where the person grants permission.
    ///
    /// `hint` is the mailbox address if it is known (signing in again): the service will
    /// offer the right account at once.
    pub fn authorize_url(&self, app: &App, redirect: &str, state: &str, challenge: &str, hint: Option<&str>) -> Result<String> {
        let mut params: Vec<(&str, &str)> = vec![
            ("client_id", app.client_id.as_str()),
            ("redirect_uri", redirect),
            ("response_type", "code"),
            ("scope", self.scope),
            ("state", state),
            ("code_challenge", challenge),
            ("code_challenge_method", "S256"),
        ];
        match self.id {
            // Without these two, Google gives the long key only at the very
            // first consent: sign in again, and there is nothing to refresh the key with.
            "google" => params.extend([("access_type", "offline"), ("prompt", "consent")]),
            _ => params.extend([("response_mode", "query"), ("prompt", "select_account")]),
        }
        if let Some(hint) = hint.filter(|hint| !hint.trim().is_empty()) {
            params.push(("login_hint", hint));
        }
        let url = reqwest::Url::parse_with_params(&self.endpoint(self.auth_url, "auth", app), &params)
            .context("the sign-in service address was not built")?;
        Ok(url.to_string())
    }

    /// Exchanges the code the service returned the person with for keys.
    pub async fn exchange(&self, app: &App, redirect: &str, code: &str, verifier: &str) -> std::result::Result<Tokens, Refused> {
        self.ask(
            app,
            &[
                ("grant_type", "authorization_code"),
                ("code", code),
                ("redirect_uri", redirect),
                ("code_verifier", verifier),
            ],
        )
        .await
    }

    /// Gets a new short key with the long one.
    pub async fn refresh(&self, app: &App, refresh: &str) -> std::result::Result<Tokens, Refused> {
        self.ask(app, &[("grant_type", "refresh_token"), ("refresh_token", refresh)]).await
    }

    async fn ask(&self, app: &App, fields: &[(&str, &str)]) -> std::result::Result<Tokens, Refused> {
        let mut params: Vec<(&str, &str)> = vec![("client_id", app.client_id.as_str()), ("client_secret", app.client_secret.as_str())];
        params.extend_from_slice(fields);
        // The request body uses the same encoding as the query string.
        let body = reqwest::Url::parse_with_params("http://form/", &params)
            .map(|url| url.query().unwrap_or_default().to_string())
            .map_err(|e| Refused::Later(e.to_string()))?;

        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(20))
            .user_agent("mailrust/0.1")
            // The service has no reason to send us anywhere else, together with the secret.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| Refused::Later(e.to_string()))?;
        let response = client
            .post(self.endpoint(self.token_url, "token", app))
            .header("Content-Type", "application/x-www-form-urlencoded")
            .header("Accept", "application/json")
            .body(body)
            .send()
            .await
            .map_err(|e| Refused::Later(format!("the sign-in service did not answer: {e}")))?;
        let status = response.status().as_u16();
        let text = response.text().await.map_err(|e| Refused::Later(e.to_string()))?;
        read_reply(status, &text)
    }
}

/// The keys the service issued.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tokens {
    pub access: String,
    /// The long key. Google sends it at consent, Microsoft a new one every
    /// time; on refresh it may be absent altogether.
    pub refresh: Option<String>,
    /// How many seconds the short one is valid.
    pub expires_in: i64,
    /// The mailbox address as the service named it.
    pub email: Option<String>,
}

/// Why the service did not give keys.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refused {
    /// The permission was revoked or expired: the person must sign in again.
    Revoked(String),
    /// The trouble is not the permission (connection, service, application data): we will retry.
    Later(String),
}

impl Refused {
    pub fn said(&self) -> &str {
        match self {
            Refused::Revoked(said) | Refused::Later(said) => said,
        }
    }
}

/// Parses the service's answer to a key request.
fn read_reply(status: u16, text: &str) -> std::result::Result<Tokens, Refused> {
    let reply: Value = serde_json::from_str(text).unwrap_or(Value::Null);
    if !(200..300).contains(&status) || reply.get("error").is_some() {
        let code = reply["error"].as_str().unwrap_or_default();
        let said = [code, reply["error_description"].as_str().unwrap_or_default().lines().next().unwrap_or_default()]
            .iter()
            .filter(|part| !part.is_empty())
            .copied()
            .collect::<Vec<_>>()
            .join(": ");
        let said = if said.is_empty() { format!("answer {status}") } else { said.chars().take(300).collect() };
        // `invalid_grant` means the long key or the code is no longer valid; at
        // Microsoft `interaction_required` means the same.
        return Err(if matches!(code, "invalid_grant" | "interaction_required" | "consent_required") {
            Refused::Revoked(said)
        } else {
            Refused::Later(said)
        });
    }
    let access = reply["access_token"].as_str().unwrap_or_default().to_string();
    if access.is_empty() {
        return Err(Refused::Later("the service answered without a key".to_string()));
    }
    Ok(Tokens {
        access,
        refresh: reply["refresh_token"].as_str().filter(|token| !token.is_empty()).map(str::to_string),
        // No lifetime named: we consider the short key hourly, as at both services.
        expires_in: reply["expires_in"].as_i64().or_else(|| reply["expires_in"].as_str().and_then(|s| s.parse().ok())).unwrap_or(3600).max(60),
        email: reply["id_token"].as_str().and_then(email_of),
    })
}

/// The mailbox address from the identity token the service attaches to the keys.
///
/// The identity token is three parts separated by dots, the middle one is JSON in base64. The signature
/// is not checked: it was received from the service itself over a secure connection,
/// bypassing the browser: nobody on the way could forge it.
pub fn email_of(id_token: &str) -> Option<String> {
    let payload = id_token.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(payload.trim_end_matches('=')).ok()?;
    let claims: Value = serde_json::from_slice(&bytes).ok()?;
    // Google marks an unverified address: such a mailbox cannot be trusted.
    if claims["email_verified"].as_bool() == Some(false) {
        return None;
    }
    [&claims["email"], &claims["preferred_username"], &claims["upn"]]
        .into_iter()
        .filter_map(Value::as_str)
        .map(|address| address.trim().to_lowercase())
        .find(|address| crate::store::mailing::clean_email(address).is_some())
}

/// The address the service returns the person to. The same one is entered in
/// the application settings at the service, letter for letter.
pub fn redirect_uri() -> String {
    format!("{}/oauth/callback", crate::outreach::public_base())
}

/// A pair protecting the code exchange: the check word and its fingerprint.
///
/// The fingerprint goes to the service together with the person, the word later, together with
/// the code: whoever intercepts the code on the way gets nothing with it without the word.
pub fn proof() -> Result<(String, String)> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("no random numbers: {e}"))?;
    let verifier = hex::encode(bytes);
    let challenge = challenge_of(&verifier);
    Ok((verifier, challenge))
}

pub fn challenge_of(verifier: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

/// What the mail server expects instead of a login and password (the `XOAUTH2` method).
pub fn xoauth2(user: &str, token: &str) -> String {
    format!("user={user}\x01auth=Bearer {token}\x01\x01")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app() -> App {
        App { client_id: "id-1.apps.test".into(), client_secret: "s3cret".into(), tenant: String::new() }
    }

    fn query(url: &str) -> std::collections::HashMap<String, String> {
        reqwest::Url::parse(url).unwrap().query_pairs().map(|(k, v)| (k.into_owned(), v.into_owned())).collect()
    }

    #[test]
    fn the_sign_in_address_carries_everything_the_service_needs_and_nothing_secret() {
        let google = provider("google").unwrap();
        let url = google.authorize_url(&app(), "https://mailrust.com/oauth/callback", "st4te", "ch4llenge", None).unwrap();
        assert!(url.starts_with("https://accounts.google.com/o/oauth2/v2/auth?"), "{url}");
        let q = query(&url);
        assert_eq!(q["client_id"], "id-1.apps.test");
        assert_eq!(q["redirect_uri"], "https://mailrust.com/oauth/callback");
        assert_eq!((q["response_type"].as_str(), q["state"].as_str()), ("code", "st4te"));
        assert_eq!((q["code_challenge"].as_str(), q["code_challenge_method"].as_str()), ("ch4llenge", "S256"));
        assert_eq!(q["scope"], "https://mail.google.com/ openid email");
        // Without this Google will not give the long key on a repeated sign-in.
        assert_eq!((q["access_type"].as_str(), q["prompt"].as_str()), ("offline", "consent"));
        assert!(!url.contains("s3cret") && !q.contains_key("client_secret") && !q.contains_key("login_hint"));

        // Microsoft: the tenant in the address, its own set of permissions, an address hint.
        let microsoft = provider("microsoft").unwrap();
        let url = microsoft.authorize_url(&app(), "https://mailrust.com/oauth/callback", "s", "c", Some("derek@contoso.test")).unwrap();
        assert!(url.starts_with("https://login.microsoftonline.com/common/oauth2/v2.0/authorize?"), "{url}");
        let q = query(&url);
        assert!(q["scope"].contains("offline_access") && q["scope"].contains("IMAP.AccessAsUser.All") && q["scope"].contains("SMTP.Send"));
        assert_eq!(q["login_hint"], "derek@contoso.test");
        let own = App { tenant: " contoso.onmicrosoft.test ".into(), ..app() };
        let url = microsoft.authorize_url(&own, "https://m.test/oauth/callback", "s", "c", None).unwrap();
        assert!(url.starts_with("https://login.microsoftonline.com/contoso.onmicrosoft.test/oauth2/v2.0/authorize?"), "{url}");

        assert!(provider("yandex").is_none());
    }

    #[test]
    fn the_check_word_and_fingerprint_follow_the_standard() {
        // The example from RFC 7636, appendix B.
        assert_eq!(challenge_of("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"), "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
        let (verifier, challenge) = proof().unwrap();
        let (other, _) = proof().unwrap();
        assert_eq!(verifier.len(), 64);
        assert_eq!(challenge, challenge_of(&verifier));
        assert_ne!(verifier, other, "the word is new every time");
    }

    #[test]
    fn the_mail_server_sign_in_string() {
        assert_eq!(xoauth2("derek@gmail.test", "ya29.token"), "user=derek@gmail.test\u{1}auth=Bearer ya29.token\u{1}\u{1}");
    }

    fn id_token(claims: &str) -> String {
        let part = |text: &str| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(text);
        format!("{}.{}.signature", part(r#"{"alg":"RS256"}"#), part(claims))
    }

    #[test]
    fn the_mailbox_address_is_read_from_the_identity_token() {
        assert_eq!(email_of(&id_token(r#"{"email":"Derek@Gmail.test","email_verified":true}"#)).as_deref(), Some("derek@gmail.test"));
        // Microsoft names the address with another field.
        assert_eq!(email_of(&id_token(r#"{"preferred_username":"derek@contoso.test"}"#)).as_deref(), Some("derek@contoso.test"));
        // An unverified address is not trusted; not an address is not taken.
        assert_eq!(email_of(&id_token(r#"{"email":"x@gmail.test","email_verified":false}"#)), None);
        assert_eq!(email_of(&id_token(r#"{"preferred_username":"derek"}"#)), None);
        assert_eq!(email_of("not a token"), None);
        assert_eq!(email_of("a.!!!.c"), None);
    }

    #[test]
    fn the_service_answer_to_a_key_request() {
        let id = id_token(r#"{"email":"derek@gmail.test"}"#);
        let ok = format!(r#"{{"access_token":"ya29.a","expires_in":3599,"refresh_token":"1//r","id_token":"{id}","token_type":"Bearer"}}"#);
        assert_eq!(
            read_reply(200, &ok),
            Ok(Tokens { access: "ya29.a".into(), refresh: Some("1//r".into()), expires_in: 3599, email: Some("derek@gmail.test".into()) })
        );
        // Refresh: the long key and the identity token may be absent; the lifetime is sometimes a string.
        let again = read_reply(200, r#"{"access_token":"ya29.b","expires_in":"1800"}"#).unwrap();
        assert_eq!((again.refresh, again.expires_in, again.email), (None, 1800, None));
        assert_eq!(read_reply(200, r#"{"access_token":"t"}"#).unwrap().expires_in, 3600);

        // Permission revoked: sign in again; everything else: retry later.
        assert_eq!(
            read_reply(400, r#"{"error":"invalid_grant","error_description":"Token has been expired or revoked."}"#),
            Err(Refused::Revoked("invalid_grant: Token has been expired or revoked.".into()))
        );
        assert!(matches!(read_reply(400, r#"{"error":"interaction_required"}"#), Err(Refused::Revoked(_))));
        assert_eq!(read_reply(401, r#"{"error":"invalid_client"}"#), Err(Refused::Later("invalid_client".into())));
        assert_eq!(read_reply(503, "<html>Service Unavailable</html>"), Err(Refused::Later("answer 503".into())));
        assert_eq!(read_reply(200, "{}"), Err(Refused::Later("the service answered without a key".into())));
        // Microsoft's error description is a sheet with numbers: we take the first line.
        let long = read_reply(400, "{\"error\":\"invalid_grant\",\"error_description\":\"AADSTS70008: expired.\\r\\nTrace ID: 1\\r\\nTimestamp: 2\"}");
        assert_eq!(long, Err(Refused::Revoked("invalid_grant: AADSTS70008: expired.".into())));
    }

    #[test]
    fn the_services_mail_servers() {
        let google = provider("google").unwrap().mail();
        assert_eq!((google.imap_host.as_str(), google.imap_port, google.smtp_host.as_str(), google.smtp_port), ("imap.gmail.com", 993, "smtp.gmail.com", 465));
        let microsoft = provider("microsoft").unwrap().mail();
        assert_eq!((microsoft.imap_host.as_str(), microsoft.smtp_host.as_str(), microsoft.smtp_port, microsoft.smtp_security), ("outlook.office365.com", "smtp.office365.com", 587, Security::Starttls));
        assert!(google.trust.is_none() && microsoft.trust.is_none());
    }
}
