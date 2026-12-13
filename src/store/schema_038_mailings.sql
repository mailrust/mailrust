-- Mailings: lists and subscribers, issues, delivery and its accounting, email
-- images.
--
-- Outreach is a conversation with each person separately: an email, a reminder,
-- a reply. A mailing is the opposite: one email to many, at their own
-- request, and what matters in it is consent (subscribed, confirmed, can leave
-- in one click) and the count (delivered, opened, clicked, unsubscribed). So
-- it has its own household here, not just another kind of campaign.

-- ---------------------------------------------------------------------------
-- A mailing list: whom we write to and on whose behalf.
-- ---------------------------------------------------------------------------
CREATE TABLE lists (
    id           INTEGER PRIMARY KEY,
    user_id      INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    name         TEXT    NOT NULL,
    -- Which mailbox the issues leave from and where replies come.
    account_id   INTEGER REFERENCES accounts (id) ON DELETE SET NULL,
    from_name    TEXT    NOT NULL DEFAULT '',
    reply_to     TEXT    NOT NULL DEFAULT '',
    -- What stands in the footer of every email: who writes and why the person
    -- receives it. Mailing laws require the sender's postal address.
    footer       TEXT    NOT NULL DEFAULT '',
    -- Double opt-in: an address becomes a subscriber only after a click
    -- on the link in the confirmation email. Without it, someone else's address can be put
    -- in the list, and you get a complaint instead of a reader.
    confirm      INTEGER NOT NULL DEFAULT 1,
    -- Which language the list speaks to the subscriber in: the confirmation email,
    -- the subscribe and unsubscribe pages.
    lang         TEXT    NOT NULL DEFAULT 'ru',
    -- The list's token in the subscribe form address: a site sends addresses
    -- by it. Not a secret, but not guessable either.
    key          TEXT    NOT NULL,
    -- Whether the list accepts subscriptions from the form.
    open         INTEGER NOT NULL DEFAULT 1,
    -- The look of the list's emails: the button colour and the header image address.
    accent       TEXT    NOT NULL DEFAULT '',
    logo_url     TEXT    NOT NULL DEFAULT '',
    -- Where to send the person after the subscribe form; empty means our page.
    after_url    TEXT    NOT NULL DEFAULT '',
    created_at   INTEGER NOT NULL
);
CREATE UNIQUE INDEX idx_lists_key ON lists (key);
CREATE INDEX idx_lists_user ON lists (user_id, created_at DESC);

-- ---------------------------------------------------------------------------
-- A subscriber: an address in a list and its consent.
--
-- status:
--   pending      left the address but has not confirmed yet
--   active       subscribed, we write to them
--   unsubscribed left on their own
--   bounced      the address does not exist: the email came back
--   complained   pressed "this is spam"
-- The last three are not written to, and a repeated import does not raise them:
-- only the person can bring the subscription back.
-- ---------------------------------------------------------------------------
CREATE TABLE subscribers (
    id              INTEGER PRIMARY KEY,
    list_id         INTEGER NOT NULL REFERENCES lists (id) ON DELETE CASCADE,
    email           TEXT    NOT NULL COLLATE NOCASE,
    name            TEXT    NOT NULL DEFAULT '',
    -- Own fields for substitution into the email: a JSON object.
    fields          TEXT    NOT NULL DEFAULT '{}',
    -- Tags separated by spaces, with spaces at the edges: " client wholesale ", so
    -- filtering by tag does not confuse "sale" with "wholesale".
    tags            TEXT    NOT NULL DEFAULT ' ',
    status          TEXT    NOT NULL DEFAULT 'pending',
    -- Where it came from: import, form, manual.
    source          TEXT    NOT NULL DEFAULT 'manual',
    -- Which address the form subscription came from: that is the evidence
    -- of consent, should anyone ever ask about it.
    ip              TEXT    NOT NULL DEFAULT '',
    -- The subscriber's token: they confirm the address with it.
    token           TEXT    NOT NULL,
    -- How many times an email failed to arrive for a temporary reason.
    soft_bounces    INTEGER NOT NULL DEFAULT 0,
    created_at      INTEGER NOT NULL,
    confirmed_at    INTEGER,
    left_at         INTEGER,
    -- When they last opened an email or clicked a link.
    seen_at         INTEGER,
    -- The confirmation email: when the last one left and how many there were. The subscribe
    -- form is open to everyone, and without a count it could flood someone else's mailbox.
    confirm_sent_at INTEGER,
    confirm_count   INTEGER NOT NULL DEFAULT 0
);
CREATE UNIQUE INDEX idx_subscribers_email ON subscribers (list_id, email);
CREATE UNIQUE INDEX idx_subscribers_token ON subscribers (token);
CREATE INDEX idx_subscribers_status ON subscribers (list_id, status);

-- ---------------------------------------------------------------------------
-- An issue: one email to a list.
--
-- The email is assembled from blocks (heading, text, image, button):
-- `blocks`, JSON; from them the client lays out markup that reads in
-- any mail program, and a text version. Or the markup is pasted in
-- ready, `html`; which of the two goes out is said by `mode`.
--
-- status: draft, scheduled, sending, paused, sent.
-- ---------------------------------------------------------------------------
CREATE TABLE issues (
    id           INTEGER PRIMARY KEY,
    list_id      INTEGER NOT NULL REFERENCES lists (id) ON DELETE CASCADE,
    subject      TEXT    NOT NULL DEFAULT '',
    -- The line a mail program shows after the subject.
    preheader    TEXT    NOT NULL DEFAULT '',
    blocks       TEXT    NOT NULL DEFAULT '[]',
    -- One's own markup in full, and which of the two goes out: `blocks` or `html`.
    -- Both are stored: switching to have a look, the person does not lose the other.
    html         TEXT    NOT NULL DEFAULT '',
    mode         TEXT    NOT NULL DEFAULT 'blocks',
    status       TEXT    NOT NULL DEFAULT 'draft',
    -- To whom: all subscribed or a selection, JSON; see `mailing::Segment`.
    segment      TEXT    NOT NULL DEFAULT '{}',
    send_at      INTEGER,
    -- How many emails per hour: mail services throttle whoever dumps
    -- a thousand emails a minute.
    per_hour     INTEGER NOT NULL DEFAULT 300,
    track_opens  INTEGER NOT NULL DEFAULT 1,
    track_clicks INTEGER NOT NULL DEFAULT 1,
    -- How many the issue was meant for at launch.
    total        INTEGER NOT NULL DEFAULT 0,
    -- Why the issue stopped by itself: a code with numbers; the words are in the dictionary.
    paused_why   TEXT    NOT NULL DEFAULT '',
    created_at   INTEGER NOT NULL,
    started_at   INTEGER,
    finished_at  INTEGER
);
CREATE INDEX idx_issues_list ON issues (list_id, created_at DESC);
CREATE INDEX idx_issues_due ON issues (status, send_at);

-- The issue's links: a click is counted by id, not by the address in the request,
-- so the counter cannot be turned into "go anywhere in our name".
CREATE TABLE issue_links (
    issue_id INTEGER NOT NULL REFERENCES issues (id) ON DELETE CASCADE,
    n        INTEGER NOT NULL,
    url      TEXT    NOT NULL,
    PRIMARY KEY (issue_id, n)
);

-- ---------------------------------------------------------------------------
-- Delivery: one email of an issue to one subscriber, and what became of it.
--
-- The record appears when the email is assembled; `sent_at` means the server accepted it;
-- `failed` means it was finally refused (the server's words). Without both, the email
-- will be tried again, not before `retry_at`.
-- ---------------------------------------------------------------------------
CREATE TABLE deliveries (
    id            INTEGER PRIMARY KEY,
    issue_id      INTEGER NOT NULL REFERENCES issues (id) ON DELETE CASCADE,
    subscriber_id INTEGER NOT NULL REFERENCES subscribers (id) ON DELETE CASCADE,
    -- The email's token: in the unsubscribe link and in the open and click counters.
    token         TEXT    NOT NULL,
    message_id    TEXT    NOT NULL DEFAULT '',
    account_id    INTEGER NOT NULL DEFAULT 0,
    to_addr       TEXT    NOT NULL COLLATE NOCASE DEFAULT '',
    queued_at     INTEGER NOT NULL,
    sent_at       INTEGER,
    failed        TEXT,
    attempts      INTEGER NOT NULL DEFAULT 0,
    retry_at      INTEGER,
    bounced_at    INTEGER,
    -- What kind of bounce it was: hard, blocked, soft.
    bounce        TEXT    NOT NULL DEFAULT '',
    opened_at     INTEGER,
    opens         INTEGER NOT NULL DEFAULT 0,
    clicked_at    INTEGER,
    clicks        INTEGER NOT NULL DEFAULT 0,
    left_at       INTEGER,
    complained_at INTEGER
);
CREATE UNIQUE INDEX idx_deliveries_once ON deliveries (issue_id, subscriber_id);
CREATE UNIQUE INDEX idx_deliveries_token ON deliveries (token);
CREATE INDEX idx_deliveries_message ON deliveries (message_id);
CREATE INDEX idx_deliveries_to ON deliveries (to_addr, queued_at);

-- Link clicks, one count per email link.
CREATE TABLE delivery_clicks (
    delivery_id INTEGER NOT NULL REFERENCES deliveries (id) ON DELETE CASCADE,
    n           INTEGER NOT NULL,
    clicks      INTEGER NOT NULL DEFAULT 0,
    first_at    INTEGER NOT NULL,
    PRIMARY KEY (delivery_id, n)
);

-- ---------------------------------------------------------------------------
-- Email images: they lie with us and are served to everyone: an email shows them by
-- address, and no sign-in is asked for that.
-- ---------------------------------------------------------------------------
CREATE TABLE media (
    id         INTEGER PRIMARY KEY,
    user_id    INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    token      TEXT    NOT NULL,
    name       TEXT    NOT NULL DEFAULT '',
    mime       TEXT    NOT NULL,
    size       INTEGER NOT NULL,
    path       TEXT    NOT NULL,
    created_at INTEGER NOT NULL
);
CREATE UNIQUE INDEX idx_media_token ON media (token);
CREATE INDEX idx_media_user ON media (user_id, created_at DESC);
