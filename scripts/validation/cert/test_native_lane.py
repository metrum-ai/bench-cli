# Copyright (c) 2026 Metrum AI, Inc.
# SPDX-License-Identifier: Apache-2.0
"""Offline tests of lane freeze, ownership and post-cleanup publication."""
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import manifest_tool
import native_lane
import result_writer
from test_native_server import make_wheel, REVISION, IMAGE


class NativeLaneTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.evidence = self.root / "evidence"
        self.state = self.root / "native-state"
        for directory in (self.evidence, self.state, self.root / "results"):
            directory.mkdir()
        self.bin = self.root / "bench"
        self.bin.touch(mode=0o755)
        self.hash = manifest_tool.sha256_file(self.bin)
        self.config = {"image": IMAGE, "model": "Qwen/Qwen3-8B", "revision": REVISION, "port": 12345,
                       "owner": "fixture", "evidence_link": "fixture", "proxy_port": 1024,
                       "server_flags": ["--no-enable-prefix-caching", "--reasoning-parser", "qwen3"], "prompt_sets": {"default": {"path": str(self.bin), "sha256": self.hash}},
                       "mode": "native", "native": {"engine": "vllm", "version": "1.0", "source_revision": REVISION}}
        self.manifest = self.root / "lane.json"

    def freeze(self):
        self.manifest.write_text(json.dumps({"candidate_sha": REVISION, "candidate_binary_sha256": self.hash,
                                             "baseline_binary_sha256": self.hash, "lanes": {"G1": self.config}}))
        return manifest_tool.load_manifest(self.manifest, "G1", self.bin, self.bin, "0")[1]

    def test_mode_and_frozen_wheel_identity(self):
        self.config["native"]["wheels"] = [make_wheel(self.root)]
        self.assertEqual(self.freeze()["mode"], "native")
        Path(self.config["native"]["wheels"][0]["path"]).write_bytes(b"changed")
        with self.assertRaisesRegex(ValueError, "wheel"):
            self.freeze()
        self.config["mode"] = "docker"
        with self.assertRaisesRegex(ValueError, "declaration"):
            self.freeze()
        del self.config["native"]
        del self.config["mode"]
        self.assertNotIn("native", self.freeze())

    def test_native_reference_pin_excludes_wheels_and_changed_bytes(self):
        reference = self.root / "reference.json"
        reference.write_text("{}")
        native = self.config["native"]
        native["oci_reference"] = {"path": str(reference), "sha256": manifest_tool.sha256_file(reference)}
        self.assertEqual(self.freeze()["native"], native)
        native["wheels"] = [make_wheel(self.root)]
        with self.assertRaisesRegex(ValueError, "OCI reference"):
            self.freeze()
        del native["wheels"]
        reference.write_text("changed")
        with self.assertRaisesRegex(ValueError, "OCI reference"):
            self.freeze()

    def test_shell_controller_excludes_ambient_environment_and_uses_system_python(self):
        helper = Path(native_lane.__file__).with_name("native_python.sh")
        probe = self.root / "probe.py"
        probe.write_text("import json, os, sys; print(json.dumps([sys.flags.isolated, sys.flags.no_site,"
                         "os.getenv('VLLM_PLUGINS'), os.getenv('LD_BIND_NOW'), os.getenv('CERT_LANE'), "
                         "any(k.startswith('BASH_FUNC_') for k in os.environ)]))")
        with patch.dict(os.environ, VLLM_PLUGINS="unreviewed", LD_BIND_NOW="1", CERT_LANE="G1"):
            value = subprocess.check_output(["/bin/bash", "-c",
                                             'source "$1"; marker() { :; }; export -f marker; cert_native_python "$2"',
                                             "probe", str(helper), str(probe)], text=True)
            self.assertNotIn("LD_BIND_NOW", native_lane.control_environment())
            self.assertNotIn("VLLM_PLUGINS", native_lane.lane_environment())
        self.assertEqual(json.loads(value), [1, 1, None, None, "G1", False])

    def test_oci_lane_requires_controller_bootstrap_before_python(self):
        from test_native_oci_reference import OciFixture
        import native_oci_reference as oci
        self.config["native"]["oci_reference"] = {"path": "unused", "sha256": "a" * 64}
        self.manifest.write_text(json.dumps({"lanes": {"G1": self.config}}))
        env = {"CERT_MODE": "native", "CERT_MANIFEST": str(self.manifest), "CERT_LANE": "G1",
               "CERT_NATIVE_ROOT": str(self.state)}
        def status():
            return subprocess.run(native_lane.command("status"), env=env, capture_output=True, text=True)
        def preflight():
            return subprocess.run(["/bin/bash", "-p", str(native_lane.HERE / "lane-g1.sh"),
                                   "--candidate", str(self.bin), "--baseline", str(self.bin),
                                   "--out", str(self.root / "result"), "--manifest", str(self.manifest)],
                                  env=env, capture_output=True, text=True)
        self.assertIn("requires the controller bootstrap descriptor", preflight().stderr)
        missing = status()
        self.assertNotEqual(missing.returncode, 0)
        self.assertIn("requires the controller bootstrap descriptor", missing.stderr)

        # The controller's frozen case also requires the guard if the lane
        # description has lost its OCI declaration.
        original_lane = self.manifest.read_bytes()
        self.manifest.write_text(json.dumps({"lanes": {"G1": {"mode": "docker"}}}))
        frozen = self.root / "frozen-case.json"
        frozen.write_text(json.dumps({"native_oci_reference": {"bootstrap_sha256": "a" * 64}}))
        env["CERT_INPUT_MANIFEST"] = str(frozen)
        self.assertIn("requires the controller bootstrap descriptor", preflight().stderr)
        del env["CERT_INPUT_MANIFEST"]
        self.manifest.write_bytes(original_lane)

        fixture = OciFixture(self.root / "isolated")
        descriptor = self.root / "bootstrap"
        descriptor.write_bytes(oci.bootstrap_descriptor(fixture.reference))
        env.update(CERT_NATIVE_BOOTSTRAP=str(descriptor), CERT_NATIVE_BOOTSTRAP_SHA256=oci.hashed(descriptor))
        altered = fixture.site.parent / "unexpected_module.py"
        altered.write_text("# extra startup input\n")
        self.assertIn("standard-library layout mismatch", preflight().stderr)
        failed = status()
        self.assertNotEqual(failed.returncode, 0)
        self.assertIn("standard-library layout mismatch", failed.stderr)
        altered.unlink()
        self.assertIn("select exactly one CUDA_VISIBLE_DEVICES", preflight().stderr)
        launcher = subprocess.run(["/bin/bash", "-p", str(native_lane.HERE / "native_bootstrap.sh"), "--run",
                                   str(descriptor), env["CERT_NATIVE_BOOTSTRAP_SHA256"],
                                   str(native_lane.HERE / "case_launcher.py"), "--help"],
                                  env=env, capture_output=True, text=True)
        self.assertEqual(launcher.returncode, 0, launcher.stderr)
        self.assertIn("--manifest", launcher.stdout)
        control = status()
        self.assertNotEqual(control.returncode, 0)
        self.assertIn("missing native ownership record", control.stderr)

    def test_cleanup_rechecks_late_listener_and_defers_publication(self):
        import socket
        with socket.socket() as listener:
            listener.bind(("127.0.0.1", 0))
            self.config["port"] = listener.getsockname()[1]
        # Test the actual helper through the lane entry point. The fixture wheel
        # checks the exact engine argv before opening its real socket.
        import test_native_server
        with patch.object(test_native_server, "ENGINE", test_native_server.ENGINE.replace("'model'", "'Qwen/Qwen3-8B'")):
            self.config["native"]["wheels"] = [make_wheel(self.root)]
        self.freeze()
        env = {"CERT_MODE": "native", "CERT_NATIVE_ROOT": str(self.state), "CERT_MANIFEST": str(self.manifest),
               "CERT_MANIFEST_SHA": manifest_tool.sha256_file(self.manifest), "CERT_LANE": "G1",
               "CERT_CANDIDATE": str(self.bin), "CERT_BASELINE": str(self.bin), "CUDA_VISIBLE_DEVICES": "0"}
        def call(action, check=True):
            return subprocess.run(native_lane.command(action), env={**os.environ, **env}, capture_output=True,
                                  text=True, timeout=60, check=check)
        start = call("start", check=False)
        try:
            self.assertEqual(start.returncode, 0, start.stderr)
            target = result_writer.write_record(self.root, {"ID": "BC-GPU-001", "result": "PASS",
                "candidate_sha": REVISION, "attempt": 1, "observed_values": {"count": 1}, "thresholds": {"count": 1},
                "versions": {"candidate": self.hash}, "gpu_class": "fixture", "driver": "fixture", "owner": "fixture",
                "evidence_link": "fixture", "start_utc": "2030-01-01T00:00:00Z", "end_utc": "2030-01-01T00:00:01Z",
                "evidence_paths": ["evidence/primary-0001-native-provenance.json"]})
            self.assertEqual(target.parent, self.state / "pending")
            self.assertFalse((self.root / "results" / target.name).exists())
        finally:
            call("stop")
        with socket.socket() as foreign:
            foreign.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            foreign.bind(("127.0.0.1", self.config["port"]))
            foreign.listen()
            self.assertNotEqual(call("finish", check=False).returncode, 0)
            self.assertFalse((self.evidence / "server-stop.txt").exists())
        call("finish")
        self.assertNotEqual(call("start", check=False).returncode, 0)
        (self.evidence / "cleanup-verified.json").write_text('{"cleanup":"verified"}')
        result_writer.publish_native(self.root)
        result = json.loads((self.root / "results" / target.name).read_text())
        self.assertEqual(result["versions"]["native_servers"]["primary-0001"]["source_revision"], REVISION)
        self.assertIn("evidence/primary-0001-native-cleanup.json", result["output_hashes"])
        (self.evidence / "primary-0001-native-cleanup.json").write_text("{}")
        with self.assertRaisesRegex(ValueError, "cleanup evidence changed"):
            result_writer.with_native_receipts(self.root, result)
