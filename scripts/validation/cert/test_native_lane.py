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
from test_native_server import fake_runtime, stage_controller, REVISION, IMAGE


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
                       "mode": "native", "native": {"engine": "vllm", "version": "1.0"}}
        self.manifest = self.root / "lane.json"

    def freeze(self):
        self.manifest.write_text(json.dumps({"candidate_sha": REVISION, "candidate_binary_sha256": self.hash,
                                             "baseline_binary_sha256": self.hash, "lanes": {"G1": self.config}}))
        return manifest_tool.load_manifest(self.manifest, "G1", self.bin, self.bin, "0")[1]

    def test_mode_and_frozen_lock_identity(self):
        from native_binding import LOCKS
        lock = LOCKS / 'vllm-0.30.0-cp312-linux-x86_64.txt'
        self.config["native"] = {"engine": "vllm", "version": "0.30.0", "python_version": "3.12.12",
                                 "lock": {"path": str(lock), "sha256": manifest_tool.sha256_file(lock)}}
        self.assertEqual(self.freeze()["mode"], "native")
        self.config["native"]["lock"]["sha256"] = "0" * 64
        with self.assertRaisesRegex(ValueError, "lock"):
            self.freeze()
        self.config["mode"] = "docker"
        with self.assertRaisesRegex(ValueError, "declaration"):
            self.freeze()
        del self.config["native"]
        del self.config["mode"]
        self.assertNotIn("native", self.freeze())

    def test_shell_controller_excludes_ambient_environment_and_uses_managed_python(self):
        directory, _ = fake_runtime(self.root)
        binary = stage_controller(directory, self.state)
        helper = directory / "native_python.sh"
        probe = self.root / "probe.py"
        probe.write_text("import json, os, sys; print(json.dumps([sys.flags.isolated, sys.flags.no_site,"
                         "os.getenv('VLLM_PLUGINS'), os.getenv('LD_BIND_NOW'), os.getenv('CERT_LANE'), "
                         "any(k.startswith('BASH_FUNC_') for k in os.environ)]))")
        with patch.dict(os.environ, VLLM_PLUGINS="unreviewed", LD_BIND_NOW="1", CERT_LANE="G1",
                        CERT_NATIVE_ROOT=str(self.state)):
            value = subprocess.check_output(["/bin/bash", "-c",
                                             'source "$1"; marker() { :; }; export -f marker; cert_native_python "$2"',
                                             "probe", str(helper), str(probe)], text=True)
            self.assertNotIn("LD_BIND_NOW", native_lane.control_environment())
            self.assertNotIn("VLLM_PLUGINS", native_lane.lane_environment())
        self.assertEqual(json.loads(value), [1, 1, None, None, "G1", False])

        with binary.open("ab") as stream:
            stream.write(b"fixture interpreter change")
        failed = subprocess.run(["/bin/bash", "-p", str(helper), str(probe)],
                                env={"CERT_NATIVE_ROOT": str(self.state)}, text=True, capture_output=True)
        self.assertNotEqual(failed.returncode, 0)
        self.assertIn("interpreter hash mismatch", failed.stderr)

    def test_sut_and_performance_inputs_reach_harness_only(self):
        directory, _ = fake_runtime(self.root)
        stage_controller(directory, self.state)
        keys = ("CERT_SUT", "CERT_SUT_SHA256", "CERT_PERF_SEQUENCE", "PERF_OWNER", "PERF_OFFLINE",
                "DATASETS_DIR", "TELEMETRY_YAML", "WARMUP", "DURATION", "CERT_G1_ATTEMPT3_EVIDENCE", "CERT_TEST_LLM_BIN")
        expected = {key: f"fixture-{i}" for i, key in enumerate(keys)}
        command = ["/bin/bash", "-p", directory / "native_python.sh", "-c",
                   "import os,json,sys; print(json.dumps({k:os.environ.get(k) for k in sys.argv[1:]}))", *keys]
        with patch.dict(os.environ, {**expected, "CERT_NATIVE_ROOT": str(self.state)}):
            self.assertEqual(json.loads(subprocess.check_output(command)), expected)
            self.assertFalse(set(keys) & native_lane.native_server.server_environment().keys())

    def test_manifest_selects_controller_before_guest_python(self):
        common = native_lane.HERE / "common.sh"
        command = ('source "$1"; python3() { echo ambient; return 1; }; '
                   'cert_native_python() { echo managed; return 1; }; '
                   'if [[ $3 == absent ]]; then jq() { return 127; }; fi; '
                   'cert_parse G1 --candidate "$2/bench" --baseline "$2/bench" '
                   '--out "$2/output-$3" --manifest "$2/lane.json"')
        def select(mode, tools):
            self.manifest.write_text(json.dumps({"lanes": {"G1": {"mode": mode, "owner": "native label café"}}}, indent=2))
            return subprocess.run(["/bin/bash", "-p", "-c", command, "_", common, self.root, tools],
                                  capture_output=True, text=True)
        self.assertEqual(select("docker", "absent").stdout.strip(), "ambient")
        self.assertEqual(select("native", "present").stdout.strip(), "managed")
        self.manifest.write_text(r'{"lanes":{"G1":{"m\u006fde":"nati\u0076e"}}}')
        escaped = subprocess.run(["/bin/bash", "-p", "-c", command, "_", common, self.root, "escaped"],
                                 capture_output=True, text=True)
        self.assertEqual(escaped.stdout.strip(), "managed")
        missing = select("native", "absent")
        self.assertNotEqual(missing.returncode, 0)
        self.assertEqual(missing.stdout, "")

    def test_plan_keeps_historical_exit_code_on_failure(self):
        run = subprocess.run(["/bin/bash", "-p", "-c",
                              'source "$1"; python3() { return 7; }; cert_parse G1 --plan || exit "$?"',
                              "_", native_lane.HERE / "common.sh"])
        self.assertEqual(run.returncode, 10)

    def test_shell_preload_guard_precedes_managed_python(self):
        directory, _ = fake_runtime(self.root)
        stage_controller(directory, self.state)
        helper = directory / "native_python.sh"
        preload = self.root / "ld.so.preload"
        helper.write_text(helper.read_text().replace("/etc/ld.so.preload", str(preload)))
        cmd = ["/bin/bash", "-p", helper, "-c", "print('managed')"]
        env = {"CERT_NATIVE_ROOT": str(self.state)}
        self.assertEqual(subprocess.check_output(cmd, env=env, text=True).strip(), "managed")
        for dangling in (False, True):
            if dangling:
                preload.symlink_to("missing")
            else:
                preload.touch()
            result = subprocess.run(cmd, env=env, capture_output=True, text=True)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("system loader preload is present", result.stderr)
            preload.unlink()

    def test_cleanup_rechecks_late_listener_and_defers_publication(self):
        import socket
        with socket.socket() as listener:
            listener.bind(("127.0.0.1", 0))
            self.config["port"] = listener.getsockname()[1]
        # Test the actual helper through the lane entry point. The fixture wheel
        # checks the exact engine argv before opening its real socket.
        import test_native_server
        with patch.object(test_native_server, "ENGINE", test_native_server.ENGINE.replace("'model'", "'Qwen/Qwen3-8B'")):
            directory, self.config["native"] = fake_runtime(self.root)
        controller_python = stage_controller(directory, self.state)
        self.manifest.write_text(json.dumps({"candidate_sha": REVISION, "candidate_binary_sha256": self.hash,
                                             "baseline_binary_sha256": self.hash, "lanes": {"G1": self.config}}))
        env = {"CERT_MODE": "native", "CERT_NATIVE_ROOT": str(self.state), "CERT_MANIFEST": str(self.manifest),
               "CERT_MANIFEST_SHA": manifest_tool.sha256_file(self.manifest), "CERT_LANE": "G1",
               "CERT_CANDIDATE": str(self.bin), "CERT_BASELINE": str(self.bin), "CUDA_VISIBLE_DEVICES": "0"}
        def call(action, check=True):
            return subprocess.run(["/bin/bash", "-p", directory / "native_python.sh", directory / "native_lane.py", action], env={**os.environ, **env}, capture_output=True,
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
        with self.assertRaisesRegex(ValueError, "missing retained native runtime freeze"):
            result_writer.publish_native(self.root)
        import native_binding
        import native_venv
        controller_sha = manifest_tool.sha256_file(controller_python)
        with (patch.object(native_binding, "LOCKS", directory / "locks"),
              patch.object(native_venv, "LOCKS", directory / "locks"),
              patch.object(native_venv, "interpreter_sha256", return_value=controller_sha)):
            binding = native_binding.freeze_runtime(self.config["native"])
            (self.evidence / "native-freeze.json").write_text(json.dumps({"native_runtime": binding}))
            result_writer.publish_native(self.root)
        result = json.loads((self.root / "results" / target.name).read_text())
        self.assertEqual(result["versions"]["native_servers"]["primary-0001"]["lock_sha256"], self.config["native"]["lock"]["sha256"])
        cleanup_path = "evidence/primary-0001-native-cleanup.json"
        self.assertEqual(result["output_hashes"][cleanup_path], manifest_tool.sha256_file(self.root / cleanup_path))
        cleanup = json.loads((self.root / cleanup_path).read_text())
        self.assertIn(cleanup["process_tracking"], ("session-and-subreaper-only", "cgroup-and-subreaper"))
        self.assertTrue(cleanup["signal_methods"])
        self.assertLessEqual(set(cleanup["signal_methods"]), {"pidfd", "pid-start-time"})
        (self.evidence / "primary-0001-native-cleanup.json").write_text("{}")
        with self.assertRaisesRegex(ValueError, "cleanup evidence changed"):
            result_writer.with_native_receipts(self.root, result)
