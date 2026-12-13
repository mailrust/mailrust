// SPDX-License-Identifier: AGPL-3.0-only
//! Dangerous attachments: what in an email can do harm if opened.
//!
//! Mail brings not only documents. A program disguised as an invoice, an archive
//! with a password "from the email", a page with a fake sign-in form are the three
//! most common ways an email becomes trouble. An antivirus does not always catch
//! them: it does not know a fresh program yet, it cannot look into a password-protected
//! archive at all, and a fake page is not a virus.
//!
//! Here is what can be said about a file without knowing viruses: by its name and by
//! its first bytes. This is not a ban but a word to the person before they
//! open the file: "this is a program", "the name pretends to be a document".
//! The antivirus check is separate, in `clam.rs`.

/// How a file can be dangerous.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Risk {
    /// Nothing to say.
    None,
    /// A program or script: it runs on a double click.
    Program,
    /// Pretends to be a document: "invoice.pdf.exe", a name with a text direction override
    /// or a program under an image name.
    Disguised,
    /// A document with macros.
    Macros,
    /// A page: it opens in the browser as a site; that is how sign-in forms
    /// are faked.
    Page,
    /// A password-protected archive: nobody can see what is inside.
    Locked,
    /// An archive with a program inside.
    Packed,
}

impl Risk {
    /// The key: the risk is recorded on the email with it, and the words are taken by it
    /// (`risk_<key>`). Empty means no risk.
    pub fn key(self) -> &'static str {
        match self {
            Self::None => "",
            Self::Program => "program",
            Self::Disguised => "disguised",
            Self::Macros => "macros",
            Self::Page => "page",
            Self::Locked => "locked",
            Self::Packed => "packed",
        }
    }

    pub fn from_key(key: &str) -> Self {
        match key {
            "program" => Self::Program,
            "disguised" => Self::Disguised,
            "macros" => Self::Macros,
            "page" => Self::Page,
            "locked" => Self::Locked,
            "packed" => Self::Packed,
            _ => Self::None,
        }
    }

    /// Whether this runs by itself: a program, in whatever guise it
    /// came. The administrator can forbid downloading such files entirely.
    pub fn runs(self) -> bool {
        matches!(self, Self::Program | Self::Disguised | Self::Packed)
    }
}

/// What runs on a double click: programs and installers of three
/// systems, scripts Windows runs by itself, shortcuts and disk
/// images (programs are hidden in them from the "downloaded from the internet" mark).
///
/// Developer scripts (`.py`, `.rb`, `.php`) are deliberately not included:
/// they do not run by themselves, and a warning on every email with code
/// would teach people not to read warnings.
const PROGRAMS: &[&str] = &[
    "exe", "scr", "com", "pif", "bat", "cmd", "msi", "msp", "mst", "msix", "appx", "application", "appref-ms", "gadget", "cpl", "dll", "sys", "drv", "ocx",
    "js", "jse", "vbs", "vbe", "wsf", "wsh", "ws", "ps1", "psm1", "psd1", "hta", "reg", "inf", "scf", "lnk", "url", "chm", "xll", "wll",
    "jar", "jnlp", "apk", "app", "dmg", "pkg", "command", "sh", "bash", "run", "deb", "rpm", "appimage", "desktop",
    "iso", "img", "vhd", "vhdx",
];

/// Office documents with macros.
const MACROS: &[&str] = &["docm", "dotm", "xlsm", "xltm", "xlam", "xlsb", "pptm", "potm", "ppam", "ppsm", "sldm"];

/// Pages: they open in the browser as a site.
const PAGES: &[&str] = &["html", "htm", "xhtml", "xht", "shtml", "mht", "mhtml", "svg"];

/// What a program likes to pretend to be.
const DOCUMENTS: &[&str] = &[
    "pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "rtf", "odt", "ods", "txt", "csv", "jpg", "jpeg", "png", "gif", "bmp", "tif", "tiff", "webp",
    "mp3", "mp4", "avi", "mov", "zip", "rar", "7z",
];

/// The name's extension, lowercase. `None` means there is no extension.
fn extension(name: &str) -> Option<String> {
    let name = name.trim().trim_end_matches('.');
    let (stem, ext) = name.rsplit_once('.')?;
    (!stem.is_empty() && !ext.is_empty() && ext.len() <= 16 && !ext.contains(['/', '\\', ' '])).then(|| ext.to_lowercase())
}

/// What can be said about a file by its name alone.
pub fn by_name(name: &str) -> Risk {
    // The text direction override: "invoicefdp.exe" is shown as "invoiceexe.pdf".
    // These characters have no business in ordinary names.
    if name.chars().any(|c| matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')) {
        return Risk::Disguised;
    }
    let Some(ext) = extension(name) else {
        return Risk::None;
    };
    let ext = ext.as_str();

    if PROGRAMS.contains(&ext) {
        // "invoice.pdf.exe" and "invoice.pdf      .exe": the real extension
        // is hidden behind a familiar one, counting on it not being shown.
        let stem = name.trim().trim_end_matches('.').rsplit_once('.').map(|(stem, _)| stem.trim_end()).unwrap_or_default();
        let inner = extension(stem);
        let padded = name.contains("    ");
        return if padded || inner.is_some_and(|inner| DOCUMENTS.contains(&inner.as_str())) { Risk::Disguised } else { Risk::Program };
    }
    if MACROS.contains(&ext) {
        return Risk::Macros;
    }
    if PAGES.contains(&ext) {
        return Risk::Page;
    }
    Risk::None
}

/// Whether a file starts like a program, whatever its name says.
///
/// Only what is recognised for sure: Windows programs (MZ), Linux
/// (ELF), macOS (Mach-O in both byte orders) and a Windows shortcut. A script
/// or a page under a text name is not caught: on a double click such a file
/// opens as text, and a false alarm on every email with code would teach
/// people not to read alarms.
fn runs_by_bytes(bytes: &[u8]) -> bool {
    // A Windows program has a header after the letters "MZ", and in it
    // the place of the "PE" signature: two letters at the start of a text are not enough for an alarm.
    let windows = bytes.starts_with(b"MZ")
        && bytes.get(0x3C..0x40).is_some_and(|at| {
            let at = u32::from_le_bytes([at[0], at[1], at[2], at[3]]) as usize;
            bytes.get(at..at.saturating_add(4)) == Some(&b"PE\0\0"[..])
        });
    windows
        || bytes.starts_with(b"\x7fELF")
        || bytes.starts_with(&[0xCF, 0xFA, 0xED, 0xFE])
        || bytes.starts_with(&[0xCE, 0xFA, 0xED, 0xFE])
        || bytes.starts_with(&[0xFE, 0xED, 0xFA, 0xCF])
        || bytes.starts_with(&[0xFE, 0xED, 0xFA, 0xCE])
        || bytes.starts_with(&[0x4C, 0x00, 0x00, 0x00, 0x01, 0x14, 0x02, 0x00])
}

/// By how many archive entries we judge whether it is password-protected: an archive is encrypted
/// whole, and the first entries are enough for the answer.
const ZIP_LOOK: usize = 50;

/// What lies in a ZIP archive: `Packed` means a program inside, `Locked` means it is
/// password-protected, `Macros` means it is an Office document with macros inside.
///
/// We look at every single name: the archive listing is already read, and a program
/// must not be allowed to hide behind a thousand harmless files. The names are visible even in
/// a password-protected archive: "a program inside" says more about it than
/// "locked".
fn inside_zip(bytes: &[u8]) -> Risk {
    let Ok(mut archive) = zip::ZipArchive::new(std::io::Cursor::new(bytes)) else {
        return Risk::None;
    };
    let mut found = Risk::None;
    for path in archive.file_names() {
        // A name that is not text cannot be a known dangerous file: skip it.
        let Ok(path) = path else { continue };
        let name = path.rsplit(['/', '\\']).next().unwrap_or_default();
        if name.eq_ignore_ascii_case("vbaProject.bin") {
            found = Risk::Macros;
        } else if by_name(name).runs() {
            return Risk::Packed;
        }
    }
    for index in 0..archive.len().min(ZIP_LOOK) {
        if archive.by_index_raw(index).is_ok_and(|entry| entry.encrypted()) {
            return Risk::Locked;
        }
    }
    found
}

/// What can be said about a file by its name and content. The content outranks
/// the name: a program named as an image stays a program.
pub fn by_content(name: &str, bytes: &[u8]) -> Risk {
    let named = by_name(name);
    if named.runs() {
        return named;
    }
    if runs_by_bytes(bytes) {
        return Risk::Disguised;
    }

    let ext = extension(name).unwrap_or_default();
    // An archive: we look at the listing without unpacking. New-style Office documents
    // are archives too; in them we look only for macros.
    if bytes.starts_with(b"PK\x03\x04") {
        let office = matches!(ext.as_str(), "docx" | "xlsx" | "pptx" | "dotx" | "xltx" | "potx" | "ppsx");
        match inside_zip(bytes) {
            Risk::Macros => return Risk::Macros,
            found @ (Risk::Locked | Risk::Packed) if !office => return found,
            _ => {}
        }
    }
    named
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// The start of a Windows program: "MZ", a header, and the "PE" signature where
    /// it points.
    fn pe() -> Vec<u8> {
        let mut bytes = vec![0u8; 0x80];
        bytes[..2].copy_from_slice(b"MZ");
        bytes[0x3C] = 0x40;
        bytes[0x40..0x44].copy_from_slice(b"PE\0\0");
        bytes
    }

    fn zip_of(entries: &[(&str, &[u8])], password: Option<&str>) -> Vec<u8> {
        let mut out = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for (name, body) in entries {
            let options = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
            match password {
                Some(_) => out.start_file(*name, options).unwrap(),
                None => out.start_file(*name, options).unwrap(),
            }
            out.write_all(body).unwrap();
        }
        let mut bytes = out.finish().unwrap().into_inner();
        if password.is_some() {
            // The "entry encrypted" mark is bit zero of the flags both in the local
            // header and in the central directory: that is what a password-protected archive looks like,
            // and the test has no need to encrypt for real.
            let mut at = 0;
            while at + 10 < bytes.len() {
                if bytes[at..].starts_with(b"PK\x03\x04") {
                    bytes[at + 6] |= 1;
                    at += 30;
                } else if bytes[at..].starts_with(b"PK\x01\x02") {
                    bytes[at + 8] |= 1;
                    at += 46;
                } else {
                    at += 1;
                }
            }
        }
        bytes
    }

    #[test]
    fn programs_macros_and_pages_are_recognised_by_name() {
        for name in ["setup.exe", "Invoice.SCR", "update.msi", "run.bat", "macro.js", "x.vbs", "invoice.lnk", "disk.iso", "app.apk", "tool.jar", "a.ps1", "install.dmg", "x.hta"] {
            assert_eq!(by_name(name), Risk::Program, "{name}");
        }
        for name in ["report.docm", "table.XLSM", "deck.pptm", "book.xlsb"] {
            assert_eq!(by_name(name), Risk::Macros, "{name}");
        }
        for name in ["login.html", "page.HTM", "logo.svg", "saved.mhtml"] {
            assert_eq!(by_name(name), Risk::Page, "{name}");
        }
        for name in ["invoice.pdf", "photo.jpg", "table.xlsx", "notes.txt", "archive.zip", "script.py", "README", "", ".exe", "v1.2", "a.b.c.pdf", "exe", "report.final.docx"] {
            assert_eq!(by_name(name), Risk::None, "{name}");
        }
    }

    #[test]
    fn a_program_disguised_as_a_document_is_called_a_forgery() {
        for name in ["invoice.pdf.exe", "photo.jpg.scr", "Contract.docx.js", "scan.pdf          .exe", "invoice.PDF.Lnk", "archive.zip.exe"] {
            assert_eq!(by_name(name), Risk::Disguised, "{name}");
        }
        // The text direction override: on screen the name reads as "invoiceexe.pdf".
        assert_eq!(by_name("invoice\u{202E}fdp.exe"), Risk::Disguised);
        assert_eq!(by_name("report\u{202E}cod.pdf"), Risk::Disguised, "the character itself is already a forgery, even without a program");
        // Two extensions on an ordinary program are not a forgery: the inner one is not a document.
        assert_eq!(by_name("setup.v2.exe"), Risk::Program);
        assert_eq!(by_name("my.app.exe"), Risk::Program);
        assert!(Risk::Disguised.runs() && Risk::Program.runs() && Risk::Packed.runs());
        assert!(!Risk::Macros.runs() && !Risk::Page.runs() && !Risk::Locked.runs() && !Risk::None.runs());
    }

    #[test]
    fn content_outranks_the_name() {
        // A program named as an image or an invoice.
        assert_eq!(by_content("photo.jpg", &pe()), Risk::Disguised);
        assert_eq!(by_content("invoice.pdf", b"\x7fELF\x02\x01\x01"), Risk::Disguised);
        assert_eq!(by_content("no name", &pe()), Risk::Disguised);
        assert_eq!(by_content("shortcut.pdf", &[0x4C, 0x00, 0x00, 0x00, 0x01, 0x14, 0x02, 0x00, 0x00]), Risk::Disguised);
        // Real documents and images: no words.
        assert_eq!(by_content("invoice.pdf", b"%PDF-1.7\n1 0 obj"), Risk::None);
        assert_eq!(by_content("photo.jpg", b"\xFF\xD8\xFF\xE0\x00\x10JFIF"), Risk::None);
        // A script and markup under a text name are text: on a double click
        // they do not run, and an alarm on every email with code is unnecessary.
        assert_eq!(by_content("notes.txt", b"#!/bin/sh\necho hi\n"), Risk::None);
        assert_eq!(by_content("notes.txt", b"<html> - so starts my note about markup"), Risk::None);
        assert_eq!(by_content("notes.txt", b"MZ is how DOS programs begin, and this note is long enough to hold a header of sixty-four bytes."), Risk::None);
        assert_eq!(by_content("fragment.jpg", b"MZ"), Risk::None);
        assert_eq!(by_content("empty.pdf", b""), Risk::None);
        // What is named as a program stays a program, whatever is inside.
        assert_eq!(by_content("setup.exe", b"%PDF-1.7"), Risk::Program);
        assert_eq!(by_content("page.html", b"<html>"), Risk::Page);
    }

    #[test]
    fn we_look_into_an_archive_without_unpacking() {
        let plain = zip_of(&[("readme.txt", b"hello"), ("docs/price.pdf", b"%PDF")], None);
        assert_eq!(by_content("files.zip", &plain), Risk::None);

        let packed = zip_of(&[("readme.txt", b"hello"), ("docs/Invoice.pdf.exe", b"MZ")], None);
        assert_eq!(by_content("files.zip", &packed), Risk::Packed);
        assert_eq!(by_content("files.zip", &zip_of(&[("run.bat", b"@echo off")], None)), Risk::Packed);
        // An archive named as a document is still an archive with a program.
        assert_eq!(by_content("invoice.pdf", &packed), Risk::Packed);

        let locked = zip_of(&[("invoice.pdf", b"secret")], Some("1234"));
        assert_eq!(by_content("invoice.zip", &locked), Risk::Locked);
        // The names are visible even under a password: a program inside matters more than the lock.
        assert_eq!(by_content("invoice.zip", &zip_of(&[("invoice.pdf.exe", b"secret")], Some("1234"))), Risk::Packed);
        // A program cannot be hidden behind hundreds of harmless files.
        let names: Vec<String> = (0..300).map(|n| format!("page-{n}.txt")).collect();
        let mut many: Vec<(&str, &[u8])> = names.iter().map(|name| (name.as_str(), &b"x"[..])).collect();
        many.push(("last/update.scr", b"MZ"));
        assert_eq!(by_content("scans.zip", &zip_of(&many, None)), Risk::Packed);

        // A new-style Office document is an archive too: in it we look only for macros.
        let docx = zip_of(&[("[Content_Types].xml", b"<Types/>"), ("word/document.xml", b"<w/>")], None);
        assert_eq!(by_content("contract.docx", &docx), Risk::None);
        let with_macros = zip_of(&[("[Content_Types].xml", b"<Types/>"), ("word/vbaProject.bin", b"\xD0\xCF")], None);
        assert_eq!(by_content("contract.docx", &with_macros), Risk::Macros, "macros under an ordinary document name");
        assert_eq!(by_content("table.xlsx", &zip_of(&[("xl/embeddings/tool.exe", b"MZ")], None)), Risk::None, "an object embedded in a document is the antivirus's job");

        // A broken archive and not an archive at all: no words.
        assert_eq!(by_content("files.zip", b"PK\x03\x04 broken"), Risk::None);
        assert_eq!(by_content("files.zip", b"not a zip at all"), Risk::None);
    }

    #[test]
    fn the_risk_key_reads_back() {
        for risk in [Risk::None, Risk::Program, Risk::Disguised, Risk::Macros, Risk::Page, Risk::Locked, Risk::Packed] {
            assert_eq!(Risk::from_key(risk.key()), risk);
        }
        assert_eq!(Risk::from_key("zzz"), Risk::None);
    }
}
