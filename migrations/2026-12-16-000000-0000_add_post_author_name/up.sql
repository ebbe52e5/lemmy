ALTER TABLE post
    ADD COLUMN author_name text,
    ADD CONSTRAINT post_author_name_not_blank CHECK (author_name IS NULL OR btrim(author_name) <> '');
