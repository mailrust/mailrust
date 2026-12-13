-- Mailbox sign-in without a password (OAuth 2.0).
--
-- Gmail and Microsoft 365 let a mail program in not by password but by
-- permission: the person signs in with them and allows reading and sending mail.
-- In return the program gets two tokens: a short one (lives an hour, used to sign in
-- to the server) and a long one (used to get a new short one until the person
-- revokes the permission).
--
-- `accounts.auth` is how a mailbox signs in to the server: `password` or the service name.
-- The short token sits where a regular mailbox keeps its password, so the rest
-- of the program does not know the difference; here are the long one and the short one's expiry.
ALTER TABLE accounts ADD COLUMN auth TEXT NOT NULL DEFAULT 'password';

CREATE TABLE oauth_tokens (
    account_id INTEGER PRIMARY KEY REFERENCES accounts (id) ON DELETE CASCADE,
    provider   TEXT    NOT NULL,
    -- The long token, sealed with the master key.
    refresh    BLOB    NOT NULL,
    -- Until which minute the short one is valid.
    expires_at INTEGER NOT NULL DEFAULT 0,
    -- Why refreshing failed: the permission was revoked or expired, the person
    -- has to sign in again. Empty means all is well.
    failed     TEXT    NOT NULL DEFAULT '',
    updated_at INTEGER NOT NULL
);
CREATE INDEX idx_oauth_due ON oauth_tokens (expires_at) WHERE failed = '';
