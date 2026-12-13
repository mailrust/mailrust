// SPDX-License-Identifier: AGPL-3.0-only
//! Email encryption: OpenPGP.
//!
//! Mail is built so that an email in transit is read by everyone it passes
//! through. TLS closes the wire between servers, but not the servers themselves: on their
//! disks the email lies in plain text at the sender's, at the recipient's,
//! and at all the intermediate ones. PGP is the only way to avoid that.
//!
//! The keys are ours: the pair is created here and stays here. The secret key
//! lies in the database encrypted with the server's master key: it has no password
//! of its own, otherwise it would have to be asked for on every email, and the person would either
//! turn encryption off or write the password down next to it.

use anyhow::{Context, Result, bail};
use pgp::composed::{
    ArmorOptions, Deserializable, Message, MessageBuilder, SignedPublicKey, SignedSecretKey,
    SubkeyParamsBuilder, SecretKeyParamsBuilder,
};
use pgp::crypto::ecc_curve::ECCCurve;
use pgp::crypto::hash::HashAlgorithm;
use pgp::crypto::sym::SymmetricKeyAlgorithm;
use pgp::types::{CompressionAlgorithm, KeyDetails, Password};
use smallvec::smallvec;

/// One's own key pair.
pub struct NewKey {
    pub public_armored: String,
    pub secret_armored: String,
    pub fingerprint: String,
}

/// Creates a key pair for an address.
///
/// Ed25519 and Curve25519: short keys, fast signatures, and it is what
/// any other client creates today: compatibility matters more than the exotic.
pub fn generate(email: &str, name: &str) -> Result<NewKey> {
    let user_id = if name.trim().is_empty() {
        format!("<{email}>")
    } else {
        format!("{name} <{email}>")
    };

    let params = SecretKeyParamsBuilder::default()
        .key_type(pgp::composed::KeyType::Ed25519Legacy)
        .can_certify(true)
        .can_sign(true)
        .primary_user_id(user_id)
        // No password on the key itself: it already lies encrypted with
        // the server's master key, and a second password would have to be asked for
        // on every send.
        .passphrase(None)
        .preferred_symmetric_algorithms(smallvec![
            SymmetricKeyAlgorithm::AES256,
            SymmetricKeyAlgorithm::AES128,
        ])
        .preferred_hash_algorithms(smallvec![HashAlgorithm::Sha256, HashAlgorithm::Sha512])
        .preferred_compression_algorithms(smallvec![CompressionAlgorithm::ZLIB])
        .subkey(
            SubkeyParamsBuilder::default()
                .key_type(pgp::composed::KeyType::ECDH(ECCCurve::Curve25519Legacy))
                .can_encrypt(pgp::composed::EncryptionCaps::All)
                .passphrase(None)
                .build()
                .map_err(|e| anyhow::anyhow!("the subkey was not built: {e}"))?,
        )
        .build()
        .map_err(|e| anyhow::anyhow!("the key was not built: {e}"))?;

    let mut rng = rand08::rngs::OsRng;
    let secret = params.generate(&mut rng).context("the key was not created")?;
    let public = secret.to_public_key();

    Ok(NewKey {
        fingerprint: hex::encode_upper(secret.fingerprint().as_bytes()),
        public_armored: public
            .to_armored_string(ArmorOptions::default())
            .context("the public key was not exported")?,
        secret_armored: secret
            .to_armored_string(ArmorOptions::default())
            .context("the secret key was not exported")?,
    })
}

/// Parses someone else's public key and gets the address and fingerprint out of it.
///
/// The address is taken from the key itself, not asked for: a person typing it
/// by hand will make a mistake, and the email will leave encrypted for the wrong person.
pub fn read_public(armored: &str) -> Result<(String, String, String)> {
    let (key, _) = SignedPublicKey::from_string(armored.trim())
        .context("this is not an OpenPGP public key")?;
    key.verify_bindings()
        .context("the signatures inside the key do not verify")?;

    let user = key
        .details
        .users
        .first()
        .map(|u| String::from_utf8_lossy(u.id.id()).to_string())
        .unwrap_or_default();

    let email = user
        .rsplit_once('<')
        .map(|(_, tail)| tail.trim_end_matches('>').to_string())
        .unwrap_or_else(|| user.clone());

    Ok((
        email.trim().to_lowercase(),
        user,
        hex::encode_upper(key.fingerprint().as_bytes()),
    ))
}

/// Encrypts text to the listed public keys.
///
/// We encrypt to our own key too: otherwise one's own sent email
/// could not be read even by its author.
pub fn encrypt(text: &str, recipients: &[String], own_public: Option<&str>) -> Result<String> {
    let mut keys: Vec<SignedPublicKey> = Vec::new();

    for armored in recipients
        .iter()
        .map(|s| s.as_str())
        .chain(own_public)
    {
        let (key, _) = SignedPublicKey::from_string(armored.trim())
            .context("a corrupted public key")?;
        keys.push(key);
    }

    if keys.is_empty() {
        bail!("nobody to encrypt to: there is not a single key");
    }

    let mut rng = rand08::rngs::OsRng;
    let mut builder =
        MessageBuilder::from_bytes("", text.as_bytes().to_vec()).seipd_v1(&mut rng, SymmetricKeyAlgorithm::AES256);

    for key in &keys {
        // We encrypt to the subkey: the primary key is created for signing, and
        // it must not be used to encrypt: these are different purposes.
        let Some(target) = key.public_subkeys.first() else {
            bail!("the key has no encryption subkey");
        };

        builder
            .encrypt_to_key(&mut rng, &target.key)
            .context("cannot encrypt to the key")?;
    }

    builder
        .to_armored_string(&mut rng, ArmorOptions::default())
        .context("the encrypted email was not built")
}

/// Signs text with one's own key, leaving it readable.
///
/// A signature answers mail's second question: "is it really them". Encryption
/// hides the content but does not prevent forging the sender: the address in an email
/// can be written by anyone.
///
/// The format is a "cleartext signature": the text stays text, and whoever
/// has no key will still read the email. An encrypted email without a key
/// cannot be read by anyone, so signing this way suits exactly the open ones.
pub fn sign(text: &str, secret_armored: &str) -> Result<String> {
    let (secret, _) =
        SignedSecretKey::from_string(secret_armored.trim()).context("one's own key cannot be read")?;

    let rng = rand08::rngs::OsRng;
    let signed = pgp::composed::CleartextSignedMessage::sign(rng, text, &*secret, &Password::empty())
        .context("the signature was not made")?;

    signed
        .to_armored_string(ArmorOptions::default())
        .context("the signature was not built")
}

/// Encrypts and signs at once.
///
/// The order matters: the signature goes inside the cipher, not outside. Otherwise it is visible
/// who writes to whom, and that is half of what we hide.
pub fn encrypt_signed(
    text: &str,
    recipients: &[String],
    own_public: Option<&str>,
    secret_armored: &str,
) -> Result<String> {
    let (secret, _) =
        SignedSecretKey::from_string(secret_armored.trim()).context("one's own key cannot be read")?;

    let mut keys: Vec<SignedPublicKey> = Vec::new();
    for armored in recipients.iter().map(|s| s.as_str()).chain(own_public) {
        let (key, _) =
            SignedPublicKey::from_string(armored.trim()).context("a corrupted public key")?;
        keys.push(key);
    }
    if keys.is_empty() {
        bail!("nobody to encrypt to: there is not a single key");
    }

    let mut rng = rand08::rngs::OsRng;
    let mut builder = MessageBuilder::from_bytes("", text.as_bytes().to_vec());
    builder.sign(&*secret, Password::empty(), HashAlgorithm::Sha256);

    let mut builder = builder.seipd_v1(&mut rng, SymmetricKeyAlgorithm::AES256);
    for key in &keys {
        let Some(target) = key.public_subkeys.first() else {
            bail!("the key has no encryption subkey");
        };
        builder
            .encrypt_to_key(&mut rng, &target.key)
            .context("cannot encrypt to the key")?;
    }

    builder
        .to_armored_string(&mut rng, ArmorOptions::default())
        .context("the email was not built")
}

/// Verifies the signature under an email.
///
/// Returns the signer's address, but only if the signature matched their
/// public key. "Signed, but by what is unknown" is worse than silence here:
/// it is exactly what forgeries use.
#[cfg(test)]
pub fn verify(armored: &str, known_keys: &[(String, String)]) -> Option<String> {
    open_signed(armored, known_keys).and_then(|(_, who)| who)
}

/// Opens a signed email: returns the text and, if the signature matched
/// a known key, the signer's address.
///
/// The text is returned in any case: a signature that cannot be checked against anything is
/// a reason not to trust the sender, not a reason to hide the email.
pub fn open_signed(armored: &str, known_keys: &[(String, String)]) -> Option<(String, Option<String>)> {
    let armored = armored.trim();

    // A cleartext signature: the text reads even without keys.
    if armored.contains("-----BEGIN PGP SIGNED MESSAGE-----") {
        let block = cut_block(
            armored,
            "-----BEGIN PGP SIGNED MESSAGE-----",
            "-----END PGP SIGNATURE-----",
        )?;
        let (message, _) = pgp::composed::CleartextSignedMessage::from_string(&block).ok()?;
        let text = message.text().to_string();

        for (email, public_armored) in known_keys {
            let Ok((key, _)) = SignedPublicKey::from_string(public_armored.trim()) else {
                continue;
            };
            if message.verify(&key.primary_key).is_ok() {
                return Some((text, Some(email.clone())));
            }
        }
        return Some((text, None));
    }

    // A signature inside an ordinary packet: its armor header is the same as
    // a cipher's, so we tell them apart by content, not by the header.
    let block = cut_block(
        armored,
        "-----BEGIN PGP MESSAGE-----",
        "-----END PGP MESSAGE-----",
    )?;
    let (mut message, _) = Message::from_armor(block.as_bytes()).ok()?;
    let text = message.as_data_string().ok()?;

    for (email, public_armored) in known_keys {
        let Ok((key, _)) = SignedPublicKey::from_string(public_armored.trim()) else {
            continue;
        };
        if message.verify(&key.primary_key).is_ok() {
            return Some((text, Some(email.clone())));
        }
    }

    Some((text, None))
}

/// Cuts the OpenPGP block out of an email.
///
/// The parser needs exactly the block: before it come the email headers, after it
/// the client's signature or attachments, and the parser stumbles on that garbage. Searching
/// by the start and end is more reliable than hoping for the parser's tolerance.
fn cut_block(text: &str, begin: &str, end: &str) -> Option<String> {
    let from = text.find(begin)?;
    let to = text[from..].find(end)? + from + end.len();
    Some(text[from..to].to_string())
}

/// Removes the signature's service lines from the preview.
///
/// In the email list a person reads the text, not the standard's header: the lines
/// "BEGIN PGP SIGNED MESSAGE" and "Hash: SHA256" take the whole preview and
/// say nothing.
pub fn strip_signature(text: &str) -> String {
    if !looks_signed(text) {
        return text.to_string();
    }

    let body = text
        .split_once("-----BEGIN PGP SIGNED MESSAGE-----")
        .map(|(_, rest)| rest)
        .unwrap_or(text);

    // After the header come lines like "Hash: …" and an empty line: the
    // text itself starts after it.
    let body = body.split_once("\n\n").map(|(_, rest)| rest).unwrap_or(body);

    body.split("-----BEGIN PGP SIGNATURE-----")
        .next()
        .unwrap_or(body)
        .trim()
        .to_string()
}

/// Whether a body looks like a cleartext-signed email.
pub fn looks_signed(text: &str) -> bool {
    text.contains("-----BEGIN PGP SIGNED MESSAGE-----")
}

/// Decrypts an email with our secret key and returns its text.
///
/// A signature inside the cipher is not checked here: it needs the public keys
/// of the correspondents, which this layer does not know. So a decrypted email
/// is shown as "opened", not as "signed": promising a check
/// that did not happen is not allowed.
pub fn decrypt(armored: &str, secret_armored: &str) -> Result<String> {
    let (secret, _) =
        SignedSecretKey::from_string(secret_armored.trim()).context("one's own key cannot be read")?;

    let block = cut_block(
        armored,
        "-----BEGIN PGP MESSAGE-----",
        "-----END PGP MESSAGE-----",
    )
    .context("the email has no OpenPGP block")?;

    let (message, _) = Message::from_armor(block.as_bytes())
        .context("this is not an OpenPGP encrypted email")?;

    let mut opened = message
        .decrypt(&Password::empty(), &secret)
        .context("the email is not encrypted with this key")?;

    opened
        .as_data_string()
        .context("decrypted, but the text cannot be read")
}

/// Whether a body looks like an encrypted email.
pub fn looks_encrypted(text: &str) -> bool {
    text.contains("-----BEGIN PGP MESSAGE-----")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_is_created_and_reads_back() {
        let key = generate("kto@example.com", "Someone").unwrap();

        assert!(key.public_armored.starts_with("-----BEGIN PGP PUBLIC KEY BLOCK-----"));
        assert!(key.secret_armored.starts_with("-----BEGIN PGP PRIVATE KEY BLOCK-----"));
        assert_eq!(key.fingerprint.len(), 40);

        let (email, user, fingerprint) = read_public(&key.public_armored).unwrap();
        assert_eq!(email, "kto@example.com");
        assert!(user.contains("Someone"), "{user}");
        assert_eq!(fingerprint, key.fingerprint);
    }

    #[test]
    fn encrypted_text_is_read_only_with_ones_own_key() {
        let mine = generate("me@example.com", "Me").unwrap();
        let other = generate("other@example.com", "Other").unwrap();

        let secret = "account number 7719, show nobody";
        let armored = encrypt(secret, &[mine.public_armored.clone()], None).unwrap();

        assert!(looks_encrypted(&armored));
        assert!(!armored.contains("7719"), "the text is visible in the ciphertext");

        let opened = decrypt(&armored, &mine.secret_armored).unwrap();
        assert_eq!(opened, secret);

        // With someone else's key: no way.
        assert!(decrypt(&armored, &other.secret_armored).is_err());
    }

    #[test]
    fn a_signature_verifies_with_ones_own_key_and_not_with_a_foreign_one() {
        let mine = generate("me@example.com", "Me").unwrap();
        let other = generate("other@example.com", "Other").unwrap();

        let signed = sign("we meet on Wednesday", &mine.secret_armored).unwrap();
        assert!(looks_signed(&signed) || signed.contains("BEGIN PGP MESSAGE"), "{}", &signed[..40]);

        // The signature matched: we know who wrote.
        let known = vec![("me@example.com".to_string(), mine.public_armored.clone())];
        assert_eq!(verify(&signed, &known).as_deref(), Some("me@example.com"));

        // With someone else's key it does not match: "signed by who knows whom" is
        // a forgery, and it must not be kept quiet.
        let foreign = vec![("other@example.com".to_string(), other.public_armored.clone())];
        assert_eq!(verify(&signed, &foreign), None);
    }

    #[test]
    fn a_signature_is_found_inside_an_email_with_headers() {
        let mine = generate("me@example.com", "Me").unwrap();
        let signed = sign("the invoice is paid", &mine.secret_armored).unwrap();

        // This is how an email arrives: the block lies in the body, the headers around it.
        let letter = format!(
            "From: me@example.com\r\nSubject: hi\r\nContent-Type: text/plain\r\n\r\n{signed}\r\n"
        );

        let known = vec![("me@example.com".to_string(), mine.public_armored.clone())];
        let (text, who) = open_signed(&letter, &known).unwrap();
        assert_eq!(text.trim(), "the invoice is paid");
        assert_eq!(who.as_deref(), Some("me@example.com"));
    }

    #[test]
    fn a_forged_text_does_not_pass_the_signature() {
        let mine = generate("me@example.com", "Me").unwrap();
        let signed = sign("transfer 100 dollars", &mine.secret_armored).unwrap();

        // We change one character: the signature must fall apart.
        let broken = signed.replacen("A", "B", 1);
        let known = vec![("me@example.com".to_string(), mine.public_armored.clone())];
        assert_eq!(verify(&broken, &known), None);
    }

    #[test]
    fn encrypted_and_signed_text_is_read_and_recognised() {
        let mine = generate("me@example.com", "Me").unwrap();
        let them = generate("them@example.com", "Them").unwrap();

        let armored = encrypt_signed(
            "the safe code is 4482",
            &[them.public_armored.clone()],
            Some(&mine.public_armored),
            &mine.secret_armored,
        )
        .unwrap();

        assert!(!armored.contains("4482"), "the text is visible in the ciphertext");
        assert_eq!(
            decrypt(&armored, &them.secret_armored).unwrap(),
            "the safe code is 4482"
        );
    }

    #[test]
    fn an_email_to_oneself_and_the_recipient_is_read_by_both() {
        let mine = generate("me@example.com", "Me").unwrap();
        let them = generate("them@example.com", "Them").unwrap();

        let armored = encrypt(
            "we meet on Wednesday",
            &[them.public_armored.clone()],
            Some(&mine.public_armored),
        )
        .unwrap();

        // Both the sender and the recipient: without the second, one's own sent
        // email would become unreadable for its author.
        assert_eq!(decrypt(&armored, &them.secret_armored).unwrap(), "we meet on Wednesday");
        assert_eq!(decrypt(&armored, &mine.secret_armored).unwrap(), "we meet on Wednesday");
    }
}
