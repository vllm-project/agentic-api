-- A `store: false` background response is kept only for a temporary retention period, as OpenAI keeps one.
-- `background_retention_ms` is how long, set when it is queued; the terminal status sets
-- `background_retained_until` to that long after it finishes. Reads treat a row past `background_retained_until`
-- as missing, and maintenance deletes it once `background_held_until` has passed too: a running turn that continues
-- the response keeps renewing it, because storing that turn needs this row. Every other response keeps the columns
-- NULL.
ALTER TABLE responses ADD COLUMN background_retention_ms BIGINT;
ALTER TABLE responses ADD COLUMN background_retained_until BIGINT;
ALTER TABLE responses ADD COLUMN background_held_until BIGINT;

-- Maintenance scans only rows with a retention deadline, oldest first.
CREATE INDEX idx_responses_background_retained_until ON responses (background_retained_until)
    WHERE background_retained_until IS NOT NULL;
