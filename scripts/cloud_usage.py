#!/usr/bin/env python3
"""Read Cloud Monitoring counters for a dedicated Cloud Run and GCS benchmark."""

import argparse
import http.client
import json
import math
import os
import re
import subprocess
import sys
from collections import Counter
from contextlib import closing
from datetime import datetime, timedelta, timezone
from pathlib import Path
from urllib.parse import urlencode

METRICS = {
    "billableSeconds": "run.googleapis.com/container/billable_instance_time",
    "requests": "run.googleapis.com/request_count",
    "instances": "run.googleapis.com/container/instance_count",
    "storage": "storage.googleapis.com/api/request_count",
}
# Standard storage, flat namespace, no website configuration. Leave unfamiliar
# labels unpriced so the operator can verify them against the current SKU list.
CLASS_A = {
    "storage.objects.list",
    "storage.objects.insert",
    "storage.objects.compose",
    "storage.objects.rewrite",
    "storage.objects.copy",
    "storage.objects.update",
    "storage.objects.patch",
    "listobjects",
    "writeobject",
    "insertobject",
    "putobject",
    "createobject",
    "composeobject",
    "rewriteobject",
    "copyobject",
}
CLASS_B = {
    "storage.objects.get",
    "storage.buckets.get",
    "getobject",
    "readobject",
    "headobject",
    "getbucket",
    "headbucket",
}
FREE = {"storage.objects.delete", "deleteobject"}


class Failure(Exception):
    """A report or API error with no credentials or HTTP response body."""


def valid_number(value):
    return math.isfinite(value) and value > 0


def parse_args(argv):
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument("--report", required=True, type=Path, help="successful benchmark.py JSON")
    parser.add_argument("--project", required=True)
    parser.add_argument("--region", required=True)
    parser.add_argument("--service", required=True, help="dedicated Cloud Run service name")
    parser.add_argument("--bucket", required=True, help="dedicated GCS bucket name, without gs://")
    parser.add_argument("--execute", action="store_true", help="fetch usage with gcloud credentials")
    parser.add_argument("--vcpus", type=float, help="vCPUs per instance, startup boost disabled")
    parser.add_argument("--gib", type=float, help="GiB per instance, request-based billing")
    parser.add_argument(
        "--rates",
        type=float,
        nargs=5,
        metavar=("CPU_SEC", "GIB_SEC", "M_REQUESTS", "K_CLASS_A", "K_CLASS_B"),
        help="optional regional list prices in USD, before free tier and discounts",
    )
    args = parser.parse_args(argv)
    for name in ("project", "region", "service", "bucket"):
        pattern = (
            r"[a-z0-9][a-z0-9._-]{1,220}[a-z0-9]" if name == "bucket" else r"[a-z0-9][a-z0-9-]{0,61}[a-z0-9]"
        )
        if not re.fullmatch(pattern, getattr(args, name)):
            parser.error(f"invalid {name}")
    if args.rates and not all(v and valid_number(v) for v in [args.vcpus, args.gib, *args.rates]):
        parser.error("--rates requires positive prices, --vcpus and --gib")
    return args


def timestamp(value):
    dt = datetime.fromisoformat(value.replace("Z", "+00:00"))
    if dt.tzinfo is None:
        raise ValueError("missing timezone")
    return dt.astimezone(timezone.utc)


def utc(dt):
    return dt.isoformat().replace("+00:00", "Z")


def window(path):
    try:
        report = json.loads(path.read_text(encoding="utf-8"))
        start, end = timestamp(report["startedAt"]), timestamp(report["finishedAt"])
        requests = report["requests"]
        reads = report["searchRequests"] if report.get("search_only") else None
        if report.get("search_only") and (type(reads) is not int or reads < 1 or reads + 1 != requests):
            raise ValueError("unexpected read-only request count")
        if (
            report["status"] != "ok"
            or report["cloud_run"] is not True
            or type(requests) is not int
            or requests < 1
            or not start < end <= start + timedelta(days=1)
        ):
            raise ValueError("expected a successful cloud run")
    except (OSError, ValueError, TypeError, KeyError, AttributeError, OverflowError):
        raise Failure("expected a successful --cloud-run benchmark JSON report") from None
    # A point can include a full sampling interval. Use isolated resources and
    # leave a minute clear on both sides. GCS can report 210s after sampling.
    return {
        "start": utc(start - timedelta(minutes=1)),
        "end": utc(end + timedelta(minutes=1)),
        "readyAfter": utc(end + timedelta(seconds=270)),
        "benchmarkRequests": requests,
        "readOnlySearches": reads,
    }


def token():
    try:
        result = subprocess.run(
            ["gcloud", "auth", "print-access-token"],
            check=True,
            timeout=30,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            stdin=subprocess.DEVNULL,
            text=True,
            env={k: v for k, v in os.environ.items() if k != "TEXTQ_MASTER_KEY"},
        )
        value = result.stdout.strip()
        if not value or not value.isascii() or not value.isprintable():
            raise ValueError()
        return value
    except (OSError, ValueError, subprocess.SubprocessError):
        raise Failure("could not obtain a gcloud access token") from None


def get_page(project, params, credential):
    path = f"/v3/projects/{project}/timeSeries?" + urlencode(params)
    headers = {"Authorization": "Bearer " + credential, "X-Goog-User-Project": project}
    try:
        with closing(http.client.HTTPSConnection("monitoring.googleapis.com", timeout=30)) as conn:
            conn.request("GET", path, headers=headers)
            response = conn.getresponse()
            if response.status != 200:
                raise Failure(f"Cloud Monitoring returned HTTP {response.status}")
            page = json.loads(response.read(8 * 1024 * 1024))
    except (OSError, ValueError, http.client.HTTPException):
        raise Failure("Cloud Monitoring request or JSON decoding failed") from None
    if not isinstance(page, dict) or page.get("executionErrors") or page.get("unreachable"):
        raise Failure("Cloud Monitoring returned an incomplete result")
    return page


def series(args, interval, name, credential):
    if name == "storage":
        resource = f'resource.type = "gcs_bucket" AND resource.labels.bucket_name = "{args.bucket}"'
    else:
        resource = (
            f'resource.type = "cloud_run_revision" AND resource.labels.service_name = "{args.service}"'
            f' AND resource.labels.location = "{args.region}"'
        )
    params = {
        "filter": f'metric.type = "{METRICS[name]}" AND {resource} AND resource.labels.project_id = "{args.project}"',
        "interval.startTime": interval["start"],
        "interval.endTime": interval["end"],
        "pageSize": 1000,
        "view": "FULL",
    }
    seen = set()
    while True:
        page = get_page(args.project, params, credential)
        yield from page.get("timeSeries", [])
        next_page = page.get("nextPageToken")
        if not next_page:
            return
        if next_page in seen:
            raise Failure("Cloud Monitoring returned a repeated page")
        seen.add(next_page)
        params["pageToken"] = next_page


def operation(method, code):
    if code == "307" or re.fullmatch(r"[45]\d\d", code):
        return "free"
    if not re.fullmatch(r"2\d\d", code):
        return "unclassified"
    key = method.lower().replace("_", "")
    if key in CLASS_A:
        return "classA"
    if key in CLASS_B:
        return "classB"
    if key in FREE:
        return "free"
    return "unclassified"


def collect(args, interval, credential):
    seconds = []
    instances, codes, storage, operations = Counter(), Counter(), Counter(), Counter()
    for name in METRICS:
        for row in series(args, interval, name, credential):
            labels = row["metric"].get("labels", {})
            code = str(labels.get("response_code", "unknown"))
            for point in row["points"]:
                value = point["value"]
                n = float(value["doubleValue"]) if name == "billableSeconds" else int(value["int64Value"])
                if n < 0 or not math.isfinite(n):
                    raise Failure("invalid metric value")
                if name == "billableSeconds":
                    seconds.append(n)
                elif name == "requests":
                    codes[code] += n
                elif name == "instances":
                    instances[point["interval"]["endTime"]] += n
                else:
                    method = labels.get("method", "unknown")
                    storage[f"{method} {code}"] += n
                    operations[operation(method, code)] += n
    return {
        "billableSeconds": math.fsum(seconds) if seconds else None,
        "requestsByStatus": codes,
        "peakSampledInstances": max(instances.values(), default=None),
        "gcsByMethodAndStatus": storage,
        "gcsOperations": operations,
    }


def validate_usage(usage, interval):
    requests = sum(usage["requestsByStatus"].values())
    if (
        not usage["billableSeconds"]
        or requests != interval["benchmarkRequests"]
        or not sum(usage["gcsOperations"].values())
    ):
        raise Failure("missing or unrelated samples, check dedicated resources and the time window")


def estimate(args, usage):
    seconds = usage["billableSeconds"]
    requests = sum(usage["requestsByStatus"].values())
    ops = usage["gcsOperations"]
    if ops.get("unclassified"):
        raise Failure("unclassified GCS operations, review gcsByMethodAndStatus")
    cpu, memory, req, a, b = args.rates
    portions = {
        "cpu": seconds * args.vcpus * cpu,
        "memory": seconds * args.gib * memory,
        "requests": requests * req / 1_000_000,
        "classA": ops.get("classA", 0) * a / 1000,
        "classB": ops.get("classB", 0) * b / 1000,
    }
    subtotal = math.fsum(portions.values())
    if not math.isfinite(subtotal):
        raise Failure("price or quantity out of range")
    return {**portions, "subtotal": subtotal}


def main(argv=None):
    args = parse_args(argv)
    result = {
        "project": args.project,
        "region": args.region,
        "service": args.service,
        "bucket": args.bucket,
        "status": "dry-run",
    }
    try:
        interval = result["window"] = window(args.report)
        if args.execute:
            if datetime.now(timezone.utc) < timestamp(interval["readyAfter"]):
                raise Failure("allow time for sampling, run again after readyAfter")
            usage = result["usage"] = collect(args, interval, token())
            validate_usage(usage, interval)
            if args.rates:
                result["pricing"] = {"vcpus": args.vcpus, "gib": args.gib, "rates": args.rates}
                result["estimatedUSD"] = estimate(args, usage)
                if interval["readOnlySearches"]:
                    result["estimatedUSD"]["perMillionSearches"] = (
                        result["estimatedUSD"]["subtotal"] * 1_000_000 / interval["readOnlySearches"]
                    )
                result["exclusions"] = (
                    "Storage capacity, data transfer, build, registry, logs, tax, discounts and free tier"
                )
            result["status"] = "ok"
    except Failure as error:
        result.update(status="failed", error=str(error))
    except (TypeError, ValueError, KeyError, AttributeError, OverflowError):
        result.update(status="failed", error="unexpected metric data")
    print(json.dumps(result, indent=2, allow_nan=False))
    return int(result["status"] == "failed")


if __name__ == "__main__":
    sys.exit(main())
