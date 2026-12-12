# Copyright (c) 2026 Metrum AI, Inc.
# SPDX-License-Identifier: Apache-2.0
"""Comparison-side validation of a portable native run against committed inputs."""
import json
from pathlib import Path
import tempfile
import unittest

import execution_evidence
import native_binding
import native_venv
import result_writer


class ComparisonTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.evidence = self.root / "evidence"
        self.evidence.mkdir()
        lock = native_binding.LOCKS / "vllm-0.30.0-cp312-linux-x86_64.txt"
        self.binding = native_binding.freeze_runtime({"engine": "vllm", "version": "0.30.0", "python_version": "3.12.12",
            "lock": {"path": str(lock), "sha256": execution_evidence.digest(lock)}})
        self.source = {**self.binding, "wheel_records_sha256": "1" * 64, "python": "/run/test/venv/bin/python",
                       "executable": "/run/test/venv/bin/vllm", "installed_distributions": native_venv.locked_packages(lock)}
        self.case = "BC-GPU-001"
        self.freeze = self.evidence / "native-freeze.json"
        self.freeze.write_text(json.dumps({"native_runtime": self.binding, "candidate_sha": "a" * 40, "cases": {self.case: {}}}))
        (self.evidence / "cleanup-verified.json").write_text('{"cleanup":"verified"}')
        self.generations = ["primary-0001", "primary-0002", "second-0001", "vlm-0001", "exporter-0001"]

    def bundle(self):
        inventory = []
        for port, generation in enumerate(self.generations, 8000):
            row = {"generation": generation, "owner": "f" * 32, "port": port}
            source = {"binary_sha256": "c" * 64} if generation.startswith("exporter") else self.source
            cleanup = {"owner":row["owner"], "port":port, "listening":False, "owned_processes":[], "cleanup":"verified"}
            for kind, value in (("provenance", source), ("cleanup", cleanup)):
                path = self.evidence / f"{generation}-native-{kind}.json"
                path.write_text(json.dumps(value))
                row[f"{kind}_sha256"] = execution_evidence.digest(path)
            inventory.append(row)
        (self.evidence / "server-stop.txt").write_text(json.dumps({"mode":"native", "servers":inventory}))
        key = "evidence/native-freeze.json"
        record = {"ID": self.case, "candidate_sha": "a"*40, "versions": {}, "evidence_paths": [key],
                  "input_hashes":{"native_lock":self.binding["lock_sha256"], "native_freeze":execution_evidence.digest(self.freeze)}}
        record = result_writer.with_native_receipts(self.root, record)
        record["output_hashes"] = {p: execution_evidence.digest(self.root / p) for p in record["evidence_paths"]}
        return record

    def test_committed_runtime_required_for_each_inference_generation(self):
        record = self.bundle()
        native_binding.check_result(self.root, record)
        for generation in self.generations[:-1]:
            with self.subTest(generation=generation):
                original = record["versions"]["native_servers"][generation]
                record["versions"]["native_servers"][generation] = {**original, "lock_sha256":"e"*64}
                with self.assertRaisesRegex(ValueError, "differs from verified receipts"):
                    native_binding.check_result(self.root, record)
                record["versions"]["native_servers"][generation] = original

    def test_foreign_engine_interpreter_inventory_and_lock_fail(self):
        for field, value in (("version","99"), ("interpreter_sha256","b"*64), ("lock_sha256","a"*64),
                             ("python","python"), ("installed_distributions",{**self.source["installed_distributions"],"extra":"1.0"})):
            with self.subTest(field=field), self.assertRaises(ValueError):
                native_binding.check_generation(self.binding, {**self.source, field:value})

    def test_missing_freeze_or_changed_lock_is_rejected(self):
        record = self.bundle()
        record["input_hashes"]["native_lock"] = "0"*64
        with self.assertRaisesRegex(ValueError, "frozen runtime"):
            native_binding.check_result(self.root, record)
        self.freeze.unlink()
        with self.assertRaises(OSError):
            native_binding.check_result(self.root, record)
