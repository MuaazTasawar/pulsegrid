-- Several organisations on one deployment. NULL: belongs to the deployment
-- as a whole, which is everything that existed before this migration.

ALTER TABLE enrolment_keys   ADD COLUMN IF NOT EXISTS org TEXT;
ALTER TABLE devices          ADD COLUMN IF NOT EXISTS org TEXT;
ALTER TABLE alerts           ADD COLUMN IF NOT EXISTS org TEXT;
ALTER TABLE operator_actions ADD COLUMN IF NOT EXISTS org TEXT;

CREATE INDEX IF NOT EXISTS alerts_org_created_at
    ON alerts (org, created_at DESC) WHERE org IS NOT NULL;
CREATE INDEX IF NOT EXISTS operator_actions_org_id
    ON operator_actions (org, id DESC) WHERE org IS NOT NULL;
