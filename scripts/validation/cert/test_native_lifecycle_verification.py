# Copyright (c) 2026 Metrum AI, Inc.
# SPDX-License-Identifier: Apache-2.0
"""Process cleanup with a recycled session leader."""
import socket
import subprocess
import time
import unittest
from unittest.mock import patch

import native_server as server


class SessionReuseTests(unittest.TestCase):
    def test_older_live_worker_survives_session_leader_pid_reuse(self):
        with subprocess.Popen(["sleep", "60"], start_new_session=True) as old:
            # Give both real processes distinct /proc start ticks.
            time.sleep(.05)
            with subprocess.Popen(["sleep", "60"], start_new_session=True) as replacement:
                try:
                    read = server.proc
                    old_ticks = read(old.pid)[3]
                    self.assertGreater(read(replacement.pid)[3], old_ticks)
                    # Linux PID recycling is not deterministic in a unit test. Project the
                    # historical SID onto a real older worker; signal it through a real pidfd.
                    def proc(pid):
                        stat = read(pid)
                        if pid == old.pid and stat:
                            return stat[0], stat[1], replacement.pid, stat[3]
                        return stat

                    with socket.socket() as sock, patch.object(server, "proc", side_effect=proc):
                        sock.bind(("127.0.0.1", 0))
                        record = {"pid": replacement.pid, "start_ticks": old_ticks - 1,
                                  "port": sock.getsockname()[1], "cgroup": None}
                        self.assertEqual(server.processes(record), {old.pid})
                        # The pinned managed CPython omits both optional bindings.
                        with patch.object(server.os, "pidfd_open", create=True,
                                          side_effect=AttributeError("pidfd_open")), \
                             patch.object(server.signal, "pidfd_send_signal", create=True,
                                          side_effect=AttributeError("pidfd_send_signal")):
                            server.terminate(record)
                    self.assertIsNotNone(old.poll())
                    self.assertIsNone(replacement.poll())
                finally:
                    old.terminate()
                    replacement.terminate()
