-- Earlier jobs did not store their submission timestamp.
ALTER TABLE session_import
    ADD COLUMN submitted_at timestamptz;

ALTER TABLE session_import
    ALTER COLUMN submitted_at SET DEFAULT now();

CREATE INDEX idx_session_import_history ON session_import (requester_id, id DESC);
