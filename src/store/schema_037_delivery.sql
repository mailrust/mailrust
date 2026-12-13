-- Deliverability: what is visible from outside about our domains and what mail
-- services report about our emails.
--
-- Until now the client knew three records about a domain (SPF, DKIM, DMARC) and
-- showed them in mailbox settings. That is enough to start sending, but
-- not enough to understand why emails stopped arriving: the server address
-- got onto a blocklist, website emails go out unsigned,
-- Gmail puts everything into spam. Here is room for what answers
-- these questions.

-- ---------------------------------------------------------------------------
-- Domain health: records, the server address's reverse record, blocklists.
--
-- One row per domain, shared by everyone: this is DNS data, the same
-- for all. A check costs dozens of queries, so its result is kept here and
-- refreshed once a day or by the button. `data` is JSON, see `health.rs`.
-- ---------------------------------------------------------------------------
CREATE TABLE domain_health (
    domain     TEXT    PRIMARY KEY COLLATE NOCASE,
    data       TEXT    NOT NULL,
    checked_at INTEGER NOT NULL
);

-- ---------------------------------------------------------------------------
-- DMARC report rows: from which address emails were sent on behalf of the domain,
-- how many there were and how the check ended.
--
-- A report arrives as an email in the mailbox named in the DMARC record; the mailbox it
-- came to is remembered: reports are seen by whoever has that mailbox open. Services
-- sometimes send the same report twice: the second copy is cut off by
-- the row's uniqueness.
-- ---------------------------------------------------------------------------
CREATE TABLE dmarc_rows (
    id          INTEGER PRIMARY KEY,
    account_id  INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    domain      TEXT    NOT NULL COLLATE NOCASE,
    org         TEXT    NOT NULL DEFAULT '',
    report_id   TEXT    NOT NULL DEFAULT '',
    begin_at    INTEGER NOT NULL,
    end_at      INTEGER NOT NULL,
    source_ip   TEXT    NOT NULL,
    count       INTEGER NOT NULL,
    disposition TEXT    NOT NULL DEFAULT '',
    dkim        TEXT    NOT NULL DEFAULT '',
    spf         TEXT    NOT NULL DEFAULT '',
    header_from TEXT    NOT NULL DEFAULT ''
);
CREATE UNIQUE INDEX idx_dmarc_once
    ON dmarc_rows (account_id, org, report_id, source_ip, disposition, dkim, spf, header_from);
CREATE INDEX idx_dmarc_domain ON dmarc_rows (domain, end_at);

-- ---------------------------------------------------------------------------
-- Delivery test: an email from one of your mailboxes to another of yours, and where
-- it landed there.
--
-- The only way to know what Gmail does with our emails is
-- to write to yourself at Gmail and look. The client does it itself: the person's
-- mailboxes at other services serve as test mailboxes.
--
-- verdict: empty means waiting for the email; inbox in the inbox; spam in spam;
-- other in another folder (a rule, a tab); missing did not arrive.
-- ---------------------------------------------------------------------------
CREATE TABLE delivery_probes (
    id           INTEGER PRIMARY KEY,
    user_id      INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    from_account INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    to_account   INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    message_id   TEXT    NOT NULL,
    sent_at      INTEGER NOT NULL,
    verdict      TEXT    NOT NULL DEFAULT '',
    -- How the recipient judged the email's authenticity, from its own headers.
    spf          TEXT    NOT NULL DEFAULT '',
    dkim         TEXT    NOT NULL DEFAULT '',
    dmarc        TEXT    NOT NULL DEFAULT '',
    settled_at   INTEGER
);
CREATE INDEX idx_probes_user ON delivery_probes (user_id, sent_at DESC);
CREATE INDEX idx_probes_open ON delivery_probes (verdict) WHERE verdict = '';
