-- OpenPGP keys.
--
-- Own and other people's keys live in one table: the only difference is whether there is
-- a secret part. Splitting them into two tables would mean duplicating every query.
--
-- The secret part is encrypted with the server's master key. A key has no password of its
-- own on purpose: it would have to be asked for on every send, and a person would
-- either turn encryption off or write the password down next to it.
CREATE TABLE pgp_keys (
    id          INTEGER PRIMARY KEY,
    user_id     INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    email       TEXT    NOT NULL COLLATE NOCASE,
    label       TEXT    NOT NULL DEFAULT '',
    fingerprint TEXT    NOT NULL,
    public_key  TEXT    NOT NULL,
    secret_key  BLOB,
    created_at  INTEGER NOT NULL
);

CREATE UNIQUE INDEX idx_pgp_unique ON pgp_keys (user_id, email, fingerprint);
CREATE INDEX idx_pgp_email ON pgp_keys (user_id, email);
