-- A summary of an email written by the assistant.
--
-- The assistant is a request to someone else's service: it costs money and time. The
-- email does not change, so its summary does not change either: computed once and
-- kept. The row belongs to a person: everyone has their own key, model and
-- summary language.
CREATE TABLE briefs (
    message_id INTEGER NOT NULL REFERENCES messages (id) ON DELETE CASCADE,
    user_id    INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    text       TEXT    NOT NULL,
    model      TEXT    NOT NULL,
    created_at INTEGER NOT NULL,
    PRIMARY KEY (message_id, user_id)
) WITHOUT ROWID;
