# lancedb-textq

**English** · [한국어](README.ko.md) · [HTTP API](docs/api.md) · [OpenAPI](docs/openapi.yaml) · [Operations](docs/operations.md) · [Benchmarks](docs/benchmark.md) · [MIT](LICENSE)

TextQ is a self-hosted HTTP search server for JSON documents. It combines substring matching for titles, BM25 ranking for longer text and Korean search features such as initial consonants and spacing variations. It runs as a Rust process with embedded [LanceDB](https://github.com/lancedb/lancedb). You can use it without an embedding model or a separate database server.

For example, a reader can find **그래프 탐색** (graph traversal) by typing just **ㄱㄹㅍ**. The same request can filter by tags, sort by difficulty and exclude private drafts from both the hits and the total.

| Search task | How TextQ handles it |
| --- | --- |
| Understand a request in everyday language | Opt in to [natural and hybrid search](docs/natural-search.md). Supply per-index phrases and typed filters, then optionally combine keyword results with cosine neighbors using your own vectors or a self-hosted embedding endpoint. |
| Combine conditions and count results | Use [Boolean queries](docs/api.md#boolean-queries) to combine field-specific text and filters with `and`, `or` and `not`. Request facets such as counts by brand over all matches. |
| Match part of a name, a symbol or an ID | Substring search preserves `C++` and `A+B`. An optional number field promotes exact numeric matches. |
| Search titles and articles together | Exact and partial title matches come before body matches by default. Use `simple` tokenization or the bundled Korean `ko-dic` dictionary for full text. |
| Restrict results | Read-only keys select indexes. An optional access rule gives each reader public documents and documents they own. |
| Sync documents | Give a trusted worker a [writer key](docs/operations.md#keys-and-document-visibility) limited to the indexes it updates. It can upsert or [delete up to 1,000 documents](docs/api.md#delete-a-batch) per request. |
| Replay a change stream | Each document has a monotonically increasing version. Retries and out-of-order events cannot undo newer updates or deletions. |
| Run multiple replicas | Multiple processes can share a filesystem or write directly to compatible GCS or S3 storage with atomic conditional creation. |
| Speed up repeated searches | Each process caches results in memory by default. Set [`TEXTQ_REDIS_URL`](docs/operations.md#search-result-cache) to share results across replicas through Redis or Valkey. Each search checks the current table version and reader permissions first. |
| Operate and monitor | [List, inspect and drop indexes](docs/api.md#list-inspect-and-drop-indexes), check readiness, collect [Prometheus metrics](docs/operations.md#metrics-and-logs) and [remove old versions](docs/operations.md#removing-old-versions) to free storage. |
| Encrypt stored data | Redis results are always encrypted. For documents, search indexes and other LanceDB object contents, [enable storage encryption](docs/operations.md#encryption-at-rest) on a new, empty storage location before loading data. |

## Quickstart

Use Docker with Compose v2, Git, OpenSSL and a recent `curl` in a POSIX shell. Run the following commands in one shell with a fresh Compose project. The first build compiles TextQ and LanceDB and downloads the checksum-verified Korean dictionary. Allow time and disk space for that build.

```sh
git clone https://github.com/seo-rii/lancedb-textq.git
cd lancedb-textq
```

### 1. Start the server

Generate separate keys for administration and searching. This local reader can query the three example indexes. Keep the administrator key on the server side of your application.

```sh
export TEXTQ_MASTER_KEY="$(openssl rand -hex 32)"
export READER_KEY="$(openssl rand -hex 32)"
export TEXTQ_SEARCH_KEYS="$(printf '[{"key":"%s","indexes":["problems","articles","catalog"]}]' "$READER_KEY")"
export TEXTQ_PORT=8080
export URL="http://127.0.0.1:$TEXTQ_PORT"

docker compose up --build -d
curl -fsS -w '\n' --retry 10 --retry-delay 1 --retry-connrefused "$URL/health"
```

The health check returns `{"status":"ok"}`. Compose publishes the service on loopback. If port 8080 is in use, change `TEXTQ_PORT` before setting `URL` and starting Compose. For native Rust builds, see [running without Docker](docs/operations.md#native-binary-and-korean-dictionary).

### 2. Create an index and load three documents

The [index definition](examples/index.json) sets up a title, a full-text body, tags, sorting and visibility. The [documents](examples/documents.json) include two public problems and a private draft.

```sh
printf 'Authorization: Bearer %s\n' "$TEXTQ_MASTER_KEY" |
  curl -fsS -w '\n' -H @- -H 'Content-Type: application/json' \
    "$URL/indexes" --data-binary @examples/index.json

printf 'Authorization: Bearer %s\n' "$TEXTQ_MASTER_KEY" |
  curl -fsS -w '\n' -H @- -H 'Content-Type: application/json' \
    "$URL/indexes/problems/documents" --data-binary @examples/documents.json
```

Expect `{"name":"problems"}` and `{"applied":3,"ignored":0}`. Recreating an index returns HTTP 409. Replaying the unchanged batch returns `{"applied":0,"ignored":3}`.

### 3. Search with the reader key

```sh
printf 'Authorization: Bearer %s\n' "$READER_KEY" |
  curl -fsS -w '\n' -H @- -H 'Content-Type: application/json' \
    "$URL/indexes/problems/search" -d '{"q":"ㄱㄹㅍ","limit":10}'
```

```json
{
  "hits": [
    {
      "id": "p1", "_version": 1, "number": 101, "title": "그래프 탐색",
      "content": "그래프를 너비 우선 탐색으로 순회한다.",
      "tags": ["graph", "bfs"], "difficulty": 2, "visible": true
    }
  ],
  "total": 1, "offset": 0, "limit": 10, "fuzzy": false
}
```

The draft also contains the matching title, but this key cannot see it. Try changing `q` with the same request.

| Query | Expected public hits | Reason |
| --- | --- | --- |
| `그래프` | `p1`, `p2` | Title first, then a word in the body with a Korean particle. |
| `최단경로` | `p2` | The title contains a space in `최단 경로`. |
| `102` | `p2` | The document number matches. |
| `""` (empty string) | `p1`, `p2` | List all documents visible to this reader. |

### 4. Try English full-text search

This independent example needs only step 1. The `articles` index uses the default `simple` tokenizer. Every reader authorized for this index can see every document in it because the definition omits `access`.

```sh
printf 'Authorization: Bearer %s\n' "$TEXTQ_MASTER_KEY" |
  curl -fsS -w '\n' -H @- -H 'Content-Type: application/json' "$URL/indexes" \
    -d '{"name":"articles","searchableAttributes":[
      {"field":"title","type":"substring"},
      {"field":"body","type":"fulltext","tokenizer":"simple"}
    ]}'

printf 'Authorization: Bearer %s\n' "$TEXTQ_MASTER_KEY" |
  curl -fsS -w '\n' -H @- -H 'Content-Type: application/json' \
    "$URL/indexes/articles/documents" -d '{"documents":[
      {"id":"a","_version":1,"title":"Routing","body":"Find the shortest route on a map."},
      {"id":"b","_version":1,"title":"Transit","body":"Display every bus route."}
    ]}'

printf 'Authorization: Bearer %s\n' "$READER_KEY" |
  curl -fsS -w '\n' -H @- -H 'Content-Type: application/json' \
    "$URL/indexes/articles/search" -d '{"q":"shortest route"}'
```

Only `a` matches because both terms must occur in the text. Try `route` to get both documents, or `outi` to find the substring in `Routing`.

### 5. Search a product catalog and count matches

Use the keys from step 1 to create a [catalog](examples/catalog.json) and load [four products](examples/catalog-documents.json). The [search request](examples/catalog-search.json) matches names starting with `travel` or descriptions containing `weather proof`. It excludes refurbished items and keeps in-stock products priced from 50 to 100 inclusive.

```sh
printf 'Authorization: Bearer %s\n' "$TEXTQ_MASTER_KEY" |
  curl -fsS -w '\n' -H @- -H 'Content-Type: application/json' \
    "$URL/indexes" --data-binary @examples/catalog.json

printf 'Authorization: Bearer %s\n' "$TEXTQ_MASTER_KEY" |
  curl -fsS -w '\n' -H @- -H 'Content-Type: application/json' \
    "$URL/indexes/catalog/documents" --data-binary @examples/catalog-documents.json

printf 'Authorization: Bearer %s\n' "$READER_KEY" |
  curl -fsS -w '\n' -H @- -H 'Content-Type: application/json' \
    "$URL/indexes/catalog/search" --data-binary @examples/catalog-search.json
```

Two products match. The first page shows only `Daypack` because the request sorts by ascending price and asks for one hit. In `facets.tags`, the count for `bags` is 2 across both products. Add `"offset": 1` to see `Travel bag` on the next page.

### 6. Stop the server

```sh
docker compose down
```

The named volume persists. Restart with the same Compose project name and keys to query the existing indexes. See [storage and recovery](docs/operations.md#recovery-and-rebuilding) before changing storage locations.

## Integrating TextQ

Keep your application database as the source of truth. Send complete documents with a stable ID and a positive integer `_version` that increases per ID. Send deletions with their own higher version. If delivery fails, retry the original version. Changes are searchable after a successful write. TextQ [refreshes the indexes in the background](docs/operations.md#optimizing-indexes) as changes accumulate. Run `optimize` yourself after bulk loads.

- **Data model.** Each index is a Lance table containing its definition, original documents and search data. A definition is fixed at creation. To change it, create another index, reload the data and switch clients.
- **Access.** TextQ returns whole documents by default. Use [`attributesToRetrieve`](docs/api.md#search) to reduce response size. Anyone authorized to read a document can request all its fields. Remove sensitive fields before ingestion. Use a trusted backend for user-specific keys and TLS for remote access.
- **Scale.** A search uses one table snapshot. Exact totals require inspecting matching row IDs, so measure broad queries and object storage traffic with representative data. The [benchmark guide](docs/benchmark.md) includes a 32,000-document example and a four-server test.
- **Upgrades.** Upgrade every server before creating new indexes, then run `optimize` once on existing ones. Read [the upgrade steps](docs/operations.md#upgrading-from-an-earlier-version). Tables created without document key metadata need the [older migration procedure](docs/operations.md#upgrading-older-tables) first.

## Documentation

| Guide | What you can do |
| --- | --- |
| [HTTP API](docs/api.md) · [OpenAPI 3.1](docs/openapi.yaml) | Create and manage indexes, send versioned writes, filter, sort, paginate, use multi-search and handle errors. |
| [Operations](docs/operations.md) | Configure keys, run a native binary, choose storage, run multiple instances, monitor servers and recover data. |
| [Benchmarks](docs/benchmark.md) | Reproduce local timings, test concurrent writes and estimate storage and Cloud Run costs. |
| [Contributing](CONTRIBUTING.md) | Set up Rust, navigate the source, run tests and propose changes. |
| [Security](SECURITY.md) | Contact the maintainer privately about a security issue. |

Use [GitHub Issues](https://github.com/seo-rii/lancedb-textq/issues) for bugs and feature requests. Contributions in English and Korean are welcome.

## License and acknowledgments

TextQ source code and documentation are available under the [MIT License](LICENSE). Dependencies and dictionary data retain their own licenses.

TextQ uses [LanceDB](https://github.com/lancedb/lancedb), [Lance](https://github.com/lance-format/lance), [Apache Arrow](https://github.com/apache/arrow-rs) and [Axum](https://github.com/tokio-rs/axum). The [dictionary installer](scripts/install-ko-dic.sh) downloads [Lindera 3.0.7](https://github.com/lindera/lindera/releases/tag/v3.0.7) data built from [mecab-ko-dic](https://github.com/lindera/mecab-ko-dic). The image includes the TextQ license at `/usr/local/share/doc/lancedb-textq/LICENSE` and the dictionary's `COPYING`, `LICENSE-LINDERA` and `NOTICE` under `/opt/textq/models/lindera/ko-dic/`.
