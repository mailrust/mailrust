// SPDX-License-Identifier: AGPL-3.0-only
//! Domain types. Exactly what lives in the database and goes into the API.

use serde::{Deserialize, Serialize};

/// How long an email counts as fresh after arrival, in seconds.
///
/// The line between "new mail" and "archive". Migrating from an old server,
/// importing an archive and resyncing a folder put years-old emails into the index,
/// and to the client they look freshly arrived.
/// They must not get an auto-reply or a notification. Three days is a margin
/// for the weekend: mail that waited on the server while the client was off
/// stays new.
///
/// One number for everyone who asks "is this a new email?": the auto-responder and
/// notifications.
pub const FRESH_MAIL_SECS: i64 = 3 * 86_400;

/// Email flags as a bit mask.
///
/// In IMAP they arrive as strings (`\Seen`, `\Answered`), but storing strings in the
/// database means filtering with `LIKE` instead of an index. A mask gives
/// "unread in this folder" with one fast condition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Flags(pub u32);

impl Flags {
    pub const NONE: u32 = 0;
    pub const SEEN: u32 = 1 << 0;
    pub const ANSWERED: u32 = 1 << 1;
    pub const FLAGGED: u32 = 1 << 2;
    pub const DRAFT: u32 = 1 << 3;
    pub const DELETED: u32 = 1 << 4;
    pub const FORWARDED: u32 = 1 << 6;

    pub fn has(self, bit: u32) -> bool {
        self.0 & bit != 0
    }

    pub fn is_seen(self) -> bool {
        self.has(Self::SEEN)
    }
}

/// A folder's role. Determined by SPECIAL-USE, and if the server does not
/// support it, by name. Needed so that Sent is Sent
/// in any language and on any server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FolderRole {
    Inbox,
    Sent,
    Drafts,
    Trash,
    Junk,
    Archive,
}

impl FolderRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Inbox => "inbox",
            Self::Sent => "sent",
            Self::Drafts => "drafts",
            Self::Trash => "trash",
            Self::Junk => "junk",
            Self::Archive => "archive",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "inbox" => Self::Inbox,
            "sent" => Self::Sent,
            "drafts" => Self::Drafts,
            "trash" => Self::Trash,
            "junk" => Self::Junk,
            "archive" => Self::Archive,
            _ => return None,
        })
    }

    /// A guess by the folder name: the fallback when the server says nothing about
    /// SPECIAL-USE. Russian names are a must: hosting panels set them.
    pub fn guess_by_name(path: &str) -> Option<Self> {
        let name = path
            .rsplit(['/', '.'])
            .next()
            .unwrap_or(path)
            .trim()
            .to_lowercase();

        Some(match name.as_str() {
            "inbox" | "входящие" => Self::Inbox,
            "sent" | "sent items" | "sent messages" | "отправленные" => Self::Sent,
            "drafts" | "черновики" => Self::Drafts,
            "trash" | "deleted items" | "корзина" | "удалённые" | "удаленные" => Self::Trash,
            "junk" | "spam" | "bulk mail" | "спам" | "нежелательная почта" => Self::Junk,
            "archive" | "архив" => Self::Archive,
            _ => return None,
        })
    }
}

/// The connection encryption method.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Security {
    /// TLS from the first byte (IMAPS 993 / SMTPS 465).
    Tls,
    /// A plain connection upgraded via STARTTLS (143 / 587).
    Starttls,
    /// No encryption. Only for localhost, marked red in the UI.
    None,
}

impl Security {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tls => "tls",
            Self::Starttls => "starttls",
            Self::None => "none",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "tls" => Self::Tls,
            "starttls" => Self::Starttls,
            "none" => Self::None,
            _ => return None,
        })
    }
}

/// A user's role inside mailrust.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Admin,
    User,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Admin => "admin",
            Self::User => "user",
        }
    }
}

/// An email list row: what has to be drawn and nothing more.
/// The body does not get here: a list of 50,000 emails must not pull bodies.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MessageSummary {
    pub id: i64,
    pub account_id: i64,
    pub folder_id: i64,
    pub uid: u32,
    pub subject: String,
    pub from_name: String,
    pub from_addr: String,
    pub preview: String,
    pub received_at: i64,
    /// The time by which the email stands in the list.
    ///
    /// Usually the same as `received_at`, but for an email back from snoozed
    /// it is the moment of return. Otherwise a woken email would go down to its
    /// old place by date, and the person would not see it, while they snoozed it
    /// precisely to see it.
    pub list_at: i64,
    pub size: i64,
    pub flags: Flags,
    /// The email's labels: IMAP flags separated by spaces.
    pub keywords: String,
    pub has_attachments: bool,
    pub thread_id: Option<i64>,
    /// Until when the email is snoozed.
    pub snoozed_until: Option<i64>,
    /// The email's files as a JSON string, for the badges in the list row. `None` means
    /// the email has not been parsed yet.
    pub files: Option<String>,
}

/// A whole email: everything the reading screen needs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MessageFull {
    pub id: i64,
    pub account_id: i64,
    pub folder_id: i64,
    pub uid: u32,
    /// The email's `Message-ID`. A reply needs it: by it the email lands in the same
    /// thread at the recipient, not as a separate branch.
    pub message_id: Option<String>,
    /// The `References` chain of the original email: we continue it rather than start our own.
    pub refs: Option<String>,
    /// The thread the email was assigned to at indexing.
    pub thread_id: Option<i64>,
    pub subject: String,
    pub from_name: String,
    pub from_addr: String,
    pub reply_to_addr: String,
    pub to_addrs: Vec<String>,
    pub cc_addrs: Vec<String>,
    pub received_at: i64,
    pub size: i64,
    pub flags: Flags,
    /// The email's labels: IMAP user flags separated by spaces.
    pub keywords: String,
    /// Until when the email is snoozed.
    pub snoozed_until: Option<i64>,
    pub has_attachments: bool,
    pub spf_result: Option<String>,
    pub dkim_result: Option<String>,
    pub dmarc_result: Option<String>,
    pub list_unsubscribe: Option<String>,
    /// The email's kind by its headers: `people`, `news`, `auto`.
    pub kind: String,
    /// The path to the raw email on disk. `None` means not yet downloaded from the server.
    pub body_path: Option<String>,
    /// The folder's path on the server: needed to select it before loading the body.
    pub folder_path: String,
}
