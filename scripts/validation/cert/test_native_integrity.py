# Copyright (c) 2026 Metrum AI, Inc.
# SPDX-License-Identifier: Apache-2.0
"""CPU controls for retained wheel files and tools used before any target import."""
import base64
import csv
import hashlib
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
