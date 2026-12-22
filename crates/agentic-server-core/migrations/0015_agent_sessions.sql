CREATE TABLE agent_sessions (
    id TEXT PRIMARY KEY,
    tenant_id TEXT NOT NULL,
    conversation_id TEXT REFERENCES conversations(id) ON DELETE SET NULL,
    created_at BIGINT NOT NULL,
    revision BIGINT NOT NULL DEFAULT 0,
    deleted BIGINT NOT NULL DEFAULT 0,
    snapshot TEXT NOT NULL
);
CREATE INDEX idx_agent_sessions_tenant ON agent_sessions (tenant_id, created_at, id);

CREATE TABLE agent_session_turns (
    id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL REFERENCES agent_sessions(id) ON DELETE CASCADE,
    created_at BIGINT NOT NULL,
    snapshot TEXT NOT NULL
);
CREATE INDEX idx_agent_session_turns_session ON agent_session_turns (session_id, created_at, id);

CREATE TABLE agent_session_items (
    id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL REFERENCES agent_sessions(id) ON DELETE CASCADE,
    turn_id TEXT NOT NULL REFERENCES agent_session_turns(id) ON DELETE CASCADE,
    seq BIGINT NOT NULL,
    published BIGINT NOT NULL,
    failed BIGINT NOT NULL DEFAULT 0,
    tool_error TEXT,
    UNIQUE (session_id, seq)
);

-- Pending input is cleared after it is applied to the shared conversation.
-- The key remains until session deletion to acknowledge retries without duplicating input.
CREATE TABLE agent_session_requests (
    id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL REFERENCES agent_sessions(id) ON DELETE CASCADE,
    request_key TEXT NOT NULL,
    payload TEXT,
    cancel_requested BIGINT NOT NULL,
    UNIQUE (session_id, request_key)
);
