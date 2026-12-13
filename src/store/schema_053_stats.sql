-- Analytics: counting emails over a period.
--
-- The Analytics screen asks the database the same about every email over
-- a month or a year: which mailbox and folder it is in, what kind, from whom and from
-- which thread. With the old indexes this meant going into the email
-- table itself, a hundred thousand times for a large mailbox over a year. Here all of it
-- lives in the index itself, in time order: counting goes over it and
-- never looks into the table.
CREATE INDEX idx_messages_stats ON messages (account_id, received_at, folder_id, kind, from_addr, thread_id);

-- "Written by the person" means Sent without what the client
-- sent by itself; among other things, without delivery test emails. There was nothing
-- to find them by email number.
CREATE INDEX idx_probes_message ON delivery_probes (message_id);

-- Which team member sent an email from a shared mailbox: the author is recorded in the
-- send queue and found by the email number.
CREATE INDEX idx_outbox_message ON outbox (message_id) WHERE message_id != '';
