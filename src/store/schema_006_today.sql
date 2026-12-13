-- Email traits needed by the Today screen.
--
-- The screen answers "what should I do", and the answer must be built with one
-- query. Computing it on the fly means opening hundreds of emails from disk on
-- every view of the home page.

-- The email carries a meeting invitation. Set during indexing: attachments are
-- parsed there anyway, and there is no reason to read the email twice.
ALTER TABLE messages ADD COLUMN has_calendar INTEGER NOT NULL DEFAULT 0;

-- The event start from the invitation: to show the nearest ones without parsing
-- every .ics again.
ALTER TABLE messages ADD COLUMN event_at INTEGER;

CREATE INDEX idx_messages_events ON messages (event_at) WHERE event_at IS NOT NULL;
