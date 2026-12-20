# Operating TextQ

[Home](../README.md) · **English** · [한국어](operations.ko.md)

Each TextQ index is a Lance table containing the index definition, documents, revisions and derived search data. Pick a durable storage location before loading data. Keep the original documents and their change history available for recovery.

| Deployment | Storage choice | What to check |
| --- | --- | --- |
| Single Docker host | The named volume in [compose.yaml](../compose.yaml) | Reuse the Compose project name and back up the volume. |
| Native processes on one host | A shared absolute directory | All processes must see the same files and support atomic commits. |
| Replicas on different hosts | Direct `gs://` or `s3://` URI | Verify conditional writes, read and list consistency, credentials and latency. |

## Configuration

TextQ reads its configuration at startup. Apply changes by restarting the binary or recreating the container with the new environment.

| Variable | Default | Purpose |
| --- | --- | --- |
| `TEXTQ_MASTER_KEY` | Required | Single administrator key for all indexes and operations. |
| `TEXTQ_SEARCH_KEYS` | `[]` | JSON array of read-only keys, allowed indexes and optional subjects. |
| `TEXTQ_WRITE_KEYS` | `[]` | JSON array of document writer keys and their allowed indexes. |
| `TEXTQ_SEARCH_PROFILES` | Unset | Path to [per-index natural search rules and embedding settings](natural-search.md), up to 4 MiB of JSON. |
| `TEXTQ_EMBEDDING_URL` | Unset | Full embeddings endpoint. Required only for profiles with automatic embedding. Use HTTPS or loopback HTTP. |
| `TEXTQ_EMBEDDING_KEY` | Unset | Optional bearer token supplied only to the configured embedding endpoint. |
| `TEXTQ_EMBEDDING_TIMEOUT_MS` | `2000` | Timeout per provider request, 1–120000 ms. |
| `TEXTQ_URI` | `./data` for the binary, `/data` in the image | Database directory or object store URI. Relative paths use the working directory. |
| `TEXTQ_ENCRYPTION_KEY` or `TEXTQ_ENCRYPTION_KEY_FILE` | Unset | Enable encryption of LanceDB object contents with a key supplied directly or in a file. |
| `TEXTQ_REDIS_ENCRYPTION_KEY` or `TEXTQ_REDIS_ENCRYPTION_KEY_FILE` | Unset | Override the key used to derive Redis cache keys. Can be set independently of storage encryption. |
| `TEXTQ_CACHE_MEMORY_MIB` | `16` | Per-process result cache budget in MiB (0–4096). Set to `0` to disable the memory cache. |
| `TEXTQ_REDIS_URL` | Unset | Optional shared Redis or Valkey endpoint. Use `rediss://` for TLS with certificate verification or `redis://` for plaintext. |
| `TEXTQ_CACHE_TTL_SECONDS` | `60` | Entry lifetime in seconds (1–86400) from insertion into each cache. |
| `TEXTQ_REDIS_TIMEOUT_MS` | `100` | Timeout in milliseconds per Redis operation (1–10000). |
| `LANCE_LANGUAGE_MODEL_HOME` | `/opt/textq/models` in the image | Root containing `lindera/ko-dic/config.yml`. Set explicitly for native Korean full-text search. |
| `PORT` | `8080` | HTTP port on all IPv4 interfaces inside the process's network namespace. |
| `TEXTQ_PORT` | `8080` | Host port in the supplied Compose file only. |
| `RUST_LOG` | `lancedb_textq=info` | Rust tracing filter. |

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

Give `WRITER_KEY` only to a trusted ingestion service. It can replace and delete any document in `problems`, including private records, and set visibility on new versions. A writer has no search or index management access. Each writer entry accepts only `key` and `indexes`. In Rust, pass a `Vec<WriteKey>` as `writers` to `app_with_write_keys(uri, master_key, readers, writers, cache, encryption)` or `app_with_profiles(uri, master_key, readers, writers, cache, encryption, profiles)`. The other constructors configure zero scoped writers.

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

**Rust applications.** Use `EncryptionConfig::from_env()?` or `EncryptionConfig::new(storage, redis)?` with two `Option<&str>` hex values. Pass the result to `app_with_encryption(uri, master_key, keys, cache, encryption).await?`. The `app` and `app_with_cache` constructors default to plaintext storage.

### Search result cache

When hybrid retrieval calls an embedding endpoint, query vectors share the same memory budget, TTL and encrypted Redis cache. Keys separate datasets, vector definitions, input text and encoder settings. Page keys also include the natural search options and rule revision. A temporary embedding failure returns an uncached lexical page. See [natural search](natural-search.md) for rollout and privacy considerations.

TextQ checks permissions, validates the query and opens the current table snapshot before consulting the cache. This still requires a version lookup on GCS. Cache keys distinguish the database, index, snapshot, reader scope, normalized `q`, structured `query`, search fields, filters, facet settings, sort order, selected response fields, page and fuzzy setting. A change to an index, such as making a document private, advances its table version. Subsequent searches skip all results from the previous version. Old entries expire without a flush.

Each search, including each item in `/multi-search`, checks local memory (L1), then Redis (L2) if configured. A Redis hit fills L1. On a miss or Redis timeout, TextQ searches LanceDB. Successful results up to 256 KiB of JSON are eligible for caching. To disable both caches, set `TEXTQ_CACHE_MEMORY_MIB=0` and leave `TEXTQ_REDIS_URL` unset.

With L1 enabled, simultaneous searches for the same page on one server share a single lookup. The memory budget estimates serialized page sizes plus entry overhead. Allow additional memory for the search engine and in-flight responses. On a Redis error or timeout, TextQ skips Redis for one second before trying again. For `rediss://`, it starts a TLS connection in the background at startup with a two-second deadline. Requests still use `TEXTQ_REDIS_TIMEOUT_MS` while it connects.

Redis values are always encrypted. TextQ derives separate keys for hashing cache identifiers and for authenticated encryption of values. It uses the first configured secret in this order.

1. `TEXTQ_REDIS_ENCRYPTION_KEY` or its file.
2. `TEXTQ_ENCRYPTION_KEY` or its file.
3. `TEXTQ_MASTER_KEY`.

Use the same database URI, Redis endpoint and effective cache secret across replicas. Changing that secret starts a fresh cache namespace. Old entries remain until eviction or expiry. To rotate just the cache secret, change the Redis override on all replicas and restart them. Protect the connection and inject any URL containing credentials through a secret manager.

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

The supplied configuration publishes HTTP on the host's loopback address and mounts `textq-data` at `/data`. The [image](../Dockerfile) runs as UID and GID `10001`. Grant that identity access if you supply a bind mount. Keep the same Compose project name when restarting. A different project can select a new volume and make existing indexes appear missing.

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

The default build includes GCS and S3 support. For local storage only, use `cargo run --release --locked --no-default-features`. On Unix, Ctrl+C or `SIGTERM` initiates graceful shutdown. Allow time for in-flight requests to finish.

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

For Cloud Run, use the direct `gs://` URI. Files in the container's writable filesystem disappear when the instance stops, as described in the [runtime contract](https://docs.cloud.google.com/run/docs/container-contract). Allow Cloud Run to set `PORT`. For a private service, send the [Cloud Run ID token](https://docs.cloud.google.com/run/docs/authenticating/service-to-service) in `X-Serverless-Authorization` and the TextQ key in `Authorization`, each with the `Bearer ` prefix.

Local validation covered a filesystem, a GCS XML API emulator and S3-compatible RustFS. Test representative data and concurrent writes with your actual provider before switching traffic. The [benchmark guide](benchmark.md) separates local results from Cloud Run and GCS measurement procedures.

## Writing and maintaining indexes

- **Concurrent writers** share an index through Lance commits. A process serializes writes per index. Across processes, TextQ uses the declared document key to detect conflicting merges and retries eligible conflicts. Use the TextQ API for every write. The Lance key declaration alone does not enforce uniqueness.
- **Retries** must preserve the original document IDs, payloads and `_version` values. Use an increasing positive integer per ID from the source, including for deletions. An equal or older version is ignored. A newer update can restore a deleted document.
- **Initial indexing** happens after the first data commit. A peer can return HTTP 503 during this interval. If a writer stops after committing, retry the original batch or run `optimize` to finish indexing. A successful replay can report every document as `ignored`.
- **Maintenance** is explicit. Later writes are searchable before optimization. After a bulk load or when frequent changes slow queries, compact files and update indexes. The request waits for completion. Allow enough time in the client and any proxy.

For the existing `problems` index, the [API](api.md) returns `{"status":"ok"}` on successful optimization.

```sh
printf 'Authorization: Bearer %s\n' "$TEXTQ_MASTER_KEY" |
  curl -fsS -X POST -H @- "$URL/indexes/problems/optimize"
```

Deletion records a versioned tombstone. Previous table versions can still contain the document. Optimization does not purge old versions. Include historical data and backups in your retention plan. Deleting individual Lance files by age can break active tables.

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

`GET /health` returns `{"status":"ok"}` when the process responds. Check a known document with a scoped search to verify the storage path, index and permissions. Record response status, latency and retry counts in the caller or proxy.

| Symptom | Action |
| --- | --- |
| Startup fails | Check key length, key uniqueness, reader and writer JSON and `PORT`. Inspect local logs with `docker compose logs --tail 50 textq` and redact before sharing. |
| HTTP 401 or 403 | Check the bearer key, allowed index names and whether the operation requires the administrator. |
| HTTP 404 after restart | Check the URI, working directory and Compose project name before creating anything. |
| HTTP 409 on creation | Another request may have succeeded. Read the definition and verify it matches the intended schema. |
| HTTP 501 on writes | Use a backend that honors conditional creation. Check the provider's behavior with concurrent clients. |
| HTTP 503 | Inspect the message. Restore missing `ko-dic` files, complete initial indexing or reduce concurrency. Honor `Retry-After` and use bounded backoff for transient errors. |
| HTTP 500 | Inspect server logs, storage permissions and available space. Determine whether data was committed before retrying with the same versions. |
| Slow queries | Measure broad queries, large offsets and storage round trips. Exact totals require processing matching row IDs even for short pages. |

Each process admits 16 authenticated requests at once. Additional requests receive HTTP 503. A search uses one table snapshot, while later page requests can observe new commits.
