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
    def test_cleanup_without_glibc_wrappers_and_on_enosys(self):
        # Match glibc 2.35's API surface and forward the raw ABI to the real
        # kernel. Independently simulate older kernels at open and send time.
        kernel = ctypes.CDLL(None, use_errno=True)
        for unavailable in (None, 434, 424):
            with self.subTest(unavailable=unavailable):
                class Libc:
                    @staticmethod
                    def syscall(number, *args):
                        if number == unavailable:
                            ctypes.set_errno(errno.ENOSYS)
                            return -1
                        return kernel.syscall(number, *args)

                worker = "import os,time; print(os.getpid(),flush=True); time.sleep(30)"
                with (worker_tree(worker) as (args, pid, leader),
                      patch.object(server.os, 'pidfd_open', None, create=True),
                      patch.object(server.signal, 'pidfd_send_signal', None, create=True),
                      patch.object(server.ctypes, 'CDLL', return_value=Libc())):
                    server.cleanup(args)
                    self.assertIsNotNone(leader.poll())
                    self.assertIsNone(server.proc(pid))
                    receipt = json.loads((args.state_dir / 'native-cleanup.json').read_bytes())
                    self.assertEqual(receipt['signal_methods'], ['pid-start-time' if unavailable else 'pidfd'])
                    self.assertEqual(receipt['owned_processes'], [])
                    self.assertFalse(receipt['listening'])

    def test_kernel_fallback_rechecks_start_ticks_before_kill(self):
        record = {'pid': 1234}
        observed = ('S', 1234, 1234, 19)
        replacement = ('S', 1234, 1234, 20)
        with (patch.object(server.os, 'pidfd_open', create=True,
                           side_effect=OSError(errno.ENOSYS, 'no pidfd')),
              patch.object(server, 'processes', return_value={5678}),
              patch.object(server, 'proc', side_effect=[observed, replacement]),
              patch.object(server.os, 'kill') as kill):
            server.signal_owned_worker(5678, signal.SIGTERM, record)
            kill.assert_not_called()

    def test_readiness_error_survives_cleanup_failure(self):
        with tempfile.TemporaryDirectory() as directory:
            args = argparse.Namespace(state_dir=Path(directory), owner='b' * 32, port=8080,
                                      timeout=0, modality='exporter')
            with (patch.object(server, 'server_command', return_value=(['/bin/true'], {})),
                  patch.object(server, 'allocate_cgroup', return_value=None),
                  patch.object(server, 'listen_inodes', return_value=set()),
                  patch.object(server, 'cleanup', side_effect=OSError('cleanup failure'))):
                with self.assertRaisesRegex(TimeoutError, 'native server readiness timeout') as caught:
                    server.start(args)
                self.assertIn('cleanup failure', ' '.join(caught.exception.__notes__))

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
