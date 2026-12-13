-- Mailbox space: how much is used and how much is given.
--
-- Kept here rather than asking the server every time settings are shown: the answer
-- changes slowly, and the page is opened often.
ALTER TABLE accounts ADD COLUMN quota_used INTEGER;
ALTER TABLE accounts ADD COLUMN quota_total INTEGER;
ALTER TABLE accounts ADD COLUMN quota_at INTEGER;
