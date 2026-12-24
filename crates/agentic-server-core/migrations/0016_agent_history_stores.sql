-- The composite keys enforce project ownership even if a caller guesses an ID.
CREATE UNIQUE INDEX idx_agent_sessions_tenant_id ON agent_sessions (tenant_id, id);

CREATE TABLE agent_history_stores (
    tenant_id TEXT NOT NULL,
    id TEXT NOT NULL,
    created_at BIGINT NOT NULL,
    name TEXT,
    metadata TEXT,
    PRIMARY KEY (tenant_id, id)
);

-- Membership owns neither the session nor its canonical items.
CREATE TABLE agent_history_store_sessions (
    tenant_id TEXT NOT NULL,
    store_id TEXT NOT NULL,
    session_id TEXT NOT NULL,
    PRIMARY KEY (tenant_id, store_id, session_id),
    FOREIGN KEY (tenant_id, store_id) REFERENCES agent_history_stores (tenant_id, id) ON DELETE CASCADE,
    FOREIGN KEY (tenant_id, session_id) REFERENCES agent_sessions (tenant_id, id) ON DELETE CASCADE
);
CREATE INDEX idx_agent_history_membership ON agent_history_store_sessions (tenant_id, session_id, store_id);
