UPDATE session_import
SET attempts = GREATEST(0, attempts - (attempt_limit - 3))
WHERE attempt_limit > 3 AND status IN ('queued', 'processing');

ALTER TABLE session_import
    DROP COLUMN attempt_limit;
