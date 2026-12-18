CREATE TABLE IF NOT EXISTS file_search_pgvector_chunks (
    store_id TEXT NOT NULL,
    file_id TEXT NOT NULL,
    chunk_index BIGINT NOT NULL,
    embedding vector,
    document tsvector NOT NULL,
    PRIMARY KEY (store_id, file_id, chunk_index),
    FOREIGN KEY (store_id, file_id, chunk_index)
        REFERENCES file_search_chunks (store_id, file_id, chunk_index) ON DELETE CASCADE
);

CREATE OR REPLACE FUNCTION file_search_project_pgvector_chunk() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF EXISTS (
        SELECT 1 FROM file_search_stores
        WHERE id = NEW.store_id AND embedding_identity LIKE 'index:%:pgvector:cosine-f32:v1:%'
    ) THEN
        INSERT INTO file_search_pgvector_chunks (store_id, file_id, chunk_index, embedding, document)
        VALUES (
            NEW.store_id, NEW.file_id, NEW.chunk_index,
            l2_normalize((NEW.data::jsonb ->> 'embedding')::vector),
            to_tsvector('simple', NEW.data::jsonb ->> 'text')
        )
        ON CONFLICT (store_id, file_id, chunk_index) DO UPDATE
        SET embedding = EXCLUDED.embedding, document = EXCLUDED.document
        WHERE (file_search_pgvector_chunks.embedding, file_search_pgvector_chunks.document)
            IS DISTINCT FROM (EXCLUDED.embedding, EXCLUDED.document);
    END IF;
    RETURN NEW;
END;
$$;

DROP TRIGGER IF EXISTS file_search_pgvector_project ON file_search_chunks;
CREATE TRIGGER file_search_pgvector_project
AFTER INSERT OR UPDATE OF data ON file_search_chunks
FOR EACH ROW EXECUTE FUNCTION file_search_project_pgvector_chunk();

INSERT INTO file_search_pgvector_chunks (store_id, file_id, chunk_index, embedding, document)
SELECT chunks.store_id, chunks.file_id, chunks.chunk_index,
       l2_normalize((chunks.data::jsonb ->> 'embedding')::vector),
       to_tsvector('simple', chunks.data::jsonb ->> 'text')
FROM file_search_stores AS stores
JOIN file_search_chunks AS chunks ON chunks.store_id = stores.id
WHERE stores.embedding_identity LIKE 'index:%:pgvector:cosine-f32:v1:%'
ON CONFLICT (store_id, file_id, chunk_index) DO NOTHING;

CREATE INDEX IF NOT EXISTS file_search_pgvector_text
ON file_search_pgvector_chunks USING gin (document);
