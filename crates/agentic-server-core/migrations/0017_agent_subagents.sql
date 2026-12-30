-- Root turns have no subagent owner. Child turns retain the session's agent configuration ID.
ALTER TABLE agent_session_turns ADD COLUMN subagent_id TEXT;
-- Items after this committed boundary have not yet been applied to the coordinator checkpoint.
ALTER TABLE agent_session_turns ADD COLUMN checkpoint_seq BIGINT;
CREATE INDEX idx_agent_session_turns_subagent ON agent_session_turns(session_id, subagent_id, created_at, id);
CREATE INDEX idx_items_session_agent_seq ON items(session_id, agent_id, seq);
-- Public subagent identity is attached to its first turn, independent of an execution checkpoint.
ALTER TABLE agent_session_turns ADD COLUMN subagent_details TEXT;
