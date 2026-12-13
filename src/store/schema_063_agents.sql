-- Agents: AI programs (Claude, ChatGPT, Cursor, custom ones) a person
-- gave access to their mail over MCP. An agent acts on the person's behalf,
-- never wider than their rights, and within them only as far as it was allowed.
CREATE TABLE agents (
    id INTEGER PRIMARY KEY,
    user_id INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    -- 'key' is a key put into the agent's program; 'oauth' means the agent signed in
    -- through mailrust by itself (claude.ai, ChatGPT), its tokens are kept separately.
    kind TEXT NOT NULL DEFAULT 'key',
    -- The key fingerprint (sha256). The key itself is not in the database: it is shown once.
    key_hash TEXT UNIQUE,
    -- The start of the key, to recognise it in the list: "mra_3f9a…".
    key_hint TEXT NOT NULL DEFAULT '',
    -- For an OAuth agent: who it is for the sign-in service.
    client_id TEXT NOT NULL DEFAULT '',
    -- What the agent may do: JSON, see store::agents::Rights.
    rights TEXT NOT NULL DEFAULT '{}',
    created_at INTEGER NOT NULL,
    last_used_at INTEGER,
    expires_at INTEGER,
    revoked_at INTEGER
);
CREATE INDEX idx_agents_user ON agents (user_id);

-- Emails and issues prepared by an agent. They wait for the person's approval,
-- or, if the agent may go without it, are recorded as sent right away: the same
-- table is both the queue and the count of the agent's emails per day.
CREATE TABLE agent_sends (
    id INTEGER PRIMARY KEY,
    agent_id INTEGER NOT NULL REFERENCES agents (id) ON DELETE CASCADE,
    user_id INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    kind TEXT NOT NULL DEFAULT 'mail',
    account_id INTEGER REFERENCES accounts (id) ON DELETE CASCADE,
    -- To whom and about what, in one line, for the list.
    summary TEXT NOT NULL DEFAULT '',
    -- The email itself: JSON, see mcp::mail::Outgoing.
    payload TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    decided_at INTEGER,
    -- 'sent': went out (the person sent it, or the agent may go without approval),
    -- 'rejected': the person declined.
    decision TEXT,
    decided_by INTEGER REFERENCES users (id) ON DELETE SET NULL,
    -- The outcome: the number in the send queue or the reason for refusal.
    result TEXT NOT NULL DEFAULT ''
);
CREATE INDEX idx_agent_sends_waiting ON agent_sends (user_id, decided_at);
CREATE INDEX idx_agent_sends_agent ON agent_sends (agent_id, created_at);
