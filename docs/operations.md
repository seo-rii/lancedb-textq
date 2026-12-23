# Operating TextQ

[Home](../README.md) · **English** · [한국어](operations.ko.md)

Each TextQ index is a Lance table containing the index definition, documents, revisions and derived search data. Pick a durable storage location before loading data. Keep the original documents and their change history available for recovery.

| Deployment | Storage choice | What to check |
| --- | --- | --- |
| Single Docker host | The named volume in [compose.yaml](../compose.yaml) | Reuse the Compose project name and back up the volume. |
| Native processes on one host | A shared absolute directory | All processes must see the same files and support atomic commits. |
| Replicas on different hosts | Direct `gs://` or `s3://` URI | Verify conditional writes, read and list consistency, credentials and latency. |

## Configuration

TextQ reads its configuration at startup. Apply changes by restarting the binary or recreating the container with the new environment. An empty value counts as unset, except for the encryption keys, where it is an error.

| Variable | Default | Purpose |
| --- | --- | --- |
| `TEXTQ_MASTER_KEY` | Required | Single administrator key for all indexes and operations. |
| `TEXTQ_SEARCH_KEYS` | `[]` | JSON array of read-only keys, allowed indexes and optional subjects. |
| `TEXTQ_WRITE_KEYS` | `[]` | JSON array of document writer keys and their allowed indexes. |
| `TEXTQ_SEARCH_PROFILES` | Unset | Path to [per-index natural search rules and embedding settings](natural-search.md), up to 4 MiB of JSON. |
| `TEXTQ_EMBEDDING_URL` | Unset | Full embeddings endpoint. Required only for profiles with automatic embedding. Use HTTPS or loopback HTTP. |
| `TEXTQ_EMBEDDING_KEY` | Unset | Optional bearer token supplied only to the configured embedding endpoint. |
| `TEXTQ_EMBEDDING_TIMEOUT_MS` | `2000` | Timeout per provider request, 1–120000 ms. Document batches can repeat a failed request twice. |
| `TEXTQ_URI` | `./data` for the binary, `/data` in the image | Database directory or object store URI. Relative paths use the working directory. |
| `TEXTQ_ENCRYPTION_KEY` or `TEXTQ_ENCRYPTION_KEY_FILE` | Unset | Enable encryption of LanceDB object contents with a key supplied directly or in a file. |
| `TEXTQ_REDIS_ENCRYPTION_KEY` or `TEXTQ_REDIS_ENCRYPTION_KEY_FILE` | Unset | Override the key used to derive Redis cache keys. Can be set independently of storage encryption. |
| `TEXTQ_CACHE_MEMORY_MIB` | `16` | Per-process result cache budget in MiB (0–4096). Set to `0` to disable the memory cache. |
| `TEXTQ_FILE_CACHE_MEMORY_MIB` | `64` | Per-process memory in MiB (0–4096) for [parts of index files](#file-cache) read from an object store. Set to `0` to disable it. |
| `TEXTQ_REDIS_URL` | Unset | Optional shared Redis or Valkey endpoint. Use `rediss://` for TLS with certificate verification or `redis://` for plaintext. |
| `TEXTQ_CACHE_TTL_SECONDS` | `60` | Entry lifetime in seconds (1–86400) from insertion into each cache. |
| `TEXTQ_REDIS_TIMEOUT_MS` | `100` | Timeout in milliseconds per Redis operation (1–10000). |
| `LANCE_LANGUAGE_MODEL_HOME` | `/opt/textq/models` in the image | Root containing `lindera/ko-dic/config.yml`. Set explicitly for native Korean full-text search. |
| `PORT` | `8080` | HTTP port on all IPv4 interfaces inside the process's network namespace. |
| `TEXTQ_PORT` | `8080` | Host port in the supplied Compose file only. |
| `TEXTQ_OPTIMIZE_AFTER_ROWS` | `500` | Optimize an index in the background once this many rows are not indexed yet. Set to `0` to disable it. See [optimization](#optimizing-indexes). |
| `TEXTQ_OPTIMIZE_KEY` | Unset | Key that can only [optimize indexes](#optimizing-indexes), for task queues and schedulers. |
| `TEXTQ_OPTIMIZE_QUEUE` | Unset | [Cloud Tasks queue](#starting-optimization-from-cloud-tasks) that starts background optimization, as `projects/<project>/locations/<location>/queues/<queue>`. |
| `TEXTQ_OPTIMIZE_URL` | Unset | Base URL of the server that the queue calls. Required with a queue. Use HTTPS or loopback HTTP. |
| `TEXTQ_OPTIMIZE_SERVICE_ACCOUNT` | Unset | Service account whose ID token the queue sends. Required if the called service is private. |
| `TEXTQ_PRUNE_AFTER_HOURS` | `168` | [Remove table versions](#removing-old-versions) in the background once they were replaced this many hours ago. Set to `0` to keep them all. |
| `TEXTQ_PRELOAD_INDEXES` | Unset | Names of the indexes to [open at startup](#opening-indexes-at-startup), separated by commas. |
| `TEXTQ_SHUTDOWN_TIMEOUT_SECONDS` | `25` | Seconds to finish requests and writes after a termination signal, at most 86,400. See [stopping a server](#stopping-a-server). |
| `RUST_LOG` | `lancedb_textq=info` | Rust tracing filter. An empty value counts as unset. See [metrics and logs](#metrics-and-logs). |

### Keys and document visibility

For an isolated local test, generate an administrator key, two readers and a writer for the [sample index](../examples/index.json). Run the commands in one shell from the repository root.

```sh
export TEXTQ_MASTER_KEY="$(openssl rand -hex 32)"
export READER_KEY="$(openssl rand -hex 32)"
export OWNER_KEY="$(openssl rand -hex 32)"
export TEXTQ_SEARCH_KEYS="$(printf \
  '[{"key":"%s","indexes":["problems"]},{"key":"%s","indexes":["problems"],"subject":"author"}]' \
  "$READER_KEY" "$OWNER_KEY")"
export WRITER_KEY="$(openssl rand -hex 32)"
export TEXTQ_WRITE_KEYS="$(printf '[{"key":"%s","indexes":["problems"]}]' "$WRITER_KEY")"
```

All keys must be distinct across roles and contain 16–512 visible ASCII characters without spaces. Each reader and writer needs at least one valid index name. With the unmodified [sample documents](../examples/documents.json), a search with an empty query returns two public documents for `READER_KEY`. The `OWNER_KEY` reader has the subject `author` and also sees the private draft, for a total of three.

Give `WRITER_KEY` only to a trusted ingestion service. It can replace and delete any document in `problems`, including private records, and set visibility on new versions. A writer has no search or index management access. Each writer entry accepts only `key` and `indexes`. In Rust, pass a `Vec<WriteKey>` to [`AppBuilder::writers`](#embedding-textq-in-a-rust-application).

`TEXTQ_OPTIMIZE_KEY` is for a task queue or scheduler that stores its key where other people can read it. It can only start an optimization of any index. That also [removes old versions](#removing-old-versions) that were replaced longer ago than `TEXTQ_PRUNE_AFTER_HOURS`. It cannot do anything else, not even read a document. In Rust, use `AppBuilder::optimize_key`.

A key's subject comes from server configuration. Anyone holding that key gets its full access. Keep administrator and user-specific keys in a trusted backend. If you omit `access` from an index definition, every reader authorized for that index can see all live documents. A reader can request the whole document by omitting `attributesToRetrieve`. Omit sensitive fields during ingestion.

For production, use your runtime's secret manager. Avoid logging environment values, expanded Compose configuration, authorization headers and document payloads. To rotate a reader or writer, add its replacement alongside it on every instance, migrate the clients, then remove the original everywhere. The server accepts one administrator key at a time. Coordinate administrator rotation with clients that use the master key.

### Encryption at rest

**Start with a dedicated empty directory or object store prefix.** Without a storage key, TextQ stores LanceDB objects in plaintext. With a key, TextQ encrypts each object body in fixed-size chunks using randomized AES-256-GCM-SIV. This covers documents, search indexes and postings, transactions and manifests. Read encrypted files through TextQ. Ordinary LanceDB clients cannot open them directly. See [encryption boundaries](../SECURITY.md#encryption-boundaries) for visible metadata and other limits.

Generate a separate 32-byte random key for each purpose with [`openssl rand -hex 32`](https://docs.openssl.org/3.5/man1/openssl-rand/) and send its output directly to your secret manager. Each key must contain exactly 64 hexadecimal characters. Prefer a mounted secret file, which may end with one LF or CRLF. TextQ rejects empty values, empty paths and setting both a key and its `_FILE` path. Unset unused variables. Keep secrets outside the repository and database. Changing an HTTP key leaves a configured storage key unchanged.

**Docker Compose.** The supplied service forwards the encryption variables you set. A `_FILE` value names a path inside the container. Mount the files using [Compose secrets](https://docs.docker.com/compose/how-tos/use-secrets/). For example, save the following override as `compose.encryption.yaml` alongside `compose.yaml`. Adjust the host paths and ensure UID `10001` can read the secrets. Omit the Redis variable and both `textq_redis` references to use the storage key for cache key derivation.

```yaml
services:
  textq:
    environment:
      TEXTQ_ENCRYPTION_KEY_FILE: /run/secrets/textq_storage
      TEXTQ_REDIS_ENCRYPTION_KEY_FILE: /run/secrets/textq_redis
    secrets: [textq_storage, textq_redis]
secrets:
  textq_storage:
    file: /etc/textq/keys/storage.hex
  textq_redis:
    file: /etc/textq/keys/redis.hex
```

Set the [HTTP keys](#keys-and-document-visibility), leave the direct encryption key variables unset and choose a fresh project name for a new volume. Reuse that project name and both files for subsequent commands.

```sh
docker compose -p textq-encrypted -f compose.yaml -f compose.encryption.yaml config --quiet
docker compose -p textq-encrypted -f compose.yaml -f compose.encryption.yaml up -d --build
```

**Startup and recovery.** Supply the same storage key to every replica. TextQ reads the root marker `.textq-storage-v1` at startup. The first encrypted startup creates it on an empty URI. Plaintext stores record their mode on the first write, so an existing unmarked plaintext database can still be opened read-only. An encrypted store with a missing or incorrect key fails to open. Keep older writers away from encrypted storage.

Back up the entire directory or prefix, including the marker. For encrypted storage, it holds the wrapped per-database key. Restore it together with the original relative paths of all objects. Keep the corresponding storage key separately for each retained backup. TextQ cannot recover a lost key.

**Space and reads.** Each 64 KiB encrypted frame holds up to 65,508 bytes of content and 28 bytes for its tag and nonce. The last frame can be shorter. Range requests fetch the frames they need, so a small read can transfer more bytes than it would on plaintext storage. Measure latency and transfer volume on representative queries.

**Migration and storage key rotation.** TextQ has no automatic migration or in-place key rotation. To change encryption settings, start another TextQ deployment at a new empty URI with the desired key. [Rebuild from the original source](#recovery-and-rebuilding), preserving versions, deletions, access rules and reader scopes. Catch up with writes, compare public and private results, verify deleted records stay hidden and test a restart before switching clients. Existing objects, historical versions and backups retain their original protection.

**Rust applications.** Use `EncryptionConfig::from_env()?` or `EncryptionConfig::new(storage, redis)?` with two `Option<&str>` hex values. Pass the result to [`AppBuilder::encryption`](#embedding-textq-in-a-rust-application). Storage is plaintext by default.

### Search result cache

When hybrid retrieval calls an embedding endpoint, query vectors share the same memory budget, TTL and encrypted Redis cache. Keys separate datasets, vector definitions, input text and encoder settings. Page keys also include the natural search options and rule revision. A temporary embedding failure returns an uncached lexical page. See [natural search](natural-search.md) for rollout and privacy considerations.

TextQ checks permissions, validates the query and opens the current table snapshot before consulting the cache. This still requires a version lookup on GCS. Cache keys distinguish the database, index, snapshot, reader scope, normalized `q`, structured `query`, search fields, filters, facet settings, sort order, selected response fields, page and fuzzy setting. A change to an index, such as making a document private, advances its table version. Subsequent searches skip all results from the previous version. Old entries expire without a flush.

Each search, including each item in `/multi-search`, checks local memory (L1), then Redis (L2) if configured. A Redis hit fills L1. On a miss or Redis timeout, TextQ searches LanceDB. Successful results up to 256 KiB of JSON are eligible for caching. To disable both caches, set `TEXTQ_CACHE_MEMORY_MIB=0` and leave `TEXTQ_REDIS_URL` unset.

With L1 enabled, simultaneous searches for the same page on one server share a single lookup. The memory budget estimates serialized page sizes plus entry overhead. Allow additional memory for the search engine and in-flight responses. On a Redis error or timeout, TextQ skips Redis for one second before trying again. It connects in the background with a separate five-second limit. A search waits for the connection no longer than `TEXTQ_REDIS_TIMEOUT_MS` and then reads LanceDB, while a slow TLS handshake can still finish for the searches after it. For `rediss://`, the first connection starts together with the server.

Redis values are always encrypted. TextQ derives separate keys for hashing cache identifiers and for authenticated encryption of values. It uses the first configured secret in this order.

1. `TEXTQ_REDIS_ENCRYPTION_KEY` or its file.
2. `TEXTQ_ENCRYPTION_KEY` or its file.
3. `TEXTQ_MASTER_KEY`.

Use the same database URI, Redis endpoint and effective cache secret across replicas. Changing that secret starts a fresh cache namespace. Old entries remain until eviction or expiry. To rotate just the cache secret, change the Redis override on all replicas and restart them. Protect the connection and inject any URL containing credentials through a secret manager.

#### File cache

The result cache helps only if somebody repeats a search on an unchanged index. For all other searches, TextQ keeps the parts of index files that it has read from GCS, S3 or another object store in memory. These files never change, so entries stay valid after a write and do not expire. Requests that need the same part at the same time share one read. Each search still looks up the latest version. Meanwhile, it already runs on the version that it knows. It starts again if the index has changed. TextQ does not use this cache for a local directory, because the operating system already caches those files.

In a local test with 10,000 documents and 30 ms per storage request, searches for one new word took 77 ms with this cache and 138 ms without it. Adjust `TEXTQ_FILE_CACHE_MEMORY_MIB` to your indexes and to the memory of the server. If the `storage` count of `textq_file_reads_total` keeps growing as fast as the `memory` count while nobody writes, a larger cache can help. With storage encryption, the cache holds decrypted data in the memory of the process.

#### Connecting Redis or Valkey

1. Choose a standalone, writable Redis or Valkey endpoint. TextQ does not support cluster mode. For an existing [Memorystore for Valkey instance](https://docs.cloud.google.com/memorystore/docs/valkey/connect-instance) with cluster mode disabled, verify that TextQ can reach the **primary endpoint** over the private network. Check free memory and the eviction policy before sharing an instance.
2. Set `TEXTQ_REDIS_URL` on one test process, for example `rediss://cache.example.org:6379/0` for a TLS endpoint. Match the scheme and port to the service. Compose passes the cache settings to TextQ and leaves Redis provisioning to you.
3. Temporarily set `TEXTQ_CACHE_MEMORY_MIB=0` on that process and restart it. Use the administrator key to run the same small search twice within the TTL. A fresh query on an unchanged index should return `x-textq-cache: miss` followed by `x-textq-cache: redis`. Restore the memory budget and restart to enable `memory` hits. Monitor latency and evictions before expanding traffic.

Only administrator searches return `x-textq-cache`. The header reports `memory`, `redis`, `miss` or `bypass` per query, separated by commas in request order. To revert to local caching, unset `TEXTQ_REDIS_URL` and restart. Leave shared Redis data intact.

For example, after the [quickstart](../README.md), set the endpoint to a hostname reachable **from the TextQ container**. Use an existing trusted TLS endpoint in place of the placeholder below.

```sh
export TEXTQ_REDIS_URL=rediss://cache.example.org:6379/0
export TEXTQ_CACHE_MEMORY_MIB=16
export TEXTQ_CACHE_TTL_SECONDS=60
docker compose up -d --build textq
```

## Running on one host

### Docker Compose

With the environment above, start the service and check the process.

```sh
export TEXTQ_PORT=8080
export URL="http://127.0.0.1:$TEXTQ_PORT"
docker compose config --quiet
docker compose up --build -d
docker compose ps
curl -fsS --retry 10 --retry-connrefused "$URL/health"
```

On a fresh database, [create the sample index](api.md#create-an-index) and [load its documents](api.md#insert-or-replace-documents) using the keys from this session. To check visibility, send the same query with each reader key and compare `total`.

```sh
(
  for key in "$READER_KEY" "$OWNER_KEY"
  do
    printf 'Authorization: Bearer %s\n' "$key" |
      curl -fsS -H @- -H 'Content-Type: application/json' \
        "$URL/indexes/problems/search" -d '{"q":""}'
    printf '\n'
  done
)
```

The supplied configuration publishes HTTP on the host's loopback address and mounts `textq-data` at `/data`. The [image](../Dockerfile) runs as UID and GID `10001`. Grant that identity access if you supply a bind mount. Its health check runs `lancedb-textq healthcheck`, which requests `/health` inside the container. `docker compose ps` shows the result. Keep the same Compose project name when restarting. A different project can select a new volume and make existing indexes appear missing.

Use `docker compose down` to stop and remove the service while keeping the named volume. **Adding `--volumes` removes the project's data volume.** See [Docker's shutdown options](https://docs.docker.com/reference/cli/docker/compose/down/). Keep `TEXTQ_MASTER_KEY` available when running Compose commands because Compose validates the configuration each time.

### Native binary and Korean dictionary

Prepare the [build prerequisites](../CONTRIBUTING.md) and set the keys first. If Compose is already running, choose a different `PORT` for the binary. The binary listens on `0.0.0.0`, so restrict inbound access on the host. Use TLS termination and request limits at a trusted proxy when offering remote access.

```sh
export TEXTQ_URI="$PWD/data"
export LANCE_LANGUAGE_MODEL_HOME="$PWD/.models"
./scripts/install-ko-dic.sh
cargo run --release --locked
```

The [installer](../scripts/install-ko-dic.sh) uses Python 3, verifies download checksums and records an absolute dictionary path. Install at the final runtime path. If the installer refuses to overwrite a directory, select a fresh model root and reinstall. Use the same dictionary on each replica. The image already includes it. Substring matching, Hangul initials and `simple` full-text search work without it.

Plan memory for the dictionary. Every full-text field with `ko-dic` loads its own copy, about 115 MiB, on each server that searches or optimizes the index. An optimization needs more copies while it runs. In a local test with 200 short documents, a server with one such field used about 300 MiB and up to 600 MiB while optimizing. With three fields it used about 560 MiB and up to 1,020 MiB. If another server drops or replaces an index, this memory becomes free with the next request for it, or within 15 minutes without one.

The default build includes GCS and S3 support. For local storage only, use `cargo run --release --locked --no-default-features --features jemalloc`.

### Opening indexes at startup

A server opens an index when the first request needs it, and reads its search indexes and the dictionary at that time. In a local test with 30 ms per storage request, the first search took about 540 ms and later ones 34 ms. Requests that arrive in the meantime wait for the same work. To move it to the startup, list the indexes that you always need:

```sh
TEXTQ_PRELOAD_INDEXES=problems,articles
```

In the same test, the first search then took 140 ms. The server accepts connections only when these indexes are open, so Cloud Run and other platforms send no requests to a new instance before that. It takes at most 30 seconds. If an index does not exist yet or storage does not answer, the server logs `cannot open index yet` and starts anyway. Every index in the list takes [memory for its dictionary](#native-binary-and-korean-dictionary) from the start.

### Stopping a server

On Ctrl+C or `SIGTERM`, TextQ stops accepting connections and finishes the requests in progress. It then waits for writes whose clients have already disconnected. After `TEXTQ_SHUTDOWN_TIMEOUT_SECONDS`, 25 by default, it exits even if some work is unfinished and logs a warning.

Give the platform more time than this setting before it kills the process. The Compose file allows 30 seconds, which is also the Kubernetes default. Cloud Run allows only 10 seconds, so set the variable to `8` there. A write that was cut off is safe to repeat with the same versions.

A [background optimization](#optimizing-indexes) ends at once. An `optimize` call can go on until about two seconds before the end and then gets HTTP 503 with the code `busy`. Neither does any harm, and another server can take over right away. The background starts over after a later write.

### Embedding TextQ in a Rust application

`AppBuilder` creates the same service as the binary. Every setting except the URI and the administrator key is optional. `AppBuilder::from_env()?` reads the variables above instead.

```rust
use std::time::Duration;
use lancedb_textq::{AppBuilder, CacheConfig, EncryptionConfig};

let app = AppBuilder::new("./data", master_key)
    .readers(readers)
    .writers(writers)
    .cache(CacheConfig::default())
    .encryption(EncryptionConfig::from_env()?)
    .build()
    .await?;
axum::serve(listener, app.router())
    .with_graceful_shutdown(shutdown)
    .await?;
// Writes outlive their connections.
app.drain(Duration::from_secs(25)).await;
```

Call `app.begin_shutdown(limit)` as soon as you want to stop. It ends background work, while `drain` alone does so only after the last connection has closed.

Pass a `MaintenanceConfig` to `AppBuilder::maintenance` to change when and how indexes are [optimized](#optimizing-indexes) and [old versions removed](#removing-old-versions). `AppBuilder::preload` takes the indexes to [open at startup](#opening-indexes-at-startup).

Three things belong to the server program, not to the router. It runs its threads with 8 MiB stacks, because long queries need deep recursion, and it closes connections that accept no data for 20 seconds. Set `thread_stack_size` on your Tokio runtime and limit stalled connections in your own server. On Linux with glibc, it also allocates memory with [jemalloc](https://crates.io/crates/tikv-jemallocator), which raised the number of searches per second by half in a local test with four CPUs. The default feature `jemalloc` adds this dependency. A build can contain only one version of jemalloc, so if your application brings another one, use TextQ with `default-features = false` and `features = ["gcs", "s3"]`.

The functions `app`, `app_with_cache`, `app_with_encryption`, `app_with_write_keys` and `app_with_profiles` remain available and return only the router.

## Object storage and serverless deployments

Use a dedicated prefix with the same URI, key configuration and dictionary across replicas. Grant the runtime identity the necessary object read, list, create and delete permissions. Supply provider credentials through the runtime. See [Lance object store configuration](https://lance.org/guide/object_store/) for provider options.

Set one storage target in the **server process**. For Google Cloud Storage, replace the example bucket name.

```sh
export TEXTQ_URI=gs://example-bucket/textq
```

For an S3-compatible endpoint, set the endpoint and region to match the service.

```sh
export TEXTQ_URI=s3://example-bucket/textq
export AWS_ENDPOINT=https://s3.example.org
export AWS_REGION=us-east-1
```

The supplied Compose service passes the TextQ authentication, encryption and cache settings from the host into the container. To use a different URI with Compose, include an override such as `compose.storage.yaml` alongside `compose.yaml` and explicitly supply any provider-specific settings and runtime credentials as well.

```yaml
services:
  textq:
    environment:
      TEXTQ_URI: "${TEXTQ_URI:?Set a storage URI}"
```

Validate the merged configuration with `docker compose -f compose.yaml -f compose.storage.yaml config --quiet`. Use the same file arguments for subsequent Compose commands. Changing the URI selects another database. Existing data stays in its original location.

### Storage requirements

The backend must provide consistent reads and listings and atomic creation of an object only if absent. Before a process first writes to GCS or S3, it creates `.textq-write-check-<UUID>` under the configured prefix, checks that a second conditional creation fails and deletes the probe. Reads skip this check. A backend that silently overwrites the probe receives no table writes from that request. This check alone cannot establish correct behavior under concurrency.

For Cloud Run, use the direct `gs://` URI. Files in the container's writable filesystem disappear when the instance stops, as described in the [runtime contract](https://docs.cloud.google.com/run/docs/container-contract). Allow Cloud Run to set `PORT`, and set [`TEXTQ_SHUTDOWN_TIMEOUT_SECONDS=8`](#stopping-a-server). For a private service, send the [Cloud Run ID token](https://docs.cloud.google.com/run/docs/authenticating/service-to-service) in `X-Serverless-Authorization` and the TextQ key in `Authorization`, each with the `Bearer ` prefix.

Set the [concurrency](https://docs.cloud.google.com/run/docs/about-concurrency) of the service with `--concurrency`. By default, Cloud Run sends an instance at least 80 requests at once, but an instance works on only [16 reader requests](api.md#concurrency-and-timeouts) at a time. The others wait for half a second and then get `busy`. Start with `--concurrency=16` for a service that mostly searches, so that Cloud Run adds instances instead.

Local validation covered a filesystem, a GCS XML API emulator and S3-compatible RustFS. Test representative data and concurrent writes with your actual provider before switching traffic. The [benchmark guide](benchmark.md) separates local results from Cloud Run and GCS measurement procedures.

## Writing and maintaining indexes

- **Concurrent writers** share an index through Lance commits. A process commits one write per index at a time. Requests that arrive meanwhile wait and then share the next commit, and each still gets its own `applied` and `ignored` counts. Across processes, TextQ uses the declared document key to detect conflicting merges and retries eligible conflicts. Use the TextQ API for every write. The Lance key declaration alone does not enforce uniqueness.
- **Retries** must preserve the original document IDs, payloads and `_version` values. Use an increasing positive integer per ID from the source, including for deletions. An equal or older version is ignored. A request with nothing newer commits nothing, so cached search results stay valid. A newer update can restore a deleted document.
- **Commits** take several storage requests each, however many documents they hold. Send documents that change together in one request of up to 1,000. In a local test with 30 ms per storage request, eight clients that each sent single documents wrote 23 documents per second. A single client that sent eight documents per request wrote 46.
- **Initial indexing** happens after the first data commit. A peer can return HTTP 503 during this interval. If a writer stops after committing, retry the original batch or run `optimize` to finish indexing. A successful replay can report every document as `ignored`. A client that disconnects does not interrupt a write.

### Optimizing indexes

Writes are searchable at once, but every search scans the rows that the indexes do not cover yet, and each small write adds files to read. In a local test with 30 ms per storage request, 1,500 one-document writes raised the first search of a new process from 1.0 to 2.7 seconds. Optimization merges these files and updates the indexes.

**TextQ does this in the background.** One minute after a write, a server checks the index. If at least `TEXTQ_OPTIMIZE_AFTER_ROWS` rows are not indexed, 500 by default, it optimizes the index. A server works on one index at a time, and only one server at a time works on an index. It claims the index with a small object, `.textq-optimize-<index>`, next to the tables. If that server crashes midway, another one can take over after five minutes. After a [normal stop](#stopping-a-server) it can do so at once. Reads and writes continue meanwhile, although they share the CPU and memory of that server. A server rests nine times as long as its last run took, so a growing index never keeps it busy all the time.

A server only checks indexes that it writes to. After a bulk load, call `optimize` yourself instead of waiting. The request waits for completion, so allow enough time in the client and any proxy. The [API](api.md#optimize-an-index) returns `{"status":"ok"}` on success.

```sh
printf 'Authorization: Bearer %s\n' "$TEXTQ_MASTER_KEY" |
  curl -fsS -X POST -H @- "$URL/indexes/problems/optimize"
```

**On Cloud Run, choose how this work gets its CPU time.** With request-based billing, the default, an instance [has CPU only while it handles a request](https://docs.cloud.google.com/run/docs/configuring/billing-settings), so background work stalls. Use one of these setups:

- Let [Cloud Tasks](#starting-optimization-from-cloud-tasks) start the work. It then runs within a request and can have a service of its own.
- Switch the service to instance-based billing with `--no-cpu-throttling`.
- Set `TEXTQ_OPTIMIZE_AFTER_ROWS=0` and call `optimize?minUnindexedRows=500` for each index every few minutes from a scheduled job. The work then runs within the request. Below the limit, or while another server is at work, the call returns `{"status":"skipped"}`. Send `TEXTQ_OPTIMIZE_KEY` in the `X-TextQ-Key` header, because Cloud Scheduler [replaces `Authorization`](https://docs.cloud.google.com/scheduler/docs/reference/rest/v1/projects.locations.jobs) when it adds an ID token.

Watch `unindexedRows` in [`stats`](api.md#list-inspect-and-drop-indexes) and the metric `textq_automatic_optimizations_total`. If the number keeps growing, look for `cannot optimize index` and `cannot queue an optimization` in the logs.

#### Starting optimization from Cloud Tasks

With a queue, a server does not wait and work on its own. After a write, it asks [Cloud Tasks](https://docs.cloud.google.com/tasks/docs/creating-http-target-tasks) to call `optimize?minUnindexedRows=500` once the current minute is over. All writes and servers share one task per index and minute. The called server optimizes the index if enough rows are waiting. After a run, or if it has to wait for another one, it queues one more check for the writes that came in meanwhile.

Create the queue with one call at a time and few retries:

```sh
gcloud tasks queues create textq-optimize --location="$REGION" \
  --max-concurrent-dispatches=1 --max-attempts=5
```

Then set these variables on every TextQ service that uses the database, along with the same `TEXTQ_OPTIMIZE_KEY`:

```sh
TEXTQ_OPTIMIZE_QUEUE="projects/$PROJECT/locations/$REGION/queues/textq-optimize"
TEXTQ_OPTIMIZE_URL="https://textq-optimizer-example.run.app"
TEXTQ_OPTIMIZE_SERVICE_ACCOUNT="textq-tasks@$PROJECT.iam.gserviceaccount.com"
```

- **The called service** can be the same one, or a second one with the same image, storage and settings, which keeps the CPU and memory use of optimization away from searches and writes. Give it `--timeout=1800`, because Cloud Run otherwise ends requests [after 5 minutes](https://docs.cloud.google.com/run/docs/configuring/request-timeout). One instance is enough: `--max-instances=1`.
- **Permissions:** the service account that TextQ runs as needs `roles/cloudtasks.enqueuer` on the queue and `roles/iam.serviceAccountUser` on the account that signs the ID token. That account needs `roles/run.invoker` on the called service. Use the `run.app` address in `TEXTQ_OPTIMIZE_URL`, because it is also the audience of the token.
- **The key is stored in the task.** Everyone who can create tasks in the queue can also [read their headers](https://docs.cloud.google.com/tasks/docs/access-control). TextQ therefore never puts the administrator key there and refuses to start without `TEXTQ_OPTIMIZE_KEY`.
- **A write waits for the queue** at most once per minute, index and server, and for no longer than three seconds. If the queue does not answer, the write still succeeds. The next write after that minute asks again.

TextQ gets its access token from the metadata server, so this works only on Google Cloud. Elsewhere, have your own queue consumer send the same call with the header `X-TextQ-Key`. Repeated and concurrent calls are harmless.

### Removing old versions

Every committed change adds a table version. Older versions keep replaced and deleted documents and the files of replaced search indexes. In a local test with 10,000 documents, twelve optimizations with 500 changed documents each raised the storage from 15 to 138 MiB.

**TextQ removes versions in the background once they were replaced seven days ago.** Change this with `TEXTQ_PRUNE_AFTER_HOURS`. A shorter time saves storage if an index changes all day. `0` keeps every version. A removed version cannot be restored, so choose a time longer than your slowest search and longer than the time you may want to go back.

This belongs to [background optimization](#optimizing-indexes) and runs even if few rows wait for the search indexes. A server that has written to an index looks for old versions after a write and, while it runs, every few minutes. With a queue or a scheduled job, `optimize?minUnindexedRows=500` does it. Removal starts once some versions have been due for another seventh of the time, one day by default, and only one server at a time removes them. Look for `removed old versions` and `cannot remove old versions` in the logs.

To remove versions yourself, for example before the first automatic run or with `TEXTQ_OPTIMIZE_AFTER_ROWS=0` and no scheduled job:

```sh
printf 'Authorization: Bearer %s\n' "$TEXTQ_MASTER_KEY" |
  curl -fsS -X POST -H @- "$URL/indexes/problems/prune?olderThanHours=168"
```

This removes every version that had already been replaced seven days ago and reports the number of versions and bytes. A version that was current at any time since then stays, so a search that started before the last write can finish. Removal reads the metadata of every version, so the first run on an index with thousands of them can take a while. It does not hold up writes. Files that belong to no version stay for at least seven days, since another server could still be committing them.

Deletion records a versioned tombstone, which optimization keeps. A deleted document no longer appears in any result, but **its content can remain in storage even after optimization and the removal of old versions**. Lance only marks the row as deleted and rewrites a large data file once a tenth of its rows are gone. To be certain that the content is gone, [rebuild the index](#recovery-and-rebuilding) from the source and drop the old one. Include backups in your retention plan. Deleting individual Lance files yourself can break active tables.

### Index formats

An index keeps the format in which it was created. [`GET /indexes/{index}/stats`](api.md#list-inspect-and-drop-indexes) reports it as `format`.

| Format | Filters and sorting | Full-width letters and digits |
| --- | --- | --- |
| 1, all indexes from earlier versions | Integers only | Match only full-width queries |
| 2, all new indexes | Integers and decimals | Match their usual form, such as `ＡＰＩ` and `API` |

Format 1 indexes remain fully readable and writable, also by servers of the previous version. To move one to format 2, [rebuild it](#recovery-and-rebuilding). **Upgrade every server before you create an index.** Earlier versions do not know format 2 and must not use such an index.

### Upgrading from an earlier version

1. Replace all servers. Old and new servers can share existing indexes during the rollout. They keep separate result caches.
2. Run `optimize` once on each existing index. This builds the indexes that speed up filters. It also rebuilds full-text indexes, because earlier versions left out words of 40 bytes or more, about 14 Hangul syllables. Until then `stats` reports them as `outdated`. Do not run `optimize` on servers of an earlier version afterwards. They return the same results but update the filter indexes far more slowly.
3. Check clients that parse error text. Every error now has a `code`, an oversized body returns HTTP 413 instead of 400, and search bodies are limited to 1 MiB.
4. Check multi-search requests. Unknown options, which earlier versions ignored, are now rejected.

### Upgrading older tables

1. Stop all older writers and wait for pending writes to finish. Preserve a consistent backup before upgrading.
2. Start the new version. The first document mutation, or `optimize` on a nonempty index, checks for the internal document key. If missing, TextQ scans IDs, including tombstones, and declares the key after checking uniqueness. Allow temporary memory proportional to the ID set.
3. If TextQ reports duplicate IDs or an incompatible key with HTTP 409, keep the original table intact and rebuild from the source. Verify sample searches and versioned updates before resuming traffic.

### Recovery and rebuilding

An index definition is fixed at creation. For schema, tokenizer or visibility changes, create a new index name and plan the switch in your application.

1. Save the original definition with `GET /indexes/{index}`. Pause writes or record a consistent source snapshot and its change-stream position.
2. Load the new index in batches of up to 1,000 documents and 8 MiB per request. Preserve versions and replay deletions so delayed events cannot recreate removed documents.
3. Catch up on changes and run `optimize`. Compare counts and representative searches as both administrator and scoped readers. Test private and deleted records explicitly.
4. Update reader and writer scopes on every replica and switch reads and writes together. Keep the old index until rollback is no longer needed. Replay intervening changes before switching back.

For a storage-level backup, pause all writers and maintenance, then snapshot the full database directory or prefix. Restore into a separate location and verify it before changing `TEXTQ_URI`. Keep keys and model configuration available separately.

## Health and troubleshooting

`GET /health` returns `{"status":"ok"}` when the process responds. Use it for liveness checks. `GET /ready` returns HTTP 503 while storage does not answer or the bucket or data directory is missing. Use it to decide whether an instance should receive traffic, but do not restart servers because of it. Neither needs a key. To verify an index and its permissions, search for a known document with a scoped key.

### Metrics and logs

`GET /metrics` returns the counters of one process in the Prometheus text format. It requires the administrator key. Collect it from every instance.

| Metric | Meaning |
| --- | --- |
| `textq_request_duration_seconds` | Histogram by `method`, `route` and `status`. Its `_count` series gives the number of requests. |
| `textq_result_pages_total` | Result pages by `cache` outcome, `memory`, `redis`, `miss` or `bypass`. |
| `textq_file_reads_total` | Reads of index files in an object store by `source`, `memory` for the [file cache](#file-cache) or `storage`. |
| `textq_automatic_optimizations_total` | Background [optimizations](#optimizing-indexes) by `outcome`, `ok` or `failed`. |
| `textq_automatic_prunes_total` | Background [removals of old versions](#removing-old-versions) by `outcome`, `ok` or `failed`. |
| `textq_optimization_tasks_total` | Requests to [Cloud Tasks](#starting-optimization-from-cloud-tasks) by `outcome`, `ok` or `failed`. |
| `textq_active_requests` | Requests in progress by `lane`: `reader`, `trusted` for writer and administrator keys, or `optimizer`. Each query of a multi-search that runs counts separately. Each lane has its own [slots](api.md#concurrency-and-timeouts). |

Metrics and access logs contain route templates such as `/indexes/{index}/search`. They never contain index names, document IDs, queries or keys. A request whose client disconnects before the response counts with status `499`. The server still finishes its writes. TextQ logs requests that end with a status of 500 or higher as warnings. To log every request, set `RUST_LOG=lancedb_textq=debug`.

| Symptom | Action |
| --- | --- |
| Startup fails | Check key length, key uniqueness, reader and writer JSON and `PORT`. Inspect local logs with `docker compose logs --tail 50 textq` and redact before sharing. |
| HTTP 401 or 403 | Check the bearer key, allowed index names and whether the operation requires the administrator. |
| `cannot queue an optimization` in the log | `access token` means that the metadata server did not supply one. `Cloud Tasks: HTTP 403` means a missing role, and `HTTP 404` a wrong queue name. |
| HTTP 404 after restart | Check the URI, working directory and Compose project name before creating anything. |
| HTTP 409 on creation | Another request may have succeeded. Read the definition and verify it matches the intended schema. |
| HTTP 501 on writes | Use a backend that honors conditional creation. Check the provider's behavior with concurrent clients. |
| HTTP 503 | Inspect the [`code`](api.md#errors-and-retries). For `server_misconfigured`, check the server log for missing `ko-dic` files, a search profile that does not match its index or an embedding endpoint that rejects requests. For other codes, complete initial indexing or reduce concurrency. Honor `Retry-After` and use bounded backoff for transient errors. |
| HTTP 500 | Inspect server logs, storage permissions and available space. Determine whether data was committed before retrying with the same versions. |
| Storage keeps growing | Every change keeps the previous version for seven days by default. [Remove old versions](#removing-old-versions) sooner. |
| A decimal is rejected | The index uses [format 1](#index-formats). |
| Slow queries | Measure broad queries, large offsets and storage round trips. Exact totals require processing matching row IDs even for short pages. |

Each process works on 16 reader requests and 16 writer or administrator requests at once. Additional requests wait for half a second and then receive HTTP 503. A search uses one table snapshot, while later page requests can observe new commits.
