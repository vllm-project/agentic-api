# Files, vector stores, and file search

Agentic API stores uploaded file bytes on the local filesystem. File metadata,
vector stores, chunks, and vectors use its SQLite or PostgreSQL database. The
Files and vector-store HTTP APIs can ingest and search documents directly.
The Responses `file_search` built-in tool uses the same service to supply
retrieved passages to the model.

## Configure local file storage

The Files API saves uploaded bytes under `~/.agentic-api/files` by default, or
`$AGENTIC_API_HOME/files` when `AGENTIC_API_HOME` is set. Configure another directory
in `config.toml`:

```toml
[files]
storage_dir = "/var/lib/agentic-api/files"
```

`AGENTIC_FILES_STORAGE_DIR` overrides this setting. Use an absolute path. The
directory is created when needed for the first upload. Files are stored under
generated file IDs; uploaded filenames remain metadata and never select a filesystem path.

Use a persistent writable volume for container deployments. Restoring or moving
an installation requires both the database and the files directory. Multiple
replicas must share the same database and files directory; independent local
disks are suitable for a single replica.

## Configure embeddings

With no embedding configuration, ingestion and search use keyword retrieval.
For semantic and hybrid retrieval, configure an OpenAI-compatible embeddings
endpoint in `~/.agentic-api/config.toml`:

```toml
[file_search]
embedding_base_url = "http://localhost:8001/v1"
embedding_model = "your-embedding-model"
api_key_env = "EMBEDDING_API_KEY"
```

The endpoint receives `POST /v1/embeddings`; include `/v1` in the base URL if your
provider requires it. The key environment variable is optional. Environment
variables `AGENTIC_FILE_SEARCH_EMBEDDING_BASE_URL`,
`AGENTIC_FILE_SEARCH_EMBEDDING_MODEL`, and `AGENTIC_FILE_SEARCH_EMBEDDING_API_KEY`
override these settings. The generation model and embedding model can be served
by separate processes.

A vector store records its search provider identity, embedding endpoint, model,
and vector dimensions. Changing the provider or embedding configuration requires
a new store and reingestion. The default SQL repository preserves the identities
of stores created before provider injection was added.

### Configure retrieval models

Use `[vector_stores]` in `config.toml` to choose models for query rewriting, the
reranker, and contextual ingestion. The model catalog belongs to the deployment.
Queries and tool requests can select allowlisted models by name when a model
selector is supported.

```toml
[vector_stores]
default_provider_id = "local"

[vector_stores.providers.local]
base_url = "http://localhost:8001/v1"
models = ["local-chat", "local-reranker"]
api_key_env = "RETRIEVAL_API_KEY"

[vector_stores.rewrite_query_params.model]
provider_id = "local"
model_id = "local-chat"

[vector_stores.default_reranker_model]
provider_id = "local"
model_id = "local-reranker"

[vector_stores.contextual_retrieval_params.model]
provider_id = "local"
model_id = "local-chat"
```

The example uses the existing `[file_search]` embedding settings. To select
embeddings from the catalog, configure `[vector_stores.default_embedding_model]`
with a provider and model instead of the legacy embedding settings. Its optional
`embedding_dimensions` is validated against provider output and included in the
stored embedding identity.

On vector store search, `rewrite_query: true` rewrites each query before
retrieval and returns the rewritten values in `search_query`. The Responses
file search tool accepts the same setting as a gateway extension. The rewriting
model receives the supplied queries.

The default `ranker: "auto"` applies the deployment strategy. Set
`default_reranker_strategy = "neural"` under `[vector_stores.chunk_retrieval_params]`
to use the configured model by default. `ranker: "none"` bypasses the model.
The gateway extensions `"neural"` and `"classifier"` use the configured vLLM
`/rerank` endpoint on bounded candidates before applying the score threshold
and final result limit. These gateway ranker names select a deployment model.
OpenAI's named model rankers are unsupported. Retrieval quality and scores depend
on the configured provider and model.

To generate context during ingestion, use
`"chunking_strategy":{"type":"contextual","contextual":{}}` when attaching files.
This gateway extension sends the document and its chunks to the configured
context model and uses its output as extra embedding input. Retrieved passages
retain the original chunk text. `max_document_tokens` uses the gateway's bounded
`cl100k_base` tokenization and limits the document before the model calls.

### Use sqlite-vec for semantic search

For a file-backed SQLite deployment, install a trusted [sqlite-vec loadable
extension](https://github.com/asg017/sqlite-vec) and set its absolute path:

```toml
[file_search]
sqlite_vec_extension_path = "/opt/sqlite-vec/vec0.so"
```

`AGENTIC_FILE_SEARCH_SQLITE_VEC_EXTENSION_PATH` overrides the configuration
file. The gateway loads this binary at startup, so keep it under deployment
control. The SQLite vector index stores unit-normalized float32 embeddings and
uses cosine distance for semantic search. Keyword and hybrid modes use the
bounded exact SQL ranker. SQLite-vec is optional; without an extension path,
all search modes use the SQL repository unless pgvector is configured. Existing vector stores retain their
provider identity and must be reingested to change providers.

## Integrate storage providers

`FileSearchService::new` uses the existing SQLite or PostgreSQL pool for file
metadata, vector stores, attachments, and exact chunk retrieval, plus the local
filesystem for uploaded bytes. A persistent volume claim (PVC) mounted at the
configured files directory uses this same local-files implementation.

Rust integrations can instead supply implementations of `FileSearchRepository`
and `FileBlobStore` through `FileSearchService::with_providers`, then wrap the
service with `FileHandler::new` and assign it to `ExecutionContext.file_handler`.
The HTTP routes and Responses built-in tool use that handler. A repository adapter
can compose SQL metadata with Milvus or another vector index; a blob-store
adapter can use S3, GCS, or Azure Blob Storage. This layer provides SQL and
sqlite-vec and pgvector repositories and the local blob store. Storage provider configuration uses the existing typed file-search settings.
Repository adapters expose their shared `FileSearchStorage` through `metadata()`;
trait defaults forward metadata and blob-cleanup operations there. Adapters
implement index identity, publication, and search, and override deletion when
index cleanup needs extra coordination (as sqlite-vec does).

Repository implementations must publish an attachment only after its chunks
are searchable, keep store embedding identities and dimensions compatible, and
remove indexed chunks on deletion. When metadata and an external index cannot
share a transaction, the adapter needs a durable recovery or compensation path
for partial publication and deletion. Blob stores must create objects under
generated file IDs without replacing existing bytes, validate bounded reads,
and make deletion idempotent. The service retains a local metadata fallback for
uploads stored inline by an earlier draft.
Each external repository supplies a stable, nonempty `index_identity`; changing
it makes existing vector stores incompatible until they are reingested.
Switching blob-store providers also requires migrating the existing uploaded
objects or pointing the new provider at the same object namespace.

## Upload and ingest

```bash
curl http://localhost:8080/v1/files \
  -F purpose=assistants \
  -F file=@handbook.md

curl http://localhost:8080/v1/vector_stores \
  -H 'Content-Type: application/json' \
  -d '{"name":"handbooks"}'

curl http://localhost:8080/v1/vector_stores/vs_REPLACE/files \
  -H 'Content-Type: application/json' \
  -d '{"file_id":"file_REPLACE","attributes":{"department":"engineering"}}'
```

Use the returned IDs in later requests. A successful attachment is fully ingested;
failed or cancelled ingestion publishes no partial chunks. Creating a store with
`file_ids` ingests those files before publishing the store. Attachments preserve
the uploaded file ID, filename, attributes, and chunking strategy.

The Files API streams binary uploads up to 512 MiB to the local blob store. The
configured gateway request-body limit also applies to the full multipart request,
including its headers and boundaries. The default request-body limit is 10 MiB.
Raise `server.max_request_body_size_bytes` above the desired file size to allow
larger uploads. Ingestion into a vector store and model-facing file references
still read at most 20 MiB of uploaded bytes.
Uploads accept the OpenAI purposes `fine-tune`, `assistants`, `batch`, `user_data`, `vision`, and
`evals`. Use `vision` for images referenced from Responses input; a `vision` upload must use an
image media type (`image/gif`, `image/jpeg`, `image/jpg`, `image/png`, or `image/webp`).
Empty uploads return 400. The `GET /v1/files/{file_id}/content` route streams
`vision` uploads. Another purpose returns 400
`Not allowed to download files of purpose: <purpose>`, matching the recorded OpenAI rows.

Set `expires_after[anchor]=created_at` and `expires_after[seconds]` in the multipart
request to expire a file after 3600 to 2592000 seconds. A `batch` upload expires
after 30 days by default. Other uploads have no expiration by default. Files with
a deadline include an `expires_at` Unix timestamp. Expired uploads disappear from
file lists and lookups, vector-store membership and search. The gateway's
periodic cleanup removes their bytes through the existing durable cleanup queue.

`GET /v1/files` accepts a `limit` from 1 through 10000 and defaults to 10000.
Vector-store list limits are independent.

Attaching a file to a vector store validates its format: UTF-8 text, Markdown, CSV, JSON, source
files, and other supported text formats work in the default build. The default
chunk size is 800 tokens with a 400-token overlap. Override it with:

```json
{
  "file_id": "file-REPLACE",
  "chunking_strategy": {
    "type": "static",
    "static": {"max_chunk_size_tokens": 512, "chunk_overlap_tokens": 128}
  }
}
```

Chunk counts use `cl100k_base` tokenization in bounded UTF-8 blocks. Token boundaries
can differ slightly from tokenizing an entire document at once. Ingestion rejects
files exceeding 2,048 chunks or 16 MiB of extracted text.

PDF ingestion is an optional build feature:

```bash
cargo build -p agentic-server --features file-search-pdf
```

Use the workspace's Rust 1.98.1 or newer toolchain; the PDF parser's bounded decompression APIs are available there.
PDFs must contain extractable text; scanned PDFs require OCR before ingestion.
Encrypted PDFs and documents exceeding parsing, decompression, or extracted-text
limits are rejected. The default build can store PDFs, but returns an actionable error when a PDF is attached
for ingestion. The feature changes ingestion only: `/v1/files/{file_id}/content` still serves only `vision`
uploads, which accept image media types rather than PDFs.

## Reference uploads from Responses input

A message `input_image` can reference an uploaded image with `file_id` instead of an
inline `image_url`, and a message `input_file` can reference an uploaded text file with
`file_id` instead of inline `file_data`. When the gateway builds the model-facing request,
it reads the file from the same store and substitutes the model-facing content: the text
for an `input_file`, a base64 data URL for an `input_image`. Stored response
and conversation history keep the client's reference, so each continuation resolves it
again; deleting the file makes a later continuation fail with 404. Compaction windows and
multi-agent tree snapshots keep the same client-facing item, including the reference.

An `input_image` reference must resolve to a stored file whose filename has an accepted
image extension: `.jpeg`, `.jpg`, `.png`, `.gif`, or `.webp`; upload those files with
purpose `vision`. An `input_file` reference must resolve to a stored file whose filename
passes the text filename rules (a stored file carries no client-visible media type), and
its content must decode as UTF-8; the stored filename supplies the `File: <name>` prefix.
A part must use `file_id` or its inline field, not both. A missing file returns 404
`invalid_request_error` with `Files [<id>] were not found`; a wrong file type returns 400
`invalid_request_error`. `file_url` is never fetched.

Resolved content counts toward the same request body limit
(`server.max_request_body_size_bytes`) as inline content. Exceeding the configured limit
returns HTTP 413 with error code `body_too_large`.

## Search directly

```bash
curl http://localhost:8080/v1/vector_stores/vs_REPLACE/search \
  -H 'Content-Type: application/json' \
  -d '{
    "query":"How do we request leave?",
    "search_mode":"hybrid",
    "max_num_results":5,
    "filters":{"type":"eq","key":"department","value":"engineering"},
    "ranking_options":{"score_threshold":0.2}
  }'
```

`query` accepts a string or a list of strings. `search_mode` accepts `semantic`
(`vector` is also accepted), `keyword`, or `hybrid`. The default is hybrid when
embeddings are configured and keyword otherwise. Semantic retrieval uses cosine
similarity; keyword retrieval uses BM25; hybrid retrieval combines ranked lists.
Results include file ID, filename, attributes, score, and text content.

Filters support `eq`, `ne`, `gt`, `gte`, `lt`, `lte`, `in`, and `nin`, combined with
nested `and` and `or` filters. Comparisons use the attribute's actual string,
number, or boolean type. Result limits range from 1 to 50 and apply globally
across queries and selected stores.

## Use the Responses built-in tool

```json
{
  "model": "your-generation-model",
  "input": "What is our leave policy?",
  "tools": [{
    "type": "file_search",
    "vector_store_ids": ["vs_REPLACE"],
    "max_num_results": 5
  }],
  "tool_choice": {"type": "file_search"},
  "include": ["file_search_call.results"]
}
```

The model-facing declaration is normalized to a function and executed inside
Agentic API. Public output contains `file_search_call`; retrieved passages appear
there only when `file_search_call.results` is included; otherwise `results` is `null`.
Stored file-search items retain the passages for continuation and retrieval with
`include`. Continuation reconstructs the model-facing call and result at the item's
original position, after its reasoning. The tool works alongside client-executed
functions and supports `previous_response_id` continuation.

Missing or deleted vector stores return HTTP 404 during request preparation,
before inference or a successful streaming response begins.

When upgrading a deployment with older model-facing file-search call/output pairs
in its history, configure fresh storage first. That history is unsupported and is
not migrated or automatically reset. The schema and minimum supported migration
are unchanged; see [storage upgrade guidance](../deploying/container.md).

Answers may include `【file-id】` citation markers. Valid markers produce typed
`file_citation` annotations containing the uploaded file ID and filename. A source
is annotated only when the model cites a retrieved file. Streaming keeps text
deltas and final text identical, and includes annotations on completed content
parts, output items, and the terminal response.
The gateway emits `response.output_text.annotation.added` immediately before the
corresponding content part completion. When the upstream supplies completed content
only on the output item, the event precedes the item completion. OpenAI can emit
the annotation during text deltas. The gateway uses completed content to validate
the citation and assign its annotation index.

Citation validation applies to gateway-owned `file_search` execution. Native upstream
annotations are preserved when the gateway does not own that tool, including when a
client function happens to be named `file_search`.

## Manage stored data

| Operation | Route |
|---|---|
| Upload/list files | `POST` / `GET /v1/files` |
| Retrieve/delete file metadata | `GET` / `DELETE /v1/files/{file_id}` |
| Download original bytes | `GET /v1/files/{file_id}/content` |
| Create/list vector stores | `POST` / `GET /v1/vector_stores` |
| Retrieve/update/delete a vector store | `GET` / `POST` / `DELETE /v1/vector_stores/{store_id}` |
| Attach/list files in a store | `POST` / `GET /v1/vector_stores/{store_id}/files` |
| Retrieve/detach a store file | `GET` / `DELETE /v1/vector_stores/{store_id}/files/{file_id}` |
| Update attachment attributes | `POST /v1/vector_stores/{store_id}/files/{file_id}` |
| List the attachment’s original parsed text | `GET /v1/vector_stores/{store_id}/files/{file_id}/content` |
| Search a store | `POST /v1/vector_stores/{store_id}/search` |

Lists accept `limit`, `after`, `before`, and `order`; `GET /v1/files` additionally accepts
`purpose` to return only files uploaded for that purpose. Detaching a file preserves the
original upload. Deleting an upload removes its metadata, attachments, and chunks
from all stores, then removes its local file bytes. Deleting a vector store
preserves uploaded files.

Uploads publish complete, synced files before committing metadata. Failures and
cancellation before commit clean up the upload. Filesystem and SQL commits are
separate: a process crash, failed unlink, or uncertain database commit can leave
unreferenced files. Automatic orphan-file cleanup is not included. A missing or
damaged file referenced by metadata returns a storage error instead of a partial
download. Uploads stored inline by an earlier draft remain readable.

The routes use the gateway's configured authentication policy. Retrieval is
bounded and intended for small corpora; it returns capacity errors when limits
are exceeded.
Each store is limited to 10,000 chunks and 64 MiB of serialized chunk data
with the default exact-search provider, or 256 MiB with sqlite-vec.
These limits include embeddings; ingestion enforces them before publication.
Searching multiple stores shares the same aggregate retrieval budget.

### Store expiration and attachments

Set `expires_after` on a store with `{"anchor":"last_active_at","days":7}`.
The policy accepts 1 to 365 days. A successful attachment or search refreshes
the activity time. Store updates leave omitted fields at their previous values.
Pass `null` to clear `metadata` or the expiration policy.

Expired stores remain in vector-store reads and lists with status `expired`.
Their attachment and search routes return 404. The gateway removes expired
attachments and search data through its periodic cleanup, preserving the
underlying upload and store metadata.

List attachments with `filter=in_progress`, `completed`, `failed`, or
`cancelled`. Filtering occurs before pagination. Updating attributes replaces
the attachment’s attributes for subsequent searches. The attachment content
route returns the extracted text in one bounded page.

## PostgreSQL pgvector index

For PostgreSQL deployments, enable [pgvector 0.8.0 or later](https://github.com/pgvector/pgvector)
with a typed configuration in `config.toml`:

```toml
[file_search.pgvector]
dimensions = 768
candidate_limit = 100

[file_search.pgvector.index]
type = "hnsw"
m = 16
ef_construction = 64
ef_search = 100
```

Keep the embedding endpoint and model under `[file_search]` as above. Configure
only one of `pgvector` and `sqlite_vec_extension_path`. `PgvectorRepository`
implements `FileSearchRepository`, so Rust integrations can also inject it with
any `FileBlobStore`. The Files API, vector-store API, and Responses tool share
this adapter and their existing wire contracts.

Dimensions must be 1–2000. Embeddings must match that dimension and contain
finite float32-representable values with a nonzero, normal float32 component;
invalid embeddings fail before attachment publication. `candidate_limit` is
50–1000 per query and retrieval leg. HNSW accepts `m` 2–100,
`ef_construction` 4–1000 and at least twice `m`, and `ef_search` 1–1000.
For IVFFlat, replace the index section:

```toml
[file_search.pgvector.index]
type = "ivfflat"
lists = 100
probes = 10
```

`lists` must be 2–32768 and `probes` 1–`lists - 1`. Below `lists * 1000` vectors
of the configured dimension, the adapter uses bounded exact distance selection
in PostgreSQL. In gateway-managed mode, reaching that threshold triggers index
construction on the next semantic or hybrid search. Both index methods use
iterative scans for filtered retrieval.

Semantic candidates use cosine distance; keyword candidates use PostgreSQL's
`simple` full-text configuration. Hybrid search combines both candidate sets.
Typed attribute filters are applied in SQL before candidate limits, with binary
string ordering matching the shared Rust filter. The shared cosine/BM25/fusion
ranker then applies deduplication, score thresholds, and the global result limit.
ANN retrieval and candidate-bounded keyword scoring can differ from full-corpus
exact ranking; increasing recall settings and candidate limits can help. Selected
candidate reads are limited to 64 MiB and 10,000 rows across all query legs.
Per-store ingestion retains the SQL provider's 64 MiB and 10,000-chunk limits.

### Startup and existing data

The PostgreSQL backend schema step in `storage/schema/pgvector.rs` creates the
optional `vector` extension, the `file_search_pgvector_chunks` projection, a
full-text GIN index, and one ANN index per configured dimension. The projection
stores unit-normalized float32 vectors and full-text search documents for
pgvector stores. This is an optional backend schema step after
portable migrations; SQLite and unconfigured PostgreSQL databases do not require
the extension.
A PostgreSQL trigger writes the projection in the chunk transaction. Deleting a
chunk cascades to its projection row. Failed publication rolls both writes back.

The database role needs extension, table-alteration, and index-creation privileges;
managed services may require an administrator to install `vector` first.
Projection backfill and index construction acquire database locks and can be
expensive on populated databases. Plan an initialization window. Index changes
rebuild the selected dimension's index transactionally, so replicas sharing a
database must use identical index construction settings. Established searches do
not hold the setup advisory lock. Increasing only search-time settings does not
rebuild the index.

Initialization backfills existing chunks from pgvector stores. Exact-search
embeddings remain in their original format. Recreate and reingest stores when
switching providers or changing pgvector dimensions.
Changing HNSW/IVFFlat construction or recall settings preserves store identity.

### Supervisor-managed schema

With `AGENTIC_API_SCHEMA_READY`, the gateway verifies pgvector schema readiness
on startup. Operators create the projection and indexes after applying the
portable migrations. Use the gateway's database search path, with the schema
containing `file_search_chunks` first and the `vector` extension visible.

Install the extension as a database role with the required privileges, then run
the projection SQL from the gateway source checkout for the installed version.

```sh
psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -c 'CREATE EXTENSION IF NOT EXISTS vector'
psql "$DATABASE_URL" -v ON_ERROR_STOP=1 --single-transaction \
    -f crates/agentic-server-core/src/storage/schema/pgvector_projection.sql
```

Create the ANN index for your configured method. The examples use 768 dimensions
and the construction settings from the configuration above. Adapt the name, cast,
predicate, options, and comment to your settings. The gateway checks the index
comment against the configured method and construction options.

For HNSW, create the index before startup.

```sql
CREATE INDEX file_search_vector_768 ON file_search_pgvector_chunks
    USING hnsw ((embedding::vector(768)) vector_cosine_ops)
    WITH (m = 16, ef_construction = 64) WHERE vector_dims(embedding) = 768;
COMMENT ON INDEX file_search_vector_768 IS 'hnsw m = 16, ef_construction = 64';
```

For IVFFlat, the gateway can start with exact distance retrieval below the
training floor. Build the index when the database has at least `lists * 1000`
vectors of the configured dimension. At that point semantic and hybrid searches
require the index. The operator owns index creation and rebuilds in this mode.

```sql
CREATE INDEX file_search_vector_768 ON file_search_pgvector_chunks
    USING ivfflat ((embedding::vector(768)) vector_cosine_ops)
    WITH (lists = 100) WHERE vector_dims(embedding) = 768;
COMMENT ON INDEX file_search_vector_768 IS 'ivfflat lists = 100';
```

## Asynchronous vector store file batches

Create work with `POST /v1/vector_stores/{store_id}/file_batches` and exactly one
of `file_ids` or `files`, with one to 2,000 members. Shared attributes and
chunking settings apply to `file_ids`. When using `files`, supply each member's
options alongside its ID. Auto chunk boundaries and the contextual model
identity resolve at creation.

Retrieve a batch from `GET /v1/vector_stores/{store_id}/file_batches/{batch_id}`.
Post to its `/cancel` route to cancel outstanding members. Get its `/files`
route to list membership snapshots using `filter`, `limit`, `order`, `before`,
and `after`.

Creation records every member and pending attachment atomically. A request with
duplicate IDs, missing or expired uploads, or any existing non-completed
attachment fails without creating a batch. An existing completed attachment is
reused with its current options. New members may fail individually. The batch's
status becomes `completed` when every member finishes, and `file_counts`
reports the individual outcomes. Cancelling preserves completed and failed
members, marks unfinished members cancelled, and invalidates their work.
Membership snapshots survive detach and upload deletion. Deleting the vector
store removes its history.

The gateway runs up to four workers per instance, sharing the ingestion
capacity used by synchronous attachments. Replicas sharing the database also
need shared Files storage and matching model configuration. A worker claims a
30-second lease and renews it once per second. Restarted workers reclaim expired
leases, and a worker that loses its lease cannot publish chunks. Native SQL and
pgvector support batch ingestion. With SQLite vec, use the synchronous attachment
API.

In `[vector_stores.file_batch_params]`,
`max_concurrent_files_per_batch` limits active jobs in each batch across
instances (default 3, range 1–32). `file_batch_chunk_size` bounds each claim
scan and store expiration sweep (default 10, range 1–1000).
`cleanup_interval_seconds` controls the store expiration sweep (default 30,
range 1–604800). File and blob cleanup run every 30 seconds.
