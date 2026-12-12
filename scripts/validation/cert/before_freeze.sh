#!/usr/bin/env bash
# Copyright (c) 2026 Metrum AI, Inc.
# SPDX-License-Identifier: Apache-2.0
# Offline REL-001 classifier plus docs/help/schema/export-label checks.
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"
[[ $# == 4 && "$1" =~ ^[0-9a-f]{40}$ && "$2" =~ ^v[0-9]+\.[0-9]+\.[0-9]+([.-][a-zA-Z0-9.-]+)?$ ]] || { echo 'usage: before_freeze.sh <candidate-sha> <release> <selection.json> <milestone.json>' >&2; exit 2; }
[[ "$(git -C "$ROOT" rev-parse HEAD)" == "$1" ]] || { echo 'candidate checkout SHA mismatch' >&2; exit 1; }
[[ -z "$(git -C "$ROOT" status --porcelain --untracked-files=no)" ]] || { echo 'candidate checkout has tracked modifications' >&2; exit 1; }
python3 -c 'import sys; sys.version_info >= (3, 12) or sys.exit("certification harness requires Python 3.12 or newer")'
python3 "$ROOT/scripts/validation/cert/feature_coverage.py" \
  --candidate-sha "$1" --release "$2" --selection "$3" --milestone "$4" \
  --catalog "$ROOT/docs/RELEASE_CERTIFICATION_CATALOG.csv" --coverage "$ROOT/docs/releases/$2/feature-coverage.json"
cd "$ROOT/scripts/validation/cert"
python3 -m unittest test_release_prerelease test_feature_coverage
cd "$ROOT"
# Documentation command fixtures and generated-help tools resolve binaries at
# the checkout-local target/debug path; an inherited shared target cannot serve
# that contract. Build every required CLI fixture before running the audit.
unset CARGO_TARGET_DIR
cargo build --locked --bins
python3 scripts/validation/cert/sut_rehearsal.py target/debug/metrum-ai-bench-cli target/debug/metrum-ai-bench-cli-llm target/debug/metrum-ai-bench-cli-llm
cargo xtask check-headers
cargo xtask check-docs
cargo xtask render-cli-help --check
cargo xtask render-data-points --check
cargo test --test schema_migration --test data_points --test cli_docs
printf 'BEFORE-FREEZE-OK %s\n' "$1"
