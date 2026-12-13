-- Email kind: from a person, a newsletter or a notification.
--
-- In the inbox of someone who runs dozens of sites, nine emails out of ten are
-- not written by people: newsletters, invoices, search engine reports, hosting
-- notices. A client's email drowns among them. The kind is determined once,
-- at indexing, from the headers (see `kind.rs`), and the inbox
-- splits into tabs as in Gmail: Primary, Newsletters, Updates.
ALTER TABLE messages ADD COLUMN kind TEXT NOT NULL DEFAULT 'people';

-- Where the person told us to put a sender's emails. The header rule
-- makes mistakes: an email from a website form is sent by a robot, yet it is needed as a client's
-- email. The person's word beats the guess, and it is their own: in
-- a shared mailbox everyone sorts differently, so the row belongs to the person, not
-- to the email.
CREATE TABLE sender_kinds (
    user_id    INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    address    TEXT    NOT NULL,
    kind       TEXT    NOT NULL,
    created_at INTEGER NOT NULL,
    PRIMARY KEY (user_id, address)
) WITHOUT ROWID;

-- Which newsletters the person unsubscribed from and when. The unsubscribe goes
-- outside and cannot be taken back; the row exists so that the Subscriptions screen
-- shows the request was already sent, and makes it visible if the sender
-- ignored it and keeps writing.
CREATE TABLE unsubscribed (
    user_id INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    address TEXT    NOT NULL,
    at      INTEGER NOT NULL,
    PRIMARY KEY (user_id, address)
) WITHOUT ROWID;

-- The Subscriptions screen groups newsletters by sender.
CREATE INDEX idx_messages_unsub ON messages (from_addr, received_at DESC) WHERE list_unsubscribe IS NOT NULL;
