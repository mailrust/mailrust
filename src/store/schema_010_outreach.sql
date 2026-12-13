-- Outreach: campaigns, email sequences, link sites and checking placed links.
--
-- This is not a mailing. A mailing sends one email to many and ends
-- there; outreach is a negotiation stretched over weeks: an email,
-- a reminder, an agreement, a placement, a check. So here there is not
-- "a list of addresses" but the state of every conversation.

-- ---------------------------------------------------------------------------
-- A campaign: why we write and from which mailboxes.
-- ---------------------------------------------------------------------------
CREATE TABLE campaigns (
    id          INTEGER PRIMARY KEY,
    user_id     INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    name        TEXT    NOT NULL,
    -- What we promote: the address of the page all this is for.
    target_url  TEXT    NOT NULL DEFAULT '',
    status      TEXT    NOT NULL DEFAULT 'draft'
                CHECK (status IN ('draft', 'running', 'paused', 'done')),

    -- Sending mailboxes, a JSON array of their numbers. Several are needed not for
    -- speed but for reputation: a hundred emails a day from one address is a sure
    -- way onto spam lists.
    from_accounts TEXT  NOT NULL DEFAULT '[]',

    -- How many emails a day the whole campaign sends and how many from one
    -- mailbox. The second matters more: a domain burns from its own volume.
    daily_limit      INTEGER NOT NULL DEFAULT 50,
    per_account_limit INTEGER NOT NULL DEFAULT 20,

    -- The recipient's working hours and weekdays: an email that arrives at three on a
    -- Saturday night is read as a machine mailing, because that is what it is.
    send_from_hour INTEGER NOT NULL DEFAULT 9,
    send_to_hour   INTEGER NOT NULL DEFAULT 18,
    skip_weekend   INTEGER NOT NULL DEFAULT 1,

    -- The pause between emails within an hour, in seconds, with jitter: an even
    -- 60-second interval is a robot's signature.
    pace_seconds   INTEGER NOT NULL DEFAULT 180,

    created_at  INTEGER NOT NULL
);
CREATE INDEX idx_campaigns_user ON campaigns (user_id, created_at DESC);

-- ---------------------------------------------------------------------------
-- A sequence step: an email and how many days after the previous one.
--
-- The first step is the offer itself, then reminders. More than three emails
-- are not worth sending: the fourth is read as pushiness, and only a handful
-- reply to it.
-- ---------------------------------------------------------------------------
CREATE TABLE campaign_steps (
    id          INTEGER PRIMARY KEY,
    campaign_id INTEGER NOT NULL REFERENCES campaigns (id) ON DELETE CASCADE,
    position    INTEGER NOT NULL,
    -- How many days after the previous step. Zero for the first.
    delay_days  INTEGER NOT NULL DEFAULT 0,
    subject     TEXT    NOT NULL DEFAULT '',
    body        TEXT    NOT NULL DEFAULT '',
    -- Whether to continue the email's thread: people reply to a reminder in the same thread
    -- more readily than to a new email with a new subject.
    same_thread INTEGER NOT NULL DEFAULT 1,
    created_at  INTEGER NOT NULL
);
CREATE UNIQUE INDEX idx_steps_order ON campaign_steps (campaign_id, position);

-- ---------------------------------------------------------------------------
-- A link site: the site we want a link from, and the person we talk to.
--
-- The state of the conversation is here too: outreach is not "sent/not
-- sent" but the path from "found the site" to "the link is up and alive".
-- ---------------------------------------------------------------------------
CREATE TABLE prospects (
    id          INTEGER PRIMARY KEY,
    campaign_id INTEGER NOT NULL REFERENCES campaigns (id) ON DELETE CASCADE,
    domain      TEXT    NOT NULL COLLATE NOCASE,
    email       TEXT    NOT NULL DEFAULT '' COLLATE NOCASE,
    name        TEXT    NOT NULL DEFAULT '',
    -- Custom values for the email: the page we write about, the site's topic,
    -- anything. A JSON object.
    vars        TEXT    NOT NULL DEFAULT '{}',

    -- new       found the site, no address
    -- ready     address found and verified, can write
    -- writing   the sequence is running
    -- replied   replied: the sequence stopped
    -- agreed    agreed on a placement
    -- placed    the link is up
    -- lost      refusal, undelivered, or silence after all steps
    status      TEXT    NOT NULL DEFAULT 'new',

    -- Which sequence step was sent last and when the next one is due.
    step_done   INTEGER NOT NULL DEFAULT 0,
    next_at     INTEGER,

    -- Where the link was promised and what the check found there.
    placement_url TEXT  NOT NULL DEFAULT '',
    link_ok       INTEGER NOT NULL DEFAULT 0,
    link_rel      TEXT    NOT NULL DEFAULT '',
    link_anchor   TEXT    NOT NULL DEFAULT '',
    link_checked_at INTEGER,

    -- Message-ID of the first email: it holds the thread and catches the reply.
    thread_ref  TEXT    NOT NULL DEFAULT '',
    price       TEXT    NOT NULL DEFAULT '',
    note        TEXT    NOT NULL DEFAULT '',
    created_at  INTEGER NOT NULL
);
CREATE UNIQUE INDEX idx_prospects_domain ON prospects (campaign_id, domain);
CREATE INDEX idx_prospects_due ON prospects (status, next_at);

-- ---------------------------------------------------------------------------
-- The conversation log: what happened and when.
--
-- Without it, outreach turns into guessing "did we write to them or not".
-- ---------------------------------------------------------------------------
CREATE TABLE prospect_events (
    id          INTEGER PRIMARY KEY,
    prospect_id INTEGER NOT NULL REFERENCES prospects (id) ON DELETE CASCADE,
    kind        TEXT    NOT NULL,
    detail      TEXT    NOT NULL DEFAULT '',
    created_at  INTEGER NOT NULL
);
CREATE INDEX idx_events_prospect ON prospect_events (prospect_id, created_at DESC);

-- How many emails went from each mailbox in a day, for daily limits.
CREATE TABLE send_counters (
    account_id INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    day        TEXT    NOT NULL,
    sent       INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (account_id, day)
);
