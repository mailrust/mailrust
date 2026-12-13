-- One's own events can be removed from the calendar again.
--
-- A person may remove an event created here from the calendar entirely;
-- "own" was marked by having no email behind it. But the invitation
-- goes to the attendees by email, a copy lands in Sent, and invitation parsing
-- reads all folders: a minute later it found the "event" in its own copy
-- and tied it to that email. From that minute the event
-- stopped being one's own, and it could never be removed again:
-- once cancelled, it stayed in the grid forever.
--
-- Parsing no longer reads one's own invitations as someone else's (see
-- `worker::read_invites`). Here are the events it managed to tie:
-- they go back to "no email". Only for the one who sent the email: for someone
-- who shares the same mailbox, the event really did come from an email.
UPDATE events SET message_id = NULL
 WHERE message_id IS NOT NULL
   AND EXISTS (SELECT 1 FROM messages m
               JOIN folders f ON f.id = m.folder_id AND f.role = 'sent'
               JOIN outbox o ON o.message_id = m.message_id AND o.user_id = events.user_id
               WHERE m.id = events.message_id AND m.message_id IS NOT NULL AND m.message_id != '');
