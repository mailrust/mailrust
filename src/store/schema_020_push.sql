-- Device subscriptions to push notifications.
--
-- One row = one browser on one device. A person with a phone and a
-- laptop has two; revoking permission in one place must not silence the other.
CREATE TABLE push_subs (
    id         INTEGER PRIMARY KEY,
    user_id    INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    endpoint   TEXT    NOT NULL,
    p256dh     TEXT    NOT NULL,
    auth       TEXT    NOT NULL,
    agent      TEXT    NOT NULL DEFAULT '',
    created_at INTEGER NOT NULL,
    -- When the push service last accepted a message: this field shows
    -- a live device.
    seen_at    INTEGER
);

-- The endpoint is issued to a device once; subscribing again from the same browser
-- must update the row, not create a second one.
CREATE UNIQUE INDEX idx_push_endpoint ON push_subs (endpoint);

-- Signing keys. One pair per server: changing it means losing all subscriptions
-- at once, so it is created once and kept with everything else.
CREATE TABLE push_keys (
    id         INTEGER PRIMARY KEY CHECK (id = 1),
    public_key TEXT    NOT NULL,
    secret_key BLOB    NOT NULL,
    created_at INTEGER NOT NULL
);
