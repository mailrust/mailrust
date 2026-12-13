-- Booking a meeting: "pick a time" instead of three emails back and forth.
--
-- Agreeing on a time by email is "when suits you?", "Tuesday
-- afternoon", "I can't on Tuesday". The booking page shows the guest
-- the slots when the host really is free: their booking hours minus what
-- is already in the calendar. The guest picks one, and the event lands for both.
--
-- A person may have several pages: "intro, 15 minutes" and "product
-- demo, an hour" are different meetings with different hours.
CREATE TABLE booking_pages (
    id           INTEGER PRIMARY KEY,
    user_id      INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    -- The name in the address: /meet/<slug>. Random until the person names their own.
    slug         TEXT    NOT NULL,
    title        TEXT    NOT NULL,
    -- What the guest reads on the page: what the meeting is about, what to prepare.
    note         TEXT    NOT NULL DEFAULT '',
    minutes      INTEGER NOT NULL DEFAULT 30,
    -- The mailbox the invitation goes from. If the mailbox is disconnected, booking is closed.
    account_id   INTEGER REFERENCES accounts (id) ON DELETE SET NULL,
    -- Where the meeting is: a call link, a phone, an address.
    location     TEXT    NOT NULL DEFAULT '',
    -- The host's zone: booking days and hours are set in it.
    timezone     TEXT    NOT NULL DEFAULT '',
    -- Weekdays for booking: '12345' is Monday to Friday.
    days         TEXT    NOT NULL DEFAULT '12345',
    from_hour    INTEGER NOT NULL DEFAULT 10,
    to_hour      INTEGER NOT NULL DEFAULT 18,
    -- How many minutes to keep free before and after other events.
    gap_minutes  INTEGER NOT NULL DEFAULT 0,
    -- Not sooner than this many hours and not further than this many days.
    notice_hours INTEGER NOT NULL DEFAULT 4,
    horizon_days INTEGER NOT NULL DEFAULT 14,
    -- The language of the page and the guest's emails: the host's words.
    lang         TEXT    NOT NULL DEFAULT 'ru',
    active       INTEGER NOT NULL DEFAULT 1,
    created_at   INTEGER NOT NULL
);
CREATE UNIQUE INDEX idx_booking_pages_slug ON booking_pages (slug);
CREATE INDEX idx_booking_pages_user ON booking_pages (user_id);

-- A booking: who, when and which calendar event it became.
CREATE TABLE bookings (
    id           INTEGER PRIMARY KEY,
    -- The page may be removed: the booking and the event stay.
    page_id      INTEGER REFERENCES booking_pages (id) ON DELETE SET NULL,
    user_id      INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    event_uid    TEXT    NOT NULL,
    name         TEXT    NOT NULL,
    email        TEXT    NOT NULL,
    note         TEXT    NOT NULL DEFAULT '',
    starts_at    INTEGER NOT NULL,
    ends_at      INTEGER NOT NULL,
    -- The campaign prospect, if the guest came by a link from its email.
    prospect_id  INTEGER REFERENCES prospects (id) ON DELETE SET NULL,
    -- The guest's "cancel the meeting" link. We keep only a fingerprint: the
    -- link itself exists only in the guest's email.
    cancel_hash  TEXT    NOT NULL,
    cancelled_at INTEGER,
    created_at   INTEGER NOT NULL
);
CREATE INDEX idx_bookings_user ON bookings (user_id, starts_at);
CREATE UNIQUE INDEX idx_bookings_cancel ON bookings (cancel_hash);
CREATE INDEX idx_bookings_page ON bookings (page_id, created_at);

-- A campaign names its booking page: a link to it goes into the email as the
-- {{meeting}} variable, with the email's mark by which the booking recognises the
-- prospect.
ALTER TABLE campaigns ADD COLUMN booking_page INTEGER REFERENCES booking_pages (id) ON DELETE SET NULL;
