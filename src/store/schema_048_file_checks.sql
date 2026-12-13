-- What the antivirus said about email files.
--
-- Checking a file takes time, and an email is opened more than once: the verdict
-- is remembered. A "clean" verdict ages: virus databases are
-- updated, and yesterday's stranger is known today; "infected" never
-- ages.
--
-- One row per email file: the email's number here and the part number in it
-- (the file is served by it as well). The email is erased: the verdicts go with it.
CREATE TABLE file_checks (
    message_id INTEGER NOT NULL REFERENCES messages (id) ON DELETE CASCADE,
    idx        INTEGER NOT NULL,
    -- clean: nothing found; infected: found (`name` is what
    -- the antivirus database calls it); big: not checked, the file is larger
    -- than the antivirus accepts.
    verdict    TEXT    NOT NULL CHECK (verdict IN ('clean', 'infected', 'big')),
    name       TEXT    NOT NULL DEFAULT '',
    checked_at INTEGER NOT NULL,
    PRIMARY KEY (message_id, idx)
) WITHOUT ROWID;
