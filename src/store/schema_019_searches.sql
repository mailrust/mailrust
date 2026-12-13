-- Saved searches.
--
-- The same question is asked again and again: "emails from accounting with
-- an attachment", "unread this week", "everything about acme". Typing it again
-- every time is work that should not exist.
--
-- The ready query string is kept, not parsed fields: search supports
-- refinements, their set changes over time, and conditions split into columns
-- would have to be rewritten along with it.
CREATE TABLE searches (
    id         INTEGER PRIMARY KEY,
    user_id    INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    name       TEXT    NOT NULL,
    query      TEXT    NOT NULL,
    uses       INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL
);

CREATE INDEX idx_searches_user ON searches (user_id, uses DESC);
