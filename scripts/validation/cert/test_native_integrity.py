# Copyright (c) 2026 Metrum AI, Inc.
# SPDX-License-Identifier: Apache-2.0
"""CPU controls for retained wheel files and tools used before any target import."""
import base64
import csv
import hashlib
import subprocess
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

import native_venv as runtime


class IntegrityTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.venv = self.root / "venv"
        self.bin = self.venv / "bin"
        self.bin.mkdir(parents=True)
        self.base = self.root / "python" / f"cpython-{runtime.PYTHON_VERSION}-linux-x86_64-gnu/bin/python3.12"
        self.base.parent.mkdir(parents=True)
        self.base.touch(mode=0o755)
        for name in ("python", "python3", "python3.12"):
            (self.bin / name).symlink_to(self.base if name == "python" else "python")
        self.site = self.venv / "lib/python3.12/site-packages"
        self.info = self.site / "example-1.dist-info"
        self.info.mkdir(parents=True)
        self.record = self.info / "RECORD"
        self.module = self.site / "example.py"
        self.module.write_text("answer = 4\n")
        digest = base64.urlsafe_b64encode(hashlib.sha256(self.module.read_bytes()).digest()).rstrip(b"=").decode()
        with self.record.open("w", newline="") as f:
            writer = csv.writer(f)
            writer.writerow(["example.py", "sha256=" + digest, self.module.stat().st_size])
            writer.writerow(["example-1.dist-info/RECORD", "", ""])

    def test_inspection_authenticates_wheel_payload_and_ownership(self):
        original = runtime.verify_records(self.venv, self.site)
        self.assertRegex(original, r"^[a-f0-9]{64}$")
        for name in ("extra.pth", "sitecustomize.py", "package/extra.py", "package/cache.pyc"):
            with self.subTest(name=name):
                extra = self.site / name
                extra.parent.mkdir(exist_ok=True)
                extra.touch()
                with self.assertRaisesRegex(ValueError, "unowned"):
                    runtime.verify_records(self.venv, self.site)
                extra.unlink()
        self.module.write_text("answer = 5\n")
        with self.assertRaisesRegex(ValueError, "RECORD"):
            runtime.verify_records(self.venv, self.site)

    def test_035_collision_rejects_unknown_bytes_even_if_both_records_claim_them(self):
        backend = self.site / "build_backend.py"
        backend.write_bytes(b"x" * 58696)
        row = f"build_backend.py,{runtime.record_hash(backend)},58696\n"
        for name in ("flashinfer_python-0.7.6.post1", "torch_c_dlpack_ext-0.1.5"):
            directory = self.site / f"{name}.dist-info"
            directory.mkdir()
            (directory / "RECORD").write_text(row)
        with self.assertRaisesRegex(ValueError, "unrecognized shared wheel build backend"):
            runtime.normalize_wheel_records(self.site)
        for record in self.site.glob("*-0.*.dist-info/RECORD"):
            self.assertEqual(record.read_text(), row)

    def test_bin_requires_wheel_ownership_or_uv_bootstrap_identity(self):
        activate = self.bin / "activate.fish"
        activate.write_text("# fixture activation script\n")
        owned = self.bin / "example"
        owned.write_text("#!/bin/sh\nexit 0\n")
        owned.chmod(0o755)
        with self.record.open("a", newline="") as f:
            csv.writer(f).writerow(["../../../bin/example", runtime.record_hash(owned), owned.stat().st_size])
        runtime.verify_records(self.venv, self.site)

        for kind in ("executable", "symlink", "directory", "executable activation", "foreign Python alias"):
            with self.subTest(kind=kind):
                path = self.bin / "c++"
                if kind == "executable":
                    path.touch(mode=0o755)
                elif kind == "symlink":
                    path.symlink_to(owned)
                elif kind == "directory":
                    path.mkdir()
                elif kind == "executable activation":
                    path = activate
                    path.chmod(0o755)
                else:
                    path = self.bin / "python3"
                    path.unlink()
                    path.symlink_to(owned)
                try:
                    with self.assertRaisesRegex(ValueError, "venv/bin"):
                        runtime.verify_records(self.venv, self.site)
                finally:
                    if path == activate:
                        path.chmod(0o644)
                    elif path.is_dir():
                        path.rmdir()
                    else:
                        path.unlink()

    def test_missing_python_alias_cannot_select_host_python(self):
        (self.bin / "python3").unlink()
        with self.assertRaisesRegex(ValueError, "missing or foreign venv/bin interpreter alias: python3"):
            runtime.verify_records(self.venv, self.site)

    def release_config(self):
        lock = runtime.LOCKS / "vllm-0.30.0-cp312-linux-x86_64.txt"
        return {"engine": "vllm", "version": "0.30.0", "python_version": runtime.PYTHON_VERSION,
                "lock": {"path": str(lock), "sha256": runtime.sha256(lock)}}

    def test_build_authenticates_uv_before_install(self):
        uv = self.root / "uv"
        marker = self.root / "uv-executed"
        uv.write_text(f"#!/bin/sh\ntouch '{marker}'\nexit 1\n")
        uv.chmod(0o700)
        real_run = subprocess.run

        def run(command, **kwargs):
            if command[-1] == "platform":  # Independent host-compatibility check.
                return subprocess.CompletedProcess(command, 0)
            return real_run(command, **kwargs)

        with patch.object(runtime.shutil, "which", return_value=str(uv)), patch.object(runtime.subprocess, "run", run):
            with self.assertRaisesRegex(ValueError, "uv executable hash mismatch"):
                runtime.build(self.root / "runtime", self.release_config())
        self.assertFalse(marker.exists())
        self.assertFalse((self.root / "runtime").exists())

    def test_inspect_runs_tree_verifier_before_any_interpreter_execution(self):
        # Keep the expected ELF, wheel records and config valid and corrupt only
        # the managed installation tree. The interpreter records any execution.
        config = self.release_config()
        (self.root / "requirements.lock").write_bytes(Path(config["lock"]["path"]).read_bytes())
        base = self.base
        marker = self.root / "python-executed"
        base.write_text(f"#!/bin/sh\ntouch '{marker}'\nexit 1\n")
        base.chmod(0o700)
        (self.venv / "pyvenv.cfg").write_text(f"home = {base.parent}\ninclude-system-site-packages = false\n")
        engine = self.bin / "vllm"
        engine.touch(mode=0o755)
        with self.record.open("a", newline="") as f:
            csv.writer(f).writerow(["../../../bin/vllm", runtime.record_hash(engine), 0])
        with patch.object(runtime, "interpreter_sha256", return_value=runtime.sha256(base)):
            with self.assertRaisesRegex(ValueError, "CPython installation tree hash mismatch"):
                runtime.inspect(self.root, config)
        self.assertFalse(marker.exists())

    def test_modified_uv_is_rejected_before_execution(self):
        uv = self.root / "uv"
        marker = self.root / "executed"
        uv.write_text(f"#!/bin/sh\ntouch '{marker}'\n")
        uv.chmod(0o700)
        with self.assertRaisesRegex(ValueError, "uv .*mismatch"):
            runtime.verify_uv(uv)
        self.assertFalse(marker.exists())

    def test_tree_pin_covers_stdlib_extension_and_added_python_files(self):
        import shutil
        import subprocess
        helper = self.root / "native_integrity.sh"
        shutil.copyfile(Path(runtime.__file__).with_name(helper.name), helper)
        pins = self.root / "locks/native-tools-linux-x86_64.sha256"
        pins.parent.mkdir()
        python = self.root / "managed"
        library = python / "lib/python3.12"
        extensions = library / "lib-dynload"
        extensions.mkdir(parents=True)
        for path in [library / "calendar.py", extensions / "math.so"]:
            path.write_bytes(b"test fixture")
        def verify(action):
            return subprocess.run(["/bin/bash", "-p", helper, action, python], capture_output=True, text=True)
        pin = verify("tree-hash")
        self.assertEqual(pin.returncode, 0, pin.stderr)
        pins.write_text(pin.stdout.strip() + "  cpython-3.12.12-tree\n")
        self.assertEqual(verify("tree").returncode, 0)
        for path in [library / "calendar.py", extensions / "math.so", library / "sitecustomize.py"]:
            with self.subTest(path=path.name):
                existing = path.read_bytes() if path.exists() else None
                path.write_bytes(b"changed")
                self.assertNotEqual(verify("tree").returncode, 0)
                if existing:
                    path.write_bytes(existing)
                else:
                    path.unlink()

    def test_uv_version_and_hash_are_required_in_generation_receipt(self):
        import native_binding
        lock = runtime.LOCKS / "vllm-0.30.0-cp312-linux-x86_64.txt"
        binding = native_binding.freeze_runtime({"engine": "vllm", "version": "0.30.0",
            "python_version": runtime.PYTHON_VERSION, "lock": {"path": str(lock), "sha256": runtime.sha256(lock)}})
        receipt = {**binding, "python": "/venv/bin/python", "executable": "/venv/bin/vllm",
                   "wheel_records_sha256": "d"*64, "installed_distributions": runtime.locked_packages(lock)}
        native_binding.check_generation(binding, receipt)
        for field in ("uv_version", "uv_sha256", "interpreter_tree_sha256", "wheel_records_sha256"):
            with self.subTest(field=field), self.assertRaises(ValueError):
                native_binding.check_generation(binding, {k:v for k,v in receipt.items() if k != field})
