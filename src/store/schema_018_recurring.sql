-- The repeat rule of an event.
--
-- Stored as a string, as it arrived, and expanded when shown. Creating a row in
-- the database for every Tuesday until the end of time is impossible: an endless
-- rule has endlessly many of them, and moving the event would mean rewriting
-- them all.
ALTER TABLE events ADD COLUMN rrule TEXT NOT NULL DEFAULT '';
