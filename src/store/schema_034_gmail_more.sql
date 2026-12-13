-- Nineteen more things Gmail has: which of them need room
-- in the database.

-- An email's files, for the badges in the list row: [{"i":0,"n":"invoice.pdf","s":12345}].
-- The email list is read from the index, and opening every email from disk
-- on every page view for file names is not acceptable. NULL means the email has not been
-- parsed yet: old ones are parsed in the background, new ones by sync.
ALTER TABLE messages ADD COLUMN files TEXT;

-- Threads the person chose to mute: their new emails do not go into
-- the inbox but straight to the archive. The row belongs to the person, but
-- the emails move on the server: their mailbox is one for all their
-- programs.
CREATE TABLE muted_threads (
    user_id    INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    thread_id  INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    PRIMARY KEY (user_id, thread_id)
) WITHOUT ROWID;
CREATE INDEX idx_muted_thread ON muted_threads (thread_id);

-- Reactions to emails: an icon instead of a reply, as in Gmail. They arrive and
-- leave as special emails; here is what has been processed: on which email,
-- with what and from whom.
CREATE TABLE reactions (
    id         INTEGER PRIMARY KEY,
    message_id INTEGER NOT NULL REFERENCES messages (id) ON DELETE CASCADE,
    emoji      TEXT    NOT NULL,
    from_addr  TEXT    NOT NULL,
    from_name  TEXT    NOT NULL DEFAULT '',
    at         INTEGER NOT NULL
);
CREATE UNIQUE INDEX idx_reactions_one ON reactions (message_id, from_addr, emoji);

-- A reaction email is a service email: it is not in lists and counters, it stands
-- as an icon under the email it answers. `react` is the icon itself:
-- the email turned out to be a reaction. `reaction` is one when the email
-- it was put on was found and the reaction email is hidden. Until it is found
-- (that email is not downloaded yet or we do not have it at all), it is a regular
-- email: its text says what happened.
ALTER TABLE messages ADD COLUMN reaction INTEGER NOT NULL DEFAULT 0;
ALTER TABLE messages ADD COLUMN react TEXT;
CREATE INDEX idx_messages_react ON messages (account_id) WHERE react IS NOT NULL AND reaction = 0;

-- Rules can forward an email to an address and reply with a snippet.
ALTER TABLE rules ADD COLUMN act_forward TEXT NOT NULL DEFAULT '';
ALTER TABLE rules ADD COLUMN act_reply INTEGER REFERENCES snippets (id) ON DELETE SET NULL;

-- Whom a rule has already answered: one address at most once a day, otherwise
-- two auto-responders that meet write to each other endlessly.
CREATE TABLE rule_replies (
    rule_id INTEGER NOT NULL REFERENCES rules (id) ON DELETE CASCADE,
    address TEXT    NOT NULL,
    at      INTEGER NOT NULL,
    PRIMARY KEY (rule_id, address)
) WITHOUT ROWID;

-- What kind of email sits in the queue: a regular one (empty), a reaction, or an email
-- a rule sent. Undoing a regular send returns it to the
-- editor; the others had no editor, and there is nowhere to return them.
ALTER TABLE outbox ADD COLUMN kind TEXT NOT NULL DEFAULT '';

-- The assistant's ready answers other than a single email summary (that one lives in
-- `briefs`): an email translation, a thread summary, reply options, the day's
-- summary. `stamp` is what it was computed from: if it changed (a new email in the thread,
-- another language), compute again.
CREATE TABLE assist_cache (
    user_id    INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    kind       TEXT    NOT NULL,
    ref_id     INTEGER NOT NULL,
    stamp      TEXT    NOT NULL DEFAULT '',
    text       TEXT    NOT NULL,
    model      TEXT    NOT NULL DEFAULT '',
    created_at INTEGER NOT NULL,
    PRIMARY KEY (user_id, kind, ref_id)
) WITHOUT ROWID;

-- An image in the email text lives where the draft's files are, but it is not
-- an attachment: the markup refers to it by name (`cid`), and it travels
-- inside the email, next to the text. NULL means a regular file.
ALTER TABLE draft_files ADD COLUMN cid TEXT;
CREATE INDEX idx_draft_files_cid ON draft_files (cid) WHERE cid IS NOT NULL;

-- The assistant works not only with Claude: the key, model and model list
-- now live under the service name. Existing keys are Claude's.
UPDATE settings SET key = 'assist_key:anthropic'   WHERE key = 'assist_key';
UPDATE settings SET key = 'assist_model:anthropic' WHERE key = 'assist_model';
