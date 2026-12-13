-- What starts a sequence by itself: something a newsletter subscriber does.
--
-- `joined`: subscribed to the list (confirmed, or added as subscribed);
-- `tag`: has the tag `value` (given by a form, the website API or by hand);
-- `clicked`: clicked a link in an issue of the list whose address contains `value`.
-- The person goes into the sequence once: a second event finds them already there.
CREATE TABLE campaign_starts (
    id          INTEGER PRIMARY KEY,
    campaign_id INTEGER NOT NULL REFERENCES campaigns (id) ON DELETE CASCADE,
    list_id     INTEGER NOT NULL REFERENCES lists (id) ON DELETE CASCADE,
    kind        TEXT    NOT NULL CHECK (kind IN ('joined', 'tag', 'clicked')),
    value       TEXT    NOT NULL DEFAULT '',
    created_at  INTEGER NOT NULL
);
CREATE INDEX idx_campaign_starts_list ON campaign_starts (list_id);
CREATE INDEX idx_campaign_starts_campaign ON campaign_starts (campaign_id);
