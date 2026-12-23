-- Phase 62: an alert can be scheduled to go out later.
--
-- send_at: when a scheduled alert is due (NULL for one sent at once).
-- sent_at: when a coordinator took a scheduled alert to send it.
-- pending_shards: the shards a scheduled alert still has to be published
--   to; NULL once every shard has it, or once it was cancelled.
-- retry_at: when a coordinator may next try those shards.
--
-- Every column is optional, so a coordinator of the previous version keeps
-- working against this schema: the alerts it inserts are sent at once.

ALTER TABLE alerts
    ADD COLUMN IF NOT EXISTS send_at TIMESTAMPTZ,
    ADD COLUMN IF NOT EXISTS sent_at TIMESTAMPTZ,
    ADD COLUMN IF NOT EXISTS pending_shards TEXT[],
    ADD COLUMN IF NOT EXISTS retry_at TIMESTAMPTZ;

-- What the scheduler looks for every second: only rows with work left.
CREATE INDEX IF NOT EXISTS alerts_pending_send
    ON alerts (retry_at)
    WHERE pending_shards IS NOT NULL;
