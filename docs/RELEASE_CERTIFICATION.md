<!-- Copyright (c) 2026 Metrum AI, Inc. -->
<!-- SPDX-License-Identifier: Apache-2.0 -->

# Release certification

Metrum AI release certification uses the stable case IDs in
[RELEASE_CERTIFICATION_CATALOG.csv](RELEASE_CERTIFICATION_CATALOG.csv). The
catalog describes both implemented checks and proposed checks: a catalog entry
is not proof that a check ran or passed. The public copy omits deployment
provider, cost and host details. Keep case IDs and criteria stable; review and
version any change before a candidate is evaluated.

## Policy

Before certification, freeze the candidate commit, prior release binary,
case definitions, input hashes, seeds, server and model revisions, and any
pre-existing tolerance exceptions, changed-file list, ordered release history and
selection before execution. Run all selected pre-tag cases against that
candidate. Existing mandatory PR checks remain independent and are not weakened
by certification sampling. Run GPU cases only after separate explicit authorization. A skipped job, green
path-filter stub, missing data, unavailable dependency or unimplemented case
is not a pass. A failure is retained and repeated unchanged; fixing code
creates a new candidate and requires rerunning the required cases. N/A needs a
specific technical justification and independent approval before the case.

### Measured and validation-only builds

Certify the shipped feature profile: measured cases use the exact non-publishing
pretag workflow artifact built with `--features otlp` only, except the explicitly
scoped BC-GPU-010 fallback cell described below.
Dispatch `pretag-certification.yml` on the frozen public ref with explicit
candidate SHA and matching source version. Download its Linux x86_64 release
artifact using `gh run download`, verify the workflow-produced archive checksum,
and record run ID, artifact name, archive/binary SHA-256, features and source.
Locally compiled measured binaries are never certification evidence. Do not
enable `tokenizer` in the shipped artifact or silently substitute feature-enabled builds.

BC-GPU-010 has four required cells. Truncated, empty and missing-usage cells use
shipped `otlp`. Only fallback uses a separately packaged **feature-variant build
(tokenizer)** with `otlp,tokenizer`, from the same frozen commit/version and
successful pretag run, with its own executable SHA-256 and verified workflow
provenance. Keep its registry role separate from shipped and validation-only
builds. Freeze every artifact/provenance pin; record each cell's exact build
before invocation and replay all unchanged criteria from raw evidence afterward.
Every cell must pass: no waiver, N/A or omitted fallback. All other measured cases
continue to use shipped `otlp`; the feature variant is forbidden in their manifests.

Tokenizer input validation uses a separate **validation-only build** with
plain local `cargo build --locked --release --features otlp,tokenizer` from
that same frozen commit. Record its distinct SHA-256, features, local origin
and validation-only role in preflight evidence. Keep these
builds and the scoped workflow feature variant in separate output directories so neither can overwrite the other.
The validation-only binary may run preflight/input checks, never measured cases;
its successful probe is not a measured case result. If a case requires a
capability absent from the shipped profile, retain that conflict explicitly:
do not silently drop assertions, substitute builds or claim a pass.

Compare metrics across versions only after matching token populations, timing
origins, window, inputs, and usage coverage. A v1.8.0 first-any headline is not
equivalent to v1.7.2 visible-answer TTFT. Preserve raw per-request evidence and
numerators, denominators, coverage, exit statuses, tool versions, and the
candidate SHA. Publish only sanitized case outcomes and links; do not publish
credentials, customer data, machine identifiers or private inputs.

Pre-tag certification requires all selected PR, RC and RC-GPU cases to
pass or have prospectively approved N/A, including resource cleanup. Unselected
cases are NOT-SELECTED, never PASS or N/A. POST
cases run only after release publication; a POST failure is an incident, not
a pre-tag pass. BC-SCHEMA-002 checks the CLI schema version, golden fields and provenance,
and the in-repo consumer fixture in `tests/schema_migration.rs`. Retired case IDs
are reserved and excluded from selection and results. See [RELEASING.md](RELEASING.md) for the release workflow and gate
responsibilities.

## Generated-input structural and runtime binding

A structural-only generated-input declaration is not final preflight or evidence
of measured requests. `STRUCTURAL-PREFLIGHT-OK` validates fixed recipes and
available dependency/provenance pins; it never invents future output hashes.
The supported backend is the verified same-source/version shipped prompts CLI
with explicit local JSONL, fixed configuration and seed, plus pinned tokenizer
and template dependencies. Arbitrary commands and moving remote lookups are
not supported.

Before workload issuance, generate independently in fresh owned directories,
compare actual prompt bytes, bind their hashes into concrete runtime manifests,
and apply every original concrete/domain validator. Preserve the structural
parent, both generations, commands, logs and binding receipts. Source/config/seed
drift, orphan runtime entries, output substitutions and mismatches must prevent
measured launch. Typed failures retain unknown counts rather than inventing zeroes.
Reports re-verify runtime bindings and record actual/re-derived input hashes.

L1 also selects prompts internally. Its frozen declaration preserves selector
seed 7 separately from workload seed 42. Certification selection requires local
JSONL and an offline allowlist environment without ambient credentials, proxies
or exporter settings. A fixed boundary helper compares the original selection
with independent re-derivation before the measured CLI starts. L1 remains
structurally labeled during offline preflight; `inputs-ready` is emitted only
after actual binding at that internal boundary. Ordinary non-certification
local-smoke behavior and all original workload assertions/thresholds remain unchanged.

Freeze interpreted and compiled harness inputs, including xtask Rust sources,
its external module, Cargo manifests/locks/alias configuration and checked-in
toolchain inputs. Local functional probes and synthetic controls validate the
tooling only; they do not replace workflow-origin measured artifacts or real
case preflight. See the [certification tooling guide](../scripts/validation/cert/README.md)
for freezer/launcher details and evidence layout.

## Frozen selection and qualification

The catalog marks every active case `core` or `extended`. Core includes the A/B
performance gates, live modality smokes, R reasoning lane, field-reported
reasoning usefulness, counter comparison, packaging, release and post-release checks,
and cleanup. Every core case is selected. Extended cases
are sampled deterministically within each Area: default 30%, rounded up with
at least one per Area. The default seed is the candidate SHA. Changed paths
force all extended cases in affected Areas. Docs changes force REL, PACK, POST
and CI; tests alone do not force an Area; workflow and certification harness
changes force CI. Shared runtime changes force all Areas and unmapped paths
conservatively force all Areas. Cases not run in the last K releases (default 3) are forced by
rotation. Missing history is treated conservatively: never-run extended cases
are selected. Results marked N-A or NOT-SELECTED do not count as a run.

Generate and freeze `selection.json` **before execution**, retaining the input
file list, history CSVs and catalog. Supply historical CSVs newest first (one
release per file); absence of history is allowed but selects all previously
unseen cases. `selected_count` and `eligible_count` report coverage; `lane_plan` contains
only selected IDs, packed by parallel group;
launch parallel-phase lanes concurrently with isolated devices, then cleanup,
then POST after publication. Packing is a plan, not execution or evidence.
The selector does not authorize GPU use.

```sh
python3 scripts/validation/cert/select_cases.py \
  --catalog docs/RELEASE_CERTIFICATION_CATALOG.csv --candidate-sha FULL_SHA \
  --changed-files changed-files.txt --history prior-release.csv --out selection.json
python3 scripts/validation/cert/validate_results.py \
  --catalog docs/RELEASE_CERTIFICATION_CATALOG.csv --candidate-sha FULL_SHA \
  --selection selection.json --results RESULTS/results --release VERSION
```

After publication, use `--stage full` with the same selection and all pre-tag
and POST evidence; only then can the full release be certified. The validator
recomputes the selection against the frozen catalog and candidate, but cannot
prove the supplied changes or history are complete or authenticate evidence.
Independent review must verify those inputs, randomness policy, approvals and
raw evidence. Never change a frozen selection to hide a failure.

### Milestone feature coverage

At requirements lock, record each feature's issue number and planned gating
cases in `docs/releases/VERSION/feature-coverage.json`. The v1.10.0 manifest
maps each case to a runtime, an image reference and a criterion to observe.
Use a digest-pinned image for live cases and JSON null for cases without an
image. The catalog's `Live server` column identifies cases exercising an
actual serving engine. Record the feature surface as `engine`, `runtime`,
`runtime metric`, `cache`, `offload`, `session`, `real server`, `client`,
`harness` or `documentation`. Use a live surface whenever one applies.

Before freeze, refresh and review the complete issue export for the target
milestone. Record open and closed issues with their numbers, states and labels.
For GitHub, the following command projects all issue pages and excludes pull
requests. Replace the milestone number for each release.

```sh
set -o pipefail
gh api --paginate 'repos/metrum-ai/bench-cli/issues?milestone=4&state=all&per_page=100' |
  jq -s 'add | {"$comment":"Copyright (c) 2026 Metrum AI, Inc. SPDX-License-Identifier: Apache-2.0",
    release:first(.[].milestone.title),
    issues:[.[]|select(has("pull_request")|not)|{number,title,state,labels:[.labels[].name]}]|sort_by(.number)}' \
  > milestone.json
```

Run the offline gate against the reviewed export and the candidate selection.
Keep the export, coverage manifest, original selection and gate log with the
freeze evidence.

```sh
bash scripts/validation/cert/before_freeze.sh FULL_SHA v1.10.0 selection.json milestone.json
```

The gate recomputes the selection and requires a disposition for every recorded
issue, regardless of labels. Every closed issue needs selected pre-tag case
coverage or a reviewed exemption. An engine or runtime-related feature needs
at least one catalog case marked live. Issues labelled `measurement`, `metrics`
or `telemetry` also require a live case. A closed issue exemption replaces the
mapping with `{"exemption":{"reviewer":"REVIEWER","reason":"SPECIFIC REASON"}}`.

An open milestone issue blocks freeze, even when it already has planned cases.
If reviewers defer the issue beyond this release, record their decision as
`{"deferral":{"reviewer":"REVIEWER","reason":"SPECIFIC REASON"}}` in place of
its mapping. Refresh the export after issues close. The v1.10.0 export records all nine closed milestone issues.
Reviewers verify export completeness, classification, image choice and criteria
at freeze. The offline check uses the supplied files without querying GitHub.

### Opt-in carry-over of prior candidate evidence

Metrum AI's validator keeps strict candidate matching by default. An explicitly
reviewed `--carry-over-manifest PATH` permits a prior candidate record only when
it is an ancestor of the target and the manifest binds the unmodified record
bytes, case ID, attempt, evidence root, proof files and per-case reviewer
applicability disposition. The manifest is a JSON object with
`target_candidate_sha` and a nonempty `entries` array. Each entry has `ID`,
`attempt`, `source_sha`, `record_sha256`, `evidence_root`, `proofs` (a nonempty
array of `{path, sha256}`), and `disposition` (`applicable: true`, nonempty
`reviewer` and `reason`, and UTC `utc`). Paths are relative to the results
parent and must resolve inside it. Retain original records without changing
their candidate SHA or contents; preserve all historical records and evidence.

CI-001, CI-006, CI-007, PACK-001, PACK-002, REL-001 and REL-002 require target
candidate records and are never accepted as carried records. Current history
rules remain strict: attempts must be consecutive PASS/FAIL/N-A case records;
a lane interruption without a case record cannot be silently invented or
renumbered. This validator checks hash and ancestry, not reviewer identity,
proof semantics, evidence authenticity, or execution. Independent review and
actual sign-off remain mandatory.

## Regular test cadence

The catalog's `Cadence` field lists per-PR, per-release, nightly, weekly,
on-main-change and on-upstream-change selections. `.github/workflows/regular-tests.yml`
runs nightly CPU checks covering the full suite, repeated connection-reuse
checks, offline certification fixtures, historical schemas, archive
documentation comparison, history secret scan, dependency policy and
published-docs links. Weekly CPU checks cover installation and released
assets; the weekly dependency hygiene report remains in `ci.yml`. A failed
nightly opens or updates a single issue labeled `nightly-failure`. On main,
nightly skips code-dependent checks only when the last successful **full** nightly
tested the same commit; unverifiable history runs the full suite. The live docs
link check still runs on unchanged main. Weekly CPU still runs.

The agent-operated GPU regression smoke uses the R, G6 and L1 lanes against
main and the latest certified release when main changes or a new serving-stack
minor is available; the latter also triggers the small-model performance
comparison. There is no monthly full GPU schedule. These are agent-operated tasks,
not GPU jobs or cloud credentials in Actions. The GPU lane runners are implemented
and CPU-tested, but those checks do not establish GPU evidence or release
certification.

## Native server evidence

A lane can select `"mode": "native"` to serve on its assigned Linux GPU.
Freeze its engine name and package version, managed CPython version, and
requirements lock. Setup builds a private venv on the serving host, installs
the locked wheels with hash verification, and checks the resulting inventory.
Each server generation records the interpreter path and SHA-256, lock SHA-256
and engine version. Docker lanes continue to use their pinned image.

Each start or restart has its own owner, session and evidence files. At
teardown the lane checks for surviving workers and listening sockets. Retain
the provenance and cleanup receipts from every generation for BC-COMP-001.
For BC-OPS-001, reconcile them with the allocation ledger and independent
proof of allocation deletion and credential removal.

See the [certification runbook](../scripts/validation/cert/README.md#native-serving)
for the lane declaration and evidence layout.

## Live-lane SUT inventory

Launch L1 through L4 with the frozen case launcher on the serving host. The
freeze records the workflow-built umbrella CLI as the SUT generator. Supply
runtime metadata and any missing hardware facts in an optional lane
`sut_overlay` file pin (`path` and `sha256`). The overlay cannot replace
observed fields or assign provenance. Model identity comes from the lane.

Before starting the server, the launcher runs `sut init --probe` and exercises
`--sut --require-sut` on the candidate and baseline LLM binaries against a
loopback CPU fixture. Setup failures retain the parser error in the attempt.
The measured record retains `evidence/sut.json` and its SHA-256 in
`input_hashes.sut`.

## Catalog revision for v1.10.0

Issue [#580](https://github.com/metrum-ai/bench-cli/issues/580) refreshes the live LLM, reasoning, hardware and GPU lanes to exercise current reasoning and tool-call streams. L1 uses the [official BF16 checkpoint](https://huggingface.co/Qwen/Qwen3.8-27B/tree/37561816e66b5b9153b1b64c10968c18c1e6f4a0) on an 80–96 GB GPU. The reasoning and GPU lanes use the [official FP8 checkpoint](https://huggingface.co/Qwen/Qwen3.8-27B-FP8/tree/c3a462cc3d38cf351f3b26cbd763469eeb74ef81) so one server fits the 48 GB GPU class. BC-GPU-015 requires 96 GB for two concurrent FP8 servers, each limited to 45% of device memory. Pass the full revision in the lane manifest. G1 uses the `qwen3` reasoning parser and the `qwen3_xml` tool parser for the checkpoint's XML function calls.

Record BC-PERF-001, BC-PERF-002, BC-PERF-003 and BC-COMP-001 in the certification report under their previous-release configuration. Both binaries use the same frozen serving stack, model, workload and thresholds. BC-PERF-003 retains the 8B model. The revision applies to this release's functional cases. Any performance rebaseline for the next release requires a new reviewed baseline.

## v1.10.0 serving pins

Freeze an explicit `--max-num-seqs 128` in the launch arguments for D, G1 through G4, G6, R and L1. The two previous-release performance lanes already pin 128. The highest client concurrency in the affected functional cases is 16. Pin G5 to its highest requested concurrency, `--max-num-seqs 2`, in both server argument lists. At 0.45 GPU memory utilization the H100 serving BC-GPU-013 reported only 100 Mamba cache blocks. On one 96 GB RTX PRO 6000, both FP8 servers were ready simultaneously with 128 sequences and 0.45 GPU memory utilization each. Each reported 222 GPU cache blocks. On L40S, the pinned FP8 model reported 178 available Mamba cache blocks, below the engine default of 256. The release manifest validator checks each hybrid model against the [lane sequence limits](../scripts/validation/cert/hybrid-serving-pins.json) before launch.

Functional LLM, VLM and ASR lanes use the official vLLM 0.35.0 Docker image `vllm/vllm-openai@sha256:626d4b152473e627bf5e90e91e4e37a654e9e3701c27926e89acec55a6cc3c56`. Native vLLM uses the hash-locked CPython 3.12.12 wheel set in `scripts/validation/cert/locks/vllm-0.35.0-cp312-linux-x86_64.txt`. The image uses Python 3.14 internally. The release-over-release gates BC-PERF-001, BC-PERF-002, BC-PERF-003 and BC-COMP-001 keep their frozen configuration, including their server images and native locks.

Image-generation cases use the official multi-architecture index `vllm/vllm-omni:v0.34.0@sha256:9ebe23bf849e2cc2c0d474db6fbb964ca81ba0cee912b8c21b4bd38b5d1c0791` (Linux amd64 and arm64). Omni lags the main engine by one minor release. If Omni v0.35.0 reaches general availability before the v1.10.0 freeze, bump the image-generation pin to its verified production index digest.

The [v0.35.0 release notes](https://github.com/vllm-project/vllm/releases/tag/v0.35.0) list removed options including `--mamba-cache-mode`, `--log-config-file` and `--disable-cascade-attn`. The catalog uses none of these. Run the managed native interpreter on `scripts/validation/cert/check_vllm_flags.py` to parse the functional lane flags and verify their values and parser registrations without serving a model.
