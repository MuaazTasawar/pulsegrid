-- Phase 63: an alert can carry its text in several languages.
--
-- language: what title and message are written in (NULL: not said).
-- translations: {"ur": {"title": "...", "message": "..."}, ...}; NULL when
--   there are none.
--
-- Both are optional, so a coordinator of the previous version keeps working
-- against this schema.

ALTER TABLE alerts
    ADD COLUMN IF NOT EXISTS language TEXT,
    ADD COLUMN IF NOT EXISTS translations JSONB;
