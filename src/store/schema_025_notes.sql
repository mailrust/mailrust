-- A note on an email.
--
-- A flag only says "important or not". There was nowhere to add "waiting for the
-- invoice until Friday", so it went into separate notes that get lost sooner than
-- the email itself.
ALTER TABLE messages ADD COLUMN note TEXT NOT NULL DEFAULT '';
