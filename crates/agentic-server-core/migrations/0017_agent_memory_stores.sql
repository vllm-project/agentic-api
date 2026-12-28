-- Memory stores are a third kind of record in agent_sessions. SQLite cannot alter a CHECK, so the kind moves to a
-- new column, which drops the old constraint, and the store name moves to a column that carries the new one.
DROP INDEX idx_agent_records_kind;
ALTER TABLE agent_sessions ADD COLUMN unchecked_record_type TEXT NOT NULL DEFAULT 'session';
UPDATE agent_sessions SET unchecked_record_type = record_type;
ALTER TABLE agent_sessions DROP COLUMN record_type;
ALTER TABLE agent_sessions RENAME COLUMN unchecked_record_type TO record_type;

ALTER TABLE agent_sessions ADD COLUMN checked_store_name TEXT
    CONSTRAINT agent_record_kind CHECK (
        (record_type = 'session' AND agent_id IS NOT NULL AND agent_settings IS NOT NULL
         AND last_active_at IS NOT NULL AND status IS NOT NULL AND required_actions IS NOT NULL
         AND checked_store_name IS NULL AND store_members IS NULL)
        OR (record_type IN ('history_store', 'memory_store') AND agent_id IS NULL AND agent_settings IS NULL
            AND last_active_at IS NULL AND status IS NULL AND required_actions IS NULL
            AND active_history_store IS NULL
            AND (record_type = 'history_store') = (store_members IS NOT NULL))
    );
UPDATE agent_sessions SET checked_store_name = store_name;
ALTER TABLE agent_sessions DROP COLUMN store_name;
ALTER TABLE agent_sessions RENAME COLUMN checked_store_name TO store_name;
CREATE INDEX idx_agent_records_kind ON agent_sessions (tenant_id, record_type, id);

-- A memory note is an item that its store owns. Its ID follows from the store and the path, so the primary key keeps
-- a path unique in the store. A deleted note has no path; its row remains to continue the revisions.
ALTER TABLE items ADD COLUMN note_path TEXT;
ALTER TABLE items ADD COLUMN note_revision BIGINT;
