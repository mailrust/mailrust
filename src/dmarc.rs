// SPDX-License-Identifier: LicenseRef-mailrust-EE
//! DMARC reports: what mail services saw when receiving emails from our
//! domain.
//!
//! A DMARC record can do more than order "unsigned goes to spam". It
//! can name an address (`rua=`), and then Google, Yahoo, Mail.ru and others
//! send a report there once a day: from which addresses emails were sent on behalf of the
//! domain, how many there were and how many passed the check. It is the only
//! view from the other side that comes for free, and usually nobody
//! reads it: the report arrives as an archive with XML inside.
//!
//! Here it reads itself. The report shows what cannot be learned otherwise: that
//! some of your own emails go out unsigned (someone forgot to sign the website's
//! mailing) and that somebody else is sending in the domain's name.

use std::io::Read;

use mail_parser::{MessageParser, MimeHeaders, PartType};

/// How much of an unpacked report we read. A real report is kilobytes;
/// an archive that expands into a gigabyte is not a report.
const MAX_XML: u64 = 8 * 1024 * 1024;

/// A report row: emails from one address with one outcome. An email passed
/// DMARC if at least one of the two matched: the signature or SPF.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub source_ip: String,
    pub count: i64,
    /// What the receiver did: `none`, `quarantine`, `reject`.
    pub disposition: String,
    /// Whether the signature matched the sender's domain.
    pub dkim: String,
    /// Whether the server matched it by SPF.
    pub spf: String,
    pub header_from: String,
}

/// One service's report for one period.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    /// Who sent it: `google.com`, `Yahoo`, `Mail.Ru`.
    pub org: String,
    pub report_id: String,
    /// Which domain the report is about.
    pub domain: String,
    pub begin: i64,
    pub end: i64,
    pub rows: Vec<Row>,
}

/// Whether an email looks like a report, by subject. The standard prescribes its shape:
/// "Report Domain: … Submitter: … Report-ID: …", and services stick to it.
pub fn looks_like_report(subject: &str) -> bool {
    let subject = subject.to_lowercase();
    subject.contains("report domain:") || (subject.contains("dmarc") && subject.contains("report"))
}

/// Takes reports out of an email: `.xml`, `.xml.gz`, `.zip` attachments.
pub fn read(raw: &[u8]) -> Vec<Report> {
    let Some(parsed) = MessageParser::default().parse(raw) else {
        return Vec::new();
    };

    let mut reports = Vec::new();
    for part in &parsed.parts {
        let bytes: &[u8] = match &part.body {
            PartType::Binary(bytes) | PartType::InlineBinary(bytes) => bytes,
            PartType::Text(text) => text.as_bytes(),
            _ => continue,
        };
        let name = part.attachment_name().unwrap_or_default().to_lowercase();
        let kind = part
            .content_type()
            .map(|kind| format!("{}/{}", kind.ctype(), kind.subtype().unwrap_or_default()).to_lowercase())
            .unwrap_or_default();

        let xml = if name.ends_with(".zip") || kind == "application/zip" {
            unzip(bytes)
        } else if name.ends_with(".gz") || kind.contains("gzip") {
            gunzip(bytes)
        } else if name.ends_with(".xml") || kind.ends_with("/xml") {
            Some(String::from_utf8_lossy(bytes).into_owned())
        } else {
            None
        };

        if let Some(report) = xml.as_deref().and_then(parse) {
            reports.push(report);
        }
    }
    reports
}

fn gunzip(bytes: &[u8]) -> Option<String> {
    let mut out = String::new();
    flate2::read::GzDecoder::new(bytes).take(MAX_XML).read_to_string(&mut out).ok()?;
    Some(out)
}

fn unzip(bytes: &[u8]) -> Option<String> {
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes)).ok()?;
    for index in 0..archive.len().min(4) {
        let Ok(file) = archive.by_index(index) else { continue };
        if !file.name().is_ok_and(|name| name.to_lowercase().ends_with(".xml")) {
            continue;
        }
        let mut out = String::new();
        if file.take(MAX_XML).read_to_string(&mut out).is_ok() {
            return Some(out);
        }
    }
    None
}

/// The content of the first tag with this name.
fn tag<'a>(xml: &'a str, name: &str) -> Option<&'a str> {
    blocks(xml, name).into_iter().next()
}

/// The content of all tags with this name, in order.
fn blocks<'a>(xml: &'a str, name: &str) -> Vec<&'a str> {
    let (open, close) = (format!("<{name}"), format!("</{name}>"));
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find(&open) {
        let after = &rest[start + open.len()..];
        // `<record>` and `<record attr="…">` yes; `<records>` is another tag.
        let Some(next) = after.chars().next() else { break };
        if next != '>' && !next.is_whitespace() {
            rest = after;
            continue;
        }
        let Some(body_at) = after.find('>') else { break };
        let body = &after[body_at + 1..];
        let Some(end) = body.find(&close) else { break };
        out.push(&body[..end]);
        rest = &body[end + close.len()..];
    }
    out
}

fn text(xml: &str, name: &str) -> String {
    tag(xml, name)
        .unwrap_or_default()
        .trim()
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
}

/// Parses the report XML. `None` means it is not a DMARC report.
///
/// Our own parsing, by strings: the report schema is flat and has not changed since 2015,
/// and five tags have to be read. The report comes from outside, so anything that does not
/// look as expected is skipped instead of breaking the parse.
pub fn parse(xml: &str) -> Option<Report> {
    let meta = tag(xml, "report_metadata")?;
    let policy = tag(xml, "policy_published")?;
    let range = tag(meta, "date_range").unwrap_or_default();

    let domain = text(policy, "domain").to_lowercase();
    if domain.is_empty() {
        return None;
    }

    let rows = blocks(xml, "record")
        .into_iter()
        .filter_map(|record| {
            let row = tag(record, "row")?;
            let judged = tag(row, "policy_evaluated").unwrap_or_default();
            let source_ip = text(row, "source_ip");
            let count = text(row, "count").parse::<i64>().ok().filter(|count| *count > 0)?;
            if source_ip.parse::<std::net::IpAddr>().is_err() {
                return None;
            }
            Some(Row {
                source_ip,
                count,
                disposition: word(&text(judged, "disposition")),
                dkim: word(&text(judged, "dkim")),
                spf: word(&text(judged, "spf")),
                header_from: text(tag(record, "identifiers").unwrap_or_default(), "header_from").to_lowercase(),
            })
        })
        .take(2000)
        .collect();

    Some(Report {
        org: text(meta, "org_name").chars().take(80).collect(),
        report_id: text(meta, "report_id").chars().take(160).collect(),
        domain,
        begin: text(range, "begin").parse().unwrap_or(0),
        end: text(range, "end").parse().unwrap_or(0),
        rows,
    })
}

/// A word from the report, letters only: this value goes into the database and onto the screen.
fn word(raw: &str) -> String {
    raw.trim().to_lowercase().chars().filter(|c| c.is_ascii_alphabetic()).take(16).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    const XML: &str = r#"<?xml version="1.0" encoding="UTF-8" ?>
<feedback xmlns="urn:ietf:params:xml:ns:dmarc-2.0">
  <report_metadata>
    <org_name>google.com</org_name>
    <email>noreply-dmarc-support@google.com</email>
    <report_id>1234567890</report_id>
    <date_range><begin>1791417600</begin><end>1791503999</end></date_range>
  </report_metadata>
  <policy_published>
    <domain>Fornax.test</domain>
    <adkim>r</adkim><aspf>r</aspf><p>quarantine</p><pct>100</pct>
  </policy_published>
  <record>
    <row>
      <source_ip>203.0.113.7</source_ip>
      <count>41</count>
      <policy_evaluated><disposition>none</disposition><dkim>pass</dkim><spf>pass</spf></policy_evaluated>
    </row>
    <identifiers><header_from>fornax.test</header_from></identifiers>
    <auth_results><dkim><domain>fornax.test</domain><result>pass</result></dkim></auth_results>
  </record>
  <record>
    <row>
      <source_ip>198.51.100.9</source_ip>
      <count>3</count>
      <policy_evaluated><disposition>quarantine</disposition><dkim>fail</dkim><spf>fail</spf></policy_evaluated>
    </row>
    <identifiers><header_from>fornax.test</header_from></identifiers>
  </record>
  <record>
    <row><source_ip>not an address</source_ip><count>5</count></row>
  </record>
  <record>
    <row><source_ip>203.0.113.8</source_ip><count>zero</count></row>
  </record>
</feedback>"#;

    #[test]
    fn a_report_reads_row_by_row() {
        let report = parse(XML).expect("this is a report");
        assert_eq!((report.org.as_str(), report.report_id.as_str(), report.domain.as_str()), ("google.com", "1234567890", "fornax.test"));
        assert_eq!((report.begin, report.end), (1791417600, 1791503999));
        // Rows with garbage instead of an address or a number are skipped.
        assert_eq!(report.rows.len(), 2);
        assert_eq!(
            report.rows[0],
            Row {
                source_ip: "203.0.113.7".into(),
                count: 41,
                disposition: "none".into(),
                dkim: "pass".into(),
                spf: "pass".into(),
                header_from: "fornax.test".into(),
            }
        );
        assert_eq!((report.rows[1].dkim.as_str(), report.rows[1].spf.as_str()), ("fail", "fail"));
        // The signature in `auth_results` is about something else: the outcome comes from
        // `policy_evaluated`, and a deeper `dkim` tag does not override it.
        assert_eq!(report.rows[1].dkim, "fail");
    }

    #[test]
    fn a_non_report_does_not_become_a_report() {
        assert_eq!(parse(""), None);
        assert_eq!(parse("<html><body>hello</body></html>"), None);
        assert_eq!(parse("<feedback><report_metadata></report_metadata></feedback>"), None);
        // A report without a domain belongs to nothing.
        assert_eq!(parse("<feedback><report_metadata/><report_metadata></report_metadata><policy_published><p>none</p></policy_published></feedback>"), None);
    }

    #[test]
    fn a_word_from_the_report_carries_no_markup() {
        let dirty = XML.replace("<disposition>none</disposition>", "<disposition>none&lt;script&gt;</disposition>");
        // Entities are expanded, and everything that is not a letter is dropped.
        assert_eq!(parse(&dirty).unwrap().rows[0].disposition, "nonescript");
    }

    fn letter(name: &str, kind: &str, body: &[u8]) -> Vec<u8> {
        use base64::Engine;
        let packed = base64::engine::general_purpose::STANDARD.encode(body);
        format!(
            "From: noreply-dmarc-support@google.com\r\nTo: dmarc@fornax.test\r\n\
             Subject: Report domain: fornax.test Submitter: google.com Report-ID: 1234567890\r\n\
             MIME-Version: 1.0\r\nContent-Type: {kind}; name=\"{name}\"\r\n\
             Content-Disposition: attachment; filename=\"{name}\"\r\nContent-Transfer-Encoding: base64\r\n\r\n{packed}\r\n"
        )
        .into_bytes()
    }

    #[test]
    fn a_report_comes_out_of_an_archive_of_any_kind() {
        // As Google sends it: zip.
        let mut zipped = std::io::Cursor::new(Vec::new());
        {
            let mut archive = zip::ZipWriter::new(&mut zipped);
            archive
                .start_file("google.com!fornax.test!1791417600!1791503999.xml", zip::write::SimpleFileOptions::default())
                .unwrap();
            archive.write_all(XML.as_bytes()).unwrap();
            archive.finish().unwrap();
        }
        let found = read(&letter("google.com!fornax.test!1791417600!1791503999.zip", "application/zip", zipped.get_ref()));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].rows.len(), 2);

        // As Microsoft sends it: gzip.
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(XML.as_bytes()).unwrap();
        let found = read(&letter("report.xml.gz", "application/gzip", &gz.finish().unwrap()));
        assert_eq!(found.len(), 1);

        // And as is.
        assert_eq!(read(&letter("report.xml", "text/xml", XML.as_bytes())).len(), 1);

        // A damaged archive and a foreign file are not reports, and no panic.
        assert!(read(&letter("report.zip", "application/zip", b"not a zip")).is_empty());
        assert!(read(&letter("report.xml.gz", "application/gzip", b"not gzip")).is_empty());
        assert!(read(&letter("price.pdf", "application/pdf", b"%PDF")).is_empty());
    }

    #[test]
    fn a_report_is_recognised_by_its_subject() {
        assert!(looks_like_report("Report domain: fornax.test Submitter: google.com Report-ID: 123"));
        assert!(looks_like_report("Report Domain: fornax.test; Submitter: Mail.Ru"));
        assert!(looks_like_report("[DMARC] Aggregate report for fornax.test"));
        assert!(!looks_like_report("Weekly report"));
        assert!(!looks_like_report("Report on sales"));
    }
}
