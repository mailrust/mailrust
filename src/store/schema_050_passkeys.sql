-- Passkeys: sign-in without a password.
--
-- A person can have several keys, one per device:
-- phone, laptop, hardware key. The private half of the key never leaves the
-- device; here lies the public half, used to check the
-- signature at sign-in. A leak of this table lets nobody in.
CREATE TABLE passkeys (
    id           INTEGER PRIMARY KEY,
    user_id      INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    -- The key's id, as the device itself names it.
    cred_id      TEXT    NOT NULL,
    -- Key type: -7 is a P-256 curve signature, -257 an RSA signature
    -- (Windows Hello). The numbers come from the standard itself.
    alg          INTEGER NOT NULL DEFAULT -7,
    -- The public key as the browser gave it (SPKI).
    public_key   TEXT    NOT NULL,
    -- How many times the key was used, according to the device. A number
    -- going backwards gives away a copy of the key. Many devices do not keep
    -- count, and here it is always zero.
    sign_count   INTEGER NOT NULL DEFAULT 0,
    -- What the person called the key: "phone", "work laptop".
    name         TEXT    NOT NULL DEFAULT '',
    created_at   INTEGER NOT NULL,
    last_used_at INTEGER
);
CREATE UNIQUE INDEX idx_passkeys_cred ON passkeys (cred_id);
CREATE INDEX idx_passkeys_user ON passkeys (user_id);
