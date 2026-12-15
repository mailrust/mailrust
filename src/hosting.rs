// SPDX-License-Identifier: LicenseRef-mailrust-EE
//! Hosting mode: mailrust in front of a host's mail server, for all of its customers.
//!
//! A host already runs a mail server (Dovecot, Exim, Postfix) and a dated webmail
//! on top of it. In hosting mode mailrust takes that webmail's place:
//!
//!   * **sign-in with the mailbox.** A customer types their address and the mailbox
//!     password. The password is checked by the host's own IMAP server, not by us: on
//!     the first sign-in mailrust makes the person and connects the mailbox by itself,
//!     and when the password changes in the host's panel, the next sign-in carries the
//!     new one over. There is no second account and nothing to sync;
//!   * **spaces.** Every customer is a space: the domain of their address. People of one
//!     space share mailboxes, the directory and campaign teams with each other, and do
//!     not see anyone from another space, not even by guessing numbers in a form;
//!   * **Business per mailbox.** Mail is free for every mailbox. The host turns Business
//!     on for the mailboxes that bought it and pays for those (see `crate::api::hosting`);
//!   * **the host's brand.** Its name, logo and colour instead of mailrust's, on every
//!     screen and in the emails mailrust writes itself.
//!
//! The settings are installation-wide and only the administrator (the host) changes
//! them: in Admin, Hosting, or through the hosting API.

use std::sync::RwLock;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::crypto::MasterKey;
use crate::store::Store;
use crate::store::models::Security;
use crate::store::users::{NewAccount, User};

/// Where the settings lie in the installation's shared settings.
const SETTING: &str = "hosting";
const BRAND_SETTING: &str = "brand";
/// The hosting API key's fingerprint.
const API_SETTING: &str = "hosting_api";

/// The hosting API key prefix: a key is recognised in a config or a log at a glance.
pub const API_PREFIX: &str = "mrh_";

/// How long the host's mail server has to answer a sign-in.
const SIGN_IN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(25);

/// Hosting mode settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Setup {
    pub on: bool,
    /// The host's IMAP server: where the password is checked and the mail is read.
    pub imap_host: String,
    pub imap_port: u16,
    pub imap_security: String,
    /// A pinned certificate fingerprint (SHA-256, hex) for a server with its own
    /// certificate; empty means the usual check against root authorities.
    pub imap_trust: String,
    pub smtp_host: String,
    pub smtp_port: u16,
    pub smtp_security: String,
    pub smtp_trust: String,
    /// The domains whose mailboxes may sign in, lowercase. Empty means any domain the
    /// mail server lets in.
    pub domains: Vec<String>,
    /// Business is on for a new mailbox from its first sign-in. Off by default: the host
    /// turns it on for those who paid.
    pub business_default: bool,
    /// Domains whose mail lives on another server of the host: a host with many servers
    /// runs one mailrust for all of them. The fields above are the server for the rest.
    pub servers: Vec<Server>,
    /// How many emails a day a customer's mailbox may send; 0 means no limit. One
    /// customer sending spam gets the host's address blacklisted for everyone.
    pub send_limit: i64,
}

/// The default daily limit of a customer's mailbox: plenty for a person and a small
/// newsletter, too little for a spammer to matter.
pub const SEND_LIMIT: i64 = 500;

/// A mail server of the host: for one domain, or for all (`domain` empty).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Server {
    pub domain: String,
    pub imap_host: String,
    pub imap_port: u16,
    pub imap_security: String,
    /// A pinned certificate fingerprint, normalised; empty is the usual check.
    pub imap_trust: String,
    pub smtp_host: String,
    pub smtp_port: u16,
    pub smtp_security: String,
    pub smtp_trust: String,
}

impl Server {
    pub fn imap_security(&self) -> Security {
        Security::parse(&self.imap_security).unwrap_or(Security::Tls)
    }

    pub fn smtp_security(&self) -> Security {
        Security::parse(&self.smtp_security).unwrap_or(Security::Tls)
    }

    /// Cleaned: hosts lowercase and sane, ports set, fingerprints normalised.
    pub fn tidy(mut self) -> Result<Self> {
        self.domain = self.domain.trim().trim_start_matches('@').to_lowercase();
        anyhow::ensure!(
            self.domain.is_empty() || crate::store::contacts::looks_like_address(&format!("x@{}", self.domain)),
            crate::i18n::told("told_hosting_domain")
        );
        self.imap_host = self.imap_host.trim().to_lowercase();
        self.smtp_host = self.smtp_host.trim().to_lowercase();
        for host in [&self.imap_host, &self.smtp_host] {
            anyhow::ensure!(
                host.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '[' | ']')),
                crate::i18n::told("told_hosting_host")
            );
        }
        self.imap_security = self.imap_security().as_str().to_string();
        self.smtp_security = self.smtp_security().as_str().to_string();
        if self.imap_port == 0 {
            self.imap_port = 993;
        }
        if self.smtp_port == 0 {
            self.smtp_port = 465;
        }
        for print in [&mut self.imap_trust, &mut self.smtp_trust] {
            let given = print.trim().to_string();
            *print = Setup::trust(&given).unwrap_or_default();
            anyhow::ensure!(given.is_empty() || !print.is_empty(), crate::i18n::told("told_hosting_print"));
        }
        Ok(self)
    }

    fn complete(&self) -> bool {
        !self.imap_host.is_empty() && !self.smtp_host.is_empty()
    }
}

impl Default for Setup {
    fn default() -> Self {
        Self {
            on: false,
            imap_host: String::new(),
            imap_port: 993,
            imap_security: "tls".into(),
            imap_trust: String::new(),
            smtp_host: String::new(),
            smtp_port: 465,
            smtp_security: "tls".into(),
            smtp_trust: String::new(),
            domains: Vec::new(),
            business_default: false,
            servers: Vec::new(),
            send_limit: SEND_LIMIT,
        }
    }
}

impl Setup {
    /// The server for every domain without one of its own.
    pub fn default_server(&self) -> Server {
        Server {
            domain: String::new(),
            imap_host: self.imap_host.clone(),
            imap_port: self.imap_port,
            imap_security: self.imap_security.clone(),
            imap_trust: self.imap_trust.clone(),
            smtp_host: self.smtp_host.clone(),
            smtp_port: self.smtp_port,
            smtp_security: self.smtp_security.clone(),
            smtp_trust: self.smtp_trust.clone(),
        }
    }

    /// Where a domain's mail lives.
    pub fn server_for(&self, domain: &str) -> Server {
        self.servers.iter().find(|s| s.domain == domain).cloned().unwrap_or_else(|| self.default_server())
    }

    /// Sets a server of its own for a domain, or (`None`) sends the domain back to the
    /// default one.
    pub fn put_server(&mut self, domain: &str, server: Option<Server>) {
        self.servers.retain(|s| s.domain != domain);
        if let Some(mut server) = server {
            server.domain = domain.to_string();
            self.servers.push(server);
            self.servers.sort_by(|a, b| a.domain.cmp(&b.domain));
        }
    }

    /// A fingerprint as it is stored on a mailbox: `None` for the usual check.
    fn trust(print: &str) -> Option<String> {
        let print = print.trim().to_lowercase().replace(':', "");
        crate::trust::is_print(&print).then_some(print)
    }

    /// The settings are complete enough to let anyone in.
    pub fn ready(&self) -> bool {
        self.on && !self.imap_host.trim().is_empty() && !self.smtp_host.trim().is_empty()
    }

    /// Whether this address may sign in with its mailbox.
    pub fn admits(&self, address: &str) -> bool {
        let Some(domain) = domain_of(address) else { return false };
        self.ready()
            && (self.domains.is_empty() || self.domains.iter().any(|d| *d == domain) || self.servers.iter().any(|s| s.domain == domain))
    }

    /// The settings from a form or the API, cleaned: what is stored is always sane.
    pub fn tidy(mut self) -> Result<Self> {
        let main = self.default_server().tidy()?;
        anyhow::ensure!(!self.on || main.complete(), crate::i18n::told("told_hosting_host"));
        self.imap_host = main.imap_host;
        self.imap_port = main.imap_port;
        self.imap_security = main.imap_security;
        self.imap_trust = main.imap_trust;
        self.smtp_host = main.smtp_host;
        self.smtp_port = main.smtp_port;
        self.smtp_security = main.smtp_security;
        self.smtp_trust = main.smtp_trust;
        let mut servers = Vec::new();
        for server in std::mem::take(&mut self.servers) {
            let server = server.tidy()?;
            anyhow::ensure!(!server.domain.is_empty() && server.complete(), crate::i18n::told("told_hosting_host"));
            servers.retain(|s: &Server| s.domain != server.domain);
            servers.push(server);
        }
        servers.sort_by(|a, b| a.domain.cmp(&b.domain));
        self.servers = servers;
        self.send_limit = self.send_limit.max(0);
        let mut domains: Vec<String> = self
            .domains
            .iter()
            .flat_map(|line| line.split([',', ' ', '\n', '\r', '\t']))
            .map(|d| d.trim().trim_start_matches('@').to_lowercase())
            .filter(|d| !d.is_empty())
            .collect();
        for domain in &domains {
            anyhow::ensure!(crate::store::contacts::looks_like_address(&format!("x@{domain}")), crate::i18n::told("told_hosting_domain"));
        }
        domains.sort();
        domains.dedup();
        self.domains = domains;
        Ok(self)
    }
}

/// The host's brand.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Brand {
    /// The product name instead of "mailrust".
    pub name: String,
    /// The accent colour, `#rrggbb`.
    pub accent: String,
    /// The logo file name in the data folder (`brand/`), empty without a logo.
    pub logo: String,
    /// The logo already has the name drawn in it: no text next to it. The name stays
    /// in the tab title and the installed app.
    pub logo_only: bool,
}

impl Brand {
    pub fn tidy(mut self) -> Result<Self> {
        self.name = self.name.trim().chars().filter(|c| !c.is_control()).take(40).collect();
        self.accent = self.accent.trim().to_lowercase();
        if !self.accent.is_empty() && !self.accent.starts_with('#') {
            self.accent.insert(0, '#');
        }
        anyhow::ensure!(self.accent.is_empty() || parse_hex(&self.accent).is_some(), crate::i18n::told("told_brand_color"));
        // Without a picture there is nothing to show instead of the name.
        self.logo_only &= !self.logo.is_empty();
        Ok(self)
    }

    /// Nothing is set: the installation looks like mailrust.
    pub fn empty(&self) -> bool {
        self.name.is_empty() && self.accent.is_empty() && self.logo.is_empty()
    }

    /// The accent colours for the page head: the same three tokens the styles use.
    /// The line colour on a light page is the accent darkened: a light accent on white
    /// is unreadable as a line or a link.
    pub fn css(&self) -> String {
        let Some((r, g, b)) = parse_hex(&self.accent) else { return String::new() };
        let dark = |c: u8| ((c as f64) * 0.55).round() as u8;
        let line = format!("#{:02x}{:02x}{:02x}", dark(r), dark(g), dark(b));
        // Text on the accent: black on a light accent, white on a dark one.
        let light = 0.2126 * lin(r) + 0.7152 * lin(g) + 0.0722 * lin(b) > 0.3;
        let ink = if light { "#0b0b0c" } else { "#fafaf9" };
        format!(":root{{--accent:{0};--accent-ink:{ink};--accent-line:light-dark({line},{0});}}", self.accent)
    }
}

fn lin(c: u8) -> f64 {
    let c = c as f64 / 255.0;
    if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
}

fn parse_hex(value: &str) -> Option<(u8, u8, u8)> {
    let hex = value.strip_prefix('#')?;
    if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let part = |at: usize| u8::from_str_radix(&hex[at..at + 2], 16).ok();
    Some((part(0)?, part(2)?, part(4)?))
}

/// The domain of an address, lowercase; `None` if it is not an address.
pub fn domain_of(address: &str) -> Option<String> {
    let address = address.trim().to_lowercase();
    let (local, domain) = address.rsplit_once('@')?;
    (!local.is_empty() && crate::store::contacts::looks_like_address(&address)).then(|| domain.to_string())
}

/// The settings as read last: asked on every page, read from the database once.
static SETUP: RwLock<Option<Setup>> = RwLock::new(None);

/// The brand in force: what the dictionary and the page head use. The dictionary has no
/// database at hand, so the brand lives here, set at start and on every change.
static BRAND: RwLock<Option<Brand>> = RwLock::new(None);

/// Hosting mode settings.
pub fn setup(store: &Store) -> Setup {
    if let Ok(cache) = SETUP.read()
        && let Some(setup) = cache.as_ref()
    {
        return setup.clone();
    }
    let setup: Setup = store
        .global_setting(SETTING)
        .ok()
        .flatten()
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_default();
    if let Ok(mut cache) = SETUP.write() {
        *cache = Some(setup.clone());
    }
    setup
}

/// Whether hosting mode is on.
pub fn on(store: &Store) -> bool {
    setup(store).on
}

/// Saves the settings. Returns the mailboxes whose server changed: the pool must drop
/// their connections, which still go to the old one.
pub fn save(store: &Store, setup: &Setup) -> Result<Vec<i64>> {
    store.set_global_setting(SETTING, Some(&serde_json::to_string(setup)?))?;
    if let Ok(mut cache) = SETUP.write() {
        *cache = Some(setup.clone());
    }
    refresh(store);
    // Every customer's mailboxes follow the server of their domain.
    let mut moved = Vec::new();
    if setup.ready() {
        for domain in store.space_names()? {
            moved.extend(store.point_space(&domain, &setup.server_for(&domain))?);
        }
    }
    Ok(moved)
}

/// A day (`YYYY-MM-DD`, UTC) of a moment.
pub fn day_of(at: i64) -> String {
    chrono::DateTime::from_timestamp(at, 0).unwrap_or_default().format("%Y-%m-%d").to_string()
}

fn today() -> String {
    day_of(chrono::Utc::now().timestamp())
}

/// How many more emails a mailbox may send today. `None`: no limit, it is the host's
/// own mailbox or the host set none.
pub fn sends_left(store: &Store, account_id: i64) -> Option<i64> {
    let own = store.customer_limit(account_id).ok().flatten()?;
    let limit = own.unwrap_or_else(|| setup(store).send_limit);
    if limit <= 0 {
        return None;
    }
    Some((limit - store.sent_on(account_id, &today()).unwrap_or(0)).max(0))
}

/// Whether a mailbox may send now: a customer's mailbox stops for the day at its limit.
pub fn may_send(store: &Store, account_id: i64) -> bool {
    sends_left(store, account_id) != Some(0)
}

/// Counts emails a customer's mailbox handed to the server.
pub fn spent(store: &Store, account_id: i64, count: usize) {
    if count == 0 || !matches!(store.customer_limit(account_id), Ok(Some(_))) {
        return;
    }
    if let Err(e) = store.add_sent(account_id, &today(), count as i64) {
        tracing::warn!("hosting: sends of mailbox {account_id} not counted: {e:#}");
    }
}

/// The start of the next day (UTC): when a mailbox that used up its day may send again.
pub fn tomorrow() -> i64 {
    let now = chrono::Utc::now().timestamp();
    now - now.rem_euclid(86_400) + 86_400
}

/// Writes down how many mailboxes have Business today. Called by the background pass.
pub fn note_usage(store: &Store) {
    if !on(store) {
        return;
    }
    match store.business_mailboxes() {
        Ok(count) => {
            if let Err(e) = store.note_usage(&today(), count) {
                tracing::warn!("hosting: usage not written down: {e:#}");
            }
        }
        Err(e) => tracing::warn!("hosting: usage not counted: {e:#}"),
    }
}

/// The month's highest day of Business mailboxes, this month (`YYYY-MM`).
pub fn month() -> String {
    today()[..7].to_string()
}

/// The brand as saved, whether or not it is in force.
pub fn saved_brand(store: &Store) -> Brand {
    store
        .global_setting(BRAND_SETTING)
        .ok()
        .flatten()
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_default()
}

pub fn save_brand(store: &Store, brand: &Brand) -> Result<()> {
    if brand.empty() {
        store.set_global_setting(BRAND_SETTING, None)?;
    } else {
        store.set_global_setting(BRAND_SETTING, Some(&serde_json::to_string(brand)?))?;
    }
    refresh(store);
    Ok(())
}

/// Puts the brand in force or takes it away. A brand works in hosting mode with an
/// active license: it is what the host pays for, not a way to rename a free
/// installation. Called at start, on every change of the settings or the license,
/// and by the background pass, which notices a license running out.
pub fn refresh(store: &Store) {
    let brand = saved_brand(store);
    let live = (on(store) && crate::license::business(store) && !brand.empty()).then_some(brand);
    if let Ok(mut current) = BRAND.write()
        && *current != live
    {
        *current = live;
        crate::i18n::forget_brand();
    }
}

/// The brand in force, if any.
pub fn brand() -> Option<Brand> {
    BRAND.read().ok().and_then(|brand| brand.clone())
}

/// The address the brand logo is served at; the number changes with the file, so a
/// browser never shows the old logo from its cache.
pub fn logo_url(brand: &Brand) -> String {
    if brand.logo.is_empty() { String::new() } else { format!("/brand/logo?v={}", brand.logo.split(['-', '.']).nth(1).unwrap_or("0")) }
}

/// What the dictionary says with the brand: every "mailrust" becomes the host's name.
/// Addresses (`mailrust.com`) and commands (`mailrust license …`) stay: they are
/// real places and real commands, and only the host's staff read them.
pub fn rename(text: &str, name: &str) -> String {
    const WORD: &str = "mailrust";
    if !text.contains(WORD) {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(WORD) {
        out.push_str(&rest[..at]);
        let after = &rest[at + WORD.len()..];
        let glued_before = rest[..at].chars().next_back().is_some_and(|c| c.is_alphanumeric() || matches!(c, '.' | '/' | '@' | '`' | '-' | '_'));
        let glued_after = after.chars().next().is_some_and(|c| c.is_alphanumeric() || matches!(c, '/' | '@' | '-' | '_'))
            || after.starts_with(".com")
            || after.starts_with(' ') && (after[1..].starts_with("license") || after[1..].starts_with("setup") || after[1..].starts_with("update"));
        out.push_str(if glued_before || glued_after { WORD } else { name });
        rest = after;
    }
    out.push_str(rest);
    out
}

/// Whether the mail server answers at the address in the settings: a connection, no sign-in.
pub async fn reach(server: &Server) -> Result<()> {
    tokio::time::timeout(SIGN_IN_TIMEOUT, crate::imap::observe(&server.imap_host, server.imap_port, server.imap_security()))
        .await
        .context("the mail server did not answer in time")??;
    Ok(())
}

/// What became of a sign-in with a mailbox.
#[derive(Debug, PartialEq, Eq)]
pub enum SignIn {
    /// Let in: the person, and whether the mailbox password changed (then the pool must
    /// drop the connection that holds the old one).
    Admitted { user_id: i64, account_id: i64, renewed: bool },
    /// Not a mailbox of this host, a local login, or the server said no.
    Refused,
    /// The mail server did not answer or failed: the password may well be right.
    Unreachable,
}

/// Signs a person in with their mailbox and its password.
///
/// The password is checked by the host's IMAP server. A local person (the host's staff,
/// with a login of ours) is never signed in this way, even if their login looks like an
/// address: their password is ours, and a mailbox of the same name is somebody else.
///
/// `origin` is the address of the person at the screen. It goes to the mail server with
/// the sign-in (IMAP `ID`, `x-originating-ip`): a Dovecot that trusts mailrust then
/// blames a password guesser, not mailrust, and its fail2ban bans the guesser instead
/// of locking every customer out.
pub async fn sign_in(store: &Store, key: &MasterKey, address: &str, password: &str, origin: Option<&str>) -> Result<SignIn> {
    let setup = setup(store);
    let address = address.trim().to_lowercase();
    if !setup.admits(&address) || password.is_empty() {
        return Ok(SignIn::Refused);
    }
    let server = setup.server_for(&domain_of(&address).unwrap_or_default());
    let known = store.find_user_by_login(&address)?;
    if let Some(user) = &known
        && (!user.mailbox || !user.is_active)
    {
        return Ok(SignIn::Refused);
    }

    let config = crate::imap::ImapConfig::new(&server.imap_host, &address, password)
        .with_port(server.imap_port)
        .with_security(server.imap_security())
        .with_trust(crate::trust::policy(Setup::trust(&server.imap_trust).as_deref()))
        .with_origin(origin);
    match tokio::time::timeout(SIGN_IN_TIMEOUT, crate::imap::ImapConnection::connect(&config)).await {
        Ok(Ok(connection)) => {
            connection.logout().await.ok();
        }
        Ok(Err(e)) if said_no(&e) => return Ok(SignIn::Refused),
        Ok(Err(e)) => {
            tracing::warn!("hosting: the mail server failed on a sign-in of {address}: {e:#}");
            return Ok(SignIn::Unreachable);
        }
        Err(_) => {
            tracing::warn!("hosting: the mail server did not answer a sign-in of {address} in time");
            return Ok(SignIn::Unreachable);
        }
    }

    let user_id = match known {
        Some(user) => user.id,
        None => {
            let id = store.create_mailbox_user(&address, setup.business_default)?;
            crate::audit::note_system(store, "hosting_mailbox_added", &address, "sign-in");
            id
        }
    };
    store.touch_login(user_id)?;
    store.clear_refused(user_id)?;

    // The mailbox: connected on the first sign-in, its password carried over on the next ones.
    let own = store.list_accounts(user_id)?.into_iter().find(|a| a.user_id == user_id && a.email.eq_ignore_ascii_case(&address));
    let (account_id, renewed) = match own {
        Some(account) => {
            let same = store.imap_password(key, account.id).is_ok_and(|saved| saved == password);
            if !same {
                store.set_account_password(key, user_id, account.id, password)?;
            }
            (account.id, !same)
        }
        None => {
            let id = store.create_account(
                key,
                &NewAccount {
                    user_id,
                    label: address.clone(),
                    email: address.clone(),
                    color: String::new(),
                    imap_host: server.imap_host.clone(),
                    imap_port: server.imap_port,
                    imap_security: server.imap_security(),
                    imap_user: address.clone(),
                    imap_password: password.to_string(),
                    smtp_host: server.smtp_host.clone(),
                    smtp_port: server.smtp_port,
                    smtp_security: server.smtp_security(),
                    smtp_user: address.clone(),
                    smtp_password: password.to_string(),
                    imap_trust: Setup::trust(&server.imap_trust),
                    smtp_trust: Setup::trust(&server.smtp_trust),
                },
            )?;
            (id, false)
        }
    };
    Ok(SignIn::Admitted { user_id, account_id, renewed })
}

/// Whether the host's server still takes the saved password of a customer's mailbox:
/// asked after a sync failed. `None`: the server did not answer, nothing is known.
pub async fn still_taken(store: &Store, key: &MasterKey, account: &crate::store::users::Account) -> Option<bool> {
    let config = crate::mailops::imap_config(store, key, account).ok()?;
    match tokio::time::timeout(SIGN_IN_TIMEOUT, crate::imap::ImapConnection::connect(&config)).await {
        Ok(Ok(connection)) => {
            connection.logout().await.ok();
            Some(true)
        }
        Ok(Err(e)) if said_no(&e) => Some(false),
        _ => None,
    }
}

/// The server answered the sign-in with NO: the address or the password is wrong.
/// Anything else (no connection, a certificate, a timeout) is the server's trouble.
fn said_no(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| matches!(cause.downcast_ref::<async_imap::error::Error>(), Some(async_imap::error::Error::No(_))))
}

/// Whether one person may see another: in a list of people to share a mailbox with,
/// to invite into a campaign, in the directory. The host's staff (empty space) see
/// everyone; a customer sees only their own space.
pub fn sees(viewer: &User, other: &User) -> bool {
    viewer.space.is_empty() || viewer.space == other.space
}

/// The hosting API key, if it is right.
pub fn api_key_ok(store: &Store, secret: &str) -> bool {
    let secret = secret.trim();
    if !secret.starts_with(API_PREFIX) {
        return false;
    }
    let Ok(Some(saved)) = store.global_setting(API_SETTING) else { return false };
    let given = crate::store::apikeys::digest(secret);
    // Comparing fingerprints, not keys: the time of a comparison says nothing about the key.
    saved.len() == given.len() && saved.bytes().zip(given.bytes()).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0
}

/// Makes a new hosting API key: the previous one stops working. The key is returned
/// once; only its fingerprint is kept.
pub fn new_api_key(store: &Store) -> Result<String> {
    let secret = format!("{API_PREFIX}{}", crate::store::outreach::new_token()?);
    store.set_global_setting(API_SETTING, Some(&crate::store::apikeys::digest(&secret)))?;
    Ok(secret)
}

pub fn api_key_set(store: &Store) -> bool {
    store.global_setting(API_SETTING).ok().flatten().is_some()
}

pub fn drop_api_key(store: &Store) -> Result<()> {
    store.set_global_setting(API_SETTING, None)
}

/// The brand logo: what kind of file this is, by its content, or `None` for anything
/// that is not a picture. SVG is accepted: hosts keep their logos in it; it is served
/// with a policy that forbids scripts.
pub fn logo_kind(bytes: &[u8]) -> Option<&'static str> {
    match bytes {
        b if b.starts_with(b"\x89PNG") => Some("png"),
        b if b.starts_with(&[0xFF, 0xD8, 0xFF]) => Some("jpg"),
        b if b.starts_with(b"RIFF") && b.get(8..12) == Some(b"WEBP".as_slice()) => Some("webp"),
        b => {
            let head = String::from_utf8_lossy(&b[..b.len().min(1024)]).to_lowercase();
            let head = head.trim_start_matches('\u{feff}').trim_start();
            (head.starts_with("<svg") || (head.starts_with("<?xml") && head.contains("<svg"))).then_some("svg")
        }
    }
}

/// Saves a new logo next to the data and returns its file name.
pub fn store_logo(data_dir: &std::path::Path, bytes: &[u8]) -> Result<String> {
    let kind = logo_kind(bytes).context("not a picture")?;
    let dir = data_dir.join("brand");
    std::fs::create_dir_all(&dir)?;
    let name = format!("logo-{}.{kind}", chrono::Utc::now().timestamp_millis());
    std::fs::write(dir.join(&name), bytes)?;
    Ok(name)
}

/// A logo file name that we could have written ourselves: only such a name goes into a path.
pub fn safe_logo_name(name: &str) -> bool {
    name.starts_with("logo-") && !name.contains("..") && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_brand_renames_the_product_but_not_addresses_or_commands() {
        assert_eq!(rename("mailrust was updated to 1.2", "HostMail"), "HostMail was updated to 1.2");
        assert_eq!(rename("Name in mailrust", "HostMail"), "Name in HostMail");
        assert_eq!(rename("mailrust.com could not be reached", "HostMail"), "mailrust.com could not be reached");
        assert_eq!(rename("run `mailrust license trial`", "HostMail"), "run `mailrust license trial`");
        assert_eq!(rename("write to mailrust@mailrust.com", "HostMail"), "write to mailrust@mailrust.com");
        assert_eq!(rename("served by mailrust.", "HostMail"), "served by HostMail.");
        assert_eq!(rename("nothing here", "HostMail"), "nothing here");
    }

    #[test]
    fn a_domain_comes_from_an_address_only() {
        assert_eq!(domain_of(" Anna@Firma.DE ").as_deref(), Some("firma.de"));
        assert_eq!(domain_of("anna"), None);
        assert_eq!(domain_of("@firma.de"), None);
    }

    #[test]
    fn only_listed_domains_sign_in_when_there_is_a_list() {
        let mut setup = Setup { on: true, imap_host: "mail.host".into(), smtp_host: "mail.host".into(), ..Setup::default() };
        assert!(setup.admits("anna@firma.de"));
        setup.domains = vec!["firma.de".into()];
        assert!(setup.admits("anna@firma.de"));
        assert!(!setup.admits("anna@other.de"));
        setup.on = false;
        assert!(!setup.admits("anna@firma.de"));
    }

    #[test]
    fn settings_are_cleaned_before_saving() {
        let setup = Setup {
            on: true,
            imap_host: " Mail.Host.DE ".into(),
            smtp_host: "mail.host.de".into(),
            imap_port: 0,
            imap_security: "nonsense".into(),
            domains: vec!["@Firma.de, b.de\nfirma.de".into()],
            imap_trust: "AB:".repeat(32),
            ..Setup::default()
        }
        .tidy()
        .unwrap();
        assert_eq!(setup.imap_host, "mail.host.de");
        assert_eq!(setup.imap_port, 993);
        assert_eq!(setup.imap_security, "tls");
        assert_eq!(setup.domains, vec!["b.de".to_string(), "firma.de".to_string()]);
        assert_eq!(setup.imap_trust, "ab".repeat(32));
        assert!(Setup { on: true, ..Setup::default() }.tidy().is_err());
        assert!(Setup { imap_trust: "nope".into(), ..Setup::default() }.tidy().is_err());
    }

    #[test]
    fn the_accent_brings_readable_ink_and_a_darker_line() {
        let light = Brand { accent: "#ffcc00".into(), ..Brand::default() }.css();
        assert!(light.contains("--accent:#ffcc00") && light.contains("--accent-ink:#0b0b0c"), "{light}");
        let dark = Brand { accent: "#1a237e".into(), ..Brand::default() }.css();
        assert!(dark.contains("--accent-ink:#fafaf9"), "{dark}");
        assert!(Brand { accent: "red".into(), ..Brand::default() }.tidy().is_err());
        assert_eq!(Brand { accent: "FFCC00".into(), ..Brand::default() }.tidy().unwrap().accent, "#ffcc00");
    }

    #[test]
    fn a_logo_must_be_a_picture() {
        assert_eq!(logo_kind(b"\x89PNG\r\n"), Some("png"));
        assert_eq!(logo_kind(b"<?xml version=\"1.0\"?><svg xmlns=\"x\"/>"), Some("svg"));
        assert_eq!(logo_kind(b"<html><script>"), None);
        assert!(safe_logo_name("logo-1700000000000.svg"));
        assert!(!safe_logo_name("../logo-1.svg"));
        assert!(!safe_logo_name("avatar.png"));
    }
}
