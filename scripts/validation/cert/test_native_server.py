# Copyright (c) 2026 Metrum AI, Inc.
# SPDX-License-Identifier: Apache-2.0
"""Exercise the native lifecycle against a local wheel and a real process tree."""
import argparse
from concurrent.futures import ThreadPoolExecutor
import hashlib
import json
import os
import shutil
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import Mock, patch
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
    assert os.environ['VIRTUAL_ENV'] == sys.prefix and os.environ['PATH'].split(os.pathsep)[0] == os.path.join(sys.prefix, 'bin')
    assert subprocess.check_output(['python', '-c', 'import sys;print(sys.prefix)'], text=True).strip() == sys.prefix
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


def fake_runtime(root):
    """Stage a stand-in for the managed builder. Engine and worker processes are real."""
    helper = root / 'helpers'
    helper.mkdir()
    source = Path(server.__file__).parent
    for filename in ('native_lane.py', 'native_server.py', 'native_python.sh', 'native_integrity.sh', 'manifest_tool.py', 'hybrid-serving-pins.json'):
        shutil.copy2(source / filename, helper / filename)
    # These fixtures exercise lifecycle and integrity checks. Provide the
    # successful probe executable without requiring a host C compiler.
    compiler = helper / 'fixture-cc'
    compiler.write_text('#!/bin/sh\ncat >/dev/null\ncp /bin/true "$5"\n')
    compiler.chmod(0o700)
    integrity = helper / 'native_integrity.sh'
    integrity.write_text(integrity.read_text().replace('/usr/bin/cc', str(compiler)))
    shutil.copy2(source / 'native_binding.py', helper / 'native_binding.py')
    (helper / 'locks').mkdir()
    shutil.copy2(source / 'locks/native-tools-linux-x86_64.sha256', helper / 'locks')
    wheel = make_wheel(root)
    lock = root / 'requirements.lock'
    lock.write_text('vllm==1.0 --hash=sha256:' + wheel['sha256'] + '\n')
    config = {'engine': 'vllm', 'version': '1.0', 'python_version': '3.12.12',
              'lock': {'path': str(lock), 'sha256': server.file_digest(lock)}}
    shutil.copy2(lock, helper / 'locks' / lock.name)
    (helper / 'native_venv.py').write_text("""import hashlib, subprocess, sys, zipfile
from pathlib import Path
def interpreter_sha256(version):
    return hashlib.sha256(Path(sys.executable).read_bytes()).hexdigest()
def tool_pins():
    pins = {name:digest for digest,name in (line.split() for line in
        (Path(__file__).parent / 'locks/native-tools-linux-x86_64.sha256').read_text().splitlines()
        if line and not line.startswith('#'))}
    return {'uv_version':'0.13.10','uv_sha256':pins['uv-0.13.10'],
            'interpreter_tree_sha256':pins['cpython-3.12.12-tree']}
def locked_packages(lock):
    return {'vllm':'1.0'}
def build(directory, config):
    venv = directory / 'venv'
    subprocess.run([sys.executable, '-I', '-m', 'venv', '--without-pip', venv], check=True)
    python = venv / 'bin/python'
    site = Path(subprocess.check_output([python, '-I', '-c', "import sysconfig;print(sysconfig.get_path('purelib'))"], text=True).strip())
    toolkit = venv / 'lib/python3.12/site-packages/nvidia/cu13'
    (toolkit / 'bin').mkdir(parents=True)
    (toolkit / 'bin/nvcc').touch(mode=0o755)
    (toolkit / 'lib').mkdir()
    (toolkit / 'lib/libcudart.so.13').touch()
    wheel, = Path(config['lock']['path']).parent.glob('*.whl')
    with zipfile.ZipFile(wheel) as archive:
        archive.extractall(site)
    entry = venv / 'bin/vllm'
    entry.touch(mode=0o755)
    return inspect(directory, config)
def inspect(directory, config):
    python = directory / 'venv/bin/python'
    return {'python': str(python), 'executable': str(directory / 'venv/bin/vllm'), 'engine': config['engine'], 'version': config['version'],
            'lock_sha256': config['lock']['sha256'], 'python_version': config['python_version'],
            'interpreter_sha256': hashlib.sha256(python.read_bytes()).hexdigest(), 'installed_distributions': {'vllm':'1.0'}, 'wheel_records_sha256':'1'*64, **tool_pins()}
""")
    return helper, config


def stage_controller(helper, state):
    relative = 'cpython-3.12.12-linux-x86_64-gnu/bin/python3.12'
    binary = state / '.controller/python' / relative
    binary.parent.mkdir(parents=True)
    shutil.copy2(Path(sys.executable).resolve(), binary)
    # Relocatable interpreters discover their standard library next to the ELF.
    (binary.parent.parent / 'lib').symlink_to(Path(sys.base_prefix) / 'lib', target_is_directory=True)
    pin = helper / 'locks/cpython-3.12.12-linux-x86_64.sha256'
    pin.write_text(f'{server.file_digest(binary)}  {relative}\n')
    tree = subprocess.check_output(['/bin/bash', helper / 'native_integrity.sh', 'tree-hash', binary.parent.parent],
                                   text=True).strip()
    tool_pin = helper / 'locks/native-tools-linux-x86_64.sha256'
    lines = tool_pin.read_text().splitlines()
    tool_pin.write_text(''.join((tree + '  cpython-3.12.12-tree' if line.endswith('cpython-3.12.12-tree') else line) + '\n'
                                for line in lines))
    return binary


class NativeTests(unittest.TestCase):
    def test_wheel_process_tree_readiness_ownership_and_cleanup(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            helper, native = fake_runtime(root)
            config = root / 'config.json'
            config.write_text(json.dumps(native))
            with socket.socket() as listener:
                listener.bind(('127.0.0.1', 0))
                port = listener.getsockname()[1]
            state = root / 'state'
            def invoke(operation, *extra, owner=OWNER, check=True):
                return subprocess.run([sys.executable, helper / "native_server.py", operation, '--state-dir', state,
                                       '--port', str(port), '--owner', owner, *extra],
                                      capture_output=True, check=check, text=True, timeout=55)
            launch = invoke('start', '--config', config, '--model', 'model', '--revision', REVISION,
                            '--modality', 'llm', '--timeout', '10', '--', check=False)
            try:
                self.assertEqual(launch.returncode, 0, launch.stderr)
                receipt = json.loads((state / 'native-provenance.json').read_text())
                self.assertEqual(receipt['lock_sha256'], native['lock']['sha256'])
                self.assertEqual(receipt['interpreter_sha256'], server.file_digest(Path(receipt['python'])))
                self.assertEqual(receipt['version'], '1.0')
                self.assertTrue(Path(receipt['executable']).is_file())
                toolkit = Path(receipt['python']).parents[1] / 'lib/python3.12/site-packages/nvidia/cu13'
                self.assertIn(f'native nvcc: {toolkit}/bin/nvcc', (state / 'native-server.log').read_text())
                invoke('status')
                record = json.loads((state / 'native-ownership.json').read_text())
                environment = Path(f"/proc/{record['pid']}/environ").read_bytes().split(b'\0')
                home = Path(os.fsdecode(next(entry[5:] for entry in environment if entry.startswith(b'HOME='))))
                self.assertEqual(home.parent, state / 'native-state')
                kernel = home / '.cache/triton/kernel.cubin'
                kernel.parent.mkdir(parents=True)
                kernel.write_bytes(b'compiled fixture')
                (kernel.parent / 'outside').symlink_to(config)
                owned = server.processes(record)
                self.assertGreaterEqual(len(owned), 3)
                births = {pid: server.proc(pid)[3] for pid in owned}
                self.assertNotEqual(invoke('stop', owner='0' * 32, check=False).returncode, 0)
                invoke('status')
            finally:
                if (state / 'native-ownership.json').exists():
                    invoke('stop')
            invoke('verify')
            self.assertFalse(home.exists())
            cleanup_file = state / 'native-cleanup.json'
            original = cleanup_file.read_bytes()
            hashes = json.loads(original)['jit_files']
            self.assertEqual(hashes, {'.cache/triton/kernel.cubin': hashlib.sha256(b'compiled fixture').hexdigest()})
            self.assertTrue(config.is_file())
            invoke('stop')
            self.assertEqual(cleanup_file.read_bytes(), original)
            # Check the original workers directly even on kernels without pidfds.
            for pid, ticks in births.items():
                current = server.proc(pid)
                self.assertTrue(current is None or current[0] == 'Z' or current[3] != ticks)
            self.assertFalse(server.processes(record))
            self.assertFalse(server.listen_inodes(port))
            log = invoke('logs').stdout
            self.assertIn('/v1/models', log)
            compiler = Path(receipt['python']).parent.parent / 'lib/python3.12/site-packages/nvidia/cu13/bin/nvcc'
            self.assertIn(f'native nvcc: {compiler}\n', log)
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

    def test_lane_rechecks_one_build_and_refuses_changed_runtime(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            states = [root / generation / 'server' for generation in ('primary-0001', 'primary-0002')]
            builder = Mock()
            proof = {'lock_sha256': 'fixture'}
            builder.build.return_value = builder.inspect.return_value = proof
            with patch.dict(os.environ, CERT_NATIVE_ROOT=temp), patch.object(server, 'runtime_module', return_value=builder):
                with ThreadPoolExecutor(2) as pool:
                    self.assertEqual(list(pool.map(lambda state: server.build_runtime(state, {}), states)), [proof, proof])
                builder.build.assert_called_once_with(root / 'runtime', {})
                builder.inspect.assert_called_once_with(root / 'runtime', {})
                builder.inspect.return_value = {'lock_sha256': 'changed'}
                with self.assertRaisesRegex(ValueError, 'runtime provenance changed'):
                    server.build_runtime(states[1], {})
                self.assertEqual(builder.build.call_count, 1)
                with self.assertRaisesRegex(ValueError, 'outside its native lane'):
                    server.build_runtime(root / 'unexpected' / 'server', {})

    def test_lane_resumes_an_interrupted_install_and_rejects_unowned_directory(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            runtime = root / 'runtime'
            state = root / 'primary-0001/server'
            builder = Mock()
            builder.build.return_value = {'lock_sha256': 'fixture'}

            def interrupted(directory, _):
                directory.mkdir()
                (directory / 'partial').touch()
                raise OSError('fixture interrupted')
            with patch.dict(os.environ, CERT_NATIVE_ROOT=temp), patch.object(server, 'runtime_module', return_value=builder):
                runtime.mkdir()
                with self.assertRaisesRegex(ValueError, 'refusing an existing'):
                    server.build_runtime(state, {})
                builder.build.assert_not_called()
                runtime.rmdir()
                builder.build.side_effect = interrupted
                with self.assertRaisesRegex(OSError, 'fixture interrupted'):
                    server.build_runtime(state, {})
                self.assertTrue((runtime / 'partial').is_file())
                builder.build.side_effect = None
                builder.build.return_value = {'lock_sha256': 'fixture'}
                self.assertEqual(server.build_runtime(state, {}), builder.build.return_value)
                self.assertFalse((runtime / 'partial').exists())

    def test_engine_identity_and_arguments_checked_before_build(self):
        with tempfile.TemporaryDirectory() as temp:
            state = Path(temp)
            config = state / 'engine.json'
            config.write_text(json.dumps({'engine': 'vllm-omni'}))
            args = argparse.Namespace(modality='imagegen', config=config, state_dir=state, model='model',
                                      revision=REVISION, flags=['--omni'], port=8000)
            with patch.object(server, 'build_runtime', return_value={'python': '/fixture/venv/bin/python'}) as build:
                cmd, _ = server.server_command(args)
                self.assertEqual(cmd[-9:], ['serve', 'model', '--revision', REVISION, '--host', '127.0.0.1',
                                             '--port', '8000', '--omni'])
                build.assert_called_once_with(state, {'engine': 'vllm-omni'})
                for flags, error in (([], 'requires --omni'), (['--omni', '--port=9000'], 'pinned field'),
                                     (['--omni', '--revi=bad'], 'pinned field'),
                                     (['--omni', '--con', '/tmp/other'], 'pinned field')):
                    args.flags = flags
                    with self.assertRaisesRegex(ValueError, error):
                        server.server_command(args)
                self.assertEqual(build.call_count, 1)
                args.modality = 'llm'
                with self.assertRaisesRegex(ValueError, 'does not match modality'):
                    server.server_command(args)

    def test_engine_uses_locked_nvcc_and_fresh_caches(self):
        with tempfile.TemporaryDirectory() as temp:
            state = Path(temp)
            venv = state / 'venv'
            toolkit = venv / 'lib/python3.12/site-packages/nvidia/cu13'
            compiler = toolkit / 'bin/nvcc'
            compiler.parent.mkdir(parents=True)
            compiler.touch(mode=0o755)
            (toolkit / 'lib').mkdir()
            (toolkit / 'lib/libcudart.so.13').touch()
            cache_vars = ('HOME', 'XDG_CACHE_HOME', 'TRITON_CACHE_DIR', 'TORCHINDUCTOR_CACHE_DIR',
                          'VLLM_CACHE_ROOT', 'VLLM_CONFIG_ROOT', 'VLLM_ASSETS_CACHE')
            with patch.dict(os.environ, dict.fromkeys((*cache_vars, 'CUDA_HOME', 'FLASHINFER_NVCC'), '/host')):
                env = server.server_environment(venv, server.create_home(state, "a" * 32))
                second = server.server_environment(venv, server.create_home(state, "b" * 32))
            self.assertEqual(shutil.which('nvcc', path=env['PATH']), str(compiler))
            self.assertEqual(env['FLASHINFER_NVCC'], str(compiler))
            self.assertEqual(env['CUDA_HOME'], str(toolkit))
            self.assertNotIn('/usr/local/cuda/bin', env['PATH'].split(os.pathsep))
            for name in cache_vars:
                self.assertTrue(Path(env[name]).is_relative_to(state))
                self.assertNotEqual(env[name], second[name])
            self.assertTrue(Path(env['HOME']).is_dir())
            compiler.unlink()
            with self.assertRaises((ValueError, FileNotFoundError)):
                server.server_environment(venv, server.create_home(state, "c" * 32))

    def test_ambient_engine_environment_is_not_inherited(self):
        unsafe = ("PYTHONPATH", "PYTHONHOME", "PYTHONSTARTUP", "LD_PRELOAD", "LD_AUDIT", "LD_LIBRARY_PATH", "VLLM_PLUGINS")
        with patch.dict(os.environ, {**dict.fromkeys(unsafe, "fixture"), "CUDA_VISIBLE_DEVICES": "0"}):
            env = server.server_environment()
        self.assertEqual(env["CUDA_VISIBLE_DEVICES"], "0")
        self.assertFalse(set(unsafe) & env.keys())

    def test_loader_preload_prevents_build(self):
        binary = Path(sys.executable)
        args = argparse.Namespace(modality='exporter', binary=binary, sha256=server.file_digest(binary), flags=[])
        command, _ = server.server_command(args)
        self.assertEqual(command, [str(binary.resolve())])
        with patch.object(os.path, 'lexists', return_value=True):
            with self.assertRaisesRegex(ValueError, 'system loader preload'):
                server.server_command(args)


if __name__ == '__main__':
    unittest.main()
