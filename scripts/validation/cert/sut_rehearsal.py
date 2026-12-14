# Copyright (c) 2026 Metrum AI, Inc.
# SPDX-License-Identifier: Apache-2.0
"""Exercise SUT generation and both real parsers offline during before-freeze."""
import json
import sys
import tempfile
from pathlib import Path
from unittest.mock import patch

from case_launcher import prepare_sut
from freeze_case import pin


def rehearse(generator, candidate, baseline):
    with tempfile.TemporaryDirectory() as temporary:
        root = Path(temporary)
        model = "Qwen/Qwen3.8-27B"
        revision = "37561816e66b5b9153b1b64c10968c18c1e6f4a0"
        gpu = {"model": "CPU fixture", "count": 1, "memory_gb": 80}
        # A missing nvidia-smi leaves GPU inventory for the declared overlay.
        # Isolate only the generator's PATH. The CLI paths are absolute.
        for index, (fields, error) in enumerate([
                (gpu, None), ({**gpu, "name": "invalid"}, "unknown field"),
                ({**gpu, "memory_gb": 8.5}, "invalid type")]):
            attempt = root / str(index)
            attempt.mkdir()
            overlay = attempt / "overlay.json"
            overlay.write_text(json.dumps({"gpu": fields, "driver_version": "CPU fixture",
                "runtime": {"name": "fixture", "version": "1", "config": "CPU"}}))
            lane = attempt / "lane.json"
            lane.write_text(json.dumps({"lanes": {"L1": {"model": model,
                "revision": revision, "sut_overlay": pin(overlay)}}}))
            manifest = {"lane": "L1", "lane_manifest": pin(lane), "sut_generator": pin(generator),
                        "candidate": pin(candidate), "baseline": pin(baseline)}
            with patch.dict("os.environ", {"PATH": temporary}):
                try:
                    path = prepare_sut(manifest, attempt)
                except ValueError as exc:
                    if error is None or error not in str(exc):
                        raise
                else:
                    if error:
                        raise ValueError(f"SUT parser accepted malformed GPU {fields}")
                    print(f"CPU SUT parser rehearsal passed: {pin(path)['sha256']}")


if __name__ == "__main__":
    rehearse(*map(Path, sys.argv[1:]))
