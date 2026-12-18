-- Phase 57: an alert can expire, be updated and be cancelled.
--
-- Every column is optional or has a default, so a coordinator of the
-- previous version keeps working against this schema during a rolling
-- deploy: the alerts it inserts never expire and are at revision 1.

ALTER TABLE alerts
    ADD COLUMN IF NOT EXISTS expires_at TIMESTAMPTZ,
    ADD COLUMN IF NOT EXISTS revision INTEGER NOT NULL DEFAULT 1,
    ADD COLUMN IF NOT EXISTS updated_at TIMESTAMPTZ,
    ADD COLUMN IF NOT EXISTS cancelled_at TIMESTAMPTZ,
    ADD COLUMN IF NOT EXISTS cancel_reason TEXT;
