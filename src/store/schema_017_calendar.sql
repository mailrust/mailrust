-- Calendar.
--
-- Invitations are already parsed and shown as a card above the email, but
-- there was nowhere to see the whole week: to know whether Tuesday is free, one had to
-- go through the mail. Here events live apart from emails, as a grid.
--
-- One event = one row, recognised by the `uid` from the invitation itself:
-- a rescheduled event arrives as a new email with the same `uid`, and there must
-- be no second row.
CREATE TABLE events (
    id          INTEGER PRIMARY KEY,
    user_id     INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    -- The email the event came from: from the calendar one can go back to
    -- the thread where it was agreed.
    message_id  INTEGER REFERENCES messages (id) ON DELETE SET NULL,
    uid         TEXT    NOT NULL,
    summary     TEXT    NOT NULL DEFAULT '',
    location    TEXT    NOT NULL DEFAULT '',
    organizer   TEXT    NOT NULL DEFAULT '',
    starts_at   INTEGER NOT NULL,
    ends_at     INTEGER,
    -- Our reply: empty means not answered yet.
    answer      TEXT    NOT NULL DEFAULT '',
    -- The event was cancelled. Not deleted: a cancelled event in the grid is more useful than
    -- an empty slot, otherwise it is unclear why the day suddenly freed up.
    cancelled   INTEGER NOT NULL DEFAULT 0,
    sequence    INTEGER NOT NULL DEFAULT 0,
    created_at  INTEGER NOT NULL
);

CREATE UNIQUE INDEX idx_events_uid ON events (user_id, uid);
CREATE INDEX idx_events_time ON events (user_id, starts_at);
