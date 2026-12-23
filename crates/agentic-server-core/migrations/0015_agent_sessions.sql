CREATE TABLE agent_sessions (
    id TEXT PRIMARY KEY,
    tenant_id TEXT NOT NULL,
    created_at BIGINT NOT NULL,
    revision BIGINT NOT NULL DEFAULT 0,
    deleted BIGINT NOT NULL DEFAULT 0,
    agent_id TEXT NOT NULL,
    agent_settings TEXT NOT NULL,
    last_active_at BIGINT NOT NULL,
    status TEXT NOT NULL,
    metadata TEXT NOT NULL,
    required_actions TEXT NOT NULL,
    error TEXT,
    usage TEXT,
    -- The live gateway's renewable claim; a restart must not interrupt another live owner.
    execution_owner TEXT,
    -- Expiry in Unix milliseconds, renewed during inference and client-tool waits.
    lease_expires_at BIGINT
);
CREATE INDEX idx_agent_sessions_tenant ON agent_sessions (tenant_id, created_at, id);

CREATE TABLE agent_session_turns (
    id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL REFERENCES agent_sessions(id) ON DELETE CASCADE,
    created_at BIGINT NOT NULL,
    agent_id TEXT NOT NULL,
    status TEXT NOT NULL,
    started_at BIGINT,
    completed_at BIGINT,
    error TEXT,
    usage TEXT,
    execution_metadata TEXT
);
CREATE INDEX idx_agent_session_turns_session ON agent_session_turns (session_id, created_at, id);

-- Canonical history is shared with Responses and Conversations. An item has one owner.
-- Optional session owner. Mutually exclusive with conversation_id; session deletion
-- removes its items. Future history-store membership must not own these rows.
ALTER TABLE items ADD COLUMN session_id TEXT REFERENCES agent_sessions(id) ON DELETE CASCADE
    CHECK (session_id IS NULL OR conversation_id IS NULL);
-- Turn that produced or received the item. NULL for non-session items. Used to
-- retrieve a turn's history; the existing seq column orders items within a session.
ALTER TABLE items ADD COLUMN turn_id TEXT REFERENCES agent_session_turns(id) ON DELETE CASCADE;
-- Agent responsible for this session item. NULL for non-session items. Kept separate
-- from session ownership so root and subagent execution can preserve attribution.
ALTER TABLE items ADD COLUMN agent_id TEXT;
-- Session history visibility: context is initial history or internal discovery;
-- pending output is available for continuation but withheld from public listing;
-- published items are client-visible. NULL for non-session items. Turn completion
-- publishes pending output in the same transaction as the terminal lifecycle state.
ALTER TABLE items ADD COLUMN session_visibility TEXT
    CHECK (session_visibility IN ('context', 'pending', 'published'));
CREATE UNIQUE INDEX idx_items_session_sequence ON items (session_id, seq);
CREATE INDEX idx_items_session_turn ON items (session_id, turn_id);

-- Pending input is cleared after it is applied to canonical session history.
-- The key remains until session deletion to acknowledge retries without duplicating input.
CREATE TABLE agent_session_requests (
    id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL REFERENCES agent_sessions(id) ON DELETE CASCADE,
    request_key TEXT NOT NULL,
    payload TEXT,
    held BIGINT NOT NULL DEFAULT 0,
    cancel_turn_id TEXT REFERENCES agent_session_turns(id) ON DELETE CASCADE,
    UNIQUE (session_id, request_key)
);
