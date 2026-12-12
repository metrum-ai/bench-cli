#!/usr/bin/env python3
# Copyright (c) 2026 Metrum AI, Inc.
# SPDX-License-Identifier: Apache-2.0
import copy
import json
import os
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch
import case_launcher
from build_role_test_fixture import bind
from execution_evidence import digest


class CaseLauncherTests(unittest.TestCase):
    def test_pins_and_preflight_fields(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            binary = root / "binary"
            binary.write_text("#!/bin/sh\nexit 0\n")
            binary.chmod(0o755)
            sut = root / "sut.json"
            sut.write_text(json.dumps({"host_os": "Linux", "memory_gb": 128, "gpu": {"memory_gb": 48}}))
            def pin(path):
                return {"path": str(path), "sha256": digest(path)}
            manifest = {"candidate_sha": "a" * 40, "candidate": pin(binary),
                        "all_smi": pin(binary), "tokenizer": {**pin(binary), "revision": "b" * 40},
                        "cases": {"BC-GPU-001": {"launcher": pin(binary), "out": str(root / "attempt"),
                                                    "command": [str(binary), "--out", str(root / "attempt")]}}}
            bind(manifest, root)
            with patch.object(case_launcher.subprocess, "run") as run, patch('tokenizer_probe.probe'):
                self.assertEqual(case_launcher.preflight(manifest), ["BC-GPU-001"])
                run.assert_called_once()
            guarded = copy.deepcopy(manifest)
            guarded["cases"] = {"BC-GPU-010": manifest["cases"]["BC-GPU-001"]}
            with patch.object(case_launcher.subprocess, "run"), patch("tokenizer_probe.probe", side_effect=ValueError("missing tokenizer capability")) as probe:
                with self.assertRaisesRegex(ValueError, "missing tokenizer capability"):
                    case_launcher.preflight(guarded)
                probe.assert_called_once_with(Path(manifest['tokenizer_validation']['path']).resolve(), str(binary))
            with patch.object(case_launcher.subprocess, 'run'), patch('tokenizer_probe.probe'):
                with self.assertRaisesRegex(ValueError, 'frozen feature-variant binding required'):
                    case_launcher.preflight(guarded)
            with self.assertRaisesRegex(ValueError, "operator-written"):
                case_launcher.preflight({**manifest, "sut": pin(sut)})
            for field in ("all_smi", "tokenizer", "candidate"):
                invalid = copy.deepcopy(manifest)
                invalid[field]["sha256"] = "0" * 64
                with self.assertRaisesRegex(ValueError, "hash mismatch"):
                    case_launcher.preflight(invalid)
            invalid = copy.deepcopy(manifest)
            invalid["tokenizer"]["revision"] = "main"
            with self.assertRaisesRegex(ValueError, "revision"):
                case_launcher.preflight(invalid)


    def test_sut_setup_and_evidence(self):
        from freeze_case import pin
        from execution_evidence import enrich
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            sut = {"memory_gb": 16, "gpu": {"memory_gb": 8}, "host_os": "Linux",
                   "model": {}, "field_provenance": {"host_os": "observed"}}
            generator = root / "generator"
            generator.write_text("#!/bin/sh\n[ \"$1 $2 $3 $4\" = 'sut init --probe --output' ] || exit 1\n"
                                 + "echo '" + json.dumps(sut) + "' > \"$5\"\n")
            generator.chmod(0o755)
            lane = root / "lane.json"
            lane.write_text(json.dumps({"lanes": {"L1": {"model": "fixture", "revision": "b" * 40}}}))
            manifest = {"candidate_sha": "a" * 40, "lane": "L1", "lane_manifest": pin(lane),
                        "sut_generator": pin(generator), "candidate": pin(generator), "baseline": pin(generator)}
            with patch("tokenizer_probe.fixture_run", return_value=json.dumps(
                    {"schema_version": "bench.summary.v3", "sut": sut})) as probe:
                path = case_launcher.prepare_sut(manifest, root)
                self.assertEqual(probe.call_count, 2)
                for call in probe.call_args_list:
                    self.assertEqual(call.args[1], ["--sut", str(path), "--require-sut"])
            frozen = root / "manifest.json"
            frozen.write_text(json.dumps(manifest))
            env = {"CERT_SUT": str(path), "CERT_SUT_SHA256": digest(path), "CERT_CASE_ID": "BC-LIVE-001",
                   "CERT_INPUT_MANIFEST": str(frozen)}
            record = {"ID": "BC-LIVE-001", "result": "PASS", "candidate_sha": "a" * 40, "evidence_paths": []}
            with patch.dict(os.environ, env, clear=True):
                evidence = enrich(root, record)
                self.assertEqual(evidence["input_hashes"]["sut"], digest(root / "evidence/sut.json"))
                self.assertIn("evidence/sut.json", evidence["evidence_paths"])
                path.write_text("{}")
                with self.assertRaisesRegex(ValueError, "input changed"):
                    enrich(root, record)

    def test_prior_release_rejection_is_setup_failure(self):
        from freeze_case import pin
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            binary = root / "binary"
            binary.write_text("#!/bin/sh\nexit 0\n")
            binary.chmod(0o755)
            generator = root / "generator"
            generator.write_text("#!/bin/sh\necho '{\"model\":{}}' > \"$5\"\n")
            generator.chmod(0o755)
            out = root / "attempt"
            case = "BC-LIVE-001"
            manifest = {"candidate_sha": "a" * 40, "candidate": pin(binary), "baseline": pin(binary),
                        "lane": "L1", "cases": {case: {"out": str(out), "command": ["never-launched"]}}}
            bind(manifest, root, {"metrum-ai-bench-cli": generator})
            manifest["sut_generator"] = manifest["measured_binaries"][1]
            lane = root / "lane.json"
            lane.write_text(json.dumps({"lanes": {"L1": {"model": "fixture", "revision": "b" * 40}}}))
            manifest["lane_manifest"] = pin(lane)
            frozen = root / "frozen.json"
            frozen.write_text(json.dumps(manifest))
            for error in ("unknown field `name`", "invalid type: floating point"):
                with self.subTest(error=error):
                    run_out = out.with_name("attempt-" + error.split()[0])
                    manifest["cases"][case]["out"] = str(run_out)
                    frozen.write_text(json.dumps(manifest))
                    with patch("tokenizer_probe.fixture_run", side_effect=[
                            '{"schema_version":"bench.summary.v3","sut":{"model":{}}}', ValueError(error)]):
                        with self.assertRaisesRegex(ValueError, "baseline SUT setup failed"):
                            case_launcher.run_case(frozen, manifest, case)
                    record = json.loads((run_out / "results" / (case + ".json")).read_text())
                    self.assertEqual(record["infra_history"][0]["type"], "infra_failed")
                    self.assertIn(error, record["reason"])
                    self.assertIsNone(record["observed_values"]["request_count"])

    def test_failed_launch_writes_typed_record(self):
        import subprocess
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            launcher = root / "launcher"
            launcher.write_text("#!/bin/sh\nexit 143\n")
            launcher.chmod(0o755)
            def pin():
                return {"path": str(launcher), "sha256": digest(launcher)}
            out = root / "attempt"
            manifest = {"candidate_sha": "a" * 40, "candidate": pin(), "all_smi": pin(),
                        "tokenizer": pin(), "cases": {"BC-GPU-001": {"out": str(out), "launcher": pin(),
                        "command": [str(launcher), "--out", str(out)]}}}
            bind(manifest, root)
            frozen = root / "frozen.json"
            frozen.write_text(json.dumps(manifest))
            with self.assertRaises(subprocess.CalledProcessError):
                case_launcher.run_case(frozen, manifest, "BC-GPU-001")
            record = json.loads((out / "results/BC-GPU-001.json").read_text())
            self.assertEqual(record["result"], "FAIL")
            self.assertIsNone(record["observed_values"]["request_count"])
            self.assertEqual(record["infra_history"][0]["type"], "infra_interrupted")
            self.assertEqual(record["input_hashes"]["execution_manifest"], digest(frozen))
            with self.assertRaises(FileExistsError):
                case_launcher.run_case(frozen, manifest, "BC-GPU-001")


if __name__ == "__main__":
    unittest.main()
