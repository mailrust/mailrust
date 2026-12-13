-- Marks that an email's attachments have already been read into the search index.
--
-- Without it the parsing would go in circles: sync passes over an email more than
-- once, and pdftotext costs time on every invoice.
ALTER TABLE messages ADD COLUMN files_read_at INTEGER;

CREATE INDEX idx_messages_files_todo
    ON messages (has_attachments, files_read_at)
    WHERE has_attachments = 1 AND files_read_at IS NULL;
