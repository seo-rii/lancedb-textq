"""Offline Cloud Monitoring and calculator tests. All rates below are synthetic."""

import io
import json
import os
import sys
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from datetime import datetime, timezone
from pathlib import Path
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "scripts"))
import cloud_usage as usage


def row(number, **labels):
    kind = "doubleValue" if isinstance(number, float) else "int64Value"
    return {
        "metric": {"labels": labels},
        "points": [{"interval": {"endTime": "2025-01-01T00:01:00Z"}, "value": {kind: str(number)}}],
    }


def sample(name):
    return {
        "billableSeconds": [row(1.25), row(1.75)],
        "requests": [row(2, response_code="200"), row(1, response_code="201")],
        "instances": [row(2, state="active"), row(1, state="idle")],
        "storage": [
            row(5, method="storage.objects.list", response_code="200"),
            row(2, method="WriteObject", response_code="200"),
            row(12, method="GET_OBJECT", response_code="206"),
            row(4, method="storage.objects.delete", response_code="204"),
            row(2, method="storage.objects.insert", response_code="412"),
            row(1, method="unrecognized", response_code="404"),
        ],
    }[name]


class CloudUsageTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.path = Path(directory.name) / "bench.json"
        self.report = {
            "status": "ok",
            "cloud_run": True,
            "requests": 3,
            "startedAt": "2025-01-01T00:00:30+00:00",
            "finishedAt": "2025-01-01T00:01:00Z",
        }
        self.base = [
            "--report",
            str(self.path),
            "--project",
            "demo-id",
            "--service",
            "demo-run",
            "--bucket",
            "demo-bucket",
            "--region",
            "asia-northeast3",
        ]
        self.price = ["--vcpus", "2", "--gib", "4", "--rates", "1", "2", "3", "4", "5"]

    def run_cli(self, *extra):
        self.path.write_text(json.dumps(self.report))
        out = io.StringIO()
        with redirect_stdout(out):
            rc = usage.main(self.base + list(extra))
        return rc, json.loads(out.getvalue())

    def test_no_credentials_on_dry_run_or_bad_inputs(self):
        with patch.object(usage, "token") as token:
            rc, plan = self.run_cli()
            self.assertEqual((rc, plan["status"]), (0, "dry-run"))
            self.assertEqual(plan["window"]["readyAfter"], "2025-01-01T00:05:30Z")
            self.assertEqual(plan["window"]["start"], "2024-12-31T23:59:30Z")
            now = datetime.now(timezone.utc).isoformat()
            self.report.update(startedAt=now, finishedAt=now)
            self.assertEqual(self.run_cli("--execute")[0], 1)
            self.report.update(
                startedAt="2025-01-01T00:00:30Z", finishedAt="2025-01-01T00:01:00Z", cloud_run=False
            )
            self.assertEqual(self.run_cli("--execute")[0], 1)
            for options in (
                ["--project", "../x"],
                ["--bucket", 'xx" OR true'],
                self.price[4:],
                self.price[:-1] + ["nan"],
                ["--exe"],
            ):
                with (
                    self.subTest(options=options),
                    redirect_stderr(io.StringIO()),
                    self.assertRaises(SystemExit),
                ):
                    usage.parse_args(self.base + options)
        token.assert_not_called()

    def test_pagination_scoped_filters_and_subtotal(self):
        def page(project, params, credential):
            name = next(k for k, v in usage.METRICS.items() if v in params["filter"])
            self.assertEqual((project, credential), ("demo-id", "fake-token"))
            self.assertIn('resource.labels.project_id = "demo-id"', params["filter"])
            self.assertIn(
                'bucket_name = "demo-bucket"' if name == "storage" else 'service_name = "demo-run"',
                params["filter"],
            )
            if "pageToken" not in params:
                return {"timeSeries": sample(name)[:1], "nextPageToken": "next-page"}
            self.assertEqual(params["pageToken"], "next-page")
            return {"timeSeries": sample(name)[1:]}

        with (
            patch.object(usage, "token", return_value="fake-token"),
            patch.object(usage, "get_page", side_effect=page) as api,
        ):
            rc, out = self.run_cli("--execute", *self.price)
        self.assertEqual((rc, api.call_count), (0, 8))
        self.assertEqual(out["usage"]["peakSampledInstances"], 3)
        self.assertEqual(out["usage"]["gcsOperations"], {"classA": 7, "classB": 12, "free": 7})
        self.assertAlmostEqual(out["estimatedUSD"]["subtotal"], 6 + 24 + 9e-6 + 0.028 + 0.060)
        self.assertNotIn("perMillionSearches", out["estimatedUSD"])
        self.assertNotIn("fake-token", json.dumps(out))

    def test_per_search_rate_requires_an_isolated_read_run(self):
        self.report.update(search_only="bench_" + "a" * 24, searchRequests=2)
        with (
            patch.object(usage, "token", return_value="fake-token"),
            patch.object(usage, "series", side_effect=lambda a, i, name, c: sample(name)),
        ):
            rc, out = self.run_cli("--execute", *self.price)
        self.assertEqual(rc, 0)
        prices = out["estimatedUSD"]
        self.assertAlmostEqual(prices["perMillionSearches"], prices["subtotal"] * 500000)
        self.report.update(searchRequests=1)
        self.assertEqual(self.run_cli()[0], 1)

    def test_empty_partial_or_unclassified_counters_never_look_free(self):
        for missing, rows in [
            ("billableSeconds", []),
            ("storage", []),
            ("requests", [row(8)]),
            ("storage", [row(1, method="other", response_code="200")]),
        ]:

            def series(args, interval, name, credential, rows=rows, missing=missing):
                return rows if name == missing else sample(name)

            with (
                self.subTest(missing=missing, rows=rows),
                patch.object(usage, "token", return_value="fake"),
                patch.object(usage, "series", side_effect=series),
            ):
                rc, out = self.run_cli("--execute", *self.price)
                self.assertEqual(rc, 1)
                self.assertIn("usage", out)
                self.assertNotIn("estimatedUSD", out)

    def test_no_redirects_or_token_leaks(self):
        connection = Mock()
        connection.getresponse.return_value = Mock(status=302)
        with (
            patch.object(usage.subprocess, "run", return_value=Mock(stdout="fake-token\n")) as cli,
            patch.dict(os.environ, TEXTQ_MASTER_KEY="admin-key"),
            patch.object(usage.http.client, "HTTPSConnection", return_value=connection) as https,
        ):
            rc, out = self.run_cli("--execute")
        self.assertEqual(rc, 1)
        https.assert_called_once_with("monitoring.googleapis.com", timeout=30)
        self.assertNotIn("TEXTQ_MASTER_KEY", cli.call_args.kwargs["env"])
        self.assertNotIn("fake-token", json.dumps(out))
        self.assertNotIn("admin-key", json.dumps(out))
        self.assertEqual(connection.request.call_count, 1)
        self.assertEqual(connection.request.call_args.args[0], "GET")
        self.assertEqual(connection.request.call_args.kwargs["headers"]["Authorization"], "Bearer fake-token")
