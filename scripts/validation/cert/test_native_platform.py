# Copyright (c) 2026 Metrum AI, Inc.
# SPDX-License-Identifier: Apache-2.0
"""Check platform admission before acquiring or creating a native runtime."""
import ctypes
import ctypes.util
import errno
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import native_venv


HERE = Path(__file__).resolve().parent


class NativePlatformTests(unittest.TestCase):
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
