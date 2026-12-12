# Copyright (c) 2026 Metrum AI, Inc.
# SPDX-License-Identifier: Apache-2.0
"""Bind native serving receipts to the managed interpreter and committed package lock."""
import hashlib
import json
from pathlib import Path
import re

LOCKS = Path(__file__).resolve().with_name("locks")


def freeze_runtime(config):
    from native_venv import interpreter_sha256, locked_packages, tool_pins

    if not isinstance(config, dict) or set(config) != {"engine", "version", "python_version", "lock"}:
        raise ValueError("native runtime requires engine, version, python_version and a committed lock")
    engine = config["engine"]
    pin = config["lock"]
    if (engine not in ("vllm", "vllm-omni") or not isinstance(config["version"], str)
            or not isinstance(pin, dict) or set(pin) != {"path", "sha256"}
            or not isinstance(pin["path"], str) or not Path(pin["path"]).is_absolute()):
        raise ValueError("invalid native runtime lock or engine")
    path = Path(pin["path"])
    committed = LOCKS / path.name
    if (not committed.is_file() or committed.is_symlink() or not path.is_file()
            or hashlib.sha256(committed.read_bytes()).hexdigest() != pin["sha256"]
            or path.read_bytes() != committed.read_bytes()):
        raise ValueError("native lock differs from the committed lock")
    packages = locked_packages(committed)
    if packages.get(engine) != config["version"]:
        raise ValueError("native engine version differs from the committed lock")
    return {"engine": engine, "version": config["version"], "python_version": config["python_version"],
            "interpreter_sha256": interpreter_sha256(config["python_version"]),
            "lock_name": path.name, "lock_sha256": pin["sha256"], **tool_pins()}


def check_binding(binding):
    name = binding["lock_name"]
    if not isinstance(name, str) or Path(name).name != name:
        raise ValueError("invalid native lock filename")
    config = {key: binding[key] for key in ("engine", "version", "python_version")}
    config["lock"] = {"path": str(LOCKS / name), "sha256": binding["lock_sha256"]}
    if binding != freeze_runtime(config):
        raise ValueError("native runtime differs from committed inputs")


def check_generation(binding, source):
    from native_venv import locked_packages

    check_binding(binding)
    if any(source.get(key) != binding[key] for key in ("engine", "version", "python_version", "interpreter_sha256",
            "interpreter_tree_sha256", "uv_version", "uv_sha256", "lock_sha256")):
        raise ValueError("native generation differs from frozen lock, interpreter or engine")
    if not re.fullmatch(r"[a-f0-9]{64}", str(source.get("wheel_records_sha256", ""))):
        raise ValueError("native generation lacks verified wheel RECORD evidence")
    if any(not isinstance(source.get(key), str) or not Path(source[key]).is_absolute() for key in ("python", "executable")):
        raise ValueError("native generation lacks absolute managed runtime paths")
    if source.get("installed_distributions") != locked_packages(LOCKS / binding["lock_name"]):
        raise ValueError("installed native distribution inventory differs from the committed lock")


def check_result(root, record, expected=None):
    from execution_evidence import digest
    from result_writer import with_native_receipts

    root = Path(root).resolve()
    freeze_key = "evidence/native-freeze.json"
    freeze = root / freeze_key
    versions = record.get("versions", {})
    inputs = record.get("input_hashes", {})
    paths = record.get("evidence_paths", [])
    if not (expected or "native_servers" in versions or freeze.exists() or "native_lock" in inputs
            or (root / "evidence/primary-0001-native-provenance.json").exists()):
        return
    if freeze_key not in paths or freeze.resolve() != root / freeze_key:
        raise ValueError("missing retained native runtime freeze")
    manifest = json.loads(freeze.read_bytes())
    binding = manifest["native_runtime"]
    if ((expected and binding != expected)
            or record["ID"] not in manifest["cases"] or manifest["candidate_sha"] != record["candidate_sha"]
            or inputs.get("native_lock") != binding["lock_sha256"] or inputs.get("native_freeze") != digest(freeze)
            or record.get("output_hashes", {}).get(freeze_key) != digest(freeze)):
        raise ValueError("native evidence does not match frozen runtime")
    checked = with_native_receipts(root, record)
    if checked["versions"] != versions or set(checked["evidence_paths"]) != set(paths):
        raise ValueError("native server evidence differs from verified receipts")
    servers = versions["native_servers"]
    declared = {f"{name}-native-{kind}.json" for name in servers for kind in ("provenance", "cleanup")}
    retained = {p.name for kind in ("provenance", "cleanup") for p in (root / "evidence").glob(f"*-native-{kind}.json")}
    if declared != retained:
        raise ValueError("native generation inventory differs from retained evidence")
    for name, source in servers.items():
        if name.startswith("exporter-"):
            if set(source) != {"binary_sha256"} or not re.fullmatch(r"[a-f0-9]{64}", source["binary_sha256"]):
                raise ValueError("invalid native exporter identity")
