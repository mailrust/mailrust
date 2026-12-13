-- The shared directory: addresses the whole office knows.
--
-- Everyone's address book is their own and builds from their mail. To a new
-- person it says nothing: the addresses of the accountant, the supplier and
-- the next department they learn by asking out loud. The directory is a book for
-- everyone: one person adds an entry, and the To field suggestion appears for all.
--
-- Besides entries added by hand, the directory knows its own people: the installation's
-- people and their mailbox addresses are not in the table, they come from the mailboxes
-- themselves and so never go stale.
CREATE TABLE shared_contacts (
    id           INTEGER PRIMARY KEY,
    -- The address is stored in lowercase: the same address typed differently
    -- will not become a second entry.
    email        TEXT    NOT NULL COLLATE NOCASE,
    display_name TEXT    NOT NULL DEFAULT '',
    company      TEXT    NOT NULL DEFAULT '',
    notes        TEXT    NOT NULL DEFAULT '',
    -- Who added it: they and the administrator may edit. If the person is deleted,
    -- the entry stays, and only the administrator edits it.
    added_by     INTEGER REFERENCES users (id) ON DELETE SET NULL,
    created_at   INTEGER NOT NULL,
    updated_at   INTEGER NOT NULL
);
CREATE UNIQUE INDEX idx_shared_contacts_email ON shared_contacts (email);
CREATE INDEX idx_shared_contacts_by ON shared_contacts (added_by);
