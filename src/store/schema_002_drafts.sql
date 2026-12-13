-- Drafts.
--
-- Kept here and not in the Drafts folder on the IMAP server, on purpose:
-- autosave fires every few seconds, and every save over
-- IMAP is an APPEND of the whole email plus deleting the previous copy. A hundred such
-- rounds per email would turn the folder into a dump and load the server with
-- work that can be skipped. A draft goes to IMAP once: when
-- the person closes the editor for long or sends the email.

CREATE TABLE drafts (
    id           INTEGER PRIMARY KEY,
    user_id      INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    -- The mailbox we write from. It could be deleted while the draft waited,
    -- so the link is soft, without cascade: the email text matters more.
    account_id   INTEGER,

    to_addrs     TEXT NOT NULL DEFAULT '',
    cc_addrs     TEXT NOT NULL DEFAULT '',
    bcc_addrs    TEXT NOT NULL DEFAULT '',
    subject      TEXT NOT NULL DEFAULT '',
    body         TEXT NOT NULL DEFAULT '',

    -- Reply or forward: so that a draft that waited a week still
    -- lands in its thread.
    in_reply_to  TEXT,
    refs         TEXT,

    created_at   INTEGER NOT NULL,
    updated_at   INTEGER NOT NULL
);

CREATE INDEX idx_drafts_user ON drafts (user_id, updated_at DESC);
