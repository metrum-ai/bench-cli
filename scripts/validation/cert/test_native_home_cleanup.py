# Copyright (c) 2026 Metrum AI, Inc.
# SPDX-License-Identifier: Apache-2.0
"""Keep native cache hashes after cleanup and protect unrelated directories."""
import argparse
import json
import os
from pathlib import Path
import socket
import tempfile
import unittest
from unittest.mock import patch

import comp_reference_runner as comparison
import native_server as server


class NativeHomeTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.state = Path(temp.name)
        sock = socket.socket()
        self.addCleanup(sock.close)
        sock.bind(('127.0.0.1', 0))
        self.args = argparse.Namespace(owner='a' * 32, port=sock.getsockname()[1],
                                       state_dir=self.state, operation='stop')
        self.record = {'owner': self.args.owner, 'port': self.args.port, 'cgroup': None,
                       'pid': 2147483647, 'start_ticks': 1,
                       'boot_id': Path('/proc/sys/kernel/random/boot_id').read_text().strip()}
        self.owner_file = self.state / 'native-ownership.json'
        self.pending = self.state / 'native-cleanup-pending.json'
        self.receipt = self.state / 'native-cleanup.json'

    def create_generation(self):
        home = server.create_home(self.state / 'native-state', self.args.owner)
        self.record['home_identity'] = server.home_identity(home)
        server.write_json(self.owner_file, self.record)
        return home

    def test_retry_preserves_measurements_after_partial_deletion(self):
        home = self.create_generation()
        cache = home / '.cache/flashinfer/kernel.so'
        cache.parent.mkdir(parents=True)
        cache.write_bytes(b'compiled kernel')

        def interrupted(_):
            cache.unlink()
            raise OSError('interrupted deletion')

        with patch.object(server.shutil, 'rmtree', side_effect=interrupted), self.assertRaises(OSError):
            server.cleanup(self.args)
        expected = self.pending.read_bytes()
        self.assertFalse(self.receipt.exists())
        # A previous generation's receipt cannot authorize deletion.
        saved = json.loads(expected)
        for key, bad in [('owner', '0' * 32), ('pid', 8), ('start_ticks', 4),
                         ('port', 1), ('owned_processes', [8]), ('listening', True)]:
            with self.subTest(key=key):
                server.write_json(self.pending, {**saved, key: bad})
                with self.assertRaisesRegex(ValueError, 'receipt mismatch'):
                    server.cleanup(self.args)
                self.assertTrue(home.is_dir())
        self.pending.write_bytes(expected)
        server.cleanup(self.args)
        self.assertFalse(home.exists())
        self.assertEqual(self.receipt.read_bytes(), expected)
        server.cleanup(self.args)
        self.assertEqual(self.receipt.read_bytes(), expected)

    def test_redirected_receipt_and_replaced_home_are_never_followed(self):
        home = self.create_generation()
        outside = self.state / 'unrelated'
        outside.mkdir()
        keep = outside / 'keep'
        keep.write_text('untouched')
        self.pending.symlink_to(keep)
        with self.assertRaises(OSError):
            server.cleanup(self.args)
        self.pending.unlink()
        home.rename(self.state / 'original-home')
        home.symlink_to(outside, target_is_directory=True)
        with self.assertRaisesRegex(ValueError, 'redirected native home'):
            server.cleanup(self.args)
        self.assertEqual(keep.read_text(), 'untouched')
        self.assertFalse(self.receipt.exists())

    def test_legacy_record_has_no_authority_to_delete_unidentified_home(self):
        server.write_json(self.owner_file, self.record)
        old = self.state / 'home-existing'
        old.mkdir()
        server.cleanup(self.args)
        self.assertTrue(old.is_dir())
        self.assertEqual(json.loads(self.receipt.read_bytes())['cleanup'], 'verified')

    def test_both_comparison_clients_release_homes_after_failure(self):
        (self.state / 'evidence').mkdir()
        for role in ('candidate', 'reference'):
            with self.assertRaisesRegex(RuntimeError, 'client failed'):
                with comparison.client_home(self.state, role) as home:
                    self.assertEqual(home.parent, self.state / 'native-state')
                    cache = home / '.cache/torchinductor/kernel.o'
                    cache.parent.mkdir(parents=True)
                    cache.write_bytes(b'object')
                    digest = server.file_digest(cache)
                    (cache.parent / 'ignored').symlink_to('/etc')
                    raise RuntimeError('client failed')
            self.assertFalse(os.path.lexists(home))
            proof = json.loads((self.state / 'evidence' / f'comp-{role}-jit.json').read_bytes())
            self.assertEqual(proof['jit_files'], {'.cache/torchinductor/kernel.o': digest})
