# Copyright (c) 2026 Metrum AI, Inc.
# SPDX-License-Identifier: Apache-2.0
"""Exercise the pinned serving CLI's argument parser without starting a server."""
import json
import os
from importlib.metadata import version
from pathlib import Path

import yaml

# The official CUDA wheel also supports constructing its CLI on a CPU host.
os.environ["VLLM_TARGET_DEVICE"] = "cpu"
from vllm.entrypoints.common.cli_args import make_arg_parser, validate_parsed_serve_args
from vllm.reasoning import ReasoningParserManager
from vllm.tool_parsers import ToolParserManager
from vllm.utils.argparse_utils import FlexibleArgumentParser


def verify():
    if version('vllm') != '0.35.0':
        raise ValueError('run this check with the reviewed vLLM 0.35.0 environment')
    parser = make_arg_parser(FlexibleArgumentParser())
    root = Path(__file__).resolve().parents[3]
    config = yaml.safe_load((root / '.claude/skills/campaign/serving/ci-smoke.yaml').read_text())
    expectations = {
        'llm': {'max_model_len': 32768, 'max_num_seqs': 128, 'reasoning_parser': 'qwen3'},
        'vlm': {'max_model_len': 128000, 'limit_mm_per_prompt': {'video': 0},
                'async_scheduling': True, 'mm_processor_cache_gb': 0},
        'asr': {'max_model_len': 448},
    }
    for modality, expected in expectations.items():
        spec = config[modality]
        args = parser.parse_args([spec['model'], *spec['args']])
        validate_parsed_serve_args(args)
        check_values(args, expected)
    g5_limit = json.loads(Path(__file__).with_name('hybrid-serving-pins.json').read_text())['max_num_seqs']['G5']
    for tool in ('hermes', 'qwen3_xml'):
        args = parser.parse_args(['--reasoning-parser', 'qwen3', '--enable-auto-tool-choice',
                                  '--tool-call-parser', tool, '--no-enable-prefix-caching',
                                  '--gpu-memory-utilization', '0.45', '--max-num-seqs', str(g5_limit)])
        validate_parsed_serve_args(args)
        check_values(args, {'reasoning_parser': 'qwen3', 'enable_auto_tool_choice': True,
                            'tool_call_parser': tool, 'enable_prefix_caching': False,
                            'gpu_memory_utilization': 0.45, 'max_num_seqs': g5_limit})
        if tool not in ToolParserManager.list_registered():
            raise ValueError(f'unregistered tool parser: {tool}')
    perf = parser.parse_args(['--max-model-len', '16384', '--max-num-seqs', '128',
                              '--gpu-memory-utilization', '0.90', '--no-enable-prefix-caching',
                              '--default-chat-template-kwargs', '{"enable_thinking":false}',
                              '--compilation-config', '{"cudagraph_mode":"PIECEWISE"}'])
    validate_parsed_serve_args(perf)
    check_values(perf, {'max_model_len': 16384, 'max_num_seqs': 128,
                        'gpu_memory_utilization': 0.90, 'enable_prefix_caching': False,
                        'default_chat_template_kwargs': {'enable_thinking': False}})
    if perf.compilation_config.cudagraph_mode.name != 'PIECEWISE':
        raise ValueError('compilation configuration lost its PIECEWISE CUDA graph mode')
    if 'qwen3' not in ReasoningParserManager.list_registered():
        raise ValueError('unregistered qwen3 reasoning parser')


def check_values(args, expected):
    for key, value in expected.items():
        actual = getattr(args, key)
        if actual != value:
            raise ValueError(f'{key}: expected {value!r}, parsed {actual!r}')


if __name__ == '__main__':
    verify()
