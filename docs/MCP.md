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

The release archive and repository include the benchmark workflow at `skills/bench-cli/SKILL.md`. Install the `bench-cli` directory in your client's skills directory alongside the MCP configuration. The skill covers plan confirmation, polling, cancellation, telemetry and report interpretation.

## Connect a client

Register a local stdio server with Claude Code:

```sh
claude mcp add --transport stdio bench -- /absolute/path/metrum-ai-bench-cli mcp --config /absolute/path/bench-mcp.json
```

For Claude Desktop, add the executable and arguments to the desktop configuration and restart the application:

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
