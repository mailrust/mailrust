-- Hosting mode: a host puts mailrust in front of the mail server it already runs.
--
-- A customer signs in with their mailbox address and its password: the password is
-- checked by the host's own IMAP server, and on the first sign-in mailrust makes the
-- person and connects the mailbox by itself. Such a person is `origin = 'mailbox'`:
-- they have no password of ours, their password is the mailbox's.
--
-- `space` is the customer the person belongs to: the domain of their address. People
-- of one space see each other (shared mailboxes, the directory, campaign teams) and
-- never see anyone from another. The host's own staff have an empty space.
--
-- `business` is whether Business is on for this person. On an ordinary installation
-- everyone has it, and the license decides; a host turns it on per mailbox and pays
-- for those that have it.
ALTER TABLE users ADD COLUMN origin TEXT NOT NULL DEFAULT 'local';
ALTER TABLE users ADD COLUMN space TEXT NOT NULL DEFAULT '';
ALTER TABLE users ADD COLUMN business INTEGER NOT NULL DEFAULT 1;
CREATE INDEX idx_users_space ON users (space) WHERE space != '';

-- The shared directory belongs to a space: two customers may both write down
-- the same supplier, and neither sees the other's record.
ALTER TABLE shared_contacts ADD COLUMN space TEXT NOT NULL DEFAULT '';
DROP INDEX idx_shared_contacts_email;
CREATE UNIQUE INDEX idx_shared_contacts_space_email ON shared_contacts (space, email);

-- The host's mail server refused the mailbox password while mailrust was syncing: it
-- was changed or the mailbox was removed in the host's panel. From then on mailrust does
-- not knock with the old password (the host's fail2ban would ban it), the person's
-- sessions are closed, and the mailbox is not billed. The next sign-in clears it.
ALTER TABLE users ADD COLUMN refused_at INTEGER;

-- How many emails a day this mailbox may send; NULL means the host's default.
ALTER TABLE users ADD COLUMN send_limit INTEGER;

-- What a mailbox sent today: a customer sending spam through the host's server would
-- get the host's address blacklisted. One row per mailbox and day (UTC).
CREATE TABLE hosted_sends (
    account_id INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    day        TEXT    NOT NULL,
    sent       INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (account_id, day)
);

-- How many mailboxes had Business, by day: a host is billed by the highest day of the
-- month, not by its last one.
CREATE TABLE hosting_usage (
    day      TEXT    PRIMARY KEY,
    business INTEGER NOT NULL
);

-- The seller's side (mailrust.com) of hosting partners, billed by use through Polar.
-- One row per metered subscription: its current billing period, how many mailboxes
-- were already sent to Polar for it (the meter sums what we send, so we send only what
-- the period's peak grew by), and when the partner's installation last reported.
CREATE TABLE polar_metered (
    subscription TEXT PRIMARY KEY,
    customer     TEXT    NOT NULL DEFAULT '',
    period_start TEXT    NOT NULL DEFAULT '',
    period_end   INTEGER NOT NULL DEFAULT 0,
    sent         INTEGER NOT NULL DEFAULT 0,
    reported     INTEGER NOT NULL DEFAULT 0,
    reported_at  INTEGER
);
