-- Contact groups.
--
-- "Write to the whole sales team" is an ordinary task, and without groups it is
-- done by copying addresses from a previous email where half of them are
-- already out of date.
--
-- A group is a list of addresses, not a list of contacts: an address lives in
-- the mail even when it has no card yet.
CREATE TABLE contact_groups (
    id         INTEGER PRIMARY KEY,
    user_id    INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    name       TEXT    NOT NULL,
    created_at INTEGER NOT NULL
);

CREATE TABLE contact_group_members (
    group_id INTEGER NOT NULL REFERENCES contact_groups (id) ON DELETE CASCADE,
    email    TEXT    NOT NULL COLLATE NOCASE,
    PRIMARY KEY (group_id, email)
);

CREATE UNIQUE INDEX idx_groups_name ON contact_groups (user_id, name COLLATE NOCASE);
