<!-- Copyright (c) 2026 Metrum AI, Inc. -->
<!-- SPDX-License-Identifier: Apache-2.0 -->

# Benchmark tools over MCP

On Linux or macOS, install the unified CLI and the modality binaries in the same directory. The unified CLI starts a local MCP server over stdio:

```sh
metrum-ai-bench-cli mcp --config /absolute/path/bench-mcp.json
```

## Operator configuration

The server looks up a named workload for each plan. Each workload fixes the endpoint configuration, model, local dataset, modality and optional telemetry file. Paths in the following JSON are relative to the configuration file. Restrict write access to the operator and restart the server after editing these files. Use absolute local paths for media referenced by datasets.

```json
{
  "caps": {
    "concurrency": 4,
    "requests": 100,
    "request_rate": 5,
    "duration_s": 120,
    "output_bytes": 8388608
  },
  "workloads": {
    "chat-smoke": {
      "modality": "llm",
      "model": "example-model",
      "endpoints_file": "endpoints.json",
      "dataset": "prompts.jsonl",
      "max_tokens": 64
    }
  }
}
```

Point `endpoints_file` at the existing CLI endpoint configuration. A JSON array of endpoint objects works across all four modalities. Use the ordinary endpoint file for credentials. Configure telemetry authentication with its existing environment references. Endpoint and telemetry URLs must omit user information, query strings and fragments. Managed model requests and scrapes disable redirects.

Use `llm` for streaming chat, `vlm` for streaming image-and-text requests, `asr` for transcription or `imagegen` for generation. Each dataset follows the corresponding CLI input format. Set `telemetry` to the usual scrape configuration to capture metrics. Image generation records metrics with image saving disabled. One worker runs at a time. The server schedules constant-rate traffic with an explicit concurrency ceiling.

## Agent Skill

The release archive and repository include the benchmark workflow at `skills/bench-cli/SKILL.md`. It follows the open Agent Skills format (a directory with a `SKILL.md` file), which many coding agents load. Copy the `bench-cli` directory into the skills location your agent documents, alongside its MCP configuration. Agents without skill support can read the same file as instructions, for example from `AGENTS.md`. The skill covers plan confirmation, polling, cancellation, telemetry and report interpretation.

## Connect a client

Any MCP client that launches local stdio servers can run the server. Configure it with:

- command: `/absolute/path/metrum-ai-bench-cli`
- arguments: `mcp`, `--config`, `/absolute/path/bench-mcp.json`

Clients that use the common `mcpServers` JSON layout, such as Claude Desktop, accept:

```json
{
  "mcpServers": {
    "bench": {
      "command": "/absolute/path/metrum-ai-bench-cli",
      "args": ["mcp", "--config", "/absolute/path/bench-mcp.json"]
    }
  }
}
```

Several agent CLIs can register the server from the command line:

```sh
# Codex
codex mcp add bench -- /absolute/path/metrum-ai-bench-cli mcp --config /absolute/path/bench-mcp.json

# Claude Code
claude mcp add --transport stdio bench -- /absolute/path/metrum-ai-bench-cli mcp --config /absolute/path/bench-mcp.json
```

For other clients, enter the same command and arguments where their documentation describes local or stdio MCP servers. Restart the client after changing its configuration.

## Hardware telemetry from all-smi

The bench-cli server reports hardware measurements captured during a run. To capture GPU metrics, run `all-smi api` on the benchmark host and add its `/metrics` endpoint to the workload's `telemetry` file. [Run telemetry](TELEMETRY.md) describes the file. Then use `query_telemetry` and the `telemetry.ndjson` resource. The bench-cli server does not read live hardware state. Agents with a shell on the benchmark host can run `all-smi snapshot --format json` for a one-shot reading, or `all-smi record` for a time series. See the [all-smi releases](https://github.com/metrum-ai/all-smi/releases) and its [snapshot and recording guide](https://github.com/metrum-ai/all-smi/blob/main/docs/recording-and-scripting.md).

## Tools

| Tool | Arguments | Result |
| --- | --- | --- |
| `list_capabilities` | Empty object | Named workloads, load shape, caps and output schema versions. |
| `plan_run` | `workload`, optional `requests`, `concurrency`, `request_rate`, `duration_s`, `output_bytes` | Resolved plan and SHA-256 hash. Planning sends no traffic. |
| `start_run` | `plan_hash` | Consumes the plan and returns its run ID immediately. |
| `run_status` | `run_id` | State, elapsed seconds, completed request count and errors observed in the log. |
| `cancel_run` | `run_id` | Requests that the worker stop issuance, drain outstanding requests and flush its partial summary. |
| `get_summary` | `run_id` | The CLI's summary record, once available. |
| `compare_runs` | `run_ids` containing 2–64 distinct completed run IDs | The CLI's cross-run distributions and bootstrap intervals, using seed 0. |
| `query_telemetry` | `run_id` | Count and distribution of captured samples across labels, grouped by source, metric and unit. |

Wait for operator approval of the resolved plan before starting traffic. A plan defaults to one request at concurrency one. Requests above any operator cap are rejected. Use the returned run ID to poll status, or to cancel. Clients supplying an MCP progress token receive progress notifications on start and status calls. The wall-clock deadline terminates the worker, including outstanding requests. Subscribe to `bench://runs/<run_id>/status.json` for background progress updates between tool calls. The operating system divides the output budget between the two log files, reserving additional shares for Parquet files when enabled. A timeout or exhausted budget can leave only completed log rows.

Set a workload's `output_format` to `parquet` to retain the CLI's Parquet tables in addition to its JSON logs. These resources use the URI `bench://runs/<run_id>/<table>.parquet` and return a base64-encoded Apache Parquet file. If a decoded column contains a configured credential, reading the binary resource returns an error.

List resources to discover `bench://runs/<run_id>/requests.jsonl` and `bench://runs/<run_id>/telemetry.ndjson`. Resource reads return complete JSON lines and apply credential redaction to strings and dynamic field names. Download resources in the client before closing the stdio session. The server removes its private temporary directory on normal shutdown.

## Standard benchmark analytics

Call `analyze_runs` with a `runs` array. Each item selects a completed server run by `run_id` with an optional repeat `group`, or selects an operator-configured `archive` by name. To expose completed concurrency sweeps, the operator adds an `analytics_archives` map to the server config, for example `{"nightly":"reports/nightly-inputs.json"}`. The archive manifest contains a `runs` array in the same format as the CLI manifest. Its paths resolve relative to that file. A workload can also specify a local `sut` file. The worker passes it through the ordinary CLI SUT loader so runtime, model and GPU declarations accompany its results. Discover archive names with `list_capabilities`. Only the operator config accepts archive paths.

A request such as `{"runs":[{"archive":"nightly"}],"options":{"point":{"percentile":99,"ttft_s":1.0,"tpot_s":0.05,"reasoning_enabled":false,"cache_hit_share":0.0}}}` computes distributions and percentile-constrained goodput from captured observations. The CLI accepts the same `options` object. Set `include_cost` and provide `pricing` when asking for costs. The output includes definitions and chart-ready data for each workload. See [the manifest example and Parquet format](OUTPUT_SCHEMA.md#standard-analytics-report).

### Energy and cost

The analytics report normalizes successful output tokens/s, total input-plus-output tokens/s and completed requests/s by the measured window. Per-GPU values use the declared SUT GPU count. When that field is missing, the reader accepts `sut.extra.tensor_parallel_size` or the `--tensor-parallel-size` / `-tp` argument in `sut.runtime.config`. Per-node values require `sut.extra.node_count` or `--nnodes` in the same launch configuration. Counts must be positive. A missing divisor yields a null normalized rate.

Energy analytics use GPU board measurements and the measured stage row for the selected run. For a multi-stage run, each load point uses its own stage window. The power trace contains run-relative `t_ns` and aggregate `power_watts`. The reader aligns per-board gauges by linear interpolation and integrates the sum using trapezoids clipped to the window. When the first or last scrape falls inside the measured window, the reader can extend that edge reading by at most one configured scrape interval. A known GPU count must match the number of board series. The reader withholds whole-window energy metrics when the recorded samples cannot cover both edges. Available partial power samples remain in the trace.

The reader selects one metric family of each type in the following order. The labels identify individual boards. Multiple exporters reporting the same GPU UUID make the selected source ambiguous.

| Quantity | Metric families in preference order |
| --- | --- |
| Board power (W) | `all_smi_gpu_power_consumption_watts`, `DCGM_FI_DEV_POWER_USAGE`, `nvidia_smi_power_draw_watts`, `nv_gpu_power_usage`, `gpu_power_usage`, `gpu_package_power`, `hw_power` |
| Cumulative board energy (J or native mJ) | `all_smi_gpu_energy_hw_millijoules_total`, `DCGM_FI_DEV_TOTAL_ENERGY_CONSUMPTION`, `nvidia_smi_energy_joules_total`, `nv_energy_consumption`, `gpu_energy_consumed`, `hw_energy` |

Counter readings must bracket both window edges. The reader interpolates the edge values, converts native millijoules to joules and sums the monotone per-board deltas. A counter reset or incomplete counter coverage triggers a fallback to the integrated power trace. Output and total tokens/J divide the recorded counts by measured joules. Tokens/s/W divides the measured token rate by average watts. Average power uses integrated board power divided by measured seconds, or counter joules divided by measured seconds when the complete power trace is unavailable. Peak power is the maximum synchronized sum in the full-window trace. Energy per completed request divides joules by successes. Energy per million output or total tokens divides joules by the corresponding token count and multiplies by 1,000,000.

A cost request requires explicit prices in the options. The following illustrative prices and token ratios are user inputs.

```json
{
  "include_cost": true,
  "pricing": {
    "gpu_hour_usd": 3.6,
    "blend": {
      "input_usd_per_million": 2,
      "output_usd_per_million": 10,
      "cached_input_usd_per_million": 1,
      "input_weight": 2,
      "output_weight": 1,
      "cached_input_weight": 1
    }
  }
}
```

GPU time and token billing are independent inputs. Either price model can be supplied on its own. GPU cost (USD) equals the per-GPU hourly price times GPU count times measured hours. Cost per million output tokens equals the per-GPU hourly price divided by output tokens/s/GPU and 3,600, multiplied by 1,000,000. Output or total tokens per dollar uses the corresponding count divided by measured GPU cost. Cost per completed task divides measured GPU cost by successful requests. Blended USD per million tokens is the weighted mean across uncached input, output and cached input. In the example, four parts cost `(2×2 + 1×10 + 1×1)/4 = 3.75` USD per million blended tokens. Positive cached-input weight requires an explicit cached-input price.

## Sweep and repeat comparisons

Call `analyze_runs` with the completed run IDs. Give independent executions of the same configuration the same `group`. The example below compares two repeats of each configuration at matching load points. Replace the four IDs with IDs returned by `start_run`.

```json
{
  "runs": [
    {"run_id": "base-1", "group": "baseline"},
    {"run_id": "base-2", "group": "baseline"},
    {"run_id": "candidate-1", "group": "candidate"},
    {"run_id": "candidate-2", "group": "candidate"}
  ],
  "options": {
    "point": {"percentile": 99, "ttft_s": 0.5, "tpot_s": 0.04},
    "comparison": {
      "baseline": "baseline",
      "leaderboard_metric": "/normalization/output_tokens_per_second_per_gpu",
      "ascending": false,
      "filters": [{"metric": "/latency/ttft_s/p99", "max": 0.5}]
    }
  }
}
```

The `overview` object contains these chart-ready series and comparisons. Each observation carries its run ID, group, load, load axis and workload context.

| Field | How to read it |
| --- | --- |
| `frontier` | Plot `tokens_per_second_per_user` (reciprocal mean TPOT) on the horizontal axis and `output_tokens_per_second_per_gpu` on the vertical axis. `pareto_optimal` marks points for which no observed concurrency point is at least as high on both axes and strictly higher on one. Exact ties retain every run ID. Offered-rate points and observations missing either coordinate are excluded. |
| `goodput` | Each load reports its SLO qualification, fraction of attempts meeting the SLOs, and qualified request and output-token throughput. `max_request_throughput` and `max_token_throughput` mark the strongest qualifying points independently, including ties. The returned load, interactivity and workload context identify each operating point. |
| `load_latency` | Plot load against a distribution field such as `ttft_s.p99` or `latency_s.p50`. Each distribution includes p50, p90, p95, p99, maximum and sample count. Load is an offered request rate or concurrency according to `load_axis`. |
| `leaderboard` | Rank observations by any available numeric metric using its JSON Pointer into a point, for example `/latency/latency_s/p95`, `/context/isl_tokens/p50`, or `/energy/output_tokens_per_joule`. Each inclusive numeric filter must match. Missing values are excluded. Sorting defaults to descending per-GPU output throughput. |
| `comparisons` | At each matching load axis and load, compare each configuration with the named baseline or the first supplied group. Each metric reports the arithmetic mean for each group, candidate minus baseline, and percent change from baseline when defined. The result includes both groups' workload contexts. |

For two or more independent, complete repeats per group, `delta_bounds` gives the smallest and largest observed candidate-minus-baseline difference. For example, baseline values 10 and 12 and candidate values 16 and 18 give a mean delta of 6 and bounds of 4 to 8. A wholly positive or negative interval yields `higher` or `lower`. An interval touching zero yields `within_repeat_noise` and a null verdict. The bounds describe observed repeat variation. Missing metric coverage, fewer than two repeats, differing workload settings, or missing workload identity also yield descriptive deltas with a null verdict. Identify a workload using its captured dataset or both target lengths. When only the scenario identifies the workload, each group must have observed median input and output lengths for every repeat, with overlapping ranges for each median across the two groups. The engine, model, hardware and workload settings must remain consistent within repeats of one configuration at one load. Different configurations can use different engines or hardware.

### Point metrics

Each element of `points` describes one measured run or sweep stage. Its `context` applies to the latency, speed, goodput, hardware and cost metrics in that point. It identifies the run, model, request rate or concurrency, input and output token length distributions, declared reasoning setting, prefix-cache hit share, engine/version and SUT hardware. Scenario, dataset and target lengths appear when recorded. The report refuses a run missing its model, load, length distributions, SUT hardware, engine/version, reasoning setting or cache-hit share. Supply absent reasoning and cache values in each input’s `context` or as defaults in `options.point`. Unavailable metric observations within a contextualized point are null. This matters for reasoning and caching: a missing reasoning-token count does not establish that reasoning was disabled, and GPU cache occupancy does not measure prefix-cache hits.

The optional `point` object accepts the following query parameters.

| Parameter | Unit or range | Meaning |
| --- | --- | --- |
| `ttft_s`, `tpot_s`, `itl_s` | Nonnegative seconds | Inclusive SLO limits. Specify the timing constraints for the workload. |
| `percentile` | 0 through 100, default 99 | Type-7 percentile evaluated against each configured limit. |
| `output_tokens` | Positive integer, default 500 | Target output length for synthetic end-to-end time. |
| `reasoning_enabled` | Boolean | Operator-declared reasoning setting when the workload did not stamp it. |
| `cache_hit_share` | Fraction from 0 through 1 | Operator-declared prefix-cache hit share when measured counters are unavailable. |

Declared context must agree with observations. The report marks the source of each optional reasoning or cache value. A measured vLLM cache-hit share divides the change in prefix-cache hits by the change in prefix-cache queries across matched engine and label sets. Counter values are interpolated at measured-stage boundaries. Both counters must cover the interval, remain monotone and report positive aggregate query volume.

**Latency.** The report gives sample counts, type-7 p50/p90/p95/p99, maximum and an empirical CDF. Each CDF row contains seconds and the fraction of observations at or below that value. Repeated values share a single step. Warmup and drain requests are excluded.

| Field | Observation |
| --- | --- |
| `ttft_s` | Headline time from actual send to first token for a completed response. Request v5 counts the first visible or reasoning token and preserves configured fallback clocks. |
| `ttft_first_any_s` | Time to the first observed reasoning or visible token. HTTP-header approximations are excluded. |
| `ttft_visible_answer_s` | Time to first visible answer token. A reasoning-only response has no visible-answer observation. |
| `tpot_s` | Post-TTFT send-to-completion time divided by reported completion tokens minus one. Requires a successful request, at least two tokens and a positive decode interval. Completion counts include reported reasoning tokens. |
| `itl_s` | Intervals between successive visible output chunks, pooled across successful requests. They exclude TTFT and reasoning-only chunks. One chunk can contain several tokens. |
| `latency_s` | Successful end-to-end request time including TTFT. Strategic end-to-end measurements include admission queue time. |

**Output speed.** The `output_speed.requests` array reports rates for individual successful request sequences. `including_ttft_tps` divides reported completion tokens by send-to-completion seconds. `excluding_ttft_tps` divides completion tokens minus one by post-TTFT seconds. A request producing five tokens in three seconds with TTFT of one second runs at 5/3 tokens/s including TTFT and 2 tokens/s after TTFT. Its synthetic three-token completion takes two seconds using `TTFT + (N − 1) × TPOT`. Rate distributions summarize the individual request rates. Frontier interactivity uses the reciprocal of the mean eligible TPOT.

**SLO goodput.** At each load point, the observed percentile must meet every configured limit. Qualification requires a complete point and a successful request with a timing observation for every constrained metric on every attempt. An ITL bound applies to the pooled interval percentile for point qualification and to each request’s own interval percentile for its individual pass/fail outcome. The compliance share divides passing requests by all measured attempts. Qualifying request/s and output tokens/s use the original run’s measured window. The comparison report can select the highest sustained rates among qualifying load points. With no constraints, qualification and compliance share are null.
