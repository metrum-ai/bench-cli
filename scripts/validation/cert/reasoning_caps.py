# Copyright (c) 2026 Metrum AI, Inc.
# SPDX-License-Identifier: Apache-2.0
"""Token limits for reasoning-only certification fixtures."""

# Answer-producing Qwen3.8-27B streams used at least 10 reasoning tokens in the
# captured terminal and all-truncated cells. End these streams inside reasoning.
REASONING_ONLY_CAP = 2


def edge_token_cap(name):
    return REASONING_ONLY_CAP if name == 'truncated' else 128
