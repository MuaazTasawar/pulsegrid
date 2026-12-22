-- Phase 60: an alert can cover a polygon instead of a circle.
--
-- The corners as a JSON list of [lat, lon] pairs. center_lat, center_lon and
-- radius_meters still hold a circle around the polygon, so every query and
-- every coordinator of the previous version keeps working: the alerts it
-- inserts have no polygon, and to it a polygon alert looks like its circle.

ALTER TABLE alerts
    ADD COLUMN IF NOT EXISTS polygon JSONB;
