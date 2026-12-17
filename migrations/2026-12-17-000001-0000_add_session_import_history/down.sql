DROP INDEX idx_session_import_history;

ALTER TABLE session_import
    DROP COLUMN submitted_at;
