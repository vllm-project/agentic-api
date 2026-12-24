-- Project-owned memory stores of the Agents API. The ID carries the creation order, and a page of the list
-- continues after the last ID of the page before it.
CREATE TABLE agent_memory_stores (
    id TEXT PRIMARY KEY,
    tenant_id TEXT NOT NULL,
    created_at BIGINT NOT NULL,
    name TEXT,
    metadata TEXT
);
CREATE INDEX idx_agent_memory_stores_tenant ON agent_memory_stores (tenant_id, id);
