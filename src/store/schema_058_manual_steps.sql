-- Manual sequence steps: not everything in a conversation is done by email.
--
-- A sequence could only write. But a sale is an email, a call three
-- days later and a message in a chat app to someone who opened the email and stayed silent. Until
-- now the call lived in someone's head or in another program, and the sequence did not
-- know about it: a reminder went to a person who was on the
-- phone an hour ago.
--
-- A sequence step gets a kind:
--   ''     an email (as always), sent by itself;
--   'call' make a call;
--   'chat' write in a chat app or social network;
--   'todo' another task by hand.
-- A manual step does not send an email on its date: it creates a task for the person and
-- waits. Done, and the sequence moves on to the next step on its date.
ALTER TABLE campaign_steps ADD COLUMN kind TEXT NOT NULL DEFAULT '';

-- A task created by a campaign remembers its prospect: mark it
-- done and the sequence moves on; if the prospect replied or left the campaign
-- earlier, the task removes itself, there is nothing left to do.
ALTER TABLE tasks ADD COLUMN prospect_id INTEGER REFERENCES prospects (id) ON DELETE SET NULL;
CREATE INDEX idx_tasks_prospect ON tasks (prospect_id) WHERE prospect_id IS NOT NULL;
