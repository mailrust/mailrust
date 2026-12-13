-- Brakes for an email series.
--
-- A series is a mailing like an issue, and damages the sender's name just
-- the same: a dirty list imported at once with "start the series" ticked, and emails
-- into nowhere went out by the hundred. An issue stops itself in such trouble; a series
-- now does too. `series_why` remembers why it stopped (empty means a
-- person turned it off or it is running), `series_at` when it was last turned on:
-- trouble is counted from that minute, not by emails sent before the list was fixed.
ALTER TABLE lists ADD COLUMN series_why TEXT NOT NULL DEFAULT '';
ALTER TABLE lists ADD COLUMN series_at INTEGER NOT NULL DEFAULT 0;

-- The series queue is worked through by email: "who on this list is due
-- email number N", each email has its own pace. An index on the due date alone
-- does not work for that: the waiting subscribers of one list would mean going through
-- those of all the others, and an import at once leaves thousands waiting for days.
-- The subscriber's list is written next to the due date: it does not change for a subscriber.
ALTER TABLE series_runs ADD COLUMN list_id INTEGER NOT NULL DEFAULT 0;
UPDATE series_runs SET list_id = coalesce((SELECT s.list_id FROM subscribers s WHERE s.id = series_runs.subscriber_id), 0);
CREATE INDEX idx_series_queue ON series_runs (list_id, step_done, next_at) WHERE next_at IS NOT NULL;
