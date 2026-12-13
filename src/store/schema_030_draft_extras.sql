-- A draft keeps everything that will go with the email, not only the text.
--
-- A draft used to hold addresses, subject and body. Everything else lived in
-- the editor form and vanished once it was closed: the sender alias,
-- the attachments of a forwarded email, a read receipt request.
-- Open a forward draft the next day, and the email went out without files and
-- from another address, which you learn from the recipient.
--
-- The set of such details grows with the editor, so they live in
-- one field rather than a column each: JSON, an empty string means "nothing".
ALTER TABLE drafts ADD COLUMN extras TEXT NOT NULL DEFAULT '';

-- Files that wait together with a draft.
--
-- They come from two places. An email pulled from sending ("undo"): its
-- attachments are no longer in the browser but in the built email, and they used to
-- get lost, the editor opened without files. An email did not go out because of an error
-- (a typo in an address): the person just picked the files, and making them
-- pick them again makes no sense.
CREATE TABLE draft_files (
    id         INTEGER PRIMARY KEY,
    draft_id   INTEGER NOT NULL REFERENCES drafts (id) ON DELETE CASCADE,
    name       TEXT    NOT NULL,
    mime       TEXT    NOT NULL,
    bytes      BLOB    NOT NULL,
    created_at INTEGER NOT NULL
);
CREATE INDEX idx_draft_files ON draft_files (draft_id);

-- An email in the queue remembers the draft it grew from.
--
-- "Undo send" returned the email to the editor by taking the already built
-- email apart into fields. That lost what the built email lacks or
-- what cannot be got out of it: the blind copy (it lives only in the envelope),
-- attachments, the sender alias, and an encrypted email came back
-- as ciphertext. Now the draft is simply not deleted until the email has really
-- gone: undo opens the same draft as it was. It is not shown in the drafts list
-- meanwhile: see `drafts::HELD`.
ALTER TABLE outbox ADD COLUMN draft_id INTEGER;
CREATE INDEX idx_outbox_draft ON outbox (draft_id) WHERE draft_id IS NOT NULL;

-- Copies of drafts on the mail server that are due for removal.
--
-- A draft travels to the server's Drafts folder so it can be seen from a
-- phone. But when the email was sent or the draft deleted, the copy on the
-- server stayed: in another mail program the Drafts folder piled up
-- emails long since delivered. Here we record what to remove; a background
-- job removes it: the server may not be answering at that second.
CREATE TABLE draft_graves (
    draft_id   INTEGER NOT NULL,
    account_id INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    created_at INTEGER NOT NULL,
    PRIMARY KEY (draft_id, account_id)
);
