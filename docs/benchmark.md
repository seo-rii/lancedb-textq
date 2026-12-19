# Benchmarking TextQ

[Home](../README.md) · **English** · [한국어](benchmark.ko.md)

Choose the test that answers your question.

| Question | Test | Requirements |
| --- | --- | --- |
| How fast is search on my hardware? | [Local volume](#local-volume) | One running TextQ server |
| Do concurrent writers agree? How often do they access storage? | [Four local servers](#four-local-servers) | Docker with Compose |
| What would this workload cost in my region? | [Cloud Run and GCS](#cloud-run-and-gcs) | A dedicated service, bucket and Google Cloud CLI |

Run the commands from the repository root. [`benchmark.py`](../scripts/benchmark.py) sends HTTP requests and [`cloud_usage.py`](../scripts/cloud_usage.py) reads Cloud Monitoring counters for a run. Both use the Python 3.10+ standard library. **Without `--execute`, both scripts print a JSON plan without making network requests or fetching credentials.** Provisioning and deleting cloud resources is up to you.

## Comparing cache settings

We disabled the [search result cache](operations.md#search-result-cache) for the local timing example and the four-server cost estimates. To reproduce that setup, set `TEXTQ_CACHE_MEMORY_MIB=0` and leave `TEXTQ_REDIS_URL` unset **on every TextQ server** before startup. The four-server test fixture already defaults to this configuration. The standard Compose service enables the memory cache by default.

Repeat `--search-only` against the same index with memory alone, then with a shared Redis or Valkey endpoint. Restart the servers after changing settings. To isolate Redis hits, keep the URL and set `TEXTQ_CACHE_MEMORY_MIB=0`. Compare `cacheStatuses` with `warmMs` and storage operations. These six queries repeat frequently. Estimate production hit rates separately with realistic reader scopes, queries and writes. Cache hits still check the latest table version, and `cloud_usage.py` excludes Redis charges.

## Local volume

Start a disposable server with [Docker Compose](../README.md). Export its `TEXTQ_MASTER_KEY` in the shell where you run the client. Use a trusted HTTPS origin or HTTP on loopback. Each load creates a persistent, randomly named `bench_` index. If the name already exists, the client stops before sending documents. Use a dedicated test volume or bucket.

```sh
umask 077
REPORTS=$(mktemp -d "${TMPDIR:-/tmp}/textq.XXXXXXXX")
printf 'Reports in %s\n' "$REPORTS"
python3 scripts/benchmark.py --url http://127.0.0.1:8080
python3 scripts/benchmark.py --url http://127.0.0.1:8080 \
  --documents 32000 --writers 4 --iterations 21 --execute > "${REPORTS:?}/local.json" &&
  cat "$REPORTS/local.json"
```

Once `status` is `ok`, use the index from the executed report to measure reads in isolation. Keep the same document count. `--search-only` accepts generated index names of the form `bench_` followed by 24 lowercase hexadecimal digits and sends only health and search requests.

```sh
INDEX=$(python3 -c 'import json,sys; print(json.load(sys.stdin)["index"])' < "$REPORTS/local.json")
python3 scripts/benchmark.py --url http://127.0.0.1:8080 \
  --search-only "$INDEX" --documents 32000 --iterations 100 --execute
```

### Example results

We limited one release container to 2 CPUs and 4 GiB of memory and used a local Docker volume. Four concurrent writers ingested 32,000 synthetic documents in **3.49 s**, including the write checks. Optimization took another **1.71 s**.

| Query | Matches | Median | p95 |
| --- | ---: | ---: | ---: |
| `트리` | 8,000 | 21.62 ms | 29.22 ms |
| `ㄱㄹㅍ` | 8,000 | 28.72 ms | 37.04 ms |
| `최단경로` | 4,000 | 23.20 ms | 30.27 ms |
| `C++` | 4,000 | 20.79 ms | 30.27 ms |
| `shortest route` | 10,667 | 24.33 ms | 31.54 ms |
| `27128` | 1 | 12.42 ms | 18.91 ms |

One client sent 100 sequential searches per query after warm-up, averaging **44.39 searches per second** over 600 measured requests. These times include same-host HTTP round trips. Host load and document distribution affect the results. Cloud Run startup and GCS access are outside this test.

## What the client checks

1. Each writer submits one shared ID at a different version and one distinct document. The client verifies that the highest version wins, then deletes the shared ID and replays a stale update. The ID must stay deleted.
2. The client loads the remaining documents in batches of up to 1,000 and calls `optimize`. The default load is 32,000 documents with 4 writers. `--documents` accepts 8 to 100,000 and `--writers` accepts 2 to 16, up to the document count.
3. An empty query checks the total. Six searches cover Korean substrings, initial consonants, spacing, punctuation, English BM25 and a number. Each query requests up to 20 hits with fuzzy matching disabled. The client checks exact totals, page sizes and distinct IDs. Body text uses `simple` tokenization. Benchmark Korean morphological search separately with your corpus and dictionary.

`--iterations` sets the measured repetitions per query from 1 to 100. `searchRequests` counts the empty query, one warm-up per query and all measured searches. The default 21 iterations produce `1 + 6 × (1 + 21) = 133` searches. With 100 iterations the count is 607. A read-only run adds one health request. The checks during ingestion are separate.

| Report field | Meaning |
| --- | --- |
| `probeWriterProcesses` | Distinct processes that answered the simultaneous first writes. `--require-multiple-instances` requires at least two. |
| `firstHealthMs` | Round trip to the first health check. An instance may already be warm. |
| `firstSearchMs` | Time for the empty query that begins the search phase. |
| `bulkDocumentsPerSecond` | Ingestion rate after the concurrency and deletion checks. |
| `ingestIncludingProbeMs`, `optimizeMs` | Ingestion including the checks, then optimization, timed separately. |
| `warmMs`, `warmReadsPerSecond` | Per-query median and p95, plus sequential throughput. Each request uses a new connection, so latency includes network time and TLS for HTTPS. |
| `requests`, `statuses` | Total requests and status counts across all phases, including the health check. |
| `cacheStatuses` | Counts by `x-textq-cache` value across all search responses, including ingestion checks and warm-ups. Missing headers count as `unknown`. |

## Four local servers

The [Compose test](../tests/gcs.compose.yaml) starts four TextQ servers, a GCS emulator and a [measurement client](../tests/gcs_cluster.py). No Google Cloud account is required. Pulling images and building TextQ require internet access the first time. The running containers share an isolated network namespace with no published ports.

```sh
(
  set -eu
  project="textq-check-$$"
  export TEXTQ_TEST_IMAGE="lancedb-textq:local"
  docker build -t "$TEXTQ_TEST_IMAGE" .
  cluster_test() {
    docker compose -p "$project" -f tests/gcs.compose.yaml "$@"
  }
  trap 'cluster_test down --volumes' EXIT
  cluster_test up --no-build --abort-on-container-exit --exit-code-from probe
)
```

The first batches must reach four distinct processes. After ingestion and optimization, the client cycles through the servers for a `readOnly` run. A passing run ends with `All four instances agree on the document count.` The shell removes the test containers and volumes on exit.

A local proxy counts XML API requests by class in `emulator.classA` and `emulator.classB`. `emulator.responseBodyBytes` counts bytes sent from storage to TextQ. The proxy adds latency, so measure actual cloud performance separately.

### Worked example for storage operations

These three runs used four release containers and the same synthetic dataset. Only the `readOnly` phase contributes to the table. For a single-region Standard bucket with a flat namespace, the example [GCS rates](https://cloud.google.com/storage/pricing) are USD 0.005 per 1,000 Class A operations and USD 0.0004 per 1,000 Class B operations. Object listings count as Class A. Object reads, including range reads, count as Class B.

| Run | Searches | Class A | Class B | Estimated GCS operation cost per million searches |
| ---: | ---: | ---: | ---: | ---: |
| 1 | 133 | 133 | 1,202 | $8.62 |
| 2 | 133 | 133 | 1,249 | $8.76 |
| 3 | 133 | 133 | 1,204 | $8.62 |

Using those rates, the cost in USD per million searches is `(Class A count × 5 + Class B count × 0.4) / searches`. Each search listed objects once to check the latest table version. That listing alone costs $5 per million searches in this example. Reads depend on index file layout and cache state. Response bodies from storage to TextQ averaged about 537 KiB per search. The estimate excludes Cloud Run, storage capacity and data transfer.

### Storage requests on cache hits

In a separate emulator run, three local TextQ processes opened the same optimized index of 32,000 synthetic documents. One bypassed the result cache, one used only Redis and one used both tiers. We warmed all six queries, reset the storage counters, then ran each query twice per process. Each process returned identical pages.

| Source | Searches | Listings | Object reads | Response bytes from storage |
| --- | ---: | ---: | ---: | ---: |
| LanceDB, cache disabled | 12 | 12 | 110 | 6,574,928 |
| Redis hits | 12 | 12 | 0 | 192,720 |
| Memory hits | 12 | 12 | 0 | 192,720 |

All cached requests hit in this test. Both tiers reduced storage response bytes by 97.1% while retaining the version check. Using the example rates above, GCS operations alone would cost about $8.67 per million uncached searches or $5.00 per million hits. Actual savings depend on the hit rate, including how often writes change the snapshot. Account for Redis and compute costs separately.

## Cloud Run and GCS

Running this test on Google Cloud can incur charges. The numbers above were measured locally. Follow the [operations guide](operations.md) when preparing the test service.

- Use a private Cloud Run service and a dedicated single-region Standard bucket with a flat namespace in the same region. GCS reports these metrics by bucket, so a shared bucket mixes in unrelated traffic even if you use a separate prefix.
- Set `TEXTQ_URI=gs://<bucket>/textq` and grant the service identity permission to read, list, create and delete objects in this bucket. Inject a test-only master key through a secret manager. Keep production data and keys separate.
- For the cost model, use request-based billing with startup CPU boost disabled. Suggested test settings are 2 vCPUs, 4 GiB of memory, 0 to 4 instances and one concurrent request per instance. Low concurrency helps distribute simultaneous writes. Set the service timeout for the workload. The client uses a 300-second socket timeout.
- Sign in with `gcloud` using an account that can invoke the service and read project metrics. `--cloud-run` sends a [Cloud Run ID token](https://docs.cloud.google.com/run/docs/authenticating/service-to-service) in `X-Serverless-Authorization` to an HTTPS `*.run.app` origin on port 443. The TextQ master key goes in `Authorization` for authenticated requests. The client does not follow redirects.
- Keep other traffic, deployment checks and cleanup out of the measurement window. Allow at least two quiet minutes on either side of each run and at least three minutes between runs.

### Load and search

Set `URL` to the HTTPS origin of your test service and export the matching `TEXTQ_MASTER_KEY`. Use the same shell for the remaining commands.

```sh
umask 077
REPORTS=$(mktemp -d "${TMPDIR:-/tmp}/textq.XXXXXXXX")
printf 'Reports in %s\n' "$REPORTS"
python3 scripts/benchmark.py --url "$URL" --cloud-run --require-multiple-instances
python3 scripts/benchmark.py --url "$URL" --cloud-run --require-multiple-instances \
  --execute > "${REPORTS:?}/cloud-load.json" &&
  cat "$REPORTS/cloud-load.json"
```

### Search only

Wait at least three minutes after a successful load. Reuse the index without `--require-multiple-instances` to measure reads without ingestion or optimization.

```sh
INDEX=$(python3 -c 'import json,sys; print(json.load(sys.stdin)["index"])' < "$REPORTS/cloud-load.json")
python3 scripts/benchmark.py --url "$URL" --cloud-run --search-only "$INDEX" \
  --documents 32000 --iterations 100 --execute > "${REPORTS:?}/cloud-reads.json" &&
  cat "$REPORTS/cloud-reads.json"
```

### Measure usage and estimate cost

Set `PROJECT`, `REGION`, `SERVICE` and `BUCKET` to your project ID, region, service name and bucket name without `gs://`. The example selects the search-only report. Repeat this step with `REPORT="${REPORTS:?}/cloud-load.json"` for the full workload. Only successful `--cloud-run` reports are accepted.

```sh
REPORT="${REPORTS:?}/cloud-reads.json"
python3 scripts/cloud_usage.py --report "$REPORT" \
  --project "$PROJECT" --region "$REGION" --service "$SERVICE" --bucket "$BUCKET"
```

The dry run prints `window.readyAfter` in UTC. The script adds a minute at each end of the measurement window. You can query [Cloud Monitoring](https://docs.cloud.google.com/monitoring/api/metrics_gcp_p_z) with `--execute` 270 seconds after the benchmark finishes. This allows one 60-second sample interval and up to 210 seconds for GCS publication.

Add just `--execute` to the preceding command for usage alone. For an estimate, look up the region's USD list prices for [Cloud Run](https://cloud.google.com/run/pricing) and [Cloud Storage](https://cloud.google.com/storage/pricing). Set these five shell variables in the order shown.

| Variable | Unit |
| --- | --- |
| `CPU` | Per active vCPU-second |
| `MEMORY` | Per active GiB-second |
| `REQUESTS` | Per million Cloud Run requests |
| `CLASS_A` | Per 1,000 GCS Class A operations |
| `CLASS_B` | Per 1,000 GCS Class B operations |

```sh
python3 scripts/cloud_usage.py --report "$REPORT" \
  --project "$PROJECT" --region "$REGION" --service "$SERVICE" --bucket "$BUCKET" \
  --vcpus 2 --gib 4 --rates "$CPU" "$MEMORY" "$REQUESTS" "$CLASS_A" "$CLASS_B" \
  --execute > "${REPORT:?}.usage.json" &&
  cat "$REPORT.usage.json"
```

Match `--vcpus` and `--gib` to your instance. The script multiplies billable instance time by those allocations and their rates, then adds request and storage operation costs. `estimatedUSD.subtotal` covers the measurement window at list prices. Reports from `--search-only` also include `estimatedUSD.perMillionSearches`. It scales the entire window, including warm-ups and one health check, by the number of searches.

### Check the report before comparing runs

- A nonzero exit status means the run failed. Open the saved benchmark report and inspect `error` and `statuses`. If the concurrent probe reached only one process, check instance limits and request concurrency.
- Missing billable time or storage activity, a request count mismatch or an unclassified storage operation prevents a price estimate. Check the time window and `usage.gcsByMethodAndStatus`. `usage.peakSampledInstances` can miss short-lived instances between one-minute samples.
- Compare similar concurrency, cache state and startup frequency. Estimate write frequency and read volume separately. Storage capacity, data transfer, builds, registry, logs, taxes, discounts and free tiers are excluded. Check the final bill for actual charges.

After collecting usage, keep only the reports you need and remove the dedicated test resources. Check bucket soft delete and object version retention. Treat the reports as private because they include service URLs and resource names.
