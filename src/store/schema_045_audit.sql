-- Audit log, administrator console, retention terms.
--
-- The log table was created in the first schema and stood empty since: nobody
-- wrote to it. Now they do: who signed in, who opened a mailbox to whom, who
-- created a key, who erased mail. The actor's name is stored as a word:
-- a person may be deleted, and the record of what they did must stay
-- readable.
ALTER TABLE audit_log ADD COLUMN actor TEXT NOT NULL DEFAULT '';
-- What the action was on: a mailbox address, a person's name, a key's name.
ALTER TABLE audit_log ADD COLUMN target TEXT NOT NULL DEFAULT '';
CREATE INDEX idx_audit_at ON audit_log (created_at DESC, id DESC);
CREATE INDEX idx_audit_action ON audit_log (action, created_at DESC);

-- When the email got into its current folder. Needed by retention terms:
-- "empty the bin after thirty days" counts from the day the email went
-- there, not from the day it arrived; otherwise last year's email would be
-- erased a minute after it was thrown away. Empty means the email
-- is where it was first seen (`indexed_at`).
ALTER TABLE messages ADD COLUMN filed_at INTEGER;

-- What is already in the bin and spam is treated as put there today:
-- when it was really thrown away is recorded nowhere, and by the first-seen
-- day an email thrown away yesterday would look "a year old" and go
-- in the very first pass once a term is set.
UPDATE messages SET filed_at = CAST(strftime('%s', 'now') AS INTEGER)
WHERE folder_id IN (SELECT id FROM folders WHERE role IN ('trash', 'junk'));
