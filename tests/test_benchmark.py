"""Offline coverage for the one-shot benchmark. Run with python3 -B -m unittest discover -s tests."""

import io
import json
import os
import sys
import threading
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "scripts"))
import benchmark

KEY = "local-benchmark-fixture-key"
URL = "https://benchmark-test.run.app"


def invoke(*argv):
    output = io.StringIO()
    with redirect_stdout(output):
        rc = benchmark.main(argv)
    return rc, json.loads(output.getvalue())


def response(status, data, cache_status=None):
    return Mock(
        status=status,
        read=Mock(return_value=json.dumps(data).encode()),
        getheader=Mock(side_effect={"X-TextQ-Cache": cache_status}.get),
    )


class BenchmarkTests(unittest.TestCase):
    def test_dry_run_never_connects_or_obtains_tokens(self):
        with patch.object(benchmark, "Client") as client, patch.object(benchmark, "identity_token") as token:
            rc, plan = invoke("--url", URL, "--cloud-run")
            _, another = invoke("--url", "http://[::1]:8080")
        client.assert_not_called()
        token.assert_not_called()
        self.assertEqual((rc, plan["status"]), (0, "dry-run"))
        self.assertNotEqual(plan["index"], another["index"])
        self.assertEqual(
            plan["expectedTotals"],
            {
                "트리": 8000,
                "ㄱㄹㅍ": 8000,
                "최단경로": 4000,
                "C++": 4000,
                "shortest route": 10667,
                "27128": 1,
            },
        )

    def test_rejects_unsafe_origins_and_incomplete_opt_in(self):
        for url in [
            "http://example.org",
            "https://a@b",
            "https://host/?query",
            "file:///x",
            "https://host#fragment",
            "https://host/subpath",
            "https://bad\\host",
        ]:
            with self.subTest(url=url), redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
                benchmark.parse_args(["--url", url])
        for arguments in [
            ["--exe"],
            ["--documents", "7"],
            ["--iterations", "0"],
            ["--writers", "17"],
            ["--cloud-run", "--url", "https://test.run.app.example.org"],
            ["--cloud-run", "--url", "http://localhost:8080"],
            ["--search-only", "production"],
            ["--search-only", "bench_" + "0" * 24, "--require-multiple-instances"],
        ]:
            with self.subTest(args=arguments), redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
                benchmark.parse_args(["--url", URL] + arguments)

    def test_redirect_and_existing_index_do_not_receive_documents(self):
        for code in (301, 307, 409):
            conn = Mock()
            conn.getresponse.side_effect = [response(200, {"status": "ok"}), response(code, {"value": KEY})]
            with (
                patch.dict(os.environ, TEXTQ_MASTER_KEY=KEY),
                patch.object(benchmark.http.client, "HTTPSConnection", return_value=conn),
                patch.object(benchmark.subprocess, "run", return_value=Mock(stdout="fake-identity\n")) as cli,
            ):
                rc, out = invoke("--url", URL, "--execute", "--cloud-run")
            self.assertEqual(rc, 1)
            self.assertEqual(out["statuses"], {"200": 1, str(code): 1})
            self.assertEqual([call.args[1] for call in conn.request.call_args_list], ["/health", "/indexes"])
            self.assertNotIn("TEXTQ_MASTER_KEY", cli.call_args.kwargs["env"])
            health_headers = conn.request.call_args_list[0].args[3]
            self.assertNotIn("Authorization", health_headers)
            self.assertEqual(health_headers["X-Serverless-Authorization"], "Bearer fake-identity")
            headers = conn.request.call_args.args[3]
            self.assertEqual(headers["Authorization"], "Bearer " + KEY)
            self.assertEqual(headers["X-Serverless-Authorization"], "Bearer fake-identity")
            self.assertNotIn(KEY, json.dumps(out))
            self.assertNotIn("fake-identity", json.dumps(out))

    def test_unexpected_health_never_receives_key_or_creates_index(self):
        conn = Mock()
        conn.getresponse.return_value = response(200, {"status": "unavailable"})
        with (
            patch.dict(os.environ, TEXTQ_MASTER_KEY=KEY),
            patch.object(benchmark.http.client, "HTTPSConnection", return_value=conn),
        ):
            rc, out = invoke("--url", URL, "--execute")
        self.assertEqual(rc, 1)
        self.assertEqual(out["requests"], 1)
        self.assertEqual(conn.request.call_args.args[1], "/health")
        self.assertNotIn("Authorization", conn.request.call_args.args[3])

    def test_search_only_never_sends_a_mutation(self):
        index = "bench_" + "f" * 24
        totals = benchmark.cases(8)
        conn = Mock()
        results = [8, *totals.values(), *totals.values()]
        conn.getresponse.side_effect = [response(200, {"status": "ok"})] + [
            response(200, {"total": n, "hits": [{"id": str(i)} for i in range(n)]}) for n in results
        ]
        with (
            patch.dict(os.environ, TEXTQ_MASTER_KEY=KEY),
            patch.object(benchmark.http.client, "HTTPSConnection", return_value=conn),
        ):
            rc, out = invoke(
                "--url", URL, "--execute", "--search-only", index, "--documents", "8", "--iterations", "1"
            )
        self.assertEqual((rc, out["index"], out["searchRequests"], out["requests"]), (0, index, 13, 14))
        # Servers predating the cache header still produce a complete report.
        self.assertEqual(out["cacheStatuses"], {"unknown": 13})
        self.assertNotIn("ingestIncludingProbeMs", out)
        self.assertEqual(
            [c.args[:2] for c in conn.request.call_args_list],
            [("GET", "/health")] + [("POST", f"/indexes/{index}/search")] * 13,
        )

    def test_cache_statuses_include_probes_and_warmups_and_exclude_other_requests(self):
        suffix = "b" * 24
        totals = list(benchmark.cases(8).values())
        statuses = ["bypass"] + ["miss"] * 6 + ["memory", "redis", "memory", "redis", None, KEY]
        conn = Mock()
        conn.getresponse.side_effect = [
            response(200, {"status": "ok"}, "memory"),
            response(201, {"name": "bench_" + suffix}),
            response(200, {"applied": 2}),
            response(200, {"applied": 2}),
            response(200, {"total": 1, "hits": [{"id": "probe", "_version": 2}]}, "miss"),
            response(200, {}),
            response(200, {"applied": 0, "ignored": 1}),
            response(200, {"total": 0, "hits": []}, "miss"),
            response(200, {"applied": 6}),
            response(200, {"status": "ok"}),
        ] + [
            response(200, {"total": n, "hits": [{"id": str(i)} for i in range(n)]}, cache)
            for n, cache in zip([8, *totals, *totals], statuses, strict=True)
        ]
        with (
            patch.dict(os.environ, TEXTQ_MASTER_KEY=KEY),
            patch.object(benchmark.secrets, "token_hex", return_value=suffix),
            patch.object(benchmark.http.client, "HTTPSConnection", return_value=conn),
        ):
            rc, out = invoke(
                "--url", URL, "--execute", "--documents", "8", "--writers", "2", "--iterations", "1"
            )
        self.assertEqual((rc, out["searchRequests"]), (0, 13))
        self.assertEqual(
            out["cacheStatuses"], {"miss": 8, "memory": 2, "redis": 2, "bypass": 1, "unknown": 2}
        )
        self.assertNotIn(KEY, json.dumps(out))

    def test_failed_search_counts_only_safe_cache_statuses(self):
        conn = Mock()
        conn.getresponse.side_effect = [response(200, {"status": "ok"}), response(503, {}, KEY)]
        with (
            patch.dict(os.environ, TEXTQ_MASTER_KEY=KEY),
            patch.object(benchmark.http.client, "HTTPSConnection", return_value=conn),
        ):
            rc, out = invoke("--url", URL, "--execute", "--search-only", "bench_" + "0" * 24)
        self.assertEqual(rc, 1)
        self.assertEqual(out["cacheStatuses"], {"unknown": 1})
        self.assertNotIn(KEY, json.dumps(out))

    def test_invalid_results_are_failures(self):
        for result in [{"total": 1, "hits": []}, {"total": 2, "hits": [{"id": "x"}] * 2}]:
            client = Mock()
            client.call.return_value = result
            with self.assertRaises(benchmark.Failure):
                benchmark.search(client, "/indexes/test", "query", 2)

    def test_only_simultaneous_probe_writes_count_toward_multiple_instances(self):
        args = benchmark.parse_args(["--url", URL, "--writers", "2", "--require-multiple-instances"])
        for writers, expected in [(["one", "one", "other"], 1), ([None, None], None), (["one", "two"], 2)]:
            report = {"index": "bench", "expectedTotals": {}}
            client = Mock(writer_ids=writers, records=[])
            client.call.side_effect = [{"status": "ok"}, {"name": "bench"}, {"status": "ok"}]
            with (
                self.subTest(writers=writers),
                patch.object(benchmark, "ingest", return_value=1),
                patch.object(benchmark, "search", return_value=([], 1)),
            ):
                if expected == 2:
                    benchmark.benchmark(client, report, args)
                else:
                    with self.assertRaises(benchmark.Failure):
                        benchmark.benchmark(client, report, args)
                self.assertEqual(report["probeWriterProcesses"], expected)
                self.assertNotIn("writer_ids", report)

    def test_concurrent_ingest_with_non_aligned_batches(self):
        # Simulate versioned writes, including stale replays of a deleted ID.
        versions = {}
        lock = threading.Lock()

        def call(path, payload=None, method="POST"):
            with lock:
                if method == "DELETE":
                    versions["probe"] = int(path.split("=")[1])
                    return {}
                if path.endswith("/search"):
                    hits = [{"id": "probe", "_version": versions["probe"]}] if versions["probe"] <= 3 else []
                    return {"total": len(hits), "hits": hits}
                added = 0
                for doc in payload["documents"]:
                    if doc["_version"] > versions.get(doc["id"], 0):
                        versions[doc["id"]] = doc["_version"]
                        added += 1
                return {"applied": added, "ignored": len(payload["documents"]) - added}

        client = Mock()
        client.call.side_effect = call
        self.assertGreater(benchmark.ingest(client, "/indexes/test", 1009, 3), 0)
        self.assertEqual(versions.pop("probe"), 4)
        self.assertEqual(set(versions), {f"p{i:05}" for i in range(1009)})
        self.assertEqual(benchmark.cases(1009)["트리"], 253)
        self.assertEqual(benchmark.document(1008)["title"], "트리 01008")
