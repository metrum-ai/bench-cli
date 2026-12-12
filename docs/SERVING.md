<!-- Copyright (c) 2026 Metrum AI, Inc. -->
<!-- SPDX-License-Identifier: Apache-2.0 -->

# Serving stacks for each modality

Metrum AI Bench CLI is a benchmark harness: it measures an OpenAI-compatible HTTP server that you start yourself. Use this page to pick the server for each modality, then follow the upstream links for recipes. This repository does not copy them.

**Search when the model is not exactly specified.** For an exact model ID with a recorded serving entry, use that entry and record its sources in SUT `runtime.config` and `notes`; if no entry exists, use engine defaults and state that choice. For an under-specified model, search current vendor docs and the model card, then record the pinned model, image tag, launch arguments, context/memory settings, request parameters, sources, and chosen sweep. CI smoke defaults in `.claude/skills/campaign/serving/ci-smoke.yaml` are for reproducible CI only, not live serving recommendations.

## Engine map

| Modality | Bench binary and endpoint | Serving framework | Example model we stage | Rust command | Upstream docs | Live verification |
|---|---|---|---|---|---|---|
| LLM | `metrum-ai-bench-cli-llm`, `/v1/chat/completions` | **Regular vLLM** (`vllm/vllm-openai`); SGLang also works | `Qwen/Qwen3-8B` | `cargo xtask serve llm {start,stop,print,logs,sut}` | [vLLM OpenAI server](https://docs.vllm.ai/en/latest/serving/openai_compatible_server.html), [reasoning outputs](https://docs.vllm.ai/en/latest/features/reasoning_outputs.html), [vLLM recipes](https://docs.vllm.ai/projects/recipes/en/latest/), [SGLang](https://docs.sglang.ai/) | [Ledger](CLAIMS_LEDGER.md) |
| VLM | `metrum-ai-bench-cli-vlm`, `/v1/chat/completions` with `image_url` parts | **Regular vLLM** multimodal | `Qwen/Qwen3-VL-8B-Instruct` | `cargo xtask serve vlm {start,stop,print,logs,sut}` | [vLLM multimodal inputs](https://docs.vllm.ai/en/latest/features/multimodal_inputs.html), [Qwen3-VL recipe](https://docs.vllm.ai/projects/recipes/en/latest/Qwen/Qwen3-VL.html) | [Ledger](CLAIMS_LEDGER.md) |
| ASR | `metrum-ai-bench-cli-asr`, `/v1/audio/transcriptions` | **vLLM-Omni** is the intended stack. Until [vllm-omni#5722](https://github.com/vllm-project/vllm-omni/issues/5722) lands, serve with regular vLLM speech-to-text (see [ASR.md](ASR.md#serving-frameworks)). | `openai/whisper-large-v3-turbo` | `cargo xtask serve asr {start,stop,print,logs,sut}` | [vLLM speech-to-text](https://docs.vllm.ai/en/latest/serving/online_serving/speech_to_text/), [vLLM-Omni docs](https://docs.vllm.ai/projects/vllm-omni/en/latest/) | [Ledger](CLAIMS_LEDGER.md) |
| ImageGen | `metrum-ai-bench-cli-imagegen`, `/v1/images/generations` | **vLLM-Omni** (`vllm serve <model> --omni`) | `Tongyi-MAI/Z-Image-Turbo` | `cargo xtask serve imagegen {start,stop,print,logs,sut}` | [vLLM-Omni image generation API](https://docs.vllm.ai/projects/vllm-omni/en/latest/serving/image_generation_api/), [vLLM-Omni docs](https://docs.vllm.ai/projects/vllm-omni/en/latest/) | [Ledger](CLAIMS_LEDGER.md) |

The Live verification column always defers to [CLAIMS_LEDGER.md](CLAIMS_LEDGER.md). Supported in code is not the same as verified against a real server.

**Why ASR is not on vLLM-Omni yet (checked 2026-10-02).** In vllm-omni v0.30.0, starting a server with `--omni` sets the engine's supported tasks to `generate` and `speech` only (`vllm_omni/engine/omni_engine_base.py`). The API server therefore never builds the transcription handler, and `/v1/audio/transcriptions` is unavailable under `--omni` for every model. Upstream tracks the fix in [vllm-omni#5722](https://github.com/vllm-project/vllm-omni/issues/5722).

Regular vLLM documents Whisper on that endpoint today ([speech-to-text](https://docs.vllm.ai/en/latest/serving/online_serving/speech_to_text/)), so the checked-in CI serving data uses regular vLLM. Re-validate on vLLM-Omni before calling ASR verified on it.

## Use prebuilt binaries

Unless you want a from-source build, run binaries that already exist. Check these in order:

1. An unpacked GitHub Release tarball: `ROOT/bin/metrum-ai-bench-cli*`.
2. An existing release build in this checkout: `target/release/`, or `target/rel-user/release/` if the release was built with `--target-dir` because `target/release` was not writable.
3. Only if neither has what you need, run one `cargo build --release --bins` in the single primary checkout, then reuse that output. Never build in a second git worktree.

Building is the right call in two cases: the operator asks for a from-source build, or the fix you need exists only in the working tree. Debug builds are fine for plumbing tests, but never for numbers you report.

`cargo xtask bench-bin <binary>` resolves prebuilt binaries in this order: `BENCH_BIN_DIR`, `ROOT/bin`, `target/release`, `target/rel-user/release`, then `PATH`. It never compiles or selects a debug build implicitly. `cargo xtask local-smoke` records the resolved binary path, `--version`, and checkout `git describe` in the SUT.

## One example per modality

```bash
# Uses existing binaries; see "Use prebuilt binaries"
cargo xtask serve <llm|vlm|asr|imagegen> start
cargo xtask local-smoke <llm|vlm|asr|imagegen>
cargo xtask serve <modality> stop
```

Each cell ends in `cargo xtask assert-headline`.

To run against a server you started yourself, call the bench binary directly. Always pass `--sut <file> --require-sut` when the numbers will be shared:

```bash
metrum-ai-bench-cli-llm --url http://127.0.0.1:8000/v1/chat/completions --api-key dummy \
  --model Qwen/Qwen3-8B --mode chat --streaming --prompts prompts.jsonl --max-tokens 128 \
  --num-requests 64 --concurrency 4 --data-log llm.jsonl --sut sut.json --require-sut
```

The ASR and ImageGen guides have their own examples:
- [ASR.md](ASR.md): serving frameworks, valid audio, WER, and Whisper `--max-model-len 448`
- [IMAGEGEN.md](IMAGEGEN.md): vLLM-Omni, request knobs, and server defaults

LLM prompts come from Hugging Face [`metrum-ai/prompt-library`](https://huggingface.co/datasets/metrum-ai/prompt-library) through `metrum-ai-bench-cli-prompts` (defaults: config `sample`, profile `chat-short`); see [PROMPT_LIBRARY.md](PROMPT_LIBRARY.md). VLM, ASR, and ImageGen use the fixtures in `test-data/`.

## Native release certification servers

On Linux, `cargo xtask serve` accepts `--mode native` for the catalog engines.
Pass `--native-config` with the frozen lane's `native` JSON object,
`--model-revision` with the frozen model commit, and `--image` with the lane's
digest-pinned reference. Use `--native-args-json` for a JSON array of exact
server flags. Set the same `--native-state-dir`, `--port` and randomly
generated 32-character hexadecimal `--cert-owner` on subsequent operations.

The runtime inspection route binds the running container ID from Linux mount or cgroup
metadata to a local runtime inspection or authenticated Kubernetes pod status.
The runtime must expose the pinned manifest digest. The wheel route requires
all dependency wheels locally, installs the verified bytes in a fresh virtual
environment and checks the installed dependency closure. Both routes check the
installed engine version and compare the frozen source commit against package
metadata or the runtime image's revision label.

For a container without access to runtime inspection, supply `native.oci_reference`
as a frozen file pin. Build that reference on the preparation host from the
OCI index, platform manifest, config and every compressed layer. Use the first
layer digest listed in the selected platform manifest. The generator verifies
the digest chain and applies whiteouts in layer order. It inventories every
entry in each Python package directory, distribution metadata and vLLM plugin
entry points. It also verifies PyTorch and vLLM's RECORD files, plus vLLM-Omni
for image generation.

```bash
python3 scripts/validation/cert/native_oci_reference.py \
  --layout "$OCI_LAYOUT" --image "$PINNED_IMAGE" --platform linux/amd64 \
  --engine vllm --first-layer "$FIRST_IMAGE_LAYER_DIGEST" --out engine-reference.json \
  --bootstrap-out engine.bootstrap
```

Use `--native-oci-layout` on `freeze_case.py` to reproduce the reference from
the verified blobs. A standalone launcher can replay an image using
`--oci-layout`. The checked-in vLLM 0.30.0 amd64 inventory includes the
stock image's two executable `.pth` files and Debian's `sitecustomize.py`.
The isolated verifier compares hook and entry-point metadata paths and file
hashes with the OCI reference before engine launch. Each generation records
the verified path-to-SHA-256 mapping in `allowed_hooks`. Any extra, missing
or changed file fails verification.

Before the first guest Python process starts, the shell guard verifies the interpreter binary, the standard-library tree
and extensions, the expected Python zip path, and the absence of
`/etc/ld.so.preload`. The controller, guest kernel, system loader, shell and
coreutils are trust prerequisites. The interpreter starts with `-I -S -B`.
The serving environment selects Torch Inductor's spawn method so compile
workers inherit the parent's isolation flags and measured import path.

For native OCI certification the controller retains a separate launch receipt
for each case. Set `CERT_NATIVE_CONTROLLER_RECEIPTS` to that directory on
the execution host (read-only) and on the comparison host. Each
`<case-id>.json` contains `case`, `allocation_id`, `observed_image` from
the authenticated instance response, and `freeze_sha256` computed from the
original case manifest before launch. On the controller, pipe the authenticated instance JSON into
`python3 scripts/validation/cert/native_controller.py --case BC-PERF-001 --freeze "$FREEZE" --allocation-field "$ALLOCATION_FIELD" --image-field "$IMAGE_FIELD" --directory "$CERT_NATIVE_CONTROLLER_RECEIPTS"`.
Select the observed allocation and immutable image fields used by your instance API.
The receipt contains those four fields. The controller also saves one
`<reference-sha256>.reference.json` per distinct reference, using the original
pinned lane manifest or an explicit controller-side `--reference PATH`.
The controller also writes `<bootstrap-sha256>.bootstrap`. Copy that file to
the execution host. Supply its path in `CERT_NATIVE_BOOTSTRAP` and the
digest from the original freeze (`native_oci_reference.bootstrap_sha256`)
in `CERT_NATIVE_BOOTSTRAP_SHA256` before starting the native lane. To run a
frozen case launcher on the execution host, start it with
`/bin/bash -p scripts/validation/cert/native_bootstrap.sh --run "$CERT_NATIVE_BOOTSTRAP" "$CERT_NATIVE_BOOTSTRAP_SHA256" scripts/validation/cert/case_launcher.py --manifest "$FREEZE" --case BC-PERF-001`.

Set `CERT_NATIVE_OCI_LAYOUT` when recording an unreviewed reference so the
controller can replay the immutable OCI content before accepting it.

On the comparison host, point `CERT_NATIVE_CONTROLLER_RECEIPTS` to the
controller's own directory outside the copied run bundle. Run
`python3 scripts/validation/cert/execution_evidence.py RUN_DIRECTORY` there.
The release validator and two-model comparison barrier use the same check.
For every native OCI case they authenticate the retained freeze against the
controller's launch receipt and recheck every inference generation's start
and stop measurements against the controller's reference. A missing launch
receipt, changed reference, omitted generation receipt, or mismatched
measurement fails the comparison. The copied run can use different paths
from the execution host.

At launch, the isolated server interpreter resolves PyTorch and each engine distribution,
checks its RECORD and import location, and rehashes the installed package,
extension modules, metadata and console entry point. It uses a fresh bytecode
cache path. An altered file, an extra module, or a shadow package fails setup.
`native-provenance.json` identifies the reference image and source revision,
the reference digest and the aggregate file count. Its `verified_distributions`
entry gives the installed version, verified file count, RECORD hash and
content hash for the engine and PyTorch. `verified_python_environment` records
the package-tree hashes, full distribution inventory and plugin entry points.
The verifier starts with `python -I -S`, an allowlisted environment and only
the explicitly measured package roots. Runtime inspection can supply a separate observed
image digest when explicitly requested with `--verify-runtime-image`.

At stop the controller terminates the process tree, confirms the port is clear,
and repeats the isolated OCI verification. The cleanup receipt retains the
complete second measurement. Publication and reporting require its digest to
match the original measurement and its fields to agree with the launch
provenance. A failed remeasurement invalidates that server generation, including
subsequent cleanup retries.

`start` launches a child subreaper in a dedicated process group. A delegated
cgroup v2 subtree, when available, provides additional containment. Readiness
requires an owned listening socket and a successful models request. The state
directory retains the engine identity, process ownership record and server log.
`stop` terminates owned workers and checks for remaining processes and
listeners. `verify` repeats these checks using the retained cleanup receipt.

## Pitfalls specific to this CLI

- **Thinking models** (Qwen3, Qwen3.8) emit reasoning tokens before visible text. Read [REASONING_MODELS.md](REASONING_MODELS.md) before choosing `--max-tokens`, and set `chat_template_kwargs` explicitly so the choice is recorded.
- **Preflight on thinking models.** `metrum-ai-bench-cli preflight` sends a small streaming probe (`max_tokens` 8). A thinking model can spend all of it on reasoning, so `streaming_first_token` passes with `first token was reasoning in N ms` when only reasoning deltas arrive (#230). Before that fix the check failed with `no output token` on a healthy server (`Qwen/Qwen3.8-27B-FP8` on 2026-10-02, `Qwen/Qwen3-8B` on vLLM 0.31.0 on 2026-10-05). To see a visible token instead, pass `--extra-body-json '{"chat_template_kwargs":{"enable_thinking":false}}'`. See [REASONING_MODELS.md](REASONING_MODELS.md#preflight-on-thinking-models).
- **Hybrid Mamba models** (Qwen3.8-27B) need `--max-num-seqs` at or below the Mamba cache block count vLLM reports. On 1x H100 PCIe that count was 793; the default of 1024 fails at engine start.
- **Run the bench on the serving host.** Driving a cloud IP from a laptop puts WAN round-trip time into TTFT.
- **Prefer vendor containers over `pip` wheels** on stock cloud images; see the docs site [Platforms](https://docs.metrum.ai/metrum-ai-bench-cli/latest/docs/platforms/) page.

## Telemetry

> **Strong recommendation — system telemetry:** install the Metrum AI
> [all-smi fork](https://github.com/metrum-ai/all-smi/releases) from a GitHub
> release (latest recorded tag `v0.28.1-metrum.3`); verify its SHA-256 and
> record the tag. Start `all-smi api --port 9090`, then pass
> `--ndjson run.ndjson --telemetry examples/telemetry/all-smi-vllm.yaml` to
> Bench. Power, utilization, memory and deep GPM metrics for supported
> GPU/NPU/APU hardware are recorded on the same run clock as requests.
> See [TELEMETRY.md](TELEMETRY.md) for installation and sampling caveats.

Check which path your installed release serves before you rely on the example YAML. As historical evidence, on 2026-10-02 v0.26.3-metrum.4 served `/metrics`, and `/metric` returned 404; this is not the recommended release.
