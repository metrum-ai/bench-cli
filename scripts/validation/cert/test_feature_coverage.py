# Copyright (c) 2026 Metrum AI, Inc.
# SPDX-License-Identifier: Apache-2.0
"""Negative controls for the release feature coverage gate."""
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

import feature_coverage
import select_cases
import validate_results


class FeatureCoverageTests(unittest.TestCase):
    def setUp(self):
        self.issue = {"number": 17, "state": "closed", "labels": ["enhancement"]}
        self.milestone = {"release": "v2.0.0", "issues": [self.issue]}
        self.real = "BC-LIVE-001"
        self.mock = "BC-MODE-001"
        self.rows = validate_results.load_catalog(validate_results.REPO / "docs/RELEASE_CERTIFICATION_CATALOG.csv")
        self.mapping = {"runtime": "vLLM", "image": "vllm/vllm-openai@sha256:" + "a" * 64,
                        "criteria": "Observe a real response and verify the session metric."}
        self.feature = {"surface": "session", "cases": {self.real: self.mapping}}
        self.coverage = {"release": "v2.0.0", "features": {"17": self.feature}}
        self.selected = {self.real, self.mock}

    def check(self):
        feature_coverage.check("v2.0.0", self.milestone, self.coverage, self.rows, self.selected)

    def test_missing_mapping(self):
        del self.coverage["features"]["17"]
        with self.assertRaisesRegex(ValueError, "unmapped milestone issues: #17"):
            self.check()

    def test_closed_unlabelled_issue_cannot_be_omitted(self):
        self.issue["labels"] = []
        self.coverage["features"] = {}
        with self.assertRaisesRegex(ValueError, "unmapped milestone issues: #17"):
            self.check()

    def test_open_issue_requires_reviewed_deferral(self):
        self.issue.update(state="open", labels=[])
        with self.assertRaisesRegex(ValueError, "open milestone issues require reviewed deferral: #17"):
            self.check()
        disposition = {"reviewer": "release-review", "reason": "Removed from the target release."}
        self.coverage["features"]["17"] = {"exemption": disposition}
        with self.assertRaisesRegex(ValueError, "reviewed deferral"):
            self.check()
        self.coverage["features"]["17"] = {"deferral": disposition}
        self.check()
        for key in ("reviewer", "reason"):
            with self.subTest(key=key):
                self.coverage["features"]["17"] = {"deferral": dict(disposition, **{key: ""})}
                with self.assertRaisesRegex(ValueError, key):
                    self.check()
        self.issue["state"] = "closed"
        self.coverage["features"]["17"] = {"deferral": disposition}
        with self.assertRaisesRegex(ValueError, "reviewed exemption"):
            self.check()

    def test_unselected_mapped_case(self):
        self.selected.remove(self.real)
        with self.assertRaisesRegex(ValueError, "unselected"):
            self.check()

    def test_mock_engine_mapping(self):
        self.feature["cases"] = {self.mock: self.mapping}
        with self.assertRaisesRegex(ValueError, "requires a live server"):
            self.check()
        self.feature["surface"] = "harness"
        self.issue["labels"].append("kv-cache")
        with self.assertRaisesRegex(ValueError, "requires a live server"):
            self.check()

    def test_measurement_labels_require_live_coverage(self):
        self.feature["surface"] = "client"
        self.feature["cases"] = {self.mock: dict(self.mapping, runtime="dummy-model-server", image=None)}
        for label in ("measurement", "metrics", "telemetry"):
            with self.subTest(label=label):
                self.issue["labels"] = [label]
                with self.assertRaisesRegex(ValueError, "requires a live server"):
                    self.check()

    def test_cpu_and_live_mapping(self):
        self.feature["cases"][self.mock] = dict(self.mapping, runtime="dummy-model-server", image=None)
        self.check()

    def test_exemption_requires_review_and_reason(self):
        exemption = {"reason": "Only the release notes changed."}
        self.coverage["features"]["17"] = {"exemption": exemption}
        with self.assertRaisesRegex(ValueError, "reviewer"):
            self.check()
        exemption["reviewer"] = "release-review"
        self.check()
        exemption["reason"] = " "
        with self.assertRaisesRegex(ValueError, "reason"):
            self.check()

    def test_live_case_requires_image_digest(self):
        self.mapping["image"] = "vllm/vllm-openai:latest"
        with self.assertRaisesRegex(ValueError, "digest-pinned"):
            self.check()

    def test_current_release_files_and_selection_replay(self):
        root = validate_results.REPO
        catalog = root / "docs/RELEASE_CERTIFICATION_CATALOG.csv"
        release = root / "docs/releases/v1.10.0"
        sha = "a" * 40
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "selection.json"
            selection = select_cases.make_selection(self.rows, select_cases.catalog_hash(catalog),
                                                    sha, 0.3, 3, [], [])
            path.write_text(json.dumps(selection))
            command = [sys.executable, feature_coverage.__file__, "--release", "v1.10.0",
                       "--candidate-sha", sha, "--selection", str(path), "--catalog", str(catalog),
                       "--milestone", str(release / "milestone.json"),
                       "--coverage", str(release / "feature-coverage.json")]
            # Exercise the open-issue control against a copy of the reviewed export.
            opened = feature_coverage.read(release / "milestone.json")
            for issue in opened["issues"]:
                if issue["number"] in (490, 491, 572):
                    issue["state"] = "open"
            open_path = Path(tmp) / "open.json"
            open_path.write_text(json.dumps(opened))
            command[command.index("--milestone") + 1] = str(open_path)
            result = subprocess.run(command, capture_output=True, text=True)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("open milestone issues require reviewed deferral: #490, #491, #572", result.stderr)

            # Omit each open, unlabelled issue from the actual release manifest in turn.
            coverage = feature_coverage.read(release / "feature-coverage.json")
            changed = Path(tmp) / "coverage.json"
            command[-1] = str(changed)
            for number in ("490", "491", "572"):
                with self.subTest(number=number):
                    features = coverage["features"].copy()
                    del features[number]
                    changed.write_text(json.dumps(dict(coverage, features=features)))
                    result = subprocess.run(command, capture_output=True, text=True)
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn(f"unmapped milestone issues: #{number}", result.stderr)

            command[-1] = str(release / "feature-coverage.json")
            command[command.index("--milestone") + 1] = str(release / "milestone.json")
            result = subprocess.run(command, capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            del selection["selected"][self.real]
            path.write_text(json.dumps(selection))
            result = subprocess.run(command, capture_output=True, text=True)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("selection does not match", result.stderr)
