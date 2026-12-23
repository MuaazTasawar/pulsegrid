-- Phase 64: an alert's area can be several polygons, and cross longitude 180.
--
-- polygons: a JSON list of polygons, each a list of [lat, lon] corners. Used
-- instead of the column polygon for areas the previous version cannot read
-- there. To a coordinator of that version such an alert looks like the circle
-- around it, which center_lat, center_lon and radius_meters hold.

ALTER TABLE alerts
    ADD COLUMN IF NOT EXISTS polygons JSONB;
