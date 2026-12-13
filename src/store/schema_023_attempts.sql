-- Sign-in attempts.
--
-- The sign-in form accepts a password without counting and without delay, which means
-- it can be hammered as much as anyone likes. A second factor saves those who
-- turned it on; nothing saves the rest.
--
-- Counted both by address and by name: guessing from one address across many
-- names and guessing one name from many addresses are different attacks, and both
-- have to be caught.
CREATE TABLE login_attempts (
    id       INTEGER PRIMARY KEY,
    ip       TEXT    NOT NULL DEFAULT '',
    login    TEXT    NOT NULL DEFAULT '',
    at       INTEGER NOT NULL,
    ok       INTEGER NOT NULL DEFAULT 0
);

CREATE INDEX idx_attempts_ip ON login_attempts (ip, at);
CREATE INDEX idx_attempts_login ON login_attempts (login, at);
