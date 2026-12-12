#!/usr/bin/env python3
# Copyright (c) 2026 Metrum AI, Inc.
# SPDX-License-Identifier: Apache-2.0
"""Write one atomic case record with provenance; never infer PASS from exit code."""
import argparse
import json
import os
import re
import tempfile
from pathlib import Path
from execution_evidence import enrich, require_python

CASE = re.compile(r"BC-[A-Z]+-[0-9]{3}\Z")
SHA = re.compile(r"[0-9a-f]{40}\Z")


def write_record(root, record):
    require_python()
    root = Path(root).resolve()
    # The lane-level attempt number is supplied by the operator for an
    # unchanged rerun; never overwrite an earlier attempt directory.
    attempt = os.environ.get("CERT_ATTEMPT")
    if attempt is not None:
        if not re.fullmatch(r"[1-9][0-9]*", attempt):
            raise ValueError("CERT_ATTEMPT must be a positive integer")
        record = {**record, "attempt": int(attempt)}
    case = record.get("ID", "")
    if not CASE.fullmatch(case) or record.get("result") not in ("PASS", "FAIL"):
        raise ValueError("invalid case ID or result")
    if not SHA.fullmatch(str(record.get("candidate_sha", ""))):
        raise ValueError("invalid candidate commit SHA")
    if record["result"] == "PASS":
        for key in ("observed_values", "thresholds", "versions"):
            if not isinstance(record.get(key), dict) or not record[key]:
                raise ValueError(f"PASS requires nonempty {key}")
        for key in ("owner", "evidence_link", "start_utc", "end_utc", "gpu_class", "driver"):
            if not isinstance(record.get(key), str) or not record[key].strip():
                raise ValueError(f"PASS requires {key}")
        if not isinstance(record.get("attempt"), int) or isinstance(record["attempt"], bool) or record["attempt"] < 1:
            raise ValueError("PASS requires a positive attempt number")
        if not record.get("evidence_paths"):
            raise ValueError("PASS requires evidence")
    for item in record.get("evidence_paths", []):
        if not isinstance(item, str) or not item:
            raise ValueError("invalid evidence path")
        evidence = (root / item).resolve()
        if not evidence.is_relative_to(root) or not evidence.is_file():
            raise ValueError("evidence path does not resolve inside the run directory")
    directory = root / "results"
    native_pending = root / "native-state/pending"
    native_run = ((root / "native-state").is_dir() or (root / "evidence/primary-0001-native-provenance.json").is_file()
                  or os.environ.get("CERT_MODE") == "native")
    record = enrich(root, record)
    if record["result"] == "PASS" and native_run:
        if not (root / "evidence/cleanup-verified.json").is_file():
            # Publish a native PASS only after all servers have been stopped.
            directory = native_pending
        else:
            record = with_native_receipts(root, record)
            from execution_evidence import digest
            record["output_hashes"].update({name: digest(root / name) for name in record["evidence_paths"]
                                            if name not in record["output_hashes"]})
    directory.mkdir(exist_ok=True)
    target = directory / (case + ".json")
    if target.exists():
        raise FileExistsError("refusing to overwrite an existing case result")
    content = json.dumps(record, indent=2, sort_keys=True, allow_nan=False) + "\n"
    fd, temporary = tempfile.mkstemp(prefix=".result-", dir=directory)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as stream:
            stream.write(content)
            stream.flush()
            os.fsync(stream.fileno())
        # Hard-link gives atomic publication without silently replacing existing results.
        os.link(temporary, target)
    finally:
        os.unlink(temporary)
    return target


def with_native_receipts(root, record):
    evidence = root / "evidence"
    if json.loads((evidence / "cleanup-verified.json").read_text()) != {"cleanup": "verified"}:
        raise ValueError("native cleanup marker missing")
    receipt = json.loads((evidence / "server-stop.txt").read_text())
    if receipt.get("mode") != "native" or not receipt.get("servers"):
        raise ValueError("native server cleanup evidence missing")
    from execution_evidence import digest
    servers = {}
    paths = set(record["evidence_paths"]) | {"evidence/cleanup-verified.json", "evidence/server-stop.txt"}
    freeze_path = evidence / "native-freeze.json"
    if not freeze_path.is_file():
        raise ValueError("missing retained native runtime freeze")
    binding = json.loads(freeze_path.read_bytes())["native_runtime"]
    from native_binding import check_generation
    for server in receipt["servers"]:
        generation = server["generation"]
        if not re.fullmatch(r"(primary|second|vlm|exporter)-[0-9]{4}", generation) or generation in servers:
            raise ValueError("invalid native server generation")
        for kind in ("provenance", "cleanup"):
            path = evidence / f"{generation}-native-{kind}.json"
            if digest(path) != server[f"{kind}_sha256"]:
                raise ValueError(f"native {kind} evidence changed")
            paths.add(str(path.relative_to(root)))
        cleanup = json.loads((evidence / f"{generation}-native-cleanup.json").read_text())
        if (cleanup.get("cleanup") != "verified" or cleanup.get("owner") != server["owner"]
                or cleanup.get("port") != server["port"] or cleanup.get("owned_processes") != []
                or cleanup.get("listening") is not False):
            raise ValueError(f"native process or port cleanup incomplete for {generation}")
        source = json.loads((evidence / f"{generation}-native-provenance.json").read_text())
        if not generation.startswith("exporter-"):
            check_generation(binding, source)
        servers[generation] = source
    if not any(key.startswith("primary-") for key in servers):
        raise ValueError("native inference server evidence missing")
    return {**record, "evidence_paths": sorted(paths),
            "versions": {**record["versions"], "native_servers": servers}}


def publish_native(root):
    """Extend each measured record with teardown evidence after independent verification."""
    from execution_evidence import digest
    pending = root / "native-state/pending"
    for path in sorted(pending.glob("BC-*.json")):
        record = json.loads(path.read_text())
        for name, expected in record["output_hashes"].items():
            if digest(root / name) != expected:
                raise ValueError(f"measured evidence changed before cleanup: {name}")
        record = with_native_receipts(root, record)
        record["output_hashes"].update({name: digest(root / name) for name in record["evidence_paths"]
                                        if name not in record["output_hashes"]})
        target = root / "results" / path.name
        staged = path.with_suffix(".complete")
        with staged.open("x") as stream:
            json.dump(record, stream, indent=2, sort_keys=True, allow_nan=False)
            stream.write("\n")
        os.link(staged, target)
        staged.unlink()
        path.unlink()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", type=Path, required=True)
    choices = parser.add_mutually_exclusive_group(required=True)
    choices.add_argument("--record", type=Path)
    choices.add_argument("--publish-native", action="store_true")
    args = parser.parse_args()
    try:
        if args.publish_native:
            publish_native(args.out)
            return 0
        record = json.loads(args.record.read_text(encoding="utf-8"))
        write_record(args.out, record)
        return 0
    except (OSError, ValueError, TypeError) as exc:
        parser.exit(1, f"result write failed: {exc}\n")


if __name__ == "__main__":
    raise SystemExit(main())
