-- mailrust: the storage schema (SQLite).
--
-- Principle: emails live in IMAP, here is only the INDEX and the search index.
-- The database can be wiped entirely: it rebuilds from the mail. The only thing
-- that must not be lost is users/accounts/contacts/rules (they are not in IMAP).
--
-- Time everywhere is unix seconds (INTEGER), UTC. No string dates.

PRAGMA foreign_keys = ON;

-- ---------------------------------------------------------------------------
-- Users of mailrust itself (not mailboxes!).
-- Multi-user from day one: everything else hangs off user_id.
-- ---------------------------------------------------------------------------
CREATE TABLE users (
    id            INTEGER PRIMARY KEY,
    login         TEXT    NOT NULL COLLATE NOCASE,
    display_name  TEXT    NOT NULL DEFAULT '',
    password_hash TEXT    NOT NULL,              -- argon2id
    role          TEXT    NOT NULL DEFAULT 'user' CHECK (role IN ('admin','user')),
    totp_secret   BLOB,                          -- encrypted with the master key, NULL = 2FA off
    locale        TEXT    NOT NULL DEFAULT 'ru',
    is_active     INTEGER NOT NULL DEFAULT 1,
    created_at    INTEGER NOT NULL,
    last_login_at INTEGER
);
CREATE UNIQUE INDEX idx_users_login ON users (login);

-- Web sessions. Only the token hash is kept: a database leak does not let anyone sign in as the user.
CREATE TABLE sessions (
    id          INTEGER PRIMARY KEY,
    user_id     INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    token_hash  BLOB    NOT NULL,
    user_agent  TEXT    NOT NULL DEFAULT '',
    ip          TEXT    NOT NULL DEFAULT '',
    created_at  INTEGER NOT NULL,
    expires_at  INTEGER NOT NULL,
    last_seen_at INTEGER NOT NULL
);
CREATE UNIQUE INDEX idx_sessions_token ON sessions (token_hash);
CREATE INDEX idx_sessions_user ON sessions (user_id, expires_at);

-- ---------------------------------------------------------------------------
-- Connected mailboxes.
-- IMAP/SMTP passwords are stored encrypted (chacha20poly1305), the key is outside the database.
-- ---------------------------------------------------------------------------
CREATE TABLE accounts (
    id             INTEGER PRIMARY KEY,
    user_id        INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    label          TEXT    NOT NULL,             -- how to show it in the mailbox list
    email          TEXT    NOT NULL,
    color          TEXT    NOT NULL DEFAULT '',  -- the domain mark in the unified inbox

    imap_host      TEXT    NOT NULL,
    imap_port      INTEGER NOT NULL DEFAULT 993,
    imap_security  TEXT    NOT NULL DEFAULT 'tls' CHECK (imap_security IN ('tls','starttls','none')),
    imap_user      TEXT    NOT NULL,
    imap_secret    BLOB    NOT NULL,

    smtp_host      TEXT    NOT NULL,
    smtp_port      INTEGER NOT NULL DEFAULT 465,
    smtp_security  TEXT    NOT NULL DEFAULT 'tls' CHECK (smtp_security IN ('tls','starttls','none')),
    smtp_user      TEXT    NOT NULL,
    smtp_secret    BLOB    NOT NULL,

    signature      TEXT    NOT NULL DEFAULT '',
    sync_enabled   INTEGER NOT NULL DEFAULT 1,
    sort_order     INTEGER NOT NULL DEFAULT 0,
    last_sync_at   INTEGER,
    last_error     TEXT,                         -- the last sync error, for the UI
    created_at     INTEGER NOT NULL
);
CREATE INDEX idx_accounts_user ON accounts (user_id, sort_order);

-- ---------------------------------------------------------------------------
-- IMAP folders.
-- uid_validity: if the server changed it, the folder's whole cache is invalid and
-- resyncs from scratch. The trap almost every client falls into.
-- ---------------------------------------------------------------------------
CREATE TABLE folders (
    id             INTEGER PRIMARY KEY,
    account_id     INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    path           TEXT    NOT NULL,             -- full path on the server, as is
    display_name   TEXT    NOT NULL,
    delimiter      TEXT    NOT NULL DEFAULT '/',
    role           TEXT    CHECK (role IN ('inbox','sent','drafts','trash','junk','archive')),
    subscribed     INTEGER NOT NULL DEFAULT 1,
    selectable     INTEGER NOT NULL DEFAULT 1,

    uid_validity   INTEGER,
    uid_next       INTEGER,
    highest_modseq INTEGER,                      -- CONDSTORE: only changes are caught up
    total_count    INTEGER NOT NULL DEFAULT 0,
    unseen_count   INTEGER NOT NULL DEFAULT 0,
    last_sync_at   INTEGER,
    sort_order     INTEGER NOT NULL DEFAULT 0
);
CREATE UNIQUE INDEX idx_folders_path ON folders (account_id, path);
CREATE INDEX idx_folders_role ON folders (account_id, role);

-- ---------------------------------------------------------------------------
-- Emails: the index itself. The body is NOT stored here, only the path to the file.
--
-- flags is a bit mask (see store::models::Flags):
--   1 seen, 2 answered, 4 flagged, 8 draft, 16 deleted, 32 recent, 64 forwarded
-- ---------------------------------------------------------------------------
CREATE TABLE messages (
    id             INTEGER PRIMARY KEY,
    account_id     INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    folder_id      INTEGER NOT NULL REFERENCES folders (id)  ON DELETE CASCADE,
    uid            INTEGER NOT NULL,

    message_id     TEXT,                         -- the Message-ID header
    in_reply_to    TEXT,
    refs           TEXT,                         -- References, as received
    thread_id      INTEGER,                      -- id of the thread root (JWZ), NULL until stitched

    subject        TEXT    NOT NULL DEFAULT '',
    from_name      TEXT    NOT NULL DEFAULT '',
    from_addr      TEXT    NOT NULL DEFAULT '',
    reply_to_addr  TEXT    NOT NULL DEFAULT '',  -- differing from from_addr is a phishing signal
    to_addrs       TEXT    NOT NULL DEFAULT '',  -- JSON array
    cc_addrs       TEXT    NOT NULL DEFAULT '',
    bcc_addrs      TEXT    NOT NULL DEFAULT '',

    sent_at        INTEGER,                      -- the Date header, may lie
    received_at    INTEGER NOT NULL,             -- INTERNALDATE, sorted by it
    size           INTEGER NOT NULL DEFAULT 0,

    flags          INTEGER NOT NULL DEFAULT 0,
    keywords       TEXT    NOT NULL DEFAULT '',  -- user labels, JSON
    has_attachments INTEGER NOT NULL DEFAULT 0,
    preview        TEXT    NOT NULL DEFAULT '',  -- the first ~200 characters for the list

    -- Sender authentication: Authentication-Results is parsed once
    -- at indexing, so the UI draws the badge without parsing headers on the fly.
    spf_result     TEXT,
    dkim_result    TEXT,
    dmarc_result   TEXT,
    list_unsubscribe TEXT,                       -- for one-click unsubscribe

    body_path      TEXT,                         -- the raw email file, NULL = not downloaded
    body_fetched_at INTEGER,

    snoozed_until  INTEGER,                      -- a snoozed email
    indexed_at     INTEGER NOT NULL
);
CREATE UNIQUE INDEX idx_messages_uid    ON messages (folder_id, uid);
CREATE INDEX idx_messages_list          ON messages (folder_id, received_at DESC);
CREATE INDEX idx_messages_unified       ON messages (account_id, received_at DESC);
CREATE INDEX idx_messages_thread        ON messages (thread_id, received_at);
CREATE INDEX idx_messages_msgid         ON messages (message_id);
CREATE INDEX idx_messages_from          ON messages (from_addr, received_at DESC);
CREATE INDEX idx_messages_snoozed       ON messages (snoozed_until) WHERE snoozed_until IS NOT NULL;

-- Attachments: metadata kept apart, to search by file name without touching the body.
CREATE TABLE attachments (
    id           INTEGER PRIMARY KEY,
    message_id   INTEGER NOT NULL REFERENCES messages (id) ON DELETE CASCADE,
    part_id      TEXT    NOT NULL,               -- the MIME path of the part, e.g. "2.1"
    filename     TEXT    NOT NULL DEFAULT '',
    mime_type    TEXT    NOT NULL DEFAULT '',
    size         INTEGER NOT NULL DEFAULT 0,
    is_inline    INTEGER NOT NULL DEFAULT 0,
    content_id   TEXT
);
CREATE INDEX idx_attachments_msg ON attachments (message_id);

-- ---------------------------------------------------------------------------
-- Full-text search. This is what the whole database was started for:
-- one query searches ALL mailboxes at once.
--
-- rowid = messages.id: one to one, joined directly.
-- unicode61 + remove_diacritics 2 splits Cyrillic text correctly.
-- ---------------------------------------------------------------------------
CREATE VIRTUAL TABLE messages_fts USING fts5 (
    subject,
    sender,        -- the sender's name and address in one string
    recipients,
    body,          -- the text version of the email, cut to a reasonable size
    filenames,     -- attachment names
    tokenize = 'unicode61 remove_diacritics 2'
);

-- ---------------------------------------------------------------------------
-- Contacts. Collected automatically from the mail and edited by hand.
-- ---------------------------------------------------------------------------
CREATE TABLE contacts (
    id           INTEGER PRIMARY KEY,
    user_id      INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    email        TEXT    NOT NULL COLLATE NOCASE,
    display_name TEXT    NOT NULL DEFAULT '',
    company      TEXT    NOT NULL DEFAULT '',
    notes        TEXT    NOT NULL DEFAULT '',
    is_auto      INTEGER NOT NULL DEFAULT 1,     -- 1 = picked up automatically
    sent_count   INTEGER NOT NULL DEFAULT 0,     -- the more we write, the higher in autocomplete
    recv_count   INTEGER NOT NULL DEFAULT 0,
    last_seen_at INTEGER,
    created_at   INTEGER NOT NULL
);
CREATE UNIQUE INDEX idx_contacts_email ON contacts (user_id, email);
CREATE INDEX idx_contacts_rank ON contacts (user_id, sent_count DESC);

-- ---------------------------------------------------------------------------
-- Service tables
-- ---------------------------------------------------------------------------

-- Settings: one row = one key. user_id NULL = a global setting.
CREATE TABLE settings (
    id      INTEGER PRIMARY KEY,
    user_id INTEGER REFERENCES users (id) ON DELETE CASCADE,
    key     TEXT    NOT NULL,
    value   TEXT    NOT NULL
);
CREATE UNIQUE INDEX idx_settings_key ON settings (COALESCE(user_id, 0), key);

-- The log of sign-ins and important actions. Needed both for security and for Enterprise.
CREATE TABLE audit_log (
    id         INTEGER PRIMARY KEY,
    user_id    INTEGER REFERENCES users (id) ON DELETE SET NULL,
    action     TEXT    NOT NULL,
    detail     TEXT    NOT NULL DEFAULT '',
    ip         TEXT    NOT NULL DEFAULT '',
    created_at INTEGER NOT NULL
);
CREATE INDEX idx_audit_user ON audit_log (user_id, created_at DESC);
