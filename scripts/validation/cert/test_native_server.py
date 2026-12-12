# Copyright (c) 2026 Metrum AI, Inc.
# SPDX-License-Identifier: Apache-2.0
"""Exercise the native lifecycle against a local wheel and a real process tree."""
import argparse
from contextlib import ExitStack
import hashlib
import json
import os
import select
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch
import zipfile

import native_server as server


REVISION = 'b' * 40
OWNER = 'c' * 32
IMAGE = 'vllm/vllm-openai@sha256:' + 'd' * 64
ENGINE = """
from http.server import BaseHTTPRequestHandler, HTTPServer
import os, signal, subprocess, sys

class Models(BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200 if self.path == '/v1/models' else 404)
        self.end_headers()

def main():
    assert sys.argv[1:4] == ['serve', 'model', '--revision']
    host = sys.argv[sys.argv.index('--host') + 1]
    port = int(sys.argv[sys.argv.index('--port') + 1])
    subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(120)'], start_new_session=True)
    HTTPServer((host, port), Models).serve_forever()
"""


def make_wheel(root):
    path = root / 'vllm-1.0-py3-none-any.whl'
    files = {
        'vllm/__init__.py': ENGINE,
        'vllm/_version.py': f'__commit_id__ = "{REVISION}"',
        'vllm-1.0.dist-info/METADATA': 'Metadata-Version: 2.1\nName: vllm\nVersion: 1.0\n',
        'vllm-1.0.dist-info/WHEEL': 'Wheel-Version: 1.0\nRoot-Is-Purelib: true\nTag: py3-none-any\n',
        'vllm-1.0.dist-info/entry_points.txt': '[console_scripts]\nvllm=vllm:main\n',
    }
    files['vllm-1.0.dist-info/RECORD'] = '\n'.join(name + ',,' for name in [*files, 'vllm-1.0.dist-info/RECORD'])
    with zipfile.ZipFile(path, 'w') as archive:
        for name, value in files.items():
            archive.writestr(name, value)
    return {'path': str(path), 'sha256': hashlib.sha256(path.read_bytes()).hexdigest()}


class NativeTests(unittest.TestCase):
    def test_image_pin_from_inspected_running_container(self):
        identity = 'a' * 64
        config = 'sha256:' + 'b' * 64
        container = {'Id': identity, 'Image': config, 'State': {'Running': True}}
        image = {'Id': config, 'RepoDigests': [IMAGE], 'Config': {'Labels': {'org.opencontainers.image.revision': REVISION}}}
        with patch.object(server, 'container_ids', return_value={identity}), patch.object(Path, 'is_socket', return_value=True):
            with patch.object(server, 'docker_inspect', side_effect=[container, image]) as inspect:
                self.assertEqual(server.runtime_image(IMAGE)['image_revision'], REVISION)
                self.assertEqual([call.args[0] for call in inspect.call_args_list],
                                 ['/containers/' + identity + '/json', '/images/' + config + '/json'])
            with patch.object(server, 'docker_inspect', side_effect=[container, {**image, 'RepoDigests': []}]):
                with self.assertRaisesRegex(ValueError, 'digest mismatch'):
                    server.runtime_image(IMAGE)

    def test_wheel_process_tree_readiness_ownership_and_cleanup(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            pin = make_wheel(root)
            config = root / 'config.json'
            config.write_text(json.dumps({'engine': 'vllm', 'source_revision': REVISION, 'version': '1.0', 'wheels': [pin]}))
            with socket.socket() as listener:
                listener.bind(('127.0.0.1', 0))
                port = listener.getsockname()[1]
            state = root / 'state'
            def invoke(operation, *extra, owner=OWNER, check=True):
                return subprocess.run([sys.executable, server.__file__, operation, '--state-dir', state,
                                       '--port', str(port), '--owner', owner, *extra],
                                      capture_output=True, check=check, text=True, timeout=55)
            descriptors = ExitStack()
            self.addCleanup(descriptors.close)
            exited = select.poll()
            launch = invoke('start', '--config', config, '--model', 'model', '--revision', REVISION,
                            '--modality', 'llm', '--image', IMAGE, '--timeout', '10', '--', check=False)
            try:
                self.assertEqual(launch.returncode, 0, launch.stderr)
                receipt = json.loads((state / 'native-provenance.json').read_text())
                self.assertEqual(receipt['wheel_sha256'], {Path(pin['path']).name: pin['sha256']})
                self.assertEqual(receipt['source_revision'], REVISION)
                self.assertEqual(receipt['version'], '1.0')
                self.assertTrue(Path(receipt['executable']).is_file())
                invoke('status')
                record = json.loads((state / 'native-ownership.json').read_text())
                owned = server.processes(record)
                self.assertGreaterEqual(len(owned), 3)
                for pid in owned:
                    fd = os.pidfd_open(pid)
                    descriptors.callback(os.close, fd)
                    exited.register(fd, select.POLLIN)
                self.assertEqual(exited.poll(0), [])
                self.assertNotEqual(invoke('stop', owner='0' * 32, check=False).returncode, 0)
                invoke('status')
            finally:
                if (state / 'native-ownership.json').exists():
                    invoke('stop')
            invoke('verify')
            # Poll the original process handles independently of the ownership scan.
            self.assertEqual(len(exited.poll(0)), len(owned))
            self.assertFalse(server.processes(record))
            self.assertFalse(server.listen_inodes(port))
            self.assertIn('/v1/models', invoke('logs').stdout)
            with socket.socket() as unrelated:
                unrelated.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
                unrelated.bind(('127.0.0.1', port))
                unrelated.listen()
                rejected = invoke('verify', check=False)
                self.assertNotEqual(rejected.returncode, 0)
                self.assertIn('native cleanup verification failed', rejected.stderr)
            invoke('verify')

    def test_recycled_leader_does_not_own_replacement_process_tree(self):
        program = ("import subprocess, sys; worker = subprocess.Popen(['sleep', '60']); "
                   "print(worker.pid, flush=True); sys.stdin.read(1); worker.terminate(); worker.wait()")
        with (tempfile.TemporaryDirectory() as temporary,
              socket.socket() as port,
              subprocess.Popen([sys.executable, '-c', program], start_new_session=True, stdin=subprocess.PIPE,
                               stdout=subprocess.PIPE, text=True) as leader):
            try:
                worker = int(leader.stdout.readline())
                port.bind(('127.0.0.1', 0))
                number = port.getsockname()[1]
                state = Path(temporary)
                record = {'pid': leader.pid, 'start_ticks': server.proc(leader.pid)[3], 'port': number,
                          'owner': OWNER, 'cgroup': None,
                          'boot_id': Path('/proc/sys/kernel/random/boot_id').read_text().strip()}
                ownership = state / 'native-ownership.json'
                ownership.write_text(json.dumps(record))
                cleanup = state / 'native-cleanup.json'
                # A stale successful receipt cannot prove cleanup while owned processes still run.
                cleanup.write_text(json.dumps({'cleanup': 'verified', 'owned_processes': [], 'listening': False}))

                def invoke(operation):
                    return subprocess.run([sys.executable, server.__file__, operation, '--state-dir', temporary,
                                           '--port', str(number), '--owner', OWNER], timeout=15,
                                          capture_output=True, text=True)

                self.assertEqual(server.processes(record), {leader.pid, worker})
                self.assertFalse(server.listen_inodes(number))
                checked = invoke('verify')
                self.assertNotEqual(checked.returncode, 0)
                self.assertIn('native cleanup verification failed', checked.stderr)
                cleanup.unlink()

                # A previous owner had this numeric PID with a different Linux start time.
                ownership.write_text(json.dumps(dict(record, start_ticks=record['start_ticks'] - 1)))
                port.listen()
                stopped = invoke('stop')
                self.assertNotEqual(stopped.returncode, 0)
                self.assertIn('port still has a listener', stopped.stderr)
                self.assertFalse(cleanup.exists())
                port.close()
                self.assertEqual(invoke('stop').returncode, 0)
                self.assertEqual(invoke('verify').returncode, 0)
                self.assertIsNone(leader.poll())
                self.assertEqual(os.getsid(worker), leader.pid)
                self.assertEqual(server.processes(record), {leader.pid, worker})
            finally:
                leader.stdin.close()
                leader.wait(timeout=5)

    def test_image_generation_uses_the_catalog_engine_and_validates_identity(self):
        with tempfile.TemporaryDirectory() as temporary:
            config = Path(temporary) / 'engine.json'
            config.write_text(json.dumps({'engine': 'vllm-omni', 'version': '1.0', 'source_revision': REVISION}))
            args = argparse.Namespace(modality='imagegen', config=config, image=IMAGE, model='model',
                                      revision=REVISION, flags=['--omni'], port=8000)
            identity = {'version': '1.0', 'revisions': [], 'executable': '/fixture/bin/vllm'}
            with patch.object(server, 'runtime_image', return_value={'image_revision': REVISION}), patch.object(
                    subprocess, 'check_output', return_value=json.dumps(identity)) as probe:
                command, provenance = server.server_command(args)
                self.assertEqual(provenance['engine'], 'vllm-omni')
                self.assertEqual(probe.call_args.args[0][-1], 'vllm-omni')
                self.assertEqual(command[-9:], ['serve', 'model', '--revision', REVISION, '--host', '127.0.0.1',
                                                '--port', '8000', '--omni'])
                probe.return_value = json.dumps({**identity, 'version': '2.0'})
                with self.assertRaisesRegex(ValueError, 'version mismatch'):
                    server.server_command(args)
            with patch.object(server, 'runtime_image', return_value={'image_revision': '0' * 40}), patch.object(
                    subprocess, 'check_output', return_value=json.dumps(identity)):
                with self.assertRaisesRegex(ValueError, 'source revision'):
                    server.server_command(args)

    def test_wrong_wheel_rejected_before_install(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            pin = make_wheel(root)
            with self.assertRaisesRegex(ValueError, 'hash mismatch'):
                server.wheel_python([{**pin, 'sha256': '0' * 64}], root)
            self.assertFalse((root / 'venv').exists())


if __name__ == '__main__':
    unittest.main()
