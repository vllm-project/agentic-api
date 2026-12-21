-- Request-rate buckets shared by gateway instances: each row is its caller's next GCRA arrival time, in wall-clock
-- microseconds. A row whose time has passed is a full bucket and can be deleted. Pruning scans without an index on
-- arrival_at_us, since rows exist only for recently active callers.
CREATE TABLE IF NOT EXISTS rate_limit_buckets (
    caller_key    TEXT PRIMARY KEY,
    arrival_at_us BIGINT NOT NULL
);
