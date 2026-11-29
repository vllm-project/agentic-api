-- A turn looks up the stored items its input names by public ID alone, which the (tenant_id, public_id) index
-- cannot serve, so every ID scanned the whole table. Creation time and row ID follow the public ID so the
-- original row is the first index entry.
CREATE INDEX idx_items_public_id ON items (public_id, created_at, id);
