-- Snippets for frequent replies.
--
-- Half of business mail is the same five paragraphs: company details,
-- "got it, will look this week", terms of work. Typing them again every
-- time is work that should not exist.
--
-- The list is ordered by how often they are used, not alphabetically: what is needed
-- rises to the top by itself, without sorting into folders.
CREATE TABLE snippets (
    id         INTEGER PRIMARY KEY,
    user_id    INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    title      TEXT    NOT NULL,
    body       TEXT    NOT NULL,
    uses       INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL
);

CREATE INDEX idx_snippets_user ON snippets (user_id, uses DESC);
