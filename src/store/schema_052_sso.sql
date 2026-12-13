-- Single sign-on: which account at the organisation's identity service is linked to
-- which person of this installation.
--
-- A person is recognised by the permanent number the service gave them
-- (`sub`), not by address: addresses change, get handed to another employee, and in
-- some services people type them in themselves. The link is made once: by the
-- signed-in person, or on first sign-in when the service vouches for the address
-- and its domain is named by the administrator.
CREATE TABLE sso_links (
    user_id      INTEGER PRIMARY KEY REFERENCES users (id) ON DELETE CASCADE,
    subject      TEXT    NOT NULL,
    -- The address under which the service knows the person: to show what is linked.
    email        TEXT    NOT NULL DEFAULT '',
    linked_at    INTEGER NOT NULL,
    last_used_at INTEGER
);
CREATE UNIQUE INDEX idx_sso_links_subject ON sso_links (subject);
