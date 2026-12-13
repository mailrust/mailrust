-- ---------------------------------------------------------------------------
-- The search index: remove rows of emails that no longer exist.
--
-- The index is a virtual table, and foreign key cascades do not reach
-- it. When a mailbox was disconnected or a folder deleted, the emails went away but their text
-- stayed in the index. Two problems followed: the text of deleted mail stayed in
-- the database, and a new email that got the freed number could not
-- enter the index and would be found by the words of someone else's email.
--
-- The code now cleans the index itself; this removes what had piled up.
-- ---------------------------------------------------------------------------
DELETE FROM messages_fts WHERE rowid NOT IN (SELECT id FROM messages);

-- Folder sync marks are reset: sync now catches up on email flags
-- from the server, and the first pass has to reread them in full: the index could
-- have drifted from the server over months.
UPDATE folders SET uid_next = NULL, highest_modseq = NULL;
