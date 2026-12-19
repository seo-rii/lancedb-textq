#!/usr/bin/env python3
"""Measure a running TextQ instance. Only --execute sends requests or obtains a token."""

import argparse
import http.client
import ipaddress
import json
import math
import os
import re
import secrets
import statistics
import subprocess
import sys
import time
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
from datetime import datetime, timezone
from threading import Barrier, BrokenBarrierError
from urllib.parse import urlsplit

TITLES = (
    "트리",
    "이진트리순회",
    "테스트 리포트",
    "그래프 탐색",
    "그래프에서 찾기",
    "C++",
    "A+B",
    "최단 경로",
)


class Failure(Exception):
    """A safe diagnostic suitable for inclusion in the JSON report."""


def require(valid, message):
    if not valid:
        raise Failure(message)


def parse_args(argv):
    parser = argparse.ArgumentParser(
        description=__doc__, allow_abbrev=False, formatter_class=argparse.ArgumentDefaultsHelpFormatter
    )
    parser.add_argument("--url", required=True, help="HTTPS origin or HTTP loopback origin")
    parser.add_argument("--execute", action="store_true", help="run the selected workload")
    parser.add_argument("--search-only", metavar="INDEX", help="only read an existing bench_<hex> index")
    parser.add_argument("--cloud-run", action="store_true", help="send a gcloud ID token to a run.app target")
    parser.add_argument("--documents", type=int, default=32000, help="total documents, 8..100000")
    parser.add_argument("--writers", type=int, default=4, help="concurrent writers, 2..16")
    parser.add_argument(
        "--require-multiple-instances",
        action="store_true",
        help="fail unless at least two processes handle the simultaneous probe writes",
    )
    parser.add_argument("--iterations", type=int, default=21, help="measured reads per query")
    args = parser.parse_args(argv)
    try:
        url = urlsplit(args.url)
        host = url.hostname or ""
        port = url.port
    except ValueError:
        parser.error("invalid origin")
    try:
        local = ipaddress.ip_address(host).is_loopback
    except ValueError:
        local = host == "localhost"
    if (
        not host
        or url.username is not None
        or url.path not in ("", "/")
        or port == 0
        or any(c in args.url for c in "?#%\\")
        or not all(33 <= ord(c) <= 126 for c in args.url)
        or not (url.scheme == "https" or (url.scheme == "http" and local))
    ):
        parser.error("expected an HTTPS or loopback origin without credentials, path, query or fragment")
    if args.cloud_run and not (url.scheme == "https" and host.endswith(".run.app") and port in (None, 443)):
        parser.error("--cloud-run requires an HTTPS *.run.app origin on port 443")
    if args.search_only is not None and (
        not re.fullmatch(r"bench_[a-f0-9]{24}", args.search_only) or args.require_multiple_instances
    ):
        parser.error(
            "use the generated benchmark index and omit --require-multiple-instances for read-only runs"
        )
    if not 8 <= args.documents <= 100000 or not 2 <= args.writers <= min(16, args.documents):
        parser.error("use 8..100000 documents and 2..16 writers, at most one writer per document")
    if not 1 <= args.iterations <= 100:
        parser.error("use 1..100 iterations")
    return args


def identity_token():
    try:
        result = subprocess.run(
            ["gcloud", "auth", "print-identity-token"],
            check=True,
            timeout=30,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            stdin=subprocess.DEVNULL,
            text=True,
            env={k: v for k, v in os.environ.items() if k != "TEXTQ_MASTER_KEY"},
        )
    except (OSError, ValueError, subprocess.SubprocessError):
        raise Failure("could not obtain a gcloud identity token") from None
    token = result.stdout.strip()
    require(token and token.isascii() and token.isprintable(), "invalid gcloud identity token")
    return token


class Client:
    def __init__(self, args):
        self.url = urlsplit(args.url)
        self.records = []
        self.writer_ids = []
        key = os.getenv("TEXTQ_MASTER_KEY", "")
        require(
            16 <= len(key) <= 512 and all(33 <= ord(c) <= 126 for c in key), "set a valid TEXTQ_MASTER_KEY"
        )
        self.key = key
        self.headers = {"Content-Type": "application/json"}
        if args.cloud_run:
            self.headers["X-Serverless-Authorization"] = "Bearer " + identity_token()

    def call(self, path, payload=None, *, method="POST", expected=200):
        # A fresh connection per request. http.client never follows redirects.
        connection = http.client.HTTPSConnection if self.url.scheme == "https" else http.client.HTTPConnection
        headers = self.headers.copy()
        if path != "/health":
            headers["Authorization"] = "Bearer " + self.key
        body = json.dumps(payload, ensure_ascii=False).encode() if payload is not None else b""
        status, raw = "transport_error", b""
        cache_status = None
        try:
            with closing(connection(self.url.hostname, self.url.port, timeout=300)) as conn:
                conn.request(method, path, body, headers)
                response = conn.getresponse()
                status = str(response.status)
                if method == "POST" and path.endswith("/search"):
                    value = response.getheader("X-TextQ-Cache")
                    cache_status = value if value in ("memory", "redis", "miss", "bypass") else "unknown"
                require(response.status == expected, f"{method} {path} returned HTTP {status}")
                if method == "POST" and path.endswith("/documents"):
                    self.writer_ids.append(response.getheader("X-TextQ-Writer"))
                raw = response.read(1024 * 1024)
            data = json.loads(raw)
            require(isinstance(data, dict), f"invalid response from {path}")
            return data
        except (OSError, http.client.HTTPException, ValueError):
            raise Failure(f"request or JSON decoding failed for {method} {path}") from None
        finally:
            self.records.append((status, len(body), len(raw), cache_status))


def cache_statuses(records):
    # Include probe searches and warm-ups even though only measured reads contribute to warmMs.
    return Counter(row[3] for row in records if row[3] is not None)


def document(i):
    return {
        "id": f"p{i:05}",
        "_version": 1,
        "number": i,
        "title": f"{TITLES[i % len(TITLES)]} {i:05}",
        "content": "shortest route" if i % 3 == 0 else "dynamic programming",
        "tags": ["search", "tree"],
        "difficulty": 5,
        "visible": True,
        "ownerId": "bob",
    }


def cases(n):
    def count(*slots):
        return sum(len(range(i, n, len(TITLES))) for i in slots)

    return {
        "트리": count(0, 1),
        "ㄱㄹㅍ": count(3, 4),
        "최단경로": count(7),
        "C++": count(5),
        "shortest route": len(range(0, n, 3)),
        f"{min(n - 1, 27128):05}": 1,
    }


def search(client, path, query, total):
    start = time.perf_counter()
    result = client.call(path + "/search", {"q": query, "limit": 20, "fuzzy": False})
    elapsed = (time.perf_counter() - start) * 1000
    hits = result.get("hits")
    require(
        result.get("total") == total
        and isinstance(hits, list)
        and len(hits) == min(20, total)
        and all(isinstance(doc, dict) and isinstance(doc.get("id"), str) for doc in hits)
        and len({doc["id"] for doc in hits}) == len(hits),
        f"invalid search results for {query!r}",
    )
    return hits, elapsed


def ingest(client, path, n, writers):
    barrier = Barrier(writers)

    def probe(version):
        return {"id": "probe", "_version": version, "title": "writerprobe", "visible": True}

    def compete(version):
        # One shared key plus one distinct key per request, starting with an empty table.
        try:
            barrier.wait(timeout=30)
        except BrokenBarrierError:
            raise Failure("writers did not become ready in time") from None
        client.call(path + "/documents", {"documents": [probe(version), document(version - 1)]})

    def load(start):
        batch = [document(i) for i in range(start, min(start + 1000, n))]
        stats = client.call(path + "/documents", {"documents": batch})
        require(stats.get("applied") == len(batch), "unexpected write count")

    with ThreadPoolExecutor(max_workers=writers) as pool:
        list(pool.map(compete, range(1, writers + 1)))
        hits, _ = search(client, path, "writerprobe", 1)
        require(hits[0].get("_version") == writers, "concurrent inserts lost the latest revision")
        client.call(path + f"/documents/probe?version={writers + 1}", method="DELETE")
        stale = client.call(path + "/documents", {"documents": [probe(writers)]})
        require(stale.get("applied") == 0 and stale.get("ignored") == 1, "stale replay was accepted")
        search(client, path, "writerprobe", 0)
        start = time.perf_counter()
        list(pool.map(load, range(writers, n, 1000)))
        elapsed = time.perf_counter() - start
    return round((n - writers) / elapsed, 2) if n > writers else None


def populate(client, report, args, path):
    index = report["index"]
    definition = {
        "name": index,
        "numberField": "number",
        "searchableAttributes": [
            {"field": "title", "type": "substring", "ignoreSpaces": True, "koreanInitials": True},
            {"field": "content", "type": "fulltext", "tokenizer": "simple"},
        ],
        "filterableAttributes": ["difficulty", "tags"],
        "sortableAttributes": ["number"],
        "access": {"publicField": "visible", "ownerField": "ownerId"},
    }
    created = client.call("/indexes", definition, expected=201)
    require(created.get("name") == index, "index creation was not confirmed")
    start = time.perf_counter()
    report["bulkDocumentsPerSecond"] = ingest(client, path, args.documents, args.writers)
    report["ingestIncludingProbeMs"] = round((time.perf_counter() - start) * 1000, 2)
    # The first writes all start at the barrier. Count only these responses.
    probe_ids = client.writer_ids[: args.writers]
    report["probeWriterProcesses"] = (
        len(set(probe_ids)) if len(probe_ids) == args.writers and all(probe_ids) else None
    )
    if args.require_multiple_instances:
        require((report["probeWriterProcesses"] or 0) > 1, "probe did not reach multiple TextQ instances")
    start = time.perf_counter()
    client.call(path + "/optimize")
    report["optimizeMs"] = round((time.perf_counter() - start) * 1000, 2)


def benchmark(client, report, args):
    path = "/indexes/" + report["index"]
    start = time.perf_counter()
    health = client.call("/health", method="GET")
    require(health.get("status") == "ok", "unexpected health response")
    report["firstHealthMs"] = round((time.perf_counter() - start) * 1000, 2)
    if not args.search_only:
        populate(client, report, args, path)
    _, elapsed = search(client, path, "", args.documents)
    report["firstSearchMs"] = round(elapsed, 2)
    samples = {q: [] for q in report["expectedTotals"]}
    for q in samples:
        search(client, path, q, report["expectedTotals"][q])
    start = time.perf_counter()
    for _ in range(args.iterations):
        for q, times in samples.items():
            _, elapsed = search(client, path, q, report["expectedTotals"][q])
            times.append(elapsed)
    report["warmReadsPerSecond"] = round(len(samples) * args.iterations / (time.perf_counter() - start), 2)
    report["searchRequests"] = 1 + len(samples) * (args.iterations + 1)
    report["cacheStatuses"] = cache_statuses(client.records)
    report["warmMs"] = {
        q: {
            "median": round(statistics.median(times), 2),
            "p95": round(sorted(times)[math.ceil(len(times) * 0.95) - 1], 2),
        }
        for q, times in samples.items()
    }


def main(argv=None):
    args = parse_args(argv)
    report = {
        **vars(args),
        "index": args.search_only or "bench_" + secrets.token_hex(12),
        "expectedTotals": cases(args.documents),
        "notice": (
            "Health and search requests only."
            if args.search_only
            else "Use a disposable storage prefix. Created indexes persist after the run."
        ),
        "status": "dry-run",
    }
    if args.execute:
        start = time.perf_counter()
        report["startedAt"] = datetime.now(timezone.utc).isoformat()
        client = None
        try:
            client = Client(args)
            benchmark(client, report, args)
            report["status"] = "ok"
        except Failure as error:
            report.update(status="failed", error=str(error))
            report["cacheStatuses"] = cache_statuses(client.records) if client else {}
        records = client.records if client else []
        report["finishedAt"] = datetime.now(timezone.utc).isoformat()
        report["elapsedMs"] = round((time.perf_counter() - start) * 1000, 2)
        report["requests"] = len(records)
        report["statuses"] = Counter(row[0] for row in records)
        report["requestBodyBytes"] = sum(row[1] for row in records)
        report["responseBodyBytes"] = sum(row[2] for row in records)
    print(json.dumps(report, ensure_ascii=False, indent=2))
    return int(report["status"] == "failed")


if __name__ == "__main__":
    sys.exit(main())
