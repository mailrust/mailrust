-- Trust in the mail server's certificate, separately for receiving and sending:
-- they are different programs, and their certificates often differ (on one and the same
-- server dovecot presents one, and the mail transfer agent another).
--
-- What the column holds:
--   NULL            the certificate is checked the usual way, against root
--                     authorities. That is how all large mail services work.
--   64 hex chars    the SHA-256 fingerprint of the certificate the person accepted
--                     when connecting the mailbox (self-signed on their own server).
--   'first'         not found out yet, see below.
ALTER TABLE accounts ADD COLUMN imap_trust TEXT;
ALTER TABLE accounts ADD COLUMN smtp_trust TEXT;

-- Mailboxes connected before this version worked with no check at all: the client
-- accepted any certificate on every connection. Cutting them off now
-- would break working mail, so they get one introduction:
-- on first start the server looks at what the mail server presents and
-- either makes sure the certificate is genuine (then NULL) or pins
-- the fingerprint it saw. After that, as for everyone.
UPDATE accounts SET imap_trust = 'first', smtp_trust = 'first';

-- How far migrating mail from the old server got.
--
-- One round migrates at most five hundred emails, the rest on a repeat.
-- But a repeat started from the beginning and migrated the same five hundred again: emails
-- got duplicated and the rest were never reached. Here lies the number of
-- the last migrated email: a repeat continues from it.
--
-- `uidvalidity` is the folder's own mark on the old server: if it changed,
-- the emails there were renumbered, and the old number means nothing.
CREATE TABLE migration_marks (
    account_id  INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    source      TEXT    NOT NULL,             -- "name@server" of the old mailbox
    uidvalidity INTEGER NOT NULL,
    last_uid    INTEGER NOT NULL,
    PRIMARY KEY (account_id, source)
);
