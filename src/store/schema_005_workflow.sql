-- Snoozed emails, labels, the send queue and rules.
--
-- All of this is about working with mail, not storing it, so four
-- different things appear here at once: they share one idea.
-- Mail stops being a list that can only be read and becomes
-- a queue of tasks the person controls.

-- ---------------------------------------------------------------------------
-- Snoozed emails.
--
-- `snoozed_until` was in the schema from the start but stayed empty. Now a
-- return time is added to it: without it, a woken email would go to the bottom
-- of the list, to its old place by the received date, and the person would not
-- notice it. Sorting goes by `coalesce(woke_at, received_at)`: a returned
-- email lands where it is expected: on top.
-- ---------------------------------------------------------------------------
ALTER TABLE messages ADD COLUMN woke_at INTEGER;

-- When the rules ran on the email. NULL means never, so it is new
-- and has to be run through. The mark keeps a rule from firing twice
-- on one email on every sync pass.
ALTER TABLE messages ADD COLUMN rules_at INTEGER;

CREATE INDEX idx_messages_rules ON messages (rules_at) WHERE rules_at IS NULL;

-- ---------------------------------------------------------------------------
-- Labels.
--
-- Name and colour live here, while the email's membership in a label lives on the server,
-- in IMAP user flags (keywords). That way a label survives moving
-- the email between folders, is visible to other mail programs and is not lost when
-- the index is rebuilt: our database may be wiped at any moment and
-- rebuilt from the mail.
--
-- What goes to the server is not the name but a short key `mrL<id>`: an IMAP flag must be
-- an ASCII atom without spaces, while people call labels "April invoices".
-- ---------------------------------------------------------------------------
CREATE TABLE labels (
    id         INTEGER PRIMARY KEY,
    user_id    INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    name       TEXT    NOT NULL,
    color      TEXT    NOT NULL DEFAULT '',
    sort_order INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL
);
CREATE UNIQUE INDEX idx_labels_name ON labels (user_id, name);

-- ---------------------------------------------------------------------------
-- The send queue.
--
-- An email does not leave straight from the form. First it lands here, and only after
-- a few seconds does background sending pick it up. This pause is "undo
-- send": while the email is in the queue, it can go back to the editor. The same
-- mechanism gives "send later": only the time in `send_at` differs.
--
-- The ready email is kept whole, as bytes: rebuilding it before sending
-- means risking that something other than what the person saw on screen goes out.
-- ---------------------------------------------------------------------------
CREATE TABLE outbox (
    id          INTEGER PRIMARY KEY,
    user_id     INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    account_id  INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,

    subject     TEXT    NOT NULL DEFAULT '',
    recipients  TEXT    NOT NULL DEFAULT '',   -- JSON array of who it really goes to
    raw         BLOB    NOT NULL,              -- the whole ready email
    message_id  TEXT    NOT NULL DEFAULT '',

    -- When to send. A regular email gets "now plus the undo pause",
    -- a scheduled one the time the person chose.
    send_at     INTEGER NOT NULL,
    status      TEXT    NOT NULL DEFAULT 'waiting'
                CHECK (status IN ('waiting', 'sending', 'sent', 'failed')),
    attempts    INTEGER NOT NULL DEFAULT 0,
    last_error  TEXT,
    created_at  INTEGER NOT NULL
);
CREATE INDEX idx_outbox_due  ON outbox (status, send_at);
CREATE INDEX idx_outbox_user ON outbox (user_id, created_at DESC);

-- ---------------------------------------------------------------------------
-- Rules.
--
-- One condition per rule, on purpose. An "AND/OR" builder with brackets
-- looks more powerful, but nobody uses it: a person thinks "emails from the bank
-- go to the Invoices folder", not in logical expressions. For something more complex,
-- several rules are created.
-- ---------------------------------------------------------------------------
CREATE TABLE rules (
    id          INTEGER PRIMARY KEY,
    user_id     INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    name        TEXT    NOT NULL DEFAULT '',
    enabled     INTEGER NOT NULL DEFAULT 1,
    sort_order  INTEGER NOT NULL DEFAULT 0,

    -- Which field: from, to, subject, body, attachment.
    field       TEXT    NOT NULL DEFAULT 'from',
    -- How to compare: contains, equals.
    op          TEXT    NOT NULL DEFAULT 'contains',
    value       TEXT    NOT NULL DEFAULT '',

    -- What to do. Several actions of one rule combine.
    act_read    INTEGER NOT NULL DEFAULT 0,
    act_flag    INTEGER NOT NULL DEFAULT 0,
    act_label   INTEGER REFERENCES labels (id) ON DELETE SET NULL,
    -- Where to move: archive, junk, trash. Empty means leave in place.
    act_move    TEXT    NOT NULL DEFAULT '',

    created_at  INTEGER NOT NULL
);
CREATE INDEX idx_rules_user ON rules (user_id, sort_order);

-- ---------------------------------------------------------------------------
-- Draft formatting.
--
-- The editor has long handled bold, lists and links, but a draft kept only
-- plain text: close an unfinished email and all formatting was gone.
-- The text stays separate because the drafts list row is built from it,
-- and markup in it would look like garbage.
-- ---------------------------------------------------------------------------
ALTER TABLE drafts ADD COLUMN body_html TEXT NOT NULL DEFAULT '';
