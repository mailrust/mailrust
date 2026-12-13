-- Large mailbox: counters and background passes without going through every email.
--
-- On a load test stand (200,000 emails) the mail screen
-- took 0.7 s to open: every number on it (unread on the tabs,
-- per mailbox, in the header) went through all the folder's emails, though unread ones
-- were in the hundreds. And background passes looked every minute with a full scan for what
-- no longer exists (files, invitations, new emails), holding the database.

-- Unread. The query condition must match the index condition
-- literally: `(m.flags & 1) = 0`, without a parameter in place of the one.
CREATE INDEX idx_messages_unseen ON messages (folder_id, from_addr)
    WHERE (flags & 1) = 0 AND reaction = 0;

-- Snoozed, per mailbox: Snoozed is counted over the person's mailboxes.
CREATE INDEX idx_messages_snoozed_box ON messages (account_id)
    WHERE snoozed_until IS NOT NULL;

-- Emails with attachments whose file list is not recorded yet.
CREATE INDEX idx_messages_files_missing ON messages (id)
    WHERE has_attachments = 1 AND body_path IS NOT NULL AND files IS NULL;

-- Invitations not processed yet.
CREATE INDEX idx_messages_invites_todo ON messages (received_at)
    WHERE has_calendar = 1 AND body_path IS NOT NULL AND invite_read_at IS NULL;

-- Emails that arrived after a mark: outreach reply parsing and Today.
CREATE INDEX idx_messages_indexed ON messages (indexed_at);

-- Inbox emails the rules have not run on yet, by folder and
-- in order of arrival. The old index on rules_at alone did not help:
-- archive and sent have no rules, and it kept their rows forever.
CREATE INDEX idx_messages_rules_todo ON messages (folder_id, received_at)
    WHERE rules_at IS NULL;
DROP INDEX IF EXISTS idx_messages_rules;

-- A folder list, newest first (`Store::list_recent`): by folder in display
-- order, without folding the whole folder for one page.
CREATE INDEX idx_messages_recent ON messages (folder_id, coalesce(woke_at, received_at) DESC, id DESC);

-- Statistics for choosing indexes. Without them SQLite does not know that
-- unread emails are in the hundreds and the mailbox's emails in the hundreds of thousands, and scans them all.
-- After this, `PRAGMA optimize` keeps them fresh (see Store::open and the database
-- backup pass).
PRAGMA analysis_limit = 400;
ANALYZE;

-- The "list changed" mark. The number in the list header (how many threads in
-- the folder) is a full scan on a large mailbox (0.1 s for 120,000 emails).
-- While nothing in the mail changed, there is no reason to count it again: the program
-- remembers the number together with this mark and recounts only when
-- the mark moved. It is moved by any change lists depend on:
-- an email arrived, left, moved, was read, snoozed, got a
-- label; a sender's kind; mailbox access; a folder's role; a thread's
-- assignment to a person.
CREATE TABLE list_version (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    v  INTEGER NOT NULL
);
INSERT INTO list_version (id, v) VALUES (1, 0);

CREATE TRIGGER list_version_messages_insert AFTER INSERT ON messages
BEGIN UPDATE list_version SET v = v + 1; END;
CREATE TRIGGER list_version_messages_delete AFTER DELETE ON messages
BEGIN UPDATE list_version SET v = v + 1; END;
CREATE TRIGGER list_version_messages_update
AFTER UPDATE OF account_id, folder_id, flags, keywords, thread_id, snoozed_until, woke_at, reaction, kind,
                from_addr, has_attachments, message_id ON messages
BEGIN UPDATE list_version SET v = v + 1; END;

CREATE TRIGGER list_version_kinds_insert AFTER INSERT ON sender_kinds BEGIN UPDATE list_version SET v = v + 1; END;
CREATE TRIGGER list_version_kinds_update AFTER UPDATE ON sender_kinds BEGIN UPDATE list_version SET v = v + 1; END;
CREATE TRIGGER list_version_kinds_delete AFTER DELETE ON sender_kinds BEGIN UPDATE list_version SET v = v + 1; END;
CREATE TRIGGER list_version_access_insert AFTER INSERT ON account_access BEGIN UPDATE list_version SET v = v + 1; END;
CREATE TRIGGER list_version_access_update AFTER UPDATE ON account_access BEGIN UPDATE list_version SET v = v + 1; END;
CREATE TRIGGER list_version_access_delete AFTER DELETE ON account_access BEGIN UPDATE list_version SET v = v + 1; END;
CREATE TRIGGER list_version_folders_insert AFTER INSERT ON folders BEGIN UPDATE list_version SET v = v + 1; END;
CREATE TRIGGER list_version_folders_update AFTER UPDATE OF role, account_id ON folders BEGIN UPDATE list_version SET v = v + 1; END;
CREATE TRIGGER list_version_folders_delete AFTER DELETE ON folders BEGIN UPDATE list_version SET v = v + 1; END;
CREATE TRIGGER list_version_assignments_insert AFTER INSERT ON assignments BEGIN UPDATE list_version SET v = v + 1; END;
CREATE TRIGGER list_version_assignments_update AFTER UPDATE ON assignments BEGIN UPDATE list_version SET v = v + 1; END;
CREATE TRIGGER list_version_assignments_delete AFTER DELETE ON assignments BEGIN UPDATE list_version SET v = v + 1; END;
