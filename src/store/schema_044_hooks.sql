-- Webhooks, repeating a request without repeating the work, and nothing more below.
--
-- A webhook is the address of someone else's program that the client tells about events
-- by itself: a website email went out or bounced, a person subscribed or unsubscribed,
-- an email arrived, a campaign got a reply. Without it a website would have to
-- ask "anything new?" every minute and hear "nothing" about most emails.
--
CREATE TABLE webhooks (
    id         INTEGER PRIMARY KEY,
    user_id    INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    name       TEXT    NOT NULL DEFAULT '',
    url        TEXT    NOT NULL,
    -- The signing secret. Sealed rather than fingerprinted: every message has
    -- to be signed with it.
    secret     BLOB    NOT NULL,
    -- Event kinds separated by spaces: email subscriber mail outreach.
    events     TEXT    NOT NULL DEFAULT '',
    active     INTEGER NOT NULL DEFAULT 1,
    -- Why it is off: empty means by a person; `failing` means by itself, the address does not respond.
    paused_why TEXT    NOT NULL DEFAULT '',
    -- Failed attempts in a row.
    failures   INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL
);
CREATE INDEX idx_webhooks_user ON webhooks (user_id);

-- Messages to webhooks: a queue that is also the log. `next_at` is when to try;
-- empty means no more tries: delivered (`delivered_at`) or given up.
CREATE TABLE webhook_calls (
    id           INTEGER PRIMARY KEY,
    webhook_id   INTEGER NOT NULL REFERENCES webhooks (id) ON DELETE CASCADE,
    -- The message id: one for all attempts, the receiver recognises a repeat by it.
    uid          TEXT    NOT NULL,
    event        TEXT    NOT NULL,
    body         TEXT    NOT NULL,
    created_at   INTEGER NOT NULL,
    next_at      INTEGER,
    attempts     INTEGER NOT NULL DEFAULT 0,
    -- How the last attempt ended: the response code; zero means no response.
    status       INTEGER NOT NULL DEFAULT 0,
    error        TEXT    NOT NULL DEFAULT '',
    delivered_at INTEGER
);
CREATE INDEX idx_webhook_calls_due ON webhook_calls (next_at) WHERE next_at IS NOT NULL;
CREATE INDEX idx_webhook_calls_hook ON webhook_calls (webhook_id, id DESC);

-- Website requests with the `Idempotency-Key` header: a website that did not get
-- an answer repeats the request with the same key and gets the earlier answer instead of
-- a second email to the customer. They live for a day.
CREATE TABLE api_requests (
    key_id     INTEGER NOT NULL,
    idem       TEXT    NOT NULL,
    -- The request fingerprint: the same key with a different body is the website's mistake.
    digest     TEXT    NOT NULL,
    -- Zero means the request is still running.
    status     INTEGER NOT NULL DEFAULT 0,
    response   TEXT    NOT NULL DEFAULT '',
    created_at INTEGER NOT NULL,
    PRIMARY KEY (key_id, idem)
);
CREATE INDEX idx_api_requests_age ON api_requests (created_at);
