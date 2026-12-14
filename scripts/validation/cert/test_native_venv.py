# Copyright (c) 2026 Metrum AI, Inc.
# SPDX-License-Identifier: Apache-2.0
"""Offline controls for managed interpreter, wheel inputs and installed inventory."""
import hashlib
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import native_venv as runtime


class ReleasedLockTests(unittest.TestCase):
    def test_flashinfer_jit_toolchain_matches_cuda_runtime_headers(self):
        for version in ('0.30.0', '0.35.0'):
            lock = runtime.LOCKS / f'vllm-{version}-cp312-linux-x86_64.txt'
            pins = runtime.locked_packages(lock)
            self.assertEqual(pins['vllm'], version)
            release = pins['nvidia-cuda-runtime'].split('.')[:2]
            for component in ('nvidia-cuda-nvcc', 'nvidia-cuda-crt', 'nvidia-cuda-cccl', 'nvidia-nvvm',
                              'nvidia-nvjitlink'):
                with self.subTest(version=version, component=component):
                    self.assertEqual(pins[component].split('.')[:2], release)
        pins = runtime.locked_packages(runtime.LOCKS / 'vllm-0.30.0-cp312-linux-x86_64.txt')
        # CUTLASS requires this standalone disassembler at >=13.3. Review any pin change.
        self.assertEqual(pins['nvidia-cuda-nvdisasm'], '13.5.76')


class ManagedVenvTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.directory = self.root / 'runtime'
        self.locks = self.root / 'locks'
        self.locks.mkdir()
        import shutil
        shutil.copyfile(runtime.LOCKS / 'native-tools-linux-x86_64.sha256', self.locks / 'native-tools-linux-x86_64.sha256')
        lock = self.locks / 'fixture.txt'
        lock.write_text(''.join(f'{name}==1.0 --hash=sha256:{"a" * 64}\n' for name in ('torch', 'vllm')))
        self.config = {'engine': 'vllm', 'version': '1.0', 'python_version': runtime.PYTHON_VERSION,
                       'lock': {'path': str(lock), 'sha256': runtime.sha256(lock)}}
        self.relative = f'cpython-{runtime.PYTHON_VERSION}-linux-x86_64-gnu/bin/python3.12'
        self.binary = b'fixture managed interpreter'
        digest = hashlib.sha256(self.binary).hexdigest()
        (self.locks / f'cpython-{runtime.PYTHON_VERSION}-linux-x86_64.sha256').write_text(f'{digest}  {self.relative}\n')
        self.rows = [['Torch', '1.0'], ['vllm', '1.0']]
        self.observed_version = runtime.PYTHON_VERSION
        self.foreign = False
        for item in (patch.object(runtime, 'LOCKS', self.locks), patch.object(runtime.shutil, 'which', return_value='/tools/uv'),
                     patch.object(runtime, 'verify_uv'), patch.object(runtime, 'check_tree')):
            item.start()
            self.addCleanup(item.stop)

    def fake_run(self, command, *, env, text, cwd=None, check=False, stdout=None, capture_output=False):
        if command[-1] == 'platform':
            return subprocess.CompletedProcess(command, 0)
        self.assertNotIn('UV_INDEX_URL', env)
        self.assertNotIn('PYTHONPATH', env)
        base = self.directory / 'python' / self.relative
        venv = self.directory / 'venv'
        if command[0] == '/tools/uv':
            self.assertIn('--no-config', command)
            if 'install' in command and 'python' in command:
                base.parent.mkdir(parents=True)
                base.write_bytes(self.binary)
            elif 'venv' in command:
                (venv / 'bin').mkdir(parents=True)
                target = self.root / 'unmanaged-python' if self.foreign else base
                if self.foreign:
                    target.write_bytes(base.read_bytes())  # Even matching bytes must come from this installation.
                (venv / 'bin/python').symlink_to(target)
                for name in ('python3', 'python3.12'):
                    (venv / 'bin' / name).symlink_to('python')
                (venv / 'pyvenv.cfg').write_text(f'home = {base.parent}\ninclude-system-site-packages = false\n')
            elif 'install' in command:
                self.assertIn('--require-hashes', command)
                self.assertIn('--only-binary=:all:', command)
                self.assertEqual(command[command.index('--default-index') + 1], 'https://pypi.org/simple')
                exe = venv / 'bin/vllm'
                exe.touch(mode=0o700)
                info = venv / 'lib/python3.12/site-packages/vllm-1.0.dist-info'
                info.mkdir(parents=True)
                (info / 'RECORD').write_text(f'../../../bin/vllm,{runtime.record_hash(exe)},0\n'
                                             f'{info.name}/RECORD,,\n')
            else:
                self.assertIn('check', command)
            return subprocess.CompletedProcess(command, 0)
        self.assertEqual(command[0], str(venv / 'bin/python'))
        self.assertIn('-I', command)
        self.assertIn('-S', command)
        return subprocess.CompletedProcess(command, 0, json.dumps({'version': self.observed_version, 'packages': self.rows}))

    def build(self):
        with patch.object(runtime.subprocess, 'run', side_effect=self.fake_run), \
             patch.dict(os.environ, {'UV_INDEX_URL': 'https://untrusted.invalid/', 'PYTHONPATH': '/foreign'}):
            return runtime.build(self.directory, self.config)

    def test_fresh_managed_build_records_exact_distribution_set(self):
        receipt = self.build()
        self.assertEqual(receipt['installed_distributions'], {'torch': '1.0', 'vllm': '1.0'})
        self.assertEqual(receipt['interpreter_sha256'], hashlib.sha256(self.binary).hexdigest())
        self.assertEqual(receipt['lock_sha256'], self.config['lock']['sha256'])
        self.assertEqual(Path(receipt['python']), self.directory / 'venv/bin/python')
        with self.assertRaises(FileExistsError):
            self.build()

    def test_changed_lock_and_operator_repin_fail_before_install(self):
        lock = self.root / 'fixture.txt'
        lock.write_text(Path(self.config['lock']['path']).read_text() + '# modified\n')
        self.config['lock']['path'] = str(lock)
        with self.assertRaisesRegex(ValueError, 'lock SHA-256 mismatch'):
            self.build()
        self.config['lock']['sha256'] = runtime.sha256(lock)
        with self.assertRaisesRegex(ValueError, 'committed lock'):
            self.build()
        self.assertFalse(self.directory.exists())

    def test_changed_managed_elf_rejected(self):
        self.binary += b'changed'
        with self.assertRaisesRegex(ValueError, 'interpreter SHA-256 mismatch'):
            self.build()
        self.assertFalse(self.directory.exists())

    def test_foreign_interpreter_of_same_version_and_hash_rejected(self):
        self.foreign = True
        with self.assertRaisesRegex(ValueError, 'outside the pinned managed installation'):
            self.build()

    def test_extra_missing_changed_and_duplicate_distributions_rejected(self):
        for rows in ([*self.rows, ['plugin', '1.0']], self.rows[:1], [['torch', '1.1'], self.rows[1]],
                     [*self.rows, ['TORCH', '1.0']]):
            with self.subTest(rows=rows):
                self.rows = rows
                with self.assertRaisesRegex(ValueError, 'installed distribution'):
                    self.build()
                self.assertFalse(self.directory.exists())

    def test_observed_python_patch_version_must_match(self):
        self.observed_version = '3.12.0'
        with self.assertRaisesRegex(ValueError, 'installed interpreter version differs'):
            self.build()

    def test_reuse_rechecks_configuration_lock_and_console_script(self):
        run = patch.object(runtime.subprocess, 'run', side_effect=self.fake_run)
        run.start()
        self.addCleanup(run.stop)
        self.build()
        cfg = self.directory / 'venv/pyvenv.cfg'
        original = cfg.read_text()
        for changed in (original.replace('false', 'true'), original + 'include-system-site-packages = true\n'):
            cfg.write_text(changed)
            with self.assertRaisesRegex(ValueError, 'venv configuration'):
                runtime.inspect(self.directory, self.config)
        cfg.write_text(original)
        retained = self.directory / 'requirements.lock'
        original = retained.read_bytes()
        retained.write_bytes(original + b'# new\n')
        with self.assertRaisesRegex(ValueError, 'retained native requirements'):
            runtime.inspect(self.directory, self.config)
        retained.write_bytes(original)
        (self.directory / 'venv/bin/vllm').unlink()
        with patch.object(runtime.subprocess, 'run', side_effect=self.fake_run):
            with self.assertRaisesRegex(ValueError, 'console script'):
                runtime.inspect(self.directory, self.config)

    def test_system_preload_and_unknown_interpreter_fail_before_install(self):
        with patch.object(runtime.os.path, 'lexists', return_value=True):
            with self.assertRaisesRegex(ValueError, 'system loader preload'):
                self.build()
        self.config['python_version'] = '3.12.99'
        with self.assertRaisesRegex(ValueError, 'unsupported managed CPython'):
            self.build()
        self.assertFalse(self.directory.exists())

    def test_lock_refuses_indexes_unhashed_pins_editables_and_direct_urls(self):
        lock = self.root / 'requirements.txt'
        for content in ('--index-url https://invalid.example', 'vllm==1.0', '-e ./vllm', 'vllm @ https://invalid.example/w.whl',
                        '-r other.txt', 'vllm>=1 --hash=sha256:' + 'a' * 64):
            with self.subTest(content=content):
                lock.write_text(content)
                with self.assertRaisesRegex(ValueError, 'expected an exact version'):
                    runtime.locked_packages(lock)


class WheelHashTest(unittest.TestCase):
    def test_installer_rejects_modified_wheel_before_installation(self):
        import shutil
        import sys
        import zipfile

        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            wheels = root / 'wheels'
            wheels.mkdir()
            wheel = wheels / 'cert_hash_fixture-1.0-py3-none-any.whl'
            info = 'cert_hash_fixture-1.0.dist-info/'
            def write_wheel(source):
                with zipfile.ZipFile(wheel, 'w') as archive:
                    archive.writestr('cert_hash_fixture.py', source)
                    archive.writestr(info + 'METADATA', 'Metadata-Version: 2.1\nName: cert-hash-fixture\nVersion: 1.0\n')
                    archive.writestr(info + 'WHEEL', 'Wheel-Version: 1.0\nRoot-Is-Purelib: true\nTag: py3-none-any\n')
                    archive.writestr(info + 'RECORD', '\n'.join(name + ',,' for name in [*archive.namelist(), info + 'RECORD']) + '\n')
            write_wheel('answer = 1\n')
            lock = root / 'requirements.txt'
            lock.write_text('cert-hash-fixture==1.0 --hash=sha256:' + runtime.sha256(wheel) + '\n')
            uv = shutil.which('uv')
            if uv:
                command = [uv, '--no-config', '--offline', '--no-cache', 'pip', 'install', '--python', sys.executable]
            else:
                command = [sys.executable, '-m', 'pip', '--isolated', 'install', '--no-cache-dir',
                           '--disable-pip-version-check']
            command += ['--require-hashes', '--only-binary=:all:', '--no-index', '--find-links', str(wheels), '-r', str(lock)]
            env = {'HOME': str(root), 'PATH': '/usr/bin:/bin', 'LANG': 'C.UTF-8'}
            first = subprocess.run([*command, '--target', str(root / 'good')], env=env, capture_output=True, text=True)
            self.assertEqual(first.returncode, 0, first.stderr)
            self.assertEqual((root / 'good/cert_hash_fixture.py').read_text(), 'answer = 1\n')
            write_wheel('answer = 2\n')
            changed = subprocess.run([*command, '--target', str(root / 'bad')], env=env, capture_output=True, text=True)
            self.assertNotEqual(changed.returncode, 0)
            self.assertIn('hash', changed.stderr.lower())
            self.assertFalse((root / 'bad/cert_hash_fixture.py').exists())
