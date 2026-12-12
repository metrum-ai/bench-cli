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

On Linux x86_64, use `cargo xtask serve` with `--mode native` and a frozen
`--native-config` file. The file identifies the engine, its package version,
the managed CPython version, and the committed requirements lock by path and
SHA-256. Pass the frozen model commit with `--model-revision`. Use
`--native-args-json` to preserve individual engine flags, including values
that contain spaces. Use the same `--native-state-dir`, `--port`, and
randomly generated 32-character hexadecimal `--cert-owner` for subsequent
operations.

Native mode requires glibc 2.36 or newer and a kernel and container policy
that permit libc's `pidfd_open` and `pidfd_send_signal`. Use Ubuntu 24.04
for native serving, or Docker mode on Ubuntu 22.04 (glibc 2.35).
Before installing the native environment, the harness compiles and runs a
small process-handle probe and records admission in the private state directory.
Status polling and teardown of an existing server can run after the compiler is removed.
Provide a C compiler at `/usr/bin/cc` and libc
development headers, the pinned uv 0.13.10 executable on the system path,
Bash, GNU tar, Perl, flock, sha256sum, the GPU driver, disk space for the wheels
and model, and access to PyPI and the managed CPython download. Native
certification lanes also use jq. Setup installs managed CPython in private state and creates an isolated venv.
It installs binary distributions with `--require-hashes` and checks the
installed package inventory against the lock before starting the server.
The controller authenticates the uv executable before use, verifies the managed
interpreter tree, verifies wheel-owned files, and checks the executables on
the venv’s search path.
The launch environment restricts exported variables, selects the venv for
workers, and requires `/etc/ld.so.preload` to be absent. Each native server
generation gets a fresh home and private FlashInfer, Triton, TorchInductor,
and vLLM caches under private native state. Once workers and the listener
have stopped, cleanup records SHA-256 hashes of regular JIT cache files in
`native-cleanup.json` and removes the owned home. Comparison clients retain
their hashes in `comp-candidate-jit.json` and `comp-reference-jit.json`.
Older ownership records do not identify a private home, so directories
left by those runs require operator cleanup. The launcher sets `CUDA_HOME` to the wheel-installed
toolkit in the venv, selects its `nvcc` for FlashInfer, and records the
resolved compiler path in `native-server.log`. A configured Hugging Face
hub cache can still supply pinned model weights for offline runs.

Each generation writes its interpreter path, executable and tree hashes, uv
identity, wheel RECORD digest, lock SHA-256, and observed engine version to `native-provenance.json`. Keep that file with its
ownership and cleanup receipts. The [certification runbook](../scripts/validation/cert/README.md#native-serving)
describes the lane declaration and evidence layout.

`start` launches a child subreaper in a dedicated process group. A delegated
cgroup v2 subtree, when available, provides additional containment. Readiness
requires an owned listening socket and a successful models request. The state
directory retains the engine identity, process ownership record and server log.
`stop` terminates owned workers and checks for remaining processes and
listeners. Workers have 30 seconds to handle SIGTERM before escalation. The
cleanup receipt lists the signal methods used. A pidfd binds the signal to
the original process. The controller rechecks ownership before signaling through
the handle. If the required pidfd operations fail, cleanup reports the failure.
The receipt also records the tracking scope. With `session-and-subreaper-only`,
a detached worker can escape observation if the subreaper dies before it.
`verify` repeats the process and port checks using the retained cleanup receipt.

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
