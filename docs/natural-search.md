# Natural language and hybrid search

[Home](../README.md) · **English** · [한국어](natural-search.ko.md) · [HTTP API](api.md) · [Operations](operations.md)

Use `natural: {}` with a nonempty `q` to match concepts across fields. Add a server-side profile to recognize phrases, ignore filler words and translate intent into typed filters. Add `natural.hybrid` to retrieve semantically similar documents even if they share no keywords with the query.

| What you want | What to configure | How to adopt it |
| --- | --- | --- |
| Per-index query rules | A local JSON file at `TEXTQ_SEARCH_PROFILES` | Restart with the file. Use existing indexes. |
| Your own embeddings | A `vector` index definition, document `_vector` and query `natural.hybrid.vector` | Create a new index and load vectors. No embedding server needed. |
| Automatic embeddings | A vector index, an `embedding` profile and `TEXTQ_EMBEDDING_URL` | Run a compatible encoder and load source documents. |

Plain `q` and Boolean `query` keep their existing behavior. The default server has no embedding endpoint and sends no text to a model. The example below uses fictional documents and hand-written vectors.

## Try a local example

From a checkout, save the following Compose override as `compose.guides.yaml`. The server reads the file at startup. Give UID 10001 read access to it.

```yaml
services:
  textq:
    environment:
      TEXTQ_SEARCH_PROFILES: /etc/textq/profiles.json
    volumes:
      - ./examples/natural-profiles.json:/etc/textq/profiles.json:ro
```

Use a new Compose project and a free loopback port. Run these commands in the same POSIX shell. A native server can instead use the absolute path to [the profile](../examples/natural-profiles.json) and a new `TEXTQ_URI`.

```sh
export TEXTQ_PORT=18080
export TEXTQ_MASTER_KEY="$(openssl rand -hex 32)"
export READER_KEY="$(openssl rand -hex 32)"
export TEXTQ_SEARCH_KEYS="$(printf '[{"key":"%s","indexes":["guides"]}]' "$READER_KEY")"
export URL="http://127.0.0.1:$TEXTQ_PORT"
docker compose -p textq-guides -f compose.yaml -f compose.guides.yaml up --build -d
curl -fsS --retry 10 --retry-connrefused "$URL/health"

textq_post() {
  printf 'Authorization: Bearer %s\n' "$1" |
    curl -fsS -w '\n' -H @- -H 'Content-Type: application/json' "$URL$2" --data-binary "$3"
}
textq_post "$TEXTQ_MASTER_KEY" /indexes @examples/guides.json
textq_post "$TEXTQ_MASTER_KEY" /indexes/guides/documents @examples/guide-documents.json
textq_post "$READER_KEY" /indexes/guides/search @examples/guide-search.json
```

The [index](../examples/guides.json) stores a two-dimensional vector per document. The [input](../examples/guide-documents.json) contains six guides. The [search](../examples/guide-search.json) asks for affordable hiking guides.

```json
{
  "q": "please show me affordable hiking",
  "natural": {"hybrid": {"vector": [1, 0], "k": 2, "minScore": 0.5}},
  "attributesToRetrieve": ["id", "title"]
}
```

| Rank | Hit | Why it appears |
| --- | --- | --- |
| 1 | `b` Trekking gear | A synonym and a close vector neighbor. |
| 2 | `a` Hiking by lakes | The original word matches. |
| 3 | `c` Forest paths | The nearest vector. It ties the first lexical result on fused score and follows it by ID. |
| 4 | `d` Walking in the hills | A one-way related term. |

The price filter excludes `e`, and the reader cannot see draft `f`. Neither can consume a neighbor slot. The response has `total: 4` and `semantic: "used"`. Try a lexical search with the same profile. The two matching IDs are `a` and `b`.

```sh
textq_post "$READER_KEY" /indexes/guides/search '{"q":"저렴한 등산 코스를 찾아줘","natural":{}}'
docker compose -p textq-guides -f compose.yaml -f compose.guides.yaml down
```

The named volume remains available. Use a different project name for a fresh run.

## Configure a vocabulary

The file maps index names to profiles. Keep it at or below 4 MiB. The example [profile file](../examples/natural-profiles.json) contains a complete configuration. Profiles can include either or both of `rules` and `embedding`. With no rules, each distinct whitespace term starts as its own concept.

| Key under `rules` | Example | Behavior |
| --- | --- | --- |
| `synonyms` | `[["hiking","trekking","등산"]]` | Each phrase can find any other member of its set. Use disjoint sets of 2–8 phrases. |
| `related` | `[{"from":"hiking","to":["walking"]}]` | Add 1–8 lower-priority alternatives only when that source was typed. |
| `keywords` | `["national park","C++"]` | Treat a phrase as one concept. It may also have synonyms and related terms. |
| `stopWords` | `["please show me","찾아줘"]` | Remove matched phrases from lexical scoring. |
| `filters` | `[{"phrase":"affordable","filter":{"field":"price","op":"lte","value":30}}]` | Require the existing [typed filter](api.md#filters-and-sorting) on both retrieval paths. The field must be filterable. If it is not, searches with that phrase return HTTP 503 with the code `server_misconfigured`. |

TextQ normalizes case, NFC and whitespace, then takes the longest registered phrase starting at each word. Exact entries win. The matcher also ignores quotes, brackets and sentence punctuation around a term and common Korean particles on registered terms, so `등산을` can activate `등산`. Write phrases with ordinary letters and digits rather than full-width ones. Non-dictionary terms use the index's existing matching behavior. A `ko-dic` full-text field continues to analyze Korean words in queries and documents. If one such field matches all words of the query together, every concept counts as matched. Keywords are query rules and do not modify the installed dictionary. A multi-word variant uses the normal term match in one field. Use Boolean `phrase` for a contiguous literal.

Typing two synonyms for one concept still counts as a single concept. Both typed variants receive original-term priority. Each variant expands once. An expansion cannot trigger another rule or filter. Distinct matched filters and the explicit request filter are combined with AND. A filter-only request lists eligible documents. Empty input or a query consisting solely of stop words returns HTTP 400. The profile allows 4,096 phrase entries, including related targets, with up to 256 bytes and 16 words each. The query allows 1,024 bytes, 16 input words and 32 expanded variants in total. Use `minimumMatch` to require fewer than all concepts, for example `{"q":"hiking lake forest","natural":{"minimumMatch":2}}`. Valid values run from one through the number of concepts. It affects only lexical matching. Use a filter for constraints that must apply to vector hits too.

## Choose a vector source

Create the index with `"vector":{"model":"my-model-v1","dimensions":384,"fields":["title","summary"]}`. Use a stable model version and 1–4,096 dimensions. List 1–8 distinct searchable fields in input order. If a query restricts searchable fields it must include all these fields for hybrid retrieval. Each embedding represents the complete field set.

**Client vectors.** Send a finite nonzero array of the declared size in `_vector` on each full document replacement. A query uses the same model space in `natural.hybrid.vector`. TextQ normalizes vectors and stores float32 values in the same versioned Lance row. Internal vectors stay out of document responses, even with a projection. On an index without `vector`, `_vector` remains ordinary JSON. Documents without a supplied or generated vector remain searchable by text. A replacement discards the previous vector unless a matching automatic embedding can be reused.

**Server-side encoding.** The following fragment goes inside the index profile, alongside `rules`. Use the actual model ID, dimensions and prefixes required by your encoder.

```json
{
  "embedding": {
    "model": "my-model-v1",
    "queryPrefix": "query: ",
    "documentPrefix": "passage: ",
    "maxInputBytes": 2048,
    "sendDimensions": false
  }
}
```

The profile's `model` must equal the model of the index's `vector` setting. TextQ rejects a new index that does not match. If a profile stops matching an existing index, writes and hybrid searches that need the encoder return HTTP 503 with the code `server_misconfigured`, and the server log names the index.

Set `TEXTQ_EMBEDDING_URL` to a full HTTP endpoint such as `http://127.0.0.1:8081/v1/embeddings` on the same host or network namespace. Remote endpoints require HTTPS. The URL must omit credentials, query and fragment. TextQ disables redirects and ambient proxies. Set `TEXTQ_EMBEDDING_KEY` for an optional bearer token. Configure the endpoint exactly when at least one profile enables embedding. The same operator-controlled endpoint handles all enabled profiles. Rust callers can pass `SearchProfiles::from_json` to [`AppBuilder::profiles`](operations.md#embedding-textq-in-a-rust-application).

The server sends `POST` with `{"model":"my-model-v1","input":["query: forest"]}`. Set `sendDimensions` to `true` to add `"dimensions"` for models that can shorten their vectors. It is off by default because many servers reject the parameter. Return an object with a `data` array of `{"index":0,"embedding":[...]}` items, one per input using zero-based indices. Each call has at most 16 inputs, a 4 MiB response limit and a timeout of `TEXTQ_EMBEDDING_TIMEOUT_MS` (default 2,000 ms). TextQ rejects missing, duplicate or out-of-range indices and invalid vectors.

- **Data sent.** Selected document fields, including those of private documents, are normalized and joined with newlines in field order. The document text is truncated at a UTF-8 boundary to `maxInputBytes` (1–16,384, default 2,048) before adding the prefix. Empty inputs are skipped. Queries use the normalized original text, including filter phrases. Prefixes default to empty and each can use up to 256 bytes. Only configure an endpoint trusted to process that content. Storage encryption covers Lance objects when enabled. Operators protect the separate profile file and the provider's own data.
- **Writes.** A supplied vector takes precedence. Automatic encoding skips stale revisions and reuses identical inputs within a batch and unchanged generated vectors across versions. Delete operations never invoke the endpoint. A document batch sends up to four requests at a time. It repeats a request twice after a timeout, a connection failure or HTTP 408, 429, 500, 502, 503 or 504, waiting at most five seconds if the endpoint sends `Retry-After`. If that does not help, the write returns HTTP 503 with the code `embedding_unavailable` before the batch commits. Retry with the same document versions. If the endpoint rejects one text with HTTP 400, 413 or 422 or returns an unusable vector for it, the write returns HTTP 400 and names the document. Change or remove that document. If the endpoint rejects every text, the key or the model, or returns vectors of the wrong size, the write returns HTTP 503 with the code `server_misconfigured`. Each server keeps up to 32 MiB of finished vectors per index in memory for ten minutes, so the retry only encodes what is missing. Searches send one request and fall back to text matches. Up to 8 searches of a server wait for the endpoint at a time, so a slow endpoint cannot take the slots of all searches. The others also return text matches. After three timeouts or temporary errors in a row, searches do without the endpoint for five seconds. The server log states the reason for a failure without the endpoint, key or text.
- **Caching.** Query embeddings use the existing memory and encrypted Redis caches, scoped to dataset, model, encoder settings and input. Result pages additionally depend on the exact snapshot, effective visibility, filters, profile and request. A profile restart invalidates incompatible pages. Keep all replicas on consistent profiles. Rebuild into a new index when changing the model space or source fields.

## Retrieval and ranking

`natural` works on the single search route and each item of `/multi-search`. It requires a nonempty `q`. Omit `query` and omit `fuzzy` or set it to `false`. Use `natural.hybrid` only when at least one text concept remains.

| `hybrid` option | Behavior |
| --- | --- |
| `vector` | Supply a query vector or omit it to use the configured provider. |
| `when` | `always` requests neighbors whenever at least one vector passes the access and filter checks, `noHits` only after a lexical miss. `auto` tries on a miss or at least three words, skipping all-digit queries, Korean initials, single terms with symbols and exact number or title matches. Default is `always` with an explicit vector and `auto` otherwise. |
| `k` | Retrieve 1–1,000 eligible neighbors. Default 50. |
| `minScore` | Inclusive minimum cosine similarity in [−1, 1]. Default 0.5. Tune on representative queries for the chosen model. |

1. Both paths read the same snapshot and prefilter on document access, deletions and all explicit and inferred filters. A lexical concept contributes once, using the strongest match. More matched concepts rank first, then original terms, synonyms, field match quality and BM25.
2. LanceDB performs exact cosine search over eligible vectors. This scans the vector column and costs more as the collection grows. TextQ returns HTTP 400 if either the lexical candidates before `minimumMatch` or the combined results after adding vector neighbors exceed one million distinct documents. Narrow the top-level filter for broad searches.
3. TextQ takes the union and sums `1 / (60 + rank)` for each list containing a document. Ties share a rank. Explicit sorting has precedence, then exact numbers and whole substring-field matches, then the fused score and document ID. Facets and `total` count the distinct union before pagination. The semantic portion is bounded by `k`, independently of page size.
4. Hybrid responses include `semantic`. A completed vector lookup reports `used` even with zero neighbors. A skipped lookup reports `skipped`, including when no visible vectors pass the filters. An embedding failure reports `unavailable` with uncached lexical results, and so does a search that skips an overloaded or failing [endpoint](#choose-a-vector-source). Invalid configuration, malformed vectors and database failures still return errors.
