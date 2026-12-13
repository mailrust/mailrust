// SPDX-License-Identifier: AGPL-3.0-only
//! Notifications to a device while the browser is closed.
//!
//! A page can report an email only while it is open. All
//! the rest of the time it is not the page that is woken but the browser's service script, and that is done by
//! the browser's own service: Chrome has its own, Firefox its own, Safari its own.
//! We send a message to the address the device issued.
//!
//! Two things this module does.
//!
//! **Signature (VAPID).** The delivery service accepts a message only if
//! it is signed with a key known to the device. This protects not against
//! reading but against foreign senders: without it anyone who learned a device's
//! address could send notifications to it.
//!
//! **Encryption.** The delivery service is an intermediary, and the email's content
//! passes through it. So the text is encrypted with the device's keys: the foreign
//! service sees only the length.
//!
//! We write it ourselves instead of taking a ready library: they all pull in a second
//! HTTP client and the system OpenSSL, while here three well-known
//! bricks and a hundred and fifty lines are needed.

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes128Gcm, Nonce};
use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use p256::ecdh::EphemeralSecret;
use p256::ecdsa::{Signature, SigningKey, signature::Signer};
use p256::elliptic_curve::Generate;
use p256::elliptic_curve::sec1::ToSec1Point;
use p256::{PublicKey, SecretKey};

/// A device subscription: what the browser gave the page.
#[derive(Debug, Clone)]
pub struct Subscription {
    /// The delivery service address: each browser has its own.
    pub endpoint: String,
    /// The device's public key.
    pub p256dh: String,
    /// The subscription's shared secret.
    pub auth: String,
}

/// Our key pair. The device knows the public one; we sign with the private one.
pub struct Keys {
    pub public: String,
    pub secret: String,
}

/// Creates a key pair for signing.
///
/// Done once per server: changing them means losing all
/// existing subscriptions, devices will stop accepting messages.
pub fn new_keys() -> Result<Keys> {
    let secret = SecretKey::generate_from_rng(&mut rand::rng());
    let public = secret.public_key();

    Ok(Keys {
        public: B64.encode(public.to_sec1_point(false).as_bytes()),
        secret: B64.encode(secret.to_bytes()),
    })
}

/// The header with the signature for the delivery service.
///
/// It lives twelve hours: a longer lifetime is forbidden by the standard, a shorter one
/// forces recomputing the signature for every email without any benefit.
fn vapid_header(endpoint: &str, secret_b64: &str, contact: &str, now: i64) -> Result<String> {
    let origin = origin_of(endpoint)?;

    let header = B64.encode(br#"{"typ":"JWT","alg":"ES256"}"#);
    let claims = B64.encode(
        format!(
            r#"{{"aud":"{origin}","exp":{},"sub":"mailto:{contact}"}}"#,
            now + 12 * 3600
        )
        .as_bytes(),
    );

    let payload = format!("{header}.{claims}");

    let bytes = B64
        .decode(secret_b64)
        .context("the signing key is corrupted")?;
    let signing = SigningKey::from_slice(&bytes).context("the signing key cannot be read")?;
    let signature: Signature = signing.sign(payload.as_bytes());

    Ok(format!("{payload}.{}", B64.encode(signature.to_bytes())))
}

/// The address's scheme and host: what the signature is issued for.
fn origin_of(endpoint: &str) -> Result<String> {
    let rest = endpoint
        .split_once("://")
        .ok_or_else(|| anyhow::anyhow!("strange subscription address"))?;
    let host = rest.1.split('/').next().unwrap_or_default();
    Ok(format!("{}://{host}", rest.0))
}

/// Encrypts text with the device's keys.
///
/// The aes128gcm scheme: a one-time key pair for each message, a shared
/// secret via ECDH, and from it the key and the nonce. The header with the salt and our
/// public key goes in the body itself: the recipient has nowhere else to learn
/// what to decrypt with.
fn encrypt(text: &str, p256dh: &str, auth: &str) -> Result<Vec<u8>> {
    let device_bytes = B64.decode(p256dh).context("the device key is corrupted")?;
    let device = PublicKey::from_sec1_bytes(&device_bytes).context("the device key cannot be read")?;
    let auth = B64.decode(auth).context("the subscription secret is corrupted")?;

    let ours = EphemeralSecret::generate_from_rng(&mut rand::rng());
    let our_public = ours.public_key().to_sec1_point(false);
    let shared = ours.diffie_hellman(&device);

    let mut salt = [0u8; 16];
    getrandom::fill(&mut salt).map_err(|e| anyhow::anyhow!("no randomness: {e}"))?;

    // The first derivation is bound to both public keys: that way a message cannot
    // be slipped to another device, even knowing the shared secret.
    let mut info = Vec::from(&b"WebPush: info\0"[..]);
    info.extend_from_slice(&device_bytes);
    info.extend_from_slice(our_public.as_bytes());

    let mut secret = [0u8; 32];
    hkdf::Hkdf::<sha2::Sha256>::new(Some(&auth), shared.raw_secret_bytes())
        .expand(&info, &mut secret)
        .map_err(|_| anyhow::anyhow!("cannot derive the shared secret"))?;

    let prk = hkdf::Hkdf::<sha2::Sha256>::new(Some(&salt), &secret);

    let mut key = [0u8; 16];
    prk.expand(b"Content-Encoding: aes128gcm\0", &mut key)
        .map_err(|_| anyhow::anyhow!("cannot derive the key"))?;

    let mut nonce = [0u8; 12];
    prk.expand(b"Content-Encoding: nonce\0", &mut nonce)
        .map_err(|_| anyhow::anyhow!("cannot derive the nonce"))?;

    // The standard requires an end-of-record mark right in the text.
    let mut plain = text.as_bytes().to_vec();
    plain.push(0x02);

    let cipher = Aes128Gcm::new_from_slice(&key).map_err(|_| anyhow::anyhow!("unusable key"))?;
    let sealed = cipher
        .encrypt(
            &Nonce::from(nonce),
            Payload {
                msg: &plain,
                aad: b"",
            },
        )
        .map_err(|_| anyhow::anyhow!("cannot encrypt the notification"))?;

    let mut out = Vec::with_capacity(86 + sealed.len());
    out.extend_from_slice(&salt);
    out.extend_from_slice(&4096u32.to_be_bytes());
    out.push(our_public.as_bytes().len() as u8);
    out.extend_from_slice(our_public.as_bytes());
    out.extend_from_slice(&sealed);

    Ok(out)
}

/// What happens to a subscription after sending.
#[derive(Debug, PartialEq)]
pub enum Outcome {
    /// Delivered to the service: the rest is its job.
    Sent,
    /// The subscription no longer exists: the browser was removed, permissions revoked, it expired.
    /// Such a subscription must be deleted, otherwise the queue piles up dead addresses.
    Gone,
}

/// Sends a notification to a device.
pub async fn send(
    client: &reqwest::Client,
    subscription: &Subscription,
    secret_b64: &str,
    contact: &str,
    public_b64: &str,
    text: &str,
) -> Result<Outcome> {
    let body = encrypt(text, &subscription.p256dh, &subscription.auth)?;
    let now = chrono::Utc::now().timestamp();
    let token = vapid_header(&subscription.endpoint, secret_b64, contact, now)?;

    let response = client
        .post(&subscription.endpoint)
        .header("TTL", "86400")
        .header("Content-Encoding", "aes128gcm")
        .header("Content-Type", "application/octet-stream")
        .header(
            "Authorization",
            format!("vapid t={token}, k={public_b64}"),
        )
        .body(body)
        .send()
        .await
        .context("the delivery service did not answer")?;

    let code = response.status().as_u16();

    // 404 and 410 mean the device unsubscribed. Other errors are temporary:
    // deleting a subscription because of a service failure is not allowed, otherwise its very first
    // downtime would turn off the person's notifications forever.
    match code {
        200..=299 => Ok(Outcome::Sent),
        404 | 410 => Ok(Outcome::Gone),
        _ => {
            let text = response.text().await.unwrap_or_default();
            bail!("the delivery service answered {code}: {}", text.trim());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_created_with_the_right_length() {
        let keys = new_keys().unwrap();

        // The public key is an uncompressed curve point: 65 bytes.
        assert_eq!(B64.decode(&keys.public).unwrap().len(), 65);
        assert_eq!(B64.decode(&keys.secret).unwrap().len(), 32);
    }

    #[test]
    fn the_signature_has_three_parts_and_points_at_the_service() {
        let keys = new_keys().unwrap();
        let token = vapid_header(
            "https://fcm.googleapis.com/fcm/send/abc123",
            &keys.secret,
            "derek@fornax.org",
            1_700_000_000,
        )
        .unwrap();

        let parts: Vec<&str> = token.split('.').collect();
        assert_eq!(parts.len(), 3);

        let claims = String::from_utf8(B64.decode(parts[1]).unwrap()).unwrap();
        // The signature is issued for the service, not for our domain: otherwise it would not
        // be accepted.
        assert!(claims.contains("\"aud\":\"https://fcm.googleapis.com\""), "{claims}");
        assert!(claims.contains("mailto:derek@fornax.org"));
        assert!(claims.contains("1700043200"), "{claims}");
    }

    #[test]
    fn the_ciphertext_contains_no_plain_text() {
        // The "device" keys are made real: otherwise there is nothing to encrypt with.
        let device = SecretKey::generate_from_rng(&mut rand::rng());
        let p256dh = B64.encode(device.public_key().to_sec1_point(false).as_bytes());
        let auth = B64.encode([7u8; 16]);

        let sealed = encrypt("An email from Olga arrived", &p256dh, &auth).unwrap();
        let as_text = String::from_utf8_lossy(&sealed);

        assert!(!as_text.contains("Olga"), "the text is visible in the ciphertext");

        // The header: the salt, the record size, the key length and the key itself.
        assert!(sealed.len() > 86);
        assert_eq!(sealed[20], 65, "the public key length in the header");
    }

    /// The ciphertext must be readable not only by our own code.
    ///
    /// Our own cipher checked by our own decryptor proves only
    /// internal consistency. Here we put the ciphertext on disk, and
    /// a third-party program decrypts it, the same way a
    /// browser will.
    #[test]
    fn the_ciphertext_goes_to_disk_for_third_party_parsing() {
        // The folder with a browser's keys (device.json) is given by MAILRUST_PUSH_CHECK_DIR.
        let Some(dir) = std::env::var_os("MAILRUST_PUSH_CHECK_DIR").map(std::path::PathBuf::from) else {
            return;
        };
        let Ok(text) = std::fs::read_to_string(dir.join("device.json")) else {
            // Without prepared keys there is nothing to check: that is not an error.
            return;
        };

        let device: serde_json::Value = serde_json::from_str(&text).unwrap();
        let p256dh = device["p256dh"].as_str().unwrap();
        let auth = device["auth"].as_str().unwrap();

        let sealed = encrypt("Email from Olga: invoice 7719", p256dh, auth).unwrap();
        std::fs::write(dir.join("sealed.bin"), &sealed).unwrap();
    }

    /// The signature goes to disk too: third-party code checks it, because
    /// checking our own signature with our own key means checking
    /// nothing.
    #[test]
    fn the_signature_goes_to_disk_for_third_party_parsing() {
        let keys = new_keys().unwrap();
        let token = vapid_header(
            "https://fcm.googleapis.com/fcm/send/abc",
            &keys.secret,
            "derek@fornax.org",
            1_700_000_000,
        )
        .unwrap();

        let out = serde_json::json!({ "token": token, "public": keys.public });
        if let Some(dir) = std::env::var_os("MAILRUST_PUSH_CHECK_DIR") {
            std::fs::write(std::path::Path::new(&dir).join("vapid.json"), out.to_string()).ok();
        }
    }

    #[test]
    fn the_service_address_is_extracted_from_the_subscription() {
        assert_eq!(
            origin_of("https://updates.push.services.mozilla.com/wpush/v2/abc").unwrap(),
            "https://updates.push.services.mozilla.com"
        );
        assert!(origin_of("something wrong").is_err());
    }
}

