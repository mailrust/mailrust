-- Shared campaigns: prospects can be worked by a team.
--
-- A campaign was one person's job: they created it, wrote it and
-- handled the replies. But sales are rarely done by one: one person sets up the emails,
-- two answer the replies, and a manager wants to see the pipeline without touching
-- anything. Until now that meant signing in under someone else's
-- name.
--
-- A campaign gets a team. There is still one owner: emails, sending
-- and launch belong to them. Someone allowed in sees the campaign on their side:
--   work: works the prospects: stages and outcomes, snooze, manual steps,
--          new prospects;
--   view: only looks.
CREATE TABLE campaign_access (
    campaign_id INTEGER NOT NULL REFERENCES campaigns (id) ON DELETE CASCADE,
    user_id     INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    level       TEXT    NOT NULL DEFAULT 'work' CHECK (level IN ('work', 'view')),
    created_at  INTEGER NOT NULL,
    PRIMARY KEY (campaign_id, user_id)
);
CREATE INDEX idx_campaign_access_user ON campaign_access (user_id);

-- In a shared campaign it matters who did what: a prospect's log entry
-- gets a person. Empty means the campaign itself made the entry.
ALTER TABLE prospect_events ADD COLUMN user_id INTEGER REFERENCES users (id) ON DELETE SET NULL;
