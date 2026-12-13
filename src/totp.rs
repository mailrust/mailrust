// SPDX-License-Identifier: AGPL-3.0-only
//! The second sign-in factor: time-based one-time codes (RFC 6238).
//!
//! The mail password is the key to all the correspondence, and through it to resetting passwords
//! for everything else. One password is not enough here.
//!
//! We compute it ourselves. The standard requires HMAC-SHA1, not because it is more secure
//! but because every existing authenticator app is tied to SHA-1,
//! and a code computed differently simply will not show up in them. Here SHA-1 works as
//! the HMAC key, not to hash passwords: the known collision attacks do not carry over
//! to this scheme.
//!
//! Our own implementation, so as not to drag in a dependency tree for a hundred lines.
//! Correctness rests on the vectors from the RFC itself: they are in the tests below.

use anyhow::Result;

/// Code length. Six digits is what every authenticator shows.
const DIGITS: u32 = 6;

/// The time step. Thirty seconds is the standard's default.
const STEP: u64 = 30;

/// How much clock drift we forgive.
///
/// One window each way: a phone half a minute behind is an everyday
/// thing, while a wide window turns the code into an almost permanent password.
const DRIFT: i64 = 1;

// ── SHA-1 ────────────────────────────────────────────────────────────────

struct Sha1 {
    state: [u32; 5],
    buffer: Vec<u8>,
    length: u64,
}

impl Sha1 {
    fn new() -> Self {
        Self {
            state: [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0],
            buffer: Vec::with_capacity(64),
            length: 0,
        }
    }

    fn update(&mut self, data: &[u8]) {
        self.length += data.len() as u64;
        self.buffer.extend_from_slice(data);
        while self.buffer.len() >= 64 {
            let block: [u8; 64] = self.buffer[..64].try_into().unwrap();
            self.compress(&block);
            self.buffer.drain(..64);
        }
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 80];
        for (i, chunk) in block.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes(chunk.try_into().unwrap());
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }

        let [mut a, mut b, mut c, mut d, mut e] = self.state;

        for (i, word) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                _ => (b ^ c ^ d, 0xCA62C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*word);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }

        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
    }

    fn finish(mut self) -> [u8; 20] {
        let bits = self.length * 8;
        self.buffer.push(0x80);
        while self.buffer.len() % 64 != 56 {
            self.buffer.push(0);
        }
        let tail = bits.to_be_bytes();
        self.buffer.extend_from_slice(&tail);

        let blocks: Vec<[u8; 64]> = self
            .buffer
            .chunks_exact(64)
            .map(|c| c.try_into().unwrap())
            .collect();
        self.buffer.clear();
        for block in blocks {
            self.compress(&block);
        }

        let mut out = [0u8; 20];
        for (i, word) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }
}

fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h = Sha1::new();
    h.update(data);
    h.finish()
}

fn hmac_sha1(key: &[u8], message: &[u8]) -> [u8; 20] {
    let mut block = [0u8; 64];
    if key.len() > 64 {
        block[..20].copy_from_slice(&sha1(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }

    let mut inner = Sha1::new();
    inner.update(&block.map(|b| b ^ 0x36));
    inner.update(message);
    let inner = inner.finish();

    let mut outer = Sha1::new();
    outer.update(&block.map(|b| b ^ 0x5c));
    outer.update(&inner);
    outer.finish()
}

// ── Base32 ───────────────────────────────────────────────────────────────

const ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

/// The secret is shown to the person and typed by hand, hence base32: it has
/// no pairs like "0" and "O" that get confused when copying.
pub fn base32_encode(data: &[u8]) -> String {
    let mut out = String::new();
    let mut buffer = 0u16;
    let mut bits = 0u32;

    for byte in data {
        buffer = (buffer << 8) | *byte as u16;
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(ALPHABET[((buffer >> bits) & 0x1f) as usize] as char);
        }
    }
    if bits > 0 {
        out.push(ALPHABET[((buffer << (5 - bits)) & 0x1f) as usize] as char);
    }
    out
}

pub fn base32_decode(text: &str) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut buffer = 0u16;
    let mut bits = 0u32;

    for ch in text.chars().filter(|c| !c.is_whitespace() && *c != '=') {
        let up = ch.to_ascii_uppercase() as u8;
        let value = ALPHABET
            .iter()
            .position(|c| *c == up)
            .ok_or_else(|| anyhow::anyhow!("a stray character in the secret"))?;
        buffer = (buffer << 5) | value as u16;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
        }
    }
    Ok(out)
}

// ── The codes themselves ──────────────────────────────────────────────────────

/// A new secret: 20 random bytes, the size RFC 4226 recommends.
pub fn new_secret() -> Result<String> {
    let mut bytes = [0u8; 20];
    getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("no randomness: {e}"))?;
    Ok(base32_encode(&bytes))
}

fn code_at(secret: &[u8], counter: u64) -> u32 {
    let mac = hmac_sha1(secret, &counter.to_be_bytes());

    // Truncation per RFC 4226: the low four bits say where to take
    // the four result bytes from.
    let offset = (mac[19] & 0x0f) as usize;
    let value = u32::from_be_bytes(mac[offset..offset + 4].try_into().unwrap()) & 0x7fff_ffff;
    value % 10u32.pow(DIGITS)
}

/// The code for a given moment: tests check it against the standard's samples.
#[cfg(test)]
pub fn current(secret_base32: &str, now: u64) -> Result<String> {
    let secret = base32_decode(secret_base32)?;
    anyhow::ensure!(!secret.is_empty(), "empty secret");
    Ok(format!("{:0width$}", code_at(&secret, now / STEP), width = DIGITS as usize))
}

/// Checks an entered code allowing for clock drift.
///
/// The comparison is character by character and to the end: stopping at the first mismatch
/// would reveal the correct part of the code through timing.
pub fn verify(secret_base32: &str, input: &str, now: u64) -> bool {
    let digits: String = input.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.len() != DIGITS as usize {
        return false;
    }

    let Ok(secret) = base32_decode(secret_base32) else {
        return false;
    };
    if secret.is_empty() {
        return false;
    }

    let step = (now / STEP) as i64;
    let mut matched = false;
    for shift in -DRIFT..=DRIFT {
        let counter = (step + shift).max(0) as u64;
        let expected = format!("{:0width$}", code_at(&secret, counter), width = DIGITS as usize);
        let mut same = expected.len() == digits.len();
        for (a, b) in expected.bytes().zip(digits.bytes()) {
            same &= a == b;
        }
        matched |= same;
    }
    matched
}

/// The link for the authenticator: this is what is encoded into the QR.
pub fn provisioning_url(secret: &str, login: &str, issuer: &str) -> String {
    let esc = |s: &str| {
        s.chars()
            .map(|c| match c {
                'a'..='z' | 'A'..='Z' | '0'..='9' | '-' | '_' | '.' | '@' => c.to_string(),
                ' ' => "%20".to_string(),
                other => format!("%{:02X}", other as u32),
            })
            .collect::<String>()
    };
    format!(
        "otpauth://totp/{}:{}?secret={}&issuer={}&digits={}&period={}",
        esc(issuer),
        esc(login),
        secret,
        esc(issuer),
        DIGITS,
        STEP
    )
}

/// Backup codes in case the phone is lost.
///
/// Without them a lost phone means lost mail: there would be nobody to
/// restore access.
pub fn recovery_codes(count: usize) -> Result<Vec<String>> {
    let mut codes = Vec::with_capacity(count);
    for _ in 0..count {
        let mut bytes = [0u8; 5];
        getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("no randomness: {e}"))?;
        let text = base32_encode(&bytes);
        codes.push(format!("{}-{}", &text[..4], &text[4..8]));
    }
    Ok(codes)
}

/// Brings a code to the form it is stored in: without separators and
/// case. The person types it by hand, and people type differently.
pub fn normalize_recovery(input: &str) -> String {
    input
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

pub fn seconds_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha1_matches_the_reference() {
        assert_eq!(
            hex::encode(sha1(b"abc")),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
        assert_eq!(
            hex::encode(sha1(b"")),
            "da39a3ee5e6b4b0d3255bfef95601890afd80709"
        );
        // Longer than a block: this catches mistakes in padding and in the length counter.
        let long = "a".repeat(1000);
        assert_eq!(
            hex::encode(sha1(long.as_bytes())),
            "291e9a6c66994949b57ba5e650361e98fc36b1ba"
        );
    }

    #[test]
    fn hmac_matches_rfc2202() {
        assert_eq!(
            hex::encode(hmac_sha1(&[0x0b; 20], b"Hi There")),
            "b617318655057264e28bc0b6fb378c8ef146be00"
        );
        assert_eq!(
            hex::encode(hmac_sha1(b"Jefe", b"what do ya want for nothing?")),
            "effcdf6ae5eb2fa2d27416d5f184df9c259a7c79"
        );
        // A key longer than a block is a separate branch, easy to break unnoticed.
        assert_eq!(
            hex::encode(hmac_sha1(
                &[0xaa; 80],
                b"Test Using Larger Than Block-Size Key - Hash Key First"
            )),
            "aa4ae5e15272d00e95705637ce8a3b55ed402112"
        );
    }

    #[test]
    fn codes_match_the_rfc6238_vectors() {
        // The RFC's secret is the string "12345678901234567890" in base32.
        let secret = base32_encode(b"12345678901234567890");

        // Time and the expected code: the table from the standard's appendix B,
        // truncated to six digits.
        for (time, expected) in [
            (59u64, "287082"),
            (1111111109, "081804"),
            (1111111111, "050471"),
            (1234567890, "005924"),
            (2000000000, "279037"),
        ] {
            assert_eq!(current(&secret, time).unwrap(), expected, "time {time}");
        }
    }

    #[test]
    fn the_check_forgives_the_neighbouring_window_but_no_further() {
        let secret = base32_encode(b"12345678901234567890");
        let now = 1111111109u64;
        let code = current(&secret, now).unwrap();

        assert!(verify(&secret, &code, now));
        assert!(verify(&secret, &code, now + 30), "a minute ago still counts");
        assert!(!verify(&secret, &code, now + 120), "an old code does not pass");
        assert!(!verify(&secret, "000000", now + 3));
    }

    #[test]
    fn base32_goes_there_and_back() {
        let data = b"\x00\xff\x10\x20\x30\x40\x50";
        assert_eq!(base32_decode(&base32_encode(data)).unwrap(), data);
        assert!(base32_decode("not base32!").is_err());
    }

    #[test]
    fn a_backup_code_is_recognised_however_it_was_typed() {
        assert_eq!(normalize_recovery("a2c4-x7k9"), "A2C4X7K9");
        assert_eq!(normalize_recovery(" A2C4 X7K9 "), "A2C4X7K9");
    }
}
