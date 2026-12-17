ALTER TABLE session_import
    ADD COLUMN attempt_limit integer NOT NULL DEFAULT 3;
