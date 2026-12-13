-- Who was invited to one's own event.
--
-- An event created here kept its attendees nowhere: the emails
-- went out, and that was it. So one's own event could not be cancelled: there was
-- nobody to tell about the cancellation. Other people's events (from invitations) do
-- not need the field: their organiser knows the attendees.
ALTER TABLE events ADD COLUMN attendees TEXT NOT NULL DEFAULT '';

-- A mark that the invitation from this email has already been processed.
--
-- Previously the processed email was the one the event refers to. But one
-- event gets several emails (the invitation, a reschedule, a copy in a
-- second mailbox), and it refers to one. The others were reread from disk every
-- minute, each pulling the reference over to itself.
ALTER TABLE messages ADD COLUMN invite_read_at INTEGER;
