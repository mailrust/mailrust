-- Auto-responder and alias addresses.

-- ---------------------------------------------------------------------------
-- An out-of-office reply.
--
-- Stored per mailbox, not per person: the work address has one reply, the
-- personal another, and they are turned on separately.
--
-- Both ends of the period are required. An auto-responder someone forgot to turn off is
-- a classic: it keeps answering "I am on holiday" half a year after the holiday.
-- ---------------------------------------------------------------------------
CREATE TABLE vacation (
    account_id INTEGER PRIMARY KEY REFERENCES accounts (id) ON DELETE CASCADE,
    enabled    INTEGER NOT NULL DEFAULT 0,
    subject    TEXT    NOT NULL DEFAULT '',
    body       TEXT    NOT NULL DEFAULT '',
    starts_at  INTEGER,
    ends_at    INTEGER,
    created_at INTEGER NOT NULL
);

-- Who has already been answered. The same address does not get the auto-reply
-- a second time: a conversation between two auto-responders is an endless loop, and
-- mail history has seen it more than once.
CREATE TABLE vacation_sent (
    account_id INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    addr       TEXT    NOT NULL COLLATE NOCASE,
    sent_at    INTEGER NOT NULL,
    PRIMARY KEY (account_id, addr)
);

-- ---------------------------------------------------------------------------
-- Aliases: one mailbox can write from several addresses.
--
-- On the server it is one and the same mailbox, but the recipient sees a different
-- sender name: that is how `info@`, `sales@` and a personal address of one
-- person work.
-- ---------------------------------------------------------------------------
CREATE TABLE aliases (
    id         INTEGER PRIMARY KEY,
    account_id INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    email      TEXT    NOT NULL,
    name       TEXT    NOT NULL DEFAULT '',
    signature  TEXT    NOT NULL DEFAULT '',
    created_at INTEGER NOT NULL
);
CREATE UNIQUE INDEX idx_aliases_email ON aliases (account_id, email);
