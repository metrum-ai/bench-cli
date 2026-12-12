# Copyright (c) 2026 Metrum AI, Inc.
# SPDX-License-Identifier: Apache-2.0
"""Bind native process lifecycles to frozen certification lane identities."""
import argparse
import fcntl
import json
import os
from pathlib import Path
import secrets
import shutil
import subprocess
import sys

HERE = Path(__file__).resolve().parent
if __name__ == "__main__":
    sys.path.append(str(HERE))  # Isolated Python omits the frozen harness directory.

import manifest_tool
import native_server
ROLES = ("primary", "second", "vlm", "exporter")
# Native teardown includes a full installed-file verification after termination.
STOP_TIMEOUT = native_server.OCI_VERIFY_TIMEOUT + 30


def command(action, role="primary"):
    return ["/bin/bash", "-p", str(HERE / "native_python.sh"), str(Path(__file__).resolve()), action, role]


def restart_commands(identifier):
    if os.environ.get("CERT_MODE") == "native":
        return command("kill"), command("start")
    return ["docker", "kill", identifier], ["docker", "start", identifier]


def states(root, role):
    return sorted(root.glob(f"{role}-[0-9][0-9][0-9][0-9]"))


def control(action, state, owner, port):
    return ["/bin/bash", "-p", str(HERE / "native_python.sh"), str(HERE / "native_server.py"), action,
            "--state-dir", str(state / "server"), "--owner", owner, "--port", str(port)]


def control_environment():
    env = native_server.server_environment()
    for name in ("CERT_NATIVE_OCI_LAYOUT", "CERT_NATIVE_BOOTSTRAP", "CERT_NATIVE_BOOTSTRAP_SHA256", "POD_NAME"):
        if name in os.environ:
            env[name] = os.environ[name]
    return env


def lane_environment():
    """Environment for the harness controller, including its frozen lane inputs."""
    env = control_environment()
    for name in ("CERT_MODE", "CERT_NATIVE_ROOT", "CERT_MANIFEST", "CERT_MANIFEST_SHA",
                 "CERT_LANE", "CERT_SHA", "CERT_CANDIDATE", "CERT_BASELINE", "CERT_HF_HUB_CACHE",
                 "SERVE_OUT", "CARGO_NET_OFFLINE", "RUSTUP_HOME"):
        if name in os.environ:
            env[name] = os.environ[name]
    return env


def retain(state, evidence, name):
    source = state / "server" / name
    target = evidence / f"{state.name}-{name}"
    if target.exists():
        if target.read_bytes() != source.read_bytes():
            raise ValueError(f"native evidence changed: {target.name}")
    else:
        shutil.copyfile(source, target)


def operate(action, role, root, evidence, config=None):
    history = states(root, role)
    env = control_environment()
    if action == "start":
        if history and not (history[-1] / "closed").is_file():
            raise ValueError(f"{role} already owns a server")
        state = root / f"{role}-{len(history) + 1:04}"
        state.mkdir()
        binding = config["vlm"] if role == "vlm" else config
        modality = {"L2": "vlm", "L3": "asr", "L4": "imagegen"}.get(os.environ["CERT_LANE"], "llm")
        if role == "vlm":
            modality = "vlm"
        port = 9090 if role == "exporter" else config["second_port" if role == "second" else "port"]
        owner = secrets.token_hex(16)
        (state / "binding.json").write_text(json.dumps({"owner": owner, "port": port}))
        identity = state / "engine.json"
        identity.write_text(json.dumps(config["native"]))
        if os.environ["CERT_LANE"] in ("L1", "L2", "L3", "L4") and role == "primary":
            # The live-modality catalog requires the candidate's xtask path.
            repo = HERE.parents[2]
            env = lane_environment()
            head = subprocess.check_output(["git", "-C", repo, "rev-parse", "HEAD"], text=True, env=env).strip()
            if head != os.environ["CERT_SHA"]:
                raise ValueError("candidate xtask checkout SHA mismatch")
            subprocess.run(["git", "-C", repo, "diff", "--quiet", "HEAD", "--"], check=True, env=env)
            launch = ["cargo", "--locked", "xtask", "serve", modality, "start", "--root", str(HERE.parents[2]),
                      "--mode", "native", "--native-config", str(identity), "--native-state-dir", str(state / "server"),
                      "--cert-owner", owner, "--model", binding["model"], "--model-revision", binding["revision"],
                      "--image", binding["image"], "--port", str(port), "--native-args-json=" + json.dumps(binding["server_flags"]),
                      "--notes", "Pinned release certification serving configuration",
                      "--sources", "https://huggingface.co/" + binding["model"],
                      "--no-replace", "--loopback-only", "--hub-cache-only", "--offline"]
        elif role == "exporter":
            binary = config["all_smi_binary"]
            launch = control("start", state, owner, port) + [
                "--modality", "exporter", "--binary", binary["path"], "--sha256", binary["sha256"],
                "--", "api", "--bind", "127.0.0.1", "--port", str(port), "--interval", "1", "--processes=false"]
        else:
            launch = control("start", state, owner, port) + [
                "--config", str(identity), "--image", binding["image"], "--modality", modality,
                "--model", binding["model"], "--revision", binding["revision"], "--", *binding["server_flags"]]
        if os.environ.get("CERT_HF_HUB_CACHE"):
            env.update(HF_HOME=os.environ["CERT_HF_HUB_CACHE"], HF_HUB_CACHE=os.environ["CERT_HF_HUB_CACHE"],
                       HF_HUB_OFFLINE="1")
        with (state / "launch.log").open("wb") as log:
            subprocess.run(launch, check=True, stdout=log, stderr=subprocess.STDOUT, env=env)
        retain(state, evidence, "native-provenance.json")
        print(owner)
        return
    if not history:
        raise ValueError(f"missing native ownership record for {role}")
    state = history[-1]
    binding = json.loads((state / "binding.json").read_text())
    if action in ("stop", "kill") and (state / "closed").is_file():
        return
    subprocess.run(control(action, state, binding["owner"], binding["port"]), check=True, env=control_environment())
    if action in ("stop", "kill"):
        retain(state, evidence, "native-provenance.json")
        retain(state, evidence, "native-cleanup.json")
        (state / "closed").touch(exist_ok=False)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=("start", "stop", "kill", "logs", "status", "finish"))
    parser.add_argument("role", nargs="?", choices=ROLES, default="primary")
    args = parser.parse_args()
    root = Path(os.environ["CERT_NATIVE_ROOT"])
    # Serialize start/restart against teardown, including interrupted child runners.
    with (root / ".lane-lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        dispatch(args, root)


def dispatch(args, root):
    evidence = root.parent / "evidence"
    sealed = root / "teardown-started"
    if args.action == "finish":
        sealed.touch()
        # A killed child may leave a second server running. Tear it down first
        # because G4 reuses the primary server's listening port.
        errors = []
        for role in reversed(ROLES):
            if states(root, role):
                try:
                    operate("stop", role, root, evidence)
                except (OSError, ValueError, subprocess.SubprocessError) as exc:
                    errors.append(f"{role}: {exc}")
        receipts = []
        for role in ROLES:
            for state in states(root, role):
                try:
                    binding = json.loads((state / "binding.json").read_text())
                    subprocess.run(control("verify", state, binding["owner"], binding["port"]), check=True, env=control_environment())
                    receipts.append({"generation": state.name, "owner": binding["owner"], "port": binding["port"],
                                     "provenance_sha256": manifest_tool.sha256_file(evidence / f"{state.name}-native-provenance.json"),
                                     "cleanup_sha256": manifest_tool.sha256_file(evidence / f"{state.name}-native-cleanup.json")})
                except (OSError, ValueError, subprocess.SubprocessError) as exc:
                    errors.append(f"{state.name}: {exc}")
        if not any(states(root, role) for role in ROLES):
            errors.append("native lane has no ownership evidence")
        if errors:
            raise ValueError("; ".join(errors))
        with (evidence / "server-stop.txt").open("x") as stream:
            json.dump({"mode": "native", "servers": receipts}, stream, indent=2)
        return
    config = None
    if args.action == "start":
        if sealed.exists():
            raise ValueError("teardown has started")
        manifest = Path(os.environ["CERT_MANIFEST"])
        if manifest_tool.sha256_file(manifest) != os.environ["CERT_MANIFEST_SHA"]:
            raise ValueError("frozen native lane manifest changed")
        _, config = manifest_tool.load_manifest(manifest, os.environ["CERT_LANE"], os.environ["CERT_CANDIDATE"],
                                                os.environ["CERT_BASELINE"], os.environ["CUDA_VISIBLE_DEVICES"])
        if config.get("mode") != "native":
            raise ValueError("native server requires a native lane")
    operate(args.action, args.role, root, evidence, config)


if __name__ == "__main__":
    main()
