-- Outreach all the way: unsubscribe and the stop list, bounces, accounting for every email,
-- replies by thread, address checks, custom fields, campaigns not only about
-- links.
--
-- Until now a campaign knew one thing about an email, "step sent", as a line in
-- the log. That is not enough: a bounce comes for a specific email, a reply into
-- a specific thread, an unsubscribe by a specific link. Here every
-- sent email gets its own record.

-- ---------------------------------------------------------------------------
-- A campaign: whom we write to and how.
-- ---------------------------------------------------------------------------

-- `links` is for links: the recipient has a placement page, a price and
-- a check that the link is in place. `plain` is just correspondence: with partners,
-- clients, journalists; its result is "agreed", not a link.
ALTER TABLE campaigns ADD COLUMN kind TEXT NOT NULL DEFAULT 'links';

-- The campaign's language: the words the client adds to an email itself
-- are written in it, and the assistant summarises replies in it. The interface language at
-- the moment of sending does not fit: background work writes, and it has no interface.
ALTER TABLE campaigns ADD COLUMN lang TEXT NOT NULL DEFAULT 'ru';

-- The recipients' zone: "from nine to six" means their hours, not the server's.
-- Empty means the server's zone, as before.
ALTER TABLE campaigns ADD COLUMN timezone TEXT NOT NULL DEFAULT '';

-- What stands after the text of every email: an unsubscribe line, the company address.
ALTER TABLE campaigns ADD COLUMN footer TEXT NOT NULL DEFAULT '';

-- The unsubscribe header: by it the recipient's mail program shows
-- an "unsubscribe" button. Gmail and Yahoo do not accept bulk emails without it.
ALTER TABLE campaigns ADD COLUMN unsubscribe INTEGER NOT NULL DEFAULT 1;

-- Whether to put the signature of the sending mailbox under the email.
ALTER TABLE campaigns ADD COLUMN signature INTEGER NOT NULL DEFAULT 0;

-- Whether to check the address before the first email: does the domain have mail, is it
-- a typo, is it a disposable mailbox.
ALTER TABLE campaigns ADD COLUMN verify INTEGER NOT NULL DEFAULT 1;

-- Do not write first to those who already wrote to us: a cold email to an acquaintance
-- is the worst thing a robot can do in your name.
ALTER TABLE campaigns ADD COLUMN skip_known INTEGER NOT NULL DEFAULT 1;

-- At what share of bounces the campaign stops by itself, in percent.
-- Zero means it does not stop.
ALTER TABLE campaigns ADD COLUMN bounce_stop INTEGER NOT NULL DEFAULT 8;

-- Ramp-up: this many emails on the first day, each next day this many more,
-- until the daily limit is reached. Zero means no ramp-up.
ALTER TABLE campaigns ADD COLUMN ramp INTEGER NOT NULL DEFAULT 0;
ALTER TABLE campaigns ADD COLUMN started_at INTEGER;

-- Why the campaign stopped by itself. Empty means a person stopped it.
ALTER TABLE campaigns ADD COLUMN paused_why TEXT NOT NULL DEFAULT '';

-- The assistant: the first line of the email tailored to the recipient, and reading replies. Both
-- are off until the person turns them on: both send text to someone else's
-- service: notes about the recipient's site, the words of their reply.
ALTER TABLE campaigns ADD COLUMN ai_opener INTEGER NOT NULL DEFAULT 0;
ALTER TABLE campaigns ADD COLUMN ai_sort INTEGER NOT NULL DEFAULT 0;

-- ---------------------------------------------------------------------------
-- A step: a second version of the email, for comparison.
--
-- Half of the recipients get the first, half the second; the report shows
-- which one gets replies. An empty second version means no comparison.
-- ---------------------------------------------------------------------------
ALTER TABLE campaign_steps ADD COLUMN subject_b TEXT NOT NULL DEFAULT '';
ALTER TABLE campaign_steps ADD COLUMN body_b TEXT NOT NULL DEFAULT '';

-- ---------------------------------------------------------------------------
-- A recipient.
-- ---------------------------------------------------------------------------

-- Why they are in this state: `lost` comes from silence, from a bounce, from
-- an unsubscribe, from a refusal, and those are four different results. `hold` ("needs
-- a decision") even more so: a name is missing, there was correspondence already, the email
-- was cancelled by hand.
ALTER TABLE prospects ADD COLUMN why TEXT NOT NULL DEFAULT '';

-- When the address was checked. Empty means not yet, and it is too early to write.
ALTER TABLE prospects ADD COLUMN checked_at INTEGER;

-- The first line for this recipient, from the assistant or from the person.
ALTER TABLE prospects ADD COLUMN opener TEXT NOT NULL DEFAULT '';
ALTER TABLE prospects ADD COLUMN opener_at INTEGER;

-- What they replied: the kind of reply (interest, refusal, "not now", "wrong
-- person", a question), a one-line summary and the email itself.
ALTER TABLE prospects ADD COLUMN reply_kind TEXT NOT NULL DEFAULT '';
ALTER TABLE prospects ADD COLUMN reply_brief TEXT NOT NULL DEFAULT '';
ALTER TABLE prospects ADD COLUMN reply_id INTEGER;
ALTER TABLE prospects ADD COLUMN reply_at INTEGER;

-- In a "links" campaign the recipient is a site: one per domain. In plain
-- correspondence the recipient is a person, and there are thousands of them on gmail.com. Uniqueness
-- by domain therefore moves from the database into code: it knows which campaign this is.
DROP INDEX idx_prospects_domain;
CREATE INDEX idx_prospects_domain ON prospects (campaign_id, domain);
CREATE INDEX idx_prospects_email  ON prospects (email);

-- ---------------------------------------------------------------------------
-- A campaign email: every one that was queued.
--
-- By `message_id` the thread is found when a reply or bounce comes; by
-- `token`, whoever pressed "unsubscribe"; by `outbox_id`, whether the email actually
-- left or the server refused it.
--
-- The record outlives both the campaign and the recipient: the email has already gone, and the unsubscribe
-- link in it must work even if the campaign was deleted long ago.
-- So it has its own `user_id`, and the campaign and recipient ids are not a hard
-- link: on deletion they are set to null (see `delete_campaign`) instead of dragging
-- the record along.
-- ---------------------------------------------------------------------------
CREATE TABLE campaign_sends (
    id          INTEGER PRIMARY KEY,
    user_id     INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    campaign_id INTEGER NOT NULL,
    prospect_id INTEGER NOT NULL,
    step        INTEGER NOT NULL,
    -- 0 is the first version of the email, 1 the second.
    variant     INTEGER NOT NULL DEFAULT 0,
    account_id  INTEGER NOT NULL,
    to_addr     TEXT    NOT NULL COLLATE NOCASE,
    subject     TEXT    NOT NULL DEFAULT '',
    message_id  TEXT    NOT NULL DEFAULT '',
    outbox_id   INTEGER,
    token       TEXT    NOT NULL,
    queued_at   INTEGER NOT NULL,
    -- The server accepted the email. Empty means still queued or not accepted.
    sent_at     INTEGER,
    -- What the server said when refusing.
    failed      TEXT,
    bounced_at  INTEGER,
    -- The bounce kind: `hard` means no such address, `blocked` means we were not let in,
    -- `soft` means the mailbox is full or the server timed out.
    bounce      TEXT    NOT NULL DEFAULT ''
);
CREATE UNIQUE INDEX idx_sends_token ON campaign_sends (token);
CREATE INDEX idx_sends_message  ON campaign_sends (message_id);
CREATE INDEX idx_sends_prospect ON campaign_sends (prospect_id, step);
CREATE INDEX idx_sends_campaign ON campaign_sends (campaign_id, queued_at);
CREATE INDEX idx_sends_to       ON campaign_sends (to_addr, queued_at);
CREATE INDEX idx_sends_outbox   ON campaign_sends (outbox_id) WHERE outbox_id IS NOT NULL;

-- Earlier campaign emails lived as a log line "step 1 from address" (in Russian). We move
-- them so the report does not reset: the step is the fifth character of the line, the Message-ID
-- is known only for the first email.
INSERT INTO campaign_sends (user_id, campaign_id, prospect_id, step, account_id, to_addr, message_id,
                            token, queued_at, sent_at)
SELECT c.user_id, p.campaign_id, p.id, max(1, cast(substr(e.detail, 5, 1) AS INTEGER)), 0, p.email,
       CASE WHEN cast(substr(e.detail, 5, 1) AS INTEGER) <= 1 THEN p.thread_ref ELSE '' END,
       lower(hex(randomblob(16))), e.created_at, e.created_at
FROM prospect_events e
JOIN prospects p ON p.id = e.prospect_id
JOIN campaigns c ON c.id = p.campaign_id
WHERE e.kind = 'sent';

-- The recipient log used to store Russian words right in the entry: "step 1 from
-- address", "reply: subject". Now the entry holds only data, and the words come
-- from the dictionary in the viewer's language. Old entries are brought to the same form.
UPDATE prospect_events SET kind = replace(kind, '-', '_');
UPDATE prospect_events SET detail = substr(detail, 5, 1) || ' · ' || substr(detail, 9)
 WHERE kind = 'sent' AND detail LIKE 'шаг _ с %';
UPDATE prospect_events SET detail = '' WHERE kind IN ('replied', 'not_found', 'ended', 'lost_link');
UPDATE prospect_events SET detail = substr(detail, 22) WHERE kind = 'placed' AND detail LIKE 'ссылка найдена, rel: %';

-- The reason for earlier "misses": the chain ended in silence or no address was found
-- on the site.
UPDATE prospects SET why = 'not_found' WHERE status = 'lost' AND email = '';
UPDATE prospects SET why = 'silent' WHERE status = 'lost' AND email != '' AND step_done > 0;

-- Addresses that were already written to have passed the check in practice.
UPDATE prospects SET checked_at = created_at WHERE step_done > 0;

-- ---------------------------------------------------------------------------
-- The stop list: whom never to write to.
--
-- Shared per person, not per campaign: someone who unsubscribed from one campaign does not
-- want an email from the next one either. It gets those who unsubscribed, addresses that
-- do not exist (a bounce), those who asked in a reply not to be written to, and everything the person
-- entered themselves. An entry is an address or a whole domain (`@firm.com`).
-- ---------------------------------------------------------------------------
CREATE TABLE suppressions (
    id         INTEGER PRIMARY KEY,
    user_id    INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    target     TEXT    NOT NULL COLLATE NOCASE,
    -- unsubscribed | bounced | asked | manual
    reason     TEXT    NOT NULL,
    note       TEXT    NOT NULL DEFAULT '',
    created_at INTEGER NOT NULL
);
CREATE UNIQUE INDEX idx_suppressions_target ON suppressions (user_id, target);
