-- A null deadline keeps an uploaded file until it is explicitly deleted.
ALTER TABLE file_search_files ADD COLUMN expires_at BIGINT;
CREATE INDEX file_search_files_expiration ON file_search_files(expires_at, id);
