-- A turn looks up the stored items its input names by public ID alone. The (tenant_id, public_id) index leads
-- with the tenant, so SQLite and PostgreSQL before 18 scanned the whole table for every ID. Creation time and
-- row ID follow the public ID so an ID's earliest row is the first index entry.
CREATE INDEX idx_items_public_id ON items (public_id, created_at, id);
