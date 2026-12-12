# Copyright (c) 2026 Metrum AI, Inc.
# SPDX-License-Identifier: Apache-2.0
"""Signal and observe real workers across Linux pidfd feature levels."""
import argparse
import contextlib
import ctypes
import errno
import json
import os
from pathlib import Path
import signal
import shutil
import socket
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

import native_server as server


@contextlib.contextmanager
def worker_tree(worker):
    # The worker reports readiness on stdout; its parent exits when it does.
    program = "import subprocess,sys; sys.exit(subprocess.call([sys.executable, '-c', sys.argv[1]]))"
    with (tempfile.TemporaryDirectory() as directory, socket.socket() as port,
          subprocess.Popen([sys.executable, '-c', program, worker], start_new_session=True,
                           stdout=subprocess.PIPE, text=True) as leader):
        try:
            port.bind(('127.0.0.1', 0))
            args = argparse.Namespace(owner='b' * 32, port=port.getsockname()[1],
                                      operation='stop', state_dir=Path(directory))
            record = {'cgroup': None, 'owner': args.owner, 'pid': leader.pid, 'port': args.port,
                      'boot_id': Path('/proc/sys/kernel/random/boot_id').read_text().strip(),
                      'start_ticks': server.proc(leader.pid)[3]}
            (args.state_dir / 'native-ownership.json').write_text(json.dumps(record))
            pid = int(leader.stdout.readline())
            yield args, pid, leader
        finally:
            with contextlib.suppress(ProcessLookupError):
                os.killpg(leader.pid, signal.SIGKILL)


class CleanupPortabilityTests(unittest.TestCase):
    def test_cleanup_uses_named_libc_pidfds_without_python_bindings(self):
        # The managed CPython lacks both optional os/signal bindings.
        libc = ctypes.CDLL(None, use_errno=True)
        class NamedWrappers:
            pidfd_open = libc.pidfd_open
            pidfd_send_signal = libc.pidfd_send_signal

        worker = "import os,time; print(os.getpid(),flush=True); time.sleep(30)"
        with (worker_tree(worker) as (args, pid, leader),
              patch.object(server.os, 'pidfd_open', None, create=True),
              patch.object(server.signal, 'pidfd_send_signal', None, create=True),
              patch.object(server.ctypes, 'CDLL', return_value=NamedWrappers())):
            server.cleanup(args)
            self.assertIsNotNone(leader.poll())
            self.assertIsNone(server.proc(pid))
            receipt = json.loads((args.state_dir / 'native-cleanup.json').read_bytes())
            self.assertEqual(receipt['signal_methods'], ['pidfd'])
            self.assertEqual(receipt['owned_processes'], [])
            self.assertFalse(receipt['listening'])

    def test_direct_start_rejects_failed_platform_check_before_state(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            script = root / 'native_server.py'
            shutil.copyfile(server.__file__, script)
            (root / 'native_integrity.sh').write_text(
                '[[ $1 == platform ]] || exit 99\necho "unsupported platform fixture" >&2\nexit 1\n')
            state = root / 'state'
            result = subprocess.run([sys.executable, '-I', '-S', script, 'start', '--state-dir', state,
                                     '--owner', 'b' * 32, '--port', '8000'],
                                    capture_output=True, text=True)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn('unsupported platform fixture', result.stderr)
            self.assertFalse(state.exists())

    def test_unavailable_pidfds_do_not_fall_back_or_attest_cleanup(self):
        libc = ctypes.CDLL(None, use_errno=True)
        class NoSend:
            pidfd_open = libc.pidfd_open

        class KernelEnosys(NoSend):
            @staticmethod
            def pidfd_send_signal(fd, sig, info, flags):
                ctypes.set_errno(errno.ENOSYS)
                return -1

        for unavailable in (object(), NoSend(), KernelEnosys()):
            worker = "import os,time; print(os.getpid(),flush=True); time.sleep(30)"
            with (self.subTest(libc=type(unavailable).__name__),
                  worker_tree(worker) as (args, pid, leader),
                  patch.object(server.ctypes, 'CDLL', return_value=unavailable),
                  patch.object(server.os, 'kill') as numeric_kill):
                with self.assertRaisesRegex((ValueError, OSError), 'pidfd'):
                    server.cleanup(args)
                numeric_kill.assert_not_called()
                self.assertIsNotNone(server.proc(pid))
                self.assertFalse((args.state_dir / 'native-cleanup.json').exists())

    def test_readiness_error_survives_cleanup_failure(self):
        with tempfile.TemporaryDirectory() as directory:
            args = argparse.Namespace(state_dir=Path(directory), owner='b' * 32, port=8080,
                                      timeout=0, modality='exporter')
            with (patch.object(server, 'check_platform'),
                  patch.object(server, 'server_command', return_value=(['/bin/true'], {})),
                  patch.object(server, 'allocate_cgroup', return_value=None),
                  patch.object(server, 'listen_inodes', return_value=set()),
                  patch.object(server, 'cleanup', side_effect=AttributeError('missing cleanup symbol'))):
                with self.assertRaisesRegex(TimeoutError, 'native server readiness timeout') as caught:
                    server.start(args)
                self.assertIn('missing cleanup symbol', ' '.join(caught.exception.__notes__))

    def test_launch_error_survives_cgroup_cleanup_failure(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            group = root / 'group'
            group.mkdir()
            (group / 'worker').touch()
            args = argparse.Namespace(state_dir=root / 'server', owner='b' * 32, port=8080,
                                      timeout=0, modality='exporter')
            with (patch.object(server, 'check_platform'),
                  patch.object(server, 'server_command', return_value=(['/bin/true'], {})),
                  patch.object(server, 'allocate_cgroup', return_value=group),
                  patch.object(server, 'listen_inodes', return_value=set()),
                  patch.object(server, 'server_environment', side_effect=ValueError('launch failure'))):
                with self.assertRaisesRegex(ValueError, 'launch failure') as caught:
                    server.start(args)
                self.assertIn('native cgroup cleanup failed', ' '.join(caught.exception.__notes__))

    def test_graceful_shutdown_and_tracking_scope_in_receipt(self):
        worker = """import os, signal, time
def on_term(signum, frame):
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
    time.sleep(5.5)
    raise SystemExit(0)
signal.signal(signal.SIGTERM, on_term)
print(os.getpid(), flush=True)
signal.pause()
"""
        with worker_tree(worker) as (args, pid, leader):
            server.cleanup(args)
            self.assertEqual(leader.wait(timeout=1), 0)
            self.assertIsNone(server.proc(pid))
            receipt = json.loads((args.state_dir / 'native-cleanup.json').read_bytes())
            self.assertEqual(receipt['process_tracking'], 'session-and-subreaper-only')
