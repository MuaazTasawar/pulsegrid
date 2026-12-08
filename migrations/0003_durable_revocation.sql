-- Phase 43: a revocation must survive Redis losing its data.
--
-- Redis holds the revocation list that every authenticated request checks,
-- because that check has to be fast. Redis is not the durable record,
-- though: a restart without persistence, a flush or a failover to an empty
-- replica would forget the list, and a revoked device's still-valid token
-- would work again. The revocation is therefore also stored here, and every
-- device endpoint that reads the device row refuses a revoked one.

ALTER TABLE devices
    ADD COLUMN IF NOT EXISTS revoked_at TIMESTAMPTZ;
