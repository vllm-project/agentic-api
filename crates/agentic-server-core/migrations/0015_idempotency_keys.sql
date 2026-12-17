-- One row per Idempotency-Key within its scope (`key_hash`). A request claims its key `in_flight` under a
-- renewable lease; a finished request marks it `completed` with the response it created. Maintenance deletes a
-- row once `expires_at` has passed and no live lease holds it.
CREATE TABLE IF NOT EXISTS idempotency_keys (
    key_hash     TEXT PRIMARY KEY,
    request_hash TEXT NOT NULL,
    state        TEXT NOT NULL CHECK (state IN ('in_flight', 'completed')),
    lease_token  TEXT,
    lease_until  BIGINT NOT NULL DEFAULT 0,
    response_id  TEXT,
    expires_at   BIGINT NOT NULL,
    CHECK ((state = 'in_flight' AND lease_token IS NOT NULL) OR (state <> 'in_flight' AND lease_token IS NULL))
);

CREATE INDEX IF NOT EXISTS idx_idempotency_keys_expiry ON idempotency_keys (expires_at);
