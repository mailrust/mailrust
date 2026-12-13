-- Issued licenses: only on the vendor's installation (mailrust.com).
--
-- A license key is checked by the customer without contacting us, so all
-- the vendor knows about its licenses is what it recorded when issuing
-- them: to whom, how many mailboxes, until when, how it was issued (by hand or by payment)
-- and whether it reached the customer. Empty for customers: the issuing screen exists
-- only on an installation with the site and license signing (see `api::licenses`).
CREATE TABLE issued_licenses (
    id          TEXT    PRIMARY KEY,
    -- To whom: a person or a company, as in the license itself.
    name        TEXT    NOT NULL,
    email       TEXT    NOT NULL DEFAULT '',
    -- Mailboxes; 0 means unlimited.
    boxes       INTEGER NOT NULL,
    starts      TEXT    NOT NULL,
    until       TEXT    NOT NULL,
    -- The whole key: sent again when the customer lost the email.
    key         TEXT    NOT NULL,
    note        TEXT    NOT NULL DEFAULT '',
    -- How it was issued: manual by hand, lemonsqueezy by payment.
    source      TEXT    NOT NULL DEFAULT 'manual',
    order_ref   TEXT    NOT NULL DEFAULT '',
    -- Which license it renews.
    renews      TEXT    NOT NULL DEFAULT '',
    created_by  INTEGER REFERENCES users (id) ON DELETE SET NULL,
    created_at  INTEGER NOT NULL,
    sent_at     INTEGER
);
CREATE INDEX idx_issued_licenses_until ON issued_licenses (until);
