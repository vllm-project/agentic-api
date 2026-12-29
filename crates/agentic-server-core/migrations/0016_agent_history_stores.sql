-- Store metadata shares agent storage; transcripts remain in items.
ALTER TABLE agent_sessions ADD COLUMN nullable_agent_id TEXT;
UPDATE agent_sessions SET nullable_agent_id = agent_id;
ALTER TABLE agent_sessions DROP COLUMN agent_id;
ALTER TABLE agent_sessions RENAME COLUMN nullable_agent_id TO agent_id;

ALTER TABLE agent_sessions ADD COLUMN nullable_agent_settings TEXT;
UPDATE agent_sessions SET nullable_agent_settings = agent_settings;
ALTER TABLE agent_sessions DROP COLUMN agent_settings;
ALTER TABLE agent_sessions RENAME COLUMN nullable_agent_settings TO agent_settings;

ALTER TABLE agent_sessions ADD COLUMN nullable_last_active_at BIGINT;
UPDATE agent_sessions SET nullable_last_active_at = last_active_at;
ALTER TABLE agent_sessions DROP COLUMN last_active_at;
ALTER TABLE agent_sessions RENAME COLUMN nullable_last_active_at TO last_active_at;

ALTER TABLE agent_sessions ADD COLUMN nullable_status TEXT;
UPDATE agent_sessions SET nullable_status = status;
ALTER TABLE agent_sessions DROP COLUMN status;
ALTER TABLE agent_sessions RENAME COLUMN nullable_status TO status;

ALTER TABLE agent_sessions ADD COLUMN nullable_required_actions TEXT;
UPDATE agent_sessions SET nullable_required_actions = required_actions;
ALTER TABLE agent_sessions DROP COLUMN required_actions;
ALTER TABLE agent_sessions RENAME COLUMN nullable_required_actions TO required_actions;

-- A standalone store has no synthetic session or agent identity.
ALTER TABLE agent_sessions ADD COLUMN store_name TEXT;
ALTER TABLE agent_sessions ADD COLUMN store_members TEXT;
ALTER TABLE agent_sessions ADD COLUMN active_history_store TEXT;
ALTER TABLE agent_sessions ADD COLUMN record_type TEXT NOT NULL DEFAULT 'session'
    CONSTRAINT agent_record_kind CHECK (
        (record_type = 'session' AND agent_id IS NOT NULL AND agent_settings IS NOT NULL
         AND last_active_at IS NOT NULL AND status IS NOT NULL AND required_actions IS NOT NULL
         AND store_name IS NULL AND store_members IS NULL)
        OR (record_type = 'history_store' AND agent_id IS NULL AND agent_settings IS NULL
            AND last_active_at IS NULL AND status IS NULL AND required_actions IS NULL
            AND active_history_store IS NULL AND store_members IS NOT NULL)
    );
CREATE INDEX idx_agent_records_kind ON agent_sessions (tenant_id, record_type, id);
-- Only turns admitted with history enabled are exposed by the history tool.
ALTER TABLE agent_session_turns ADD COLUMN history_enabled BIGINT NOT NULL DEFAULT 0;
-- Accepted input uses the shared item rows until the owning turn applies it.
ALTER TABLE items ADD COLUMN session_input_state TEXT CHECK (session_input_state IN ('queued', 'held'));
ALTER TABLE items ADD COLUMN session_input_id TEXT;
CREATE INDEX idx_items_session_input ON items (session_id, session_input_state, id);
-- Request receipts contain keys only; input content is never copied into a turn payload.
ALTER TABLE agent_session_turns ADD COLUMN request_keys TEXT NOT NULL DEFAULT '[]';
ALTER TABLE agent_session_turns ADD COLUMN cancel_requested BIGINT NOT NULL DEFAULT 0;
-- Input content now belongs to items; former queued request payloads are discarded.
DROP TABLE agent_session_requests;
