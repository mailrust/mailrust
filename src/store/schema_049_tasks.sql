-- Tasks: what a person promised to do, for themselves or in reply to an email.
--
-- An email that needs something done could until now only be
-- flagged or snoozed. A flag does not say what exactly to do or
-- by what day; a snoozed email comes back, but the work in it does not
-- grow. A task is a line with words and a due date; from an email it is
-- created with one click and leads back to it.
--
-- Tasks are personal: everyone has their own, even in a shared mailbox. Who answers an
-- email of a shared mailbox is decided by assignment (`assignments`), not by a task.
CREATE TABLE tasks (
    id         INTEGER PRIMARY KEY,
    user_id    INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    title      TEXT    NOT NULL,
    notes      TEXT    NOT NULL DEFAULT '',
    -- Due: a moment (seconds). None means no due date.
    due_at     INTEGER,
    -- When done. None means still open.
    done_at    INTEGER,
    -- The email the task came from: mailbox and Message-ID, as for assignments and
    -- notes, so the link survives moving the email to another folder. If the mailbox
    -- is disconnected, the task stays and simply leads nowhere.
    account_id INTEGER REFERENCES accounts (id) ON DELETE SET NULL,
    anchor     TEXT    NOT NULL DEFAULT '',
    -- Subject and sender as of the day it was written: the email may be erased, and the task
    -- must stay understandable.
    subject    TEXT    NOT NULL DEFAULT '',
    sender     TEXT    NOT NULL DEFAULT '',
    created_at INTEGER NOT NULL
);
CREATE INDEX idx_tasks_user ON tasks (user_id, done_at, due_at);
CREATE INDEX idx_tasks_anchor ON tasks (account_id, anchor) WHERE anchor != '';
