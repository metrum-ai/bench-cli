# Copyright (c) 2026 Metrum AI, Inc.
# SPDX-License-Identifier: Apache-2.0
"""Independent controls for native measurement over a complete serving generation."""
import hashlib
import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import time
import unittest
from types import SimpleNamespace
from unittest.mock import patch

import native_oci_reference as oci
import native_server as server
import result_writer
from test_native_oci_reference import OciFixture


ENGINE = r"""import json, socket, sys
def main():
    if sys.argv[1:] == ['bench', 'paths']:
        print(json.dumps([sys.executable, sys.path, sys.flags.isolated, sys.flags.no_site]))
        return
    port = int(sys.argv[sys.argv.index('--port') + 1])
    with socket.create_server(('127.0.0.1', port)) as server:
        while True:
            connection, _ = server.accept()
            with connection:
                connection.recv(4096)
                connection.sendall(b'HTTP/1.0 200 OK\r\nContent-Length: 0\r\n\r\n')
"""


class TeardownMeasurementTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.fixture = OciFixture(self.root, engine_source=ENGINE)
        self.state = self.root / "server"
        self.bootstrap = self.root / "controller.bootstrap"
        self.bootstrap.write_bytes(oci.bootstrap_descriptor(self.fixture.reference))
        self.bootstrap_sha = oci.hashed(self.bootstrap)
        config = self.root / "config.json"
        config.write_bytes(oci.encoded(self.fixture.config))
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            self.port = sock.getsockname()[1]
        self.owner = "a" * 32
        self.invoke("start", "--config", str(config), "--image", self.fixture.image, "--model", "fixture",
                    "--revision", self.fixture.rev, "--oci-layout", str(self.fixture.layout), "--timeout", "5")
        self.addCleanup(self.invoke, "stop", check=False)

    def invoke(self, op, *args, check=True):
        command = ["/bin/bash", "-p", str(Path(server.__file__).with_name("native_bootstrap.sh")),
                   "--run", str(self.bootstrap), self.bootstrap_sha, server.__file__, op, "--state-dir", str(self.state),
                   "--owner", self.owner, "--port", str(self.port), *args]
        return subprocess.run(command, capture_output=True, text=True, check=check, timeout=60)

    def test_reference_client_uses_the_same_pinned_interpreter_and_paths(self):
        import comp_reference_runner
        evidence = self.root / "evidence"
        evidence.mkdir()
        (self.root / "native-state").mkdir()
        source = self.state / "native-provenance.json"
        (evidence / "primary-0001-native-provenance.json").write_bytes(source.read_bytes())
        with patch.dict(os.environ, CERT_NATIVE_OCI_LAYOUT=str(self.fixture.layout)):
            cmd, env = comp_reference_runner.native_reference(SimpleNamespace(out=self.root, image=self.fixture.image),
                                                              {"native": self.fixture.config})
        raw = subprocess.check_output([*cmd, "bench", "paths"], text=True, env=env)
        executable, paths, isolated, no_site = json.loads(raw)
        self.assertEqual(executable, self.fixture.reference["python_runtime"]["executable"])
        self.assertEqual(paths, oci.runtime_paths(self.fixture.reference))
        self.assertEqual((isolated, no_site), (1, 1))

    def test_stop_rejects_changed_installation_and_still_terminates(self):
        # The console executable is covered by the vLLM RECORD and lies outside
        # the standard library needed to run the safe teardown controller.
        measured_file = self.root / "bin/vllm"
        original = measured_file.read_bytes()
        measured_file.write_bytes(b"changed after serving began")
        result = self.invoke("stop", check=False)
        self.assertNotEqual(result.returncode, 0, "stop accepted a package changed after launch")
        self.assertIn("installed OCI engine file verification failed", result.stderr)
        self.assertFalse(server.listen_inodes(self.port))
        self.assertFalse((self.state / "native-cleanup.json").exists())
        measured_file.write_bytes(original)
        self.assertNotEqual(self.invoke("stop", check=False).returncode, 0, "retry erased a measured failure")

    def test_published_receipts_require_identical_complete_measurements(self):
        self.invoke("stop")
        self.invoke("verify")
        evidence = self.root / "evidence"
        evidence.mkdir()
        generation = "primary-0001"
        summary = {"generation": generation, "owner": self.owner, "port": self.port}
        for kind in ("provenance", "cleanup"):
            path = evidence / f"{generation}-native-{kind}.json"
            path.write_bytes((self.state / f"native-{kind}.json").read_bytes())
            summary[f"{kind}_sha256"] = oci.hashed(path)
        (evidence / "cleanup-verified.json").write_text('{"cleanup":"verified"}')
        stop = evidence / "server-stop.txt"
        stop.write_text(json.dumps({"mode": "native", "servers": [summary]}))
        record = {"versions": {}, "evidence_paths": []}
        result_writer.with_native_receipts(self.root, record)
        cleanup_file = evidence / f"{generation}-native-cleanup.json"
        cleanup = json.loads(cleanup_file.read_bytes())
        self.assertIn("stop_measurement", cleanup, "no measured stop receipt")
        source = json.loads((self.state / "native-provenance.json").read_bytes())
        observed = cleanup["stop_measurement"]
        self.assertEqual(hashlib.sha256(oci.encoded(observed)).hexdigest(), source["start_measurement_sha256"])
        self.assertEqual(observed["verified_distributions"]["torch"]["files_sha256"],
                         self.fixture.reference["distributions"]["torch"]["files_sha256"])
        launch_file = evidence / f"{generation}-native-provenance.json"
        for change in ("remove", "alter", "add", "repin_digest"):
            with self.subTest(change=change):
                launch = dict(source)
                changed = json.loads(json.dumps(cleanup))
                if change == "remove":
                    del changed["stop_measurement"]
                elif change in ("alter", "repin_digest"):
                    changed["stop_measurement"]["verified_files"] += 1
                    if change == "repin_digest":
                        raw = oci.encoded(changed["stop_measurement"])
                        launch["start_measurement_sha256"] = hashlib.sha256(raw).hexdigest()
                else:
                    changed["stop_measurement"]["unexpected"] = "extension"
                cleanup_file.write_text(json.dumps(changed))
                launch_file.write_text(json.dumps(launch))
                summary["provenance_sha256"] = oci.hashed(launch_file)
                summary["cleanup_sha256"] = oci.hashed(cleanup_file)
                stop.write_text(json.dumps({"mode": "native", "servers": [summary]}))
                with self.assertRaisesRegex(ValueError, "start and stop OCI measurements"):
                    result_writer.with_native_receipts(self.root, record)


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
                        server.terminate(record)
                    self.assertIsNotNone(old.poll())
                    self.assertIsNone(replacement.poll())
                finally:
                    old.terminate()
                    replacement.terminate()
