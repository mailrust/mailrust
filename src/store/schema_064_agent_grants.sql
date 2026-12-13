-- Agent sign-in over OAuth (claude.ai, ChatGPT, Claude Code, Cursor: everyone
-- who signs in by itself): programs, exchange codes and agent tokens. The agent itself
-- is a regular `agents` row of kind 'oauth': rights, mailboxes, revocation are the same.

-- Programs that sign in by themselves. Registered via /mcp/register (DCR):
-- we issued the id; named itself by the address of its description (CIMD): the id is
-- that address, and we fetched the description and remember it.
CREATE TABLE agent_clients (
    id INTEGER PRIMARY KEY,
    client_id TEXT NOT NULL UNIQUE,
    -- 'dcr' registered itself; 'cimd' a description at an address.
    kind TEXT NOT NULL,
    name TEXT NOT NULL DEFAULT '',
    -- Return addresses, a JSON array: the code goes only to them.
    redirect_uris TEXT NOT NULL DEFAULT '[]',
    -- How the program proves itself at exchange: 'none' (exchange relies on
    -- PKCE), 'client_secret_post', 'client_secret_basic'.
    auth_method TEXT NOT NULL DEFAULT 'none',
    -- The secret's fingerprint (sha256) if a secret was issued. The secret itself is not here.
    secret_hash TEXT,
    -- The program's website, to show the person at consent.
    client_uri TEXT NOT NULL DEFAULT '',
    created_at INTEGER NOT NULL,
    -- When the description (CIMD) was fetched: refreshed once a day.
    fetched_at INTEGER,
    last_used_at INTEGER,
    -- Which address it registered from: registrations from one address are counted.
    ip TEXT NOT NULL DEFAULT ''
);
CREATE INDEX idx_agent_clients_ip ON agent_clients (ip, created_at);

-- An exchange code: lives for minutes, works once, for whom it was issued, with the
-- return address and the PKCE secret it was issued for.
CREATE TABLE agent_codes (
    code_hash TEXT PRIMARY KEY,
    agent_id INTEGER NOT NULL REFERENCES agents (id) ON DELETE CASCADE,
    client_id TEXT NOT NULL,
    redirect_uri TEXT NOT NULL,
    -- base64url(sha256(code_verifier)): PKCE, S256 only.
    challenge TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL,
    used_at INTEGER
);

-- Agent tokens: a short one (an hour) the agent uses for /mcp; a long one to
-- exchange for a new pair. The tokens themselves are not stored, only fingerprints.
CREATE TABLE agent_tokens (
    id INTEGER PRIMARY KEY,
    agent_id INTEGER NOT NULL REFERENCES agents (id) ON DELETE CASCADE,
    client_id TEXT NOT NULL,
    -- 'access' or 'refresh'.
    kind TEXT NOT NULL,
    token_hash TEXT NOT NULL UNIQUE,
    -- The chain: the fingerprint of the code it all started from. A code presented
    -- twice, or a long token that was already replaced, and the whole chain is revoked.
    chain TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL,
    -- The long token was exchanged for a new pair.
    rotated_at INTEGER,
    revoked_at INTEGER
);
CREATE INDEX idx_agent_tokens_agent ON agent_tokens (agent_id);
CREATE INDEX idx_agent_tokens_chain ON agent_tokens (chain);
