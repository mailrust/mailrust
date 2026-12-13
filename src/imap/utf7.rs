// SPDX-License-Identifier: AGPL-3.0-only
//! Folder names: modified UTF-7.
//!
//! The mail protocol is older than Unicode, and folder names travel in it in a special
//! way: everything that is not Latin is hidden in base64 between `&` and `-`.
//! A folder named "Contracts" in Cyrillic goes to the server as `&BCQEPgQzBD4EMgQ+BEAESw-`, and
//! the server refuses to accept it in plain form.
//!
//! The reverse is needed just as much: a folder created in another
//! mail program reaches us in exactly this form, and we must show it to
//! the person in their own script.

/// Encodes a folder name for the server.
pub fn encode(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut buffer: Vec<u16> = Vec::new();

    for ch in name.chars() {
        // Printable Latin passes as is, except `&` itself, which
        // starts an insertion and is therefore doubled.
        if ch == '&' {
            flush(&mut buffer, &mut out);
            out.push_str("&-");
        } else if ('\u{20}'..='\u{7e}').contains(&ch) {
            flush(&mut buffer, &mut out);
            out.push(ch);
        } else {
            let mut units = [0u16; 2];
            buffer.extend_from_slice(ch.encode_utf16(&mut units));
        }
    }

    flush(&mut buffer, &mut out);
    out
}

/// Flushes what has accumulated into an encoded insertion.
fn flush(buffer: &mut Vec<u16>, out: &mut String) {
    if buffer.is_empty() {
        return;
    }

    let mut bytes = Vec::with_capacity(buffer.len() * 2);
    for unit in buffer.iter() {
        bytes.extend_from_slice(&unit.to_be_bytes());
    }
    buffer.clear();

    // base64 with its own alphabet here: `,` instead of `/`, and there is
    // no padding at all.
    let encoded = base64_encode(&bytes).replace('/', ",");
    out.push('&');
    out.push_str(&encoded);
    out.push('-');
}

/// Turns a folder name back into readable form.
pub fn decode(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();

    while let Some(ch) = chars.next() {
        if ch != '&' {
            out.push(ch);
            continue;
        }

        // `&-` is simply an ampersand.
        if chars.peek() == Some(&'-') {
            chars.next();
            out.push('&');
            continue;
        }

        let mut chunk = String::new();
        for next in chars.by_ref() {
            if next == '-' {
                break;
            }
            chunk.push(next);
        }

        match base64_decode(&chunk.replace(',', "/")) {
            Some(bytes) => {
                let units: Vec<u16> = bytes
                    .chunks_exact(2)
                    .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
                    .collect();
                out.push_str(&String::from_utf16_lossy(&units));
            }
            // Did not decode: show it as is: a damaged name is better than
            // an empty one, at least it shows which folder is meant.
            None => {
                out.push('&');
                out.push_str(&chunk);
                out.push('-');
            }
        }
    }

    out
}

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64_encode(data: &[u8]) -> String {
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;

        out.push(ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(ALPHABET[(n >> 12) as usize & 63] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[(n >> 6) as usize & 63] as char);
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[n as usize & 63] as char);
        }
    }
    out
}

fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut buffer = 0u32;
    let mut bits = 0u32;

    for ch in text.chars() {
        let value = ALPHABET.iter().position(|c| *c as char == ch)? as u32;
        buffer = (buffer << 6) | value;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
        }
    }

    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cyrillic_name_goes_there_and_back() {
        // This is exactly how any other mail client names this folder.
        assert_eq!(encode("Договоры"), "&BBQEPgQzBD4EMgQ+BEAESw-");
        assert_eq!(decode("&BBQEPgQzBD4EMgQ+BEAESw-"), "Договоры");
    }

    #[test]
    fn latin_is_left_alone() {
        assert_eq!(encode("Clients"), "Clients");
        assert_eq!(decode("Clients"), "Clients");
        assert_eq!(encode("INBOX.Work"), "INBOX.Work");
    }

    #[test]
    fn ampersand_is_doubled() {
        assert_eq!(encode("Rock & Roll"), "Rock &- Roll");
        assert_eq!(decode("Rock &- Roll"), "Rock & Roll");
    }

    #[test]
    fn a_mixed_name_is_decoded_piece_by_piece() {
        let name = "Работа 2026";
        let coded = encode(name);
        assert!(coded.contains('&') && coded.ends_with("2026"), "{coded}");
        assert_eq!(decode(&coded), name);
    }

    #[test]
    fn a_damaged_name_is_not_lost() {
        // Garbage instead of base64 must not turn a folder into an empty string.
        assert_eq!(decode("&!!!-"), "&!!!-");
    }
}
