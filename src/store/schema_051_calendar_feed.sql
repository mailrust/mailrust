-- Calendar subscription: an address from which a phone or another calendar
-- fetches the person's events by itself.
--
-- A phone calendar has no session, so the address itself lets it in: whoever
-- knows it sees the events. So it is a secret and is stored as one:
-- only its fingerprint is here, and the address itself is shown to the person once.
-- Lost or leaked: a new one is issued, and the old one stops working from that minute.
CREATE TABLE calendar_feeds (
    user_id    INTEGER PRIMARY KEY REFERENCES users (id) ON DELETE CASCADE,
    digest     TEXT    NOT NULL,
    created_at INTEGER NOT NULL,
    -- When the address was last used: shows whether it is in use.
    fetched_at INTEGER
);
CREATE UNIQUE INDEX idx_calendar_feeds_digest ON calendar_feeds (digest);
