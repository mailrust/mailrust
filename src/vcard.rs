// SPDX-License-Identifier: AGPL-3.0-only
//! vCards: exchanging contacts with other programs.
//!
//! The address book builds itself from the mail, but taking it out of here or
//! bringing someone else's in was impossible, and that is exactly what makes moving between
//! mail clients a pain.
//!
//! The format is vCard 3.0, the same that phones, Google Contacts and
//! Thunderbird export. Version 4.0 is newer but not everyone understands it, and a card is needed
//! precisely for exchange.

use crate::store::contacts::Contact;

/// Builds vCards from contacts.
pub fn export(contacts: &[Contact]) -> String {
    let mut out = String::new();

    for contact in contacts {
        let name = if contact.name.trim().is_empty() {
            contact.email.clone()
        } else {
            contact.name.clone()
        };

        out.push_str("BEGIN:VCARD\r\nVERSION:3.0\r\n");
        out.push_str(&format!("FN:{}\r\n", escape(&name)));
        // The structured name is required by the standard: without it some
        // programs show the card as an empty line.
        out.push_str(&format!("N:{};;;;\r\n", escape(&name)));
        out.push_str(&format!("EMAIL;TYPE=INTERNET:{}\r\n", escape(&contact.email)));
        // Workplace and note are written only if present: an empty
        // property is taken by some programs as a value and erases their own.
        if !contact.company.trim().is_empty() {
            out.push_str(&format!("ORG:{}\r\n", escape(contact.company.trim())));
        }
        if !contact.notes.trim().is_empty() {
            out.push_str(&format!("NOTE:{}\r\n", escape(contact.notes.trim())));
        }

        out.push_str("END:VCARD\r\n");
    }

    out
}

/// What could be read from someone else's card.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Card {
    pub email: String,
    pub name: String,
    pub company: String,
    pub notes: String,
}

/// Parses a vCard file.
///
/// A card without an address is useless to us (a mail client has nothing to do
/// with it), so such cards are skipped silently.
pub fn parse(text: &str) -> Vec<Card> {
    let mut out = Vec::new();
    let mut current: Option<Card> = None;

    for line in unfold(text) {
        let upper = line.to_ascii_uppercase();

        if upper.starts_with("BEGIN:VCARD") {
            current = Some(Card::default());
            continue;
        }

        if upper.starts_with("END:VCARD") {
            if let Some(card) = current.take() {
                if card.email.contains('@') {
                    out.push(card);
                }
            }
            continue;
        }

        let Some(card) = current.as_mut() else { continue };
        let Some((head, value)) = line.split_once(':') else {
            continue;
        };

        // A property may have parameters after semicolons, and before
        // the name a group with a dot: `item1.EMAIL;TYPE=WORK`.
        let name = head
            .split(';')
            .next()
            .unwrap_or("")
            .rsplit('.')
            .next()
            .unwrap_or("")
            .to_ascii_uppercase();

        let raw = value.trim();
        let value = unescape(raw);

        match name.as_str() {
            "EMAIL" if card.email.is_empty() => card.email = value.to_lowercase(),
            "FN" if card.name.is_empty() => card.name = value,
            // The structured name is taken only if there is no human one: in it
            // the surname and given name are separated by a semicolon.
            "N" if card.name.is_empty() => {
                let parts: Vec<&str> = value.split(';').collect();
                let last = parts.first().copied().unwrap_or("").trim();
                let first = parts.get(1).copied().unwrap_or("").trim();
                card.name = format!("{first} {last}").trim().to_string();
            }
            // A workplace has several parts separated by semicolons:
            // organisation, department. We take the first, and cut before unescaping,
            // otherwise "Acme\; Berlin" would lose its tail.
            "ORG" => card.company = unescape(first_part(raw)).trim().to_string(),
            "NOTE" => card.notes = value,
            _ => {}
        }
    }

    out
}

/// Joins continuation lines: long values are folded, and a continuation
/// starts with a space.
fn unfold(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();

    for raw in text.split('\n') {
        let line = raw.trim_end_matches('\r');
        if (line.starts_with(' ') || line.starts_with('\t')) && !out.is_empty() {
            if let Some(last) = out.last_mut() {
                last.push_str(&line[1..]);
            }
            continue;
        }
        out.push(line.to_string());
    }

    out
}

fn escape(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace(';', "\\;")
        .replace(',', "\\,")
        .replace('\n', "\\n")
}

/// The first part of a compound value: up to a semicolon that is not
/// escaped.
fn first_part(raw: &str) -> &str {
    let mut escaped = false;
    for (at, ch) in raw.char_indices() {
        match ch {
            _ if escaped => escaped = false,
            '\\' => escaped = true,
            ';' => return &raw[..at],
            _ => {}
        }
    }
    raw
}

fn unescape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();

    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('n') | Some('N') => out.push('\n'),
            Some(other) => out.push(other),
            None => break,
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn contact(email: &str, name: &str) -> Contact {
        Contact {
            email: email.into(),
            name: name.into(),
            ..Contact::default()
        }
    }

    #[test]
    fn what_is_exported_reads_back() {
        let list = vec![
            Contact {
                company: "ООО Ромашка; отдел продаж".into(),
                notes: "Звонить после обеда,\nне раньше".into(),
                ..contact("olga@example.com", "Ольга Северова")
            },
            contact("max@example.com", "Максим Дятлов"),
        ];

        let text = export(&list);
        let back = parse(&text);

        assert_eq!(back.len(), 2);
        assert_eq!(back[0].email, "olga@example.com");
        assert_eq!(back[0].name, "Ольга Северова");
        // Workplace and note travel with the person, with characters
        // that are special in a vCard.
        assert_eq!(back[0].company, "ООО Ромашка; отдел продаж");
        assert_eq!(back[0].notes, "Звонить после обеда,\nне раньше");
        assert_eq!(back[1].email, "max@example.com");
        // Those who have none get no empty properties in the file at all.
        assert_eq!(text.matches("ORG:").count(), 1);
        assert_eq!(text.matches("NOTE:").count(), 1);
    }

    #[test]
    fn reads_a_card_from_a_phone() {
        // This is how phones export them: groups before the property name, parameters
        // after semicolons, a long line folded.
        let text = "BEGIN:VCARD\r\nVERSION:3.0\r\n\
N:Северова;Ольга;;;\r\n\
item1.EMAIL;type=INTERNET;type=WORK;type=pref:OLGA@Example.COM\r\n\
ORG:ООО Ромашка;Отдел продаж\r\n\
NOTE:Звонить после\r\n  обеда\r\n\
END:VCARD\r\n";

        let cards = parse(text);
        assert_eq!(cards.len(), 1);
        // The address is lowercased: mail does not tell case apart, and
        // two identical contacts in the book are garbage.
        assert_eq!(cards[0].email, "olga@example.com");
        assert_eq!(cards[0].name, "Ольга Северова");
        assert_eq!(cards[0].company, "ООО Ромашка");
        assert_eq!(cards[0].notes, "Звонить после обеда");
    }

    #[test]
    fn a_card_without_an_address_is_skipped() {
        let text = "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Просто человек\r\nEND:VCARD\r\n";
        assert!(parse(text).is_empty());
    }

    #[test]
    fn markup_characters_do_not_break_fields() {
        let list = vec![contact("kto@example.com", "Иванов, Иван; директор")];
        let text = export(&list);

        // A comma and a semicolon in a name are ordinary, and they must not
        // split the field.
        let back = parse(&text);
        assert_eq!(back[0].name, "Иванов, Иван; директор");
    }
}
