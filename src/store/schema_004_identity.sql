-- Signature and photo.
--
-- A signature belongs to a mailbox, not a person: the work address sends
-- one, the personal address another, and keeping them together means editing the
-- text by hand every time. A photo is the opposite, it belongs to the person: one for all the mail.

-- The signature column is no longer here: it moved into the schema itself (`schema.sql`),
-- and adding it again broke installation from scratch with "duplicate column name".
-- Databases created earlier got it from this migration and already have it:
-- a migration with a lower number does not run a second time.

-- The photo is kept as a file on disk, the database holds only its name: images in SQLite
-- bloat the file and end up in every backup in full.
ALTER TABLE users ADD COLUMN avatar TEXT;
