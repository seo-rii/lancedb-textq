# Contributing to TextQ

[Home](README.md) · **English** · [한국어](CONTRIBUTING.ko.md)

A small reproducible search case is often the most useful contribution. If you have a query that returns the wrong records, an explanation of the expected ranking and a few synthetic documents are enough to get started. Issues and pull requests in English or Korean are welcome.

## Reporting a problem

Search [existing issues](https://github.com/seo-rii/lancedb-textq/issues) first. For a new report, include the following details when relevant.

- Commit or version, operating system, Docker or native binary, storage type and number of server processes.
- A minimal index definition, sample documents with versions, the request body and the actual and expected results. Use fictional documents and role names such as “reader” or “owner”.
- For a concurrency issue, give the write order, HTTP statuses, retry behavior and expected winning versions. For a performance issue, include the document count, hardware, warm-up, query distribution and whether you ran `optimize`.

Remove keys, private data, project names and storage identifiers from examples and logs. Follow the [security policy](SECURITY.md) for private reports.

## Local development

Fork the project on GitHub, replace `YOUR-USERNAME` with your handle and create a focused branch. Choose a branch name that describes your change.

```sh
git clone https://github.com/YOUR-USERNAME/lancedb-textq.git
cd lancedb-textq
git switch -c fix/search-order
```

The [toolchain file](rust-toolchain.toml) pins Rust 1.99.0. Install [rustup](https://rustup.rs/), a C/C++ toolchain, CMake, pkg-config, OpenSSL development headers and the Protocol Buffers compiler (`protoc`). The [Dockerfile](Dockerfile) lists the Debian packages. Use Python 3.10 or newer for the scripts. The initial Rust build compiles Arrow, DataFusion, Lance and LanceDB and can require substantial time and disk space. On memory-constrained machines, reduce parallelism with `CARGO_BUILD_JOBS=2`.

```sh
rustup toolchain install 1.99.0 --profile minimal --component rustfmt --component clippy
rustup show active-toolchain
cargo check --locked --all-targets
```

If another Rust version is active, check for a `RUSTUP_TOOLCHAIN` override. You can select the pinned version for one command, for example `cargo +1.99.0 check --locked --all-targets`.

For the Korean example, install the dictionary in its final location. The installer records an absolute path and verifies archive checksums. A new `LANCE_LANGUAGE_MODEL_HOME` may be needed after moving a checkout.

```sh
export TEXTQ_MASTER_KEY="$(openssl rand -hex 32)"
export TEXTQ_URI="$PWD/data"
export LANCE_LANGUAGE_MODEL_HOME="$PWD/.models"
./scripts/install-ko-dic.sh
cargo run --locked
```

This starts a development process with only an admin key. The native server listens on all IPv4 interfaces. Use a trusted network or the loopback-only [Compose quickstart](README.md#quickstart). For reader scopes, see [configuration](docs/operations.md#keys-and-document-visibility). Use a dedicated data directory and stop the process with Ctrl+C.

## Finding the right code

| Area | Entry points |
| --- | --- |
| Process, settings and routes | [main.rs](src/main.rs), [server.rs](src/server.rs), [env.rs](src/env.rs) |
| Authentication, body limits and request slots | [auth.rs](src/auth.rs), [request.rs](src/request.rs) |
| Handlers, errors and metrics | [api.rs](src/api.rs), [error.rs](src/error.rs), [metrics.rs](src/metrics.rs) |
| Index and request types | [model.rs](src/model.rs), [OpenAPI](docs/openapi.yaml) |
| Text normalization, query terms, Korean initials and dictionary checks | [text.rs](src/text.rs), [installer](scripts/install-ko-dic.sh) |
| Boolean queries, field selection and typed filters | [query.rs](src/query.rs), [filter.rs](src/filter.rs) |
| Visibility, matching, ranking and pagination | [search.rs](src/search.rs), [plan.rs](src/search/plan.rs), [scan.rs](src/search/scan.rs), [window.rs](src/search/window.rs) |
| Facet counts | [facets.rs](src/facets.rs) |
| Natural search, vectors and embeddings | [natural.rs](src/natural.rs), [hybrid.rs](src/search/hybrid.rs), [ingest.rs](src/ingest.rs), [embedding.rs](src/embedding.rs) |
| Snapshot identity, in-memory caching and Redis | [cache.rs](src/cache.rs), [cache settings](docs/operations.md#search-result-cache) |
| Key loading, storage mode and encrypted object I/O | [encryption.rs](src/encryption.rs), [objects.rs](src/encryption/objects.rs), [encryption settings](docs/operations.md#encryption-at-rest) |
| Document parsing, stored columns and index formats | [document.rs](src/document.rs), [columns.rs](src/columns.rs), [schema.rs](src/schema.rs) |
| Version checks, indexes and concurrent commits | [store.rs](src/store.rs), [group.rs](src/group.rs), [commit.rs](src/commit.rs) |
| Memory for opened search indexes | [index_cache.rs](src/index_cache.rs), [Korean dictionary](docs/operations.md#native-binary-and-korean-dictionary) |
| Memory for parts of index files | [file_cache.rs](src/file_cache.rs), [file cache](docs/operations.md#file-cache) |
| Background optimization | [maintenance.rs](src/maintenance.rs), [lease.rs](src/lease.rs), [queue.rs](src/queue.rs) |
| Benchmarks and cloud usage | [benchmark.py](scripts/benchmark.py), [cloud_usage.py](scripts/cloud_usage.py) |

One HTTP request authenticates once, before its body is read. Handlers run only after the whole body has arrived and a work slot is free. Search applies access constraints and filters before counting or ranking. A page's payloads come from the same snapshot as its matched rows. A write can commit before initial indexing finishes. Keep these behaviors in mind when changing ranking, authorization, retries or storage.

When a change alters how existing columns are encoded, add an [index format](docs/operations.md#index-formats) in `schema.rs` instead of changing the current one. Tables that are already stored must keep their meaning.

## Testing a change

[GitHub Actions](.github/workflows/ci.yml) runs the standard checks and the opt-in Korean, encryption and Redis tests for every pull request. Run the checks that cover your change and report which ones you ran. The standard checks use temporary local databases and offline Python fixtures. Cargo may fetch dependencies on first use.

```sh
cargo fmt --all --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo check --locked --no-default-features --all-targets
python3 -B -m unittest discover -s tests -p 'test_*.py'
```

| Change | Focused checks |
| --- | --- |
| Search, filters or authorization | Add a case to the [HTTP tests](tests/http.rs), [query tests](tests/http/query.rs), [text tests](tests/http/text.rs), [document tests](tests/http/documents.rs) or [filter and facet tests](tests/http/general.rs). Run `cargo test --locked --test http` and check visible hits, ordering, totals and facet counts. |
| Request limits, errors, index management or metrics | Add a case to the [operations tests](tests/http/operations.rs). |
| Merge logic or table creation | Run `cargo test --locked --test multi_writer`. Include competing updates, stale events, deletions and restarts. The process test uses loopback sockets. |
| Korean tokenization or large queries | Run the opt-in tests below. The first command needs the dictionary. The second generates 32,000 documents. |
| Storage backends | Run the [four-server emulator test](docs/benchmark.md#four-local-servers). Use disposable resources for any additional provider tests. |
| API or guides | Run the examples on a clean index, check response JSON and verify links in both languages. Keep [OpenAPI](docs/openapi.yaml) aligned with handlers and the wire format. |

```sh
export LANCE_LANGUAGE_MODEL_HOME="$PWD/.models"
./scripts/install-ko-dic.sh
cargo test --locked --test http korean -- --ignored
cargo test --locked --test http large_index_smoke -- --ignored --nocapture
```

The benchmark scripts default to printing an execution plan. Read [the measurement guide](docs/benchmark.md) before using `--execute`. Nobody needs a cloud account to run the local tests.

### Storage encryption tests

The default [HTTP tests](tests/http.rs) check search and permissions after reopening an encrypted database with a new HTTP administrator key. They also check for plaintext markers on disk, reject missing or incorrect storage keys and prevent enabling encryption in place on existing plaintext data.

For changes to multipart writes or range reads, run this optional local test. It writes 7.5 MiB of synthetic attachments, reopens the encrypted database and checks documents on both sides of a multipart boundary.

```sh
cargo test --locked --test http encrypted_large_batch_round_trips_across_multipart_boundaries -- --ignored
```

### Optional Redis tests

Point `TEXTQ_TEST_REDIS_URL` at a disposable, writable standalone Redis or Valkey. The four opt-in tests write small encrypted entries that expire within a minute. The library test checks expiration using Redis `PTTL`. The `shared_redis` filter runs three HTTP tests covering cross-instance updates, promotion to memory, shared query embeddings and reuse of the dedicated cache key across HTTP administrator key rotation. The tests never scan or flush the database. The example assumes a local test server listening on loopback.

```sh
export TEXTQ_TEST_REDIS_URL=redis://127.0.0.1:6379/0
cargo test --locked --lib redis_entries_expire_without_a_flush -- --ignored
cargo test --locked --test http shared_redis -- --ignored
```

When changing ranking, normalization, visibility or the cached response format, update the cache key version in [cache.rs](src/cache.rs) so rolling upgrades cannot reuse incompatible results.

## Submitting a pull request

1. Keep one behavior change per pull request when possible. Include a regression test that demonstrates the previous behavior. Explain compatibility and migration effects for changes to stored data.
2. Write documentation in English by default and update the matching `.ko.md` page. Keep headings linked to their own language, examples equivalent, and JSON property names unchanged.
3. Review the diff and use a short commit message such as `fix: preserve exact title order after filtering`. Include [Cargo.lock](Cargo.lock) when dependency resolution changes. Avoid committing local data, model files, environment files or test reports.
4. Open a pull request against `main`. Describe the problem, the change, how you verified it and any remaining limitations.

```sh
git diff --check
git status --short
```

Contributions use the project's [MIT License](LICENSE). Keep third-party attribution and license terms intact.
