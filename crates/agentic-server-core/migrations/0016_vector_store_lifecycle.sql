-- Existing stores remain permanent. Creation time seeds their expiration anchor.
ALTER TABLE file_search_stores ADD COLUMN last_active_at BIGINT;
ALTER TABLE file_search_stores ADD COLUMN expires_after_days BIGINT;
ALTER TABLE file_search_stores ADD COLUMN expires_at BIGINT;
ALTER TABLE file_search_stores ADD COLUMN lifecycle_status TEXT NOT NULL DEFAULT 'completed';
UPDATE file_search_stores SET last_active_at = created_at;
CREATE INDEX file_search_store_expiration ON file_search_stores(lifecycle_status, expires_at, id);

-- An attachment published before this migration can reparse its original upload on demand.
ALTER TABLE file_search_attachments ADD COLUMN status TEXT NOT NULL DEFAULT 'completed';
ALTER TABLE file_search_attachments ADD COLUMN parsed_content TEXT;
CREATE INDEX file_search_attachment_status ON file_search_attachments(store_id, status, created_at, file_id);
