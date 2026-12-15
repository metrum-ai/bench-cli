---
# Copyright (c) 2026 Metrum AI, Inc.
# SPDX-License-Identifier: Apache-2.0
name: bench-cli
description: Plan, confirm, run and compare bounded inference benchmarks through the bench-cli MCP server from any MCP-capable agent.
---

# Benchmark a configured inference workload

Use the bench-cli tools for latency, throughput, error-rate and captured telemetry questions involving a configured inference endpoint.

1. Call `list_capabilities`. Match the requested modality and model to a named workload.
2. Call `plan_run` with the workload and the requested limits. Show the operator the endpoint, model, rate, concurrency, request count, duration and output budget. Keep the returned hash.
3. Obtain confirmation for the resolved plan. Call `start_run` with that hash and retain the run ID.
4. Poll `run_status`. Report elapsed time, completed requests and errors. Use `cancel_run` if the operator stops the run. Wait for a terminal status before reporting final metrics.
5. Read `get_summary`. Report the measurement cohort and sample count with throughput, TTFT (time to first token), and end-to-end latency percentiles. Check TTFT provenance, errors, partial status and missing samples before interpreting differences.
6. Use `compare_runs` on comparable workloads. Explain differences in endpoints, models, rate, concurrency and request counts. Include the run IDs with results.
7. Use `query_telemetry` for measurements captured during a run, such as GPU metrics scraped from an all-smi API endpoint in the workload's telemetry file. For live hardware state outside a run, run `all-smi snapshot --format json` if you have a shell on the benchmark host, and check its `errors` array. Without a shell, report that live hardware state is unavailable. Match device identity, source names and measurement windows when you compare the two.

Read resources for the complete recorded rows. Save required outputs before disconnecting. Supply credentials only through operator-managed endpoint configurations.

For benchmark comparisons, call `analyze_runs` with the completed run IDs. Use a shared group label for independent repeats of the same configuration. Discover operator-published strategic sweeps through `list_capabilities.analytics_archives` and pass their archive names. Read each point's workload context and definitions before interpreting rates. Report both throughput and interactivity, and include the repeat bounds with each directional comparison. Supply an explicit price to request cost results.
