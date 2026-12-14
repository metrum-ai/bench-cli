# Copyright (c) 2026 Metrum AI, Inc.
# SPDX-License-Identifier: Apache-2.0
"""BC-PARQUET-001: compare fresh benchmark outputs with an independent reader."""
import argparse
import csv
import datetime
import hashlib
import json
from pathlib import Path
import re
import os
import subprocess
import tempfile
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from threading import Thread



ROOT = Path(__file__).resolve().parents[3]
CONTRACTS = ROOT / "external-docs/static/schemas/parquet"


# Keep these immutable for a published version; a changed physical schema needs a new entry.
COLUMN_HASHES = {
    ('analytics', 'metrum-ai-bench-cli.analytics.v1'): '87169f2895ffb19daeecc52917e3ac4291231e4ea96c36151b09e440df102e37',
    ('cross_run', 'metrum-ai-bench-cli.cross-run.v1'): '7ec6ddbfc8ef2a8feb5773c59a27c57769521ad3ff5558d1a0adb3856d3bb953',
    ('provenance', 'metrum-ai-bench-cli.provenance.v1'): 'b783622fe084bdee06bf998a9bad5044145e52d357cd28aff459af14bab3dcdc',
    ('request', 'metrum-ai-bench-cli.request.v5'): '606682f21390d0ae7308518a720d632ff6d1580fe5f4b744b34b0bce818ba535',
    ('sse_trace', 'metrum-ai-bench-cli.sse-trace.v1'): '421563b4aade4ce7d0488ef45562f0d88562f2e53a0315373b99a0886b259bbe',
    ('strategic_points', 'metrum-ai-bench-cli.strategic.v3'): '7d7b180bdd13e4dc06e405c0826cbcc70885d64dd7945f1976883916c9e0653a',
    ('strategic_report', 'metrum-ai-bench-cli.strategic.v3'): 'd0903f1c915459d5f132e1f6d5ece25cf2fdce12c5aa9554defb71349397b580',
    ('strategic_requests', 'metrum-ai-bench-cli.strategic.v3'): '598bf84e72b3313d2afb9c7b9c8452749c48a353da0e7ba384c79c5e27b6f715',
    ('summary', 'metrum-ai-bench-cli.summary.v5'): 'd0f55b598074b19222de4fb21eadb94274e9ad63bf2fbc360e7a1cc69ecd1c10',
    ('sut', 'metrum-ai-bench-cli.summary.v5'): 'f75ed7a400bbdb99eca44c7a14d86a434e877f38392c36f8b1c6a3a736a3bdb9',
    ('telemetry', 'metrum-ai-bench-cli.telemetry.v3'): '90b2392680247a2be3af155ec0071c6bb069a46bbf1204950901c03d7adac6e6',
}


def check_contracts():
    for path in CONTRACTS.glob("*.json"):
        contract = json.loads(path.read_text())
        key = (contract["table"], contract["schema_version"])
        canonical = json.dumps(contract["columns"], sort_keys=True, separators=(",", ":"))
        assert hashlib.sha256(canonical.encode()).hexdigest() == COLUMN_HASHES[key], key


def query(sql, path):
    literal = "'" + str(path).replace("'", "''") + "'"
    command = [os.environ.get("DUCKDB_BIN", "duckdb"), "-json", "-c",
               sql.replace("?", literal)]
    result = subprocess.run(command, capture_output=True, text=True, check=True)
    return json.loads(result.stdout or "[]")


def lines(path):
    return [json.loads(line) for line in path.read_text().splitlines()]


def comparable(value, kind):
    if value is None:
        return None
    if kind == "json":
        return json.loads(value) if isinstance(value, (bytes, str)) else value
    if kind == "timestamp":
        if isinstance(value, str):
            return datetime.datetime.fromisoformat(value.replace("Z", "+00:00"))
    if kind == "unix_ns_as_timestamp" and not isinstance(value, datetime.datetime):
        if isinstance(value, str) and not value.isdigit():
            return datetime.datetime.fromisoformat(value)
        epoch = datetime.datetime(1970, 1, 1, tzinfo=datetime.timezone.utc)
        return epoch + datetime.timedelta(microseconds=int(value) // 1000)
    if kind == "boolean" and isinstance(value, str):
        return {"true": True, "false": False}[value]
    if kind == "int64":
        return int(value)
    if kind == "double":
        return float(value)
    return value


def compare(output, table, modality, run_id, expected):
    contract = json.loads((CONTRACTS / f"{table}.json").read_text())
    file = output / table / f"modality={modality}" / f"run_id={run_id}" / "part-0.parquet"
    version = query("SELECT decode(key) AS k, decode(value) AS v FROM parquet_kv_metadata(?)", file)
    assert {r["k"]: r["v"] for r in version}["schema_version"] == contract["schema_version"]
    physical = {"timestamp": "INT64", "unix_ns_as_timestamp": "INT64", "int64": "INT64",
                "string": "BYTE_ARRAY", "json": "BYTE_ARRAY", "boolean": "BOOLEAN", "double": "DOUBLE"}
    fields = query("SELECT name, type, repetition_type, converted_type, logical_type FROM parquet_schema(?) WHERE type IS NOT NULL", file)
    assert {f["name"] for f in fields} == set(contract["columns"])
    for field in fields:
        spec = contract["columns"][field["name"]]
        assert field["type"] == physical[spec["type"]], field
        assert field["repetition_type"] == ("OPTIONAL" if spec["nullable"] else "REQUIRED"), field
        annotation = {"timestamp":"TIMESTAMP_MICROS", "unix_ns_as_timestamp":"TIMESTAMP_MICROS",
                      "json":"JSON", "string":"UTF8"}.get(spec["type"])
        assert field["converted_type"] == annotation, field
    rows = query("SELECT * FROM read_parquet(?, hive_partitioning=false)", file)
    assert rows and set(rows[0]) == set(contract["columns"]), table
    assert len(rows) == len(expected), (table, len(rows), len(expected))
    if rows and "seq" in rows[0]:
        rows.sort(key=lambda x: int(x["seq"]))
        expected.sort(key=lambda x: int(x["seq"]))
    for row, reference in zip(rows, expected):
        reference = dict(reference, run_id=run_id)
        assert set(reference) <= row.keys(), (table, reference.keys() - row.keys())
        for key, column in contract["columns"].items():
            actual = comparable(row[key], column["type"])
            original = reference.get(key)
            if table == "strategic_requests" and column["nullable"] and original == "":
                original = None
            wanted = comparable(original, column["type"])
            assert actual == wanted, (table, key, actual, wanted)


class Metrics(BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.end_headers()
        self.wfile.write(b'# TYPE test_load gauge\ntest_load{gpu="0"} 1.25\n')

    def log_message(self, *_):
        pass


def exercise(work, dummy, bindir):
    output = work / "lake"
    args_file = work / "output.yaml"
    args_file.write_text(f'output_format: parquet\noutput_dir: {output}\n')
    metrics = ThreadingHTTPServer(("127.0.0.1", 0), Metrics)
    thread = Thread(target=metrics.serve_forever)
    thread.start()
    try:
        test_runs(work, output, args_file, metrics.server_port, dummy, bindir)
    finally:
        metrics.shutdown()
        metrics.server_close()
        thread.join()


def test_runs(work, output, args_file, metric_port, dummy, bindir):
    telemetry = work / "metrics.yaml"
    telemetry.write_text(f'sources:\n  - name: test\n    url: http://127.0.0.1:{metric_port}/metrics\n    interval_ms: 100\n    include: ["^test_load$"]\n')
    server = subprocess.Popen([dummy, "-port", "0"], stderr=subprocess.PIPE, text=True)
    try:
        stamp = server.stderr.readline()
        port = re.search(r"listening on :(\d+)", stamp)
        assert port, stamp
        url = f"http://127.0.0.1:{port[1]}/v1/chat/completions"
        sut = ROOT / "examples/sut.example.json"
        shared = ["--url", url, "--api-key", "dummy", "--model", "mock", "--streaming",
                  "--max-tokens", "8", "--warmup-requests", "0", "--sut", sut,
                  "--output-config", args_file, "--telemetry", telemetry]
        for number in range(2):
            data = work / f"llm-{number}.jsonl"
            ndjson = work / f"llm-{number}.ndjson"
            subprocess.run([bindir / "metrum-ai-bench-cli-llm", *shared, "--scenario", "parquet",
                            "--prompts", ROOT / "test-data/llm-hi.jsonl", "--mode", "chat",
                            "--num-requests", "2", "--concurrency", "1", "--data-log", data,
                            "--ndjson", ndjson, "--sse-trace-first-n", "1"], cwd=work, check=True)
            *records, summary = lines(data)
            run = records[0]["run_id"]
            assert len(records) == 2 and summary["attempted"] == 2
            compare(output, "request", "llm", run, records)
            compare(output, "summary", "llm", run, [summary])
            compare(output, "sut", "llm", run, [summary["sut"]])
            compare(output, "sse_trace", "llm", run, lines(Path(f"{data}.sse-trace.jsonl")))
            samples = [row for row in lines(ndjson) if row["kind"] == "telemetry"]
            assert samples
            compare(output, "telemetry", "llm", run, samples)
            prov_file = output / "provenance" / "modality=llm" / f"run_id={run}" / "part-0.parquet"
            sha = query("SELECT git_sha FROM read_parquet(?)", prov_file)[0]["git_sha"]
            assert isinstance(sha, str) and re.fullmatch("[a-f0-9]{40}", sha), sha
            assert sha == summary["environment"]["git_sha"]
            compare(output, "provenance", "llm", run, [{
                "tool_version": summary["environment"]["package_version"], "git_sha": sha,
                "schema_versions": [records[0]["schema_version"], summary["schema_version"],
                                    lines(ndjson)[0]["schema_version"], "metrum-ai-bench-cli.sse-trace.v1"],
                "model": summary["environment"]["server_model"],
                "endpoint": sorted({r["endpoint"] for r in records}),
                "started_at": min(r["started_at"] for r in records),
                "completed_at": max(r["completed_at"] for r in records),
            }])
        pattern = str(output / "request" / "*" / "*" / "*.parquet")
        groups = query("SELECT modality, count(DISTINCT run_id) AS runs, count(*) AS n FROM read_parquet(?, hive_partitioning=true) GROUP BY modality", pattern)
        assert groups == [{"modality":"llm","runs":2,"n":4}], groups
        ndjson = work / "strategic.ndjson"
        csv_path = work / "strategic.csv"
        run = subprocess.run([bindir / "metrum-ai-bench-cli-strategic", *shared,
                              "--sweep", "1", "--requests-per-stage", "2", "--ndjson", ndjson,
                              "--csv", csv_path], cwd=work, stdout=subprocess.PIPE, check=True)
        report = json.loads(run.stdout)
        run_id = lines(ndjson)[0]["run_id"]
        compare(output, "strategic_report", "chat", run_id, [report])
        compare(output, "strategic_points", "chat", run_id, report["points"])
        with csv_path.open() as stream:
            compare(output, "strategic_requests", "chat", run_id, list(csv.DictReader(stream)))
        sweep = work / "sweep.json"
        sweep.write_bytes(run.stdout)
        manifest = work / "analytics.json"
        manifest.write_text(json.dumps({"runs": [{"strategic_report": str(sweep), "requests_csv": str(csv_path),
                                                   "telemetry": str(ndjson), "context":{"reasoning_enabled":False, "cache_hit_share":0.0}}]}))
        analysis = subprocess.run([bindir / "metrum-ai-bench-cli", "analytics", "--manifest", manifest,
                                   "--output-format", "parquet", "--output-dir", output],
                                  cwd=work, stdout=subprocess.PIPE, check=True)
        document = json.loads(analysis.stdout)
        assert len(document["points"]) == len(report["points"]) and document["points"][0]["run_id"] == run_id
        compare(output, "analytics", "analytics", document["run_id"], [document])
        data = work / "cross-run.jsonl"
        subprocess.run([bindir / "metrum-ai-bench-cli", "llm", *shared, "--runs", "2",
                        "--scenario", "cross-run", "--prompts", ROOT / "test-data/llm-hi.jsonl",
                        "--mode", "chat", "--num-requests", "1", "--concurrency", "1",
                        "--data-log", data, "--ndjson", work / "cross.ndjson"], cwd=work, check=True)
        *members, aggregate = lines(data)
        aggregate["member_run_ids"] = [r["config"]["run_id"] for r in members
                                       if r["schema_version"].endswith(".summary.v5")]
        cross, = (output / "cross_run" / "modality=llm").glob("run_id=*")
        compare(output, "cross_run", "llm", cross.name.split("=", 1)[1], [aggregate])
        # Cover each standalone binary and its modality-specific request and summary fields.
        (work / "test-data").symlink_to(ROOT / "test-data", target_is_directory=True)
        for modality, endpoint, flags in [
            ("vlm", url, ["--streaming", "--prompts", ROOT / "test-data/vlm/prompts.jsonl", "--max-tokens", "8"]),
            ("asr", f"http://127.0.0.1:{port[1]}/v1/audio/transcriptions",
             ["--input", ROOT / "test-data/asr/input.jsonl", "--ground-truth", ROOT / "test-data/asr/truth.jsonl", "--response-format", "json"]),
            ("imagegen", f"http://127.0.0.1:{port[1]}/v1",
             ["--prompt", "test image", "--size", "64x64", "--artifact-dir", work / "images", "--response-format", "b64_json"]),
        ]:
            data = work / f"{modality}.jsonl"
            subprocess.run([bindir / f"metrum-ai-bench-cli-{modality}", *flags, "--url", endpoint,
                            "--api-key", "dummy", "--model", "mock", "--output-config", args_file,
                            "--num-requests", "1", "--concurrency", "1", "--scenario", "parquet",
                            "--data-log", data, "--fail-on-error"], cwd=work, check=True)
            request, summary = lines(data)
            compare(output, "request", modality, request["run_id"], [request])
            compare(output, "summary", modality, request["run_id"], [summary])
    finally:
        server.terminate()
        server.wait(timeout=10)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--dummy", required=True, type=Path)
    parser.add_argument("--bin-dir", required=True, type=Path)
    args = parser.parse_args()
    check_contracts()
    with tempfile.TemporaryDirectory() as directory:
        exercise(Path(directory), args.dummy.resolve(), args.bin_dir.resolve())
