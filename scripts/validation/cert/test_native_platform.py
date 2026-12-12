# Copyright (c) 2026 Metrum AI, Inc.
# SPDX-License-Identifier: Apache-2.0
"""Check platform admission before acquiring or creating a native runtime."""
import ctypes
import ctypes.util
import errno
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

import native_venv


HERE = Path(__file__).resolve().parent


class NativePlatformTests(unittest.TestCase):
    @unittest.skipUnless(shutil.which('/usr/bin/cc'), 'native pidfd probe requires /usr/bin/cc')
    def test_host_pidfd_probe(self):
        subprocess.run(['/bin/bash', '-p', HERE / 'native_integrity.sh', 'platform'], check=True)

    def test_old_glibc_rejected_before_compiler(self):
        with tempfile.TemporaryDirectory() as directory:
            getconf = Path(directory) / 'getconf'
            getconf.write_text('#!/bin/sh\necho "glibc 2.35"\n')
            getconf.chmod(0o700)
            result = subprocess.run(['/bin/bash', '-p', HERE / 'native_integrity.sh', 'platform'],
                                    env={'PATH': directory + ':/usr/bin:/bin'},
                                    capture_output=True, text=True)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn('glibc 2.36 or newer', result.stderr)
            self.assertIn('2.35', result.stderr)

    @unittest.skipUnless(shutil.which('/usr/bin/cc'), 'native pidfd probe requires /usr/bin/cc')
    @unittest.skipUnless(ctypes.util.find_library('seccomp'), 'requires Linux seccomp test support')
    def test_kernel_policy_denial_stops_bootstrap(self):
        # Apply the policy only to the child. Exercise each real libc call
        # separately, including the signal operation after a successful open.
        lib = ctypes.CDLL(ctypes.util.find_library('seccomp'))
        lib.seccomp_init.argtypes = [ctypes.c_uint32]
        lib.seccomp_init.restype = ctypes.c_void_p
        lib.seccomp_syscall_resolve_name.argtypes = [ctypes.c_char_p]
        lib.seccomp_rule_add.argtypes = [ctypes.c_void_p, ctypes.c_uint32, ctypes.c_int, ctypes.c_uint]
        lib.seccomp_load.argtypes = [ctypes.c_void_p]
        for name in ('pidfd_open', 'pidfd_send_signal'):
            with self.subTest(call=name), tempfile.TemporaryDirectory() as directory:
                state = Path(directory) / 'native-state'
                number = lib.seccomp_syscall_resolve_name(name.encode())
                self.assertGreaterEqual(number, 0)

                def restrict_child():
                    allow = 0x7fff0000  # SCMP_ACT_ALLOW
                    deny = 0x00050000 | errno.EPERM  # SCMP_ACT_ERRNO
                    ctx = lib.seccomp_init(allow)
                    if not ctx or lib.seccomp_rule_add(ctx, deny, number, 0) or lib.seccomp_load(ctx):
                        raise RuntimeError('could not install test seccomp policy')

                result = subprocess.run(['/bin/bash', '-p', HERE / 'native_python.sh', '-c', 'pass'],
                                        env={'CERT_NATIVE_ROOT': str(state)}, capture_output=True, text=True,
                                        preexec_fn=restrict_child)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(name + ':', result.stderr)
                self.assertIn('native mode requires working pidfd', result.stderr)
                self.assertFalse(state.exists())

    def test_concurrent_bootstrap_publishes_one_state_bound_receipt(self):
        from concurrent.futures import ThreadPoolExecutor
        from test_native_server import fake_runtime, stage_controller

        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            helper, _ = fake_runtime(root)
            state = root / 'native-state'
            stage_controller(helper, state)
            compiler, calls = self.install_counted_probe(helper)
            command = ['/bin/bash', '-p', helper / 'native_python.sh', '-c', 'pass']

            def run(where):
                return subprocess.run(command, env={'CERT_NATIVE_ROOT': str(where)}, capture_output=True, text=True)

            with ThreadPoolExecutor(4) as pool:
                for result in pool.map(run, [state] * 4):
                    self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(calls.read_text().splitlines(), ['probe'])
            receipt = state / 'platform-probe.receipt'
            self.assertIn('pidfd_send_signal=ok', receipt.read_text())
            compiler.unlink()
            self.assertEqual(run(state).returncode, 0)
            other = root / 'other-state'
            stage_controller(helper, other)
            shutil.copy(receipt, other / receipt.name)
            rejected = run(other)
            self.assertNotEqual(rejected.returncode, 0)
            self.assertIn('compiler', rejected.stderr)

    @staticmethod
    def install_counted_probe(helper):
        # Control compiler availability without requiring cc on the test host.
        compiler = helper / 'probe-cc'
        calls = helper / 'probe-calls'
        compiler.write_text('#!/bin/sh\ncat >/dev/null\necho probe >> "' + str(calls) + '"\n'
                            'printf "#!/bin/sh\\nexit 0\\n" > "$5"\nchmod 700 "$5"\n')
        compiler.chmod(0o700)
        (helper / 'native_integrity.sh').write_text((HERE / 'native_integrity.sh').read_text()
                                                    .replace('/usr/bin/cc', str(compiler)))
        return compiler, calls

    def test_standalone_and_lane_control_never_compile(self):
        from test_native_server import fake_runtime, stage_controller, REVISION, OWNER
        import json
        import socket

        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            helper, config = fake_runtime(root)
            config_path = root / 'config.json'
            config_path.write_text(json.dumps(config))
            for operation in ('stop', 'kill'):
                with self.subTest(operation=operation), socket.socket() as listener:
                    listener.bind(('127.0.0.1', 0))
                    port = listener.getsockname()[1]
                    listener.close()
                    state = root / operation
                    stage_controller(helper, state)
                    compiler, calls = self.install_counted_probe(helper)
                    def call(action, *options):
                        return subprocess.run(['/bin/bash', '-p', helper / 'native_python.sh',
                                               helper / 'native_server.py', action, '--state-dir', state,
                                               '--port', str(port), '--owner', OWNER, *options],
                                              capture_output=True, text=True, timeout=30)

                    started = call('start', '--config', config_path, '--model', 'model', '--revision', REVISION,
                                   '--timeout', '10')
                    self.assertEqual(started.returncode, 0, started.stderr)
                    try:
                        compiler.unlink()
                        # This also covers a controller bootstrapped by the previous release.
                        (state / 'platform-probe.receipt').unlink(missing_ok=True)
                        for action in ('status', 'status', 'logs'):
                            result = call(action)
                            self.assertEqual(result.returncode, 0, result.stderr)
                    finally:
                        result = call(operation)
                        if result.returncode:
                            # The regression must not leak the fixture it detects.
                            subprocess.run([sys.executable, helper / 'native_server.py', 'kill', '--state-dir',
                                            state, '--port', str(port), '--owner', OWNER], check=True)
                        self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertEqual(call('verify').returncode, 0)

                    # A lane with no generation should reach the lane's own finish diagnostic.
                    result = subprocess.run(['/bin/bash', '-p', helper / 'native_python.sh',
                                             helper / 'native_lane.py', 'finish'],
                                            env={'CERT_NATIVE_ROOT': str(state)}, capture_output=True, text=True)
                    self.assertIn('no ownership evidence', result.stderr)
                    self.assertTrue(calls.is_file())

    def test_bootstrap_and_builder_stop_before_install(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for name in ('native_python.sh', 'native_integrity.sh'):
                shutil.copy(HERE / name, root / name)
            (root / 'native_integrity.sh').write_text(
                '[[ $1 == platform ]] || exit 2\necho "pidfd probe refused" >&2\nexit 1\n')
            state = root / 'state'
            result = subprocess.run(['/bin/bash', '-p', root / 'native_python.sh', '-c', 'pass'],
                                    env={'CERT_NATIVE_ROOT': str(state)}, capture_output=True, text=True)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn('pidfd probe refused', result.stderr)
            self.assertFalse(state.exists())
            with patch.object(native_venv, '__file__', str(root / 'native_venv.py')), \
                 patch.object(native_venv, '_install') as install:
                with self.assertRaisesRegex(ValueError, 'pidfd probe refused'):
                    native_venv.build(state, {})
                install.assert_not_called()
                self.assertFalse(state.exists())
