// SPDX-License-Identifier: AGPL-3.0-only
//! IMAP: connection, folders, sync.
//!
//! All work with the `async-imap` library is locked inside this module. Only our own
//! types go outside. This is not pedantry: the v2 branches of IMAP libraries in Rust and Go
//! are being rewritten now, and when the time to switch comes, the change will touch one
//! module, not the whole project.

pub mod utf7;
pub mod pool;
pub mod sync;
pub mod tls;

use std::time::Duration;

use anyhow::{Context, Result, bail};
use async_imap::Session;
use futures::StreamExt;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;

use crate::store::models::{FolderRole, Security};

/// Any stream fit for IMAP: plain TCP or TLS on top of it.
/// The types differ, but they must be worked with the same way, so we hide them behind a trait object.
pub trait Stream: AsyncRead + AsyncWrite + Unpin + Send + std::fmt::Debug {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send + std::fmt::Debug> Stream for T {}

pub type BoxedStream = Box<dyn Stream>;

/// Everything needed to reach a mailbox.
#[derive(Debug, Clone)]
pub struct ImapConfig {
    pub host: String,
    pub port: u16,
    pub security: Security,
    pub user: String,
    /// The password, or, when signing in by permission, the service's short-lived key.
    pub password: String,
    pub trust: tls::TrustPolicy,
    /// Sign-in by permission (`XOAUTH2`), not by password: that is how Gmail and
    /// Microsoft 365 let in. See `oauth.rs`.
    pub bearer: bool,
    /// The address of the person at the screen, told to the server before signing in
    /// (`ID`, `x-originating-ip`). A Dovecot that trusts mailrust then counts failed
    /// sign-ins against that person, not against mailrust. See `hosting::sign_in`.
    pub origin: Option<String>,
}

impl ImapConfig {
    /// Sensible defaults: IMAPS on 993 with a strict certificate check.
    pub fn new(host: impl Into<String>, user: impl Into<String>, password: impl Into<String>) -> Self {
        Self {
            host: host.into(),
            port: 993,
            security: Security::Tls,
            user: user.into(),
            password: password.into(),
            trust: tls::TrustPolicy::Strict,
            bearer: false,
            origin: None,
        }
    }

    /// Only a real IP address goes into the command: it is written into the line as is.
    pub fn with_origin(mut self, origin: Option<&str>) -> Self {
        self.origin = origin.and_then(|ip| ip.trim().parse::<std::net::IpAddr>().ok()).map(|ip| ip.to_string());
        self
    }

    pub fn with_bearer(mut self, bearer: bool) -> Self {
        self.bearer = bearer;
        self
    }

    pub fn with_port(mut self, port: u16) -> Self {
        self.port = port;
        self
    }

    pub fn with_security(mut self, security: Security) -> Self {
        self.security = security;
        self
    }

    pub fn with_trust(mut self, trust: tls::TrustPolicy) -> Self {
        self.trust = trust;
        self
    }
}

/// A folder as the server sees it.
#[derive(Debug, Clone)]
pub struct FolderInfo {
    /// The full path on the server: what goes into SELECT.
    pub path: String,
    /// The display name: the last segment of the path.
    pub display_name: String,
    pub delimiter: String,
    pub role: Option<FolderRole>,
    /// A container folder: emails cannot be put into it.
    pub selectable: bool,
}

/// A live connection to a mailbox.
pub struct ImapConnection {
    session: Session<BoxedStream>,
    capabilities: Vec<String>,
}

/// How long we wait for the server at each connection step.
///
/// Without a limit a dead server holds the connection as long as the system
/// decides: minutes. All that time the mailbox queue stands still: both the sync
/// pass and a person who opened an email.
const OPEN_TIMEOUT: Duration = Duration::from_secs(20);
const LOGIN_TIMEOUT: Duration = Duration::from_secs(30);

/// Waits for a connection step no longer than allowed.
async fn in_time<T>(limit: Duration, step: impl std::future::Future<Output = Result<T>>) -> Result<T> {
    match tokio::time::timeout(limit, step).await {
        Ok(result) => result,
        Err(_) => Err(anyhow::Error::new(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "timed out",
        ))),
    }
}

/// Opens a channel to the server: TCP, TLS on top of it if required, and
/// the greeting. Returns a client ready to sign in, and what became
/// known about the certificate.
async fn open(
    config: &ImapConfig,
) -> Result<(async_imap::Client<BoxedStream>, Option<tls::ObservedCert>)> {
    let addr = format!("{}:{}", config.host, config.port);

    let tcp = TcpStream::connect(&addr)
        .await
        .with_context(|| format!("cannot reach {addr}"))?;
    // Mail commands are short, and there is no point waiting for the buffer to fill:
    // without this IDLE and small commands lag out of nowhere.
    tcp.set_nodelay(true).ok();

    let dns_name = || {
        rustls::pki_types::ServerName::try_from(config.host.clone())
            .with_context(|| format!("invalid host name: {}", config.host))
    };

    match config.security {
        Security::Tls => {
            let (connector, observed) = tls::connector(config.trust.clone())?;
            let tls_stream = connector
                .connect(dns_name()?, tcp)
                .await
                .with_context(|| tls_hint(&config.host))?;
            let seen = observed.lock().ok().map(|o| o.clone());

            let mut client = async_imap::Client::new(Box::new(tls_stream) as BoxedStream);
            greeting(&mut client).await?;
            Ok((client, seen))
        }

        Security::Starttls => {
            // First a plain connection, then an upgrade on command. The server's refusal
            // to encrypt is a refusal altogether: continuing in plain
            // text would mean handing the password to whoever cut the word STARTTLS
            // out of the server's answer.
            let mut client = async_imap::Client::new(Box::new(tcp) as BoxedStream);
            greeting(&mut client).await?;
            client
                .run_command_and_check_ok("STARTTLS", None)
                .await
                .context("the server refused STARTTLS")?;

            let plain = client.into_inner();
            let (connector, observed) = tls::connector(config.trust.clone())?;
            let tls_stream = connector
                .connect(dns_name()?, plain)
                .await
                .with_context(|| tls_hint(&config.host))?;
            let seen = observed.lock().ok().map(|o| o.clone());

            // After STARTTLS there will be no greeting: we can sign in right away.
            Ok((async_imap::Client::new(Box::new(tls_stream) as BoxedStream), seen))
        }

        Security::None => {
            let mut client = async_imap::Client::new(Box::new(tcp) as BoxedStream);
            greeting(&mut client).await?;
            Ok((client, None))
        }
    }
}

async fn greeting(client: &mut async_imap::Client<BoxedStream>) -> Result<()> {
    client
        .read_response()
        .await
        .context("the server is silent instead of a greeting")?
        .context("the connection closed before the greeting")?;
    Ok(())
}

/// Gets acquainted with a server: completes the handshake and leaves without signing in.
///
/// That is how one learns which certificate the server presents without giving it the password.
/// `None` means a connection without encryption: there is no certificate at all.
pub async fn observe(host: &str, port: u16, security: Security) -> Result<Option<tls::ObservedCert>> {
    let config = ImapConfig {
        host: host.to_string(),
        port,
        security,
        user: String::new(),
        password: String::new(),
        trust: tls::TrustPolicy::Observe,
        bearer: false,
        origin: None,
    };

    let (_client, seen) = in_time(OPEN_TIMEOUT, open(&config)).await?;
    Ok(seen)
}

/// What a folder's attributes say about it: its purpose, and whether it should be opened.
///
/// The attributes come as the library prints them: `Sent`,
/// `NoSelect`, `Extension("\\Important")`.
///
/// A view folder is not opened. At Gmail "All Mail", "Starred" and
/// "Important" are not folders but another view of the same emails: syncing them
/// means getting every email two or three times, in lists, in search and in
/// the conversation. Starred ones are visible with us by the email flag anyway, and "archive"
/// will create its own folder: at Gmail it becomes a label.
fn read_marks(marks: &[String]) -> (Option<FolderRole>, bool) {
    let mut role = None;
    let mut selectable = true;
    for mark in marks {
        let text = mark.to_lowercase();
        if text.contains("noselect") || text == "all" || text == "flagged" || text.contains("important") || text.contains("\\\\all") {
            selectable = false;
        }
        if role.is_none() {
            role = match () {
                _ if text.contains("sent") => Some(FolderRole::Sent),
                _ if text.contains("draft") => Some(FolderRole::Drafts),
                _ if text.contains("trash") => Some(FolderRole::Trash),
                _ if text.contains("junk") => Some(FolderRole::Junk),
                _ if text.contains("archive") => Some(FolderRole::Archive),
                _ => None,
            };
        }
    }
    (role, selectable)
}

/// Sign-in by a service's permission: instead of a login and password the server gets one
/// string with the address and a short-lived key.
struct Grant {
    line: Option<String>,
}

impl Grant {
    fn new(user: &str, token: &str) -> Self {
        Self { line: Some(crate::oauth::xoauth2(user, token)) }
    }
}

impl async_imap::Authenticator for Grant {
    type Response = String;

    /// The server's first question is empty: we answer with the sign-in string. The second
    /// happens only on refusal: the server explains what it is unhappy with and waits for
    /// an empty answer, after which it says its "no".
    fn process(&mut self, _challenge: &[u8]) -> Self::Response {
        self.line.take().unwrap_or_default()
    }
}

impl ImapConnection {
    /// Connects and signs in.
    pub async fn connect(config: &ImapConfig) -> Result<Self> {
        // Getting acquainted accepts any certificate, so the password never goes over it.
        // The check is here, not on the caller's conscience:
        // forgetting it in one of a dozen places is a matter of time.
        anyhow::ensure!(
            config.trust != tls::TrustPolicy::Observe,
            "signing in over a connection with an unchecked certificate is forbidden"
        );

        let (client, _seen) = in_time(OPEN_TIMEOUT, open(config)).await?;

        in_time(LOGIN_TIMEOUT, Self::login(client, config)).await
    }

    async fn login(mut client: async_imap::Client<BoxedStream>, config: &ImapConfig) -> Result<Self> {
        // Who is really signing in. A server without `ID`, or one that does not trust us,
        // answers BAD or ignores it: the sign-in goes on either way.
        if let Some(ip) = &config.origin {
            let line = format!("ID (\"name\" \"mailrust\" \"x-originating-ip\" \"{ip}\")");
            if let Err(e) = client.run_command_and_check_ok(&line, None).await {
                tracing::debug!("the server did not take ID: {e:#}");
            }
        }
        let entered = if config.bearer {
            client.authenticate("XOAUTH2", Grant::new(&config.user, &config.password)).await
        } else {
            client.login(&config.user, &config.password).await
        };
        let mut session = entered
            // On a failed login the library returns both the error and the client
            // back: we do not need the client, we take only the error.
            .map_err(|(err, _client)| err)
            .with_context(|| format!("cannot sign in as {}", config.user))?;

        let capabilities = session
            .capabilities()
            .await
            .map(|caps| {
                caps.iter()
                    .map(|c| format!("{c:?}").to_uppercase())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();

        Ok(Self {
            session,
            capabilities,
        })
    }

    /// Whether the server supports an extension. The name is case-insensitive.
    pub fn has_capability(&self, name: &str) -> bool {
        let needle = name.to_uppercase();
        self.capabilities.iter().any(|c| c.contains(&needle))
    }

    /// Access to the session for the sync module.
    /// It does not go outside `imap`: otherwise the abstraction would leak.
    pub(crate) fn session_mut(&mut self) -> &mut Session<BoxedStream> {
        &mut self.session
    }

    /// The list of all the mailbox's folders.
    ///
    /// The folder purpose is taken from SPECIAL-USE attributes, and if the server does not
    /// send them, guessed by name. Hosters' Dovecot often serves folders
    /// with localised names and without attributes, and then "Sent" has to
    /// be recognised by ourselves, otherwise a sent email lands in the wrong place.
    pub async fn list_folders(&mut self) -> Result<Vec<FolderInfo>> {
        let mut stream = self
            .session
            .list(Some(""), Some("*"))
            .await
            .context("cannot get the folder list")?;

        let mut folders = Vec::new();
        while let Some(item) = stream.next().await {
            let item = item.context("a broken answer in the folder list")?;

            let path = item.name().to_string();
            let delimiter = item.delimiter().unwrap_or("/").to_string();

            let marks: Vec<String> = item.attributes().iter().map(|attr| format!("{attr:?}")).collect();
            let (mut role, selectable) = read_marks(&marks);

            // INBOX is case-insensitive by the standard and has no attribute.
            if role.is_none() {
                role = if path.eq_ignore_ascii_case("INBOX") {
                    Some(FolderRole::Inbox)
                } else {
                    FolderRole::guess_by_name(&path)
                };
            }

            // We show the person the last link of the path and necessarily in
            // readable form: non-Latin names come from the server in
            // the protocol's encoding.
            let display_name = utf7::decode(
                path.rsplit(delimiter.chars().next().unwrap_or('/'))
                    .next()
                    .unwrap_or(&path),
            );

            folders.push(FolderInfo {
                path,
                display_name,
                delimiter,
                role,
                selectable,
            });
        }

        drop(stream);

        if folders.is_empty() {
            bail!("the server returned an empty folder list: that does not happen even with a new mailbox");
        }

        Ok(folders)
    }

    /// Opens a folder and returns its state.
    ///
    /// If the server keeps a change counter (CONDSTORE), we ask for it right away:
    /// only then does the answer include HIGHESTMODSEQ, which shows
    /// whether email flags changed since the last visit, without going through the whole folder.
    pub async fn select(&mut self, path: &str) -> Result<MailboxState> {
        let mailbox = if self.has_capability("CONDSTORE") {
            self.session.select_condstore(path).await
        } else {
            self.session.select(path).await
        }
        .with_context(|| format!("cannot open the folder {path}"))?;

        Ok(MailboxState {
            exists: mailbox.exists,

            uid_validity: mailbox.uid_validity,
            uid_next: mailbox.uid_next,
            highest_modseq: mailbox.highest_modseq,
        })
    }

    /// Fetches one whole email by its UID.
    ///
    /// PEEK is essential: opening an email in our interface must not
    /// mark it read on the server by itself: the flag is set
    /// separately and deliberately.
    pub async fn fetch_raw(&mut self, uid: u32) -> Result<Option<Vec<u8>>> {
        let mut stream = self
            .session
            .uid_fetch(uid.to_string(), "BODY.PEEK[]")
            .await
            .with_context(|| format!("cannot fetch the email uid {uid}"))?;

        let mut found = None;
        while let Some(item) = stream.next().await {
            let fetch = item.context("a broken answer while loading the email")?;
            if let Some(body) = fetch.body() {
                found = Some(body.to_vec());
            }
        }
        drop(stream);

        Ok(found)
    }

    /// Waits until something happens in the open folder.
    ///
    /// This is IMAP IDLE: instead of poking the server once a minute, the client
    /// says "waiting" and stays silent until the server itself reports a new email.
    /// Mail appears a second after delivery, not a minute later, and
    /// the network is barely loaded.
    ///
    /// The connection is busy entirely while waiting: no commands can be sent over it,
    /// so the wait lives on a separate connection and takes
    /// it over, returning it together with the answer.
    ///
    /// A deadline is mandatory: the server drops a silent session after about
    /// half an hour, and the standard says to ask again earlier.
    pub async fn wait_for_news(self, timeout: std::time::Duration) -> Result<(Self, bool)> {
        use async_imap::extensions::idle::IdleResponse;

        let Self {
            session,
            capabilities,
        } = self;

        // Everything the server reported outside the wait, the library puts
        // aside. By this second only what is already accounted for lies there: we clear it.
        let aside = session.unsolicited_responses.clone();
        while aside.try_recv().is_ok() {}

        let mut idle = session.idle();
        idle.init().await.context("the server did not accept IDLE")?;

        // While we were not waiting (the reconciliation after the previous signal was running),
        // something may have changed in the folder. The server reports that as soon as
        // we start waiting again: before its "waiting". The library
        // does not count such lines as news, and the change would be lost until
        // the scheduled pass. We check ourselves.
        let mut missed = false;
        while aside.try_recv().is_ok() {
            missed = true;
        }

        let outcome = if missed {
            Ok(async_imap::extensions::idle::IdleResponse::ManualInterrupt)
        } else {
            let (wait, _stop) = idle.wait_with_timeout(timeout);
            wait.await
        };

        // The session is taken back in any case: even an interrupted wait
        // leaves a live connection, and there is no point losing it.
        let session = idle.done().await.context("cannot leave the wait")?;
        let conn = Self {
            session,
            capabilities,
        };

        let fresh = missed
            || match outcome.context("waiting for new emails was interrupted")? {
                IdleResponse::NewData(_) => true,
                IdleResponse::Timeout | IdleResponse::ManualInterrupt => false,
            };

        Ok((conn, fresh))
    }

    /// Whether the server can wait. Without this extension polling remains.
    pub fn supports_idle(&self) -> bool {
        self.has_capability("IDLE")
    }

    /// All UIDs that lie in the open folder now.
    ///
    /// Needed to clean out of the index emails deleted by another mail
    /// program or from a phone. Without this they stay in the list forever:
    /// sync only adds new ones and never checks whether the old ones are
    /// still there. Such emails look ordinary but do not open: they are
    /// long gone.
    ///
    /// The request is cheap: the server gives only numbers, without headers and bodies.
    pub async fn uid_list(&mut self) -> Result<Vec<u32>> {
        let found = self
            .session
            .uid_search("ALL")
            .await
            .context("cannot get the folder's email list")?;
        Ok(found.into_iter().collect())
    }

    /// Moves the open folder's emails to another and reports which id
    /// became which: pairs of "old UID, new UID".
    ///
    /// The server says this itself, with the COPYUID code in the answer (the UIDPLUS extension).
    /// The library's ready command throws this code away, so the answer
    /// is read by hand. Knowing the new ids, the email record can be moved in
    /// the index in place: not downloading it again and not losing what is
    /// stored only with us: a note, a snooze time, a rules mark.
    ///
    /// A server without UIDPLUS will not send pairs: an empty list comes back, and
    /// the caller acts the old way: forgets the emails until sync.
    ///
    /// First we try MOVE: it is atomic and leaves no copies. For servers
    /// without it we do the same by hand: copy, mark deleted,
    /// expunge. The copy must land BEFORE deletion, otherwise on a connection break
    /// the email disappears.
    pub async fn move_messages(&mut self, set: &str, to: &str) -> Result<Vec<(u32, u32)>> {
        let to = quote_mailbox(to)?;

        if self.has_capability("MOVE") {
            return self
                .run_for_copyuid(&format!("UID MOVE {set} {to}"))
                .await
                .context("cannot move the emails");
        }

        let pairs = self
            .run_for_copyuid(&format!("UID COPY {set} {to}"))
            .await
            .context("cannot copy the emails to the target folder")?;

        let mut stream = self
            .session
            .uid_store(set, "+FLAGS.SILENT (\\Deleted)")
            .await
            .context("cannot mark the emails deleted")?;
        while stream.next().await.is_some() {}
        // The stream keeps the connection busy while alive: the next command
        // would not be built without this.
        drop(stream);

        // The response stream is not Unpin, so we pin it in place before
        // reading: otherwise it cannot be polled.
        let expunged = self
            .session
            .uid_expunge(set)
            .await
            .context("cannot expunge the moved emails")?;
        let mut expunged = Box::pin(expunged);
        while expunged.next().await.is_some() {}

        Ok(pairs)
    }

    /// Runs a command and takes the COPYUID code out of the answer.
    async fn run_for_copyuid(&mut self, command: &str) -> Result<Vec<(u32, u32)>> {
        use async_imap::imap_proto::{Response, ResponseCode, Status};

        let id = self.session.run_command(command).await?;
        let mut pairs = Vec::new();

        loop {
            let Some(data) = self.session.read_response().await? else {
                bail!("the connection closed in the middle of a command");
            };

            match data.parsed() {
                Response::Done { tag, status, code, information } if *tag == id => {
                    // With COPY the code comes in the final line, with MOVE
                    // in a separate line before it; we take it wherever it is found.
                    if let Some(ResponseCode::CopyUid(_, from, to)) = code {
                        pairs = pair_uids(from, to);
                    }
                    return match status {
                        Status::Ok => Ok(pairs),
                        _ => bail!(
                            "the server refused: {}",
                            information.as_deref().unwrap_or("without explanation")
                        ),
                    };
                }
                Response::Data { code: Some(ResponseCode::CopyUid(_, from, to)), .. } => {
                    pairs = pair_uids(from, to);
                }
                // Side messages that the folder now has fewer emails.
                _ => {}
            }
        }
    }

    /// Creates a folder on the server.
    ///
    /// Needed for "Sent": on a fresh mailbox it often simply does not exist:
    /// Dovecot creates folders lazily, on the mail client's first request.
    /// The server does not recreate an existing folder but answers with a refusal, so
    /// "already exists" is not an error here.
    /// Removes a folder from the server.
    ///
    /// The emails inside disappear together with it, so confirmation is asked
    /// upstream, and here we simply do it.
    pub async fn delete_folder(&mut self, path: &str) -> Result<()> {
        self.session
            .delete(path)
            .await
            .with_context(|| format!("cannot remove the folder {path}"))?;
        Ok(())
    }

    /// How much space in the mailbox is used and how much is given in total.
    ///
    /// Not every server can do this: then we return "unknown", and the space
    /// is simply not shown. Numbers must not be made up here: the person decides by them
    /// whether to clean the mailbox or not.
    pub async fn quota(&mut self, mailbox: &str) -> Result<Option<(u64, u64)>> {
        if !self
            .capabilities
            .iter()
            .any(|c| c.eq_ignore_ascii_case("QUOTA"))
        {
            return Ok(None);
        }

        let (_, quotas) = match self.session.get_quota_root(mailbox).await {
            Ok(found) => found,
            Err(e) => {
                tracing::debug!("server did not return the quota: {e}");
                return Ok(None);
            }
        };

        for quota in quotas {
            for resource in quota.resources {
                // We care about space, not the number of emails: the email counter
                // says nothing to a person.
                if matches!(resource.name, async_imap::types::QuotaResourceName::Storage) {
                    // The server counts in kilobytes.
                    return Ok(Some((resource.usage * 1024, resource.limit * 1024)));
                }
            }
        }

        Ok(None)
    }

    /// Renames a folder. Everything inside it the server moves
    /// along by itself: the path of nested folders starts with this one's path.
    ///
    /// The subscription is moved by hand: by the standard it is tied to the name, and
    /// after renaming, programs showing only subscribed folders would
    /// lose the folder.
    pub async fn rename_folder(&mut self, from: &str, to: &str) -> Result<()> {
        self.session
            .rename(from, to)
            .await
            .with_context(|| format!("cannot rename the folder {from}"))?;
        self.subscribe(to).await.ok();
        self.session.unsubscribe(from).await.ok();
        Ok(())
    }

    pub async fn create_folder(&mut self, path: &str) -> Result<()> {
        match self.session.create(path).await {
            Ok(()) => Ok(()),
            Err(e) if format!("{e}").to_lowercase().contains("already exists") => Ok(()),
            Err(e) => Err(e).with_context(|| format!("cannot create the folder {path}")),
        }
    }

    /// Subscribes the client to a folder, so that other programs see it too.
    /// Without this a folder we created may not show in Roundcube and in
    /// a phone's mail: they ask the server for LSUB, not LIST.
    pub async fn subscribe(&mut self, path: &str) -> Result<()> {
        self.session
            .subscribe(path)
            .await
            .with_context(|| format!("cannot subscribe to the folder {path}"))
    }

    /// Puts a finished email into a folder on the server.
    ///
    /// That is how a sent email gets into "Sent": SMTP only carries the email away,
    /// nobody will put it into the mailbox. The `\Seen` flag is set at once: one's own email
    /// must not hang unread.
    /// Puts an email into a folder with a flag right away, for example "draft".
    ///
    /// Flags are passed as a string in brackets, as the protocol expects:
    /// `(\\Draft)`. The library gives no wrappers around this.
    pub async fn append_flagged(&mut self, mailbox: &str, raw: &[u8], flags: &str) -> Result<()> {
        self.session
            .append(mailbox, Some(flags), None, raw)
            .await
            .context("cannot put the email into the folder")?;
        Ok(())
    }

    /// The whole email and what the server knows about it: flags and arrival time.
    ///
    /// Needed for mail migration. The email itself does not carry this: "read" and
    /// the flag live on the server, and the arrival time is not the same as the date in
    /// the header.
    pub async fn fetch_whole(&mut self, uid: u32) -> Result<Option<Carried>> {
        use async_imap::types::Flag;

        let mut stream = self
            .session
            .uid_fetch(uid.to_string(), "(FLAGS INTERNALDATE BODY.PEEK[])")
            .await
            .with_context(|| format!("cannot fetch the email uid {uid}"))?;

        let mut found = None;
        while let Some(item) = stream.next().await {
            let fetch = item.context("a broken answer while loading the email")?;
            let Some(body) = fetch.body() else { continue };

            let mut carried = Carried {
                raw: body.to_vec(),
                arrived: fetch.internal_date().map(|at| at.timestamp()),
                ..Carried::default()
            };
            for flag in fetch.flags() {
                match flag {
                    Flag::Seen => carried.seen = true,
                    Flag::Flagged => carried.flagged = true,
                    Flag::Answered => carried.answered = true,
                    _ => {}
                }
            }
            found = Some(carried);
        }
        drop(stream);

        Ok(found)
    }

    /// Puts an email with the given flags and arrival time.
    ///
    /// Without a time the server sets "now", and a migrated archive of five
    /// years lands in the list as one day, today.
    pub async fn append_as(&mut self, mailbox: &str, raw: &[u8], flags: &str, arrived: Option<i64>) -> Result<()> {
        let date = arrived.and_then(append_date);
        self.session
            .append(mailbox, Some(flags), date.as_deref(), raw)
            .await
            .with_context(|| format!("cannot put the email into the folder {mailbox}"))
    }

    pub async fn append(&mut self, mailbox: &str, raw: &[u8]) -> Result<()> {
        self.session
            .append(mailbox, Some("(\\Seen)"), None, raw)
            .await
            .with_context(|| format!("cannot put the email into the folder {mailbox}"))
    }

    pub async fn logout(mut self) -> Result<()> {
        self.session.logout().await.ok();
        Ok(())
    }
}

/// The state of an open folder.
#[derive(Debug, Clone)]
pub struct MailboxState {
    pub exists: u32,

    /// If the server changed this number, all stored UIDs are invalid and
    /// the folder must be reindexed from scratch. A classic source of duplicates
    /// in mail clients.
    pub uid_validity: Option<u32>,
    pub uid_next: Option<u32>,
    pub highest_modseq: Option<u64>,
}

/// A folder name in quotes, as the protocol expects.
/// An email together with what the previous server knew about it.
#[derive(Debug, Clone, Default)]
pub struct Carried {
    pub raw: Vec<u8>,
    pub seen: bool,
    pub flagged: bool,
    pub answered: bool,
    /// When the email arrived at that server.
    pub arrived: Option<i64>,
}

impl Carried {
    /// Flags in the form the append command expects: `(\Seen \Flagged)`.
    pub fn flags(&self) -> String {
        let mut list = Vec::new();
        if self.seen {
            list.push("\\Seen");
        }
        if self.flagged {
            list.push("\\Flagged");
        }
        if self.answered {
            list.push("\\Answered");
        }
        format!("({})", list.join(" "))
    }
}

/// The arrival time in the form the append command expects:
/// `"07-Oct-2026 15:30:00 +0000"`, in quotes exactly: the library does not
/// add them. An email without a date (zero time) is put without one.
fn append_date(timestamp: i64) -> Option<String> {
    if timestamp <= 0 {
        return None;
    }
    chrono::DateTime::from_timestamp(timestamp, 0).map(|at| at.format("\"%d-%b-%Y %H:%M:%S +0000\"").to_string())
}

fn quote_mailbox(path: &str) -> Result<String> {
    if path.contains(['\r', '\n']) {
        bail!("a line break in the folder name");
    }
    Ok(format!("\"{}\"", path.replace('\\', "\\\\").replace('"', "\\\"")))
}

/// Unfolds two id sets from COPYUID into "old, new" pairs.
///
/// The sets go in one order: the first id on the left became the first on the right.
/// A range may also be written in descending order: the standard allows it.
fn pair_uids(
    from: &[async_imap::imap_proto::UidSetMember],
    to: &[async_imap::imap_proto::UidSetMember],
) -> Vec<(u32, u32)> {
    use async_imap::imap_proto::UidSetMember;

    let flat = |set: &[UidSetMember]| -> Vec<u32> {
        let mut out = Vec::new();
        for member in set {
            match member {
                UidSetMember::Uid(uid) => out.push(*uid),
                UidSetMember::UidRange(range) => {
                    let (a, b) = (*range.start(), *range.end());
                    if a <= b {
                        out.extend(a..=b);
                    } else {
                        out.extend((b..=a).rev());
                    }
                }
            }
        }
        out
    };

    let (from, to) = (flat(from), flat(to));
    // Sets of different lengths are an answer that cannot be trusted: better not to know
    // the new ids at all than to assign an email someone else's.
    if from.len() != to.len() {
        return Vec::new();
    }
    from.into_iter().zip(to).collect()
}

/// A hint for the case of a failed handshake: this is the most common cause.
fn tls_hint(host: &str) -> String {
    format!(
        "a secure connection to {host} was not established. \
         If the server certificate changed, check it in the mailbox settings"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_imap::imap_proto::UidSetMember;

    /// Attributes as the library prints them.
    fn marks(attrs: &[async_imap::imap_proto::NameAttribute<'static>]) -> Vec<String> {
        attrs.iter().map(|attr| format!("{attr:?}")).collect()
    }

    #[test]
    fn view_folders_are_not_opened_and_service_ones_are_recognised() {
        use async_imap::imap_proto::NameAttribute as A;
        let ext = |name: &'static str| A::Extension(std::borrow::Cow::Borrowed(name));

        // Gmail: "Sent", "Trash", "Spam", "Drafts" are folders with a purpose.
        assert_eq!(read_marks(&marks(&[A::NoInferiors, A::Sent])), (Some(FolderRole::Sent), true));
        assert_eq!(read_marks(&marks(&[A::Trash])), (Some(FolderRole::Trash), true));
        assert_eq!(read_marks(&marks(&[A::Junk])), (Some(FolderRole::Junk), true));
        assert_eq!(read_marks(&marks(&[A::Drafts])), (Some(FolderRole::Drafts), true));
        // "All Mail", "Starred", "Important" are the same emails seen another way.
        assert_eq!(read_marks(&marks(&[A::NoInferiors, A::All])), (None, false));
        assert_eq!(read_marks(&marks(&[A::Flagged])), (None, false));
        assert_eq!(read_marks(&marks(&[ext("\\Important")])), (None, false));
        assert_eq!(read_marks(&marks(&[ext("\\All")])), (None, false));
        // "[Gmail]" is not a folder but a branch for the others.
        assert_eq!(read_marks(&marks(&[A::NoSelect])), (None, false));
        // An ordinary folder and a folder with server marks stay as they were.
        assert_eq!(read_marks(&marks(&[])), (None, true));
        assert_eq!(read_marks(&marks(&[A::Marked, ext("\\HasNoChildren")])), (None, true));
        assert_eq!(read_marks(&marks(&[A::Archive])), (Some(FolderRole::Archive), true));
    }

    #[test]
    fn id_pairs_unfold_in_order() {
        // `COPYUID 1511554416 142,399:401 41:44`
        let from = [UidSetMember::Uid(142), UidSetMember::UidRange(399..=401)];
        let to = [UidSetMember::UidRange(41..=44)];
        assert_eq!(pair_uids(&from, &to), vec![(142, 41), (399, 42), (400, 43), (401, 44)]);
    }

    #[test]
    fn sets_of_different_lengths_are_not_trusted() {
        let from = [UidSetMember::UidRange(1..=3)];
        let to = [UidSetMember::Uid(10)];
        assert!(pair_uids(&from, &to).is_empty());
    }

    #[test]
    fn a_folder_name_is_quoted_and_a_line_break_rejected() {
        assert_eq!(quote_mailbox("Archive").unwrap(), "\"Archive\"");
        assert_eq!(quote_mailbox("My \"best\" \\ box").unwrap(), "\"My \\\"best\\\" \\\\ box\"");
        assert!(quote_mailbox("INBOX\r\nA1 DELETE INBOX").is_err());
    }
}

#[cfg(test)]
mod carry_tests {
    use super::{Carried, append_date};

    #[test]
    fn email_flags_travel_as_a_list_for_the_server() {
        let read = Carried { seen: true, ..Default::default() };
        assert_eq!(read.flags(), "(\\Seen)");
        let all = Carried { seen: true, flagged: true, answered: true, ..Default::default() };
        assert_eq!(all.flags(), "(\\Seen \\Flagged \\Answered)");
        // Unread without flags is an empty list, not "read".
        assert_eq!(Carried::default().flags(), "()");
    }

    #[test]
    fn the_arrival_time_is_written_the_way_the_server_expects() {
        // 6 October 2026, 07:00:00 UTC.
        assert_eq!(append_date(1_791_270_000).as_deref(), Some("\"06-Oct-2026 07:00:00 +0000\""));
        // An email without a date is put without one: the server will set "now".
        assert_eq!(append_date(0), None);
        assert_eq!(append_date(-5), None);
    }
}
