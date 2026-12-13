-- Mail rules: several conditions instead of one.
--
-- A rule used to compare exactly one field: "from contains
-- acme". Real tasks are not put that way: "emails from Smith with an invoice in
-- the subject", "everything with an attachment except newsletters", so one had to create
-- a rule for each half of the condition and then keep them in mind in
-- pairs.
--
-- Conditions get their own table: their number is not known in advance, and columns
-- like field2/op2/value2 would run out exactly at the third.

CREATE TABLE rule_conditions (
    id         INTEGER PRIMARY KEY,
    rule_id    INTEGER NOT NULL REFERENCES rules (id) ON DELETE CASCADE,

    -- Which field: from, to, subject, body, attachment.
    field      TEXT    NOT NULL DEFAULT 'from',
    -- How to compare: contains, equals, starts, ends, not_contains.
    op         TEXT    NOT NULL DEFAULT 'contains',
    value      TEXT    NOT NULL DEFAULT '',

    -- Display order in settings. Does not affect matching.
    sort_order INTEGER NOT NULL DEFAULT 0
);

CREATE INDEX idx_rule_conditions ON rule_conditions (rule_id, sort_order);

-- How conditions combine: 1 means all must match, 0 means any is enough.
-- The default is "all": that way a rule with two conditions selects less than with
-- one, not more: erring in that direction is safer.
ALTER TABLE rules ADD COLUMN match_all INTEGER NOT NULL DEFAULT 1;

-- Existing rules move over as they are.
--
-- Without this step, rules that had sorted mail for months would silently stop
-- matching after the update: they would have no conditions at all, and
-- a rule without conditions matches no email.
INSERT INTO rule_conditions (rule_id, field, op, value, sort_order)
SELECT id, field, op, value, 0 FROM rules;
