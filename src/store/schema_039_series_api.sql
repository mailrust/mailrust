-- Newsletters, part two: an email series after subscribing, website keys and open
-- counting in outreach campaigns.

-- ---------------------------------------------------------------------------
-- A list's email series: what a subscriber gets by themselves, on their own schedule.
--
-- "Thanks for subscribing" at once, a useful email a day later,
-- an offer a week later. Series emails are the same issues, only they go
-- not to everyone at once but to each by their own clock: `issues.step` is the email's place in
-- the series (zero means a regular issue), `delay_hours` how many hours
-- after the previous one (for the first, after subscribing). Such an email's state is
-- `auto`: it can be edited at any time, and the edit affects those it has not yet
-- gone to.
-- ---------------------------------------------------------------------------
ALTER TABLE lists ADD COLUMN series INTEGER NOT NULL DEFAULT 0;
ALTER TABLE issues ADD COLUMN step INTEGER NOT NULL DEFAULT 0;
ALTER TABLE issues ADD COLUMN delay_hours INTEGER NOT NULL DEFAULT 0;
CREATE INDEX idx_issues_step ON issues (list_id, step) WHERE step > 0;

-- Where a subscriber is in the series: how many emails they got and when the next one is due.
-- No row means the series never started for them; an empty `next_at` means it ended.
CREATE TABLE series_runs (
    subscriber_id INTEGER PRIMARY KEY REFERENCES subscribers (id) ON DELETE CASCADE,
    step_done     INTEGER NOT NULL DEFAULT 0,
    next_at       INTEGER,
    started_at    INTEGER NOT NULL
);
CREATE INDEX idx_series_due ON series_runs (next_at) WHERE next_at IS NOT NULL;

-- ---------------------------------------------------------------------------
-- Website keys: a website sends emails and submits subscribers with them without
-- knowing the person's password.
--
-- The key itself is not stored, only its fingerprint: a leaked database does not allow
-- writing in someone else's name. The start of the key is kept in the open so the person
-- recognises the key in the list.
-- ---------------------------------------------------------------------------
CREATE TABLE api_keys (
    id           INTEGER PRIMARY KEY,
    user_id      INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    name         TEXT    NOT NULL,
    prefix       TEXT    NOT NULL,
    digest       TEXT    NOT NULL,
    -- The mailbox the website with this key writes from.
    account_id   INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    created_at   INTEGER NOT NULL,
    last_used_at INTEGER,
    -- How many emails went out by the key today, for the daily limit.
    used_day     TEXT    NOT NULL DEFAULT '',
    used_count   INTEGER NOT NULL DEFAULT 0,
    daily_limit  INTEGER NOT NULL DEFAULT 1000
);
CREATE UNIQUE INDEX idx_api_keys_digest ON api_keys (digest);
CREATE INDEX idx_api_keys_user ON api_keys (user_id, created_at DESC);

-- Emails sent by a website with a key: so a bounce finds its email and
-- so what went out can be seen. The row outlives the key: revoke it and the emails
-- remain emails.
CREATE TABLE api_sends (
    id         INTEGER PRIMARY KEY,
    key_id     INTEGER NOT NULL DEFAULT 0,
    user_id    INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    account_id INTEGER NOT NULL DEFAULT 0,
    to_addr    TEXT    NOT NULL COLLATE NOCASE,
    subject    TEXT    NOT NULL DEFAULT '',
    message_id TEXT    NOT NULL DEFAULT '',
    outbox_id  INTEGER,
    queued_at  INTEGER NOT NULL,
    sent_at    INTEGER,
    failed     TEXT,
    bounced_at INTEGER,
    bounce     TEXT    NOT NULL DEFAULT ''
);
CREATE INDEX idx_api_sends_message ON api_sends (message_id);
CREATE INDEX idx_api_sends_user ON api_sends (user_id, queued_at DESC);
CREATE INDEX idx_api_sends_outbox ON api_sends (outbox_id) WHERE outbox_id IS NOT NULL;
CREATE INDEX idx_api_sends_to ON api_sends (to_addr, queued_at);

-- ---------------------------------------------------------------------------
-- Outreach: opens and clicks at the person's choice. The counter hurts a cold
-- email (an image and foreign links are signs of a mailing), so
-- it is off in a campaign until turned on.
-- ---------------------------------------------------------------------------
ALTER TABLE campaigns ADD COLUMN track_opens INTEGER NOT NULL DEFAULT 0;
ALTER TABLE campaigns ADD COLUMN track_clicks INTEGER NOT NULL DEFAULT 0;
ALTER TABLE campaign_sends ADD COLUMN opened_at INTEGER;
ALTER TABLE campaign_sends ADD COLUMN opens INTEGER NOT NULL DEFAULT 0;
ALTER TABLE campaign_sends ADD COLUMN clicked_at INTEGER;
ALTER TABLE campaign_sends ADD COLUMN clicks INTEGER NOT NULL DEFAULT 0;

-- A campaign email's links: each email has its own, as the text is filled in
-- for the prospect.
CREATE TABLE send_links (
    send_id INTEGER NOT NULL REFERENCES campaign_sends (id) ON DELETE CASCADE,
    n       INTEGER NOT NULL,
    url     TEXT    NOT NULL,
    clicks  INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (send_id, n)
);
