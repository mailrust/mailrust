-- Email bodies are split by folder.
--
-- An email body was stored on disk as `<uid>.eml` inside the mailbox folder.
-- But a UID is unique only within one IMAP folder: email #11 in
-- the inbox and email #11 in Sent are different emails with the same
-- number. The second overwrote the first one's file, and an opened email showed
-- someone else's content: another subject, other attachments and other text.
--
-- New bodies go to `<mailbox>/<folder>/<uid>.eml`. And here we
-- detach from disk everything that shares a file with a neighbour: which email
-- really lies in that file can no longer be told. Nothing is lost:
-- the body is downloaded from the server on first open and lands in the right place.

UPDATE messages
SET body_path = NULL, body_fetched_at = NULL
WHERE body_path IS NOT NULL
  AND body_path IN (
      SELECT body_path FROM messages
      WHERE body_path IS NOT NULL
      GROUP BY body_path
      HAVING count(*) > 1
  );
