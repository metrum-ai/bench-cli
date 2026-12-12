# Copyright (c) 2026 Metrum AI, Inc.
# SPDX-License-Identifier: Apache-2.0
"""Controller-side checks for portable native case evidence."""
import datetime as dt
import hashlib
import json
import os
import shutil
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import execution_evidence
import native_controller
import native_oci_reference as oci
import result_writer
import validate_results
from test_native_oci_reference import OciFixture


class ComparisonTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        root = Path(tmp.name)
        self.fx = OciFixture(root)
        self.out = root / 'offbox' / 'run'
        self.evidence = self.out / 'evidence'
        self.evidence.mkdir(parents=True)
        (self.out / 'results').mkdir()
        self.controller = root / 'independent'
        self.controller.mkdir()
        env = patch.dict(os.environ, {'CERT_NATIVE_CONTROLLER_RECEIPTS': str(self.controller),
                                      'CERT_NATIVE_OCI_LAYOUT': str(self.fx.layout)}, clear=True)
        env.start()
        self.addCleanup(env.stop)
        self.case = 'BC-GPU-001'
        self.lane = root / 'lane.json'
        self.lane.write_bytes(oci.encoded({'lanes': {'G1': {'image': self.fx.image, 'native': self.fx.config}}}))
        self.binding = oci.freeze_binding(self.fx.image, self.fx.config, self.fx.layout)
        self.freeze = self.evidence / 'native-freeze.json'
        self.freeze.write_bytes(oci.encoded({'cases': {self.case: {}}, 'lane': 'G1',
            'lane_manifest': {'path': str(self.lane), 'sha256': oci.hashed(self.lane)},
            'candidate_sha': 'a' * 40, 'native_oci_reference': self.binding}))
        native_controller.record_launch(self.case, self.freeze, {'id': 'real-allocation', 'image': self.fx.image},
                                        'id', 'image', self.controller)
        with patch.object(sys, 'path', [str(self.fx.site), *sys.path]):
            self.raw = oci.verify_files(self.fx.reference)

    def bundle(self, changed=None):
        servers = []
        for i, generation in enumerate(('primary-0001', 'primary-0002', 'second-0001', 'vlm-0001')):
            measured = dict(self.raw)
            if generation == changed:
                measured['allowed_hooks'] = {'/guest-added.pth': 'b' * 64}
            proof = {**measured, 'engine': 'vllm', 'version': self.fx.config['version'],
                     'source_revision': self.fx.config['source_revision'], 'reference_sha256': self.binding['sha256'],
                     'start_measurement_sha256': hashlib.sha256(oci.encoded(measured)).hexdigest()}
            cleanup = {'cleanup': 'verified', 'owner': 'a' * 32, 'port': 8900+i, 'owned_processes': [],
                       'listening': False, 'stop_measurement': measured}
            row = {'generation': generation, 'owner': cleanup['owner'], 'port': cleanup['port']}
            for kind, value in [('provenance', proof), ('cleanup', cleanup)]:
                path = self.evidence / (generation + '-native-' + kind + '.json')
                path.write_bytes(oci.encoded(value))
                row[kind + '_sha256'] = oci.hashed(path)
            servers.append(row)
        (self.evidence / 'server-stop.txt').write_bytes(oci.encoded({'mode': 'native', 'servers': servers}))
        (self.evidence / 'cleanup-verified.json').write_text('{"cleanup":"verified"}')
        record = {'ID': self.case, 'candidate_sha': 'a' * 40, 'result': 'PASS', 'attempt': 1,
                  'owner': 'fixture', 'evidence_link': 'fixture', 'observed_values': {'count': 1},
                  'thresholds': {'count': 1}, 'start_utc': '2025-01-01T00:00:00Z', 'end_utc': '2025-01-01T00:00:01Z',
                  'versions': {}, 'infra_history': [], 'evidence_paths': ['evidence/native-freeze.json'],
                  'input_hashes': {'native_oci_reference': self.binding['sha256'], 'native_freeze': oci.hashed(self.freeze),
                                   'native_controller': oci.hashed(self.controller / (self.case + '.json'))}}
        record = result_writer.with_native_receipts(self.out, record)
        record['output_hashes'] = {p: oci.hashed(self.out / p) for p in record['evidence_paths']}
        (self.out / 'results' / (self.case + '.json')).write_bytes(oci.encoded(record))
        return record

    def test_each_generation_is_compared_to_controller_reference(self):
        record = self.bundle()
        # Reporting on the comparison host has no access to guest input paths or raw layers.
        self.lane.unlink()
        self.fx.ref_path.unlink()
        os.environ.pop('CERT_NATIVE_OCI_LAYOUT')
        self.assertEqual(execution_evidence.report_rows(self.out), [record])
        for generation in record['versions']['native_servers']:
            with self.subTest(generation=generation):
                forged = self.bundle(changed=generation)
                with self.assertRaisesRegex(ValueError, 'frozen reference'):
                    execution_evidence.report_rows(self.out)
                with self.assertRaisesRegex(ValueError, 'frozen reference'):
                    validate_results.check_record(forged, 'a' * 40, self.out, dt.datetime.now(dt.timezone.utc))

    def test_replaced_allocation_and_reference_rejected(self):
        self.bundle()
        receipt = self.controller / (self.case + '.json')
        original = receipt.read_bytes()
        launch = json.loads(original)
        launch['allocation_id'] = 'unrelated-allocation'
        receipt.write_bytes(oci.encoded(launch))
        with self.assertRaisesRegex(ValueError, 'controller or frozen input hashes differ'):
            execution_evidence.report_rows(self.out)
        receipt.write_bytes(original)
        ref_path = self.controller / (self.binding['sha256'] + '.reference.json')
        ref_path.write_bytes(ref_path.read_bytes() + b' ')
        with self.assertRaisesRegex(ValueError, 'independent native OCI reference hash mismatch'):
            execution_evidence.report_rows(self.out)

    def test_missing_independent_controller_or_guest_substitution(self):
        record = self.bundle()
        guest = self.out / 'controller'
        shutil.copytree(self.controller, guest)
        with patch.dict(os.environ, {'CERT_NATIVE_CONTROLLER_RECEIPTS': str(guest)}):
            with self.assertRaisesRegex(ValueError, 'independent'):
                execution_evidence.report_rows(self.out)
        with patch.dict(os.environ, {'CERT_NATIVE_CONTROLLER_RECEIPTS': ''}):
            with self.assertRaisesRegex(ValueError, 'independent'):
                execution_evidence.report_rows(self.out)
        # Even a guest that deletes all OCI declarations cannot conceal an externally recorded allocation.
        record['versions'] = {}
        record['input_hashes'] = {}
        record['evidence_paths'] = ['evidence/cleanup-verified.json']
        record['output_hashes'] = {k: record['output_hashes'][k] for k in record['evidence_paths']}
        self.freeze.unlink()
        with self.assertRaisesRegex(ValueError, 'retained native OCI freeze'):
            validate_results.check_record(record, 'a' * 40, self.out, dt.datetime.now(dt.timezone.utc))
