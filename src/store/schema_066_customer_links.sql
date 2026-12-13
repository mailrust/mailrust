-- Customer sign-in to "My licenses" (mailrust.com) with a link by email.
--
-- A customer has no account and no password: they enter the address they bought
-- with and get an email with a link. The link works for a day; the database keeps
-- only its fingerprint, the link itself lives in the email and the browser cookie.
-- Empty for customers' installations: only the vendor has the account page.
CREATE TABLE customer_links (
    id          INTEGER PRIMARY KEY,
    token_hash  TEXT    NOT NULL UNIQUE,
    email       TEXT    NOT NULL COLLATE NOCASE,
    created_at  INTEGER NOT NULL,
    expires_at  INTEGER NOT NULL
);
CREATE INDEX idx_customer_links_email ON customer_links (email);
