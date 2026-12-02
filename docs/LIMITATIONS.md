<!-- Copyright (c) 2026 Metrum AI, Inc. -->
<!-- SPDX-License-Identifier: Apache-2.0 -->

# Known limitations (1.0)

Honest scope for Metrum AI Bench at the 1.0 line. See also
[METRICS.md](METRICS.md).

## Client-side only

Bench is a load-generation **benchmark harness**. It measures what the harness observes
(send, first byte, first visible token, body complete, errors). It cannot
observe GPU utilization, KV-cache state, or scheduler internals on the server
except when you optionally scrape Prometheus endpoints with `--telemetry`
YAML into `--ndjson` on strategic, llm, vlm, asr, or imagegen (strategic also
accepts legacy `--metrics-url`). Those series come from exporters on the host
(default: Metrum all-smi fork `/metrics`, plus the serving engine's
`/metrics`). The binary does not embed that series list: `--telemetry` YAML
selects names from the live page.

## Gateways that synthesize streaming

Gateways that synthesize SSE from unary upstream calls report total latency
as TTFT. This behavior is undetectable client-side.

## Unanswered chat requests and exit status

A non-streaming reply has no first-token timestamp. In either chat mode, a
length-limited reasoning-only reply counts as unanswered and contributes zero
goodput. An exploratory run exits 0 even if every request records an error.
Use `--fail-on-error` or `--ci-safety` for a nonzero exit on request errors.

## SUT is declared (or locally probed), not remotely verified

`--sut` / `--require-sut` embed a system-under-test block into the run summary
for publication. `metrum-ai-bench-cli sut init` writes a template;
`sut init --probe` may fill **local** GPU/OS/CPU/memory via nvidia-smi and
`/proc`, marking those fields in `field_provenance` as `observed` and setting
top-level `provenance` to `mixed`. Probing never SSHs to the remote serving
host, does not confirm that the endpoint matches the declaration, and does not
replace operator-owned `runtime` / `model` / `vendor` fields. `--require-sut`
rejects incomplete declarations (missing GPU, driver, runtime, or host OS)
before any request is sent. Values remain declared (or locally probed), not
remotely verified.

## Performance, not quality (except ASR)

Headline outputs are latency, throughput, goodput under SLOs, and related
distributions. The only built-in **quality** scores are ASR **WER/CER** (with
`--normalizer`). There is no general task accuracy, judge score, or agent
success metric in 1.0. When `sut.model.quantization` is set, the CLI prints a
stderr warning that the run measures performance, not answer quality (this
warning also fires under `--sut-profile strict`). To publish a
quantized-model throughput number, gate it with the strict SUT publication
profile (`--sut-profile strict`, [#308](https://github.com/metrum-ai/bench-cli/issues/308)):
exact checkpoint revision, weight/activation quantization, KV dtype,
operator-declared kernel/graph evidence, and a linked quality-evidence
artifact (`examples/sut.strict.example.json`) are required before traffic,
which links the separate quality run instead of pretending throughput is
quality. For
thinking-model timing (TTFT vs first reasoning, `--max-tokens`,
`reasoning_effort`), see [REASONING_MODELS.md](REASONING_MODELS.md).

## No agent mode

Multi-turn / tool / schema paths on strategic are request validity helpers,
not an agent evaluation harness. That means Bench does not score agent
**workloads under test**. It does not forbid driving the CLI from a coding
agent (Claude Code, Codex, OpenCode, and similar); see the docs-site
[Agent-driven benchmarking](https://docs.metrum.ai/metrum-ai-bench-cli/latest/docs/agent-driven/)
page.

## Cost is declared, not a full TCO

Optional `--price-per-hour` / `sut.cost.price_per_hour` yields
`cost_per_million_output_tokens` from measured output-token throughput. That is
a simple `$ / 1M output tokens` conversion, not total cost of ownership
(network, storage, multi-node, idle time, or currency FX). Absent price leaves
the field `null`. There is still no "cost per accepted task" quality gate.

## Open-loop, closed-loop, and burst

Both modes exist: omit `--request-rate` for closed-loop concurrency; set
`--request-rate` (and optional `--arrival poisson`) for open-loop. Open-loop
coordinated-omission latency is the headline field when scheduling is open-loop.
Do not compare open-loop and closed-loop numbers as if they were the same
experiment.

`--arrival burst` (llm, vlm, asr, imagegen; #309) is the native Offline-style
mode: the whole population is scheduled at t=0 and issued immediately —
unbounded in flight unless `--max-concurrency` sets an explicit transport
limit (the wait for capacity is recorded as queue delay). The measured window
runs from the first send to the last completion, so the full-batch tail drain
is inside the duration denominator, and completed/failed counts stay exact.
A burst result is a native bench mode, NOT an accepted MLPerf Endpoints
submission — the compliance story lives in the adapter (#306), which labels
an Offline intent on non-burst arrivals as a disclosed proxy.

## Pooled multi-endpoint = mixture

When requests are distributed across endpoints, aggregate distributions are
labeled `pooled_mixture`. Use `per_endpoint` for diagnosis; do not treat the
pool as a single homogeneous replica.

## p99 unreliability

p99 is marked `p99_unreliable` when fewer than **100** samples exist
(`src/stats.rs`). Small-*n* p95/p90 also carry unreliability flags; treat tail
percentiles accordingly.

## The dummy server proves plumbing, not media correctness

`dummy-model-server` does not run a model. By default it accepts any bytes
as audio and charges a flat 256 prompt tokens per `image_url` part without
looking at it, so a passing run against it shows that requests, timing, and
records work, not that a real server would accept the payload.

With `-strict-media` (the Rust e2e harness default) it rejects with HTTP 400:

- chat `image_url` parts with a `data:` URL that is not base64, does not
  decode as PNG, JPEG, GIF, or WebP, or is smaller than 2x2 (BMP and TIFF,
  which vLLM accepts through PIL, are rejected here too);
- transcription uploads under 1024 bytes, with an unknown container, a
  malformed WAV `fmt `/`data` chunk or MPEG frame header, or an all-zero body
  (message `Invalid or unsupported audio file`, as vLLM sends).

Strict mode still does not fetch `http(s)` image URLs, decode pixels or
audio samples, check that audio is speech, or validate image-generation
output. Its transcript is the constant `dummy transcription`, so WER against
the dummy is meaningless. Live verification per modality is tracked in
[CLAIMS_LEDGER.md](CLAIMS_LEDGER.md) and produced by
`.github/workflows/live-modality-smoke.yml`.

## Single node / single harness process

One Bench process drives one endpoint or one configured pool. Fleet-wide
comparison, history, and attestation are Platform concerns, not this OSS
harness.

## Published smoke matrix is NVIDIA-only

See [SMOKE_RESULTS.md](SMOKE_RESULTS.md) for the NVIDIA-only smoke matrix from
package `1.0.0-rc.1`. AMD Instinct coverage is in progress. That is coverage,
not a vendor ranking.

## MLPerf export is unofficial

`--mlperf-dir` writes parser-oriented LoadGen-shaped files marked **UNOFFICIAL**
and never emits bare `Result is : VALID`. It is not a submission. See
[STRATEGIC_BENCHMARKING.md](STRATEGIC_BENCHMARKING.md).

## Partial runs

Interrupted runs can write `partial: true`. Consumers must not treat a partial
summary as a complete campaign cell without checking that flag and sample
counts.

## Prompt-library mixes vs llm scheduling

`metrum-ai-bench-cli-prompts` can solve for ISL/OSL mean or median within
tolerances, including by repeating rows or leaving the preferred `--count`.
`metrum-ai-bench-cli-llm` still shuffles `--prompts` and cycles with modulo
indexing under a **global** `--max-tokens`. The selected mix is preserved only
when `--num-requests` equals the extractor's `selected_count` and
`--warmup-requests` is `0`. Warmup or a mismatched request count changes the
measured mix. Repeats in the JSONL are solver output for length statistics,
not a claim about prompt diversity or answer quality. See
[PROMPT_LIBRARY.md](PROMPT_LIBRARY.md).
