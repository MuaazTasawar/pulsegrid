-- Phase 58: controlled device registration.
--
-- An admin creates an enrolment key and hands it to whoever installs the
-- app; POST /devices/register then needs it (DEVICE_ENROLMENT=key, the
-- default in production). Only a SHA-256 hash of the key is stored, so the
-- key cannot be read back from the database: it is shown once, when it is
-- created. A key can expire, can be limited to a number of registrations
-- and can be revoked; revoking it stops new registrations but leaves the
-- devices that already used it alone.
--
-- `devices_enrolled` counts registrations made with the key. It is raised
-- in the same transaction that inserts the device, so `max_devices` holds
-- even when many devices register at once. Deleting a device does not give
-- its place back.

CREATE TABLE IF NOT EXISTS enrolment_keys (
    id               UUID PRIMARY KEY,
    name             VARCHAR(64)  NOT NULL,
    key_hash         CHAR(64)     NOT NULL UNIQUE,
    key_prefix       VARCHAR(16)  NOT NULL,
    created_by       VARCHAR(80)  NOT NULL,
    created_at       TIMESTAMPTZ  NOT NULL DEFAULT now(),
    expires_at       TIMESTAMPTZ,
    max_devices      INTEGER CHECK (max_devices > 0),
    devices_enrolled INTEGER      NOT NULL DEFAULT 0,
    revoked_at       TIMESTAMPTZ
);

-- Which key a device registered with; NULL for devices that registered
-- without one (before this phase, or with DEVICE_ENROLMENT=open).
ALTER TABLE devices
    ADD COLUMN IF NOT EXISTS enrolment_key_id UUID REFERENCES enrolment_keys (id);

CREATE INDEX IF NOT EXISTS devices_enrolment_key_id_idx
    ON devices (enrolment_key_id) WHERE enrolment_key_id IS NOT NULL;
