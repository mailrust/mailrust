// SPDX-License-Identifier: AGPL-3.0-only
//! Antivirus: checking files with clamd.
//!
//! The client has no antivirus of its own and should not: virus databases are the business
//! of those who maintain them. If the server runs ClamAV, the client gives it
//! email files to check, over its own protocol, through a socket or over
//! the network. If not, the client works as before and says only what
//! can be seen from the file itself (`files.rs`).
//!
//! The whole file is checked as a stream (`INSTREAM`): nothing is written to disk
//! for the check, and the antivirus needs no access to the mail folder.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// How long we wait to connect to the antivirus.
const CONNECT: Duration = Duration::from_secs(3);

/// How long we wait for one file to be checked.
const SCAN: Duration = Duration::from_secs(40);

/// Files larger than this are not sent for checking: clamd has its own stream limit
/// (25 MB by default), and past it, it drops the connection without answering.
pub const MAX_BYTES: usize = 25 * 1024 * 1024;

/// The chunk a file is sent to the antivirus in.
const CHUNK: usize = 64 * 1024;

/// Where clamd listens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Address {
    /// `127.0.0.1:3310`
    Tcp(String),
    /// `/var/run/clamav/clamd.ctl`
    Unix(PathBuf),
}

impl std::fmt::Display for Address {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Tcp(address) => write!(out, "{address}"),
            Self::Unix(path) => write!(out, "{}", path.display()),
        }
    }
}

/// Parses the antivirus address as the person typed it: a socket path
/// (starts with a slash, optionally with `unix:`) or `host:port`.
pub fn parse_address(raw: &str) -> Result<Address> {
    let raw = raw.trim();
    let path = raw.strip_prefix("unix:").unwrap_or(raw);
    if path.starts_with('/') {
        anyhow::ensure!(!path.contains('\0') && path.len() < 108, "the socket path is too long");
        return Ok(Address::Unix(PathBuf::from(path)));
    }
    let rest = raw.strip_prefix("tcp:").unwrap_or(raw).trim_start_matches("//");
    let Some((host, port)) = rest.rsplit_once(':') else {
        bail!("a socket path or a host:port address is needed");
    };
    let named = !host.is_empty() && host.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '[' | ']' | ':'));
    anyhow::ensure!(named && port.parse::<u16>().is_ok_and(|port| port > 0), "a socket path or a host:port address is needed");
    Ok(Address::Tcp(rest.to_string()))
}

/// What the antivirus said about a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Found nothing.
    Clean,
    /// Found something, and this is what its database calls it.
    Infected(String),
    /// Did not check: the file is larger than the antivirus accepts.
    TooBig,
}

/// Reads clamd's answer to a stream check.
pub fn read_reply(reply: &str) -> Result<Verdict> {
    let reply = reply.trim_end_matches('\0').trim();
    if let Some(found) = reply.strip_suffix(" FOUND") {
        let name = found.rsplit_once(": ").map(|(_, name)| name).unwrap_or(found).trim();
        return Ok(Verdict::Infected(name.chars().take(120).collect()));
    }
    if reply.ends_with(": OK") || reply == "OK" {
        return Ok(Verdict::Clean);
    }
    if reply.to_lowercase().contains("size limit exceeded") {
        return Ok(Verdict::TooBig);
    }
    bail!("the antivirus answered something unclear: {}", reply.chars().take(120).collect::<String>())
}

/// One question and one answer: a command and, if needed, a body as a stream.
async fn talk<S: AsyncRead + AsyncWrite + Unpin>(mut stream: S, command: &[u8], body: Option<&[u8]>) -> Result<String> {
    stream.write_all(command).await?;
    if let Some(body) = body {
        for chunk in body.chunks(CHUNK) {
            stream.write_all(&(chunk.len() as u32).to_be_bytes()).await?;
            stream.write_all(chunk).await?;
        }
        stream.write_all(&0u32.to_be_bytes()).await?;
    }
    stream.flush().await?;

    let mut reply = Vec::new();
    let mut buffer = [0u8; 512];
    loop {
        let read = stream.read(&mut buffer).await?;
        if read == 0 {
            break;
        }
        reply.extend_from_slice(&buffer[..read]);
        // The answer ends with a zero byte; it never holds more than a couple of lines.
        if reply.contains(&0) || reply.len() > 4096 {
            break;
        }
    }
    Ok(String::from_utf8_lossy(&reply).trim_end_matches('\0').trim().to_string())
}

async fn ask(address: &Address, command: &[u8], body: Option<&[u8]>) -> Result<String> {
    let said = async {
        match address {
            Address::Tcp(target) => {
                let stream = tokio::time::timeout(CONNECT, tokio::net::TcpStream::connect(target.as_str()))
                    .await
                    .context("the antivirus does not answer")?
                    .context("could not connect to the antivirus")?;
                talk(stream, command, body).await
            }
            Address::Unix(path) => {
                let stream = tokio::time::timeout(CONNECT, tokio::net::UnixStream::connect(path))
                    .await
                    .context("the antivirus does not answer")?
                    .context("could not connect to the antivirus")?;
                talk(stream, command, body).await
            }
        }
    };
    tokio::time::timeout(SCAN, said).await.context("the antivirus did not answer in time")?
}

/// Who is there: the antivirus and database versions in one line. Also a check
/// that it is clamd answering at this address.
pub async fn version(address: &Address) -> Result<String> {
    let reply = ask(address, b"zVERSION\0", None).await?;
    anyhow::ensure!(reply.starts_with("ClamAV"), "it is not ClamAV answering at this address");
    Ok(reply.chars().take(160).collect())
}

/// Checks a file.
pub async fn scan(address: &Address, bytes: &[u8]) -> Result<Verdict> {
    if bytes.len() > MAX_BYTES {
        return Ok(Verdict::TooBig);
    }
    read_reply(&ask(address, b"zINSTREAM\0", Some(bytes)).await?)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The mark of an "infected" file for the antivirus stub in tests.
    const BAD: &[u8] = b"test-virus-here";

    /// A clamd stub: understands `zVERSION` and `zINSTREAM`, "finds a virus"
    /// in a stream with the mark. Returns the address and how many bytes it
    /// got in the last stream.
    async fn fake_clamd() -> (Address, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = Address::Tcp(listener.local_addr().unwrap().to_string());
        let seen = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = seen.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else { break };
                let count = count.clone();
                tokio::spawn(async move {
                    let mut command = Vec::new();
                    let mut byte = [0u8; 1];
                    while stream.read_exact(&mut byte).await.is_ok() && byte[0] != 0 {
                        command.push(byte[0]);
                    }
                    match command.as_slice() {
                        b"zVERSION" => {
                            let _ = stream.write_all(b"ClamAV 1.0.7/27421/Sat Oct 10 08:28:19 2026\0").await;
                        }
                        b"zINSTREAM" => {
                            let mut body = Vec::new();
                            loop {
                                let mut size = [0u8; 4];
                                if stream.read_exact(&mut size).await.is_err() {
                                    return;
                                }
                                let size = u32::from_be_bytes(size) as usize;
                                if size == 0 {
                                    break;
                                }
                                let mut chunk = vec![0u8; size];
                                if stream.read_exact(&mut chunk).await.is_err() {
                                    return;
                                }
                                body.extend_from_slice(&chunk);
                            }
                            count.store(body.len(), std::sync::atomic::Ordering::SeqCst);
                            let reply: &[u8] = if body.windows(BAD.len()).any(|part| part == BAD) {
                                b"stream: Win.Test.EICAR_HDB-1 FOUND\0"
                            } else {
                                b"stream: OK\0"
                            };
                            let _ = stream.write_all(reply).await;
                        }
                        _ => {
                            let _ = stream.write_all(b"UNKNOWN COMMAND\0").await;
                        }
                    }
                });
            }
        });
        (address, seen)
    }

    #[test]
    fn the_antivirus_address_reads_in_both_forms() {
        assert_eq!(parse_address(" /var/run/clamav/clamd.ctl ").unwrap(), Address::Unix("/var/run/clamav/clamd.ctl".into()));
        assert_eq!(parse_address("unix:/run/clamd.sock").unwrap(), Address::Unix("/run/clamd.sock".into()));
        assert_eq!(parse_address("127.0.0.1:3310").unwrap(), Address::Tcp("127.0.0.1:3310".into()));
        assert_eq!(parse_address("tcp://clamav.internal:3310").unwrap(), Address::Tcp("clamav.internal:3310".into()));
        assert_eq!(parse_address("[::1]:3310").unwrap(), Address::Tcp("[::1]:3310".into()));
        assert_eq!(parse_address("127.0.0.1:3310").unwrap().to_string(), "127.0.0.1:3310");
        for bad in ["", "clamd", "127.0.0.1", "127.0.0.1:0", "127.0.0.1:99999", "host name:3310", "http://x/y", ":3310", "a;rm -rf:3310"] {
            assert!(parse_address(bad).is_err(), "accepted: {bad:?}");
        }
    }

    #[test]
    fn the_antivirus_answer_reads() {
        assert_eq!(read_reply("stream: OK\0").unwrap(), Verdict::Clean);
        assert_eq!(read_reply("stream: Win.Test.EICAR_HDB-1 FOUND\0").unwrap(), Verdict::Infected("Win.Test.EICAR_HDB-1".into()));
        assert_eq!(read_reply("1: stream: Eicar-Signature FOUND").unwrap(), Verdict::Infected("Eicar-Signature".into()));
        assert_eq!(read_reply("INSTREAM size limit exceeded. ERROR\0").unwrap(), Verdict::TooBig);
        assert!(read_reply("").is_err());
        assert!(read_reply("UNKNOWN COMMAND").is_err());
        assert!(read_reply("stream: lstat() failed: No such file. ERROR").is_err());
    }

    #[tokio::test]
    async fn a_file_goes_to_the_antivirus_as_a_stream_and_the_verdict_comes_back() {
        let (address, seen) = fake_clamd().await;
        assert!(version(&address).await.unwrap().starts_with("ClamAV 1.0.7"));

        assert_eq!(scan(&address, b"just a pdf").await.unwrap(), Verdict::Clean);
        assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 10);

        // A large file in several chunks, and all of it arrived.
        let mut big = vec![7u8; CHUNK * 3 + 17];
        assert_eq!(scan(&address, &big).await.unwrap(), Verdict::Clean);
        assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), CHUNK * 3 + 17);

        // The mark on a chunk boundary is found: the antivirus has one stream.
        let at = CHUNK - 5;
        big[at..at + BAD.len()].copy_from_slice(BAD);
        assert_eq!(scan(&address, &big).await.unwrap(), Verdict::Infected("Win.Test.EICAR_HDB-1".into()));

        // An empty file is a file too.
        assert_eq!(scan(&address, b"").await.unwrap(), Verdict::Clean);
        // Over the limit: not sent at all.
        assert_eq!(scan(&address, &vec![0u8; MAX_BYTES + 1]).await.unwrap(), Verdict::TooBig);
    }

    #[tokio::test]
    async fn no_antivirus_is_an_error_not_a_verdict() {
        // A port nobody listens on.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = Address::Tcp(listener.local_addr().unwrap().to_string());
        drop(listener);
        assert!(scan(&address, b"x").await.is_err());
        assert!(version(&address).await.is_err());
        assert!(version(&Address::Unix("/nonexistent/clamd.ctl".into())).await.is_err());
    }
}
