// SPDX-License-Identifier: LicenseRef-mailrust-EE
//! Single sign-on: people sign in to the client through the organisation's sign-in service.
//!
//! In an office where people already have accounts (in Google Workspace,
//! Microsoft Entra, Keycloak, Okta), one more password for mail means one more
//! password that gets forgotten, written on a sticky note and not taken away from
//! someone who was let go. Single sign-on (OpenID Connect) hands the person check to that
//! service: the client sends them there, the service returns them with a code, the client exchanges
//! the code for an identity token and reads from it who came. The password never
//! reaches us, and an account closed in the service closes
//! sign-in here too.
//!
//! Here is the exchange itself and the identity token check. What in the token we
//! trust:
//!
//!   * **the person's id** (`sub`): it is permanent at the service and nobody else's.
//!     It is linked to the client account once, and from then on
//!     the person is recognised by it, not by address;
//!   * **the address**: only when the service vouches for it and its domain
//!     is named by the administrator (see `trusted`). An address in the token
//!     is sometimes just a profile field the person filled in themselves: by
//!     such an address someone else's account must not be handed over.
//!
//! The token's signature is not verified: it was received from the service itself over
//! a secure connection in reply to our request with the application secret,
//! bypassing the browser: nobody on the way could swap it. The standard does not require
//! a signature check in this case.

use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use base64::Engine;
use serde_json::Value;

use crate::i18n::told;

/// Single sign-on settings: one per installation.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Setup {
    /// The sign-in service address as it calls itself (`issuer`).
    pub issuer: String,
    pub client_id: String,
    pub client_secret: String,
    /// What stands on the sign-in button: "Sign in with …".
    pub label: String,
    /// Address domains the service is trusted for: a person with such an address
    /// is recognised by sign-in name without linking and, if allowed, created.
    pub domains: Vec<String>,
    /// Create an account for whoever comes for the first time.
    pub join: bool,
}

/// What the service reports about itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Discovery {
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    /// The service accepts the application secret in the request body; otherwise in
    /// the header.
    pub secret_in_body: bool,
}

/// Who came, according to the service.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Identity {
    /// The person's permanent id at the service.
    pub subject: String,
    /// The address, lowercase; empty means the service did not name it.
    pub email: String,
    /// Whether the service vouches for the address: `None` means it did not say.
    pub verified: Option<bool>,
    pub name: String,
    /// The organisation domain at Google (`hd`).
    pub hosted: String,
}

/// How long we keep in memory what the service reported about itself.
const DISCOVERY_TTL: i64 = 3600;

/// The service does not write more about itself; anything else is not what we asked for.
const REPLY_MAX: usize = 256 * 1024;

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// Whether internal addresses and `http` are allowed for the sign-in service. By default,
/// no: the service address is typed by a person, while the server goes to it. It is turned on
/// by whoever installs the client next to their own sign-in service, and by the stand.
pub fn internal_allowed() -> bool {
    std::env::var("MAILRUST_SSO_INTERNAL").is_ok_and(|value| !matches!(value.trim(), "" | "0"))
}

/// Whether an address the server will go to is acceptable.
fn reachable(raw: &str) -> Result<reqwest::Url> {
    let url = reqwest::Url::parse(raw).map_err(|_| anyhow::anyhow!(told("told_sso_issuer")))?;
    ensure!(url.username().is_empty() && url.password().is_none(), told("told_sso_issuer"));
    if internal_allowed() {
        ensure!(matches!(url.scheme(), "http" | "https"), told("told_sso_issuer"));
    } else {
        ensure!(url.scheme() == "https", told("told_sso_issuer"));
        crate::outbound::check_url(raw).map_err(|_| anyhow::anyhow!(told("told_sso_issuer")))?;
    }
    Ok(url)
}

/// The sign-in service address in the form it is compared in: without spaces and
/// a trailing slash.
pub fn clean_issuer(raw: &str) -> Result<String> {
    let issuer = raw.trim().trim_end_matches('/').to_string();
    let url = reachable(&issuer)?;
    ensure!(url.query().is_none() && url.fragment().is_none(), told("told_sso_issuer"));
    Ok(issuer)
}

/// Domains from the settings field: separated by commas, spaces or new lines.
pub fn clean_domains(raw: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for part in raw.split(|ch: char| ch == ',' || ch == ';' || ch.is_whitespace()) {
        let domain = part.trim().trim_start_matches('@').trim_end_matches('.').to_lowercase();
        let sane = domain.contains('.')
            && domain.len() <= 253
            && domain.split('.').all(|label| !label.is_empty() && label.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '-'));
        if sane && !out.contains(&domain) && out.len() < 20 {
            out.push(domain);
        }
    }
    out
}

/// The address the service returns the person to. It is entered in
/// the application settings at the service, letter for letter.
pub fn redirect_uri() -> String {
    format!("{}/login/sso/callback", crate::outreach::public_base())
}

fn http() -> Result<reqwest::Client> {
    if internal_allowed() {
        return reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .user_agent("mailrust/0.1")
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .context("cannot build the client for the sign-in service");
    }
    // The same rules as for webhooks: we do not go inside the network and do not listen to "go
    // here": there is nowhere to go together with the application secret.
    crate::outbound::direct(Duration::from_secs(15), "mailrust/0.1")
}

async fn body_of(response: reqwest::Response) -> Result<String> {
    let bytes = response.bytes().await.context("the sign-in service answer was not read in full")?;
    ensure!(bytes.len() <= REPLY_MAX, "the sign-in service answered too long");
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn cache() -> &'static Mutex<Option<(String, Discovery, i64)>> {
    static CACHE: OnceLock<Mutex<Option<(String, Discovery, i64)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

/// Forgets what the service reported about itself: the setting changed.
pub fn forget() {
    if let Ok(mut held) = cache().lock() {
        *held = None;
    }
}

/// Asks the service where to send the person and where to exchange the code.
pub async fn discover(issuer: &str) -> Result<Discovery> {
    if let Ok(held) = cache().lock() {
        if let Some((known, found, at)) = held.as_ref() {
            if known == issuer && now() - at < DISCOVERY_TTL {
                return Ok(found.clone());
            }
        }
    }
    let url = format!("{issuer}/.well-known/openid-configuration");
    reachable(&url)?;
    let response = http()?.get(&url).header("Accept", "application/json").send().await.map_err(|e| {
        tracing::info!("SSO: {issuer} did not respond: {e}");
        anyhow::anyhow!(told("told_sso_later"))
    })?;
    if !response.status().is_success() {
        tracing::info!("SSO: {issuer} returned {} for its discovery document", response.status());
        bail!(told("told_sso_later"));
    }
    let found = read_discovery(issuer, &body_of(response).await?)?;
    if let Ok(mut held) = cache().lock() {
        *held = Some((issuer.to_string(), found.clone(), now()));
    }
    Ok(found)
}

/// Parses what the service reported about itself.
///
/// The service must name itself with the same address it was recorded with: otherwise
/// someone else answered our request or the wrong address was recorded.
pub fn read_discovery(issuer: &str, text: &str) -> Result<Discovery> {
    let reply: Value = serde_json::from_str(text).map_err(|_| anyhow::anyhow!(told("told_sso_reply")))?;
    let named = reply["issuer"].as_str().unwrap_or_default().trim_end_matches('/');
    ensure!(named == issuer.trim_end_matches('/'), told("told_sso_reply"));
    let endpoint = |name: &str| -> Result<String> {
        let url = reply[name].as_str().unwrap_or_default().trim().to_string();
        ensure!(!url.is_empty(), told("told_sso_reply"));
        reachable(&url).map_err(|_| anyhow::anyhow!(told("told_sso_reply")))?;
        Ok(url)
    };
    // No method named: by the standard that means "in the header".
    let secret_in_body = reply["token_endpoint_auth_methods_supported"]
        .as_array()
        .is_some_and(|methods| methods.iter().any(|method| method.as_str() == Some("client_secret_post")));
    Ok(Discovery { authorization_endpoint: endpoint("authorization_endpoint")?, token_endpoint: endpoint("token_endpoint")?, secret_in_body })
}

/// The address of the service page the person goes to.
///
/// `state` comes back with the person: by it we find what they left with;
/// `nonce` comes back inside the token: it shows the token was issued
/// for this departure and not planted from a previous one; `challenge` protects the code
/// exchange.
pub fn authorize_url(found: &Discovery, setup: &Setup, redirect: &str, state: &str, nonce: &str, challenge: &str) -> Result<String> {
    let params = [
        ("client_id", setup.client_id.as_str()),
        ("redirect_uri", redirect),
        ("response_type", "code"),
        ("scope", "openid email profile"),
        ("state", state),
        ("nonce", nonce),
        ("code_challenge", challenge),
        ("code_challenge_method", "S256"),
    ];
    let url = reqwest::Url::parse_with_params(&found.authorization_endpoint, &params).context("the sign-in service address was not built")?;
    Ok(url.to_string())
}

/// A value for a header or request body, in the encoding the service
/// expects.
fn form(params: &[(&str, &str)]) -> String {
    reqwest::Url::parse_with_params("http://form/", params).ok().and_then(|url| url.query().map(str::to_string)).unwrap_or_default()
}

/// Exchanges the code the service returned the person with for an identity token.
pub async fn exchange(found: &Discovery, setup: &Setup, redirect: &str, code: &str, verifier: &str) -> Result<String> {
    let mut params = vec![("grant_type", "authorization_code"), ("code", code), ("redirect_uri", redirect), ("code_verifier", verifier), ("client_id", setup.client_id.as_str())];
    let mut request = http()?.post(&found.token_endpoint).header("Content-Type", "application/x-www-form-urlencoded").header("Accept", "application/json");
    if found.secret_in_body {
        params.push(("client_secret", setup.client_secret.as_str()));
    } else {
        // The name and secret in the header: each encoded like a form field.
        let pair = format!(
            "{}:{}",
            form(&[("", setup.client_id.as_str())]).trim_start_matches('='),
            form(&[("", setup.client_secret.as_str())]).trim_start_matches('=')
        );
        request = request.header("Authorization", format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(pair)));
    }
    let response = request.body(form(&params)).send().await.map_err(|e| {
        tracing::info!("SSO: code exchange failed: {e}");
        anyhow::anyhow!(told("told_sso_later"))
    })?;
    let status = response.status();
    let reply: Value = serde_json::from_str(&body_of(response).await?).unwrap_or(Value::Null);
    if !status.is_success() || reply.get("error").is_some() {
        // What the service answered goes to the server log; the person needs no details.
        tracing::info!("SSO: provider issued no ID token: {status} {}", reply["error"].as_str().unwrap_or_default());
        bail!(told("told_sso_later"));
    }
    let token = reply["id_token"].as_str().unwrap_or_default();
    ensure!(!token.is_empty(), told("told_sso_token"));
    Ok(token.to_string())
}

fn is_microsoft(issuer: &str) -> bool {
    reqwest::Url::parse(issuer).ok().and_then(|url| url.host_str().map(|host| host == "login.microsoftonline.com")).unwrap_or(false)
}

fn is_google(issuer: &str) -> bool {
    reqwest::Url::parse(issuer).ok().and_then(|url| url.host_str().map(|host| host == "accounts.google.com")).unwrap_or(false)
}

fn address(value: &Value) -> Option<String> {
    let address = value.as_str()?.trim().to_lowercase();
    crate::store::mailing::clean_email(&address).map(|_| address)
}

/// Reads the identity token and checks that it is ours: issued by this service,
/// to this application, for this departure, and not expired yet.
pub fn read_id_token(setup: &Setup, token: &str, nonce: &str, now: i64) -> Result<Identity> {
    // Whatever way the token does not fit, we tell the person the same thing.
    const NO: &str = "told_sso_token";
    let mut parts = token.split('.');
    let (Some(_), Some(payload), Some(_), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
        bail!(told(NO));
    };
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(payload.trim_end_matches('=')).map_err(|_| anyhow::anyhow!(told(NO)))?;
    let claims: Value = serde_json::from_slice(&bytes).map_err(|_| anyhow::anyhow!(told(NO)))?;

    ensure!(claims["iss"].as_str().is_some_and(|iss| iss.trim_end_matches('/') == setup.issuer.trim_end_matches('/')), told(NO));
    let ours = |value: &Value| value.as_str() == Some(setup.client_id.as_str());
    let addressed = match &claims["aud"] {
        Value::String(_) => ours(&claims["aud"]),
        // A token for several applications fits only if
        // it was issued at our application's request.
        Value::Array(list) => list.iter().any(ours) && (list.len() == 1 || ours(&claims["azp"])),
        _ => false,
    };
    ensure!(addressed, told(NO));
    // A minute of margin for clock skew.
    ensure!(claims["exp"].as_i64().is_some_and(|exp| exp > now - 60), told(NO));
    ensure!(claims["iat"].as_i64().is_none_or(|iat| iat < now + 300), told(NO));
    ensure!(!nonce.is_empty() && claims["nonce"].as_str() == Some(nonce), told(NO));
    let subject = claims["sub"].as_str().unwrap_or_default().trim().to_string();
    ensure!(!subject.is_empty() && subject.len() <= 255, told(NO));

    let verified = match &claims["email_verified"] {
        Value::Bool(flag) => Some(*flag),
        Value::String(text) => Some(text.eq_ignore_ascii_case("true")),
        _ => None,
    };
    let (email, verified) = if is_microsoft(&setup.issuer) {
        // At Microsoft the `email` field is a profile string that can be filled in
        // with anything in someone else's directory. The sign-in name (`preferred_username`)
        // is issued by the directory only on domains it has verified itself:
        // that is what we trust.
        match address(&claims["preferred_username"]).or_else(|| address(&claims["upn"])) {
            Some(login) => (login, Some(true)),
            None => (String::new(), None),
        }
    } else {
        (address(&claims["email"]).unwrap_or_default(), verified)
    };
    Ok(Identity {
        subject,
        email,
        verified,
        name: claims["name"].as_str().unwrap_or_default().trim().chars().take(120).collect(),
        hosted: claims["hd"].as_str().unwrap_or_default().trim().to_lowercase(),
    })
}

/// Whether we trust the address from the token enough to recognise the person
/// by it without linking.
///
/// Only when the administrator named the domains, the service vouches for the address and
/// the address's domain is one of the named. At Google the organisation domain is checked
/// as well: anyone can sign in through Google, and an address of a foreign domain
/// may be verified for an outsider too.
pub fn trusted(setup: &Setup, who: &Identity) -> bool {
    let Some((_, domain)) = who.email.rsplit_once('@') else {
        return false;
    };
    if setup.domains.is_empty() || who.verified != Some(true) || !setup.domains.iter().any(|known| known == domain) {
        return false;
    }
    !is_google(&setup.issuer) || setup.domains.iter().any(|known| *known == who.hosted)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> Setup {
        Setup {
            issuer: "https://id.corp.example/realms/main".into(),
            client_id: "mailrust".into(),
            client_secret: "s3cret".into(),
            label: "Corporate sign-in".into(),
            domains: vec!["corp.example".into()],
            join: false,
        }
    }

    fn token(claims: Value) -> String {
        let part = |value: &Value| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(value.to_string());
        format!("{}.{}.signature", part(&serde_json::json!({"alg": "RS256"})), part(&claims))
    }

    fn claims() -> Value {
        serde_json::json!({
            "iss": "https://id.corp.example/realms/main", "aud": "mailrust", "exp": 2_000, "iat": 900, "nonce": "n-1",
            "sub": "u-42", "email": "Olga@Corp.Example", "email_verified": true, "name": "Olga Vershinina"
        })
    }

    fn with(change: impl FnOnce(&mut Value)) -> String {
        let mut value = claims();
        change(&mut value);
        token(value)
    }

    #[test]
    fn the_token_is_read_and_names_the_person() {
        let who = read_id_token(&setup(), &token(claims()), "n-1", 1_000).unwrap();
        assert_eq!(who, Identity { subject: "u-42".into(), email: "olga@corp.example".into(), verified: Some(true), name: "Olga Vershinina".into(), hosted: String::new() });
        // A service address with a trailing slash is the same address.
        assert!(read_id_token(&setup(), &with(|c| c["iss"] = "https://id.corp.example/realms/main/".into()), "n-1", 1_000).is_ok());
        // Several audiences are fine if it was issued at our application's request.
        assert!(read_id_token(&setup(), &with(|c| { c["aud"] = serde_json::json!(["mailrust", "other"]); c["azp"] = "mailrust".into(); }), "n-1", 1_000).is_ok());
        assert!(read_id_token(&setup(), &with(|c| c["aud"] = serde_json::json!(["mailrust"])), "n-1", 1_000).is_ok());
        // No address: the person is still named by id.
        let bare = read_id_token(&setup(), &with(|c| { c.as_object_mut().unwrap().remove("email"); }), "n-1", 1_000).unwrap();
        assert_eq!((bare.subject.as_str(), bare.email.as_str()), ("u-42", ""));
        // "Verified" as a string is an answer too.
        assert_eq!(read_id_token(&setup(), &with(|c| c["email_verified"] = "false".into()), "n-1", 1_000).unwrap().verified, Some(false));
    }

    #[test]
    fn a_foreign_token_is_not_accepted() {
        let refused = |token: &str, nonce: &str, now: i64| read_id_token(&setup(), token, nonce, now).is_err();
        assert!(refused(&with(|c| c["iss"] = "https://evil.example/realms/main".into()), "n-1", 1_000), "issued by another service");
        assert!(refused(&with(|c| c["aud"] = "other-app".into()), "n-1", 1_000), "issued to another application");
        assert!(refused(&with(|c| c["aud"] = serde_json::json!(["mailrust", "other"])), "n-1", 1_000), "for several applications and not at our request");
        assert!(refused(&with(|c| { c.as_object_mut().unwrap().remove("aud"); }), "n-1", 1_000));
        assert!(refused(&token(claims()), "n-2", 1_000), "issued for another departure");
        assert!(refused(&token(claims()), "", 1_000));
        assert!(refused(&with(|c| { c.as_object_mut().unwrap().remove("nonce"); }), "n-1", 1_000));
        assert!(refused(&token(claims()), "n-1", 2_100), "expired");
        assert!(!refused(&token(claims()), "n-1", 2_050), "a minute of margin for clock skew");
        assert!(refused(&with(|c| { c.as_object_mut().unwrap().remove("exp"); }), "n-1", 1_000));
        assert!(refused(&with(|c| c["iat"] = 9_000.into()), "n-1", 1_000), "issued in the future");
        assert!(refused(&with(|c| c["sub"] = "".into()), "n-1", 1_000) && refused(&with(|c| c["sub"] = "x".repeat(300).into()), "n-1", 1_000));
        for junk in ["", "a.b", "a.b.c.d", "a.!!!.c", "a.e30.c"] {
            assert!(refused(junk, "n-1", 1_000), "{junk}");
        }
    }

    #[test]
    fn the_address_is_trusted_only_with_the_services_guarantee_and_on_its_own_domain() {
        let who = |email: &str, verified: Option<bool>| Identity { subject: "s".into(), email: email.into(), verified, ..Default::default() };
        assert!(trusted(&setup(), &who("olga@corp.example", Some(true))));
        assert!(!trusted(&setup(), &who("olga@corp.example", Some(false))), "the service does not vouch for the address");
        assert!(!trusted(&setup(), &who("olga@corp.example", None)), "the service kept silent: that is not a guarantee");
        assert!(!trusted(&setup(), &who("olga@other.example", Some(true))), "a foreign domain");
        assert!(!trusted(&setup(), &who("olga@evilcorp.example", Some(true))) && !trusted(&setup(), &who("olga@sub.corp.example", Some(true))));
        assert!(!trusted(&setup(), &who("", Some(true))));
        // No domains named: nobody is recognised by address.
        assert!(!trusted(&Setup { domains: Vec::new(), ..setup() }, &who("olga@corp.example", Some(true))));

        // Google: an address is verified for anyone, so the organisation domain is checked too.
        let google = Setup { issuer: "https://accounts.google.com".into(), ..setup() };
        let mut person = who("olga@corp.example", Some(true));
        assert!(!trusted(&google, &person), "without the organisation domain: an outsider with a verified address");
        person.hosted = "corp.example".into();
        assert!(trusted(&google, &person));
        person.hosted = "other.example".into();
        assert!(!trusted(&google, &person));
    }

    #[test]
    fn at_microsoft_we_trust_the_sign_in_name_not_the_address_field() {
        let entra = Setup { issuer: "https://login.microsoftonline.com/9188040d-6c67-4c5b-b112-36a304b66dad/v2.0".into(), ..setup() };
        let claims = serde_json::json!({
            "iss": entra.issuer, "aud": "mailrust", "exp": 2_000, "nonce": "n-1", "sub": "pairwise-1",
            // The address field in someone else's directory can be anything.
            "email": "boss@corp.example", "preferred_username": "intruder@other.example"
        });
        let who = read_id_token(&entra, &token(claims), "n-1", 1_000).unwrap();
        assert_eq!((who.email.as_str(), who.verified), ("intruder@other.example", Some(true)));
        assert!(!trusted(&entra, &who), "the sign-in name domain is foreign");
        // A directory guest: their sign-in name is on the directory's service domain.
        let guest = serde_json::json!({ "iss": entra.issuer, "aud": "mailrust", "exp": 2_000, "nonce": "n-1", "sub": "pairwise-2",
            "email": "olga@corp.example", "preferred_username": "olga_corp.example#EXT#@tenant.onmicrosoft.com" });
        assert!(!trusted(&entra, &read_id_token(&entra, &token(guest), "n-1", 1_000).unwrap()));
        let own = serde_json::json!({ "iss": entra.issuer, "aud": "mailrust", "exp": 2_000, "nonce": "n-1", "sub": "pairwise-3", "preferred_username": "Olga@corp.example" });
        assert!(trusted(&entra, &read_id_token(&entra, &token(own), "n-1", 1_000).unwrap()));
        let nameless = serde_json::json!({ "iss": entra.issuer, "aud": "mailrust", "exp": 2_000, "nonce": "n-1", "sub": "pairwise-4", "email": "olga@corp.example" });
        let who = read_id_token(&entra, &token(nameless), "n-1", 1_000).unwrap();
        assert_eq!((who.email.as_str(), who.verified, trusted(&entra, &who)), ("", None, false));
    }

    #[test]
    fn the_service_must_name_itself_with_the_same_address_and_lead_outside() {
        let issuer = "https://id.corp.example/realms/main";
        let reply = |change: &dyn Fn(&mut Value)| {
            let mut value = serde_json::json!({
                "issuer": issuer,
                "authorization_endpoint": "https://id.corp.example/realms/main/auth",
                "token_endpoint": "https://id.corp.example/realms/main/token",
                "token_endpoint_auth_methods_supported": ["client_secret_basic", "client_secret_post"]
            });
            change(&mut value);
            read_discovery(issuer, &value.to_string())
        };
        let found = reply(&|_| {}).unwrap();
        assert_eq!((found.authorization_endpoint.as_str(), found.token_endpoint.as_str(), found.secret_in_body),
                   ("https://id.corp.example/realms/main/auth", "https://id.corp.example/realms/main/token", true));
        // The secret passing method is not named: so it is in the header.
        assert!(!reply(&|v| { v.as_object_mut().unwrap().remove("token_endpoint_auth_methods_supported"); }).unwrap().secret_in_body);
        assert!(!reply(&|v| v["token_endpoint_auth_methods_supported"] = serde_json::json!(["private_key_jwt"])).unwrap().secret_in_body);

        assert!(reply(&|v| v["issuer"] = "https://evil.example".into()).is_err(), "named itself with another address");
        assert!(reply(&|v| v["token_endpoint"] = "http://id.corp.example/token".into()).is_err(), "a code exchange without protection");
        assert!(reply(&|v| v["token_endpoint"] = "https://127.0.0.1/token".into()).is_err(), "a code exchange inside the network");
        assert!(reply(&|v| v["authorization_endpoint"] = "".into()).is_err());
        assert!(reply(&|v| { v.as_object_mut().unwrap().remove("token_endpoint"); }).is_err());
        assert!(read_discovery(issuer, "<html>not it</html>").is_err());
    }

    #[test]
    fn the_service_address_and_domains_are_normalised() {
        assert_eq!(clean_issuer(" https://id.corp.example/realms/main/ ").unwrap(), "https://id.corp.example/realms/main");
        assert_eq!(clean_issuer("https://accounts.google.com").unwrap(), "https://accounts.google.com");
        for bad in ["", "id.corp.example", "http://id.corp.example", "https://127.0.0.1/realm", "https://localhost/realm", "https://user:pass@id.corp.example",
                    "https://id.corp.example/realm?x=1", "https://id.corp.example/realm#x", "ftp://id.corp.example"] {
            assert!(clean_issuer(bad).is_err(), "{bad}");
        }
        assert_eq!(clean_domains(" Corp.Example, @fornax.org;\nsub.corp.example  corp.example "), vec!["corp.example", "fornax.org", "sub.corp.example"]);
        assert!(clean_domains("localhost, -, a..b, bücher.example, @").is_empty());
        assert_eq!(clean_domains(&(0..40).map(|n| format!("d{n}.example")).collect::<Vec<_>>().join(",")).len(), 20);
    }

    #[test]
    fn the_person_leaves_for_the_service_with_everything_needed_to_return() {
        let found = Discovery { authorization_endpoint: "https://id.corp.example/auth?kc=1".into(), token_endpoint: "https://id.corp.example/token".into(), secret_in_body: true };
        let url = authorize_url(&found, &setup(), "https://mailrust.com/login/sso/callback", "st-1", "n-1", "ch-1").unwrap();
        let query: std::collections::HashMap<String, String> = reqwest::Url::parse(&url).unwrap().query_pairs().map(|(k, v)| (k.into_owned(), v.into_owned())).collect();
        assert!(url.starts_with("https://id.corp.example/auth?kc=1&"));
        assert_eq!(
            (query["client_id"].as_str(), query["redirect_uri"].as_str(), query["response_type"].as_str(), query["scope"].as_str()),
            ("mailrust", "https://mailrust.com/login/sso/callback", "code", "openid email profile")
        );
        assert_eq!((query["state"].as_str(), query["nonce"].as_str(), query["code_challenge"].as_str(), query["code_challenge_method"].as_str()), ("st-1", "n-1", "ch-1", "S256"));
        // The application secret does not leave with the person.
        assert!(!url.contains("s3cret"));
        assert_eq!(form(&[("a", "x y&z"), ("b", "ü")]), "a=x+y%26z&b=%C3%BC");
    }
}
