-- Phase 44: who did what. Every privileged change made through the API
-- (dispatching an alert, revoking or deleting a device) is recorded with the
-- name of the operator whose key was used.

CREATE TABLE IF NOT EXISTS operator_actions (
    id          BIGSERIAL PRIMARY KEY,
    at          TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    -- The operator name from OPERATOR_API_KEYS (`name:key`, or
    -- `operator-N` for a key without a name).
    operator    VARCHAR(64) NOT NULL,
    -- What was done: alert.dispatch, device.revoke, device.delete.
    action      VARCHAR(32) NOT NULL,
    -- What it was done to (an alert id or a device id).
    target      TEXT NOT NULL,
    -- ok, or partial when an alert reached only some of its shards.
    outcome     VARCHAR(16) NOT NULL,
    -- The X-Request-Id of the call, to find its log lines.
    request_id  TEXT
);

CREATE INDEX IF NOT EXISTS idx_operator_actions_at
    ON operator_actions (at DESC, id DESC);
CREATE INDEX IF NOT EXISTS idx_operator_actions_operator_at
    ON operator_actions (operator, at DESC, id DESC);
CREATE INDEX IF NOT EXISTS idx_operator_actions_target
    ON operator_actions (target);
