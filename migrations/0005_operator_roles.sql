-- Phase 49: operator roles. Each OPERATOR_API_KEYS entry now carries a role
-- (viewer, dispatcher or admin), and the audit trail records the role of the
-- key that was used. Entries written before this migration have no role.
--
-- Refusals of known operators are recorded too, as action `access.denied`
-- with outcome `expired` (the key's expiry has passed) or `forbidden` (the
-- key's role is below what the route needs); the target is the method and
-- path that was asked for.

ALTER TABLE operator_actions ADD COLUMN IF NOT EXISTS role VARCHAR(16);
