# HTTP API reference

[Home](../README.md) · **English** · [한국어](api.ko.md)

Use the [OpenAPI 3.1 specification](openapi.yaml) for machine-readable schemas. The server also checks UTF-8 byte limits and each index's allowed fields at runtime.

Run the examples from the repository root against an empty test instance. Use the [quickstart](../README.md) to start the server and set `URL`, `TEXTQ_MASTER_KEY` and `READER_KEY`. If you already loaded the sample documents, go straight to [search](#search). The delete example changes the sample data.

| Method | Path | Key | Success |
| --- | --- | --- | --- |
| GET | [`/health`](#health), [`/ready`](#health) | None | 200 |
| GET | [`/metrics`](operations.md#metrics-and-logs) | Admin | 200 |
| POST | [`/indexes`](#create-an-index) | Admin | 201 |
| GET | [`/indexes`](#list-inspect-and-drop-indexes) | Admin | 200 |
| GET | [`/indexes/{index}`](#read-the-index-definition) | Admin | 200 |
| DELETE | [`/indexes/{index}`](#list-inspect-and-drop-indexes) | Admin | 200 |
| GET | [`/indexes/{index}/stats`](#list-inspect-and-drop-indexes) | Admin | 200 |
| POST | [`/indexes/{index}/documents`](#insert-or-replace-documents) | Writer or admin | 200 |
| GET | [`/indexes/{index}/documents/{id}`](#read-a-document) | Reader or admin | 200 |
| POST | [`/indexes/{index}/search`](#search) | Reader or admin | 200 |
| POST | [`/multi-search`](#multi-search) | Reader or admin | 200 |
| DELETE | [`/indexes/{index}/documents/{id}?version={version}`](#delete-a-document) | Writer or admin | 200 |
| POST | [`/indexes/{index}/documents/delete`](#delete-a-batch) | Writer or admin | 200 |
| POST | [`/indexes/{index}/optimize`](#optimize-an-index) | Admin | 200 |
| POST | [`/indexes/{index}/prune`](#remove-old-versions) | Admin | 200 |

See also [matching and ranking](#matching-and-ranking), [filters and sorting](#filters-and-sorting) and [errors and retries](#errors-and-retries).

## Request format and access

Send UTF-8 JSON with `Content-Type: application/json` for requests with bodies. Search and multi-search bodies can use up to 1 MiB. Other bodies can use up to 8 MiB with an admin or writer key and up to 1 MiB with any other key. All byte limits below use UTF-8. Send `Authorization: Bearer <key>` on every route except `/health` and `/ready`. If a platform uses that header for its own token, send the key alone in `X-TextQ-Key` instead, which takes precedence. Use HTTPS outside a local test environment.

- The **admin key** (`TEXTQ_MASTER_KEY`) can manage every index and search all active documents, including private ones. Keep it on a trusted server.
- Each **writer key** in `TEXTQ_WRITE_KEYS` can insert, replace and delete documents in its listed indexes. It cannot search, read documents or definitions, create or drop indexes or run optimization.
- Each **reader key** in `TEXTQ_SEARCH_KEYS` has a fixed list of allowed index names and an optional `subject`. The server assigns these at startup. Clients cannot select a subject through a search request.
- The **optimization key** in `TEXTQ_OPTIMIZE_KEY` can only call [`optimize`](#optimize-an-index), on every index. This can also remove old versions.
- Without an `access` rule, a reader authorized for the index can see every active document in it. With a rule, a reader can see a document when its public field is `true` or its owner matches the reader's subject. Missing or null public fields count as private.
- Access applies to the **entire document**. A reader can omit `attributesToRetrieve` to receive all original fields, including those absent from the index definition. Remove sensitive fields before ingestion or use a separate index with its own keys. See [keys and document visibility](operations.md#keys-and-document-visibility) for configuration.

## Health

```sh
curl -fsS "$URL/health"
```

A live HTTP process returns `{"status":"ok"}`. This check does not test storage, dictionaries or index readiness.

`GET /ready` also checks that storage answers. It returns `{"status":"ready"}`, or HTTP 503 with the code `storage_unavailable`. It also returns 503 if the bucket or the data directory does not exist. The server repeats the storage check at most every five seconds, so probes add little traffic. It does not open any index.

## Create an index

```sh
printf 'Authorization: Bearer %s\n' "$TEXTQ_MASTER_KEY" |
  curl -fsS -H @- "$URL/indexes" \
    -H 'Content-Type: application/json' \
    --data-binary @examples/index.json
```

The [example definition](../examples/index.json) creates `problems` and returns `{"name":"problems"}`. The first successful creation fixes the definition. Concurrent or repeated creation returns `409` to all other callers. To change settings, create a new index, load it from your source data, then update reader scopes and switch clients.

| Property | Default | Rules |
| --- | --- | --- |
| `name` | Required | Matches `[a-z][a-z0-9_-]{0,63}`. |
| `primaryKey` | `"id"` | The field that identifies a document within this index. |
| `numberField` | `null` | An exact identifier match gets priority for queries made of ASCII digits. |
| `searchableAttributes` | Required | 1–8 entries. A field may use both search types. Each field and type pair must be unique. |
| `filterableAttributes` | `[]` | Up to 32 distinct field names. |
| `sortableAttributes` | `[]` | Up to 32 distinct field names. A name can contain `:`. The direction follows the last one. |
| `access` | `null` | An object with required `publicField` and optional `ownerField`. They must name different fields. |
| `vector` | Omitted | Immutable `{model, dimensions, fields}` for [hybrid search](natural-search.md). Only needed to store embeddings. |

Field names are literal top-level JSON keys, 1–128 bytes. They must contain a non-whitespace character and cannot contain control characters. `_version` is reserved.

Each searchable entry requires a `field` and a `type`.

| Type | Options | Example use |
| --- | --- | --- |
| `substring` | `ignoreSpaces` and `koreanInitials` both default to `false`. | Partial titles, product names, symbols and Korean initials. |
| `fulltext` | `tokenizer` defaults to `"simple"`. Use `"ko-dic"` for Korean morphological analysis. | Token matching with BM25 ranking. |

The example uses `ko-dic`. The Docker image includes the dictionary. A native installation needs it on each instance that creates or opens the index.

## Read the index definition

```sh
printf 'Authorization: Bearer %s\n' "$TEXTQ_MASTER_KEY" |
  curl -fsS -H @- "$URL/indexes/problems"
```

The response is the definition itself, including defaults. For the sample it matches [`examples/index.json`](../examples/index.json). After an ambiguous create response, compare the stored definition with the intended one before writing data.

## List, inspect and drop indexes

`GET /indexes` returns every index name in alphabetical order, such as `{"indexes":[{"name":"problems"}]}`.

```sh
printf 'Authorization: Bearer %s\n' "$TEXTQ_MASTER_KEY" |
  curl -fsS -H @- "$URL/indexes/problems/stats"
```

The statistics describe the current table version.

| Property | Meaning |
| --- | --- |
| `documents`, `tombstones` | Live documents and [recorded deletions](#delete-a-document). |
| `version` | Table version. Every committed change advances it. |
| `format` | The [index format](operations.md#index-formats), 1 or 2. |
| `ready` | Whether every search index exists. An empty index is ready. |
| `indexes` | One entry per stored search index with its `column`, `type`, `indexedRows`, `unindexedRows` and, where known, `sizeBytes`. Searches still cover unindexed rows, but more slowly. Indexes for filters appear after the first `optimize` and do not affect `ready`. An `outdated` full-text index misses words of 40 bytes or more until you run [`optimize`](#optimize-an-index). |

**`DELETE /indexes/{index}` permanently removes an index** with its documents, deletion records and history. There is no confirmation and no undo.

```sh
printf 'Authorization: Bearer %s\n' "$TEXTQ_MASTER_KEY" |
  curl -fsS -H @- -X DELETE "$URL/indexes/problems-old"
```

A successful request returns `{"status":"ok"}`. Repeating it returns HTTP 404. If you create an index with the same name afterwards, another server that still had the old one open answers one request with HTTP 503 and the code `index_replaced`. Retry that request. Stop writers before dropping an index, because a delayed event could otherwise reach its replacement. A write or optimization that is still running on another server then fails and never changes the new index. The request waits for an optimization on the same server. It fails with HTTP 503 and the code `busy` if another server optimizes the index or another request already waits. Retry it later. If a server has crashed midway, this can take five minutes.

## Insert or replace documents

```sh
printf 'Authorization: Bearer %s\n' "$TEXTQ_MASTER_KEY" |
  curl -fsS -H @- "$URL/indexes/problems/documents" \
    -H 'Content-Type: application/json' \
    --data-binary @examples/documents.json
```

The [request body](../examples/documents.json) is an object with a `documents` array of 1–1,000 objects. The first load returns `{"applied":3,"ignored":0}`. An identical replay returns `{"applied":0,"ignored":3}`. For admin requests only, the `X-TextQ-Writer` response header contains a random identifier for the server process, useful for checking where batches were handled.

| Document field | Accepted values |
| --- | --- |
| Primary key | Required string or integer. Integer `123` and string `"123"` refer to the same ID. `"0123"` is distinct. |
| `_version` | Required integer between 1 and 9,223,372,036,854,775,807 inclusive. Preserve integer precision in your client. |
| `_vector` | On vector-enabled indexes only, an optional finite, nonzero array matching the configured dimensions. TextQ stores it separately and omits it from hits. On other indexes this is an ordinary field. |
| Searchable fields | Strings. Missing or null fields contribute empty text. |
| Number and owner fields | Optional string or integer identifiers. Missing or null values produce no match. |
| Public field | Boolean. Missing or null values count as `false` when access control is enabled. |
| Filter and sort fields | See [filters and sorting](#filters-and-sorting). |
| Other fields | Any valid JSON. |

TextQ returns each document as you sent it, apart from whitespace between values and escape sequences in key names. Key order and the exact text of numbers such as `1.10` or `123456789012345678901234567890` stay intact. If a key appears twice, the last value counts.

Identifiers, including a reader's string subject, must contain a non-whitespace character, take 1–256 bytes in string form and contain no control characters. ID comparison uses the string as supplied. Integer identifiers must fit a signed or unsigned 64-bit integer. Send IDs as strings if your client could round large integers. A batch containing a malformed document or duplicate IDs is rejected before the merge. The error names the first problem by position, for example `documents[3]: missing primary key`.

### Version rules

Assign increasing versions **per ID** at the source. A higher version replaces the entire document, so include every field you want to keep. Equal or older versions are ignored. If two writers use the same version for one ID, the first committed value wins. Multiple instances can write concurrently when they share a supported storage backend.

A document merge can commit before the initial search indexes finish building. On a timeout or transient failure, resend the same documents **with their original versions**. Already committed rows count as `ignored` and the retry can finish initialization.

## Read a document

```sh
printf 'Authorization: Bearer %s\n' "$READER_KEY" |
  curl -fsS -H @- "$URL/indexes/problems/documents/p1"
```

The response is the document itself. Encode the ID as a URL path segment, so `draft/1` becomes `draft%2F1`. A reader sees the same documents as in a search. A missing, deleted or private document returns HTTP 404 with the code `document_not_found` in each case. Writer keys cannot read documents.

## Search

```sh
printf 'Authorization: Bearer %s\n' "$READER_KEY" |
  curl -fsS -H @- "$URL/indexes/problems/search" \
    -H 'Content-Type: application/json' \
    -d '{
      "q": "그래프",
      "filter": {"and": [
        {"field": "tags", "op": "in", "value": ["graph", "tree"]},
        {"field": "difficulty", "op": "gte", "value": 2}
      ]},
      "sort": ["difficulty:desc", "number:asc"],
      "offset": 0,
      "limit": 1,
      "fuzzy": false
    }'
```

Both public documents match. Sorting by difficulty puts `p2` first even though `p1` contains the query in its title.

```json
{
  "hits": [
    {
      "id": "p2", "_version": 1, "number": 102, "title": "최단 경로",
      "content": "그래프에서 두 정점 사이의 최단 경로를 구한다.",
      "tags": ["graph"], "difficulty": 3, "visible": true
    }
  ],
  "total": 2,
  "offset": 0,
  "limit": 1,
  "fuzzy": false
}
```

| Request field | Default | Meaning |
| --- | --- | --- |
| `q` | `""` | Up to 1,024 bytes before normalization and 16 whitespace-separated terms. No NUL characters. An empty query lists visible documents that pass the filter. |
| `restrictSearchableAttributes` | All search fields | Restrict which fields a simple `q` searches, including spelling fallback. |
| `query` | Omitted | A [Boolean query](#boolean-queries) with field-specific text or filter clauses. |
| `natural` | Omitted | Opt in to [natural language analysis and optional hybrid retrieval](natural-search.md) with a nonempty `q`. Accepts `minimumMatch` and `hybrid`. Incompatible with `query` and `fuzzy:true`. |
| `filter` | `null` | A structured condition over declared filter fields. |
| `facets` | `[]` | [Count values](#facets) for up to eight distinct filterable fields. |
| `maxValuesPerFacet` | `10` | Return the top 1–100 values per requested field. |
| `sort` | `[]` | Up to eight distinct sort fields, in priority order. |
| `attributesToRetrieve` | All fields | Return only the listed top-level keys. Supply 1–32 distinct, nonblank names of up to 128 UTF-8 bytes each, without control characters. |
| `offset` | `0` | Number of matches to skip, from 0 to 100,000. |
| `limit` | `20` | Page size from 1 to 100. |
| `fuzzy` | `true` for plain `q`, `false` for `query` or `natural` | Allow a spelling fallback if the initial search finds no eligible matches. |

`total` counts distinct matches after access control and filtering, before pagination. A document matching several fields appears once. An offset at or beyond `total` returns an empty `hits` array. The response's `fuzzy` flag is true only when the fallback found matches.

For example, send `{"q":"graph","attributesToRetrieve":["id","title"]}` to leave large bodies out of a results list. The same option works on each query in a multi-search. Include the primary key or `_version` explicitly if you need it. Keys are literal, so `a.b` selects a top-level key named `a.b`. Missing keys are omitted and a hit can be `{}`. Passing `null`, an empty list or duplicate names returns HTTP 400.

TextQ selects fields after checking access, ranking and pagination. The selected keys do not affect `total` or result order. Different field sets have separate cache entries. Reordering the same keys reuses the entry.

Each search ranks and retrieves documents from one table snapshot. Writes between page requests may shift results. Broad queries can be expensive because exact totals require examining all matching row IDs even for small pages.

Successful admin searches include an `X-TextQ-Cache` response header. Reader responses omit it. A `memory` or `redis` value identifies the cache that supplied the page. A `miss` means TextQ searched LanceDB, including when Redis was unavailable. A `bypass` means caching was disabled or the page was ineligible, for example because it exceeded 256 KiB. See [cache configuration](operations.md#search-result-cache).

### Matching and ranking

With `natural.hybrid`, `semantic` reports `used`, `skipped` or `unavailable`. Totals and facets cover the union of all lexical matches and at most `k` filtered neighbors. See [natural and hybrid ranking](natural-search.md) for this opt-in mode. Plain queries follow the rules below.

TextQ normalizes searchable text and queries using Unicode NFC, lowercasing, then NFC again. It trims and collapses whitespace to single spaces. [Format 2 indexes](operations.md#index-formats) also treat full-width letters, digits and symbols such as `ＡＰＩ` like their usual form `API`. Stored response fields retain their original values.

For a simple `q`, explicit sort terms take precedence. Ties use the following order, which is also the default ranking.

1. An exact `numberField` match for an all-digit query such as `102`. Leading zeros matter.
2. An entire `substring` field equal to the normalized query.
3. A `substring` field containing every whitespace-separated term in any order. The terms must occur in the same field.
4. A match using Korean spacing or initials, when enabled.
5. A `fulltext` match in descending BM25 score. One field must match every term. If several do, the highest score counts.

Remaining ties use the string form of the primary key in ascending order. An empty query also uses this order unless you supply a sort.

- `ignoreSpaces` adds a compact match when the query consists of at least four Hangul syllables plus optional whitespace. `최단경로` matches `최단 경로`. The shorter `트리` avoids crossing the space in `테스트 리포트`.
- `koreanInitials` accepts only Korean leading consonants and optional whitespace for this extra match. Both `ㄱㄹㅍ` and `ᄀᄅᄑ` match `그래프`. Word boundaries remain in the initials representation.
- Some keyboards join two consonants typed in a row. A query for `ㄳ` also finds the initials `ㄱㅅ`.
- Fuzzy fallback searches indexed terms with edit distance one. It accepts one word of 4–32 characters, either ASCII letters or Hangul syllables. It includes full-text fields and the words from substring fields. For example, `다익스티라` can match `다익스트라`. The same reader scope and filters apply. It considers at most 10,000 indexed terms per query, which only matters for very large vocabularies.

Full-text fields treat each query term in one of these ways.

- **Words** go through the field's tokenizer.
- **Terms with symbols inside**, such as `C++`, `A+B` or `node.js`, must appear unchanged in the field. `C++ search` requires both the literal `c++` and the word `search`. A query without any plain word has no BM25 score.
- **Quotes, surrounding brackets and sentence punctuation** at the ends of a term are ignored, so `"graph" search?` finds `graph search`. A term made only of punctuation is skipped, and so is a lone symbol that joins words, such as the `-` in `cats - dogs`, or `&`, `/` or `·`. If the whole query consists of such terms, TextQ searches for them as typed. Operators such as `+` and `==` count as terms with symbols.
- **Words without tokens** are skipped. `ko-dic` removes particles such as `에서` when they stand alone.
- **A query of Korean initials** is matched as literal text.

Substring fields always compare the term as typed, including its punctuation.

### Boolean queries

For a simple field restriction, send `{"q":"camera","restrictSearchableAttributes":["name"]}`. Spelling fallback also respects the selection. To combine conditions, supply `query`. This example finds articles where a title starts with “travel” or the article is tagged as a guide. It requires “northern lights” in the body and excludes drafts by title.

```json
{
  "query": {
    "and": [
      {"or": [
        {"q": "travel", "fields": ["title"], "mode": "prefix"},
        {"filter": {"field": "tags", "op": "eq", "value": "guide"}}
      ]},
      {"q": "northern lights", "fields": ["body"], "mode": "phrase"},
      {"not": {"q": "draft", "fields": ["title"]}}
    ]
  },
  "filter": {"field": "year", "op": "gte", "value": 2020},
  "facets": ["tags"],
  "attributesToRetrieve": ["id", "title"]
}
```

Each node has one form. Use a nonempty `and` or `or` array, a single child under `not`, a `filter` expression, or a nonblank `q` with optional `fields` and `mode`. A top-level `filter` applies to the entire expression. Every branch runs on the same snapshot of live documents visible to the caller. Even a query consisting solely of `not` can only select documents from this set.

| Mode | Meaning after text normalization |
| --- | --- |
| `all` (default) | Every whitespace-separated term must match. Each term can match a different selected field using its configured search type. A term that every selected full-text field would [skip](#matching-and-ranking) must occur in a selected substring field, or a full-text field must match another term of the query. `ko-dic` can split a word differently next to other words. A `ko-dic` field that matches the whole text therefore counts too. |
| `any` | At least one such term must match. Full-text fields skip the same terms as above, unless nothing else is left. |
| `phrase` | One field contains the whole text as a contiguous substring, including spaces and punctuation. |
| `prefix` | One field starts with the whole text. This tests the beginning of the field. |
| `exact` | One field equals the whole text. |

Both field selectors use 1–9 distinct names from `searchableAttributes` and `numberField`. Omit the selector to use all of them. A name selects all search types declared for that name. The number field only matches equal digit strings. Literal modes (`phrase`, `prefix`, `exact`) compare the normalized field directly, without tokenization, wildcards, compact spacing or initials. Field selection controls matching. Use `attributesToRetrieve` to shape hits and `access` to restrict document visibility. Neither field list enforces field-level permissions.

With `query`, omit top-level `q` or leave it blank. Omit `restrictSearchableAttributes` and omit `fuzzy` or set it to `false`. These rules also apply to each item in `/multi-search`. No index migration is needed to use existing searchable and filterable fields.

Explicit sorting comes first. Ties use the best positive match class from the ranking above, then more matching positive terms, higher combined full-text score and ascending primary key. Literal equality counts as an exact match. Phrase and prefix matches count as substrings. Filters and terms under an odd number of negations do not contribute to relevance.

The expression allows 8 levels including the root, 64 nodes, 1,024 UTF-8 bytes of text before normalization and 16 whitespace-separated terms in total. NUL is forbidden. Up to 16 clauses are evaluated after splitting `all` and `any` into terms. Each literal or nested filter contributes one clause. Each filter has the [filter limits](#filters-and-sorting) below. Broad expressions cost more than a simple `q`. TextQ returns HTTP 400 above one million distinct candidate rows across clauses, even if the final intersection would be small. Add a top-level filter to narrow all branches. A complement can require reading the full visible set.

### Facets

Request `{"facets":["brand","tags"],"maxValuesPerFacet":2,"limit":1}` on the [sample catalog](../examples/catalog.json) to count each value across all visible matches before pagination. Every document contributes once per distinct value, including when a tag repeats. Missing fields, nulls and empty arrays contribute nothing. Counts reflect every filter, including filters on the facet itself.

With the [complete catalog request](../examples/catalog-search.json), the response includes the following object alongside `hits` and `total`.

```json
{
  "facets": {
    "brand": [{"value": "Maple", "count": 1}, {"value": "Pine", "count": 1}],
    "tags": [{"value": "bags", "count": 2}, {"value": "cabin", "count": 1}]
  }
}
```

Buckets preserve JSON scalar types. Counts descend, with ties in ascending typed sort order. A requested field with no values returns `[]`. Omitting `facets` or sending `[]` leaves the response unchanged. Exact counts require reading the requested filter columns for every match. More than 100,000 distinct field/value pairs or 8 MiB of unique encoded labels across those fields returns HTTP 400. Narrow the search or request fewer fields. `maxValuesPerFacet` limits the returned buckets after counting.

### Filters and sorting

Use a single `{"field":"tags","op":"eq","value":"graph"}` test or nest tests under `and` and `or`. Each group requires at least one child. Wrap one test or group in `{"not": ...}` to select its complement, including rows on which a numeric comparison has no value to test. The entire expression allows eight levels including the root, 64 nodes including groups and 256 comparison values. Readers cannot override visibility through a filter.

| Operator | Query value | Matches |
| --- | --- | --- |
| `eq`, `ne` | One scalar or `null` | Equality or its complement. Equality tests array membership for a scalar. `eq` with `null` means no indexed value. |
| `exists` | Boolean | `true` requires at least one indexed value. `false` matches a missing field, `null` or an empty array. |
| `between` | `[low, high]` | A single number in the inclusive range, with `low <= high`. |
| `nin` | A nonempty array | None of the listed scalars, including when the field has no values. |
| `in` | A nonempty array | At least one of the supplied values. |
| `all` | A nonempty array | Every supplied value. |
| `gt`, `gte`, `lt`, `lte` | A number | A single number satisfying the comparison. Arrays do not participate in range comparisons. |

Scalars are booleans, numbers and strings up to 1,024 bytes. Integers must fit a signed 64-bit integer. Decimals are compared as 64-bit floating point values, and `3.0` equals `3`. An integer keeps its full precision when compared with a decimal. [Format 1 indexes](operations.md#index-formats) accept only integers. Equality preserves type and case, so `7`, `"7"` and `"Seven"` are distinct. Filter fields accept one scalar or an array of at most 256 scalars per document. Missing or null fields have no filter values.

After [optimization](#optimize-an-index), conditions that match few documents read an index instead of every document. Two bounds on the same field are fastest as `between` or side by side in one `and`. `exists` and comparisons with `null` always read every document that the rest of the filter leaves.

Sort fields accept single scalars. Use `field:asc` or `field:desc`. Ascending order places booleans before numbers, then strings in lexicographic order. Missing and null values come last in either direction.

## Multi-search

```sh
printf 'Authorization: Bearer %s\n' "$READER_KEY" |
  curl -fsS -H @- "$URL/multi-search" \
    -H 'Content-Type: application/json' \
    -d '{"queries":[
      {"index":"problems","q":"ㄱㄹㅍ"},
      {"index":"problems","q":"최단경로","offset":1}
    ]}'
```

Submit 1–10 searches. Each entry adds `index` to a regular search request. TextQ authorizes all indexes before running the searches. Up to four of them run at the same time while at least half of the [slots](#concurrency-and-timeouts) are free, except for hybrid searches that need an embedding. The response contains one result per query in input order. The second example skips its only match. If any query fails, the request returns an error without partial results. Input errors start with the position of the query, for example `queries[1]: `. A misspelled option is an error, as in a single search. Separate searches can see different snapshots.

For admin requests, `X-TextQ-Cache` lists each query's status in input order, for example `redis,memory`.

```json
{
  "results": [
    {
      "hits": [
        {
          "id": "p1", "_version": 1, "number": 101, "title": "그래프 탐색",
          "content": "그래프를 너비 우선 탐색으로 순회한다.",
          "tags": ["graph", "bfs"], "difficulty": 2, "visible": true
        }
      ],
      "total": 1, "offset": 0, "limit": 20, "fuzzy": false
    },
    {"hits": [], "total": 1, "offset": 1, "limit": 20, "fuzzy": false}
  ]
}
```

## Delete a document

```sh
printf 'Authorization: Bearer %s\n' "$TEXTQ_MASTER_KEY" |
  curl -fsS -H @- -X DELETE "$URL/indexes/problems/documents/p1?version=2"
```

Encode the ID as a URL path segment. Supply a positive signed 64-bit integer in `version`. The example returns `{"applied":1,"ignored":0}`. Repeating it returns `{"applied":0,"ignored":1}`.

A delete records a versioned tombstone even when the document has never arrived. Deleting `p1` at version 2 suppresses inserts at versions 1 and 2. A complete replacement at version 3 restores it. Earlier storage snapshots may still contain the original data.

## Delete a batch

Use this endpoint for several deletions or for IDs that a URL parser could change, such as `..` and `a/b`. Send each primary key in `id` without URL encoding. A string and an integer such as `"7"` and `7` name the same document. Use `version` for the deletion revision.

```sh
printf 'Authorization: Bearer %s\n' "$TEXTQ_MASTER_KEY" |
  curl -fsS -H @- "$URL/indexes/problems/documents/delete" \
    -H 'Content-Type: application/json' \
    -d '{"documents":[{"id":"..","version":2},{"id":"a/b","version":4}]}'
```

The server validates 1–1,000 distinct IDs and positive signed 64-bit versions before merging the batch. Invalid or duplicate entries reject the entire request. Each ID follows the [same version rules](#version-rules) as a single deletion. The first request on the sample index returns `{"applied":2,"ignored":0}`. A replay returns `{"applied":0,"ignored":2}`.

## Optimize an index

```sh
printf 'Authorization: Bearer %s\n' "$TEXTQ_MASTER_KEY" |
  curl -fsS -H @- -X POST "$URL/indexes/problems/optimize"
```

Send an empty body. A successful call returns `{"status":"ok"}`. This operation compacts files, builds indexes for filters, updates every index and rebuilds any that [`stats`](#list-inspect-and-drop-indexes) reports as `outdated`. Changes are searchable before optimization. TextQ also [runs it in the background](operations.md#optimizing-indexes) once enough changes have accumulated, so call it yourself mainly after bulk loads. A call waits for one that is already running on the same server. Only one can wait, and others get HTTP 503 with the code `busy`. Writes continue meanwhile. If other servers write so steadily that the files cannot be merged, the indexes are still updated and the call returns HTTP 503. While it runs, filters by value can briefly read every document.

To call it on a schedule, add `?minUnindexedRows=500`. It then returns `{"status":"skipped"}` without changing anything if fewer rows are waiting, the server is resting after a run on this index, or an optimization is already in progress. Use the optimization key for such calls.

Every change leaves an older table version behind, and its files keep using storage. This call preserves them. With `minUnindexedRows`, it also [removes versions](operations.md#removing-old-versions) that were replaced more than seven days ago, whatever the status, unless you set another time. That can make it take longer now and then.

## Remove old versions

```sh
printf 'Authorization: Bearer %s\n' "$TEXTQ_MASTER_KEY" |
  curl -fsS -H @- -X POST "$URL/indexes/problems/prune?olderThanHours=168"
```

Send an empty body. `olderThanHours` is required and at least 1. Every version that was current at some point in this period stays, even if it was written much earlier. The response counts what was removed, for example `{"versions":12,"bytes":48213}`. See [removing old versions](operations.md#removing-old-versions) before choosing an age.

## Errors and retries

Every TextQ error is a JSON object such as `{"error":"index already exists","code":"index_exists"}`. Use the HTTP status and `code` in programs. The `error` text is for people and can change. A proxy in front of TextQ may send its own format. To inspect a failure with `curl`, replace `-fsS` with `-sS -i`.

| Status | Code | Cause | Next step |
| --- | --- | --- | --- |
| 400 | `invalid_request` | Invalid JSON, media type, schema, query or version. | Check the payload and limits above. |
| 401 | `unauthorized` | Missing or unrecognized bearer key. | Check the header and configured key. |
| 403 | `forbidden` | The key lacks permission for this operation or index. | Check the key's role and every requested index. |
| 404 | `index_not_found`, `document_not_found`, `route_not_found` | The index, document or route is missing. | Verify the names. A reader also gets `document_not_found` for a document it may not see. |
| 405 | `method_not_allowed` | The route exists but not with this method. | Check the method. |
| 408 | `body_timeout` | The body did not arrive in time. | Send smaller batches or use a faster connection. |
| 409 | `index_exists` | The name is taken. | Inspect the definition. |
| 409 | `conflict` | Incompatible primary key or duplicate legacy IDs. | Follow the [upgrade guidance](operations.md#upgrading-older-tables). |
| 413 | `body_too_large` | The body exceeds the [limit](#request-format-and-access) for the route and key. | Split the batch. |
| 500 | `internal` | Internal search or storage failure. | Check server logs. Verify the state before replaying writes. |
| 501 | `unsafe_storage` | The storage backend failed the conditional creation check. | Use storage with atomic conditional object creation. |
| 503 | `busy` | The process has no free request slot or no room for the response, the index that you want to optimize or drop is being optimized, or the server shuts down during an optimization. | Retry with backoff or add instances. |
| 503 | `write_contention`, `index_initializing`, `index_replaced` | Another write or the first index build is in progress, or a peer recreated the index. | Retry with the same document versions. |
| 503 | `embedding_unavailable` | The embedding endpoint did not answer or was overloaded while encoding documents. Nothing was written. | Retry with the same document versions. |
| 503 | `storage_unavailable` | The readiness check could not reach storage. | Check storage and credentials. |
| 503 | `server_misconfigured` | The dictionary is missing, a search profile does not match the index, or the embedding endpoint rejects every request. Retries do not help. | Ask the operator to check the server log. |

Every 503 includes `Retry-After: 1`. Use bounded retries with backoff. Keep versions unchanged when replaying batches or deletes. If `index_initializing` persists, an administrator can retry the first batch or call `optimize`.

### Concurrency and timeouts

Each process works on up to 16 reader requests and, separately, up to 16 writer and administrator requests. Heavy search traffic therefore cannot block ingestion or management. The optimization key has 4 slots of its own. A request that finds no free slot waits for up to half a second and then gets `busy`.

Receiving a body does not take one of these slots. A process receives up to 128 reader bodies for up to 10 seconds each, 32 writer and administrator bodies for up to 60 seconds each, and 32 bodies with the optimization key for up to 10 seconds each. Requests that wait for a slot count towards these numbers. Above them the process answers `busy` at once.

Read responses without long pauses. A process keeps up to 128 MiB of unread responses for reader keys, and as much for each of the other two groups. Responses up to 64 KiB do not count. Above this limit it answers `busy`. The server closes a connection that accepts no data for 20 seconds.

A write, a deletion or an optimization continues after the client disconnects. If you did not receive the response, retry with the same versions.
