#!/usr/bin/env python3
# Copyright (c) 2026 Metrum AI, Inc.
# SPDX-License-Identifier: Apache-2.0
import hashlib
import json
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch
import native_oci_reference as oci
import freeze_case
import selected_set
from build_role_test_fixture import bind, bind_variant
from execution_evidence import digest
from test_native_oci_reference import OciFixture


class FreezeCaseTests(unittest.TestCase):
    def test_gpu010_freeze_pins_variant_and_requires_missing_provenance(self):
        # Synthetic workflow/API and tokenizer-probe fixtures, not real preflight.
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            binary = root / 'binary'
            binary.write_text('#!/bin/sh\n# SYNTHETIC SHIPPED BUILD\nexit 0\n')
            binary.chmod(0o755)
            fixture = bind({'candidate_sha': 'a' * 40, 'candidate': {'path': str(binary), 'sha256': digest(binary)}}, root)
            bind_variant(fixture, root)
            sut = root / 'sut.json'
            sut.write_text(json.dumps({'host_os': 'Linux', 'memory_gb': 128, 'gpu': {'memory_gb': 48}}))
            catalog = root / 'catalog.csv'
            catalog.write_text('ID,Tier,Parallel group\nBC-GPU-010,RC-GPU,G4\n')
            selection = root / 'selection.json'
            selection.write_text(json.dumps({'candidate_sha': 'a' * 40, 'catalog_sha256': digest(catalog), 'selected': {'BC-GPU-010': ['core']}}))
            lane = root / 'lane.json'
            config = {'revision': 'b' * 40, 'tokenizer': {'path': str(binary), 'sha256': digest(binary)}}
            lane.write_text(json.dumps({'candidate_sha': 'a' * 40, 'candidate_binary_sha256': digest(binary),
                                       'baseline_binary_sha256': digest(binary), 'lanes': {'G4': config}}))
            args = SimpleNamespace(build_receipt=Path(fixture['build_receipt']['path']), selection=selection, catalog=catalog,
                case='BC-GPU-010', lane_manifest=lane, candidate=binary, baseline=binary, tokenizer=binary,
                tokenizer_revision='b' * 40, all_smi=binary, input=[], command_json=None,
                out=root / 'frozen.json', run_out=root / 'run')
            with patch.object(freeze_case.manifest_tool, 'load_manifest', return_value=({}, config)), patch('tokenizer_probe.probe'):
                frozen = freeze_case.freeze(args)
                self.assertEqual(frozen['candidate'], fixture['candidate'])
                self.assertEqual(frozen['feature_variant_tokenizer'], fixture['feature_variant_tokenizer'])
                self.assertIn(fixture['feature_variant_tokenizer']['path'], {item['path'] for item in frozen['inputs']})
                self.assertEqual(freeze_case.case_launcher.preflight(frozen), ['BC-GPU-010'])
                # Post-freeze tampering of a pinned provenance file still blocks.
                Path(frozen['feature_variant_tokenizer']['origin']['checksum']['path']).write_text('changed')
                with self.assertRaises(ValueError):
                    freeze_case.case_launcher.preflight(frozen)

    def test_freeze_records_independently_verified_oci_engine_reference(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            image = OciFixture(root / 'oci')
            reference = image.ref_path
            ref = image.reference
            binary = root / "candidate"
            binary.write_text("#!/bin/sh\nexit 0\n")
            binary.chmod(0o755)
            pin = freeze_case.pin(binary)
            fixture = bind({"candidate_sha": "a" * 40, "candidate": pin}, root)
            config = {"mode": "native", "model": "Qwen/Qwen3-8B", "revision": "b" * 40, "image": ref["image"],
                      "port": 8000, "proxy_port": 8001, "owner": "fixture", "evidence_link": "fixture",
                      "server_flags": ["--no-enable-prefix-caching", "--reasoning-parser", "qwen3"],
                      "prompt_sets": {"default": pin},
                      "native": {"engine": ref["engine"], "version": ref["distributions"]["vllm"]["version"], "source_revision": ref["source_revision"],
                                 "oci_reference": freeze_case.pin(reference)}}
            case = "BC-GPU-001"
            catalog = root / "catalog.csv"
            catalog.write_text(f"ID,Tier,Parallel group\n{case},RC-GPU,G1\n")
            selection = root / "selection.json"
            selection.write_text(json.dumps({"candidate_sha": "a" * 40, "catalog_sha256": digest(catalog),
                                             "selected": {case: ["core"]}}))
            lane = root / "lane.json"
            lane.write_text(json.dumps({"candidate_sha": "a" * 40, "candidate_binary_sha256": pin["sha256"],
                                        "baseline_binary_sha256": pin["sha256"], "lanes": {"G1": config}}))
            sut = root / "sut.json"
            sut.write_text(json.dumps({"host_os": "Linux", "memory_gb": 128, "gpu": {"memory_gb": 48}}))
            args = SimpleNamespace(build_receipt=Path(fixture["build_receipt"]["path"]), selection=selection,
                                   catalog=catalog, case=case, lane_manifest=lane, candidate=binary, baseline=binary,
                                   sut=sut, tokenizer=binary, tokenizer_revision="b" * 40, all_smi=binary, input=[],
                                   native_oci_layout=image.layout, command_json=None, out=root / "frozen.json", run_out=root / "run")
            with patch("tokenizer_probe.probe"):
                manifest = freeze_case.freeze(args)
            self.assertIn(config["native"]["oci_reference"], manifest["inputs"])
            self.assertEqual(manifest["native_oci_reference"],
                             {"image": ref["image"], "engine": ref["engine"], "platform": ref["platform"],
                              "sha256": digest(reference),
                              "bootstrap_sha256": hashlib.sha256(oci.bootstrap_descriptor(ref)).hexdigest()})

    def test_reviewed_stock_image_freezes_with_hashed_hooks(self):
        import native_oci_reference as oci
        reference = Path(__file__).with_name('references') / 'vllm-0.30.0-linux-amd64.json'
        ref = json.loads(reference.read_text())
        config = {'engine': ref['engine'], 'version': ref['distributions']['vllm']['version'],
                  'source_revision': ref['source_revision'], 'oci_reference': freeze_case.pin(reference)}
        self.assertEqual(oci.freeze_binding(ref['image'], config)['sha256'], oci.hashed(reference))
        hooks = ref['python_environment']['allowed_hooks']
        self.assertTrue(any(path.endswith('/distutils-precedence.pth') for path in hooks))
        self.assertTrue(any(path.endswith('/sitecustomize.py') for path in hooks))

    def test_freeze_and_complete_set_fail_closed(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            binary = root / "binary"
            binary.write_text("#!/bin/sh\n# Copyright (c) 2026 Metrum AI, Inc.\nexit 0\n")
            binary.chmod(0o755)
            sut = root / "sut.json"
            sut.write_text(json.dumps({"host_os": "Linux", "memory_gb": 128, "gpu": {"memory_gb": 48}}))
            selection = root / "selection.json"
            selection.write_text(json.dumps({"candidate_sha": "a" * 40, "selected": {"BC-GPU-001": ["core"]}}))
            catalog = root / "catalog.csv"
            catalog.write_text("ID,Tier,Parallel group\nBC-GPU-001,RC-GPU,G1\n")
            selection.write_text(json.dumps({"candidate_sha": "a" * 40, "catalog_sha256": digest(catalog),
                                             "selected": {"BC-GPU-001": ["core"]}}))
            lane = root / "lane.json"
            lane.write_text(json.dumps({"candidate_sha": "a" * 40, "candidate_binary_sha256": digest(binary), "baseline_binary_sha256": digest(binary)}))
            fixture = bind({'candidate_sha': 'a' * 40,
                            'candidate': {'path': str(binary), 'sha256': digest(binary)}}, root)
            probe = patch('tokenizer_probe.probe')
            probe.start()
            self.addCleanup(probe.stop)
            args = SimpleNamespace(build_receipt=Path(fixture['build_receipt']['path']), selection=selection, catalog=catalog, case="BC-GPU-001", lane_manifest=lane,
                candidate=binary, baseline=binary, tokenizer=binary, tokenizer_revision="b" * 40,
                all_smi=binary, input=[], command_json=None, out=root / "frozen.json", run_out=root / "run")
            with patch.object(freeze_case.manifest_tool, "load_manifest", return_value=({}, {"revision": "b" * 40})) as validation:
                frozen = freeze_case.freeze(args)
                validation.assert_called_once()
                self.assertIn("--out", frozen["cases"][args.case]["command"])
                self.assertGreater(len(frozen["inputs"]), 10)
                self.assertNotIn("sut", frozen)
                self.assertNotIn(str(sut), {item["path"] for item in frozen["inputs"]})
                with self.assertRaises(FileExistsError):
                    freeze_case.freeze(args)
                args.tokenizer_revision = "c" * 40
                with self.assertRaisesRegex(ValueError, "tokenizer revision"):
                    freeze_case.freeze(args)
                args.tokenizer_revision = "b" * 40
                custom = root / 'command.json'
                custom.write_text(json.dumps([str(binary)]))
                args.command_json = custom
                with self.assertRaisesRegex(ValueError, 'restricted'):
                    freeze_case.freeze(args)
                args.command_json = None
            index = root / "index.json"
            entries = [{"path": str(args.out), "sha256": digest(args.out)}]
            data = {"candidate_sha": "a" * 40, "selection_sha256": digest(selection), "catalog_sha256": digest(catalog), "manifests": entries}
            index.write_text(json.dumps(data))
            self.assertEqual(selected_set.load_set(selection, catalog, index)[0][0], args.case)
            data["manifests"] = []
            index.write_text(json.dumps(data))
            with self.assertRaisesRegex(ValueError, "missing"):
                selected_set.load_set(selection, catalog, index)
            data["manifests"] = entries + entries
            index.write_text(json.dumps(data))
            with self.assertRaisesRegex(ValueError, "duplicate"):
                selected_set.load_set(selection, catalog, index)
            data["manifests"] = entries
            index.write_text(json.dumps(data))
            args.out.write_text("modified")
            with self.assertRaisesRegex(ValueError, "hash mismatch"):
                selected_set.load_set(selection, catalog, index)


if __name__ == "__main__":
    unittest.main()
