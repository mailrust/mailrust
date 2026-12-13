// SPDX-License-Identifier: AGPL-3.0-only
//! Text from attachments, so that search finds what is inside files too.
//!
//! A contract, an invoice, a statement: half of what matters in business correspondence comes
//! as a separate file, not as the email text. A client that searches only the
//! body answers "nothing found" to the query "invoice number", although the invoice
//! lies in this very mailbox.
//!
//! We parse with the system `pdftotext` from poppler: our own PDF parser
//! is a separate project for years, while poppler is installed on any server where
//! documents are handled at all. Without it there is simply no text from
//! attachments; everything else keeps working.

use mail_parser::MimeHeaders;
use std::io::Write;
use std::process::{Command, Stdio};

/// We do not read more than this from one file.
///
/// Scans of a hundred pages give megabytes of text nobody will ever
/// find: search goes by the first paragraphs, not by the whole volume.
const MAX_TEXT: usize = 40_000;

/// Bigger files are left alone: parsing one costs seconds, and sync
/// goes through all emails in a row.
const MAX_FILE: usize = 25 * 1024 * 1024;

/// How many attachments we parse in one email.
const MAX_PARTS: usize = 5;

/// Collects text from an email's attachments.
///
/// An empty string is an ordinary answer: most emails have no attachments at all.
pub fn text_of_attachments(raw: &[u8]) -> String {
    let Some(parsed) = mail_parser::MessageParser::default().parse(raw) else {
        return String::new();
    };

    let mut out = String::new();

    for part in parsed.attachments().take(MAX_PARTS) {
        let name = part.attachment_name().unwrap_or_default().to_lowercase();
        let mime = part
            .content_type()
            .map(|c| {
                format!(
                    "{}/{}",
                    c.ctype(),
                    c.subtype().unwrap_or_default()
                )
            })
            .unwrap_or_default()
            .to_lowercase();

        let contents = part.contents();
        if contents.len() > MAX_FILE {
            continue;
        }

        // The type is taken both from the header and from the name: mail programs all
        // too often send a PDF as `application/octet-stream`.
        let looks_pdf = mime.contains("pdf") || name.ends_with(".pdf");
        let looks_plain = mime.starts_with("text/")
            || name.ends_with(".txt")
            || name.ends_with(".csv")
            || name.ends_with(".md");
        // Contracts and invoices travel in these two formats more often than in all
        // the others put together: the promise "we search inside attachments",
        // kept only for PDF, held for a quarter of the files.
        let looks_docx = name.ends_with(".docx")
            || mime.contains("wordprocessingml");
        let looks_xlsx = name.ends_with(".xlsx")
            || mime.contains("spreadsheetml");

        let text = if looks_pdf {
            pdf_text(contents)
        } else if looks_docx {
            office_text(contents, Office::Word)
        } else if looks_xlsx {
            office_text(contents, Office::Sheet)
        } else if looks_plain {
            String::from_utf8_lossy(contents).to_string()
        } else {
            continue;
        };

        if text.trim().is_empty() {
            continue;
        }

        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(text.trim());

        if out.len() >= MAX_TEXT {
            out.truncate(MAX_TEXT);
            break;
        }
    }

    out
}

/// Text from a PDF.
///
/// The file is passed to the process's input, not through a temporary file on disk:
/// the content of someone else's email must not settle in `/tmp`, where
/// any user of the machine could read it.
fn pdf_text(bytes: &[u8]) -> String {
    let child = Command::new("pdftotext")
        .args(["-q", "-enc", "UTF-8", "-", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn();

    let Ok(mut child) = child else {
        // poppler is not installed: that is not the email's error.
        return String::new();
    };

    if let Some(stdin) = child.stdin.as_mut() {
        // A broken write means the parser closed its input by itself: with a broken
        // PDF that is common, and there is no reason to fail here.
        stdin.write_all(bytes).ok();
    }
    drop(child.stdin.take());

    match child.wait_with_output() {
        Ok(out) => {
            let text = String::from_utf8_lossy(&out.stdout);
            squash(&text)
        }
        Err(_) => String::new(),
    }
}

/// Collapses spaces and line breaks.
///
/// A PDF gives text in columns, with line breaks in the middle of sentences; without this
/// a column of separate words settles in the search index.
fn squash(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(MAX_TEXT));
    let mut space = false;

    for ch in raw.chars() {
        if ch.is_whitespace() {
            space = true;
            continue;
        }
        if space && !out.is_empty() {
            out.push(' ');
        }
        space = false;
        out.push(ch);
        if out.len() >= MAX_TEXT {
            break;
        }
    }

    out
}

/// What exactly we parse: Word keeps text in the document body, Excel
/// in the shared string table.
#[derive(Clone, Copy)]
enum Office {
    Word,
    Sheet,
}

/// Text from `.docx` and `.xlsx`.
///
/// Both formats are a zip with XML inside, so a third-party program is not
/// needed here: we open the archive anyway to extract attachments.
///
/// We parse not with a full XML parser but by picking text nodes:
/// we need words for search, not the document structure. Headings,
/// headers, footers and formatting are lost on purpose: nobody searches by them.
///
/// From Word we take `word/document.xml`, from Excel `xl/sharedStrings.xml`:
/// all of the workbook's text values lie there at once, and numbers are useless
/// for search.
fn office_text(bytes: &[u8], kind: Office) -> String {
    let cursor = std::io::Cursor::new(bytes);
    let Ok(mut archive) = zip::ZipArchive::new(cursor) else {
        // Not an archive or a broken file: no reason to fail on the email.
        return String::new();
    };

    let wanted: &[&str] = match kind {
        Office::Word => &["word/document.xml"],
        Office::Sheet => &["xl/sharedStrings.xml"],
    };

    let mut out = String::new();
    for entry in wanted {
        let Ok(mut file) = archive.by_name(entry) else {
            continue;
        };
        let mut xml = String::new();
        if std::io::Read::read_to_string(&mut file, &mut xml).is_err() {
            continue;
        }
        out.push_str(&xml_text(&xml));
        if out.len() >= MAX_TEXT {
            break;
        }
    }

    out
}

/// Words from XML: the content of `<w:t>` and `<t>` nodes, everything else is skipped.
///
/// Word breaks the markup inside a paragraph into pieces (`<w:t>Invoice</w:t><w:t> No.
/// 12</w:t>`), so the pieces are glued together in a row, and a paragraph boundary is marked
/// with a space: otherwise neighbouring words would stick together into one.
fn xml_text(xml: &str) -> String {
    let mut out = String::new();
    let mut rest = xml;

    while let Some(open) = rest.find("<w:t") .or_else(|| rest.find("<t")) {
        rest = &rest[open..];
        // Skip the tag itself together with its attributes.
        let Some(gt) = rest.find('>') else { break };
        // A self-closing tag carries no text.
        if rest[..gt].ends_with('/') {
            rest = &rest[gt + 1..];
            continue;
        }
        rest = &rest[gt + 1..];
        let Some(close) = rest.find("</") else { break };
        let chunk = &rest[..close];
        if !chunk.is_empty() {
            out.push_str(&unescape(chunk));
            out.push(' ');
        }
        rest = &rest[close..];
        if out.len() >= MAX_TEXT {
            break;
        }
    }

    out
}

/// The five mandatory XML entities. Nothing else occurs in document text,
/// and there is no point pulling in a parser for them.
fn unescape(raw: &str) -> String {
    raw.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spaces_and_line_breaks_collapse() {
        assert_eq!(squash("Invoice  No.\n\n 42\tof\nMarch "), "Invoice No. 42 of March");
        assert_eq!(squash("   "), "");
    }

    #[test]
    fn an_email_without_attachments_gives_nothing() {
        let raw = b"Subject: hi\r\nContent-Type: text/plain\r\n\r\nprivet\r\n";
        assert!(text_of_attachments(raw).is_empty());
    }

    /// Builds a real zip with one file inside: that is how
    /// `.docx` and `.xlsx` are made.
    fn zip_with(entry: &str, xml: &str) -> Vec<u8> {
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut zip = zip::ZipWriter::new(&mut buf);
            zip.start_file(entry, zip::write::SimpleFileOptions::default())
                .expect("file created");
            std::io::Write::write_all(&mut zip, xml.as_bytes()).expect("written");
            zip.finish().expect("archive closed");
        }
        buf.into_inner()
    }

    #[test]
    fn word_document_text_is_glued_from_pieces() {
        // Word breaks a paragraph into pieces on any formatting change: we glue them.
        let xml = r#"<?xml version="1.0"?><w:document><w:body><w:p>
            <w:r><w:t>Invoice</w:t></w:r><w:r><w:t xml:space="preserve"> No. 42</w:t></w:r>
            </w:p><w:p><w:r><w:t>Acme Ltd &amp; partners</w:t></w:r></w:p>
            </w:body></w:document>"#;
        let text = office_text(&zip_with("word/document.xml", xml), Office::Word);
        assert!(text.contains("Invoice"), "the word from the first piece was not found: {text}");
        assert!(text.contains("42"), "the number from the second piece was not found: {text}");
        assert!(text.contains("& partners"), "the &amp; entity was not decoded: {text}");
    }

    #[test]
    fn excel_table_values_come_from_the_shared_string_table() {
        let xml = r#"<?xml version="1.0"?><sst><si><t>Contract 7</t></si>
            <si><t>Smith</t></si><si><t/></si></sst>"#;
        let text = office_text(&zip_with("xl/sharedStrings.xml", xml), Office::Sheet);
        assert!(text.contains("Contract 7"), "the first cell is missing: {text}");
        assert!(text.contains("Smith"), "the second cell is missing: {text}");
    }

    #[test]
    fn a_broken_file_does_not_break_parsing() {
        assert!(office_text("this is not an archive at all".as_bytes(), Office::Word).is_empty());
        // An archive without the needed file inside is a normal situation too.
        assert!(office_text(&zip_with("docProps/app.xml", "<x/>"), Office::Word).is_empty());
    }
}
