// SPDX-License-Identifier: AGPL-3.0-only
//! The license: what unlocks the Business edition.
//!
//! Mail is always free and without counting mailboxes. Business (outreach, mailings,
//! deliverability, agents, SSO and the log) is unlocked by a key signed with our
//! private key (Ed25519). The public key is built in here: the key is checked without
//! the internet, it cannot be forged without the private one, and changing even
//! a letter in it breaks the signature.
//!
//! The key is a string `mrl1.<data>.<signature>`: the data is the license JSON
//! (to whom, how many mailboxes, until which day), both parts in base64url.
//! What is signed is not the data itself but the data after the line
//! `mailrust license v1\n`: that way a license signature never matches
//! the signature of anything else.
//!
//! The key lies in the installation's shared settings. When the term ends there is a week
//! of grace, then Business turns off, while mail works as it did.
//! More mailboxes than in the license does not turn Business off: the administrator
//! sees a warning, and the difference is accounted for at renewal.
//!
//! Without a key, Business can be tried once for two weeks.

use std::sync::Mutex;

use anyhow::{Context, Result};
use base64::Engine;
use chrono::{Duration, NaiveDate, TimeZone, Utc};
use serde::{Deserialize, Serialize};

use crate::store::Store;

/// The public key for license signatures (Ed25519). The private one lies only on
/// the seller's server: /etc/mailrust/license-signing.key.
const PUBLIC_KEY: &str = "9ee00b1a9dc01e74c5babc98aa271cb7e598a0be9dcd36e2c270e7748c52e622";

/// The key prefix: the first version format.
const PREFIX: &str = "mrl1";

/// What is signed before the data.
const CONTEXT: &[u8] = b"mailrust license v1\n";

/// Where the key is in the shared settings.
const SETTING: &str = "license";

/// When the trial started (seconds), in the same place.
const TRIAL_SETTING: &str = "license_trial";

/// How long the trial lasts.
pub const TRIAL_DAYS: i64 = 14;

/// Where to buy and renew.
pub const PRICING_URL: &str = "https://mailrust.com/pricing";

/// How many days after the end of the term Business still works: a renewal must not
/// stop campaigns at midnight.
pub const GRACE_DAYS: i64 = 7;

/// The license: what is signed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct License {
    /// The number: the license is found by it in correspondence and in the records.
    pub id: String,
    /// To whom: the buyer's name and address.
    pub to: String,
    /// The edition. Only one for now: `business`.
    pub plan: String,
    /// How many mailboxes; 0 means no limit.
    pub boxes: u32,
    /// From which day (UTC).
    pub from: NaiveDate,
    /// Until which day inclusive (UTC).
    pub until: NaiveDate,
    /// Modules this license leaves out. `cold`: the tools for writing to people who
    /// never contacted you (finding addresses on sites, AI openers about a stranger's
    /// site, rotating many mailboxes with a ramp-up, the press, hiring and link building
    /// goals). Licenses sold through the site (Polar) and the trial leave it out; it comes
    /// with a contract. Older keys have no list and keep everything they had.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub off: Vec<String>,
}

impl License {
    /// The second from which the term is over: the start of the day after `until`.
    pub fn ends_at(&self) -> i64 {
        let next = self.until.succ_opt().unwrap_or(self.until);
        Utc.from_utc_datetime(&next.and_hms_opt(0, 0, 0).unwrap_or_default()).timestamp()
    }
}

/// Why a key was not accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// Does not look like a key: wrong shape, broken parts, wrong JSON.
    Malformed,
    /// The signature is not ours.
    Forged,
    /// The term is already over.
    Expired,
}

impl Refusal {
    /// The word key for screens.
    pub fn word(self) -> &'static str {
        match self {
            Refusal::Malformed => "license_bad_form",
            Refusal::Forged => "license_bad_signature",
            Refusal::Expired => "license_bad_expired",
        }
    }

    /// The same for the command line, in English like all commands.
    pub fn text(self) -> &'static str {
        match self {
            Refusal::Malformed => "this is not a mailrust license key: check that it was copied whole",
            Refusal::Forged => "the license signature does not match: this key was not issued by mailrust",
            Refusal::Expired => "this license has already ended",
        }
    }
}

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn unb64(text: &str) -> Option<Vec<u8>> {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(text.trim_end_matches('=')).ok()
}

/// A key as a string: the data and the signature with the private key (PKCS#8, as
/// `openssl genpkey -algorithm ed25519` writes it, in DER).
pub fn issue(license: &License, pkcs8: &[u8]) -> Result<String> {
    let pair = ring::signature::Ed25519KeyPair::from_pkcs8_maybe_unchecked(pkcs8)
        .map_err(|_| anyhow::anyhow!("the license signing key is not an Ed25519 private key"))?;
    let data = serde_json::to_vec(license)?;
    let signature = pair.sign(&[CONTEXT, &data].concat());
    Ok(format!("{PREFIX}.{}.{}", b64(&data), b64(signature.as_ref())))
}

/// A private key from a PEM file, in DER.
pub fn private_key(pem: &str) -> Result<Vec<u8>> {
    let body: String = pem.lines().filter(|line| !line.starts_with("-----")).collect();
    base64::engine::general_purpose::STANDARD.decode(body.trim()).context("the license signing key is not PEM")
}

/// The key is parsed and the signature matches: the license data. The term is not looked at.
pub fn read(key: &str) -> Result<License, Refusal> {
    read_with(key, PUBLIC_KEY)
}

fn read_with(key: &str, public_hex: &str) -> Result<License, Refusal> {
    // A key is sent by email and copied from it: line breaks and spaces do not count.
    let key: String = key.chars().filter(|c| !c.is_whitespace()).collect();
    let mut parts = key.split('.');
    let (Some(PREFIX), Some(data), Some(signature), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
        return Err(Refusal::Malformed);
    };
    let (Some(data), Some(signature)) = (unb64(data), unb64(signature)) else {
        return Err(Refusal::Malformed);
    };
    // An Ed25519 signature is exactly 64 bytes: another length is a fragment, not a forgery.
    if data.is_empty() || signature.len() != 64 {
        return Err(Refusal::Malformed);
    }
    let public = hex::decode(public_hex).map_err(|_| Refusal::Forged)?;
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, public)
        .verify(&[CONTEXT, &data].concat(), &signature)
        .map_err(|_| Refusal::Forged)?;
    serde_json::from_slice(&data).map_err(|_| Refusal::Malformed)
}

/// The checked key: one per installation: the signature is not rechecked on
/// every page.
static CHECKED: Mutex<Option<(String, License)>> = Mutex::new(None);

fn installed(store: &Store) -> Option<License> {
    let key = store.global_setting(SETTING).ok().flatten()?;
    if let Ok(cache) = CHECKED.lock()
        && let Some((seen, license)) = cache.as_ref()
        && *seen == key
    {
        return Some(license.clone());
    }
    let license = read(&key).ok()?;
    if let Ok(mut cache) = CHECKED.lock() {
        *cache = Some((key, license.clone()));
    }
    Some(license)
}

/// What is up with Business on this installation now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    /// Neither a license nor a trial. `tried` means a trial already happened.
    Free { tried: bool },
    /// A trial is running, until this second.
    Trial { until: i64 },
    /// The license is active. `used` is how many mailboxes are connected.
    Active { license: License, used: usize },
    /// The term is over, grace is running, until this second.
    Grace { license: License, used: usize, until: i64 },
    /// The term is completely over.
    Expired { license: License, tried: bool },
}

impl Status {
    /// Whether Business works.
    pub fn business(&self) -> bool {
        matches!(self, Status::Trial { .. } | Status::Active { .. } | Status::Grace { .. })
    }

    /// The license, if there is one.
    pub fn license(&self) -> Option<&License> {
        match self {
            Status::Active { license, .. } | Status::Grace { license, .. } | Status::Expired { license, .. } => Some(license),
            Status::Free { .. } | Status::Trial { .. } => None,
        }
    }

    /// More mailboxes than in the license: (connected, licensed).
    pub fn over(&self) -> Option<(usize, u32)> {
        match self {
            Status::Active { license, used } | Status::Grace { license, used, .. }
                if license.boxes > 0 && *used > license.boxes as usize =>
            {
                Some((*used, license.boxes))
            }
            _ => None,
        }
    }

    /// Whether a trial can be started.
    pub fn can_try(&self) -> bool {
        matches!(self, Status::Free { tried: false } | Status::Expired { tried: false, .. })
    }
}

/// What is up with Business right now.
pub fn status(store: &Store) -> Status {
    status_at(store, Utc::now().timestamp())
}

fn status_at(store: &Store, now: i64) -> Status {
    let trial = store.global_setting(TRIAL_SETTING).ok().flatten().and_then(|at| at.trim().parse::<i64>().ok());
    // In hosting mode free mail of the host's customers is not counted: the host pays
    // for its own mailboxes and the customers' ones with Business.
    let used = || {
        if crate::hosting::on(store) { store.licensed_mailboxes().unwrap_or(0) } else { store.count_active_accounts().unwrap_or(0) }
    };
    judge(installed(store), trial, now, used)
}

/// The decision from the key, the trial start and the time, without the database, so it can be checked
/// by tests.
fn judge(license: Option<License>, trial: Option<i64>, now: i64, used: impl Fn() -> usize) -> Status {
    let trial_until = trial.map(|at| at + TRIAL_DAYS * 86_400);
    let trying = trial_until.filter(|until| now < *until);
    match license {
        Some(license) => {
            let ends = license.ends_at();
            let grace = ends + GRACE_DAYS * 86_400;
            if now < ends {
                Status::Active { license, used: used() }
            } else if now < grace {
                Status::Grace { license, used: used(), until: grace }
            } else if let Some(until) = trying {
                Status::Trial { until }
            } else {
                Status::Expired { license, tried: trial.is_some() }
            }
        }
        None => match trying {
            Some(until) => Status::Trial { until },
            None => Status::Free { tried: trial.is_some() },
        },
    }
}

/// Whether Business works: what pages, agents and background
/// passes ask.
pub fn business(store: &Store) -> bool {
    status(store).business()
}

/// Install a key. A foreign, broken or already expired one is not installed.
pub fn install(store: &Store, key: &str) -> Result<Result<License, Refusal>> {
    let license = match read(key) {
        Ok(license) => license,
        Err(refusal) => return Ok(Err(refusal)),
    };
    if Utc::now().timestamp() >= license.ends_at() + GRACE_DAYS * 86_400 {
        return Ok(Err(Refusal::Expired));
    }
    let key: String = key.chars().filter(|c| !c.is_whitespace()).collect();
    store.set_global_setting(SETTING, Some(&key))?;
    Ok(Ok(license))
}

/// Where an installation asks for the next key of a paid subscription.
pub const NEXT_URL: &str = "https://mailrust.com/license/next";

/// How many days before the end an installation starts asking for the next key.
pub const RENEW_DAYS: i64 = 10;

/// A subscription paid through the site renews by itself: near the end of the term
/// the installation shows its key to mailrust.com and installs the next one, if it is
/// already paid. `true`: a new key was installed. A key bought by invoice simply gets
/// "nothing newer" and stays as it is.
pub async fn renew(store: &Store) -> Result<bool> {
    let Some(key) = store.global_setting(SETTING)? else { return Ok(false) };
    let Some(license) = installed(store) else { return Ok(false) };
    let now = Utc::now().timestamp();
    if license.ends_at() - now > RENEW_DAYS * 86_400 || now >= license.ends_at() + GRACE_DAYS * 86_400 {
        return Ok(false);
    }
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .user_agent(concat!("mailrust/", env!("CARGO_PKG_VERSION")))
        .build()?;
    let body: String = form_urlencoded::Serializer::new(String::new()).append_pair("key", &key).finish();
    let response = client
        .post(NEXT_URL)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(body)
        .send()
        .await
        .context("mailrust.com did not answer")?;
    if response.status() != reqwest::StatusCode::OK {
        return Ok(false);
    }
    let next = response.text().await.unwrap_or_default();
    match read(next.trim()) {
        Ok(fresh) if fresh.id != license.id && fresh.until > license.until => {
            install(store, next.trim())?.map_err(|why| anyhow::anyhow!("the next key was refused: {why:?}"))?;
            tracing::info!("license: renewed by subscription, {} until {}", fresh.id, fresh.until);
            Ok(true)
        }
        _ => Ok(false),
    }
}

/// Where a hosting partner's installation reports its usage (`MAILRUST_USAGE_URL`
/// overrides it, for the test stand).
pub const USAGE_URL: &str = "https://mailrust.com/license/usage";

/// The plan of a hosting partner's key: billed by use, see `crate::polar`.
pub const HOSTING_PLAN: &str = "hosting";

/// A hosting partner's key pays for what its installation uses: once an hour it tells
/// mailrust.com how many mailboxes the license counts (only that number, nothing about
/// the mailboxes or the mail). mailrust.com bills the highest of the period, and renews
/// the key only while the installation reports. `true`: reported.
pub async fn report_usage(store: &Store) -> Result<bool> {
    let Some(key) = store.global_setting(SETTING)? else { return Ok(false) };
    let (license, used) = match status(store) {
        Status::Active { license, used } | Status::Grace { license, used, .. } => (license, used),
        _ => return Ok(false),
    };
    if license.plan != HOSTING_PLAN {
        return Ok(false);
    }
    let url = std::env::var("MAILRUST_USAGE_URL").ok().filter(|url| !url.trim().is_empty()).unwrap_or_else(|| USAGE_URL.to_string());
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .user_agent(concat!("mailrust/", env!("CARGO_PKG_VERSION")))
        .build()?;
    let body: String = form_urlencoded::Serializer::new(String::new())
        .append_pair("key", &key)
        .append_pair("mailboxes", &used.to_string())
        .finish();
    let response = client
        .post(url.trim())
        .header("content-type", "application/x-www-form-urlencoded")
        .body(body)
        .send()
        .await
        .context("mailrust.com did not answer")?;
    anyhow::ensure!(response.status().is_success(), "mailrust.com answered {}", response.status());
    Ok(true)
}

/// The module of tools for writing to strangers; see `License::off`.
pub const COLD: &str = "cold";

/// Whether this installation may use the cold tools: a working license that
/// does not leave them out. The trial does not include them: it shows what the site sells.
pub fn cold(store: &Store) -> bool {
    match status(store) {
        Status::Active { license, .. } | Status::Grace { license, .. } => !license.off.iter().any(|module| module == COLD),
        _ => false,
    }
}

/// Where an installation asks for a trial key: mailrust.com emails a 14-day key to
/// the address, the person pastes it like any key. Air-gapped servers start the trial
/// from the command line instead (`mailrust license trial`).
pub const TRIAL_URL: &str = "https://mailrust.com/trial/key";

/// Asks mailrust.com to email a trial key to this address (`MAILRUST_TRIAL_URL` overrides
/// the address, for the test stand).
pub async fn ask_trial_key(email: &str) -> Result<()> {
    let url = std::env::var("MAILRUST_TRIAL_URL").ok().filter(|url| !url.trim().is_empty()).unwrap_or_else(|| TRIAL_URL.to_string());
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .user_agent(concat!("mailrust/", env!("CARGO_PKG_VERSION")))
        .build()?;
    let body: String = form_urlencoded::Serializer::new(String::new()).append_pair("email", email.trim()).finish();
    let response = client
        .post(url.trim())
        .header("content-type", "application/x-www-form-urlencoded")
        .body(body)
        .send()
        .await
        .context("mailrust.com did not answer")?;
    anyhow::ensure!(response.status().is_success(), "mailrust.com answered {}", response.status());
    Ok(())
}

/// Start a trial. A second one is not allowed: `false`.
pub fn start_trial(store: &Store) -> Result<bool> {
    if !status(store).can_try() {
        return Ok(false);
    }
    store.set_global_setting(TRIAL_SETTING, Some(&Utc::now().timestamp().to_string()))?;
    Ok(true)
}

/// A new license number: the date and six random characters.
pub fn new_id() -> String {
    let mut bytes = [0u8; 3];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes).ok();
    format!("L-{}-{}", Utc::now().format("%Y%m%d"), hex::encode(bytes).to_uppercase())
}

/// A license for `days` days from today.
pub fn fresh(to: &str, boxes: u32, days: i64) -> License {
    starting(to, boxes, Utc::now().date_naive(), days)
}

/// A license for `days` days from the named day.
pub fn starting(to: &str, boxes: u32, from: NaiveDate, days: i64) -> License {
    License {
        id: new_id(),
        to: to.trim().to_string(),
        plan: "business".into(),
        boxes,
        from,
        until: from + Duration::days(days.max(1) - 1),
        off: Vec::new(),
    }
}

/// From which day to count a renewal: from the day after the end of the previous one if it
/// is still running, so paid days are not lost; if it ended, from today.
pub fn renewal_start(old_until: NaiveDate, today: NaiveDate) -> NaiveDate {
    old_until.succ_opt().unwrap_or(old_until).max(today)
}

/// License printing at the seller's: the path from `MAILRUST_LICENSE_SIGNING_KEY` or
/// what systemd handed over (`LoadCredential=license-signing:…`). The signing
/// file itself lies in /etc/mailrust, closed to the service: systemd reads it as
/// root and puts it into the service's private directory.
pub fn signing_pem() -> Option<String> {
    let path = std::env::var("MAILRUST_LICENSE_SIGNING_KEY")
        .ok()
        .filter(|path| !path.trim().is_empty())
        .or_else(|| std::env::var("CREDENTIALS_DIRECTORY").ok().map(|dir| format!("{dir}/license-signing")))?;
    std::fs::read_to_string(path.trim()).ok().filter(|pem| pem.contains("PRIVATE KEY"))
}

/// The seller's installation: the site and the license signing key are in place: licenses
/// are issued here (`/licenses`).
pub fn vendor() -> bool {
    crate::api::www::on() && signing_pem().is_some()
}

/// A license key signed with the seller's key. What is signed is checked right away with the built-in
/// public key: if the signing key is wrong, we learn it here, not at the buyer's.
pub fn sign(license: &License) -> Result<String> {
    let pem = signing_pem().context("the license signing key is not available here")?;
    let key = issue(license, &private_key(&pem)?)?;
    anyhow::ensure!(read(&key).is_ok(), "the key does not verify with the built-in public key: wrong signing key?");
    Ok(key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::KeyPair;

    /// A key pair only for tests: we sign with it and check with its own
    /// public part.
    fn pair() -> (Vec<u8>, String) {
        let pkcs8 = ring::signature::Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new()).unwrap();
        let pair = ring::signature::Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
        (pkcs8.as_ref().to_vec(), hex::encode(pair.public_key().as_ref()))
    }

    fn sample() -> License {
        License {
            id: "L-20261017-ABC123".into(),
            to: "Acme Inc <ops@acme.test>".into(),
            plan: "business".into(),
            boxes: 10,
            from: NaiveDate::from_ymd_opt(2026, 10, 17).unwrap(),
            until: NaiveDate::from_ymd_opt(2027, 10, 16).unwrap(),
            off: Vec::new(),
        }
    }

    #[test]
    fn modules_left_out_survive_the_key_and_old_keys_keep_everything() {
        let (pkcs8, public) = pair();
        let mut license = sample();
        license.off = vec![COLD.to_string()];
        let key = issue(&license, &pkcs8).unwrap();
        assert_eq!(read_with(&key, &public).unwrap().off, vec![COLD.to_string()]);
        // A key issued before the list existed carries no field and reads as "nothing left out".
        let old = issue(&sample(), &pkcs8).unwrap();
        let data = unb64(old.split('.').nth(1).unwrap()).unwrap();
        assert!(!String::from_utf8(data).unwrap().contains("off"));
        assert!(read_with(&old, &public).unwrap().off.is_empty());
    }

    #[test]
    fn a_key_is_read_with_the_same_signature() {
        let (private, public) = pair();
        let key = issue(&sample(), &private).unwrap();
        assert!(key.starts_with("mrl1."));
        assert_eq!(read_with(&key, &public), Ok(sample()));
        // Line breaks from an email do not bother the key.
        let wrapped: String = key.chars().enumerate().flat_map(|(i, c)| if i % 40 == 39 { vec![c, '\n'] } else { vec![c] }).collect();
        assert_eq!(read_with(&format!("  {wrapped}\n"), &public), Ok(sample()));
    }

    #[test]
    fn a_foreign_signature_and_edited_data_do_not_pass() {
        let (private, public) = pair();
        let (_, stranger) = pair();
        let key = issue(&sample(), &private).unwrap();
        assert_eq!(read_with(&key, &stranger), Err(Refusal::Forged));
        // More mailboxes: the data is different, the signature is old.
        let mut more = sample();
        more.boxes = 0;
        let forged_data = b64(&serde_json::to_vec(&more).unwrap());
        let parts: Vec<&str> = key.split('.').collect();
        assert_eq!(read_with(&format!("mrl1.{forged_data}.{}", parts[2]), &public), Err(Refusal::Forged));
        // Our production key will not accept a foreign test signature either.
        assert_eq!(read(&key), Err(Refusal::Forged));
    }

    #[test]
    fn not_a_key_is_not_a_key() {
        for junk in ["", "mrl1", "mrl1..", "mrl2.YQ.YQ", "mrl1.***.YQ", "mrl1.YQ.YQ.YQ", "hello"] {
            assert_eq!(read(junk), Err(Refusal::Malformed), "{junk}");
        }
    }

    #[test]
    fn term_grace_and_trial() {
        let license = sample();
        let ends = license.ends_at();
        assert_eq!(ends, Utc.with_ymd_and_hms(2027, 10, 17, 0, 0, 0).unwrap().timestamp());
        let used = || 3;
        assert!(matches!(judge(Some(license.clone()), None, ends - 1, used), Status::Active { .. }));
        let grace = judge(Some(license.clone()), None, ends, used);
        assert!(matches!(grace, Status::Grace { .. }) && grace.business());
        let over = judge(Some(license.clone()), None, ends + GRACE_DAYS * 86_400, used);
        assert!(matches!(over, Status::Expired { tried: false, .. }) && !over.business() && over.can_try());

        // The trial: two weeks, once.
        let start = 1_800_000_000;
        assert!(matches!(judge(None, Some(start), start + 86_400, used), Status::Trial { .. }));
        let after = judge(None, Some(start), start + TRIAL_DAYS * 86_400, used);
        assert_eq!(after, Status::Free { tried: true });
        assert!(!after.can_try() && !after.business());
        assert!(Status::Free { tried: false }.can_try());
    }

    #[test]
    fn extra_mailboxes_only_warn() {
        let mut license = sample();
        let status = judge(Some(license.clone()), None, license.ends_at() - 10, || 12);
        assert_eq!(status.over(), Some((12, 10)));
        assert!(status.business());
        license.boxes = 0;
        assert_eq!(judge(Some(license.clone()), None, license.ends_at() - 10, || 500).over(), None);
    }

    #[test]
    fn a_renewal_does_not_lose_paid_days() {
        let day = |y, m, d| NaiveDate::from_ymd_opt(y, m, d).unwrap();
        // Still running: from the day after the end.
        assert_eq!(renewal_start(day(2027, 3, 1), day(2027, 2, 10)), day(2027, 3, 2));
        // Ended: from today.
        assert_eq!(renewal_start(day(2027, 3, 1), day(2027, 4, 5)), day(2027, 4, 5));
        let next = starting("Acme", 10, day(2027, 3, 2), 365);
        assert_eq!(next.until, day(2028, 2, 29));
    }

    #[test]
    fn no_site_and_no_signing_key_means_no_issuing() {
        // There is neither a site nor a signing key in tests: an ordinary installation does not issue licenses.
        assert!(!vendor());
    }

    #[test]
    fn a_fresh_one_year_license_ends_in_a_year() {
        let license = fresh(" Acme ", 50, 365);
        assert_eq!(license.to, "Acme");
        assert_eq!((license.until - license.from).num_days(), 364);
        assert!(license.id.starts_with("L-") && license.id.len() == 17, "{}", license.id);
    }
}
