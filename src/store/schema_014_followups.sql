-- "No reply yet" reminders.
--
-- An email left without a reply is the most common loss in correspondence: it
-- sinks to the bottom of the sent list and is remembered by chance. Here
-- the waiting becomes explicit: sent, set a date, and if there is no reply by
-- then, the email comes back into view.
CREATE TABLE followups (
    id          INTEGER PRIMARY KEY,
    user_id     INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    account_id  INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    -- Message-ID of the sent email: the reply is recognised by it exactly.
    message_ref TEXT    NOT NULL,
    to_addr     TEXT    NOT NULL,
    subject     TEXT    NOT NULL DEFAULT '',
    sent_at     INTEGER NOT NULL,
    due_at      INTEGER NOT NULL,
    -- A reply arrived: the reminder clears itself.
    answered_at INTEGER,
    -- Cleared by hand: the person decided there is nothing left to wait for.
    closed_at   INTEGER
);

CREATE INDEX idx_followups_open ON followups (user_id, answered_at, closed_at, due_at);
CREATE INDEX idx_followups_ref ON followups (message_ref);
