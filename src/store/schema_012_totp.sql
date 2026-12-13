-- Backup codes for the second factor.
--
-- Without them a lost phone means lost mail: there is nobody to restore
-- access: the server is your own, there is no support desk.
--
-- A code is stored as a hash, like a password: a database leaked in full must not
-- give a way in. Comparison goes by the hash of what was entered.
CREATE TABLE totp_recovery (
    id         INTEGER PRIMARY KEY,
    user_id    INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    code_hash  TEXT    NOT NULL,
    used_at    INTEGER,
    created_at INTEGER NOT NULL
);

CREATE INDEX idx_recovery_user ON totp_recovery (user_id, used_at);

-- Halfway in: the password matched, the code not yet.
--
-- Kept apart from sessions on purpose: a row here grants access to nothing and
-- cannot be mistaken for a real session, even by a mistake in a query.
CREATE TABLE totp_pending (
    token      TEXT    PRIMARY KEY,
    user_id    INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    user_agent TEXT    NOT NULL DEFAULT '',
    created_at INTEGER NOT NULL
);
