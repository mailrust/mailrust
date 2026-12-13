// SPDX-License-Identifier: AGPL-3.0-only
//! HTTPS without a middleman, and the peer's honest address.
//!
//! On a clean server, installing nginx for one certificate is an extra step and
//! an extra program. With a name given (`MAILRUST_DOMAIN`), the client itself listens on
//! 443 and 80: on 443, HTTPS with a Let's Encrypt certificate that it
//! obtains and renews itself (the TLS-ALPN-01 check goes through the same 443),
//! on 80, a redirect to https. Without a name, the old mode: behind a reverse
//! proxy, on `MAILRUST_LISTEN`.
//!
//! The peer's address. Password guessing and first-launch key guessing are locked
//! by it, and the action log records it. A reverse proxy on the same machine
//! brings the real address in a header: we trust it. Nobody else is trusted:
//! without a proxy the `X-Forwarded-For` header is written by the visitor, and anyone
//! could claim to be anyone. Foreign headers are stripped, and the connection address
//! is put in their place. A proxy on another machine (a container, a load balancer)
//! is named in `MAILRUST_TRUSTED_PROXIES`: addresses separated by commas, or the word
//! `private` for all internal networks.

use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use axum::Router;
use axum::extract::{ConnectInfo, Request};
use axum::extract::connect_info::Connected;
use axum::http::{HeaderMap, HeaderValue, Uri, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Redirect, Response};
use axum::serve::IncomingStream;
use futures::StreamExt;
use rustls::ServerConfig;
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_rustls::LazyConfigAcceptor;
use tokio_rustls::server::TlsStream;

/// The headers in which a proxy names the visitor and how they came.
const FORWARDED: [&str; 6] = ["cf-connecting-ip", "x-real-ip", "x-forwarded-for", "x-forwarded-host", "x-forwarded-proto", "forwarded"];

/// How long we wait for a TLS handshake: a slow peer does not hold a place.
const HANDSHAKE: Duration = Duration::from_secs(10);

/// Let's Encrypt: the default certificate issuer.
const LETS_ENCRYPT: &str = "https://acme-v02.api.letsencrypt.org/directory";
const LETS_ENCRYPT_STAGING: &str = "https://acme-staging-v02.api.letsencrypt.org/directory";

// ── The peer's address ──────────────────────────────────────────────────

/// The connection address: what the server itself knows, without headers.
#[derive(Debug, Clone, Copy)]
pub struct Peer(pub SocketAddr);

impl Connected<IncomingStream<'_, TcpListener>> for Peer {
    fn connect_info(stream: IncomingStream<'_, TcpListener>) -> Self {
        Peer(*stream.remote_addr())
    }
}

impl Connected<IncomingStream<'_, TlsListener>> for Peer {
    fn connect_info(stream: IncomingStream<'_, TlsListener>) -> Self {
        Peer(*stream.remote_addr())
    }
}

/// Whom we trust when they name the visitor in a header.
fn trusted(ip: IpAddr) -> bool {
    let ip = ip.to_canonical();
    if ip.is_loopback() {
        return true;
    }
    let list = std::env::var("MAILRUST_TRUSTED_PROXIES").unwrap_or_default();
    list.split(',').map(str::trim).filter(|item| !item.is_empty()).any(|item| {
        if item.eq_ignore_ascii_case("private") {
            private(ip)
        } else {
            item.parse::<IpAddr>().is_ok_and(|named| named.to_canonical() == ip)
        }
    })
}

fn private(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_private() || v4.is_link_local(),
        // fc00::/7 are internal IPv6 addresses.
        IpAddr::V6(v6) => (v6.segments()[0] & 0xfe00) == 0xfc00,
    }
}

/// Brings the headers to the truth: from an untrusted peer, only
/// the connection address. `https` means the request came over our own TLS.
fn honest_headers(headers: &mut HeaderMap, peer: IpAddr, https: bool) {
    if trusted(peer) {
        return;
    }
    for name in FORWARDED {
        headers.remove(name);
    }
    if let Ok(value) = HeaderValue::from_str(&peer.to_canonical().to_string()) {
        headers.insert("x-real-ip", value);
    }
    if https {
        headers.insert("x-forwarded-proto", HeaderValue::from_static("https"));
    }
}

/// The layer in front of all handlers: see `honest_headers`.
pub async fn honest(ConnectInfo(peer): ConnectInfo<Peer>, mut request: Request, next: Next) -> Response {
    honest_headers(request.headers_mut(), peer.0.ip(), tls_on());
    next.run(request).await
}

// ── HTTPS by itself ─────────────────────────────────────────────────────

/// How to obtain the certificate.
#[derive(Debug, Clone)]
pub struct Auto {
    /// The names the certificate is issued for; the first is the main one.
    pub domains: Vec<String>,
    /// The email for the issuer's messages: expiry, revocation.
    pub contact: Option<String>,
    /// The issuer's ACME directory.
    pub directory: String,
    /// The directory's own root certificate, only for checks with our own
    /// issuer (Pebble); Let's Encrypt's is well known.
    pub directory_ca: Option<PathBuf>,
    /// Where HTTPS is and where the redirect is; `None` means no redirect.
    pub https: String,
    pub http: Option<String>,
    /// Where the certificates and the account with the issuer are kept.
    pub cache: PathBuf,
}

/// Whether our own HTTPS is on: then the installation's address is https on the named name.
pub fn tls_on() -> bool {
    std::env::var("MAILRUST_DOMAIN").is_ok_and(|names| !names.trim().is_empty())
}

/// The setting from the environment. No name means `None`: the client works behind a proxy.
pub fn from_env(data_dir: &Path) -> Result<Option<Auto>> {
    let var = |name: &str| std::env::var(name).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
    let Some(names) = var("MAILRUST_DOMAIN") else {
        return Ok(None);
    };
    let domains: Vec<String> = names.split(',').map(|name| name.trim().trim_end_matches('.').to_ascii_lowercase()).filter(|name| !name.is_empty()).collect();
    for name in &domains {
        anyhow::ensure!(hostname(name), "MAILRUST_DOMAIN: \"{name}\" is not a site name (expected something like mail.example.com)");
    }
    let directory = match var("MAILRUST_ACME_DIRECTORY").as_deref() {
        None => LETS_ENCRYPT.to_string(),
        Some("staging") => LETS_ENCRYPT_STAGING.to_string(),
        Some(url) => url.to_string(),
    };
    Ok(Some(Auto {
        domains,
        contact: var("MAILRUST_ACME_EMAIL").filter(|mail| mail.contains('@')),
        directory,
        directory_ca: var("MAILRUST_ACME_CA").map(PathBuf::from),
        https: var("MAILRUST_HTTPS_LISTEN").unwrap_or_else(|| "[::]:443".into()),
        http: match var("MAILRUST_HTTP_LISTEN").as_deref() {
            Some("off") => None,
            Some(addr) => Some(addr.to_string()),
            None => Some("[::]:80".into()),
        },
        cache: data_dir.join("acme"),
    }))
}

/// A site name: letters, digits, hyphens, dots, at least one dot. A numeric address
/// does not fit: a certificate is not issued for a number.
fn hostname(name: &str) -> bool {
    name.len() <= 253
        && name.contains('.')
        && name.parse::<IpAddr>().is_err()
        && name.split('.').all(|label| {
            !label.is_empty() && label.len() <= 63 && !label.starts_with('-') && !label.ends_with('-') && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        })
}

/// Binds the address; if `[::]` fails (IPv6 is off on the machine), the same port
/// on all IPv4 addresses.
async fn bind(addr: &str) -> Result<TcpListener> {
    match TcpListener::bind(addr).await {
        Ok(listener) => Ok(listener),
        Err(e) if addr.starts_with("[::]:") => {
            let fallback = addr.replacen("[::]", "0.0.0.0", 1);
            TcpListener::bind(&fallback).await.with_context(|| format!("cannot listen on {addr} ({e}) or {fallback}"))
        }
        Err(e) => Err(e).with_context(|| format!("cannot listen on {addr}")),
    }
}

/// Connections that have already passed the TLS handshake, for `axum::serve`.
pub struct TlsListener {
    ready: mpsc::Receiver<(TlsStream<TcpStream>, SocketAddr)>,
    local: SocketAddr,
}

impl axum::serve::Listener for TlsListener {
    type Io = TlsStream<TcpStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            if let Some(ready) = self.ready.recv().await {
                return ready;
            }
            // Accepting stopped: nothing more to wait for.
            std::future::pending::<()>().await;
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        Ok(self.local)
    }
}

/// Brings up HTTPS with its own certificate and the redirect from 80.
#[allow(deprecated)] // the ring provider: see imap/tls.rs
pub async fn serve(app: Router, auto: Auto) -> Result<()> {
    std::fs::create_dir_all(&auto.cache).with_context(|| format!("cannot create {}", auto.cache.display()))?;
    let provider = Arc::new(rustls::crypto::ring::default_provider());

    let mut config = rustls_acme::AcmeConfig::new(&auto.domains)
        .contact(auto.contact.iter().map(|mail| format!("mailto:{mail}")))
        .cache(rustls_acme::caches::DirCache::new(auto.cache.clone()))
        .directory(&auto.directory);
    if let Some(path) = &auto.directory_ca {
        config = config.client_tls_config(Arc::new(client_trusting(path, provider.clone())?));
    }
    let mut state = config.state();
    let challenge = state.challenge_rustls_config();
    let mut ours = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .context("TLS: no protocol versions")?
        .with_no_client_auth()
        .with_cert_resolver(state.resolver());
    ours.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    let ours = Arc::new(ours);

    // Obtaining and renewing happen by themselves; here we only report on them.
    tokio::spawn(async move {
        while let Some(event) = state.next().await {
            match event {
                Ok(rustls_acme::EventOk::DeployedNewCert) => tracing::info!("certificate obtained and installed"),
                Ok(rustls_acme::EventOk::DeployedCachedCert) => tracing::info!("certificate loaded from cache"),
                Ok(other) => tracing::debug!("certificate: {other:?}"),
                Err(e) => tracing::warn!("certificate: {e}"),
            }
        }
    });

    if let Some(http) = &auto.http {
        let listener = bind(http).await?;
        let main = auto.domains[0].clone();
        let names = auto.domains.clone();
        let redirect = Router::new().fallback(move |headers: HeaderMap, uri: Uri| {
            let (main, names) = (main.clone(), names.clone());
            async move { to_https(&headers, &uri, &main, &names) }
        });
        tracing::info!("redirecting to https from http://{http}");
        tokio::spawn(async move {
            if let Err(e) = axum::serve(listener, redirect).await {
                tracing::warn!("https redirect stopped: {e}");
            }
        });
    }

    let tcp = bind(&auto.https).await?;
    let local = tcp.local_addr()?;
    let (send, ready) = mpsc::channel(256);
    tokio::spawn(accept(tcp, send, challenge, ours));
    tracing::info!("listening on https://{} (port {})", auto.domains[0], local.port());
    axum::serve(TlsListener { ready, local }, app.into_make_service_with_connect_info::<Peer>()).await?;
    Ok(())
}

/// Accepts connections and does each handshake separately: a slow one
/// does not hold the others. The issuer's check (`acme-tls/1`) gets its
/// answer and is closed: it is not a visitor.
async fn accept(tcp: TcpListener, send: mpsc::Sender<(TlsStream<TcpStream>, SocketAddr)>, challenge: Arc<ServerConfig>, ours: Arc<ServerConfig>) {
    loop {
        let (stream, addr) = match tcp.accept().await {
            Ok(accepted) => accepted,
            Err(e) => {
                tracing::debug!("accepting connection: {e}");
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };
        let (send, challenge, ours) = (send.clone(), challenge.clone(), ours.clone());
        tokio::spawn(async move {
            let handshake = async {
                let start = LazyConfigAcceptor::new(rustls::server::Acceptor::default(), stream).await?;
                if rustls_acme::is_tls_alpn_challenge(&start.client_hello()) {
                    let mut tls = start.into_stream(challenge).await?;
                    tls.shutdown().await.ok();
                    return Ok::<_, std::io::Error>(None);
                }
                Ok(Some(start.into_stream(ours).await?))
            };
            if let Ok(Ok(Some(tls))) = tokio::time::timeout(HANDSHAKE, handshake).await {
                send.send((tls, addr)).await.ok();
            }
        });
    }
}

/// The same address, but over https. The name comes from the request if it is ours, otherwise the main one.
fn to_https(headers: &HeaderMap, uri: &Uri, main: &str, names: &[String]) -> Response {
    let asked = headers.get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or("").split(':').next().unwrap_or("").to_ascii_lowercase();
    let host = if names.iter().any(|name| *name == asked) { asked.as_str() } else { main };
    let path = uri.path_and_query().map(|p| p.as_str()).unwrap_or("/");
    Redirect::permanent(&format!("https://{host}{path}")).into_response()
}

/// A TLS client to the issuer's directory that also trusts our own root.
fn client_trusting(path: &Path, provider: Arc<rustls::crypto::CryptoProvider>) -> Result<rustls::ClientConfig> {
    let pem = std::fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;
    let mut roots = rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
    for cert in rustls::pki_types::pem::PemObject::pem_slice_iter(&pem) {
        let cert: rustls::pki_types::CertificateDer<'static> = cert.context("the issuer's root cannot be read")?;
        roots.add(cert).context("the issuer's root was not accepted")?;
    }
    Ok(rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .context("TLS: no protocol versions")?
        .with_root_certificates(roots)
        .with_no_client_auth())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut out = HeaderMap::new();
        for (name, value) in pairs {
            out.insert(axum::http::HeaderName::from_bytes(name.as_bytes()).unwrap(), HeaderValue::from_str(value).unwrap());
        }
        out
    }

    #[test]
    fn a_foreign_peer_cannot_claim_to_be_anyone() {
        let spoof = [("x-forwarded-for", "203.0.113.9"), ("cf-connecting-ip", "203.0.113.9"), ("x-forwarded-proto", "http"), ("x-forwarded-host", "evil.test")];
        // A proxy on this same machine: we trust it, the headers stay as they are.
        let mut from_proxy = headers(&spoof);
        honest_headers(&mut from_proxy, "127.0.0.1".parse().unwrap(), false);
        assert_eq!(from_proxy.get("x-forwarded-for").unwrap(), "203.0.113.9");
        // A visitor directly: their headers are stripped, the address is the connection's.
        let mut direct = headers(&spoof);
        honest_headers(&mut direct, "198.51.100.7".parse().unwrap(), true);
        assert!(direct.get("x-forwarded-for").is_none() && direct.get("cf-connecting-ip").is_none() && direct.get("x-forwarded-host").is_none());
        assert_eq!(direct.get("x-real-ip").unwrap(), "198.51.100.7");
        assert_eq!(direct.get("x-forwarded-proto").unwrap(), "https");
        // IPv4 through an IPv6 socket: the same IPv4 address.
        let mut mapped = headers(&[]);
        honest_headers(&mut mapped, "::ffff:198.51.100.7".parse().unwrap(), false);
        assert_eq!(mapped.get("x-real-ip").unwrap(), "198.51.100.7");
        assert!(trusted("::1".parse().unwrap()) && trusted("::ffff:127.0.0.1".parse().unwrap()));
        assert!(private("10.1.2.3".parse().unwrap()) && private("172.17.0.2".parse().unwrap()) && private("fd00::1".parse().unwrap()));
        assert!(!private("198.51.100.7".parse().unwrap()) && !private("2001:db8::1".parse().unwrap()));
    }

    #[test]
    fn the_certificate_name_is_checked() {
        for good in ["mail.example.com", "a-b.example.co.uk", "xn--d1acufc.xn--p1ai"] {
            assert!(hostname(good), "{good}");
        }
        for bad in ["localhost", "127.0.0.1", "mail..example.com", "-mail.example.com", "mail_box.example.com", "mail.example.com/x", ""] {
            assert!(!hostname(bad), "{bad}");
        }
    }

    #[test]
    fn from_http_we_redirect_to_the_same_address_over_https() {
        let names = vec!["mail.example.com".to_string(), "post.example.com".to_string()];
        let go = |host: &str, path: &str| {
            let reply = to_https(&headers(&[("host", host)]), &path.parse().unwrap(), "mail.example.com", &names);
            (reply.status().as_u16(), reply.headers().get("location").unwrap().to_str().unwrap().to_string())
        };
        assert_eq!(go("post.example.com", "/u/abc?x=1"), (308, "https://post.example.com/u/abc?x=1".to_string()));
        assert_eq!(go("evil.test", "/login"), (308, "https://mail.example.com/login".to_string()), "a foreign name goes to the main one");
        assert_eq!(go("mail.example.com:80", "/"), (308, "https://mail.example.com/".to_string()));
    }
}
