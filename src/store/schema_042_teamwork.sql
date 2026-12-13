-- Teamwork on a mailbox.
--
-- Several people are allowed into a mailbox (`account_access`), and a shared address
-- like info@ gets written to by everyone at once. Without an agreement, two people answer
-- one email and nobody answers another. Here is the agreement itself: who took
-- an email and what was said about it among themselves.
--
-- Both the assignment and the discussion hang on the email by its number (Message-ID), not
-- by a row in the index: the row changes when the email moves to
-- another folder, the number does not. They are shown on the whole thread the
-- email belongs to.
CREATE TABLE assignments (
    id         INTEGER PRIMARY KEY,
    account_id INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    anchor     TEXT    NOT NULL,
    -- Assigned to whom. If the person is removed from the system, the assignment goes with them.
    user_id    INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    -- Who assigned it; zero means that person no longer exists.
    by_user    INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL
);
CREATE UNIQUE INDEX idx_assignments_anchor ON assignments (account_id, anchor);
CREATE INDEX idx_assignments_user ON assignments (user_id);

-- Discussion of an email among the team. It never goes outside: it is not
-- an email but a note in the margin.
CREATE TABLE comments (
    id         INTEGER PRIMARY KEY,
    account_id INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    anchor     TEXT    NOT NULL,
    -- The author and their name at the time of writing: a person may be removed, while what
    -- they said stays signed.
    user_id    INTEGER NOT NULL DEFAULT 0,
    author     TEXT    NOT NULL DEFAULT '',
    body       TEXT    NOT NULL,
    created_at INTEGER NOT NULL
);
CREATE INDEX idx_comments_anchor ON comments (account_id, anchor, created_at);
