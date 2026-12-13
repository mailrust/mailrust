// SPDX-License-Identifier: AGPL-3.0-only
//! Sender logos.
//!
//! An email from GitHub, Stripe or Ozon should be recognised out of the corner of the eye, without
//! reading the address. The ready-made solution for that is Gravatar by email hash, and it
//! must not be used: every such request tells someone else's server whom
//! you got an email from and in which second you opened it. That is exactly the tracking
//! we protect against by blocking images in emails.
//!
//! So our server goes for the logo, once per domain, and puts the file
//! on its disk. The browser only talks to us. The domain owner sees one
//! impersonal request for the site icon, without the recipient's address and without a link
//! to the moment of reading.
//!
//! For this promise to be true, three things are observed:
//!
//!   * we go to the owner of the name, not to the subdomain from the address: otherwise an email from
//!     `news@u8271.tracker.example` would make the server go to
//!     `u8271.…`, and from that visit the sender would learn which exact
//!     recipient saw the email and when;
//!   * we go when the email arrived, not when the person opened the list: the sender
//!     knows the delivery time anyway, but not the reading time;
//!   * at the browser's request we never go at all: we only serve what is already stored.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Result, bail};

/// How long we wait for a foreign server. A logo is a decoration; nothing important
/// may be delayed for it.
const TIMEOUT: Duration = Duration::from_secs(4);

/// We do not take more than this: a site icon does not weigh that much, and downloading megabytes
/// from a foreign address is not what we signed up for.
const MAX_BYTES: usize = 256 * 1024;

/// Where to look for the icon.
///
/// The order goes from the best quality to the fallback. `favicon.ico` stands last
/// and passes only if a large enough image lies inside: a blurry
/// 16×16 square stretched in a row reads as dirt, not as the sender's
/// mark. Better not to show a logo at all than to show a bad one.
const CANDIDATES: [&str; 6] = [
    "/apple-touch-icon.png",
    "/apple-touch-icon-precomposed.png",
    "/apple-touch-icon-180x180.png",
    "/favicon-96x96.png",
    "/favicon.png",
    "/favicon.ico",
];

/// We do not take a logo smaller than this: a small icon stretched to the row's
/// size looks blurry.
const MIN_SIDE: u32 = 32;

/// Placeholder domains from the standard. They have a real icon, and it is the same for
/// all: the list ended up with a scatter of identical grey squares, which
/// the eye reads as garbage, not as a sender's mark.
const RESERVED: [&str; 5] = [
    "example.com",
    "example.org",
    "example.net",
    "example.ru",
    "localhost",
];

/// Mail service domains: the logo there belongs to the mail provider, not to the person,
/// and in the list it would only confuse: forty emails from different people with the same
/// Gmail icon.
const PUBLIC_MAIL: &[&str] = &[
    "gmail.com",
    "googlemail.com",
    "yandex.ru",
    "yandex.com",
    "ya.ru",
    "mail.ru",
    "bk.ru",
    "inbox.ru",
    "list.ru",
    "internet.ru",
    "rambler.ru",
    "outlook.com",
    "hotmail.com",
    "live.com",
    "msn.com",
    "icloud.com",
    "me.com",
    "mac.com",
    "proton.me",
    "protonmail.com",
    "yahoo.com",
    "aol.com",
    "gmx.com",
    "gmx.de",
    "gmx.net",
    "web.de",
    "mail.com",
    "zoho.com",
    "fastmail.com",
    "tutanota.com",
    "ukr.net",
    "qq.com",
    "163.com",
];

/// Whether this is a public mail service: an address on such a domain tells about a person,
/// not about a site or a company.
pub fn is_public_mail(domain: &str) -> bool {
    PUBLIC_MAIL.contains(&domain.trim().to_lowercase().as_str())
}

/// The domain from an email address, if a logo makes sense for it at all.
pub fn domain_of(address: &str) -> Option<String> {
    let domain = address.rsplit('@').next()?.trim().to_lowercase();

    if domain.is_empty() || !domain.contains('.') {
        return None;
    }
    if PUBLIC_MAIL.contains(&domain.as_str()) || RESERVED.contains(&domain.as_str()) {
        return None;
    }
    // The domain name comes from an email, that is, from an outsider: anything that does not
    // look like a domain must not reach the file system or the network.
    if !domain
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
    {
        return None;
    }

    // The icon belongs to the owner of the name: `mail.notion.so` and `notion.so` are one site.
    let base = crate::domain::base(&domain);
    if PUBLIC_MAIL.contains(&base.as_str()) || RESERVED.contains(&base.as_str()) {
        return None;
    }

    Some(base)
}

/// What we already know about the domain: `Some(true)` means the logo is on disk,
/// `Some(false)` means we went and did not find it, `None` means we have not tried yet.
///
/// Needed by the email list: drawing an `<img>` blindly is not allowed: if there is no logo,
/// the browser shows a broken image icon, and the list gets overgrown
/// with broken squares.
pub fn cached(data_dir: &Path, domain: &str) -> Option<bool> {
    let path = cache_path(data_dir, domain);
    match std::fs::metadata(&path) {
        Ok(meta) => Some(meta.len() > 0),
        Err(_) => None,
    }
}

/// Fetch logos in advance for domains not seen yet.
///
/// Runs when emails have just arrived: by the time the person
/// opens the list, the icons are already on disk, and from the request time
/// the sender learns nothing beyond the delivery time.
pub fn warm(data_dir: PathBuf, addresses: Vec<String>) {
    // The demo does not visit other sites: the addresses in it are made up or someone else's.
    if crate::demo::on() {
        return;
    }
    let mut domains: Vec<String> = addresses
        .iter()
        .filter_map(|address| domain_of(address))
        .filter(|domain| cached(&data_dir, domain).is_none())
        .collect();
    domains.sort();
    domains.dedup();

    if domains.is_empty() {
        return;
    }

    tokio::spawn(async move {
        for domain in domains {
            if cached(&data_dir, &domain).is_some() {
                continue;
            }
            if let Err(e) = load(&data_dir, &domain).await {
                tracing::debug!("logo of {domain} not fetched: {e:#}");
            }
        }
    });
}

fn cache_path(data_dir: &Path, domain: &str) -> PathBuf {
    data_dir.join("logos").join(domain)
}

/// A logo already stored with us. Does not go to the network.
pub fn stored(data_dir: &Path, domain: &str) -> Option<Vec<u8>> {
    std::fs::read(cache_path(data_dir, domain))
        .ok()
        .filter(|bytes| !bytes.is_empty())
}

/// Serves a logo: from the cache, and if it is not there, after fetching it.
///
/// A failure is remembered too, as an empty file. Without this every list showing
/// would knock again on domains that have no icon.
pub async fn load(data_dir: &Path, domain: &str) -> Result<Option<Vec<u8>>> {
    let path = cache_path(data_dir, domain);

    if let Ok(bytes) = std::fs::read(&path) {
        return Ok(if bytes.is_empty() { None } else { Some(bytes) });
    }

    let found = fetch(domain).await;

    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    match &found {
        Some(bytes) => std::fs::write(&path, bytes)?,
        None => std::fs::write(&path, [])?,
    }

    Ok(found)
}

async fn fetch(domain: &str) -> Option<Vec<u8>> {
    // The domain came from the sender's address, from an outsider. The client goes
    // only to public addresses and checks every redirect:
    // otherwise an email from `a@internal-name` would make the server knock on
    // its own network.
    let client = crate::outbound::client(TIMEOUT, "mailrust/0.1 (+logo fetch)").ok()?;

    for candidate in CANDIDATES {
        let url = format!("https://{domain}{candidate}");
        let Ok(response) = client.get(&url).send().await else {
            continue;
        };
        if !response.status().is_success() {
            continue;
        }

        let Ok(bytes) = response.bytes().await else {
            continue;
        };
        if bytes.is_empty() || bytes.len() > MAX_BYTES {
            continue;
        }
        if !looks_like_image(&bytes) {
            continue;
        }
        if !big_enough(&bytes) {
            tracing::debug!("logo of {domain} dropped: too small");
            continue;
        }

        tracing::debug!("logo of {domain}: {} bytes from {candidate}", bytes.len());
        return Some(bytes.to_vec());
    }

    None
}

/// We check the content, not the header: a server may send an HTML page
/// with code 200 instead of an image, and such a "logo" would look like
/// a broken icon in the interface.
fn looks_like_image(bytes: &[u8]) -> bool {
    bytes.starts_with(b"\x89PNG")
        || bytes.starts_with(b"GIF8")
        || bytes.starts_with(&[0xFF, 0xD8, 0xFF])
        || bytes.starts_with(b"\x00\x00\x01\x00")
        || bytes.starts_with(b"RIFF")
        || bytes.starts_with(b"<svg")
        || bytes.starts_with(b"<?xml")
}

/// Whether the image is large enough.
///
/// The size is read right from the PNG header: it lies there in fixed
/// bytes, and there is no point parsing the whole image for two numbers. Vector ones
/// are let through: they have no size in pixels and cannot have one.
fn big_enough(bytes: &[u8]) -> bool {
    if bytes.starts_with(b"<svg") || bytes.starts_with(b"<?xml") {
        return true;
    }

    if bytes.starts_with(b"\x89PNG") && bytes.len() > 24 {
        let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        return width >= MIN_SIDE && height >= MIN_SIDE;
    }

    // ICO is a container: both a small icon and a large one may lie inside.
    // The sizes are listed in the table of contents, a byte per side; zero there
    // means 256. We take the largest of the nested ones.
    if bytes.starts_with(b"\x00\x00\x01\x00") && bytes.len() > 6 {
        let count = u16::from_le_bytes([bytes[4], bytes[5]]) as usize;
        let mut best = 0u32;

        for i in 0..count {
            let entry = 6 + i * 16;
            if entry + 1 >= bytes.len() {
                break;
            }
            let side = |v: u8| if v == 0 { 256u32 } else { v as u32 };
            best = best.max(side(bytes[entry]).min(side(bytes[entry + 1])));
        }

        return best >= MIN_SIDE;
    }

    // Other formats do not give their size cheaply: we accept them as they are:
    // JPEG and WebP as a site icon are rare and usually large.
    true
}

/// The content type by the first bytes, for the response header.
pub fn content_type(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(b"\x89PNG") {
        "image/png"
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        "image/jpeg"
    } else if bytes.starts_with(b"GIF8") {
        "image/gif"
    } else if bytes.starts_with(b"RIFF") {
        "image/webp"
    } else if bytes.starts_with(b"<svg") || bytes.starts_with(b"<?xml") {
        "image/svg+xml"
    } else {
        "image/x-icon"
    }
}

/// Checking a domain name before going to disk and the network.
pub fn valid_domain(domain: &str) -> Result<()> {
    if domain.is_empty() || domain.len() > 253 {
        bail!("invalid domain length");
    }
    if domain.contains("..") || domain.starts_with('.') || domain.starts_with('-') {
        bail!("suspicious domain name");
    }
    if !domain
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
    {
        bail!("invalid characters in the domain name");
    }
    Ok(())
}
