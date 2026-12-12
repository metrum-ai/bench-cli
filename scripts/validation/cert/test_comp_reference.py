# Copyright (c) 2026 Metrum AI, Inc.
# SPDX-License-Identifier: Apache-2.0
"""Synthetic reference alignment tests; no GPU result is implied."""
import base64
import csv
import json
import os
import subprocess
import sys
import tempfile
from types import SimpleNamespace
from unittest.mock import patch
from pathlib import Path
import unittest

import comp_reference_checks as check
import trace_proxy


class ReferenceChecksTests(unittest.TestCase):
    def fixture(self):
        model = "Qwen/Qwen3-8B"
        order, events, rows = [], [], []
        def chunk(i, timestamp, value):
            data = b'data: ' + json.dumps(value).encode() + b'\n\n'
            return {"request": i, "kind": "chunk", "monotonic_ns": timestamp, "bytes_b64": base64.b64encode(data).decode()}
        for i in range(64):
            prompt = f"question-{i}"
            body = {"messages": [{"role": "user", "content": prompt}], "model": model,
                    "max_tokens": 4096, "temperature": 0, "seed": 42, "stream": True, "chat_template_kwargs": {"enable_thinking": True}}
            identity = trace_proxy.request_identity(json.dumps(body).encode())
            order.append({"seq": i, "prompt_sha256_16": identity["prompt_sha256"][:16], "prompt_sha256": identity["prompt_sha256"]})
            sent = 1_000_000_000 + i * 2_000_000_000
            events += [{"request": i, "kind": "request_identity", **identity},
                       {"request": i, "kind": "send", "monotonic_ns": sent},
                       chunk(i, sent + 100_000_000, {"choices": [{"index": 0, "delta": {"role": "assistant", "content": ""}}]}),
                       chunk(i, sent + 200_000_000, {"choices": [{"index": 0, "delta": {"reasoning_content": "r"}}]}),
                       chunk(i, sent + 600_000_000, {"choices": [{"index": 0, "delta": {"content": "a"}}]}),
                       chunk(i, sent + 700_000_000, {"choices": [], "usage": {"prompt_tokens": 2, "completion_tokens": 3}}),
                       {"request": i, "kind": "complete", "monotonic_ns": sent + 1_000_000_000}]
            rows.append({"schema_version": "bench.request.v5", "phase": "measure", "seq": i, "error": None,
                         "answer_completed": True, "usage_prompt_tokens_present": True, "usage_completion_tokens_present": True,
                         "prompt_tokens": 2, "completion_tokens": 3, "ttft_s": .2})
        rows.append({"schema_version": "bench.summary.v5", "attempted": 64, "window_seconds": 127,
                     "completion_tokens_total": 192, "completion_tokens_per_second": 192 / 127})
        ref = {"completed": 64, "failed": 0, "input_lens": [2] * 64, "output_lens": [3] * 64,
               "ttfts": [.1] * 64, "generated_texts": ["a"] * 64, "errors": [""] * 64,
               "duration": 127, "total_output_tokens": 192, "output_throughput": 192 / 127}
        return "\n".join(map(json.dumps, rows)), "\n".join(map(json.dumps, events)), ref, order

    def test_two_definitions_are_distinct_and_development_only(self):
        data, trace, ref, order = self.fixture()
        result = check.compare(data, trace, ref, trace, order, 'Qwen/Qwen3-8B', 4096)
        self.assertTrue(result['reference_ttft_aligned'])
        self.assertTrue(result['throughput_within_10_percent'])
        self.assertAlmostEqual(-.1, result['first_choices_minus_first_any_median_s'])
        gaps = check.observed_clock_gaps(trace)
        self.assertEqual(64, gaps['paired_streams'])
        self.assertAlmostEqual(.1, gaps['first_choices_p50_s'])
        self.assertAlmostEqual(.2, gaps['first_any_p50_s'])
        self.assertAlmostEqual(-.1, gaps['first_choices_minus_first_any_median_s'])
        self.assertIn('not release certification', result['criteria_status'])
        wrong = {**ref, 'ttfts': [.2] * 64}
        with self.assertRaises(ValueError):
            check.compare(data, trace, wrong, trace, order, 'Qwen/Qwen3-8B', 4096)
        bad_order = list(order); bad_order[0] = {**bad_order[0], 'prompt_sha256': '0' * 64}
        with self.assertRaises(ValueError):
            check.compare(data, trace, ref, trace, bad_order, 'Qwen/Qwen3-8B', 4096)

    def test_native_reference_uses_isolated_pinned_wheel_environment(self):
        import comp_reference_runner
        import native_server
        import test_native_server
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            engine = root / "native-state"
            engine.mkdir(parents=True)
            source = ("import json, os, sys\ndef main():\n"
                      "    print(json.dumps([sys.flags.isolated, sys.flags.no_site, "
                      "os.getenv('VLLM_PLUGINS'), os.getenv('LD_BIND_NOW'), sys.argv[1:]]))\n")
            with patch.object(test_native_server, "ENGINE", source):
                helper, config = test_native_server.fake_runtime(root)
            with patch.object(native_server, "__file__", str(helper / "native_server.py")):
                receipt = native_server.runtime_module().build(engine / "runtime", config)
            evidence = root / "evidence"
            evidence.mkdir()
            (evidence / "primary-0001-native-provenance.json").write_text(json.dumps(receipt))
            args = SimpleNamespace(out=root)
            home = native_server.create_home(engine, "a" * 32)
            with (patch.dict(os.environ, VLLM_PLUGINS="unreviewed", LD_BIND_NOW="1"),
                  patch.object(native_server, "__file__", str(helper / "native_server.py"))):
                command, env = comp_reference_runner.native_reference(args, {"native": config}, home)
            value = subprocess.check_output([*command, "bench", "serve"], env=env, text=True)
            self.assertEqual(json.loads(value), [1, 0, None, None, ["bench", "serve"]])

            for key in ("python_version", "engine", "version", "lock_sha256", "interpreter_sha256", "python"):
                with self.subTest(key=key):
                    (evidence / "primary-0001-native-provenance.json").write_text(json.dumps({**receipt, key: "other"}))
                    with (patch.object(native_server, "__file__", str(helper / "native_server.py")),
                          self.assertRaisesRegex(ValueError, "differs from the serving environment")):
                        comp_reference_runner.native_reference(args, {"native": config}, home)

    def test_catalog_keeps_reference_clocks_distinct(self):
        catalog = Path(__file__).resolve().parents[3] / 'docs' / 'RELEASE_CERTIFICATION_CATALOG.csv'
        with catalog.open(newline='', encoding='utf-8') as file:
            rows = [row for row in csv.DictReader(file) if row['ID'] == 'BC-COMP-002']
        self.assertEqual(1, len(rows))
        row = rows[0]
        self.assertEqual(('per-release', 'extended'), (row['Cadence'], row['Selection']))
        criteria = row['Pass criteria']
        self.assertIn("native TTFT p50 only against (a)", criteria)
        self.assertIn("signed gap `(a) - (b)`", criteria)
        self.assertIn("do not relabel (a) as first-any", criteria)
        self.assertIn("Missing populations, usage, timing, source identity, or evidence block a pass", criteria)

    def test_request_text_normalization_and_settings(self):
        body = {"messages": [{"role": "user", "content": "hi"}], "model": "m", "max_tokens": 5,
                "chat_template_kwargs": {"enable_thinking": True}, "temperature": 0}
        one = trace_proxy.request_identity(json.dumps(body).encode())
        body['messages'][0]['content'] = [{'type': 'text', 'text': 'hi'}]
        body['max_completion_tokens'] = body.pop('max_tokens')
        self.assertEqual(one, trace_proxy.request_identity(json.dumps(body).encode()))
        body['messages'][0]['content'] = [{'type': 'image_url', 'image_url': 'private'}]
        with self.assertRaises(ValueError):
            trace_proxy.request_identity(json.dumps(body).encode())


if __name__ == '__main__':
    unittest.main()
