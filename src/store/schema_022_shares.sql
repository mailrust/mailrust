-- Files shared by link.
--
-- Mail servers cut emails at twenty-five megabytes, and a large file simply does not
-- reach the recipient, usually silently. So a large attachment stays with us,
-- and the email carries a link.
--
-- The link is the key: it cannot be guessed, so no password is needed. It does
-- need an expiry: a file must not stay forever.
CREATE TABLE shares (
    id         INTEGER PRIMARY KEY,
    user_id    INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    token      TEXT    NOT NULL,
    name       TEXT    NOT NULL,
    mime       TEXT    NOT NULL DEFAULT 'application/octet-stream',
    size       INTEGER NOT NULL,
    path       TEXT    NOT NULL,
    downloads  INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL
);

CREATE UNIQUE INDEX idx_shares_token ON shares (token);
