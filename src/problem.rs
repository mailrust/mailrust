// SPDX-License-Identifier: AGPL-3.0-only
//! Errors that have to be shown to a person.
//!
//! Inside an error is a chain of our explanations, in English:
//! "mailbox derek@…: could not reach …". An English reader sees it
//! in full: it holds everything needed to understand the cause.
//! Others get the kind of trouble in dictionary words and the root cause as
//! the library or the mail server itself named it.
//!
//! An error is not always shown at once. A sync failure happens in the background,
//! where there is no person and no language, and reaches the screen later.
//! For that, the error is packed into a string (`pack`) kept in the database,
//! and unpacked (`unpack`) in the language of whoever looks.

/// The separator of a packed error's parts: a character that never occurs in text.
const SEP: char = '\u{1f}';

/// Which kind of trouble it is, by what lies at the bottom of the error.
/// Returns a dictionary key.
pub fn kind(error: &anyhow::Error) -> &'static str {
    // An error we have our own words for ("the service permission was
    // revoked, sign in again"): it carries the dictionary key itself, and in another
    // language the person reads exactly those words, not "something went wrong".
    if let Some(told) = error.chain().find_map(|cause| cause.downcast_ref::<crate::i18n::Told>()) {
        return told.0;
    }

    // A certificate is a separate trouble, recognised first: the library
    // wraps it in an I/O error, and without this check a certificate
    // refusal would look like "the network failed".
    if crate::imap::tls::is_cert_refusal(error) {
        return "problem_cert";
    }

    for cause in error.chain() {
        if let Some(io) = cause.downcast_ref::<std::io::Error>() {
            // Other TLS errors come in the same wrapper.
            if io.get_ref().is_some_and(|inner| inner.is::<rustls::Error>()) {
                return "problem_tls";
            }
            return match io.kind() {
                std::io::ErrorKind::ConnectionRefused => "problem_refused",
                std::io::ErrorKind::TimedOut => "problem_timeout",
                _ if io.to_string().contains("lookup") => "problem_dns",
                _ => "problem_network",
            };
        }
        if cause.downcast_ref::<rustls::Error>().is_some() {
            return "problem_tls";
        }
        if let Some(imap) = cause.downcast_ref::<async_imap::error::Error>() {
            return match imap {
                async_imap::error::Error::No(_) | async_imap::error::Error::Bad(_) => "problem_server",
                _ => "problem_network",
            };
        }
        if cause.downcast_ref::<rusqlite::Error>().is_some() {
            return "problem_storage";
        }
    }
    "problem_other"
}

/// The root cause: the innermost error, as the library or mail server named it.
fn root(error: &anyhow::Error) -> String {
    error.root_cause().to_string()
}

/// Packs an error into a string for storage: kind, root cause, the whole chain.
pub fn pack(error: &anyhow::Error) -> String {
    format!("{}{SEP}{}{SEP}{error:#}", kind(error), root(error))
}

/// Unpacks a stored error in the reader's language.
///
/// An error with its own words (`told_*`) shows just those words, in the
/// reader's language. Otherwise an English reader gets the whole chain: it
/// says which mailbox and which server, and why. Other readers get the kind
/// in their words and the root cause as the library or server named it.
///
/// A string without separators is a record from older versions: shown as is.
pub fn unpack(stored: &str, locale: &str, dict: &std::collections::HashMap<String, String>) -> String {
    let mut parts = stored.splitn(3, SEP);
    let (Some(kind), Some(root), Some(chain)) = (parts.next(), parts.next(), parts.next()) else {
        return stored.to_string();
    };

    let head = dict.get(kind).cloned().unwrap_or_else(|| kind.to_string());
    if kind.starts_with("told_") {
        return head;
    }
    if locale == "en" {
        return chain.to_string();
    }
    if root.is_empty() { head } else { format!("{head}: {root}") }
}

/// Explains an error at once, to whoever's request is running now.
///
/// The details go to the log: the message on screen promises they are there.
pub fn explain(error: &anyhow::Error) -> String {
    // An error with words in the dictionary: "a label must have a name".
    // It is not a failure but a hint to the person: it is not logged.
    if let Some(told) = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<crate::i18n::Told>())
    {
        return told.text();
    }

    tracing::warn!("error shown to the user: {error:#}");

    let locale = crate::i18n::here();
    unpack(&pack(error), locale, &crate::i18n::dictionary(locale))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused() -> anyhow::Error {
        let io = std::io::Error::new(std::io::ErrorKind::ConnectionRefused, "Connection refused (os error 111)");
        anyhow::Error::new(io)
            .context("could not reach mail.example.com:993")
            .context("mailbox derek@example.com")
    }

    fn dict() -> std::collections::HashMap<String, String> {
        [("problem_refused".to_string(), "The server refused the connection".to_string())].into()
    }

    #[test]
    fn a_certificate_refusal_is_not_taken_for_a_network_failure() {
        // This is exactly how the TLS library reports it: its own error inside
        // an I/O error.
        let refused = rustls::Error::InvalidCertificate(rustls::CertificateError::UnknownIssuer);
        let wrapped = std::io::Error::new(std::io::ErrorKind::InvalidData, refused);
        assert_eq!(kind(&anyhow::Error::new(wrapped).context("could not connect")), "problem_cert");

        let other = std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            rustls::Error::General("handshake failure".into()),
        );
        assert_eq!(kind(&anyhow::Error::new(other)), "problem_tls");
    }

    #[test]
    fn an_error_with_its_own_words_reads_in_the_readers_language() {
        // This is how background work stores an error: no person and no language nearby.
        let stored = pack(&anyhow::Error::new(crate::i18n::told("told_oauth_revoked")).context("mailbox derek@gmail.test"));
        let english: std::collections::HashMap<String, String> =
            [("told_oauth_revoked".to_string(), "The service consent was revoked".to_string())].into();
        assert_eq!(unpack(&stored, "en", &english), "The service consent was revoked");
        let russian: std::collections::HashMap<String, String> =
            [("told_oauth_revoked".to_string(), "Разрешение службы отозвано".to_string())].into();
        assert_eq!(unpack(&stored, "ru", &russian), "Разрешение службы отозвано");
        assert_eq!(kind(&anyhow::Error::new(crate::i18n::told("told_no_mailbox"))), "told_no_mailbox");
    }

    #[test]
    fn in_english_the_whole_chain_is_shown() {
        let shown = unpack(&pack(&refused()), "en", &dict());
        assert_eq!(
            shown,
            "mailbox derek@example.com: could not reach mail.example.com:993: Connection refused (os error 111)"
        );
    }

    #[test]
    fn in_another_language_the_kind_and_the_root_cause() {
        let russian: std::collections::HashMap<String, String> =
            [("problem_refused".to_string(), "Сервер отказал в соединении".to_string())].into();
        let shown = unpack(&pack(&refused()), "ru", &russian);
        assert_eq!(shown, "Сервер отказал в соединении: Connection refused (os error 111)");
    }

    #[test]
    fn records_from_older_versions_are_shown_as_is() {
        assert_eq!(unpack("could not sign in as derek", "en", &dict()), "could not sign in as derek");
    }
}
