// Copyright (c) 2026 Metrum AI, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Stdio control plane. Workloads come from the operator's configuration.
//! Each run uses the normal modality executable and owns a private directory.
mod config;
mod resources;

use config::{Config, Limits, Modality};
use metrum_ai_bench::record::{SCHEMA_VERSION_REQUEST, SCHEMA_VERSION_SUMMARY};
use rmcp::model::*;
use rmcp::service::RequestContext;
use rmcp::{RoleServer, ServerHandler, ServiceExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::process::{Child, Command};
use tokio::sync::oneshot;

type Context = RequestContext<RoleServer>;
type Result<T> = std::result::Result<T, ErrorData>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PlanArgs {
    workload: String,
    concurrency: Option<u32>,
    requests: Option<u32>,
    request_rate: Option<f64>,
    duration_s: Option<u32>,
    output_bytes: Option<u64>,
}

#[derive(Clone, Serialize)]
struct Plan {
    workload: String,
    modality: Modality,
    model: String,
    endpoints: Vec<String>,
    telemetry_sources: Vec<String>,
    output_format: config::OutputFormat,
    #[serde(flatten)]
    limits: Limits,
}

struct Run {
    dir: PathBuf,
    started: Instant,
    ended: Option<Instant>,
    state: &'static str,
    modality: &'static str,
    parquet: bool,
    cancel: Option<oneshot::Sender<()>>,
}

#[derive(Default)]
struct State {
    plans: BTreeMap<String, Plan>,
    runs: BTreeMap<String, Run>,
    subscriptions: BTreeMap<String, tokio::task::AbortHandle>,
}

struct Server {
    config: Config,
    output: tempfile::TempDir,
    state: Mutex<State>,
    updates: tokio::sync::broadcast::Sender<String>,
}

const FILES: [&str; 2] = ["requests.jsonl", "telemetry.ndjson"];

fn invalid(message: &'static str) -> ErrorData {
    ErrorData::invalid_params(message, None)
}

fn io_error() -> ErrorData {
    ErrorData::internal_error("run output unavailable", None)
}

pub(super) fn serve(path: &Path) -> anyhow::Result<()> {
    let server = Arc::new(Server {
        config: Config::load(path)?,
        output: tempfile::tempdir()?,
        state: Mutex::new(State::default()),
        updates: tokio::sync::broadcast::channel(32).0,
    });
    tokio::runtime::Runtime::new()?.block_on(async move {
        Handler(server)
            .serve(rmcp::transport::stdio())
            .await?
            .waiting()
            .await?;
        Ok(())
    })
}

impl Server {
    fn plan(&self, args: PlanArgs) -> Result<Value> {
        let work = self
            .config
            .workloads
            .get(&args.workload)
            .ok_or_else(|| invalid("unknown workload"))?;
        let caps = &self.config.caps;
        let limits = Limits {
            concurrency: args.concurrency.unwrap_or(1),
            requests: args.requests.unwrap_or(1),
            request_rate: args.request_rate.unwrap_or(caps.request_rate),
            duration_s: args.duration_s.unwrap_or(caps.duration_s),
            output_bytes: args.output_bytes.unwrap_or(caps.output_bytes),
        };
        if !limits.valid()
            || limits.concurrency > caps.concurrency
            || limits.requests > caps.requests
            || limits.request_rate > caps.request_rate
            || limits.duration_s > caps.duration_s
            || limits.output_bytes > caps.output_bytes
        {
            return Err(invalid(
                "requested load exceeds configured limits or is zero",
            ));
        }
        let plan = Plan {
            workload: args.workload,
            modality: work.modality,
            model: work.model.clone(),
            endpoints: work.urls.clone(),
            telemetry_sources: work.sources.clone(),
            output_format: work.output_format,
            limits,
        };
        let plan_hash = metrum_ai_bench::imagegen::hex_sha256(
            &serde_json::to_vec(&plan).map_err(|_| io_error())?,
        );
        let result = json!({"plan_hash":plan_hash,"plan":plan});
        let mut state = self.state.lock().unwrap();
        if state.plans.len() >= 128 && !state.plans.contains_key(&plan_hash) {
            return Err(invalid("too many pending plans"));
        }
        state.plans.insert(plan_hash, plan);
        Ok(result)
    }

    fn start(self: &Arc<Self>, hash: &str) -> Result<Value> {
        let mut state = self.state.lock().unwrap();
        if state.runs.values().any(|r| r.ended.is_none()) {
            return Err(invalid("another run is active"));
        }
        let plan = state
            .plans
            .get(hash)
            .ok_or_else(|| invalid("unknown or already started plan"))?
            .clone();
        let work = &self.config.workloads[&plan.workload];
        let id = uuid::Uuid::new_v4().to_string();
        let dir = self.output.path().join(&id);
        std::fs::create_dir(&dir).map_err(|_| io_error())?;
        let binary = super::sibling_binary(work.modality.binary()).map_err(|_| io_error())?;
        let parquet = matches!(work.output_format, config::OutputFormat::Parquet);
        // Two JSON logs and at most six single-part Parquet datasets.
        let file_count = if parquet {
            2 + resources::MAX_TABLES
        } else {
            2
        };
        let mut cmd = Command::new(binary);
        if parquet {
            cmd.args(["--output-format", "parquet", "--output-dir", "parquet"]);
        }

        cmd.kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .current_dir(&dir)
            .env("METRUM_BENCH_MCP_RUN_ID", &id)
            .env("METRUM_BENCH_MCP_ENDPOINTS_HASH", &work.endpoints_hash)
            .env(
                "METRUM_BENCH_MCP_FILE_BYTES",
                (plan.limits.output_bytes / file_count).to_string(),
            )
            .arg("--endpoints-file")
            .arg(&work.endpoints_file)
            .arg("--model")
            .arg(&work.model)
            .args([
                "--scenario",
                "mcp",
                "--redact-hostname",
                "--debug-log",
                "/dev/null",
                "--error-log",
                "/dev/null",
            ])
            .args(["--data-log", FILES[0], "--ndjson", FILES[1]])
            .arg("--num-requests")
            .arg(plan.limits.requests.to_string())
            .arg("--concurrency")
            .arg(plan.limits.concurrency.to_string())
            .arg("--max-concurrency")
            .arg(plan.limits.concurrency.to_string())
            .arg("--request-rate")
            .arg(plan.limits.request_rate.to_string())
            .arg("--request-timeout")
            .arg(plan.limits.duration_s.to_string());
        match work.modality {
            Modality::Llm | Modality::Vlm => {
                if matches!(work.modality, Modality::Llm) {
                    cmd.args(["--mode", "chat"]);
                }
                cmd.arg("--streaming")
                    .arg("--max-tokens")
                    .arg(work.max_tokens.unwrap_or(64).to_string())
                    .arg("--prompts")
                    .arg(&work.dataset);
            }
            Modality::Imagegen => {
                cmd.arg("--no-save-images")
                    .arg("--prompts")
                    .arg(&work.dataset);
            }
            Modality::Asr => {
                cmd.arg("--input").arg(&work.dataset);
            }
        }
        if let Some(path) = &work.sut {
            cmd.arg("--sut").arg(path);
        }
        if let Some(path) = &work.telemetry {
            cmd.arg("--telemetry")
                .arg(path)
                .env("METRUM_BENCH_MCP_TELEMETRY_HASH", &work.telemetry_hash);
        }
        let child = cmd
            .spawn()
            .map_err(|_| ErrorData::internal_error("worker could not start", None))?;
        let (cancel, rx) = oneshot::channel();
        let started = Instant::now();
        state.plans.remove(hash);
        state.runs.insert(
            id.clone(),
            Run {
                dir,
                started,
                ended: None,
                state: "running",
                modality: work.modality.name(),
                parquet,
                cancel: Some(cancel),
            },
        );
        let server = self.clone();
        let run_id = id.clone();
        tokio::spawn(async move {
            let status_uri = format!("bench://runs/{run_id}/{}", resources::STATUS);
            let run_dir = server.dir(&run_id).expect("registered run directory");
            let worker = monitor(
                child,
                rx,
                Duration::from_secs(plan.limits.duration_s.into()),
            );
            tokio::pin!(worker);
            let mut tick = tokio::time::interval(Duration::from_millis(100));
            let mut previous = 0;
            let status = loop {
                tokio::select! {
                    status = &mut worker => break status,
                    _ = tick.tick() => {
                        let bytes = std::fs::metadata(run_dir.join(FILES[0])).map_or(0,|m|m.len());
                        if previous != bytes {
                            previous = bytes;
                            let _ = server.updates.send(status_uri.clone());
                        }
                    }
                }
            };
            {
                let mut state = server.state.lock().unwrap();
                let run = state.runs.get_mut(&run_id).unwrap();
                run.state = status;
                run.ended = Some(Instant::now());
                run.cancel.take();
            }
            let _ = server.updates.send(status_uri);
        });
        Ok(json!({"run_id":id}))
    }

    fn dir(&self, id: &str) -> Result<PathBuf> {
        self.state
            .lock()
            .unwrap()
            .runs
            .get(id)
            .map(|r| r.dir.clone())
            .ok_or_else(|| invalid("unknown run"))
    }

    fn status(&self, id: &str) -> Result<Value> {
        let (dir, elapsed, state) = {
            let state = self.state.lock().unwrap();
            let r = state.runs.get(id).ok_or_else(|| invalid("unknown run"))?;
            (
                r.dir.clone(),
                r.ended
                    .unwrap_or_else(Instant::now)
                    .duration_since(r.started),
                r.state,
            )
        };
        let records = rows(&dir, FILES[0])?;
        let requests = records
            .iter()
            .filter(|r| r["schema_version"] == SCHEMA_VERSION_REQUEST);
        let mut count = 0;
        let mut errors = 0;
        for record in requests {
            count += 1;
            if !record["error"].is_null() {
                errors += 1;
            }
        }
        Ok(
            json!({"run_id":id, "state":state, "elapsed_s":elapsed.as_secs_f64(), "requests_completed":count, "errors":errors}),
        )
    }

    fn summary(&self, id: &str) -> Result<Value> {
        rows(&self.dir(id)?, FILES[0])?
            .into_iter()
            .rev()
            .find(|r| r["schema_version"] == SCHEMA_VERSION_SUMMARY)
            .ok_or_else(|| invalid("summary unavailable"))
    }

    fn analytics(&self, args: &Value) -> Result<Value> {
        use metrum_ai_bench::analytics_report::{datasets, report, Options};
        let options: Options =
            serde_json::from_value(args.get("options").cloned().unwrap_or_else(|| json!({})))
                .map_err(|_| invalid("invalid analytics options"))?;
        let mut inputs = Vec::new();
        for run in args["runs"].as_array().unwrap() {
            if let Some(name) = run["archive"].as_str() {
                let path = self
                    .config
                    .analytics_archives
                    .get(name)
                    .ok_or_else(|| invalid("unknown analytics archive"))?;
                inputs.extend(
                    metrum_ai_bench::analytics_report::archived_inputs(path)
                        .map_err(|_| invalid("invalid analytics archive data"))?,
                );
                continue;
            }
            let dir = self.dir(run["run_id"].as_str().unwrap())?;
            let first = inputs.len();
            inputs.extend(
                datasets(
                    rows(&dir, FILES[0])?,
                    rows(&dir, FILES[1])?,
                    run["group"].as_str(),
                )
                .map_err(|_| invalid("completed run data required"))?,
            );
            let context =
                serde_json::from_value(run.get("context").cloned().unwrap_or_else(|| json!({})))
                    .map_err(|_| invalid("invalid workload context"))?;
            for dataset in &mut inputs[first..] {
                dataset.context = context;
            }
        }
        let report = report(inputs,&options).map_err(|_| invalid("analytics requires compatible workload context, valid metric options and an explicit price for cost"))?;
        if serde_json::to_vec(&report).map_err(|_| io_error())?.len() as u64
            > self.config.caps.output_bytes
        {
            return Err(invalid("analytics report exceeds server output cap"));
        }
        Ok(report)
    }

    fn telemetry(&self, id: &str) -> Result<Value> {
        let mut values: BTreeMap<(String, String, String), Vec<f64>> = BTreeMap::new();
        for row in rows(&self.dir(id)?, FILES[1])? {
            if row["kind"] == "telemetry" {
                let sample: metrum_ai_bench::telemetry::TelemetryRow =
                    serde_json::from_value(row).map_err(|_| io_error())?;
                values
                    .entry((sample.src, sample.metric, sample.unit))
                    .or_default()
                    .push(sample.value);
            }
        }
        let aggregates: Vec<_> = values
            .into_iter()
            .map(|((source, metric, unit), samples)| {
                json!({"source":source,"metric":metric,"unit":unit,"count":samples.len(),
                "distribution":metrum_ai_bench::stats::DistSummary::from_values(&samples)})
            })
            .collect();
        Ok(json!({"run_id":id,"aggregates":aggregates}))
    }
}

async fn monitor(
    mut child: Child,
    mut cancel: oneshot::Receiver<()>,
    duration: Duration,
) -> &'static str {
    let control_pipe = child.stdin.take();
    let deadline = tokio::time::Instant::now() + duration;
    tokio::select! {
        status = child.wait() => if status.is_ok_and(|s| s.success()) { "complete" } else { "failed" },
        _ = tokio::time::sleep_until(deadline) => {
            let _ = child.kill().await;
            "timed_out"
        }
        _ = &mut cancel => {
            drop(control_pipe);
            if tokio::time::timeout_at(deadline, child.wait()).await.is_err() { let _ = child.kill().await; }
            "cancelled"
        }
    }
}

/// Include only newline-terminated rows. A running worker can be between writes.
fn rows(dir: &Path, name: &str) -> Result<Vec<Value>> {
    let bytes = match std::fs::read(dir.join(name)) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(_) => return Err(io_error()),
    };
    bytes
        .split_inclusive(|&b| b == b'\n')
        .filter(|line| line.ends_with(b"\n"))
        .map(|line| serde_json::from_slice(line).map_err(|_| io_error()))
        .collect()
}

fn tools() -> Vec<Tool> {
    let string = json!({"type":"string"});
    let integer = json!({"type":"integer","minimum":1});
    let id = json!({"run_id":string});
    let make = |name, description, properties, required: &[&str]| {
        Tool::new(name, description,
        json!({"type":"object","properties":properties,"required":required,"additionalProperties":false}).as_object().unwrap().clone())
    };
    vec![
        make(
            "list_capabilities",
            "List configured workloads, load shape, schema versions and server caps.",
            json!({}),
            &[],
        ),
        make(
            "plan_run",
            "Resolve an allowed workload and its limits without sending traffic.",
            json!({"workload":string, "requests":integer,"concurrency":integer,"request_rate":{"type":"number","exclusiveMinimum":0},"duration_s":integer,"output_bytes":{"type":"integer","minimum":2}}),
            &["workload"],
        ),
        make(
            "start_run",
            "Consume a plan hash and start its run in the background.",
            json!({"plan_hash":string}),
            &["plan_hash"],
        ),
        make(
            "run_status",
            "Get state, elapsed time, request and error counts.",
            id.clone(),
            &["run_id"],
        ),
        make(
            "cancel_run",
            "Stop issuing requests and finish the partial log.",
            id.clone(),
            &["run_id"],
        ),
        make(
            "get_summary",
            "Read the CLI run summary.",
            id.clone(),
            &["run_id"],
        ),
        make(
            "analyze_runs",
            "Compute contextual distributions, frontier, SLO goodput, costs, energy and repeat-aware comparisons from completed runs.",
            json!({"runs":{"type":"array","minItems":1,"maxItems":64,"items":{"oneOf":[{"type":"object","properties":{"run_id":string,"group":{"type":"string","minLength":1},"context":{"type":"object","properties":{"reasoning_enabled":{"type":"boolean"},"cache_hit_share":{"type":"number","minimum":0,"maximum":1}},"additionalProperties":false}},"required":["run_id"],"additionalProperties":false},{"type":"object","properties":{"archive":string},"required":["archive"],"additionalProperties":false}]}},"options":{"type":"object","properties":{"point":{"type":"object"},"comparison":{"type":"object"},"pricing":{"type":"object"},"include_cost":{"type":"boolean"}},"additionalProperties":false}}),
            &["runs"],
        ),
        make(
            "compare_runs",
            "Build the CLI cross-run report in the supplied order.",
            json!({"run_ids":{"type":"array","items":string,"minItems":2,"maxItems":64,"uniqueItems":true}}),
            &["run_ids"],
        ),
        make(
            "query_telemetry",
            "Aggregate recorded samples grouped by source, metric and unit.",
            id,
            &["run_id"],
        ),
    ]
}

#[derive(Clone)]
struct Handler(Arc<Server>);

impl ServerHandler for Handler {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_resources()
                .enable_resources_subscribe()
                .build(),
        )
        .with_server_info(Implementation::new(
            "metrum-ai-bench-cli",
            env!("CARGO_PKG_VERSION"),
        ))
    }
    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: Context,
    ) -> Result<ListToolsResult> {
        Ok(ListToolsResult::with_all_items(tools()))
    }
    fn get_tool(&self, name: &str) -> Option<Tool> {
        tools().into_iter().find(|tool| tool.name == name)
    }
    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: Context,
    ) -> Result<CallToolResponse> {
        let tool = self
            .get_tool(&request.name)
            .ok_or_else(|| invalid("unknown tool"))?;
        let args = Value::Object(request.arguments.unwrap_or_default());
        if !jsonschema::is_valid(&Value::Object((*tool.input_schema).clone()), &args) {
            return Err(invalid("invalid tool arguments"));
        }
        let id = args["run_id"].as_str().unwrap_or_default();
        let mut result = match request.name.as_ref() {
            "list_capabilities" => {
                json!({"workloads":self.0.config.workloads.iter().map(|(name,w)| json!({"name":name,"modality":w.modality,"model":w.model})).collect::<Vec<_>>(),
                "analytics_archives":self.0.config.analytics_archives.keys().collect::<Vec<_>>(),"scenarios":["constant-rate"],"caps":self.0.config.caps,"schema_versions":[SCHEMA_VERSION_REQUEST,SCHEMA_VERSION_SUMMARY,metrum_ai_bench::telemetry::TELEMETRY_SCHEMA_VERSION,"metrum-ai-bench-cli.cross-run.v1",metrum_ai_bench::analytics_report::VERSION]})
            }
            "plan_run" => self
                .0
                .plan(serde_json::from_value(args).map_err(|_| invalid("invalid plan"))?)?,
            "start_run" => self.0.start(args["plan_hash"].as_str().unwrap())?,
            "run_status" => self.0.status(id)?,
            "cancel_run" => {
                let mut state = self.0.state.lock().unwrap();
                let run = state
                    .runs
                    .get_mut(id)
                    .ok_or_else(|| invalid("unknown run"))?;
                if let Some(cancel) = run.cancel.take() {
                    let _ = cancel.send(());
                    run.state = "cancelling";
                }
                json!({"run_id":id,"state":run.state})
            }
            "analyze_runs" => self.0.analytics(&args)?,
            "get_summary" => self.0.summary(id)?,
            "query_telemetry" => self.0.telemetry(id)?,
            "compare_runs" => {
                let summaries: Vec<_> = args["run_ids"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .rev()
                    .map(|id| self.0.summary(id.as_str().unwrap()))
                    .collect::<Result<_>>()?;
                metrum_ai_bench::summary::cross_run_report(&summaries, 0)
            }
            _ => return Err(invalid("unknown tool")),
        };
        if matches!(request.name.as_ref(), "start_run" | "run_status") {
            if let Some(token) = context.meta.get_progress_token() {
                let _ = context
                    .peer
                    .notify_progress(ProgressNotificationParam::new(
                        token,
                        result["requests_completed"].as_f64().unwrap_or(0.0),
                    ))
                    .await;
            }
        }
        self.0.config.redact(&mut result);
        Ok(CallToolResult::structured(result).into())
    }
    async fn list_resources(
        &self,
        _: Option<PaginatedRequestParams>,
        _: Context,
    ) -> Result<ListResourcesResult> {
        Ok(self.0.list_resources())
    }
    async fn subscribe(&self, request: SubscribeRequestParams, context: Context) -> Result<()> {
        self.0.subscribe(request.uri, context)
    }
    async fn unsubscribe(&self, request: UnsubscribeRequestParams, _: Context) -> Result<()> {
        if let Some(handle) = self
            .0
            .state
            .lock()
            .unwrap()
            .subscriptions
            .remove(&request.uri)
        {
            handle.abort();
        }
        Ok(())
    }
    fn accepted_subscription_filter(
        &self,
        requested: &SubscriptionFilter,
    ) -> Option<SubscriptionFilter> {
        Some(self.0.accepted(requested))
    }
    async fn listen(&self, context: rmcp::service::SubscriptionContext) -> Result<()> {
        self.0.listen(context).await
    }
    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _: Context,
    ) -> Result<ReadResourceResponse> {
        self.0.read_resource(request.uri)
    }
}
