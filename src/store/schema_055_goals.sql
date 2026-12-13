-- Outreach for any task: the campaign's goal, its pipeline and money.
--
-- A campaign knew two kinds until now: "for links" and "just correspondence".
-- But cold emails are used to sell, find partners, invite journalists,
-- hire, ask for reviews and win back lost customers, and each of
-- these has its own path after a reply. "Replied → agreed" describes it
-- with one arrow; here a campaign gets its own stages, and a prospect
-- a place on them and a deal amount.

-- What the campaign aims at: `links`, `sales`, `partners`, `press`,
-- `hiring`, `reviews`, `winback`; empty means just correspondence. The sequence
-- engine does not care about the goal (it still looks at `kind`): it
-- decides the default stages and the words on screen.
ALTER TABLE campaigns ADD COLUMN goal TEXT NOT NULL DEFAULT '';

-- Pipeline stages after a reply: a JSON array of names, from the first to
-- the winning one: `["Interested","Meeting","Proposal","Deal"]`. The person
-- may name them their own way. An empty array means no stages, and the path is the old one:
-- "replied → agreed".
ALTER TABLE campaigns ADD COLUMN stages TEXT NOT NULL DEFAULT '[]';

-- The currency of the campaign's deals: "$", "EUR", "€", as the person wrote it.
ALTER TABLE campaigns ADD COLUMN currency TEXT NOT NULL DEFAULT '';

-- Which stage the prospect is at: a number from one. Zero means not in the pipeline yet (did not
-- reply) or the campaign has no stages.
ALTER TABLE prospects ADD COLUMN stage INTEGER NOT NULL DEFAULT 0;
ALTER TABLE prospects ADD COLUMN stage_at INTEGER;

-- What the deal with them is worth: a whole number, in the campaign's money.
ALTER TABLE prospects ADD COLUMN value INTEGER NOT NULL DEFAULT 0;

-- When the conversation ended: agreed, the link went live, or a miss. Until
-- now "when" could only be guessed from the last email.
ALTER TABLE prospects ADD COLUMN closed_at INTEGER;

UPDATE campaigns SET goal = 'links' WHERE kind = 'links';

-- For those whose conversation is already over, "when" is taken from the log: the last
-- thing that happened to them.
UPDATE prospects
SET closed_at = coalesce((SELECT max(e.created_at) FROM prospect_events e WHERE e.prospect_id = prospects.id), created_at)
WHERE status IN ('agreed', 'placed', 'lost');
