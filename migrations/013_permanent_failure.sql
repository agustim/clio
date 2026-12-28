-- Marca de fallada permanent (HTTP 4xx definitiu, vídeo esborrat/privat,
-- repo inexistent...): el reaper no la reintenta automàticament.
ALTER TABLE links ADD COLUMN permanent_failure INTEGER NOT NULL DEFAULT 0;

CREATE INDEX IF NOT EXISTS idx_links_failed_retryable
    ON links(status, permanent_failure, updated_at);
