// SPDX-License-Identifier: AGPL-3.0-only
//! Passkeys: sign-in without a password by the WebAuthn standard.
//!
//! A password can be spied on, guessed, or lured out by a fake page.
//! A passkey is a key pair whose private half never leaves
//! the person's device: a phone, a laptop or a hardware key signs
//! our challenge after a fingerprint or the device PIN. Faking the page
//! is useless: the device signs the address it is on, and
//! will not present our key to a foreign address.
//!
//! Here is the check of what the browser sent: when adding a key and
//! when signing in. We take the device's word for nothing except its
//! public key: the page address, our challenge, our site name and the signature
//! are checked every time.
//!
//! Keys of two kinds are accepted. ES256 is a signature on the P-256 curve: it
//! is supported by phones, Apple laptops and hardware keys. RS256 is an RSA
//! signature: only it is supported by Windows Hello on some computers, and that is
//! half of the workstations in any office. Both libraries are already in the build.
//! Information about the device maker (attestation) is not
//! requested: it does not matter to us whose key it is; what matters is that the person,
//! having signed in, added it themselves.

use std::collections::HashMap;
use std::sync::Mutex;

use anyhow::{Context, Result, anyhow, bail, ensure};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use p256::ecdsa::{Signature, VerifyingKey, signature::Verifier};
use sha2::{Digest, Sha256};

/// A signature on the P-256 curve.
pub const ES256: i64 = -7;

/// An RSA signature (PKCS#1 v1.5) with SHA-256.
pub const RS256: i64 = -257;

/// The key kinds we accept, in order of preference: that is how we
/// name them to the device.
pub const KINDS: [i64; 2] = [ES256, RS256];

/// The person was at the device (pressed, touched the sensor).
const PRESENT: u8 = 0x01;

/// The device itself checked that it is them: a fingerprint, a face or a PIN.
const VERIFIED: u8 = 0x04;

/// The device data contains a description of the key just created.
const ATTESTED: u8 = 0x40;

/// How long a challenge lives: as long as a person may look at the
/// "touch the sensor" window.
const CHALLENGE_TTL: i64 = 300;

/// How many accepted answers we remember at once. There are never more: an answer
/// is accepted after our signature is checked, and failures lock the address.
const USED_MAX: usize = 10_000;

/// The start of a P-256 public key as the browser gives it (SPKI): after these
/// bytes come the 65 bytes of the curve point itself.
const SPKI_P256: [u8; 26] = [
    0x30, 0x59, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x03, 0x42, 0x00,
];

/// What marks a SHA-256 digest in an RSA signature (DigestInfo from PKCS#1).
const SHA256_INFO: [u8; 19] = [0x30, 0x31, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01, 0x05, 0x00, 0x04, 0x20];

/// A shorter RSA key is not accepted: 1024 bits are cracked today.
const RSA_MIN_BYTES: usize = 256;

/// A public key is never longer for either of the two kinds (RSA at
/// 4096 bits is 550 bytes); the rest is garbage there is no point parsing.
const SPKI_MAX: usize = 1024;

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// Who we are for the device: the address of the page where the button is pressed, and
/// the name of the site the key is bound to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Party {
    /// `https://mailrust.com`
    pub origin: String,
    /// `mailrust.com`
    pub rp_id: String,
}

impl Party {
    /// From the client's address. On the stand the address is a number, and the browser
    /// will not bind a key to a number: there the relying party is set separately
    /// (`MAILRUST_PASSKEY_ORIGIN`).
    pub fn ours() -> Party {
        let origin = std::env::var("MAILRUST_PASSKEY_ORIGIN")
            .ok()
            .map(|origin| origin.trim().trim_end_matches('/').to_string())
            .filter(|origin| !origin.is_empty())
            .unwrap_or_else(crate::outreach::public_base);
        Party::of(&origin)
    }

    pub fn of(origin: &str) -> Party {
        let origin = origin.trim().trim_end_matches('/').to_string();
        let host = origin.split_once("://").map(|(_, rest)| rest).unwrap_or(&origin);
        let host = host.split('/').next().unwrap_or(host);
        // The port does not belong to the site name: the key is bound to the name.
        let rp_id = match host.rsplit_once(':') {
            Some((name, port)) if port.chars().all(|c| c.is_ascii_digit()) && !name.is_empty() => name,
            _ => host,
        };
        Party { rp_id: rp_id.to_ascii_lowercase(), origin }
    }
}

/// What the device calls the person. Not the name: a name can change, while the key
/// stays with the same person.
pub fn handle_of(user_id: i64) -> String {
    format!("mailrust-user-{user_id}")
}

// ── Challenges ──────────────────────────────────────────────────────────

/// Challenges we are waiting for a signature on.
///
/// The server does not store the challenge itself: the challenge token carries it together with
/// the deadline and the recipient, sealed with our signature. A challenge is issued even without
/// signing in (on the sign-in page), and if we stored what was issued, requests could
/// push real people's challenges out of memory. We remember only the tokens
/// whose answer was already accepted: the same challenge is not good a second time.
pub struct Challenges {
    /// The token signing key: each start has its own: after a restart
    /// the "touch the sensor" window has to be opened again anyway.
    key: [u8; 32],
    /// The signatures of accepted tokens and the hour after which they can be forgotten.
    used: Mutex<HashMap<String, i64>>,
}

fn random(bytes: usize) -> Result<String> {
    let mut raw = vec![0u8; bytes];
    getrandom::fill(&mut raw).map_err(|e| anyhow!("random bytes were not obtained: {e}"))?;
    Ok(B64.encode(raw))
}

/// A comparison that does not hint through timing at which byte it diverged.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

impl Challenges {
    pub fn new() -> Result<Self> {
        let mut key = [0u8; 32];
        getrandom::fill(&mut key).map_err(|e| anyhow!("random bytes were not obtained: {e}"))?;
        Ok(Challenges { key, used: Mutex::new(HashMap::new()) })
    }

    fn seal(&self, body: &str) -> String {
        crate::hooks::sign(&self.key, body.as_bytes())
    }

    /// Issues a challenge. Returns the challenge token (the browser returns it together with
    /// the answer) and the challenge itself. `user_id` says to whom it is issued: when adding a key,
    /// to the signed-in person, when signing in, to nobody.
    pub fn issue(&self, user_id: Option<i64>) -> Result<(String, String)> {
        let challenge = random(32)?;
        let body = format!("{}.{}.{challenge}", now() + CHALLENGE_TTL, user_id.unwrap_or(0));
        Ok((format!("{body}.{}", self.seal(&body)), challenge))
    }

    /// Gives a challenge by token, once: a second answer to the same challenge
    /// will not be accepted. A foreign challenge (issued to another person), an expired one
    /// and one not signed by us are not given.
    pub fn take(&self, token: &str, user_id: Option<i64>) -> Option<String> {
        let (body, seal) = token.trim().rsplit_once('.')?;
        if !same(seal.as_bytes(), self.seal(body).as_bytes()) {
            return None;
        }
        let mut parts = body.splitn(3, '.');
        let (expires, owner, challenge) = (parts.next()?.parse::<i64>().ok()?, parts.next()?.parse::<i64>().ok()?, parts.next()?);
        let now = now();
        if expires <= now || owner != user_id.unwrap_or(0) {
            return None;
        }
        let mut used = self.used.lock().ok()?;
        used.retain(|_, until| *until > now);
        if used.contains_key(seal) || used.len() >= USED_MAX {
            return None;
        }
        used.insert(seal.to_string(), expires);
        Some(challenge.to_string())
    }
}

// ── Parsing what was sent ───────────────────────────────────────────────

#[derive(serde::Deserialize)]
struct ClientData {
    #[serde(rename = "type")]
    kind: String,
    challenge: String,
    origin: String,
    /// The page with the button was embedded in a foreign one.
    #[serde(default, rename = "crossOrigin")]
    cross_origin: bool,
}

/// Checks that the browser signed exactly ours: that kind of action, our
/// challenge and our page.
fn check_client(party: &Party, raw: &[u8], kind: &str, challenge: &str) -> Result<()> {
    let data: ClientData = serde_json::from_slice(raw).context("the browser data was not parsed")?;
    ensure!(data.kind == kind, "an answer to the wrong action: {}", data.kind);
    ensure!(data.challenge == challenge, "an answer not to our challenge");
    ensure!(data.origin == party.origin, "the answer was given on another page: {}", data.origin);
    ensure!(!data.cross_origin, "the page was embedded in a foreign one");
    Ok(())
}

/// What the device reported about itself: which site the key is for, whether the person was there, and
/// how many times the key was already used.
struct Device {
    flags: u8,
    count: u32,
}

fn check_device(party: &Party, raw: &[u8]) -> Result<Device> {
    ensure!(raw.len() >= 37, "the device data is shorter than required");
    let ours = Sha256::digest(party.rp_id.as_bytes());
    ensure!(raw[..32] == ours[..], "the key is bound to another site");
    let flags = raw[32];
    ensure!(flags & PRESENT != 0, "the device did not confirm that the person is present");
    // A passkey replaces both the password and the second step, so a single
    // "pressed the button" is not enough: the device must recognise the person itself.
    ensure!(flags & VERIFIED != 0, "the device did not verify the person");
    Ok(Device { flags, count: u32::from_be_bytes([raw[33], raw[34], raw[35], raw[36]]) })
}

/// The id of the key just created, from the device data: after
/// the counter come 16 bytes about the model, the id length and the id itself.
fn created_cred(raw: &[u8]) -> Result<&[u8]> {
    ensure!(raw.len() >= 55, "the device data has no created key");
    let len = usize::from(u16::from_be_bytes([raw[53], raw[54]]));
    ensure!((1..=1023).contains(&len) && raw.len() >= 55 + len, "the key id has the wrong length");
    Ok(&raw[55..55 + len])
}

/// A public key ready to verify a signature.
enum Key {
    Curve(VerifyingKey),
    Rsa(rsa::PublicKey),
}

/// Parses a public key in the form the browser gives it (SPKI).
fn key_of(algorithm: i64, spki: &[u8]) -> Result<Key> {
    ensure!(spki.len() <= SPKI_MAX, "the public key is longer than allowed");
    match algorithm {
        ES256 => {
            ensure!(spki.len() == SPKI_P256.len() + 65 && spki[..SPKI_P256.len()] == SPKI_P256, "the public key is not on the P-256 curve");
            let point = &spki[SPKI_P256.len()..];
            ensure!(point[0] == 0x04, "the public key is written in an unknown form");
            Ok(Key::Curve(VerifyingKey::from_sec1_bytes(point).map_err(|_| anyhow!("the public key does not lie on the curve"))?))
        }
        RS256 => {
            use rsa::pkcs8::DecodePublicKey;
            use rsa::traits::PublicKeyParts;
            let key = rsa::PublicKey::from_public_key_der(spki).map_err(|_| anyhow!("the RSA public key cannot be read"))?;
            ensure!(key.size() >= RSA_MIN_BYTES, "the RSA key is shorter than 2048 bits");
            Ok(Key::Rsa(key))
        }
        other => bail!("a key of the wrong kind: {other}"),
    }
}

impl Key {
    fn verify(&self, signed: &[u8], signature: &[u8]) -> Result<()> {
        match self {
            Key::Curve(key) => {
                let signature = Signature::from_slice(&raw_signature(signature)?).map_err(|_| anyhow!("the signature cannot be read"))?;
                key.verify(signed, &signature).map_err(|_| anyhow!("the signature does not verify"))
            }
            Key::Rsa(key) => {
                let scheme = rsa::Pkcs1v15Sign { hash_len: Some(32), prefix: SHA256_INFO.to_vec().into_boxed_slice() };
                key.verify(scheme, &Sha256::digest(signed), signature).map_err(|_| anyhow!("the signature does not verify"))
            }
        }
    }
}

/// A curve signature from the "two numbers in an envelope" form (DER) into two numbers
/// in a row of 32 bytes each, as the verification expects it.
fn raw_signature(der: &[u8]) -> Result<[u8; 64]> {
    fn number(rest: &[u8]) -> Result<(&[u8], &[u8])> {
        ensure!(rest.len() >= 2 && rest[0] == 0x02, "the signature has no number");
        let len = rest[1] as usize;
        ensure!((1..=33).contains(&len) && rest.len() >= 2 + len, "a signature number has the wrong length");
        Ok((&rest[2..2 + len], &rest[2 + len..]))
    }
    ensure!(der.len() >= 8 && der[0] == 0x30, "the signature is not written as an envelope");
    // The envelope length is one byte: a P-256 signature is shorter than 128 bytes.
    ensure!(der[1] as usize == der.len() - 2, "the signature length does not match");
    let (r, rest) = number(&der[2..])?;
    let (s, rest) = number(rest)?;
    ensure!(rest.is_empty(), "there is something extra after the signature");

    let mut out = [0u8; 64];
    for (number, place) in [(r, 0usize), (s, 32usize)] {
        // A leading zero is put so that the number is not taken as negative.
        let number = if number.len() == 33 {
            ensure!(number[0] == 0, "a signature number is longer than allowed");
            &number[1..]
        } else {
            number
        };
        out[place + 32 - number.len()..place + 32].copy_from_slice(number);
    }
    Ok(out)
}

// ── Checks ──────────────────────────────────────────────────────────────

/// A new key: what the browser sent after "add a key". Returns
/// the public key for storage and the device counter.
///
/// `cred_id` is the key id as the page named it; it must
/// match what the device itself wrote into its data.
pub fn check_registration(party: &Party, challenge: &str, cred_id: &str, client_data: &[u8], device_data: &[u8], spki: &[u8], algorithm: i64) -> Result<(String, u32)> {
    check_client(party, client_data, "webauthn.create", challenge)?;
    let device = check_device(party, device_data)?;
    ensure!(device.flags & ATTESTED != 0, "the device data has no created key");
    ensure!(B64.encode(created_cred(device_data)?) == cred_id.trim().trim_end_matches('='), "the key id is not the one the device named");
    key_of(algorithm, spki)?;
    Ok((B64.encode(spki), device.count))
}

/// Sign-in: the device's signature under our challenge. Returns the new device
/// counter.
#[allow(clippy::too_many_arguments)]
pub fn check_assertion(
    party: &Party,
    challenge: &str,
    algorithm: i64,
    public_key: &str,
    stored_count: u32,
    client_data: &[u8],
    device_data: &[u8],
    signature: &[u8],
) -> Result<u32> {
    check_client(party, client_data, "webauthn.get", challenge)?;
    let device = check_device(party, device_data)?;

    let key = key_of(algorithm, &B64.decode(public_key).context("the stored key cannot be read")?)?;
    // What is signed: the device data and the digest of the browser data, in a row.
    let mut signed = device_data.to_vec();
    signed.extend_from_slice(&Sha256::digest(client_data));
    key.verify(&signed, signature)?;

    // A key copy's counter lags behind the real one. Many devices do not
    // keep it at all (always zero): then there is nothing to compare.
    if device.count != 0 || stored_count != 0 {
        ensure!(device.count > stored_count, "the key counter went backwards: looks like a copy of the key");
    }
    Ok(device.count)
}

/// Bytes from the form the page sends them in.
pub fn decode(text: &str) -> Result<Vec<u8>> {
    B64.decode(text.trim().trim_end_matches('=')).context("what was sent cannot be read")
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use p256::SecretKey;
    use p256::ecdsa::{SigningKey, signature::Signer};
    use p256::elliptic_curve::Generate;
    use p256::elliptic_curve::sec1::ToSec1Point;

    /// A device with a key, in software, for tests: it does the same as
    /// a phone or a hardware key.
    pub struct Token {
        signing: SigningKey,
        point: Vec<u8>,
        cred: Vec<u8>,
        pub count: u32,
    }

    impl Token {
        pub fn new() -> Self {
            let secret = SecretKey::generate_from_rng(&mut rand::rng());
            let point = secret.public_key().to_sec1_point(false).as_bytes().to_vec();
            let mut cred = vec![0u8; 16];
            getrandom::fill(&mut cred).unwrap();
            Token { signing: SigningKey::from_slice(&secret.to_bytes()).unwrap(), point, cred, count: 0 }
        }

        /// The public key as the browser gives it.
        pub fn spki(&self) -> Vec<u8> {
            [&SPKI_P256[..], &self.point[..]].concat()
        }

        /// The key id as the page names it.
        pub fn cred_id(&self) -> String {
            B64.encode(&self.cred)
        }

        /// The device data at sign-in: the site, the flags, the counter.
        pub fn device_data(&self, rp_id: &str, flags: u8) -> Vec<u8> {
            let mut out = Sha256::digest(rp_id.as_bytes()).to_vec();
            out.push(flags);
            out.extend_from_slice(&self.count.to_be_bytes());
            out
        }

        /// The device data about the key just created: on top of the previous,
        /// the model (zeros), the key id and the key itself in the device's format.
        pub fn created(&self, rp_id: &str, flags: u8) -> Vec<u8> {
            let mut out = self.device_data(rp_id, flags | ATTESTED);
            out.extend_from_slice(&[0u8; 16]);
            out.extend_from_slice(&(self.cred.len() as u16).to_be_bytes());
            out.extend_from_slice(&self.cred);
            // We do not parse the key in the device's format (COSE): the browser gives it.
            out.extend_from_slice(&[0xa5, 0x01, 0x02, 0x03, 0x26, 0x20, 0x01, 0x21, 0x58, 0x20]);
            out.extend_from_slice(&self.point[1..33]);
            out.extend_from_slice(&[0x22, 0x58, 0x20]);
            out.extend_from_slice(&self.point[33..]);
            out
        }

        pub fn client_data(kind: &str, challenge: &str, origin: &str) -> Vec<u8> {
            serde_json::json!({ "type": kind, "challenge": challenge, "origin": origin, "crossOrigin": false }).to_string().into_bytes()
        }

        /// The signature under the data, as an envelope, the way devices send it.
        pub fn sign(&self, device_data: &[u8], client_data: &[u8]) -> Vec<u8> {
            let mut signed = device_data.to_vec();
            signed.extend_from_slice(&Sha256::digest(client_data));
            let signature: Signature = self.signing.sign(&signed);
            der_of(&signature.to_bytes())
        }
    }

    /// Two numbers in a row, into an envelope (DER).
    fn der_of(raw: &[u8]) -> Vec<u8> {
        let number = |bytes: &[u8]| {
            let mut bytes = bytes.to_vec();
            while bytes.len() > 1 && bytes[0] == 0 && bytes[1] & 0x80 == 0 {
                bytes.remove(0);
            }
            if bytes[0] & 0x80 != 0 {
                bytes.insert(0, 0);
            }
            [&[0x02, bytes.len() as u8][..], &bytes[..]].concat()
        };
        let body = [number(&raw[..32]), number(&raw[32..])].concat();
        [&[0x30, body.len() as u8][..], &body[..]].concat()
    }

    fn party() -> Party {
        Party::of("https://mailrust.test")
    }

    const BOTH: u8 = PRESENT | VERIFIED;

    #[test]
    fn the_relying_party_is_read_from_the_client_address() {
        assert_eq!(Party::of("https://mailrust.com/"), Party { origin: "https://mailrust.com".into(), rp_id: "mailrust.com".into() });
        assert_eq!(Party::of("http://localhost:8499"), Party { origin: "http://localhost:8499".into(), rp_id: "localhost".into() });
        assert_eq!(Party::of("https://Mail.Example.org:8443").rp_id, "mail.example.org");
        assert_eq!(handle_of(7), "mailrust-user-7");
    }

    #[test]
    fn a_challenge_is_given_once_and_only_to_its_own() {
        let held = Challenges::new().unwrap();
        let (token, challenge) = held.issue(Some(7)).unwrap();
        assert!(challenge.len() >= 40 && token.ends_with(&held.seal(token.rsplit_once('.').unwrap().0)));
        // A challenge issued to a signed-in person is not given to another person or to the sign-in page…
        assert_eq!(held.take(&token, Some(8)), None);
        assert_eq!(held.take(&token, None), None);
        // …but to its own, once.
        assert_eq!(held.take(&token, Some(7)).as_deref(), Some(challenge.as_str()));
        assert_eq!(held.take(&token, Some(7)), None, "the same challenge is not given a second time");

        let (token, challenge) = held.issue(None).unwrap();
        assert_eq!(held.take(&token, Some(7)), None, "a sign-in page challenge does not fit a signed-in person");
        assert_eq!(held.take(&token, None).as_deref(), Some(challenge.as_str()));
        assert_eq!(held.take(&token, None), None);
        for junk in ["", "no such", "1.0.abc", "1.0.abc.", "...", "9999999999.0.abc.00"] {
            assert_eq!(held.take(junk, None), None, "{junk}");
        }

        // The token is sealed: its recipient or deadline cannot be rewritten.
        let (token, _) = held.issue(Some(7)).unwrap();
        assert_eq!(held.take(&token.replacen(".7.", ".8.", 1), Some(8)), None);
        let (expires, rest) = token.split_once('.').unwrap();
        assert_eq!(held.take(&format!("{}.{rest}", expires.parse::<i64>().unwrap() + 600), Some(7)), None);
        // A token from another start (another signing key) is not good.
        assert_eq!(Challenges::new().unwrap().take(&token, Some(7)), None);

        // An expired challenge is not accepted, even one sealed by us.
        let body = format!("{}.0.{}", now() - 1, random(32).unwrap());
        assert_eq!(held.take(&format!("{body}.{}", held.seal(&body)), None), None);

        // Accepted answers are remembered until their deadline, and not without a limit.
        held.used.lock().unwrap().insert("old".into(), now() - 1);
        let (token, _) = held.issue(None).unwrap();
        assert!(held.take(&token, None).is_some());
        assert!(!held.used.lock().unwrap().contains_key("old"), "an expired record is forgotten");
        for n in 0..USED_MAX {
            held.used.lock().unwrap().insert(format!("taken-{n}"), now() + 60);
        }
        let (token, _) = held.issue(None).unwrap();
        assert_eq!(held.take(&token, None), None, "the memory is full: the answer is not accepted rather than pushing out someone else's");
        assert!(same(b"abc", b"abc") && !same(b"abc", b"abd") && !same(b"abc", b"ab"));
    }

    #[test]
    fn a_new_key_is_accepted_only_with_our_challenge_on_our_page() {
        let (party, token) = (party(), Token::new());
        let (cred, spki) = (token.cred_id(), token.spki());
        let device = token.created(&party.rp_id, BOTH);
        let client = Token::client_data("webauthn.create", "challenge", &party.origin);
        let (key, count) = check_registration(&party, "challenge", &cred, &client, &device, &spki, ES256).unwrap();
        assert_eq!((B64.decode(&key).unwrap(), count), (spki.clone(), 0));

        let refused = |cred: &str, client: &[u8], device: &[u8], spki: &[u8], alg: i64| check_registration(&party, "challenge", cred, client, device, spki, alg).is_err();
        assert!(refused(&cred, &Token::client_data("webauthn.get", "challenge", &party.origin), &device, &spki, ES256), "the wrong action");
        assert!(refused(&cred, &Token::client_data("webauthn.create", "other", &party.origin), &device, &spki, ES256), "a foreign challenge");
        assert!(refused(&cred, &Token::client_data("webauthn.create", "challenge", "https://mailrust.test.evil.example"), &device, &spki, ES256), "a foreign page");
        let framed = serde_json::json!({ "type": "webauthn.create", "challenge": "challenge", "origin": party.origin, "crossOrigin": true }).to_string();
        assert!(refused(&cred, framed.as_bytes(), &device, &spki, ES256), "the page is embedded in a foreign one");
        assert!(refused(&cred, &client, &token.created("evil.example", BOTH), &spki, ES256), "a key for another site");
        assert!(refused(&cred, &client, &token.created(&party.rp_id, 0), &spki, ES256), "the person was not present");
        assert!(refused(&cred, &client, &token.created(&party.rp_id, PRESENT), &spki, ES256), "the device did not verify the person");
        // The key id is taken from the device's words, not the page's.
        assert!(refused("AAAA", &client, &device, &spki, ES256), "the id is not the one the device named");
        assert!(refused(&cred, &client, &token.device_data(&party.rp_id, BOTH), &spki, ES256), "the data has no created key");
        assert!(refused(&cred, &client, &device[..60], &spki, ES256), "the data is cut at the key id");
        assert!(refused(&cred, &client, &device, &spki, RS256), "a curve key named an RSA key");
        assert!(refused(&cred, &client, &device, &spki, -8), "a kind we do not accept");
        assert!(refused(&cred, &client, &device, &spki[1..], ES256), "the key is cut");
        let mut off_curve = spki.clone();
        off_curve[40] ^= 0xff;
        assert!(refused(&cred, &client, &device, &off_curve, ES256), "the point is not on the curve");
        assert!(refused(&cred, b"not json", &device, &spki, ES256) && refused(&cred, &client, &device[..20], &spki, ES256));
        assert!(refused(&cred, &client, &device, &vec![0x30; SPKI_MAX + 1], RS256), "the key is longer than allowed");
    }

    #[test]
    fn a_key_sign_in_checks_the_signature_challenge_page_and_person() {
        let (party, mut token) = (party(), Token::new());
        let created = Token::client_data("webauthn.create", "c0", &party.origin);
        let (key, _) = check_registration(&party, "c0", &token.cred_id(), &created, &token.created(&party.rp_id, BOTH), &token.spki(), ES256).unwrap();

        token.count = 5;
        let device = token.device_data(&party.rp_id, BOTH);
        let client = Token::client_data("webauthn.get", "c1", &party.origin);
        let signature = token.sign(&device, &client);
        assert_eq!(check_assertion(&party, "c1", ES256, &key, 0, &client, &device, &signature).unwrap(), 5);

        let refused =
            |challenge: &str, key: &str, stored: u32, client: &[u8], device: &[u8], signature: &[u8]| check_assertion(&party, challenge, ES256, key, stored, client, device, signature).is_err();
        assert!(refused("c2", &key, 0, &client, &device, &signature), "a signature under an old challenge does not fit a new one");
        assert!(refused("c1", &key, 5, &client, &device, &signature), "the counter did not grow: looks like a copy of the key");
        assert!(refused("c1", &key, 9, &client, &device, &signature));
        // Even one byte of what was signed was swapped: the signature does not verify.
        let mut other_device = device.clone();
        other_device[36] ^= 1;
        assert!(refused("c1", &key, 0, &client, &other_device, &signature));
        let forged = Token::client_data("webauthn.get", "c1", "https://evil.example");
        assert!(refused("c1", &key, 0, &forged, &device, &token.sign(&device, &forged)), "a foreign page, even with a real signature");
        // A foreign key under our challenge.
        let stranger = Token::new();
        assert!(refused("c1", &key, 0, &client, &device, &stranger.sign(&device, &client)));
        // The device did not verify the person: a single "pressed" is not enough for sign-in.
        let touched = token.device_data(&party.rp_id, PRESENT);
        assert!(refused("c1", &key, 0, &client, &touched, &token.sign(&touched, &client)));
        // Garbage instead of a signature and a key.
        assert!(refused("c1", &key, 0, &client, &device, b"not a signature") && refused("c1", "not a key", 0, &client, &device, &signature));
        // The same key named an RSA key cannot be read.
        assert!(check_assertion(&party, "c1", RS256, &key, 0, &client, &device, &signature).is_err());

        // A device without a counter (always zero) is accepted time after time.
        token.count = 0;
        let device = token.device_data(&party.rp_id, BOTH);
        for _ in 0..2 {
            assert_eq!(check_assertion(&party, "c1", ES256, &key, 0, &client, &device, &token.sign(&device, &client)).unwrap(), 0);
        }
    }

    #[test]
    fn an_rsa_key_is_accepted_on_a_par_with_a_curve_key() {
        // The signature was made in advance by a third-party library: creating a 2048-bit
        // RSA key in tests takes long, and keeping the private half in the code
        // is pointless. It is also a cross-check against someone else's implementation, not against ourselves.
        const SPKI: &str = "MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAvIaXPpK4ZknxMqZgL4bzACe3PvRLhizexKT9jSr1yzsZsmrYJpw2yjP7aLYK6mRnVfrgyWFPRAcV3TjnDW9jPfg6CkuoKKDh96HGY2OS3gjZJGtvvO9BaCHSI-lFpchVLQc36wxnvr3gdDv3nl-nWsSmtUam8MyoL_v0Q8t_Qt-1salyz8Q3CSfmPlz9xMy3Dixnse2ZvEURS4tpZVu5OkAMi_g7kwn_W-ndigkMYUY8hOLzRuamcSx63lhkhfMcN0ptgC9WoUiVh9jlKfMK1Bfot1nYgIo34LE7454RRKrS6LVKbZh3lewgA11QPHNmo6nOM_72BZdP1t4o8OLhqQIDAQAB";
        const SIGNATURE: &str = "lFZdqyUH4YDNmU37JT937qD9qJNe9DAv7lzxak3GqPg8ggAtTwm2O9LKxR6qLpoGwlv7U88GxMyvLu6-oIyrQ5UB6jhGQChozzzXVgoKjFBgHwcmH7FGqYyUk7aiMx3D_15xhjvSbgpE-SDkipVGQHJc7mkZWV22Rk9SDE_Bwldi8rKpkIwF0327e54Cm1L_EFAk037hl_neSrgod9P4--HpJsfdlbfHxVo-dxd2JmZzGEpe4KdDECLA-JcIe0-G5Kntj7_U2G8bGwmTP13EqbpSiitFwhPnPSU5IwqQKbCWbjYoDaeJjBKthtWVTOlF72cyTuKp0rSc8zByZW29WQ";
        // A 1024-bit key.
        const SMALL: &str = "MIGfMA0GCSqGSIb3DQEBAQUAA4GNADCBiQKBgQDAd8Y0nJJkBqsxttI7zLQXWi2Hp8JAsZIRT2JYqXn9BvB381QaRMTADNX6qHqMx8AsAIqE7cTK_SN7BOtU3GXk3nKd_aGxqdoll83iy6CElWidQlDiiq9Dd6vOuKgTerIiNqNjGZ7GcHcJW6Hx8199PrScDo8NRhZIDPT-60YjFwIDAQAB";

        let party = party();
        let client = br#"{"type":"webauthn.get","challenge":"c1","origin":"https://mailrust.test","crossOrigin":false}"#;
        let mut device = Sha256::digest(party.rp_id.as_bytes()).to_vec();
        device.push(BOTH);
        device.extend_from_slice(&3u32.to_be_bytes());
        let signature = decode(SIGNATURE).unwrap();
        assert_eq!(check_assertion(&party, "c1", RS256, SPKI, 2, client, &device, &signature).unwrap(), 3);

        let mut other = signature.clone();
        other[100] ^= 1;
        assert!(check_assertion(&party, "c1", RS256, SPKI, 2, client, &device, &other).is_err(), "the signature was swapped");
        assert!(check_assertion(&party, "c1", RS256, SPKI, 2, client, &device, &signature[1..]).is_err(), "the signature was cut");
        assert!(check_assertion(&party, "c1", RS256, SPKI, 3, client, &device, &signature).is_err(), "the counter did not grow");
        assert!(check_assertion(&party, "c1", ES256, SPKI, 2, client, &device, &signature).is_err(), "an RSA key named a curve key");
        let mut bumped = device.clone();
        bumped[36] = 4;
        assert!(check_assertion(&party, "c1", RS256, SPKI, 2, client, &bumped, &signature).is_err(), "something else was signed");

        assert!(key_of(RS256, &decode(SPKI).unwrap()).is_ok());
        assert!(key_of(RS256, &decode(SMALL).unwrap()).is_err(), "a key shorter than 2048 bits is not accepted");
        assert!(key_of(RS256, b"not a key").is_err());
    }

    #[test]
    fn a_signature_is_read_from_an_envelope_with_leading_zeros_and_without() {
        // Numbers with a leading zero (the top bit set) and short ones (leading zeros omitted).
        let mut raw = [0u8; 64];
        raw[0] = 0x80;
        raw[31] = 7;
        raw[62] = 1;
        raw[63] = 2;
        assert_eq!(raw_signature(&der_of(&raw)).unwrap(), raw);
        for bad in [
            &b""[..],
            &[0x30, 0x00][..],
            &[0x31, 0x06, 0x02, 0x01, 0x01, 0x02, 0x01, 0x01][..],
            &[0x30, 0x07, 0x02, 0x01, 0x01, 0x02, 0x01, 0x01][..],
            &[0x30, 0x07, 0x02, 0x01, 0x01, 0x02, 0x01, 0x01, 0x00][..],
        ] {
            assert!(raw_signature(bad).is_err(), "{bad:?}");
        }
        assert_eq!(decode("AQID").unwrap(), vec![1, 2, 3]);
        assert_eq!(decode(" AQIDBA== ").unwrap(), vec![1, 2, 3, 4]);
        assert!(decode("***").is_err());
    }
}
