-- Mailbox access.
--
-- Until now a mailbox belonged to one person: `accounts` held `user_id`,
-- and every query filtered by it. That was enough for one owner,
-- but a shared mailbox (`info@`, `sales@`, support) cannot be done that way: it has
-- several people, each with their own powers.
--
-- So the link is moved out. `accounts.user_id` stays: it is the person who
-- connected the mailbox and whose passwords it encrypts, the owner. Who can do what
-- with the mailbox is now described by this table.

CREATE TABLE account_access (
    account_id INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    user_id    INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,

    -- read:   read, search, download attachments;
    -- work:   plus reply, archive, mark as spam;
    -- manage: plus change mailbox settings and grant access.
    level      TEXT NOT NULL DEFAULT 'work'
               CHECK (level IN ('read', 'work', 'manage')),

    created_at INTEGER NOT NULL,

    PRIMARY KEY (account_id, user_id)
);

CREATE INDEX idx_access_user ON account_access (user_id);

-- Carry over what already exists: every current owner gets full
-- rights to their mailboxes. Without this the mail would simply vanish from the
-- interface after the update: formally nobody would have access.
INSERT INTO account_access (account_id, user_id, level, created_at)
SELECT id, user_id, 'manage', strftime('%s', 'now') FROM accounts;
