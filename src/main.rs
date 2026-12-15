// SPDX-License-Identifier: AGPL-3.0-only
//! mailrust: a mail client.
//!
//! Without words it is the server: storage, the master key, background work and
//! the web interface. With a word it is a one-off command (`mailrust help`).

mod analytics;
mod api;
mod assist;
mod audit;
mod backup;
mod autoconfig;
mod booking;
mod bounce;
mod checkup;
mod clam;
mod crypto;
mod delivery;
mod demo;
mod dev;
mod dmarc;
mod dns;
mod docs;
mod files;
mod domain;
mod headers;
mod health;
mod hooks;
mod hosting;
mod i18n;
mod imap;
mod ics;
mod kind;
mod license;
mod licensing;
mod links;
mod mcp;
mod logos;
mod mailing;
mod mailops;
mod mailview;
mod oauth;
mod outbound;
mod outreach;
mod passkey;
mod pgp;
mod polar;
mod precheck;
mod problem;
mod query;
mod prospecting;
mod push;
mod recur;
mod report;
mod warmup;
mod rules;
mod site;
mod smtp;
mod sso;
mod store;
mod tls;
mod update;
mod totp;
mod trust;
mod unsubscribe;
mod vcard;
mod verify;
mod when;
mod worker;
mod zones;

use std::path::PathBuf;

use anyhow::{Context, Result};
use tracing_subscriber::EnvFilter;

/// A musl build, with its own memory allocator (see Cargo.toml).
#[cfg(target_env = "musl")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// Where to put the database, the key and email bodies.
/// Overridden with `MAILRUST_DATA_DIR`.
fn data_dir() -> PathBuf {
    std::env::var_os("MAILRUST_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("./data"))
}

/// Installation settings written by the installer. The service gets them from
/// systemd (`EnvironmentFile`), while a command typed by hand
/// (`sudo -u mailrust mailrust setup-link`) reads them from here: otherwise it would look for
/// data in `./data` and say "permission denied".
const INSTALLED_ENV: &str = "/etc/mailrust/mailrust.env";

fn main() -> Result<()> {
    load_installed_env();
    tokio::runtime::Builder::new_multi_thread().enable_all().build()?.block_on(run())
}

/// `MAILRUST_*` variables from the installation settings file, those not set
/// by the environment: what is set explicitly wins. No file, or it cannot be read: nothing.
fn load_installed_env() {
    let path = std::env::var("MAILRUST_ENV_FILE").unwrap_or_else(|_| INSTALLED_ENV.to_string());
    let Ok(text) = std::fs::read_to_string(&path) else { return };
    for (key, value) in parse_env(&text) {
        if std::env::var_os(&key).is_none() {
            // SAFETY: called from `main` before a single thread is
            // started: there is nobody to read the environment while it is being written.
            unsafe { std::env::set_var(&key, &value) };
        }
    }
}

/// `MAILRUST_NAME=value` lines; empty lines, comments and foreign names
/// are skipped, quotes around the value are removed.
fn parse_env(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.starts_with('#') {
                return None;
            }
            let (key, value) = line.split_once('=')?;
            let key = key.trim().trim_start_matches("export ").trim();
            if !key.starts_with("MAILRUST_") || !key.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_') {
                return None;
            }
            let value = value.trim();
            let value = value.strip_prefix('"').and_then(|v| v.strip_suffix('"')).or_else(|| value.strip_prefix('\'').and_then(|v| v.strip_suffix('\''))).unwrap_or(value);
            Some((key.to_string(), value.to_string()))
        })
        .collect()
}

async fn run() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_env("MAILRUST_LOG").unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let command = std::env::args().nth(1);
    // These two do not touch data: they need neither the database nor the key.
    match command.as_deref() {
        // Everything commands say to the person is in English: the client is installed
        // all over the world, and there is nobody to translate the server console.
        Some("version" | "--version" | "-V") => {
            println!("mailrust {} (schema {})", env!("CARGO_PKG_VERSION"), store::schema_version());
            return Ok(());
        }
        Some("help" | "--help" | "-h") => {
            print!("{HELP}");
            return Ok(());
        }
        // The update touches only the program file: the database is migrated by
        // the new version when the service starts it.
        Some("update") => {
            let check_only = std::env::args().nth(2).is_some_and(|arg| arg == "--check");
            return update::run(check_only).await;
        }
        // Issuing a license happens at the seller's, with the private key; no database is needed.
        Some("license") if std::env::args().nth(2).as_deref() == Some("issue") => return issue_license(),
        _ => {}
    }

    let dir = data_dir();
    refuse_foreign_data(&dir)?;
    tracing::info!("data: {}", dir.display());

    let key = crypto::MasterKey::load_or_create(dir.join("master.key"))?;
    let db = store::Store::open(dir.join("mailrust.db"))?;

    // Self-check: if these three things work, the foundation stands.
    self_check(&key, &db)?;
    if let Err(e) = update::note_start(&db) {
        tracing::warn!("update note not recorded: {e:#}");
    }

    tracing::info!("storage ready: {}", db.path().display());
    site::init(&db)?;

    match command.as_deref() {
        Some("passwd") => set_password(&db)?,
        Some("assist") => set_assistant(&key, &db).await?,
        Some("setup-link") => print_setup_link(&db, &dir)?,
        Some("license") => manage_license(&db)?,
        None | Some("serve") => serve(key, db, dir).await?,
        Some(other) => anyhow::bail!("unknown command \"{other}\" — see: mailrust help"),
    }

    Ok(())
}

/// What the program can do from the command line.
const HELP: &str = "\
mailrust — mail, newsletters and outreach on your own server

  mailrust                 run the server (same as: mailrust serve)
  mailrust setup-link      first-run link: create the administrator
  mailrust passwd          change a password (MAILRUST_USER, MAILRUST_PASS)
  mailrust assist          give a person an AI assistant key (see MAILRUST_ASSIST_*)
  mailrust license         Business license: status
  mailrust license set KEY install a license key (or pass it on stdin)
  mailrust license trial   start the 14-day Business trial
  mailrust update          install the new version and restart the service
  mailrust update --check  only check whether there is a new version
  mailrust version         program and database schema version
  mailrust help            this help

Settings are environment variables; commands typed by hand also read
/etc/mailrust/mailrust.env, which the installer writes:
  MAILRUST_DATA_DIR        where the database, key and mail live (./data)
  MAILRUST_LISTEN          web interface address and port (127.0.0.1:8420)
  MAILRUST_PUBLIC_URL      the address this installation is reachable at
  MAILRUST_LOG             log level (info)

Built-in HTTPS, no nginx needed — mailrust gets a Let's Encrypt certificate itself:
  MAILRUST_DOMAIN          site name (mail.example.com; several — comma-separated)
  MAILRUST_ACME_EMAIL      email for Let's Encrypt notices (optional)
  MAILRUST_HTTPS_LISTEN    where to serve HTTPS ([::]:443)
  MAILRUST_HTTP_LISTEN     where to redirect to https ([::]:80; off to disable)

Behind a proxy on another machine:
  MAILRUST_TRUSTED_PROXIES proxy addresses, comma-separated, or: private

Docs: https://mailrust.com/docs
";

/// A command run as root, while the data belongs to the service: new database files
/// (the `-wal` and `-shm` journal) would be created owned by root, and the service
/// could not write to them later: those very "intermittent 500s".
fn refuse_foreign_data(dir: &std::path::Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let me = std::fs::metadata("/proc/self").map(|meta| meta.uid()).unwrap_or(u32::MAX);
        let Ok(meta) = std::fs::metadata(dir) else { return Ok(()) };
        if me == 0 && meta.uid() != 0 {
            let name = user_name(meta.uid()).unwrap_or_else(|| meta.uid().to_string());
            anyhow::bail!(
                "the data in {} belongs to user {name} — run the command as that user: sudo -u {name} mailrust …",
                dir.display()
            );
        }
    }
    Ok(())
}

/// A user name by id, from /etc/passwd.
#[cfg(unix)]
fn user_name(uid: u32) -> Option<String> {
    let passwd = std::fs::read_to_string("/etc/passwd").ok()?;
    passwd.lines().find_map(|line| {
        let mut parts = line.split(':');
        let name = parts.next()?;
        parts.next()?;
        (parts.next()?.parse::<u32>().ok()? == uid).then(|| name.to_string())
    })
}

/// The web interface address and port.
fn listen_addr() -> String {
    std::env::var("MAILRUST_LISTEN").ok().filter(|addr| !addr.trim().is_empty()).unwrap_or_else(|| "127.0.0.1:8420".into())
}

/// Where to open the installation while it has no address of its own: with its own HTTPS,
/// at the named name, otherwise where the interface listens.
fn fallback_base() -> String {
    match std::env::var("MAILRUST_DOMAIN").ok().and_then(|names| names.split(',').map(|n| n.trim().to_string()).find(|n| !n.is_empty())) {
        Some(name) => format!("https://{}", name.to_ascii_lowercase()),
        None => {
            // It listens "on all addresses" (as in a container): a browser will not open
            // such an address, so the link leads to localhost on the same port.
            let addr = listen_addr();
            match addr.rsplit_once(':') {
                Some((host, port)) if matches!(host, "0.0.0.0" | "[::]" | "::" | "") => format!("http://localhost:{port}"),
                _ => format!("http://{addr}"),
            }
        }
    }
}

/// `mailrust license [set KEY | trial]`: this installation's license.
fn manage_license(db: &store::Store) -> Result<()> {
    match std::env::args().nth(2).as_deref() {
        Some("set") => {
            let key = match std::env::args().nth(3) {
                Some(key) => key,
                None => std::io::read_to_string(std::io::stdin())?,
            };
            match license::install(db, &key)? {
                Ok(license) => println!(
                    "license installed: {} for {}, {} until {}",
                    license.id,
                    license.to,
                    boxes_text(license.boxes),
                    license.until
                ),
                Err(refusal) => anyhow::bail!("{}", refusal.text()),
            }
        }
        Some("trial") => {
            if !license::start_trial(db)? {
                anyhow::bail!("the trial is not available: it was used already, or a license is active");
            }
            println!("Business trial started: {} days", license::TRIAL_DAYS);
        }
        Some(other) => anyhow::bail!("unknown license command \"{other}\" — see: mailrust help"),
        None => {}
    }
    let status = license::status(db);
    let when = |at: i64| chrono::DateTime::from_timestamp(at, 0).map(|at| at.format("%Y-%m-%d").to_string()).unwrap_or_default();
    match &status {
        license::Status::Free { tried } => {
            println!("edition: Mail (free){}", if *tried { ", the Business trial is over" } else { "" });
        }
        license::Status::Trial { until } => println!("edition: Business trial, until {}", when(*until)),
        license::Status::Active { license, used } => {
            println!("edition: Business, license {} for {}", license.id, license.to);
            println!("valid until: {}", license.until);
            match license.boxes {
                0 => println!("mailboxes: {used} (unlimited)"),
                boxes => println!("mailboxes: {used} of {boxes}"),
            }
        }
        license::Status::Grace { license, until, .. } => {
            println!("edition: Business, license {} ENDED on {}", license.id, license.until);
            println!("Business turns off on {} — renew the license", when(*until));
        }
        license::Status::Expired { license, .. } => {
            println!("edition: Mail (free): license {} ended on {}", license.id, license.until);
        }
    }
    if let Some((used, boxes)) = status.over() {
        println!("warning: {used} mailboxes connected, the license covers {boxes}");
    }
    Ok(())
}

fn boxes_text(boxes: u32) -> String {
    if boxes == 0 { "unlimited mailboxes".into() } else { format!("{boxes} mailboxes") }
}

/// `mailrust license issue`: a new key, at the seller's. To whom, how many mailboxes
/// and days come from the environment, the private key from a file.
fn issue_license() -> Result<()> {
    let var = |name: &str| std::env::var(name).unwrap_or_default().trim().to_string();
    let to = var("MAILRUST_LICENSE_TO");
    anyhow::ensure!(!to.is_empty(), "MAILRUST_LICENSE_TO is not set — who is the license for?");
    let boxes = match var("MAILRUST_LICENSE_BOXES").as_str() {
        "" => anyhow::bail!("MAILRUST_LICENSE_BOXES is not set — how many mailboxes (0 = unlimited)?"),
        raw => raw.parse::<u32>().context("MAILRUST_LICENSE_BOXES is not a number")?,
    };
    let days = match var("MAILRUST_LICENSE_DAYS").as_str() {
        "" => 365,
        raw => raw.parse::<i64>().context("MAILRUST_LICENSE_DAYS is not a number")?,
    };
    let path = match var("MAILRUST_LICENSE_SIGNING_KEY") {
        path if !path.is_empty() => path,
        _ => "/etc/mailrust/license-signing.key".into(),
    };
    let pem = std::fs::read_to_string(&path).with_context(|| format!("the license signing key is not readable: {path}"))?;
    let mut license = license::fresh(&to, boxes, days);
    // Modules left out, comma-separated (`cold`); see `License::off`.
    license.off = var("MAILRUST_LICENSE_OFF").split(',').map(|m| m.trim().to_string()).filter(|m| !m.is_empty()).collect();
    let key = license::issue(&license, &license::private_key(&pem)?)?;
    // The key is checked right away with the built-in public key: if it was signed with the wrong one, we learn it here.
    anyhow::ensure!(license::read(&key).is_ok(), "the key does not verify with the built-in public key — wrong signing key?");
    eprintln!("license {} for {}: {}, {} … {}", license.id, license.to, boxes_text(boxes), license.from, license.until);
    println!("{key}");
    Ok(())
}

/// `mailrust setup-link`: the first-launch link, for whoever installs
/// the client from the server and does not look at the log.
fn print_setup_link(db: &store::Store, dir: &std::path::Path) -> Result<()> {
    if db.count_users()? > 0 {
        println!("first run is already done: the administrator exists, sign in at {}/login", site::base());
        return Ok(());
    }
    println!("{}", site::setup_link(dir, &fallback_base())?);
    Ok(())
}

/// The person for a one-off command, by name from the environment. There is no default
/// name: a command without it would change the wrong person.
fn login_from_env() -> Result<String> {
    std::env::var("MAILRUST_USER")
        .ok()
        .map(|login| login.trim().to_string())
        .filter(|login| !login.is_empty())
        .ok_or_else(|| anyhow::anyhow!("MAILRUST_USER is not set — whose account to change?"))
}

/// Changing a password: `mailrust passwd`, the login and password come from the environment.
/// Through the environment, not arguments: the command line is visible in the process
/// list to any user of the machine.
fn set_password(db: &store::Store) -> Result<()> {
    let login = login_from_env()?;
    let password = std::env::var("MAILRUST_PASS")
        .map_err(|_| anyhow::anyhow!("MAILRUST_PASS is not set"))?;

    if password.chars().count() < 12 {
        tracing::warn!("password is shorter than 12 characters, which is unsafe for a public address");
    }

    db.set_password(&login, &password)?;

    // A password is changed from the server when the old one is lost or leaked: all
    // windows opened with it must close.
    if let Some(user) = db.list_users()?.into_iter().find(|u| u.login == login) {
        db.destroy_user_sessions(user.id)?;
    }

    tracing::info!("password of {login} changed, their sessions closed");
    Ok(())
}

/// An assistant key for a person: `mailrust assist`, everything from the environment.
///
/// The same as the form in the settings, but from the server: when the key is handed
/// to the administrator rather than entered by the person. The key is read from a file
/// (`MAILRUST_ASSIST_KEY_FILE`) or from a variable, not from arguments:
/// the command line is visible in the process list. It is checked the same way as in
/// the form: the service names the models, the chosen model answers a test
/// request, and only then does the key go into the database sealed.
async fn set_assistant(key: &crypto::MasterKey, db: &store::Store) -> Result<()> {
    let var = |name: &str| std::env::var(name).unwrap_or_default().trim().to_string();
    let login = login_from_env()?;
    let user = db
        .list_users()?
        .into_iter()
        .find(|u| u.login == login)
        .with_context(|| format!("no user {login}"))?;

    let id = var("MAILRUST_ASSIST_PROVIDER");
    let provider = assist::provider(&id).with_context(|| format!("unknown service: {id}"))?;

    let secret = match var("MAILRUST_ASSIST_KEY_FILE") {
        path if !path.is_empty() => std::fs::read_to_string(&path)
            .with_context(|| format!("the key file cannot be read: {path}"))?
            .trim()
            .to_string(),
        _ => var("MAILRUST_ASSIST_KEY"),
    };
    anyhow::ensure!(!secret.is_empty(), "neither MAILRUST_ASSIST_KEY_FILE nor MAILRUST_ASSIST_KEY is set");

    let trusted = user.role == store::models::Role::Admin;
    let own = provider.id == assist::OWN;
    let url = if own { assist::own_url(&var("MAILRUST_ASSIST_ADDRESS"), trusted)? } else { String::new() };

    let mut access = assist::Access {
        provider,
        base: assist::base_of(provider, &url),
        key: secret.clone(),
        model: var("MAILRUST_ASSIST_MODEL"),
        trusted,
        // Checking a key from the command line is not counted as anybody's spending.
        meter: None,
    };

    let listed = match assist::models(&access).await {
        Ok(list) => list,
        Err(e) if own => {
            tracing::info!("provider did not return the model list: {e:#}");
            Vec::new()
        }
        Err(e) => return Err(e),
    };
    if access.model.is_empty() && provider.id == assist::FIRST {
        access.model = assist::DEFAULT_MODEL.to_string();
    }
    anyhow::ensure!(
        !access.model.is_empty(),
        "no model named (MAILRUST_ASSIST_MODEL); the service offers: {}",
        listed.join(", ")
    );
    assist::check(&access).await?;

    db.set_assistant(user.id, provider.id, Some(key.seal_str(&secret)?.as_slice()), &access.model, own.then_some(url.as_str()))?;
    if !listed.is_empty() {
        db.set_assistant_models(user.id, provider.id, &listed)?;
    }
    tracing::info!(
        "assistant of {login}: provider {}, model {}, key checked and saved",
        provider.id,
        access.model
    );
    Ok(())
}

/// Brings up the web interface.
async fn serve(key: crypto::MasterKey, db: store::Store, dir: PathBuf) -> Result<()> {
    let addr = listen_addr();

    // An empty database means the first launch. Silently waiting for a login is pointless:
    // there is nobody to sign in anyway: the administrator is created in the browser by the link
    // with the first-launch key (see `site`). We say the link out loud; it is also
    // `mailrust setup-link`.
    if db.count_users()? == 0 {
        let link = site::setup_link(&dir, &fallback_base())?;
        tracing::warn!("first run: open {link} to create the administrator");
    }

    // Conversations broken by earlier versions: a reply arrived before the email
    // it answers, and each started its own thread. New emails
    // are stitched on write, and the stored ones once here.
    if !db.done("threads-resew").unwrap_or(false) {
        match db.resew_threads() {
            Ok(count) => {
                if count > 0 {
                    tracing::info!("threads rebuilt, fragments merged: {count}");
                }
                db.mark_done("threads-resew").ok();
            }
            Err(e) => tracing::warn!("threads not rebuilt: {e:#}"),
        }
    }

    // The address book assembles itself from correspondence, but emails downloaded
    // by earlier versions did not fill it. We finish collecting once at startup:
    // otherwise address suggestions stay empty with a full mailbox.
    //
    // Exactly once: the mark of completion lies in the database. Earlier the pass ran
    // on every start and reported "filled" every time without adding
    // anything.
    if !db.done("contacts-backfill").unwrap_or(false) {
        match db.backfill_contacts() {
            Ok(count) => {
                if count > 0 {
                    tracing::info!("address book filled from mail: {count}");
                }
                db.mark_done("contacts-backfill").ok();
            }
            Err(e) => tracing::warn!("address book not built: {e:#}"),
        }
    }

    // Stored emails have two properties parsed wrong: sender authenticity
    // was judged by the first header that came along, including a
    // forged one, and the unsubscribe address was lost entirely. We reread them from disk
    // once, in the background: startup is not delayed by it.
    if !db.done("headers-recheck").unwrap_or(false) {
        let db = db.clone();
        tokio::task::spawn_blocking(move || match db.recheck_headers() {
            Ok(changed) => {
                if changed > 0 {
                    tracing::info!("headers reread, emails fixed: {changed}");
                }
                db.mark_done("headers-recheck").ok();
            }
            Err(e) => tracing::warn!("email headers not reread: {e:#}"),
        });
    }

    // The inbox tabs split mail by email kind, while emails downloaded
    // before that have no kind: all count as emails from people. We determine it
    // once, in the background: headers are read from disk, and there can be thousands of emails.
    if !db.done("kinds-sort").unwrap_or(false) {
        let db = db.clone();
        tokio::task::spawn_blocking(move || match db.sort_kinds() {
            Ok(changed) => {
                if changed > 0 {
                    tracing::info!("email kinds detected, not from people: {changed}");
                }
                db.mark_done("kinds-sort").ok();
            }
            Err(e) => tracing::warn!("email kinds not detected: {e:#}"),
        });
    }

    // Drafts "no recipient, no subject" with only a signature: earlier versions
    // created one just by opening the editor. We remove them once,
    // together with copies on the mail server.
    if !db.done("blank-drafts").unwrap_or(false) {
        match db.addressless_drafts() {
            Ok(list) => {
                let mut gone = 0usize;
                for (user_id, id, body, signature) in list {
                    if api::compose::only_signature(&body, &signature) && db.delete_draft(user_id, id).is_ok() {
                        gone += 1;
                    }
                }
                if gone > 0 {
                    tracing::info!("empty drafts removed: {gone}");
                }
                db.mark_done("blank-drafts").ok();
            }
            Err(e) => tracing::warn!("empty drafts not removed: {e:#}"),
        }
    }

    // The same with invitations: emails downloaded by earlier versions do not carry
    // the meeting sign, and the "Today" screen does not see them. We parse them at once.
    backfill_calendar(&db);

    // The pool is shared: background sync and the interface go to the server over one
    // and the same connection instead of each bringing up its own.
    let pool = imap::pool::ImapPool::new();

    // Mailboxes from earlier versions worked without a certificate check. We find out
    // what to trust for them, in the background: a dead mail server must not
    // delay startup. Enabled mailboxes get the same from the sync
    // pass; here the disabled ones too, which it does not reach.
    tokio::spawn({
        let db = db.clone();
        async move { trust::settle_all(&db).await }
    });

    // A host's brand is in the dictionary from the first page.
    hosting::refresh(&db);
    worker::spawn(db.clone(), key.clone(), dir.clone(), pool.clone());

    // In front of all handlers, the peer's honest address (see `tls`);
    // outside everything, text compression (what exactly: `api::compressible`).
    use tower_http::compression::predicate::{Predicate, SizeAbove};
    let compress = tower_http::compression::CompressionLayer::new()
        .compress_when(SizeAbove::new(1024).and(api::compressible as fn(_, _, &_, &_) -> bool));
    let app = api::router(db, key, dir.clone(), pool)?.layer(axum::middleware::from_fn(tls::honest)).layer(compress);

    // A name is given: our own HTTPS with a Let's Encrypt certificate; otherwise behind a proxy.
    if let Some(auto) = tls::from_env(&dir)? {
        return tls::serve(app, auto).await;
    }
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .with_context(|| format!("cannot bind the address {addr}"))?;

    tracing::info!("listening on http://{addr}");
    axum::serve(listener, app.into_make_service_with_connect_info::<tls::Peer>()).await?;
    Ok(())
}

/// Parses invitations in already downloaded emails.
///
/// We read from disk, not from the server: email bodies lie nearby, and a second trip to
/// IMAP for what is already there means minutes of waiting on a big mailbox.
fn backfill_calendar(db: &store::Store) {
    let candidates = match db.calendar_candidates(500) {
        Ok(list) if !list.is_empty() => list,
        Ok(_) => return,
        Err(e) => {
            tracing::warn!("could not collect emails to process invitations: {e:#}");
            return;
        }
    };

    let mut found = 0usize;
    for (id, path) in candidates {
        let Ok(raw) = std::fs::read(&path) else { continue };
        let Some(invite) = mailview::calendar_part(&raw).and_then(|ics| ics::parse(&ics)) else {
            continue;
        };

        let starts_at = if invite.cancelled() {
            None
        } else {
            invite.starts_at
        };
        if db.set_calendar(id, starts_at).is_ok() {
            found += 1;
        }
    }

    if found > 0 {
        tracing::info!("invitations processed in older emails: {found}");
    }
}

/// A quick check at startup that the foundation is alive.
fn self_check(key: &crypto::MasterKey, db: &store::Store) -> Result<()> {
    // 1. Secret encryption works both ways.
    let sealed = key.seal_str("secret round-trip check")?;
    let opened = key.open_str(&sealed)?;
    anyhow::ensure!(
        opened == "secret round-trip check",
        "encryption does not round-trip: the decrypted text differs from the original"
    );

    // 2. A password hash verifies and does not let a wrong one through.
    let hash = crypto::hash_password("correct password")?;
    anyhow::ensure!(
        crypto::verify_password("correct password", &hash),
        "argon2 does not recognise its own hash"
    );
    anyhow::ensure!(
        !crypto::verify_password("wrong password", &hash),
        "argon2 let a wrong password through"
    );

    // 3. FTS5 is built into SQLite and handles Cyrillic. We check on the live index:
    //    put a row in and search by a word from the middle.
    db.with_conn(|conn| {
        conn.execute(
            "INSERT INTO messages_fts (rowid, subject, sender, recipients, body, filenames)
             VALUES (?1, ?2, '', '', ?3, '')",
            rusqlite::params![
                -1_i64,
                "Договор на поставку",
                "Согласуйте пожалуйста приложенный договор до пятницы"
            ],
        )?;
        let found: i64 = conn.query_row(
            "SELECT count(*) FROM messages_fts WHERE messages_fts MATCH 'договор'",
            [],
            |row| row.get(0),
        )?;
        conn.execute("DELETE FROM messages_fts WHERE rowid = -1", [])?;

        anyhow::ensure!(found > 0, "FTS5 did not find a word it had just indexed itself");
        Ok(())
    })?;

    tracing::info!("self-check passed: encryption, argon2, FTS5 with Cyrillic");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_installation_settings_file_is_read_as_the_installer_writes_it() {
        let text = "# mailrust settings\nMAILRUST_DATA_DIR=/var/lib/mailrust\n\nMAILRUST_DOMAIN=\"mail.example.com\"\nexport MAILRUST_LOG='info'\nPATH=/evil\nmailrust_lower=x\nMAILRUST_BAD-NAME=1\n  # MAILRUST_PUBLIC_URL=https://x\n";
        assert_eq!(
            parse_env(text),
            vec![
                ("MAILRUST_DATA_DIR".to_string(), "/var/lib/mailrust".to_string()),
                ("MAILRUST_DOMAIN".to_string(), "mail.example.com".to_string()),
                ("MAILRUST_LOG".to_string(), "info".to_string()),
            ]
        );
    }
}
