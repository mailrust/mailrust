-- Your own link domain: links, counters and unsubscribe in emails on the
-- sender's domain instead of the installation's shared address.
--
-- An email from ivan@acme.com in which every link leads to mailrust.com
-- is judged by mail services on the reputation of mailrust.com, shared by everyone
-- who uses it. One careless neighbour, and everyone's emails go to
-- spam. Your own address (link.acme.com, a CNAME record to the installation)
-- leaves the person their own reputation.
--
-- One row per sender domain, shared by everyone who writes from it:
-- it has one DNS name and one certificate. The address goes into emails only while
-- the check passes (`state = 'ok'`): it checks that the name reaches
-- this very installation, not someone else's server.
CREATE TABLE link_domains (
    domain     TEXT    PRIMARY KEY COLLATE NOCASE,
    host       TEXT    NOT NULL COLLATE NOCASE,
    -- pending: saved, not checked yet; ok: checked, goes into emails;
    -- failed: the check failed, emails use the shared address.
    state      TEXT    NOT NULL DEFAULT 'pending' CHECK (state IN ('pending', 'ok', 'failed')),
    -- Why the check failed: a word key (`link_fail_…`).
    error      TEXT    NOT NULL DEFAULT '',
    checked_at INTEGER,
    -- How many checks in a row failed. A working address is not switched off at
    -- the first one: one lost check is no reason to change links in emails.
    fails      INTEGER NOT NULL DEFAULT 0,
    set_by     INTEGER REFERENCES users (id) ON DELETE SET NULL,
    created_at INTEGER NOT NULL
);
CREATE INDEX idx_link_domains_host ON link_domains (host);
CREATE INDEX idx_link_domains_by ON link_domains (set_by);
