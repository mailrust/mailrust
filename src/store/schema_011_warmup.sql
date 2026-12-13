-- Mailbox warm-up.
--
-- A new domain that starts sending to strangers right away lands in
-- spam entirely and for long. Reputation is built by correspondence: emails arrive,
-- get read, get answered, get pulled out of spam. Usually this is bought as a
-- service: a network of other people's mailboxes that imitate such correspondence.
--
-- Here the network is your own: the mailboxes of your domains write to each
-- other by themselves, read, reply and pull emails out of spam, that is, they do
-- exactly what others charge for, but on your own infrastructure and without strangers'
-- hands in your mail.

CREATE TABLE warmup (
    account_id  INTEGER PRIMARY KEY REFERENCES accounts (id) ON DELETE CASCADE,
    enabled     INTEGER NOT NULL DEFAULT 0,

    -- How many emails a day the mailbox should send once it is up to speed.
    -- More than forty is not needed: this is correspondence, not a mailing.
    daily_target INTEGER NOT NULL DEFAULT 20,

    -- When warm-up started. The ramp counts from this date: on the first day
    -- two emails, then one more pair a day up to the target. A mailbox that sends
    -- twenty emails from the start looks more suspicious than a silent one.
    started_at  INTEGER NOT NULL,
    created_at  INTEGER NOT NULL
);

-- The warm-up log: who wrote to whom and when, whether they replied, whether the
-- email was pulled out of spam. The last one is the key measure: while emails fall into
-- spam even at your own mailboxes, there is nothing to send outside.
CREATE TABLE warmup_log (
    id           INTEGER PRIMARY KEY,
    from_account INTEGER NOT NULL,
    to_account   INTEGER NOT NULL,
    token        TEXT    NOT NULL,
    sent_at      INTEGER NOT NULL,
    handled_at   INTEGER,
    was_spam     INTEGER NOT NULL DEFAULT 0,
    replied      INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX idx_warmup_token ON warmup_log (token);
CREATE INDEX idx_warmup_day ON warmup_log (from_account, sent_at);
