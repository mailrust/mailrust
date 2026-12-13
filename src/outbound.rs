// SPDX-License-Identifier: AGPL-3.0-only
//! Going outside: server requests to addresses named by someone else.
//!
//! Our server fetches the sender icon, the unsubscribe page, the donor site,
//! and the address is dictated to it by an email or a form field. Meanwhile the server
//! stands inside: it can see `127.0.0.1`, neighbouring services, the hoster's internal
//! network. An email from `a@127.0.0.1.example` or with an unsubscribe link
//! to `https://localhost:8443/` would turn it into a hand with which
//! an outsider reaches what is closed from outside.
//!
//! So all such requests go through one client, and it has three rules:
//!
//!   * the name is resolved right here, and internal addresses are thrown out
//!     of the answer; the connection goes exactly to the checked address, so
//!     the answer cannot be swapped between the check and the connection;
//!   * an address written as a number is checked separately: name resolution
//!     is not consulted for it;
//!   * the same on every redirect: leading a request inside with a
//!     "go here" answer is the simplest bypass.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};

/// How many redirects we follow. Three is the usual path
/// `domain.com` → `www` → `https`.
const MAX_REDIRECTS: usize = 3;

/// The client for requests to foreign addresses.
pub fn client(timeout: Duration, agent: &str) -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(timeout)
        .user_agent(agent)
        .dns_resolver(Arc::new(PublicOnly))
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= MAX_REDIRECTS {
                return attempt.error("redirect chain too long");
            }
            match check_url(attempt.url().as_str()) {
                Ok(()) => attempt.follow(),
                Err(e) => attempt.error(e.to_string()),
            }
        }))
        .build()
        .context("cannot build the client for outside requests")
}

/// The client for messages we send ourselves (webhooks): the same rules about
/// internal addresses, but redirects are not followed at all. A signed
/// message is addressed exactly to whom the person named: "go
/// here" is not delivery for it.
pub fn direct(timeout: Duration, agent: &str) -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(timeout)
        .user_agent(agent)
        .dns_resolver(Arc::new(PublicOnly))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .context("cannot build the client for outside messages")
}

/// Whether an address fits an outside request: `http(s)`, no name and password in
/// the address, and not a number from an internal network.
///
/// The name is not resolved here: the client does that when connecting. The check
/// is for what never reaches name resolution: a numeric address.
pub fn check_url(raw: &str) -> Result<()> {
    let url = reqwest::Url::parse(raw).context("the address was not parsed")?;

    if !matches!(url.scheme(), "http" | "https") {
        bail!("only http and https addresses are allowed");
    }
    if !url.username().is_empty() || url.password().is_some() {
        bail!("an address with a name and password inside is not accepted");
    }

    let Some(host) = url.host_str() else {
        bail!("the address has no server name");
    };

    // A version 6 address in a link stands in square brackets.
    let inner = match host.trim_matches(['[', ']']).parse::<IpAddr>() {
        Ok(ip) => !is_public(ip),
        Err(_) => is_local_name(host),
    };
    if inner {
        bail!("the address leads into an internal network");
    }
    Ok(())
}

/// Names that are internal by definition, however they resolve.
fn is_local_name(name: &str) -> bool {
    let name = name.trim_end_matches('.').to_ascii_lowercase();
    name == "localhost"
        || name.ends_with(".localhost")
        || name.ends_with(".local")
        || name.ends_with(".internal")
        || !name.contains('.')
}

/// Whether an address is public: one that anyone on the network can reach.
///
/// Everything else (loopback, private networks, "this wire only" addresses,
/// special-purpose ranges) is not visible from outside, and going there on someone else's word
/// is not allowed.
pub fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_public_v4(ip),
        IpAddr::V6(ip) => {
            // Version 4 written as version 6: `::ffff:127.0.0.1`.
            if let Some(v4) = ip.to_ipv4_mapped() {
                return is_public_v4(v4);
            }
            let first = ip.segments()[0];
            !(ip.is_loopback()
                || ip.is_unspecified()
                || ip.is_multicast()
                // fc00::/7: private networks.
                || (first & 0xfe00) == 0xfc00
                // fe80::/10: "this wire only".
                || (first & 0xffc0) == 0xfe80
                // 64:ff9b::/96: version 6 with version 4 hiding behind it.
                || (first == 0x64 && ip.segments()[1] == 0xff9b)
                // 2001:db8::/32: addresses for examples.
                || (first == 0x2001 && ip.segments()[1] == 0x0db8)
                || ip == Ipv6Addr::LOCALHOST)
        }
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    !(ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_unspecified()
        || ip.is_multicast()
        || ip.is_documentation()
        // 0.0.0.0/8: "this network".
        || a == 0
        // 100.64.0.0/10: shared provider addresses.
        || (a == 100 && (64..128).contains(&b))
        // 192.0.0.0/24: special-purpose assignments.
        || (a == 192 && b == 0 && ip.octets()[2] == 0)
        // 198.18.0.0/15: benchmarking test beds.
        || (a == 198 && (18..20).contains(&b))
        // 240.0.0.0/4: reserved.
        || a >= 240)
}

/// Name resolution that returns only public addresses.
struct PublicOnly;

impl Resolve for PublicOnly {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_string();
        Box::pin(async move {
            if is_local_name(&host) {
                return Err("the name leads into an internal network".into());
            }

            let found = tokio::net::lookup_host((host.as_str(), 0)).await?;
            let public: Vec<SocketAddr> = found.filter(|addr| is_public(addr.ip())).collect();

            if public.is_empty() {
                // The name resolved, but only to internal addresses: a foreign
                // name pointing at our network is exactly the case
                // all of this was written for.
                return Err("the name leads into an internal network".into());
            }

            Ok(Box::new(public.into_iter()) as Addrs)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    #[test]
    fn internal_addresses_are_recognised() {
        for inner in [
            "127.0.0.1", "127.8.8.8", "10.0.0.5", "172.16.3.1", "192.168.1.1", "169.254.169.254",
            "0.0.0.0", "100.64.0.1", "198.18.0.1", "224.0.0.1", "255.255.255.255", "192.0.2.10",
            "::1", "::", "fe80::1", "fc00::1", "fd12:3456::1", "::ffff:127.0.0.1", "::ffff:10.1.2.3",
            "64:ff9b::7f00:1", "2001:db8::1",
        ] {
            assert!(!is_public(ip(inner)), "{inner} taken for public");
        }
    }

    #[test]
    fn public_addresses_pass() {
        for outer in ["93.184.216.34", "8.8.8.8", "1.1.1.1", "2a01:4f9:c010:1::1", "2606:4700::1111"] {
            assert!(is_public(ip(outer)), "{outer} rejected");
        }
    }

    #[test]
    fn the_address_is_checked_before_the_request() {
        assert!(check_url("https://example.com/unsubscribe?id=1").is_ok());
        assert!(check_url("http://example.com/").is_ok());

        for bad in [
            "https://127.0.0.1/",
            "https://127.0.0.1:8420/settings",
            "http://[::1]/",
            "https://169.254.169.254/latest/meta-data/",
            "https://localhost/",
            "https://db.internal/",
            "https://printer/",
            "https://user:pass@example.com/",
            "ftp://example.com/",
            "file:///etc/passwd",
            "gopher://example.com/",
            "not an address",
        ] {
            assert!(check_url(bad).is_err(), "{bad} accepted");
        }
    }

    #[tokio::test]
    async fn a_name_leading_inside_is_not_resolved() {
        // `localhost`: without going to the network.
        let name: Name = "localhost".parse().unwrap();
        assert!(PublicOnly.resolve(name).await.is_err());
    }
}
