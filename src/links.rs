// SPDX-License-Identifier: AGPL-3.0-only
//! One's own link address: links, counters and unsubscribe in emails on the sender's
//! domain.
//!
//! In a campaign or mailing email, links lead not straight to the site but through
//! the client: that is how clicks are counted. The open-counter image is also loaded
//! through it, and the unsubscribe page opens there. By default all of this stands on
//! the client's own address, one for everyone who uses it, and mail
//! services judge an email by it among other things.
//!
//! One's own address is a name on the sender's domain (`link.fornax.org`) that
//! leads to this same client. Setting up the name and certificate is the job of whoever
//! runs the server; the client's job is to make sure the name really reaches
//! it (`probe`), and only then put it into emails (`base_for`).
//! The check repeats by itself: a name that stopped answering leaves new
//! emails, and the person is told about it.
//!
//! A request that came by such a name sees only what the email's recipient is meant
//! to get (`serves`): the sign-in page and the mail itself are not there.

use std::collections::HashSet;
use std::sync::RwLock;
use std::time::Duration;

use anyhow::Result;

use crate::store::Store;
use crate::store::links::LinkDomain;

/// Where the check knocks: on this path the client names itself.
pub const PING_PATH: &str = "/t/ping";

/// How long we wait for the name to answer.
const TIMEOUT: Duration = Duration::from_secs(8);

/// Who we say we are in the check request.
const AGENT: &str = "mailrust-link-check/1";

/// How much of the answer we read: the client names itself in one line, while
/// someone else's site on the same name may answer with anything of any
/// size.
const REPLY_MAX: usize = 512;

/// What is open to a request that came by the link address: counters, unsubscribe,
/// issue images, subscription pages, and what those pages are
/// built from. Everything else under this name is "no such page".
const OPEN: [&str; 7] = ["/t/", "/u/", "/m/", "/s/", "/assets/", "/static/", "/favicon"];

/// Whether a path is open to a request that came by the link address.
pub fn serves(path: &str) -> bool {
    OPEN.iter().any(|prefix| path.starts_with(prefix))
}

/// The name from the `Host` header: without the port or a trailing dot, lowercase.
pub fn host_of(raw: &str) -> String {
    let raw = raw.trim().to_ascii_lowercase();
    // A version 6 address stands in brackets, and the colons inside them are not a port.
    let name = match raw.rsplit_once(':') {
        Some((name, port)) if !port.contains(']') && port.chars().all(|c| c.is_ascii_digit()) => name,
        _ => raw.as_str(),
    };
    name.trim_end_matches('.').to_string()
}

/// The names recorded as link addresses, in memory: by them each request
/// learns whether it came to the client's address or to a link address, and going
/// to the database for that on every request is not an option.
#[derive(Default)]
pub struct Hosts(RwLock<HashSet<String>>);

impl Hosts {
    pub fn new(store: &Store) -> Self {
        let hosts = Self::default();
        hosts.reload(store);
        hosts
    }

    /// Rereads the names from the database after an address was recorded or removed.
    pub fn reload(&self, store: &Store) {
        match store.link_hosts() {
            Ok(list) => {
                if let Ok(mut known) = self.0.write() {
                    *known = list.into_iter().collect();
                }
            }
            Err(e) => tracing::warn!("link domains not reloaded: {e:#}"),
        }
    }

    pub fn has(&self, host: &str) -> bool {
        self.0.read().map(|known| known.contains(host)).unwrap_or(false)
    }
}

/// The server name from the client's address: `https://mailrust.com` → `mailrust.com`.
pub fn main_host() -> String {
    let base = crate::outreach::public_base();
    let rest = base.split_once("://").map(|(_, rest)| rest).unwrap_or(&base);
    host_of(rest.split('/').next().unwrap_or(rest))
}

/// The address that this sender's email links go through: one's own, if
/// it is connected and checked, otherwise the client's shared address.
pub fn base_for(store: &Store, sender: &str) -> String {
    store
        .link_base(&crate::delivery::domain_of(sender))
        .unwrap_or_else(crate::outreach::public_base)
}

/// Reduces what was typed to a server name: `https://Link.Fornax.org/` →
/// `link.fornax.org`. A refusal comes in words for the person.
pub fn clean_host(raw: &str) -> Result<String> {
    let typed = raw.trim().to_lowercase();
    let rest = typed.split_once("://").map(|(_, rest)| rest).unwrap_or(&typed);
    let name = rest.split(['/', '?', '#']).next().unwrap_or(rest).trim_end_matches('.');

    let label_ok = |label: &str| {
        !label.is_empty()
            && label.len() <= 63
            && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
            && !label.starts_with('-')
            && !label.ends_with('-')
    };
    let labels: Vec<&str> = name.split('.').collect();
    let named = labels.len() >= 2
        && name.len() <= 253
        && labels.iter().all(|label| label_ok(label))
        // The last part of a name is letters: `10.0.0.1` is an address, not a name.
        && labels.last().is_some_and(|last| last.chars().any(|c| c.is_ascii_alphabetic()));
    anyhow::ensure!(named, crate::i18n::told("told_link_host"));
    anyhow::ensure!(name != main_host(), crate::i18n::told("told_link_same"));
    Ok(name.to_string())
}

/// Whether it was this client that answered: an "all good" code and exactly our line.
pub fn judge(status: u16, body: &str, expected: &str) -> bool {
    status == 200 && body.trim() == expected
}

/// What the client answers to the check's question.
pub fn ping_line(store: &Store) -> Result<String> {
    Ok(format!("mailrust {}", store.instance_id()?))
}

/// Whether a connection error is because of the certificate: judged by the words in the whole chain
/// of causes. A name without a certificate and a name that leads nowhere get
/// different advice for the person.
fn about_certificate(error: &reqwest::Error) -> bool {
    let mut source: Option<&dyn std::error::Error> = Some(error);
    while let Some(cause) = source {
        let said = cause.to_string().to_lowercase();
        if ["certificate", "handshake", "tls", "ssl"].iter().any(|word| said.contains(word)) {
            return true;
        }
        source = cause.source();
    }
    false
}

/// Checks that the name reaches this client. A refusal comes as a word key:
/// what exactly is wrong and what the person should do about it.
///
/// On the test stand the names are not in DNS, and the check goes to the address from
/// `MAILRUST_LINK_PROBE`, naming the name in the request header, the same way
/// a server standing in front of the client would name it.
pub async fn probe(store: &Store, host: &str) -> std::result::Result<(), &'static str> {
    let Ok(expected) = ping_line(store) else {
        return Err("link_fail_other");
    };
    let stand = std::env::var("MAILRUST_LINK_PROBE").ok().map(|base| base.trim().trim_end_matches('/').to_string()).filter(|base| !base.is_empty());

    let (client, url) = match &stand {
        Some(base) => (
            reqwest::Client::builder().timeout(TIMEOUT).user_agent(AGENT).redirect(reqwest::redirect::Policy::none()).build().ok(),
            format!("{base}{PING_PATH}"),
        ),
        None => {
            // The name first: "not found" and "not answering" are fixed in different places.
            match tokio::net::lookup_host((host, 443)).await {
                Ok(found) => {
                    let found: Vec<_> = found.collect();
                    if found.is_empty() {
                        return Err("link_fail_dns");
                    }
                    if !found.iter().any(|address| crate::outbound::is_public(address.ip())) {
                        return Err("link_fail_inner");
                    }
                }
                Err(_) => return Err("link_fail_dns"),
            }
            (crate::outbound::direct(TIMEOUT, AGENT).ok(), format!("https://{host}{PING_PATH}"))
        }
    };
    let Some(client) = client else {
        return Err("link_fail_other");
    };

    let mut reply = match client.get(&url).header(reqwest::header::HOST, host).send().await {
        Ok(reply) => reply,
        Err(e) if about_certificate(&e) => return Err("link_fail_tls"),
        Err(_) => return Err("link_fail_connect"),
    };
    let status = reply.status().as_u16();
    let mut body: Vec<u8> = Vec::new();
    while let Ok(Some(chunk)) = reply.chunk().await {
        body.extend_from_slice(&chunk);
        if body.len() > REPLY_MAX {
            return Err("link_fail_other");
        }
    }
    if judge(status, &String::from_utf8_lossy(&body), &expected) { Ok(()) } else { Err("link_fail_other") }
}

/// Checks a domain's link address and records the result. `strict` means the person
/// asked for the check: a failure turns the address off at once.
pub async fn check(store: &Store, domain: &str, strict: bool) -> Result<Option<LinkDomain>> {
    let Some(link) = store.link_domain(domain)? else {
        return Ok(None);
    };
    let error = probe(store, &link.host).await.err().unwrap_or("");
    store.note_link_check(domain, error, strict)
}

/// The result of a background recheck.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rechecked {
    pub domain: String,
    pub host: String,
    /// The address worked and stopped: from this minute emails go with links
    /// through the shared address, and links in emails already sent do not open:
    /// this must be said at once.
    pub went_down: bool,
}

/// Rechecks one link address if its time has come.
pub async fn refresh_stale(store: &Store) -> Result<Option<Rechecked>> {
    let Some(before) = store.stale_link_domain()? else {
        return Ok(None);
    };
    let after = check(store, &before.domain, false).await?;
    let works = after.as_ref().is_some_and(LinkDomain::works);
    Ok(Some(Rechecked { went_down: before.works() && !works, domain: before.domain, host: before.host }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::models::Role;

    #[test]
    fn a_name_is_normalised_and_a_bad_one_rejected() {
        assert_eq!(clean_host(" https://Link.Fornax.org/ ").unwrap(), "link.fornax.org");
        assert_eq!(clean_host("link.fornax.org.").unwrap(), "link.fornax.org");
        assert_eq!(clean_host("http://go.fornax.org/t/c/x?y=1#z").unwrap(), "go.fornax.org");
        assert_eq!(clean_host("xn--80aswg.xn--p1ai").unwrap(), "xn--80aswg.xn--p1ai");

        for bad in ["", "   ", "fornax", "link fornax.org", "links.bücher.example", "-a.fornax.org", "a-.fornax.org", "a..fornax.org",
                    "10.0.0.1", "93.184.216.34", "link.fornax.org:8443", "user@fornax.org", "link_x.fornax.org", "[::1]"] {
            assert!(clean_host(bad).is_err(), "accepted: {bad:?}");
        }
        // The client's own address will not become its link address.
        assert!(clean_host(&main_host()).is_err());
        assert!(clean_host(&format!("https://{}/", main_host().to_uppercase())).is_err());
        let long = format!("{}.fornax.org", "a".repeat(64));
        assert!(clean_host(&long).is_err());
    }

    #[test]
    fn the_name_from_the_header_is_read_without_the_port() {
        assert_eq!(host_of("Link.Fornax.org:443"), "link.fornax.org");
        assert_eq!(host_of("link.fornax.org."), "link.fornax.org");
        assert_eq!(host_of("127.0.0.1:8499"), "127.0.0.1");
        assert_eq!(host_of("[::1]:8420"), "[::1]");
        assert_eq!(host_of("[::1]"), "[::1]");
        assert_eq!(host_of(""), "");
    }

    #[test]
    fn the_link_address_opens_only_what_the_recipient_sees() {
        for open in ["/t/c/abc/0", "/t/o/abc.gif", "/t/ping", "/u/abc", "/m/pic.png", "/s/news", "/s/c/abc", "/assets/app.css", "/static/icon-192.png", "/favicon.svg"] {
            assert!(serves(open), "closed: {open}");
        }
        for closed in ["/", "/login", "/mail", "/settings", "/admin", "/api/v1/send", "/contacts", "/message/1/raw", "/oauth/start", "/tt/x", "/unsubscribe"] {
            assert!(!serves(closed), "open: {closed}");
        }
    }

    #[test]
    fn our_own_client_is_recognised_by_the_line_not_by_the_code() {
        assert!(judge(200, "mailrust abc\n", "mailrust abc"));
        assert!(!judge(200, "mailrust abd", "mailrust abc"));
        assert!(!judge(200, "<html>mailrust abc</html>", "mailrust abc"));
        assert!(!judge(404, "mailrust abc", "mailrust abc"));
        assert!(!judge(200, "", "mailrust abc"));
    }

    #[test]
    fn emails_get_the_own_address_while_it_is_checked() {
        let store = Store::open_in_memory().unwrap();
        let derek = store.create_user("derek", "long-enough-pass", Role::Admin).unwrap();
        let main = crate::outreach::public_base();
        assert_eq!(base_for(&store, "ivan@fornax.test"), main);

        store.set_link_domain("fornax.test", "link.fornax.test", derek).unwrap();
        assert_eq!(base_for(&store, "ivan@fornax.test"), main, "an unchecked address does not go into emails");
        store.note_link_check("fornax.test", "", true).unwrap();
        assert_eq!(base_for(&store, "Ivan@Fornax.TEST"), "https://link.fornax.test");
        assert_eq!(base_for(&store, "ivan@oilco.test"), main);
        assert_eq!(base_for(&store, "not an address"), main);
        store.note_link_check("fornax.test", "link_fail_tls", true).unwrap();
        assert_eq!(base_for(&store, "ivan@fornax.test"), main, "a broken address leaves the emails");

        let hosts = Hosts::new(&store);
        assert!(hosts.has("link.fornax.test") && !hosts.has("fornax.test") && !hosts.has(""));
        store.drop_link_domain("fornax.test").unwrap();
        assert!(hosts.has("link.fornax.test"), "until the reread, memory stays as it was");
        hosts.reload(&store);
        assert!(!hosts.has("link.fornax.test"));
        assert!(ping_line(&store).unwrap().starts_with("mailrust ") && ping_line(&store).unwrap() == ping_line(&store).unwrap());
    }
}
