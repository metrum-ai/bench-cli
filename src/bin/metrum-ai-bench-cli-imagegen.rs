// Copyright (c) 2026 Metrum AI, Inc.
// SPDX-License-Identifier: Apache-2.0
#![allow(clippy::too_many_arguments)]

use chrono::{DateTime, Utc};
use clap::Parser;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::error::Error;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, Semaphore};

const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
enum ResponseFormat {
    #[value(name = "b64_json", alias = "b64-json")]
    B64Json,
    #[value(name = "url")]
    Url,
}

impl std::fmt::Display for ResponseFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ResponseFormat::B64Json => write!(f, "b64_json"),
            ResponseFormat::Url => write!(f, "url"),
        }
    }
}

#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
enum SeedMode {
    Fixed,
    Increment,
    Prompt,
}

#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
enum LoadBalancer {
    RoundRobin,
    LeastInflight,
    Random,
    WeightedRoundRobin,
}

#[derive(Parser, Debug, Clone)]
#[command(author, version, about = "OpenAI-compatible image generation benchmark", long_about = None)]
struct Args {
    #[command(flatten)]
    output: metrum_ai_bench::parquet_output::OutputArgs,
    #[arg(long, help = "Print version information and exit")]
    version_only: bool,

    #[arg(
        long,
        default_value_t = false,
        help = "Suppress ASCII banner art if printed (one-line identity). Also set NO_BANNER=1."
    )]
    quiet: bool,

    #[arg(
        long,
        default_value_t = false,
        help = "Opt-in NTP clock check; records offset when available (does not hard-fail)"
    )]
    ntp_check: bool,

    #[arg(long)]
    scenario: String,

    #[arg(
        long,
        requires = "api_key",
        help = "OpenAI-compatible base URL, usually ending in /v1. Required with --api-key. Invalid URLs exit 2 before traffic."
    )]
    url: Option<String>,

    #[arg(
        long,
        requires = "url",
        help = "API key sent as a Bearer token. Required with --url. Use any placeholder such as \"dummy\" for servers that do not check it. Use --endpoints-file for multiple endpoints."
    )]
    api_key: Option<String>,

    #[arg(
        long,
        help = "Repeatable endpoint URL for multi-endpoint mode. Invalid URLs exit 2 before traffic."
    )]
    endpoint: Vec<String>,

    #[arg(long, help = "JSON or JSONL endpoint file")]
    endpoints_file: Option<String>,

    #[arg(long, value_enum, default_value_t = LoadBalancer::RoundRobin)]
    load_balancer: LoadBalancer,

    #[arg(long, default_value_t = false)]
    endpoint_health_check: bool,

    #[arg(long, default_value = "/models")]
    health_path: String,

    #[arg(long, default_value_t = 2)]
    max_endpoint_failures: usize,

    #[arg(long, default_value_t = 0)]
    endpoint_retry_attempts: usize,

    #[arg(long, default_value_t = 100)]
    endpoint_retry_backoff_ms: u64,

    #[arg(long)]
    model: String,

    #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
    num_requests: u32,

    #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
    concurrency: u32,

    #[arg(long, help = "Open-loop request rate (requests/second)")]
    request_rate: Option<f64>,

    #[arg(long, default_value = "constant", value_parser = ["constant", "poisson", "burst"])]
    arrival: String,

    #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
    max_concurrency: Option<u32>,

    #[arg(long)]
    prompt: Option<String>,

    #[arg(long)]
    prompts: Option<String>,

    #[arg(long, default_value = "prompt")]
    prompt_field: String,

    #[arg(long, default_value = "id")]
    id_field: String,

    #[arg(long, default_value_t = false)]
    shuffle_prompts: bool,

    #[arg(
        long,
        default_value_t = 0,
        help = "Warmup requests excluded from summary stats"
    )]
    warmup_requests: u32,

    #[arg(
        long,
        long_help = "Base RNG seed. With the default --seed-mode increment, request N uses --seed + N. Set --seed once. Do not also set a per-row seed in --prompts or a seed field in --extra-body-json/--extra-body-file: the row seed pins that request and the extra body overrides the computed seed."
    )]
    seed: Option<i64>,

    #[arg(
        long,
        value_enum,
        default_value_t = SeedMode::Increment,
        long_help = "Seed policy. increment (default): request N uses --seed + N unless the prompt row sets seed. fixed: every request uses --seed. prompt: use the row seed, falling back to --seed. A duplicate --seed on the command line does not error; the last value wins."
    )]
    seed_mode: SeedMode,

    #[arg(long, value_parser = clap::value_parser!(u32).range(1..), default_value_t = 1)]
    n: u32,

    #[arg(long, default_value = "1024x1024")]
    size: String,

    #[arg(long, value_enum, default_value_t = ResponseFormat::B64Json)]
    response_format: ResponseFormat,

    #[arg(long)]
    negative_prompt: Option<String>,

    #[arg(long)]
    num_inference_steps: Option<u32>,

    #[arg(long)]
    guidance_scale: Option<f64>,

    #[arg(long)]
    true_cfg_scale: Option<f64>,

    #[arg(
        long,
        help = "Extra JSON object merged into the request body, e.g. '{\"reasoning_effort\":\"medium\"}'. Recorded in the run manifest. See docs/REASONING_MODELS.md."
    )]
    extra_body_json: Option<String>,

    #[arg(
        long,
        help = "Path to a JSON object file merged into the request body (alternative to --extra-body-json). Recorded via the merged body template."
    )]
    extra_body_file: Option<String>,

    #[arg(long, default_value = "300")]
    request_timeout: u64,

    #[arg(long, default_value = "30")]
    connect_timeout: u64,

    #[arg(long, default_value = "60")]
    pool_idle_timeout: u64,

    #[arg(long, default_value = "60")]
    tcp_keepalive: u64,

    #[arg(
        long,
        value_name = "PATH",
        help = "Additional PEM CA certificate for TLS (private gateways)"
    )]
    ca_cert: Option<String>,

    #[arg(
        long,
        default_value_t = false,
        help = "Disable TLS certificate verification (opt-in; stamped into config)"
    )]
    insecure: bool,

    #[arg(long, default_value = "metrum-ai-bench-cli-imagegen-artifacts")]
    artifact_dir: String,

    #[arg(long)]
    data_log: String,

    #[arg(
        long,
        value_enum,
        default_value = "append",
        help = "Collision policy for --data-log (#305): append (default), refuse-existing (atomically claims the path, exit 2 if it exists), overwrite (truncates the previous log at run start, even if the new run fails), new-dir (per-run files named by run_id)"
    )]
    data_log_mode: metrum_ai_bench::jsonl::DataLogMode,

    #[command(flatten)]
    telemetry: metrum_ai_bench::telemetry::TelemetryArgs,

    #[arg(
        long,
        help = "Optional path to write summary.v5 JSON (same schema as the data-log summary line)"
    )]
    summary_json: Option<String>,

    #[arg(long, default_value = "debug.log")]
    debug_log: String,

    #[arg(long, default_value = "error.log")]
    error_log: String,

    #[arg(long, default_value_t = false)]
    save_response_json: bool,

    #[arg(long, default_value_t = false)]
    no_save_images: bool,

    #[arg(long, default_value_t = false)]
    overwrite_artifacts: bool,

    #[arg(
        long,
        default_value_t = false,
        help = "Exit non-zero if any measured request failed (default: exit 0 after writing results)"
    )]
    fail_on_error: bool,

    #[arg(
        long,
        default_value_t = false,
        help = "Exit non-zero if the run was interrupted before completing all planned requests; the partial summary and logs are still written (default: interrupted runs exit 0 after writing results)"
    )]
    fail_on_partial: bool,

    #[arg(
        long,
        default_value_t = false,
        help = "Agent/CI preset (#303): implies --fail-on-error and --fail-on-partial, so all-error, endpoint-down and interrupted runs cannot exit 0. Exploratory default: runs exit 0 after writing results and summaries, even with errors or interruption"
    )]
    ci_safety: bool,

    #[arg(
        long,
        value_name = "USD_PER_HOUR",
        help = "Declared platform cost ($/hour); overrides sut.cost.price_per_hour for cost_per_million_output_tokens"
    )]
    price_per_hour: Option<f64>,

    #[arg(
        long,
        value_name = "PATH",
        help = "Operator-declared SUT block (JSON/YAML) embedded in summary.v5 as sut"
    )]
    sut: Option<std::path::PathBuf>,

    #[arg(
        long,
        default_value_t = false,
        env = "METRUM_AI_BENCH_REQUIRE_SUT",
        help = "Refuse to run without a complete --sut block (gpu.model, gpu.count, driver_version, runtime.name/version/config, host_os); implies --redact-hostname"
    )]
    require_sut: bool,

    #[arg(
        long,
        value_enum,
        default_value = "standard",
        help = "SUT validation profile (#308): standard is the --require-sut baseline; strict additionally requires model.revision, weight/activation quantization, kv_dtype, declared kernel/graph evidence, and a linked quality-evidence artifact"
    )]
    sut_profile: metrum_ai_bench::sut::SutProfile,
    #[arg(
        long,
        default_value_t = false,
        env = "METRUM_AI_BENCH_REDACT_HOSTNAME",
        help = "Write environment.hostname as null"
    )]
    redact_hostname: bool,
}

#[derive(Clone, Debug)]
struct Endpoint {
    name: String,
    url: String,
    api_key: String,
    weight: u32,
}

#[derive(Debug, Deserialize)]
struct EndpointFile {
    endpoints: Vec<EndpointRecord>,
}

#[derive(Debug, Deserialize)]
struct EndpointRecord {
    name: Option<String>,
    url: String,
    api_key: Option<String>,
    weight: Option<u32>,
}

#[derive(Clone, Debug)]
struct PromptRow {
    id: String,
    prompt: String,
    seed: Option<i64>,
    size: Option<String>,
    negative_prompt: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
struct ImageArtifact {
    index: usize,
    path: String,
    sha256: String,
    bytes: usize,
    mime_type: String,
    width: u32,
    height: u32,
}

#[derive(Clone, Debug, Serialize)]
struct AttemptRecord {
    attempt: usize,
    endpoint_name: String,
    http_status: Option<u16>,
    latency_ms: f64,
}

#[derive(Clone, Debug)]
#[allow(dead_code)]
struct RequestOutcome {
    request_id: String,
    prompt_id: String,
    prompt_sha256: String,
    endpoint_name: String,
    endpoint_url: String,
    started_at: DateTime<Utc>,
    completed_at: DateTime<Utc>,
    latency_ms: f64,
    /// Headers-received elapsed from send Instant (seconds), when measured.
    first_byte_s: Option<f64>,
    status: String,
    http_status: Option<u16>,
    n_requested: u32,
    n_returned: u32,
    size: String,
    response_format: String,
    seed: Option<i64>,
    image_artifacts: Vec<ImageArtifact>,
    response_bytes: usize,
    attempts: Vec<AttemptRecord>,
    error_type: Option<String>,
    error_message: Option<String>,
    /// HTTP phase trace of the last attempt (the successful one on success).
    http_trace: Option<metrum_ai_bench::connect_timing::HttpTrace>,
}

#[derive(Default, Clone, Debug)]
struct EndpointRuntime {
    inflight: Arc<AtomicUsize>,
    failures: Arc<AtomicUsize>,
    ejected_until: Arc<StdMutex<Option<Instant>>>,
}

#[derive(Default, Debug)]
struct Metrics {
    outcomes: Vec<RequestOutcome>,
}

fn print_version_only() {
    println!("metrum-ai-bench-cli-imagegen version {VERSION}");
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error + Send + Sync>> {
    // Standalone --version-only must not demand run arguments (#307):
    // the run-required arguments are non-optional fields, so clap cannot
    // waive them; check before parsing.
    if metrum_ai_bench::version_only_invoked() {
        print_version_only();
        return Ok(());
    }

    let mut args = Args::parse();
    args.output.load_config()?;
    // Agent/CI preset (#303): expand before anything reads the gate flags.
    if args.ci_safety {
        args.fail_on_error = true;
        args.fail_on_partial = true;
    }
    if args.version_only {
        print_version_only();
        return Ok(());
    }
    metrum_ai_bench::banner::print_banner(VERSION, "metrum-ai-bench-cli-imagegen", args.quiet);
    let ntp_offset_ms = if args.ntp_check {
        let offset = metrum_ai_bench::timecheck::check_ntp_offset();
        if let Some(offset_ms) = offset {
            println!("NTP clock offset: {}ms", offset_ms);
        }
        offset
    } else {
        None
    };
    validate_args(&args)?;
    let (sut_block, redact_hostname) = match metrum_ai_bench::sut::resolve_sut_profile_flags(
        args.sut.as_deref(),
        args.require_sut,
        args.redact_hostname,
        args.sut_profile,
    ) {
        Ok(resolved) => resolved,
        Err(err) => {
            metrum_ai_bench::sut::exit_2_if_strict_sut_error(err.as_ref());
            return Err(err.into());
        }
    };
    let telemetry_cfg = args.telemetry.resolve_config()?;
    let arrival_kind = match (args.request_rate, args.arrival.as_str()) {
        (None, "burst") => metrum_ai_bench::load::ArrivalKind::Burst,
        (Some(_), "burst") => {
            // Configuration error: exit 2 (the code clap uses), as the
            // other binaries do via validate_arrival (#309 review).
            log::error!(
                "--arrival burst issues the whole population immediately; remove --request-rate (or use constant|poisson for paced runs)"
            );
            std::process::exit(2);
        }
        (None, _) => metrum_ai_bench::load::ArrivalKind::ClosedLoop,
        (Some(_), "poisson") => metrum_ai_bench::load::ArrivalKind::Poisson,
        (Some(_), _) => metrum_ai_bench::load::ArrivalKind::Constant,
    };
    // Uncapped bursts hold one socket per outstanding request (#309
    // review): refuse past the client fd budget before any traffic.
    if matches!(arrival_kind, metrum_ai_bench::load::ArrivalKind::Burst)
        && args.max_concurrency.is_none()
    {
        if let Err(msg) =
            metrum_ai_bench::runner::uncapped_burst_fd_guard(u64::from(args.num_requests))
        {
            log::error!("{msg}");
            std::process::exit(2);
        }
    }

    prepare_artifacts(&args)?;

    // Invalid URLs exit 2 (the configuration/usage code clap uses) before
    // any traffic (#304 review).
    let endpoints = match resolve_endpoints(&args) {
        Ok(endpoints) => endpoints,
        Err(err) => {
            metrum_ai_bench::endpoints::exit_2_if_url_validation_error(err.as_ref());
            return Err(err);
        }
    };
    metrum_ai_bench::sut::warn_remote_benchmark_urls(endpoints.iter().map(|ep| ep.url.as_str()));
    let runtime = endpoints
        .iter()
        .map(|ep| (ep.name.clone(), EndpointRuntime::default()))
        .collect::<HashMap<_, _>>();
    let runtime = Arc::new(runtime);

    let client = metrum_ai_bench::http_client::build_http_client(
        metrum_ai_bench::http_client::HttpClientOptions {
            request_timeout: None,
            connect_timeout: Duration::from_secs(args.connect_timeout),
            pool_max_idle_per_host: args.concurrency as usize,
            pool_idle_timeout: Duration::from_secs(args.pool_idle_timeout),
            tcp_keepalive: Duration::from_secs(args.tcp_keepalive),
            ca_cert: args.ca_cert.as_deref().map(std::path::Path::new),
            insecure: args.insecure,
        },
    )?;

    if args.endpoint_health_check {
        health_check_endpoints(&client, &endpoints, &args.health_path, args.request_timeout)
            .await?;
    }

    let prompts = Arc::new(load_prompts(&args)?);
    // Explicit output collision policy (#305), resolved before any traffic.
    // Ordering contract (#305 review): this is the LAST configuration step
    // before traffic because overwrite truncates immediately; any
    // pre-traffic validation must run BEFORE this call.
    // run_id is generated first so new-dir can name the per-run file.
    let run_id = metrum_ai_bench::unique_id::generate_uuid();
    let effective_data_log =
        metrum_ai_bench::jsonl::prepare_data_log(args.data_log_mode, &args.data_log, &run_id)
            .unwrap_or_else(|e| {
                // Configuration error: exit 2, the code clap uses (#304, #305).
                eprintln!("Error: data log collision: {e}");
                std::process::exit(2);
            });
    let sink = Arc::new(metrum_ai_bench::jsonl::JsonlSink::create(
        &effective_data_log,
    )?);
    let error_log = Arc::new(Mutex::new(
        OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&args.error_log)?,
    ));
    let metrics = Arc::new(Mutex::new(Metrics::default()));
    let rr = Arc::new(AtomicUsize::new(0));

    // Burst (#309): the whole population is issued at once unless
    // --max-concurrency is set (the explicit transport limit).
    let concurrency_cap = match args.max_concurrency {
        Some(cap) => cap,
        None if matches!(arrival_kind, metrum_ai_bench::load::ArrivalKind::Burst) => {
            args.num_requests
        }
        None => args.concurrency,
    };
    let sem = Arc::new(Semaphore::new(concurrency_cap as usize));
    let inflight_tracker = Arc::new(metrum_ai_bench::concurrency::InFlightTracker::new(
        concurrency_cap,
    ));
    let stop = metrum_ai_bench::runner::StopFlag::new();
    metrum_ai_bench::runner::install_stop_handlers(stop.clone());
    // Telemetry starts before the run clock so source probes are not timed.
    let mut telemetry = args
        .telemetry
        .start_session_with_timeout(
            telemetry_cfg.as_ref(),
            metrum_ai_bench::telemetry::RunStamp {
                run_id: run_id.clone(),
                tool_version: VERSION.to_string(),
                sut: sut_block.as_ref().map(serde_json::to_value).transpose()?,
                config: json!({
                    "binary": "metrum-ai-bench-cli-imagegen",
                    "scenario": args.scenario,
                    "model": args.model,
                    "size": args.size,
                    "n": args.n,
                    "num_requests": args.num_requests,
                    "concurrency": concurrency_cap,
                    "request_rate": args.request_rate,
                    "warmup_requests": args.warmup_requests,
                    "data_log": effective_data_log,
                    "telemetry": args.telemetry.telemetry,
                }),
            },
            Some(stop.clone()),
            Some(args.request_timeout),
        )
        .await?;
    if let Some(session) = telemetry.as_mut() {
        session.set_load(args.request_rate.unwrap_or(f64::from(concurrency_cap)));
    }
    // With --ndjson the run clock is the NDJSON epoch, so data-log
    // send_offset_s / scheduled_offset_s equal t_sent_ns / t_sched_ns.
    let run_start = telemetry
        .as_ref()
        .map_or_else(Instant::now, |session| session.run_start());

    let mut handles = Vec::new();
    use rand::SeedableRng;
    let mut arrival_rng =
        rand::rngs::StdRng::seed_from_u64(args.seed.unwrap_or_default() as u64 ^ 0x9e37_79b9);
    let arrival_kind = match (args.request_rate, args.arrival.as_str()) {
        (None, _) => metrum_ai_bench::load::ArrivalKind::ClosedLoop,
        (Some(_), "poisson") => metrum_ai_bench::load::ArrivalKind::Poisson,
        (Some(_), _) => metrum_ai_bench::load::ArrivalKind::Constant,
    };
    let (record_tx, record_rx) =
        tokio::sync::mpsc::unbounded_channel::<metrum_ai_bench::record::RequestRecord>();
    // Boundary-request channel (#312): the issuing loop asks the record
    // consumer (owner of the telemetry session, #310) for the synchronous
    // pre-measured baseline and awaits the ack before the first measured
    // send.
    let (boundary_tx, boundary_rx) =
        tokio::sync::mpsc::unbounded_channel::<metrum_ai_bench::telemetry::BoundaryRequest>();
    // Budget: per-source timeout × sources × 2 plus slack; default when no
    // telemetry is configured.
    let boundary_budget_ms = telemetry_cfg
        .as_ref()
        .map(|cfg| cfg.timeout_ms.max(1) * cfg.sources.len() as u64 * 2 + 1_000)
        .unwrap_or(5_000);

    // Record consumer (#310): runs concurrently with issuance so tagged
    // request rows are emitted to the NDJSON stream as requests complete,
    // interleaved with live telemetry scrapes on the same writer, instead
    // of only after the issuing loop finishes. Emission order is channel
    // receive order (per-request completion order, not seq order); the
    // ordered summary termination is unchanged. Returns the session and
    // records once all request tasks have sent.
    let consumer = tokio::spawn(async move {
        let mut record_rx = record_rx;
        let mut boundary_rx = boundary_rx;
        let mut telemetry = telemetry;
        let mut shared_records: Vec<metrum_ai_bench::record::RequestRecord> = Vec::new();
        let mut record_closed = false;
        let mut boundary_closed = false;
        // Exit when BOTH channels are closed (#310 hang class review): each
        // side is disabled once closed, and a closed-but-guarded arm never
        // spins.
        while !(record_closed && boundary_closed) {
            tokio::select! {
                biased;
                // Boundary requests (#312) are answered between records; the
                // ack goes out as soon as the scrape finishes. Biased: a
                // pending boundary beats the next record, and an in-flight
                // record finishes first (its awaits are bounded by the
                // writer channel).
                maybe_req = boundary_rx.recv(), if !boundary_closed => {
                    match maybe_req {
                        Some(req) => {
                            let outcome = match telemetry.as_mut() {
                                Some(session) => match tokio::time::timeout(
                                    Duration::from_millis(req.budget_ms),
                                    session.boundary_sample(),
                                )
                                .await
                                {
                                    Ok(outcome) => outcome,
                                    Err(_elapsed) => {
                                        session.note_boundary_timeout(req.budget_ms).await
                                    }
                                },
                                None => metrum_ai_bench::telemetry::BoundaryOutcome {
                                    ok: true,
                                    ..Default::default()
                                },
                            };
                            let _ = req.ack.send(outcome);
                        }
                        None => boundary_closed = true,
                    }
                }
                maybe_rec = record_rx.recv(), if !record_closed => {
                    match maybe_rec {
                        Some(rec) => {
                            if let Some(session) = telemetry.as_mut() {
                                session.record_request(&rec, run_start).await;
                            }
                            shared_records.push(rec);
                        }
                        None => record_closed = true,
                    }
                }
            }
        }
        (telemetry, shared_records)
    });

    let slots = metrum_ai_bench::load::schedule(
        arrival_kind,
        u64::from(args.num_requests),
        args.request_rate.unwrap_or(0.0),
        &mut arrival_rng,
    );
    let mut warmup_barrier = metrum_ai_bench::runner::WarmupBarrier::new(args.warmup_requests)
        .with_tracker(Arc::clone(&inflight_tracker));
    let mut measured_boundary_done = false;
    for slot in slots {
        // Measured requests wait for every warmup request (#226).
        let slot = warmup_barrier
            .before_slot(slot, &mut handles, run_start)
            .await;
        // A failed warmup task fails the run; skip the measured phase.
        if stop.is_stopped() || warmup_barrier.join_errors() > 0 {
            break;
        }
        let wait = slot.scheduled_delay.saturating_sub(run_start.elapsed());
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }

        if !measured_boundary_done
            && metrum_ai_bench::record::Phase::for_seq(slot.seq, args.warmup_requests)
                == metrum_ai_bench::record::Phase::Measure
        {
            // #312: the session lives in the record consumer task (#310), so
            // the boundary sample is requested over a channel and the ack is
            // awaited before the first measured send — fire-and-forget would
            // not guarantee baseline-before-send.
            let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
            match boundary_tx.send(metrum_ai_bench::telemetry::BoundaryRequest {
                budget_ms: boundary_budget_ms,
                ack: ack_tx,
            }) {
                Ok(()) => {
                    // Generous overall wait (budget + slack); a dead
                    // consumer fails the ack fast, and the consumer join
                    // below fails the run.
                    let wait_ms = boundary_budget_ms + 2_000;
                    match tokio::time::timeout(Duration::from_millis(wait_ms), ack_rx).await {
                        Ok(Ok(_outcome)) => {}
                        Ok(Err(_)) => {
                            log::error!("telemetry boundary ack dropped by the consumer");
                        }
                        Err(_) => {
                            log::error!("telemetry boundary did not answer within {wait_ms}ms");
                        }
                    }
                }
                Err(_) => {
                    log::error!("telemetry boundary request failed: record consumer is gone");
                }
            }
            measured_boundary_done = true;
            // Required boundary failures trip the stop flag inside the
            // session (boundary_sample / note_boundary_timeout): stop before
            // the first measured send (#312).
            if stop.is_stopped() {
                log::info!("Stop flag set after telemetry boundary; not issuing measured requests");
                break;
            }
        }

        let request_index = slot.seq as usize;
        let permit = metrum_ai_bench::concurrency::acquire_with_engagement(
            Arc::clone(&sem),
            &inflight_tracker,
        )
        .await?;
        let queue_delay = metrum_ai_bench::runner::queue_delay_for_slot(
            arrival_kind,
            run_start.elapsed(),
            slot.scheduled_delay,
        );
        let record_schedule = metrum_ai_bench::runner::should_record_schedule(arrival_kind);
        let scheduled_delay = slot.scheduled_delay;
        let phase = metrum_ai_bench::record::Phase::for_seq(slot.seq, args.warmup_requests);
        let args = args.clone();
        let endpoints = endpoints.clone();
        let runtime = runtime.clone();
        let client = client.clone();
        let prompts = prompts.clone();
        let sink_task = sink.clone();
        let error_log = error_log.clone();
        let metrics = metrics.clone();
        let rr = rr.clone();
        let record_tx = record_tx.clone();
        let run_id_task = run_id.clone();
        let send_offset = run_start.elapsed();
        let tracker_task = Arc::clone(&inflight_tracker);
        handles.push(tokio::spawn(async move {
            let inflight_guard = tracker_task.guard();
            let in_flight_at_send = inflight_guard.in_flight;
            let _permit = permit;
            let outcome = run_logical_request(
                request_index,
                &args,
                &client,
                &endpoints,
                &runtime,
                &prompts,
                &rr,
            )
            .await;
            drop(inflight_guard);
            if outcome.status != "success" {
                let _ = write_error(
                    &error_log,
                    &format!(
                        "{} {} {}",
                        outcome.request_id,
                        outcome.error_type.clone().unwrap_or_default(),
                        outcome.error_message.clone().unwrap_or_default()
                    ),
                )
                .await;
            }

            let latency = Duration::from_secs_f64(outcome.latency_ms / 1000.0);
            let mut record = if outcome.status == "success" {
                let mut rec = metrum_ai_bench::record::RequestRecord::success(
                    slot.seq,
                    phase,
                    outcome.endpoint_name.clone(),
                    outcome.started_at,
                    metrum_ai_bench::runner::completed_at_from_start(outcome.started_at, latency),
                    latency,
                    None,
                    None,
                    Vec::new(),
                    0,
                    0,
                    0,
                )
                .with_in_flight(in_flight_at_send);
                if let Some(fb) = outcome.first_byte_s {
                    rec = rec.with_first_byte(Duration::from_secs_f64(fb));
                }
                rec
            } else {
                let request_error = match outcome.error_type.as_deref() {
                    Some("timeout") => metrum_ai_bench::error::RequestError::Timeout,
                    Some("connect") | Some("connection_error") => {
                        metrum_ai_bench::error::RequestError::Connect
                    }
                    _ => outcome
                        .http_status
                        .map(metrum_ai_bench::error::RequestError::from_status)
                        .unwrap_or_else(|| metrum_ai_bench::error::RequestError::Other {
                            message: outcome
                                .error_message
                                .clone()
                                .unwrap_or_else(|| outcome.status.clone()),
                        }),
                };
                metrum_ai_bench::record::RequestRecord::failed(
                    slot.seq,
                    phase,
                    outcome.endpoint_name.clone(),
                    outcome.started_at,
                    metrum_ai_bench::runner::completed_at_from_start(outcome.started_at, latency),
                    latency,
                    request_error,
                )
                .with_in_flight(in_flight_at_send)
            };
            if let Some(trace) = outcome.http_trace {
                record = record.with_http_trace(trace);
            }
            record = record.with_send_offset(send_offset);
            if record_schedule {
                record = record.with_schedule(scheduled_delay, queue_delay);
            }
            record
                .modality_metrics
                .insert("images_requested".into(), f64::from(outcome.n_requested));
            record
                .modality_metrics
                .insert("images_returned".into(), f64::from(outcome.n_returned));
            record
                .modality_metrics
                .insert("response_bytes".into(), outcome.response_bytes as f64);
            if let Some(seed) = outcome.seed {
                record
                    .modality_labels
                    .insert("seed".into(), seed.to_string());
            }
            for (idx, artifact) in outcome.image_artifacts.iter().enumerate() {
                record
                    .modality_metrics
                    .insert(format!("artifact_{idx}_bytes"), artifact.bytes as f64);
                record
                    .modality_labels
                    .insert(format!("artifact_{idx}_sha256"), artifact.sha256.clone());
            }
            record = record.with_run_id(run_id_task);
            if let Err(e) = sink_task.write(&record) {
                let _ =
                    write_error(&error_log, &format!("request_record_write_error: {}", e)).await;
            }
            let _ = record_tx.send(record);
            metrics.lock().await.outcomes.push(outcome);
        }));
    }
    // Both channels must close for the consumer to exit (#312): the record
    // channel closes when every request task has sent; the boundary channel
    // closes here, once issuance is over (no more boundary requests can
    // arrive).
    drop(record_tx);
    drop(boundary_tx);

    // Join the record consumer (#310): it returns the session and records
    // once every request task has finished sending.
    let (telemetry, shared_records) = match consumer.await {
        Ok(outcome) => outcome,
        Err(e) => {
            let _ = write_error(&error_log, &format!("record_consumer_join_error: {}", e)).await;
            return Err(anyhow::anyhow!("record consumer task failed: {e}").into());
        }
    };

    for h in handles {
        h.await?;
    }
    let (telemetry_info, telemetry_verdict) =
        metrum_ai_bench::telemetry::close_session(telemetry, stop.is_stopped()).await;
    if warmup_barrier.join_errors() > 0 {
        return Err(format!(
            "{} warmup task(s) failed to join",
            warmup_barrier.join_errors()
        )
        .into());
    }

    let metrics = metrics.lock().await;
    // No measured span means an undefined rate, not elapsed setup/warmup time.
    let window_seconds = metrum_ai_bench::runner::window_seconds_from_records(&shared_records);
    let mut shared_summary = metrum_ai_bench::summary::RunSummary::from_records(
        &shared_records,
        window_seconds,
        stop.is_stopped(),
    )
    .with_config(metrum_ai_bench::summary::EffectiveRunConfig {
        run_id: run_id.clone(),
        effective_max_concurrency: concurrency_cap,
        effective_max_concurrency_source: Some(
            metrum_ai_bench::runner::effective_max_concurrency_source(
                arrival_kind,
                args.max_concurrency.is_some(),
            )
            .to_string(),
        ),
        common: metrum_ai_bench::args_common::EffectiveCommonArgs {
            scenario: Some(args.scenario.clone()),
            seed: args.seed.unwrap_or(0) as u64,
            warmup_requests: args.warmup_requests,
            request_rate: args.request_rate,
            arrival: args.arrival.clone(),
            max_concurrency: args.max_concurrency,
            load_balancer: match args.load_balancer {
                LoadBalancer::LeastInflight => {
                    metrum_ai_bench::args_common::LoadBalancer::LeastInflight
                }
                _ => metrum_ai_bench::args_common::LoadBalancer::RoundRobin,
            },
            ignore_eos: false,
            min_tokens: None,
            extra_body_json: args.extra_body_json.clone(),
            system_prompt: None,
            unique_prompts: false,
            tokenizer: None,
            slos: vec![],
            throughput_bin_seconds: 10.0,
            insecure: args.insecure,
            ca_cert: args.ca_cert.clone(),
            fail_on_error: args.fail_on_error,
            price_per_hour: args.price_per_hour,
            isl_target: None,
            osl_target: None,
            isl_tolerance: 0.0,
            osl_tolerance: 0.0,
            prompt_mix_report: None,
            fail_on_osl_mismatch: false,
            sut: args.sut.as_ref().map(|p| p.display().to_string()),
            require_sut: args.require_sut,
            redact_hostname: args.redact_hostname || args.require_sut,
        },
        effective_system_prompt: None,
        body_template: json!({
            "model": args.model,
            "prompt": "{{prompt}}",
            "n": args.n,
            "size": args.size,
            "response_format": args.response_format.to_string(),
            "seed": args.seed,
            "negative_prompt": args.negative_prompt,
            "num_inference_steps": args.num_inference_steps,
            "guidance_scale": args.guidance_scale,
            "true_cfg_scale": args.true_cfg_scale,
        }),
        unique_prompt_nonce_template: None,
        modality: [
            ("size".into(), json!(args.size.clone())),
            ("n".into(), json!(args.n)),
            (
                "response_format".into(),
                json!(args.response_format.to_string()),
            ),
        ]
        .into_iter()
        .collect(),
    });
    shared_summary.environment = metrum_ai_bench::environment::collect(
        ntp_offset_ms,
        Some(args.model.clone()),
        redact_hostname,
    );
    let price =
        metrum_ai_bench::summary::resolve_price_per_hour(args.price_per_hour, sut_block.as_ref());
    shared_summary = shared_summary
        .with_sut(sut_block)
        .with_telemetry(telemetry_info)
        .with_price(price)
        .with_observed_concurrency(Some(inflight_tracker.snapshot()));
    sink.write(&shared_summary)?;
    if let Some(export) = args.output.export("imagegen", &run_id) {
        export.modality(
            &shared_records,
            &shared_summary,
            args.telemetry.ndjson.as_deref(),
            None,
        )?;
    }
    shared_summary.print_console();
    if let Some(path) = &args.summary_json {
        fs::write(path, serde_json::to_string_pretty(&shared_summary)?)?;
    }
    telemetry_verdict?;
    let failed = metrics
        .outcomes
        .iter()
        .filter(|o| {
            o.request_id
                .parse::<u32>()
                .ok()
                .map(|n| n > args.warmup_requests)
                .unwrap_or(true)
                && o.status != "success"
        })
        .count();
    if args.fail_on_error && failed > 0 {
        return Err(anyhow::anyhow!("Test completed with {failed} errors").into());
    }
    if args.fail_on_partial && stop.is_stopped() {
        // Interrupted run rejected by the agent/CI preset (#303). The
        // partial summary and data log were already written; only the exit
        // verdict changes.
        return Err(anyhow::anyhow!(
            "Run was interrupted before completing all planned requests (rejected by --fail-on-partial / --ci-safety)"
        )
        .into());
    }
    Ok(())
}

fn validate_args(args: &Args) -> Result<(), Box<dyn Error + Send + Sync>> {
    if args.prompt.is_none() && args.prompts.is_none() {
        return Err(anyhow::anyhow!("provide --prompt or --prompts").into());
    }
    if args.url.is_some() && !args.endpoint.is_empty() {
        return Err(anyhow::anyhow!("cannot combine --url and --endpoint").into());
    }
    if args.url.is_some() && args.endpoints_file.is_some() {
        return Err(anyhow::anyhow!("cannot combine --url and --endpoints-file").into());
    }
    if !args.endpoint.is_empty() && args.endpoints_file.is_some() {
        return Err(anyhow::anyhow!("cannot combine --endpoint and --endpoints-file").into());
    }
    if parse_size(&args.size).is_none() {
        return Err(anyhow::anyhow!("--size must be formatted as WxH").into());
    }
    metrum_ai_bench::measurement::ensure_warmup_leaves_measurement(
        u64::from(args.warmup_requests),
        u64::from(args.num_requests),
    )?;
    Ok(())
}

fn prepare_artifacts(args: &Args) -> Result<(), Box<dyn Error + Send + Sync>> {
    let artifact_dir = Path::new(&args.artifact_dir);
    if artifact_dir.exists() && args.overwrite_artifacts {
        fs::remove_dir_all(artifact_dir)?;
    }
    fs::create_dir_all(artifact_dir)?;
    if args.save_response_json {
        fs::create_dir_all(artifact_dir.join("responses"))?;
    }
    File::create(&args.debug_log)?;
    Ok(())
}

fn resolve_endpoints(args: &Args) -> Result<Vec<Endpoint>, Box<dyn Error + Send + Sync>> {
    if let Some(url) = &args.url {
        // Fail fast on malformed URLs before any benchmark traffic (#304).
        // The typed error lets the caller exit with the usage code 2.
        metrum_ai_bench::endpoints::validate_endpoint_url(url)?;
        return Ok(vec![Endpoint {
            name: endpoint_name(url, 0),
            url: normalize_base_url(url),
            api_key: args
                .api_key
                .clone()
                .unwrap_or_else(|| "dummy-api-key".to_string()),
            weight: 1,
        }]);
    }
    if !args.endpoint.is_empty() {
        for url in &args.endpoint {
            metrum_ai_bench::endpoints::validate_endpoint_url(url)?;
        }
        return Ok(args
            .endpoint
            .iter()
            .enumerate()
            .map(|(i, url)| Endpoint {
                name: endpoint_name(url, i),
                url: normalize_base_url(url),
                api_key: args
                    .api_key
                    .clone()
                    .unwrap_or_else(|| "dummy-api-key".to_string()),
                weight: 1,
            })
            .collect());
    }
    if let Some(path) = &args.endpoints_file {
        let raw = fs::read_to_string(path)?;
        let records = if raw.trim_start().starts_with('{') {
            serde_json::from_str::<EndpointFile>(&raw)?.endpoints
        } else if raw.trim_start().starts_with('[') {
            serde_json::from_str::<Vec<EndpointRecord>>(&raw)?
        } else {
            raw.lines()
                .filter(|line| !line.trim().is_empty())
                .map(serde_json::from_str::<EndpointRecord>)
                .collect::<Result<Vec<_>, _>>()?
        };
        if records.is_empty() {
            return Err(anyhow::anyhow!("endpoints file contains no endpoints").into());
        }
        for rec in &records {
            if let Err(err) = metrum_ai_bench::endpoints::validate_endpoint_url(&rec.url) {
                return Err(metrum_ai_bench::endpoints::UrlValidationError(format!(
                    "{err} (endpoints file '{path}')"
                ))
                .into());
            }
        }
        return Ok(records
            .into_iter()
            .enumerate()
            .map(|(i, rec)| Endpoint {
                name: rec.name.unwrap_or_else(|| endpoint_name(&rec.url, i)),
                url: normalize_base_url(&rec.url),
                api_key: rec.api_key.unwrap_or_else(|| {
                    args.api_key
                        .clone()
                        .unwrap_or_else(|| "dummy-api-key".to_string())
                }),
                weight: rec.weight.unwrap_or(1).max(1),
            })
            .collect());
    }
    Err(anyhow::anyhow!("provide --url, --endpoint, or --endpoints-file").into())
}

fn normalize_base_url(url: &str) -> String {
    url.trim_end_matches('/').to_string()
}

/// Accept either an OpenAI base URL (`.../v1`) or a full generations path
/// (`.../v1/images/generations`).
fn generations_url(endpoint_url: &str) -> String {
    let trimmed = endpoint_url.trim_end_matches('/');
    if trimmed.ends_with("/images/generations") {
        trimmed.to_string()
    } else {
        format!("{trimmed}/images/generations")
    }
}

fn endpoint_name(url: &str, idx: usize) -> String {
    url.strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .unwrap_or(url)
        .split('/')
        .next()
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| format!("endpoint-{}", idx))
}

async fn health_check_endpoints(
    client: &Client,
    endpoints: &[Endpoint],
    health_path: &str,
    request_timeout: u64,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    for ep in endpoints {
        let url = format!("{}{}", ep.url, health_path);
        let resp = client
            .get(&url)
            .bearer_auth(&ep.api_key)
            .timeout(Duration::from_secs(request_timeout))
            .send()
            .await?;
        if !resp.status().is_success() {
            return Err(anyhow::anyhow!(
                "endpoint {} health check failed with {}",
                ep.name,
                resp.status()
            )
            .into());
        }
    }
    Ok(())
}

fn load_prompts(args: &Args) -> Result<Vec<PromptRow>, Box<dyn Error + Send + Sync>> {
    if let Some(prompt) = &args.prompt {
        // Leave seed unset so SeedMode::Increment can apply args.seed + request_index.
        // JSONL rows may still set an explicit per-row seed.
        return Ok(vec![PromptRow {
            id: "prompt-0".to_string(),
            prompt: prompt.clone(),
            seed: None,
            size: None,
            negative_prompt: args.negative_prompt.clone(),
        }]);
    }
    let path = args.prompts.as_ref().unwrap();
    let file = File::open(path)?;
    let reader = BufReader::new(file);
    let mut rows = Vec::new();
    for (idx, line) in reader.lines().enumerate() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let v: Value = serde_json::from_str(&line)?;
        let prompt = v
            .get(&args.prompt_field)
            .and_then(Value::as_str)
            .ok_or_else(|| {
                anyhow::anyhow!("prompt row {} missing field {}", idx, args.prompt_field)
            })?
            .to_string();
        let id = v
            .get(&args.id_field)
            .and_then(Value::as_str)
            .map(|s| s.to_string())
            .unwrap_or_else(|| format!("prompt-{}", idx));
        rows.push(PromptRow {
            id,
            prompt,
            seed: v.get("seed").and_then(Value::as_i64),
            size: v.get("size").and_then(Value::as_str).map(|s| s.to_string()),
            negative_prompt: v
                .get("negative_prompt")
                .and_then(Value::as_str)
                .map(|s| s.to_string()),
        });
    }
    if rows.is_empty() {
        return Err(anyhow::anyhow!("no prompts loaded from {}", path).into());
    }
    if args.shuffle_prompts {
        use rand::rngs::StdRng;
        use rand::seq::SliceRandom;
        use rand::SeedableRng;
        let seed = args.seed.unwrap_or(0) as u64;
        rows.shuffle(&mut StdRng::seed_from_u64(seed));
    }
    Ok(rows)
}

async fn run_logical_request(
    request_index: usize,
    args: &Args,
    client: &Client,
    endpoints: &[Endpoint],
    runtime: &HashMap<String, EndpointRuntime>,
    prompts: &[PromptRow],
    rr: &AtomicUsize,
) -> RequestOutcome {
    let prompt = prompts[request_index % prompts.len()].clone();
    let request_id = format!("{:06}", request_index + 1);
    let seed = resolve_seed(args, &prompt, request_index);
    let size = prompt.size.clone().unwrap_or_else(|| args.size.clone());
    let prompt_sha256 = metrum_ai_bench::imagegen::hex_sha256(prompt.prompt.as_bytes());
    let started_at = Utc::now();
    let mut attempts = Vec::new();
    let mut last_error_type = None;
    let mut last_error_message = None;
    let mut last_trace = None;

    for attempt_index in 0..=args.endpoint_retry_attempts {
        let random_index = request_index
            .wrapping_mul(0x9e37_79b1)
            .wrapping_add(attempt_index)
            .wrapping_add(args.seed.unwrap_or_default() as usize);
        let ep = choose_endpoint(args.load_balancer, endpoints, runtime, rr, random_index);
        let ep_rt = runtime.get(&ep.name).expect("endpoint runtime exists");
        ep_rt.inflight.fetch_add(1, Ordering::SeqCst);
        let attempt_start = Instant::now();
        // One trace slot per attempt, so a retry's phases are not mixed in.
        let connect_slot = metrum_ai_bench::connect_timing::ConnectSlot::new();
        let result = metrum_ai_bench::connect_timing::with_connect_slot(
            Arc::clone(&connect_slot),
            make_image_request(
                request_index,
                attempt_index,
                args,
                client,
                &ep,
                &prompt,
                seed,
                &size,
            ),
        )
        .await;
        last_trace = Some(connect_slot.trace());
        ep_rt.inflight.fetch_sub(1, Ordering::SeqCst);
        match result {
            Ok((status, artifacts, response_bytes, n_returned, first_byte, service_latency)) => {
                let latency_ms = service_latency.as_secs_f64() * 1000.0;
                attempts.push(AttemptRecord {
                    attempt: attempt_index + 1,
                    endpoint_name: ep.name.clone(),
                    http_status: Some(status),
                    latency_ms,
                });
                ep_rt.failures.store(0, Ordering::SeqCst);
                let completed_at = Utc::now();
                // Sum attempt service times (excludes decode/hash/write and retry sleep).
                let logical_latency_ms: f64 = attempts.iter().map(|a| a.latency_ms).sum();
                return RequestOutcome {
                    request_id,
                    prompt_id: prompt.id,
                    prompt_sha256,
                    endpoint_name: ep.name,
                    endpoint_url: ep.url,
                    started_at,
                    completed_at,
                    latency_ms: logical_latency_ms,
                    first_byte_s: Some(first_byte.as_secs_f64()),
                    status: "success".to_string(),
                    http_status: Some(status),
                    n_requested: args.n,
                    n_returned,
                    size,
                    response_format: args.response_format.to_string(),
                    seed,
                    image_artifacts: artifacts,
                    response_bytes,
                    attempts,
                    error_type: None,
                    error_message: None,
                    http_trace: last_trace,
                };
            }
            Err((err_type, http_status, err_message)) => {
                let latency_ms = attempt_start.elapsed().as_secs_f64() * 1000.0;
                attempts.push(AttemptRecord {
                    attempt: attempt_index + 1,
                    endpoint_name: ep.name.clone(),
                    http_status,
                    latency_ms,
                });
                ep_rt.failures.fetch_add(1, Ordering::SeqCst);
                if err_type == "connect" || err_type == "connection_error" {
                    if let Ok(mut guard) = ep_rt.ejected_until.lock() {
                        *guard = Some(Instant::now() + Duration::from_secs(5));
                    }
                }
                last_error_type = Some(err_type);
                last_error_message = Some(err_message);
                if attempt_index < args.endpoint_retry_attempts {
                    tokio::time::sleep(Duration::from_millis(args.endpoint_retry_backoff_ms)).await;
                }
            }
        }
    }

    let completed_at = Utc::now();
    let latency_ms: f64 = attempts.iter().map(|a| a.latency_ms).sum();
    let endpoint = attempts
        .last()
        .map(|a| a.endpoint_name.clone())
        .unwrap_or_else(|| "unknown".to_string());
    RequestOutcome {
        request_id,
        prompt_id: prompt.id,
        prompt_sha256,
        endpoint_name: endpoint.clone(),
        endpoint_url: endpoints
            .iter()
            .find(|e| e.name == endpoint)
            .map(|e| e.url.clone())
            .unwrap_or_default(),
        started_at,
        completed_at,
        latency_ms,
        first_byte_s: None,
        status: last_error_type
            .clone()
            .unwrap_or_else(|| "error".to_string()),
        http_status: attempts.last().and_then(|a| a.http_status),
        n_requested: args.n,
        n_returned: 0,
        size,
        response_format: args.response_format.to_string(),
        seed,
        image_artifacts: Vec::new(),
        response_bytes: 0,
        attempts,
        error_type: last_error_type,
        error_message: last_error_message,
        http_trace: last_trace,
    }
}

fn choose_endpoint(
    strategy: LoadBalancer,
    endpoints: &[Endpoint],
    runtime: &HashMap<String, EndpointRuntime>,
    rr: &AtomicUsize,
    random_index: usize,
) -> Endpoint {
    let is_ejected = |name: &str| -> bool {
        runtime
            .get(name)
            .and_then(|rt| {
                rt.ejected_until
                    .lock()
                    .ok()
                    .and_then(|g| (*g).map(|until| Instant::now() < until))
            })
            .unwrap_or(false)
    };
    match strategy {
        LoadBalancer::LeastInflight => endpoints
            .iter()
            .min_by_key(|ep| {
                let ejected = is_ejected(&ep.name);
                let inflight = runtime
                    .get(&ep.name)
                    .map(|rt| rt.inflight.load(Ordering::SeqCst))
                    .unwrap_or(usize::MAX);
                (u8::from(ejected), inflight)
            })
            .unwrap()
            .clone(),
        LoadBalancer::Random => {
            let idx = random_index % endpoints.len();
            endpoints[idx].clone()
        }
        LoadBalancer::WeightedRoundRobin => {
            let weighted: Vec<&Endpoint> = endpoints
                .iter()
                .flat_map(|ep| std::iter::repeat_n(ep, ep.weight as usize))
                .collect();
            let idx = rr.fetch_add(1, Ordering::SeqCst) % weighted.len();
            weighted[idx].clone()
        }
        LoadBalancer::RoundRobin => {
            let idx = rr.fetch_add(1, Ordering::SeqCst) % endpoints.len();
            endpoints[idx].clone()
        }
    }
}

fn resolve_seed(args: &Args, prompt: &PromptRow, request_index: usize) -> Option<i64> {
    match args.seed_mode {
        SeedMode::Prompt => prompt.seed.or(args.seed),
        SeedMode::Fixed => prompt.seed.or(args.seed),
        SeedMode::Increment => prompt
            .seed
            .or_else(|| args.seed.map(|s| s + request_index as i64)),
    }
}

async fn make_image_request(
    request_index: usize,
    attempt_index: usize,
    args: &Args,
    client: &Client,
    endpoint: &Endpoint,
    prompt: &PromptRow,
    seed: Option<i64>,
    size: &str,
) -> Result<(u16, Vec<ImageArtifact>, usize, u32, Duration, Duration), (String, Option<u16>, String)>
{
    let url = generations_url(&endpoint.url);
    let extra =
        load_extra_body(args).map_err(|e| ("schema_error".to_string(), None, e.to_string()))?;
    let response_format = args.response_format.to_string();
    let body = metrum_ai_bench::imagegen::GenerationBody {
        model: &args.model,
        prompt: &prompt.prompt,
        n: args.n,
        size,
        response_format: &response_format,
        seed,
        negative_prompt: prompt
            .negative_prompt
            .as_deref()
            .or(args.negative_prompt.as_deref()),
        num_inference_steps: args.num_inference_steps,
        guidance_scale: args.guidance_scale,
        true_cfg_scale: args.true_cfg_scale,
        extra: extra.as_ref(),
    }
    .to_json();

    let send_start = Instant::now();
    let resp = metrum_ai_bench::connect_timing::send(
        client
            .post(&url)
            .bearer_auth(&endpoint.api_key)
            .json(&body)
            .timeout(Duration::from_secs(args.request_timeout)),
    )
    .await
    .map_err(|e| {
        let typed = metrum_ai_bench::error::RequestError::from_reqwest(&e);
        let err_type = match typed {
            metrum_ai_bench::error::RequestError::Timeout => "timeout",
            metrum_ai_bench::error::RequestError::Connect => "connect",
            _ => "request_error",
        };
        // reqwest's Display embeds the full request URL (userinfo, query);
        // this text reaches the per-run error.log, so redact it (#332).
        (
            err_type.to_string(),
            e.status().map(|s| s.as_u16()),
            metrum_ai_bench::endpoints::redact_reqwest_error(&e),
        )
    })?;
    let first_byte = send_start.elapsed();
    let status = resp.status().as_u16();
    let bytes = metrum_ai_bench::connect_timing::read_body(resp)
        .await
        .map_err(|e| {
            let typed = metrum_ai_bench::error::RequestError::from_reqwest(&e);
            let err_type = match typed {
                metrum_ai_bench::error::RequestError::Connect => "connect",
                metrum_ai_bench::error::RequestError::Timeout => "timeout",
                _ => "connection_error",
            };
            // Same redaction as the send failure: the body-read Display can
            // embed the URL and this text reaches error.log (#332).
            (
                err_type.to_string(),
                Some(status),
                metrum_ai_bench::endpoints::redact_reqwest_error(&e),
            )
        })?;
    // Service latency ends once the response body is fully read; decode/hash/write
    // below are client-side and excluded from the measured interval.
    let service_latency = send_start.elapsed();
    if !(200..300).contains(&status) {
        return Err((
            "http_error".to_string(),
            Some(status),
            String::from_utf8_lossy(&bytes).to_string(),
        ));
    }
    let response_bytes = bytes.len();
    let parsed: Value = serde_json::from_slice(&bytes)
        .map_err(|e| ("schema_error".to_string(), Some(status), e.to_string()))?;
    if args.save_response_json {
        let response_path = Path::new(&args.artifact_dir)
            .join("responses")
            .join(format!(
                "{:06}-attempt-{}.json",
                request_index + 1,
                attempt_index + 1
            ));
        fs::write(
            response_path,
            serde_json::to_vec_pretty(&parsed).unwrap_or_default(),
        )
        .map_err(|e| ("artifact_error".to_string(), Some(status), e.to_string()))?;
    }
    let data = metrum_ai_bench::imagegen::response_items(&parsed)
        .map_err(|(kind, message)| (kind.to_string(), Some(status), message))?;
    let mut artifacts = Vec::new();
    if args.response_format == ResponseFormat::B64Json {
        // Decode and write one image at a time, as before the move into the
        // library: earlier images reach disk even if a later one fails.
        for (idx, item) in data.iter().enumerate() {
            let image = metrum_ai_bench::imagegen::decode_image_item(item)
                .map_err(|(kind, message)| (kind.to_string(), Some(status), message))?;
            let path =
                Path::new(&args.artifact_dir).join(format!("{:06}-{}.png", request_index + 1, idx));
            if !args.no_save_images {
                fs::write(&path, &image.bytes)
                    .map_err(|e| ("artifact_error".to_string(), Some(status), e.to_string()))?;
            }
            artifacts.push(ImageArtifact {
                index: idx,
                path: if args.no_save_images {
                    String::new()
                } else {
                    path.to_string_lossy().to_string()
                },
                sha256: image.sha256,
                bytes: image.bytes.len(),
                mime_type: "image/png".to_string(),
                width: image.width,
                height: image.height,
            });
        }
    }
    Ok((
        status,
        artifacts,
        response_bytes,
        data.len() as u32,
        first_byte,
        service_latency,
    ))
}

fn load_extra_body(
    args: &Args,
) -> Result<Option<Map<String, Value>>, Box<dyn Error + Send + Sync>> {
    let raw = if let Some(s) = &args.extra_body_json {
        Some(s.clone())
    } else if let Some(path) = &args.extra_body_file {
        Some(fs::read_to_string(path)?)
    } else {
        None
    };
    if let Some(raw) = raw {
        let v: Value = serde_json::from_str(&raw)?;
        let obj = v
            .as_object()
            .ok_or_else(|| anyhow::anyhow!("extra body must be a JSON object"))?;
        return Ok(Some(obj.clone()));
    }
    Ok(None)
}

async fn write_error(
    error_log: &Arc<Mutex<File>>,
    line: &str,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let mut file = error_log.lock().await;
    writeln!(file, "{}", line)?;
    Ok(())
}

fn parse_size(size: &str) -> Option<(u32, u32)> {
    let (w, h) = size.split_once('x')?;
    Some((w.parse().ok()?, h.parse().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    fn prompt_row(seed: Option<i64>) -> PromptRow {
        PromptRow {
            id: "prompt-0".into(),
            prompt: "x".into(),
            seed,
            size: None,
            negative_prompt: None,
        }
    }

    fn parse_args(extra: &[&str]) -> Args {
        let mut argv = vec![
            "metrum-ai-bench-cli-imagegen",
            "--scenario",
            "t",
            "--model",
            "m",
            "--num-requests",
            "3",
            "--concurrency",
            "1",
            "--data-log",
            "out.jsonl",
            "--prompt",
            "x",
            "--seed",
            "7",
        ];
        argv.extend_from_slice(extra);
        Args::try_parse_from(argv).expect("parse args")
    }

    #[test]
    fn parses_size() {
        assert_eq!(parse_size("1024x512"), Some((1024, 512)));
        assert_eq!(parse_size("bad"), None);
    }

    #[test]
    fn generations_url_accepts_base_or_full_path() {
        assert_eq!(
            generations_url("http://localhost:8000/v1"),
            "http://localhost:8000/v1/images/generations"
        );
        assert_eq!(
            generations_url("http://localhost:8000/v1/"),
            "http://localhost:8000/v1/images/generations"
        );
        assert_eq!(
            generations_url("http://localhost:8000/v1/images/generations"),
            "http://localhost:8000/v1/images/generations"
        );
        assert_eq!(
            generations_url("http://localhost:8000/v1/images/generations/"),
            "http://localhost:8000/v1/images/generations"
        );
    }

    #[test]
    fn single_prompt_row_leaves_seed_unset_for_increment() {
        let args = parse_args(&["--seed-mode", "increment"]);
        let rows = load_prompts(&args).expect("load");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].seed, None);
        assert_eq!(resolve_seed(&args, &rows[0], 0), Some(7));
        assert_eq!(resolve_seed(&args, &rows[0], 1), Some(8));
        assert_eq!(resolve_seed(&args, &rows[0], 2), Some(9));
    }

    #[test]
    fn increment_honors_explicit_prompt_seed() {
        let args = parse_args(&["--seed-mode", "increment"]);
        let row = prompt_row(Some(42));
        assert_eq!(resolve_seed(&args, &row, 0), Some(42));
        assert_eq!(resolve_seed(&args, &row, 1), Some(42));
    }

    #[test]
    fn fixed_and_prompt_modes_use_cli_seed_when_row_has_none() {
        let fixed = parse_args(&["--seed-mode", "fixed"]);
        let prompt_mode = parse_args(&["--seed-mode", "prompt"]);
        let row = prompt_row(None);
        assert_eq!(resolve_seed(&fixed, &row, 0), Some(7));
        assert_eq!(resolve_seed(&fixed, &row, 1), Some(7));
        assert_eq!(resolve_seed(&prompt_mode, &row, 0), Some(7));
        assert_eq!(resolve_seed(&prompt_mode, &row, 1), Some(7));
    }
}
