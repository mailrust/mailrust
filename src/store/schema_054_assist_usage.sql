-- Assistant usage.
--
-- The assistant runs on the person's key and at their expense, and how much it
-- spent used to be visible only in the service's own account, and even then
-- as one sum. Here the client keeps count itself: how many times it was asked, about what,
-- and how many tokens it took: the units in which the service measures
-- text and bills.
--
-- A row is an hour, a task and a model: by hour the count folds into days in
-- the person's zone, by task it shows where it goes, by model with what.
-- The questions and answers themselves are not here and must not be: only numbers.
CREATE TABLE assist_usage (
    user_id    INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    -- Start of the hour when it was asked (seconds, UTC).
    hour       INTEGER NOT NULL,
    -- About what: brief is an email summary, write an email on request, next a
    -- completion while typing… The full list is in `assist.rs`.
    what       TEXT    NOT NULL,
    model      TEXT    NOT NULL DEFAULT '',
    calls      INTEGER NOT NULL DEFAULT 0,
    -- Of these, the service refused or did not answer.
    failed     INTEGER NOT NULL DEFAULT 0,
    -- How many tokens went to the service and how many it returned, by its own count.
    tokens_in  INTEGER NOT NULL DEFAULT 0,
    tokens_out INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (user_id, hour, what, model)
) WITHOUT ROWID;
