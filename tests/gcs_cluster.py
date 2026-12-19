"""End-to-end test for gcs.compose.yaml, confined to its loopback network."""

import json
import secrets
import time
from collections import Counter
from contextlib import closing
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from itertools import cycle
from threading import Lock, Thread
from typing import ClassVar
from urllib.parse import parse_qs, urlsplit

import benchmark
import cloud_usage


class Meter(BaseHTTPRequestHandler):
    """Count XML API operations between the four servers and the local emulator."""

    protocol_version = "HTTP/1.1"
    disable_nagle_algorithm = True
    counts: ClassVar[Counter] = Counter()
    lock = Lock()

    def log_message(self, *args):
        pass

    def forward(self):
        if self.headers.get("Transfer-Encoding"):
            self.send_error(501, "test fixture expects a known upload size")
            return
        body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
        excluded = {"host", "authorization", "connection", "transfer-encoding", "content-length"}
        headers = {k: v for k, v in self.headers.items() if k.lower() not in excluded}
        with closing(HTTPConnection("127.0.0.1", 4443, timeout=90)) as conn:
            conn.request(self.command, self.path, body, headers)
            response = conn.getresponse()
            data = response.read()
        listing = "list-type" in parse_qs(urlsplit(self.path).query)
        method = {
            "GET": "ListObjects" if listing else "GetObject",
            "HEAD": "HeadObject",
            "PUT": "PutObject",
            "POST": "WriteObject",
            "DELETE": "DeleteObject",
        }[self.command]
        with self.lock:
            self.counts[cloud_usage.operation(method, str(response.status))] += 1
            self.counts["responseBodyBytes"] += len(data)
        self.send_response_only(response.status)
        for k, v in response.getheaders():
            if k.lower() not in excluded:
                self.send_header(k, v)
        length = response.getheader("Content-Length", "0") if self.command == "HEAD" else str(len(data))
        self.send_header("Content-Length", length)
        self.end_headers()
        if data:
            self.wfile.write(data)

    do_GET = do_POST = do_PUT = do_HEAD = do_DELETE = forward


class Cluster:
    """Dispatch requests round-robin, keeping the concurrent probe on four processes."""

    def __init__(self):
        self.writer_ids = []
        self.records = []
        self.clients = []
        for port in range(8200, 8204):
            client = benchmark.Client(benchmark.parse_args(["--url", f"http://127.0.0.1:{port}"]))
            client.writer_ids = self.writer_ids
            client.records = self.records
            self.clients.append(client)
        self.next_client = cycle(self.clients)
        self.lock = Lock()

    def wait_ready(self):
        deadline = time.monotonic() + 90
        for client in self.clients:
            while True:
                try:
                    if client.call("/health", method="GET").get("status") == "ok":
                        break
                except benchmark.Failure:
                    pass
                if time.monotonic() >= deadline:
                    raise RuntimeError("a TextQ process did not start")
                time.sleep(0.25)
        self.records.clear()

    def call(self, *args, **kwargs):
        with self.lock:
            client = next(self.next_client)
        return client.call(*args, **kwargs)


def run():
    cluster = Cluster()
    cluster.wait_ready()
    index = "bench_" + secrets.token_hex(12)
    for mode, options in [
        ("loadAndSearch", ["--require-multiple-instances"]),
        ("readOnly", ["--search-only", index]),
    ]:
        args = benchmark.parse_args(["--url", "http://127.0.0.1:8200", *options])
        report = {
            "phase": mode,
            "index": index,
            "documents": args.documents,
            "expectedTotals": benchmark.cases(args.documents),
        }
        cluster.records.clear()
        with Meter.lock:
            Meter.counts.clear()
        benchmark.benchmark(cluster, report, args)
        with Meter.lock:
            report["emulator"] = dict(Meter.counts)
        report["requests"] = len(cluster.records)
        print(json.dumps(report, ensure_ascii=False, indent=2))
        if args.search_only:
            benchmark.require(report["requests"] == report["searchRequests"] + 1, "unexpected write")
            benchmark.require(report["emulator"].get("classB", 0) > 0, "expected GCS reads")
        else:
            benchmark.require(report["probeWriterProcesses"] == 4, "not all writers received the probe")
    for client in cluster.clients:
        benchmark.search(client, "/indexes/" + index, "", args.documents)
    print("All four instances agree on the document count.")


if __name__ == "__main__":
    ThreadingHTTPServer.request_queue_size = 128
    with ThreadingHTTPServer(("127.0.0.1", 4444), Meter) as server:
        Thread(target=server.serve_forever, daemon=True).start()
        try:
            run()
        finally:
            server.shutdown()
