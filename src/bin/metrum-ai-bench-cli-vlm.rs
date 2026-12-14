// Copyright (c) 2026 Metrum AI, Inc.
// SPDX-License-Identifier: Apache-2.0
#![allow(clippy::too_many_arguments)]

use chrono::Utc;
use clap::Parser;
use log::{debug, error, info, warn};
use metrum_ai_bench::endpoints::resolve_endpoints;
use metrum_ai_bench::prompt_inputs::{is_http_url, load_metrum_ai_bench_vlm_records};
use metrum_ai_bench::unique_id;
use metrum_ai_bench::vlm::{
    build_request_body, build_request_bytes, inline_image_bytes, ImageCache, ImageData,
};
use rand::seq::SliceRandom;
use rand::SeedableRng;
use reqwest::Client;
use serde_json::{json, Value};
use simplelog::*;
use std::fs::File;
use std::{
    error::Error,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::Semaphore;

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Write a failed request.v3 for preprocess / body-build skips so attempted
/// counts and `--fail-on-error` stay honest (N-03).
fn emit_preprocess_failure(
    sink: &std::sync::Arc<metrum_ai_bench::jsonl::JsonlSink>,
    record_tx: &tokio::sync::mpsc::UnboundedSender<metrum_ai_bench::record::RequestRecord>,
    seq: u64,
    warmup_requests: u32,
    endpoint: &str,
    run_start: Instant,
    run_id: &str,
    arrival_kind: metrum_ai_bench::load::ArrivalKind,
    scheduled_delay: Duration,
    queue_delay: Duration,
    message: String,
) {
    let send_offset = run_start.elapsed();
    let started_at = Utc::now();
    let latency = Duration::ZERO;
    let phase = metrum_ai_bench::record::Phase::for_seq(seq, warmup_requests);
    let mut rec = metrum_ai_bench::record::RequestRecord::failed(
        seq,
        phase,
        endpoint.to_string(),
        started_at,
        metrum_ai_bench::runner::completed_at_from_start(started_at, latency),
        latency,
        metrum_ai_bench::error::RequestError::Other { message },
    )
    .with_send_offset(send_offset)
    .with_run_id(run_id);
    if metrum_ai_bench::runner::should_record_schedule(arrival_kind) {
        rec = rec.with_schedule(scheduled_delay, queue_delay);
    }
    if let Err(e) = sink.write(&rec) {
        warn!("Failed to write preprocess-failure JSONL: {e}");
    }
    let _ = record_tx.send(rec);
}

/// Bodies with less inline image data than this are built on the request
/// task; larger ones on the blocking pool (#242).
const INLINE_BODY_BUILD_BYTES: usize = 256 * 1024;

/// Per-run body settings; each request adds its prompt and images and
/// serializes the result before its send offset (#242).
struct BodyParams {
    model: String,
    max_tokens: u32,
    temperature: f32,
    image_detail: String,
    server_side_download: bool,
    streaming: bool,
    ignore_eos: bool,
    min_tokens: Option<u32>,
    extra_body_json: Option<String>,
    system_prompt: Option<String>,
}

impl BodyParams {
    /// Build and serialize one request body. Blocking CPU work for large
    /// images: run it on the blocking pool.
    fn to_bytes(&self, prompt: &str, images: &[ImageData]) -> Result<bytes::Bytes, String> {
        build_request_bytes(
            &self.model,
            self.max_tokens,
            self.temperature,
            prompt,
            images,
            &self.image_detail,
            self.server_side_download,
            self.streaming,
            self.ignore_eos,
            self.min_tokens,
            self.extra_body_json.as_deref(),
            self.system_prompt.as_deref(),
        )
        .map_err(|e| e.to_string())
    }
}

#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
enum MetrumAiBenchVLMImageDetail {
    Low,
    High,
}

impl std::fmt::Display for MetrumAiBenchVLMImageDetail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MetrumAiBenchVLMImageDetail::Low => write!(f, "low"),
            MetrumAiBenchVLMImageDetail::High => write!(f, "high"),
        }
    }
}

#[derive(Parser, Debug)]
#[command(author, version, about = "A tool for load testing AI models", long_about = None)]
struct Args {
    #[command(flatten)]
    output: metrum_ai_bench::parquet_output::OutputArgs,
    #[arg(long, help = "Print version information and exit")]
    version_only: bool,

    #[arg(
        long,
        default_value_t = false,
        help = "Opt-in NTP clock check; records offset when available (does not hard-fail)"
    )]
    ntp_check: bool,

    #[arg(long, help = "Descriptor for the scenario being run")]
    scenario: String,

    #[arg(
        long,
        requires = "api_key",
        help = "URL of the AI model endpoint (use --endpoints-file for multiple). Required with --api-key. Invalid URLs exit 2 before traffic."
    )]
    url: Option<String>,

    #[arg(
        long,
        help = "Path to endpoints config file (YAML). Mutually exclusive with --url/--api-key"
    )]
    endpoints_file: Option<String>,

    #[arg(long, value_parser = clap::value_parser!(u32).range(1..), help = "Number of requests to send (must be >= 1)")]
    num_requests: u32,

    #[arg(long, value_parser = clap::value_parser!(u32).range(1..), help = "Number of concurrent requests (must be >= 1)")]
    concurrency: u32,

    #[arg(
        long,
        help = "Path to the JSONL file containing prompts (one object per line with \"prompt\" and \"image_urls\" or \"image_url\"; each image is a local path, file:// URI, http(s) URL, or base64 data: URL)"
    )]
    prompts: String,

    #[arg(
        long,
        default_value = "warn",
        help = "Log level: error, warn, info, debug, trace"
    )]
    log_level: String,

    #[arg(long, help = "Model identifier")]
    model: String,

    #[arg(long, help = "Path to the data log file")]
    data_log: String,

    #[arg(
        long,
        value_enum,
        default_value = "append",
        help = "Collision policy for --data-log (#305): append (default), refuse-existing (atomically claims the path, exit 2 if it exists), overwrite (truncates the previous log at run start, even if the new run fails), new-dir (per-run files named by run_id)"
    )]
    data_log_mode: metrum_ai_bench::jsonl::DataLogMode,

    #[command(flatten)]
    common: metrum_ai_bench::args_common::CommonBenchArgs,

    #[command(flatten)]
    telemetry: metrum_ai_bench::telemetry::TelemetryArgs,

    #[arg(
        long,
        default_value_t = false,
        help = "Enable streaming mode for measured TTFT/ITL"
    )]
    streaming: bool,

    #[arg(
        long,
        default_value_t = false,
        help = "When actual first-token TTFT is missing, approximate it from HTTP time-to-first-byte and record provenance"
    )]
    infer_ttft_from_first_byte: bool,

    #[arg(long, value_parser = ["first-token"], conflicts_with = "infer_ttft_from_first_byte", help = "Deprecated redundant alias: first actual streamed token is now the default")]
    ttft_fallback: Option<String>,

    #[arg(
        long,
        help = "Allow missing TTFT in exploratory runs; request errors and safety gates still apply"
    )]
    allow_missing_ttft: bool,

    #[arg(
        long,
        help = "Fail reasoning-only length-truncated responses (implied by --ci-safety)"
    )]
    strict_reasoning_truncation: bool,

    #[arg(long, help = "Maximum number of tokens")]
    max_tokens: u32,

    #[arg(long, default_value_t = 0.1, help = "Temperature for sampling")]
    temperature: f32,

    #[arg(long, default_value = "debug.log", help = "Path to the debug log file")]
    debug_log: String,

    #[arg(long, default_value = "error.log", help = "Path to the error log file")]
    error_log: String,

    #[arg(long, default_value = "120", help = "Request timeout in seconds")]
    request_timeout: u64,

    #[arg(long, default_value = "30", help = "Connect timeout in seconds")]
    connect_timeout: u64,

    #[arg(long, default_value = "60", help = "Pool idle timeout in seconds")]
    pool_idle_timeout: u64,

    #[arg(long, default_value = "60", help = "TCP keepalive in seconds")]
    tcp_keepalive: u64,

    #[arg(
        long,
        requires = "url",
        help = "API key sent as a Bearer token. Required with --url. Use any placeholder such as \"dummy\" for servers that do not check it. Use --endpoints-file for multiple endpoints."
    )]
    api_key: Option<String>,

    #[arg(long, help = "Stop sending new requests after N seconds")]
    stop_after_seconds: Option<u64>,

    #[arg(
        long,
        help = "Ramp up period in seconds to gradually increase concurrency"
    )]
    ramp_up_seconds: Option<u64>,

    #[arg(
        long,
        default_value = "1",
        help = "Number of images to include per request (OpenAI supports multiple images per prompt)"
    )]
    num_images_batch: usize,

    #[arg(long, default_value = "1000", value_parser = clap::value_parser!(u32).range(1..), help = "Size of the image cache (must be >= 1)")]
    image_cache_size: u32,

    #[arg(long, value_parser = clap::value_parser!(u32).range(1..), help = "Maximum image dimension (width/height) in pixels, must be >= 1 if set")]
    max_image_dimension: Option<u32>,

    #[arg(
        long,
        default_value_t = false,
        help = "Re-encode images as JPEG instead of sending the original bytes"
    )]
    reencode_jpeg: bool,

    #[arg(
        long,
        default_value = "low",
        value_enum,
        help = "Image detail level: 'low' or 'high'"
    )]
    image_detail: MetrumAiBenchVLMImageDetail,

    #[arg(
        long,
        default_value_t = false,
        help = "Send http(s) image URLs for the server to download instead of base64 encoding them; local paths, file:// and data: URLs are rejected in this mode"
    )]
    server_side_download: bool,
}

async fn make_request(
    client: &Client,
    url: &str,
    payload: bytes::Bytes,
    request_timeout: u64,
    api_key: &str,
    images: &[ImageData],
    streaming: bool,
) -> Result<
    (
        Duration,
        Duration,
        Option<Duration>,
        u64,
        u64,
        u64,
        Vec<(u64, (u32, u32))>,
        Option<Duration>,
        Vec<Duration>,
        String,
        Option<u64>,
        Option<metrum_ai_bench::error::RequestError>,
        Option<String>,
        bool,
        (bool, bool),
    ),
    Box<dyn Error + Send + Sync>,
> {
    // The body arrives serialized: no JSON encoding inside the window (#242).
    let start_time = Instant::now();

    debug!(
        "Request URL: {} ({} body bytes)",
        metrum_ai_bench::endpoints::redact_url(url),
        payload.len()
    );

    let response = match metrum_ai_bench::connect_timing::send(
        client
            .post(url)
            .header("Content-Type", "application/json")
            .header("Authorization", format!("Bearer {}", api_key))
            .body(payload)
            .timeout(Duration::from_secs(request_timeout)),
    )
    .await
    {
        Ok(resp) => resp,
        Err(e) => return Err(metrum_ai_bench::error::RequestError::from_reqwest(&e).into()),
    };
    let first_byte = start_time.elapsed();

    if !response.status().is_success() {
        let status = response.status();
        let headers = response.headers().clone();
        let error_body = response
            .text()
            .await
            .unwrap_or_else(|_| "No error body".to_string());
        warn!(
            "Request failed with status: {} - Body: {} (headers: {:?})",
            status, error_body, headers
        );
        return Err(metrum_ai_bench::error::RequestError::from_status(status.as_u16()).into());
    }

    let image_stats: Vec<(u64, (u32, u32))> = images
        .iter()
        .map(|img| (img.size_bytes, (img.width, img.height)))
        .collect();

    if streaming {
        let stream = metrum_ai_bench::chat_stream::consume_preserving_usage(
            metrum_ai_bench::connect_timing::counted(response.bytes_stream()),
            start_time,
            true,
            false,
        )
        .await?;
        let output_error = stream.output_error();
        return Ok((
            stream.latency,
            first_byte,
            stream.ttft,
            stream.prompt_tokens,
            stream.completion_tokens,
            stream.total_tokens,
            image_stats,
            stream.first_reasoning,
            stream.itl,
            stream.completion_text,
            stream.reasoning_tokens,
            output_error,
            stream.finish_reason,
            stream.usage_complete,
            (
                stream.prompt_tokens_present,
                stream.completion_tokens_present,
            ),
        ));
    }

    let body = metrum_ai_bench::connect_timing::read_body(response).await?;
    let response_text = String::from_utf8_lossy(&body).into_owned();
    if response_text.contains("base64") {
        debug!("Response body: (redacted: contains image data)");
    } else {
        debug!("Response body: {}", response_text);
    }

    let json_resp: Value = serde_json::from_str(&response_text)?;
    let total_time = start_time.elapsed();

    let usage = json_resp.get("usage").unwrap_or(&Value::Null);
    let usage_complete = usage.get("prompt_tokens").and_then(Value::as_u64).is_some()
        && usage
            .get("completion_tokens")
            .and_then(Value::as_u64)
            .is_some();
    let prompt_tokens = usage
        .get("prompt_tokens")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let completion_tokens = usage
        .get("completion_tokens")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let total_tokens = usage
        .get("total_tokens")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let reasoning_tokens = metrum_ai_bench::usage::reasoning_tokens(usage);
    let completion_text = json_resp
        .get("choices")
        .and_then(|c| c.get(0))
        .and_then(|c| c.get("message"))
        .and_then(|m| m.get("content"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    // Non-streaming: TTFT is not measured (do not fabricate latency/tokens).
    Ok((
        total_time,
        first_byte,
        None,
        prompt_tokens,
        completion_tokens,
        total_tokens,
        image_stats,
        None,
        Vec::new(),
        completion_text,
        reasoning_tokens,
        metrum_ai_bench::chat_stream::response_output_error(&json_resp),
        metrum_ai_bench::chat_stream::response_finish_reason(&json_resp).map(str::to_owned),
        usage_complete,
        metrum_ai_bench::chat_stream::usage_presence(usage),
    ))
}

fn print_version_only() {
    println!("metrum-ai-bench-cli-vlm version {VERSION}");
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error + Send + Sync>> {
    metrum_ai_bench::runner::apply_mcp_file_limit()?;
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
    args.common.apply_ci_safety_preset();
    if args.ttft_fallback.is_some() && !args.streaming {
        return Err("--ttft-fallback requires streaming".into());
    }

    if args.ttft_fallback.is_some() {
        eprintln!("warning: --ttft-fallback is deprecated; first-any TTFT is now the default");
    }

    // Check for version-only flag first
    if args.version_only {
        print_version_only();
        return Ok(());
    }

    metrum_ai_bench::banner::print_banner(VERSION, "metrum-ai-bench-cli-vlm", args.common.quiet);

    metrum_ai_bench::measurement::ensure_warmup_leaves_measurement(
        u64::from(args.common.warmup_requests),
        u64::from(args.num_requests),
    )?;

    // #308: a strict-profile refusal exits 2 (the configuration code).
    let (sut_block, redact_hostname) = match args.common.resolve_sut() {
        Ok(resolved) => resolved,
        Err(err) => {
            metrum_ai_bench::sut::exit_2_if_strict_sut_error(err.as_ref());
            return Err(err.into());
        }
    };
    let arrival_kind = args.common.arrival_kind();
    if let Err(e) = args.common.validate_arrival() {
        eprintln!("Error: {e}");
        std::process::exit(2);
    }
    // Uncapped bursts hold one socket per outstanding request (#309
    // review): refuse past the client fd budget before any traffic.
    if matches!(
        args.common.arrival_kind(),
        metrum_ai_bench::load::ArrivalKind::Burst
    ) && args.common.max_concurrency.is_none()
    {
        if let Err(msg) =
            metrum_ai_bench::runner::uncapped_burst_fd_guard(u64::from(args.num_requests))
        {
            eprintln!("Error: {msg}");
            std::process::exit(2);
        }
    }

    let telemetry_cfg = args.telemetry.resolve_config()?;

    // Resolve endpoints (single url+api_key or multi from file)
    // Invalid URLs exit 2 (the configuration/usage code clap uses) before
    // traffic (#304 review).
    let resolved_endpoints = match resolve_endpoints(
        args.url.as_deref(),
        args.api_key.as_deref(),
        args.endpoints_file.as_deref(),
    ) {
        Ok(endpoints) => endpoints,
        Err(err) => {
            metrum_ai_bench::endpoints::exit_2_if_url_validation_error(err.as_ref());
            return Err(err);
        }
    };
    metrum_ai_bench::sut::warn_remote_benchmark_urls(resolved_endpoints.urls());

    // Validate ramp-up period if specified
    if let Some(ramp_up) = args.ramp_up_seconds {
        if let Some(stop_after) = args.stop_after_seconds {
            if ramp_up >= stop_after {
                return Err("Ramp-up period must be less than stop-after period".into());
            }
        }
    }
    let ntp_offset_ms = if args.ntp_check {
        let offset = metrum_ai_bench::timecheck::check_ntp_offset();
        if let Some(offset_ms) = offset {
            println!("NTP clock offset: {}ms", offset_ms);
        }
        offset
    } else {
        None
    };

    // Convert string log level to LevelFilter
    let log_level = match args.log_level.to_lowercase().as_str() {
        "error" => LevelFilter::Error,
        "warn" => LevelFilter::Warn,
        "info" => LevelFilter::Info,
        "debug" => LevelFilter::Debug,
        "trace" => LevelFilter::Trace,
        _ => LevelFilter::Warn,
    };

    // Initialize logging with configured level
    CombinedLogger::init(vec![
        WriteLogger::new(
            log_level,
            Config::default(),
            File::create(&args.debug_log).map_err(|e| {
                format!(
                    "Failed to create debug log file '{}': {}",
                    args.debug_log, e
                )
            })?,
        ),
        WriteLogger::new(
            LevelFilter::Error,
            Config::default(),
            File::create(&args.error_log).map_err(|e| {
                format!(
                    "Failed to create error log file '{}': {}",
                    args.error_log, e
                )
            })?,
        ),
        TermLogger::new(
            log_level,
            Config::default(),
            TerminalMode::Mixed,
            ColorChoice::Auto,
        ),
    ])?;

    info!(
        "Starting load test with {} requests at {} concurrency",
        args.num_requests, args.concurrency
    );

    let run_id = unique_id::generate_uuid();

    let client = metrum_ai_bench::http_client::build_http_client(
        metrum_ai_bench::http_client::HttpClientOptions {
            request_timeout: Some(Duration::from_secs(args.request_timeout)),
            connect_timeout: Duration::from_secs(args.connect_timeout),
            pool_max_idle_per_host: args.concurrency as usize,
            pool_idle_timeout: Duration::from_secs(args.pool_idle_timeout),
            tcp_keepalive: Duration::from_secs(args.tcp_keepalive),
            ca_cert: args.common.ca_cert.as_deref().map(std::path::Path::new),
            insecure: args.common.insecure,
        },
    )?;

    let mut records = load_metrum_ai_bench_vlm_records(&args.prompts)?;
    records.shuffle(&mut rand::rngs::StdRng::seed_from_u64(args.common.seed));
    info!("Loaded {} prompts from '{}'", records.len(), args.prompts);

    let mut image_cache = ImageCache::new(args.image_cache_size as usize)?;
    if !args.server_side_download {
        info!("Preloading images into cache before the measurement window");
        for rec in &records {
            for url in &rec.1 {
                if let Err(e) = image_cache
                    .get_or_load(
                        &client,
                        url,
                        args.max_image_dimension,
                        args.request_timeout,
                        args.reencode_jpeg,
                    )
                    .await
                {
                    warn!(
                        "Image preload failed for {}: {e}",
                        // Log the redacted ref: http(s) URLs can carry
                        // credentials (#332).
                        if url.starts_with("http://") || url.starts_with("https://") {
                            metrum_ai_bench::endpoints::redact_url(url)
                        } else {
                            metrum_ai_bench::prompt_inputs::image_ref_key(url)
                        }
                    );
                }
            }
        }
    }
    let body_params = Arc::new(BodyParams {
        model: args.model.clone(),
        max_tokens: args.max_tokens,
        temperature: args.temperature,
        image_detail: args.image_detail.to_string(),
        server_side_download: args.server_side_download,
        streaming: args.streaming,
        ignore_eos: args.common.ignore_eos,
        min_tokens: args.common.min_tokens,
        extra_body_json: args.common.extra_body_json.clone(),
        system_prompt: args.common.system_prompt.clone(),
    });

    // Burst (#309): the whole population is issued at once unless
    // --max-concurrency is set (the explicit transport limit).
    let concurrency_cap = match args.common.max_concurrency {
        Some(cap) => cap,
        None if matches!(arrival_kind, metrum_ai_bench::load::ArrivalKind::Burst) => {
            args.num_requests
        }
        None => args.concurrency,
    };
    let semaphore = Arc::new(Semaphore::new(concurrency_cap as usize));
    let inflight_tracker = Arc::new(metrum_ai_bench::concurrency::InFlightTracker::new(
        concurrency_cap,
    ));
    let endpoint_selector = Arc::new(metrum_ai_bench::endpoints::EndpointSelector::new(
        &resolved_endpoints,
    ));
    // Explicit output collision policy (#305), resolved before any traffic.
    // Ordering contract (#305 review): this is the LAST configuration step
    // before traffic because overwrite truncates immediately; any
    // pre-traffic validation must run BEFORE this call.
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
    let stop = metrum_ai_bench::runner::StopFlag::new();
    metrum_ai_bench::runner::install_stop_handlers(stop.clone());
    let mut handles = vec![];

    // Telemetry starts before the run clock so source probes are not timed.
    let mut telemetry = args
        .telemetry
        .start_session_with_timeout(
            telemetry_cfg.as_ref(),
            metrum_ai_bench::telemetry::RunStamp {
                run_id: run_id.clone(),
                tool_version: VERSION.to_string(),
                sut: sut_block.as_ref().map(serde_json::to_value).transpose()?,
                config: serde_json::json!({
                    "binary": "metrum-ai-bench-cli-vlm",
                    "scenario": args.scenario,
                    "model": args.model,
                    "streaming": args.streaming,
                    "num_requests": args.num_requests,
                    "concurrency": concurrency_cap,
                    "request_rate": args.common.request_rate,
                    "warmup_requests": args.common.warmup_requests,
                    "data_log": effective_data_log,
                    "telemetry": args.telemetry.telemetry,
                }),
            },
            Some(stop.clone()),
            Some(args.request_timeout),
        )
        .await?;
    if let Some(session) = telemetry.as_mut() {
        session.set_load(
            args.common
                .request_rate
                .unwrap_or(f64::from(concurrency_cap)),
        );
    }

    // With --ndjson the run clock is the NDJSON epoch, so data-log
    // send_offset_s / scheduled_offset_s equal t_sent_ns / t_sched_ns.
    let start_time = telemetry
        .as_ref()
        .map_or_else(Instant::now, |session| session.run_start());
    let ramp_up_start = start_time;
    let mut current_concurrency;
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
    // ordered summary termination is unchanged. Returns the session,
    // records and counters once all request tasks have sent.
    let consumer_num_requests = args.num_requests;
    let consumer_ramp_up = args.ramp_up_seconds;
    let consumer = tokio::spawn(async move {
        let mut record_rx = record_rx;
        let mut boundary_rx = boundary_rx;
        let mut telemetry = telemetry;
        let mut metrics_started = false;
        let mut records: Vec<metrum_ai_bench::record::RequestRecord> = Vec::new();
        let mut completed: usize = 0;
        let mut errors: usize = 0;
        let mut last_percentage: usize = 0;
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
                                session.record_request(&rec, start_time).await;
                            }
                            let _endpoint_name = rec.endpoint.clone();
                            let phase = rec.phase;
                            if rec.is_success() {
                                let response_time = Duration::from_secs_f64(rec.latency_s);
                                let ttft = rec.ttft_s.map(Duration::from_secs_f64);
                                let _prompt_tokens = rec.prompt_tokens;
                                let completion_tokens = rec.completion_tokens;
                                let total_tokens = rec.total_tokens;
                                let image_count = rec
                                    .modality_metrics
                                    .get("image_count")
                                    .copied()
                                    .unwrap_or(0.0) as usize;
                                let mut image_stats = Vec::with_capacity(image_count);
                                for idx in 0..image_count {
                                    let size = rec
                                        .modality_metrics
                                        .get(&format!("image_{idx}_bytes"))
                                        .copied()
                                        .unwrap_or(0.0) as u64;
                                    let w = rec
                                        .modality_metrics
                                        .get(&format!("image_{idx}_width"))
                                        .copied()
                                        .unwrap_or(0.0) as u32;
                                    let h = rec
                                        .modality_metrics
                                        .get(&format!("image_{idx}_height"))
                                        .copied()
                                        .unwrap_or(0.0) as u32;
                                    image_stats.push((size, (w, h)));
                                }

                                if let Some(ramp_up) = consumer_ramp_up {
                                    if !metrics_started && ramp_up_start.elapsed().as_secs() >= ramp_up {
                                        metrics_started = true;
                                        info!("Ramp-up complete. Starting metrics collection...");
                                    }
                                    if !metrics_started {
                                        records.push(rec);
                                        continue;
                                    }
                                }
                                if phase == metrum_ai_bench::record::Phase::Warmup {
                                    records.push(rec);
                                    continue;
                                }

                                let _tpot = match ttft {
                                    Some(ttft) if completion_tokens > 1 => {
                                        response_time.checked_sub(ttft).and_then(|d| {
                                            if d.is_zero() {
                                                None
                                            } else {
                                                Some(d / (completion_tokens as u32 - 1))
                                            }
                                        })
                                    }
                                    _ => None,
                                };
                                completed += 1;
                                debug!(
                                    "Request completed - RT: {:?}, TTFT: {:?}, Tokens: {}",
                                    response_time, ttft, total_tokens
                                );
                                let percentage = (completed * 100) / (consumer_num_requests as usize);
                                if percentage >= last_percentage + 10 {
                                    info!(
                                        "{}% complete ({}/{} requests)",
                                        percentage, completed, consumer_num_requests
                                    );
                                    last_percentage = (percentage / 10) * 10;
                                }
                                if completed.is_multiple_of(100) {
                                    info!("Completed {} requests...", completed);
                                }
                                records.push(rec);
                            } else {
                                let err_msg = rec
                                    .error
                                    .as_ref()
                                    .map(|e| e.to_string())
                                    .unwrap_or_else(|| "unknown".into());
                                error!("Request failed: {err_msg}");
                                errors += 1;
                                records.push(rec);
                            }
                        }
                        None => record_closed = true,
                    }
                }
            }
        }
        (telemetry, records, completed, errors)
    });

    let mut arrival_rng = rand::rngs::StdRng::seed_from_u64(args.common.seed.wrapping_add(1));
    let slots = metrum_ai_bench::load::schedule(
        arrival_kind,
        u64::from(args.num_requests),
        args.common.request_rate.unwrap_or(0.0),
        &mut arrival_rng,
    );
    let mut warmup_barrier =
        metrum_ai_bench::runner::WarmupBarrier::new(args.common.warmup_requests)
            .with_tracker(Arc::clone(&inflight_tracker));
    let mut measured_boundary_done = false;
    'request_loop: for slot in slots {
        // Measured requests wait for every warmup request (#226).
        let slot = warmup_barrier
            .before_slot(slot, &mut handles, start_time)
            .await;
        if stop.is_stopped() {
            info!("Stop flag set; not issuing further requests");
            break 'request_loop;
        }
        let i = slot.seq as usize;
        if let Some(stop_after) = args.stop_after_seconds {
            if start_time.elapsed().as_secs() >= stop_after {
                info!(
                    "Reached time limit of {} seconds. Stopping new requests...",
                    stop_after
                );
                break 'request_loop;
            }
        }

        // Handle ramp-up if specified
        if let Some(ramp_up) = args.ramp_up_seconds {
            let elapsed = ramp_up_start.elapsed().as_secs_f64();
            if elapsed < ramp_up as f64 {
                current_concurrency =
                    ((elapsed / ramp_up as f64) * (args.concurrency as f64)).ceil() as usize;
                if current_concurrency == 0 {
                    current_concurrency = 1;
                }
                if current_concurrency > (args.concurrency as usize) {
                    current_concurrency = args.concurrency as usize;
                }
                info!(
                    "Ramping up: current concurrency = {} (target = {})",
                    current_concurrency, args.concurrency
                );
            } else {
                current_concurrency = args.concurrency as usize;
            }
        } else {
            current_concurrency = args.concurrency as usize;
        }

        let wait = slot.scheduled_delay.saturating_sub(start_time.elapsed());
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }

        if !measured_boundary_done
            && metrum_ai_bench::record::Phase::for_seq(slot.seq, args.common.warmup_requests)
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
                            error!("telemetry boundary ack dropped by the consumer");
                        }
                        Err(_) => {
                            error!("telemetry boundary did not answer within {wait_ms}ms");
                        }
                    }
                }
                Err(_) => {
                    error!("telemetry boundary request failed: record consumer is gone");
                }
            }
            measured_boundary_done = true;
            // Required boundary failures trip the stop flag inside the
            // session (boundary_sample / note_boundary_timeout): stop before
            // the first measured send (#312).
            if stop.is_stopped() {
                info!("Stop flag set after telemetry boundary; not issuing measured requests");
                break 'request_loop;
            }
        }

        let permit = metrum_ai_bench::concurrency::acquire_with_engagement(
            semaphore.clone(),
            &inflight_tracker,
        )
        .await?;
        let queue_delay = metrum_ai_bench::runner::queue_delay_for_slot(
            arrival_kind,
            start_time.elapsed(),
            slot.scheduled_delay,
        );
        let ((url, api_key, endpoint_name), endpoint_lease) =
            endpoint_selector.select(&resolved_endpoints, args.common.load_balancer);
        let client_loop = client.clone();
        let endpoint_selector = endpoint_selector.clone();
        let selected_record = &records[i % records.len()];
        let mut selected_images = Vec::new();

        // server_side_download: only allow http(s) URLs; do not forward local paths or file://
        if args.server_side_download {
            let refs_to_check: Vec<&str> = if selected_record.1.len() > 1 {
                selected_record.1.iter().map(String::as_str).collect()
            } else if args.num_images_batch > 1 {
                let mut refs = vec![];
                if !selected_record.1.is_empty() {
                    refs.push(selected_record.1[0].as_str());
                }
                for _ in 1..args.num_images_batch {
                    if let Some(rec) = records.get((i + refs.len()) % records.len()) {
                        if !rec.1.is_empty() {
                            refs.push(rec.1[0].as_str());
                        }
                    }
                }
                refs
            } else if !selected_record.1.is_empty() {
                vec![selected_record.1[0].as_str()]
            } else {
                vec![]
            };
            if refs_to_check.iter().any(|r| !is_http_url(r)) {
                error!(
                    "server_side_download requires http(s) URLs; local paths, file:// and data: URLs are not sent (endpoint={})",
                    endpoint_name
                );
                emit_preprocess_failure(
                    &sink,
                    &record_tx,
                    slot.seq,
                    args.common.warmup_requests,
                    &endpoint_name,
                    start_time,
                    &run_id,
                    arrival_kind,
                    slot.scheduled_delay,
                    queue_delay,
                    "server_side_download requires http(s) image URLs".into(),
                );
                drop(permit);
                continue 'request_loop;
            }
        }

        // Build selected_images; on image load failure record error and skip this request
        if selected_record.1.len() > 1 {
            for url in &selected_record.1 {
                if args.server_side_download {
                    selected_images.push(ImageData {
                        base64_data: Arc::from(""),
                        mime_type: String::new(),
                        width: 0,
                        height: 0,
                        size_bytes: 0,
                        url: url.clone(),
                    });
                } else {
                    match image_cache
                        .get_or_load(
                            &client_loop,
                            url,
                            args.max_image_dimension,
                            args.request_timeout,
                            args.reencode_jpeg,
                        )
                        .await
                    {
                        Ok(image_data) => selected_images.push(image_data),
                        Err(e) => {
                            emit_preprocess_failure(
                                &sink,
                                &record_tx,
                                slot.seq,
                                args.common.warmup_requests,
                                &endpoint_name,
                                start_time,
                                &run_id,
                                arrival_kind,
                                slot.scheduled_delay,
                                queue_delay,
                                format!("image load failed: {e}"),
                            );
                            drop(permit);
                            continue 'request_loop;
                        }
                    }
                }
            }
        } else if args.num_images_batch > 1 {
            if !selected_record.1.is_empty() {
                if args.server_side_download {
                    selected_images.push(ImageData {
                        base64_data: Arc::from(""),
                        mime_type: String::new(),
                        width: 0,
                        height: 0,
                        size_bytes: 0,
                        url: selected_record.1[0].clone(),
                    });
                } else {
                    match image_cache
                        .get_or_load(
                            &client_loop,
                            &selected_record.1[0],
                            args.max_image_dimension,
                            args.request_timeout,
                            args.reencode_jpeg,
                        )
                        .await
                    {
                        Ok(image_data) => selected_images.push(image_data),
                        Err(e) => {
                            emit_preprocess_failure(
                                &sink,
                                &record_tx,
                                slot.seq,
                                args.common.warmup_requests,
                                &endpoint_name,
                                start_time,
                                &run_id,
                                arrival_kind,
                                slot.scheduled_delay,
                                queue_delay,
                                format!("image load failed: {e}"),
                            );
                            drop(permit);
                            continue 'request_loop;
                        }
                    }
                }
            }
            for _ in 1..args.num_images_batch {
                let additional_record = &records[(i + selected_images.len()) % records.len()];
                if !additional_record.1.is_empty() {
                    if args.server_side_download {
                        selected_images.push(ImageData {
                            base64_data: Arc::from(""),
                            mime_type: String::new(),
                            width: 0,
                            height: 0,
                            size_bytes: 0,
                            url: additional_record.1[0].clone(),
                        });
                    } else {
                        match image_cache
                            .get_or_load(
                                &client_loop,
                                &additional_record.1[0],
                                args.max_image_dimension,
                                args.request_timeout,
                                args.reencode_jpeg,
                            )
                            .await
                        {
                            Ok(image_data) => selected_images.push(image_data),
                            Err(e) => {
                                emit_preprocess_failure(
                                    &sink,
                                    &record_tx,
                                    slot.seq,
                                    args.common.warmup_requests,
                                    &endpoint_name,
                                    start_time,
                                    &run_id,
                                    arrival_kind,
                                    slot.scheduled_delay,
                                    queue_delay,
                                    format!("image load failed: {e}"),
                                );
                                drop(permit);
                                continue 'request_loop;
                            }
                        }
                    }
                }
            }
        } else if !selected_record.1.is_empty() {
            if args.server_side_download {
                selected_images.push(ImageData {
                    base64_data: Arc::from(""),
                    mime_type: String::new(),
                    width: 0,
                    height: 0,
                    size_bytes: 0,
                    url: selected_record.1[0].clone(),
                });
            } else {
                match image_cache
                    .get_or_load(
                        &client_loop,
                        &selected_record.1[0],
                        args.max_image_dimension,
                        args.request_timeout,
                        args.reencode_jpeg,
                    )
                    .await
                {
                    Ok(image_data) => selected_images.push(image_data),
                    Err(e) => {
                        emit_preprocess_failure(
                            &sink,
                            &record_tx,
                            slot.seq,
                            args.common.warmup_requests,
                            &endpoint_name,
                            start_time,
                            &run_id,
                            arrival_kind,
                            slot.scheduled_delay,
                            queue_delay,
                            format!("image load failed: {e}"),
                        );
                        drop(permit);
                        continue 'request_loop;
                    }
                }
            }
        }

        let request_timeout = args.request_timeout;
        let streaming = args.streaming;
        let infer_ttft = args.infer_ttft_from_first_byte;
        let first_token_fallback = args.ttft_fallback.is_some();
        let strict_reasoning = args.strict_reasoning_truncation || args.common.ci_safety;
        let selected_images: Arc<[ImageData]> = selected_images.into();
        let phase = metrum_ai_bench::record::Phase::for_seq(slot.seq, args.common.warmup_requests);
        let seq = slot.seq;
        let scheduled_delay = slot.scheduled_delay;
        let record_schedule = metrum_ai_bench::runner::should_record_schedule(arrival_kind);
        let sink_task = sink.clone();
        let record_tx = record_tx.clone();
        let run_id_task = run_id.clone();
        let tokenizer_path = args.common.tokenizer.clone();
        let prompt_text: Arc<str> = metrum_ai_bench::args_common::CommonBenchArgs::unique_prompt(
            &selected_record.0,
            i as u64,
            args.common.unique_prompts,
            args.common.seed,
            &run_id,
        )
        .into();
        let run_start = start_time;
        let tracker_task = Arc::clone(&inflight_tracker);
        let body_params = Arc::clone(&body_params);
        let warmup_requests = args.common.warmup_requests;
        let handle = tokio::spawn(async move {
            let request_slot =
                metrum_ai_bench::concurrency::InFlightSlot::new(&tracker_task, permit);
            let in_flight_at_send = request_slot.in_flight();
            // Build and serialize the body (base64 data URLs, JSON) before the
            // send offset, so encoding a large image stays out of latency_s,
            // TTFT and t_sent_ns (#242). Large bodies go to the blocking pool.
            let built = if inline_image_bytes(&selected_images) < INLINE_BODY_BUILD_BYTES {
                body_params.to_bytes(&prompt_text, &selected_images)
            } else {
                let images = Arc::clone(&selected_images);
                let prompt = Arc::clone(&prompt_text);
                tokio::task::spawn_blocking(move || body_params.to_bytes(&prompt, &images))
                    .await
                    .map_err(|e| e.to_string())
                    .and_then(|body| body)
            };
            let send_offset = run_start.elapsed();
            // From the send offset, so send - scheduled == queue_delay_s with
            // the body build on the client side of the send.
            let queue_delay = metrum_ai_bench::runner::queue_delay_for_slot(
                arrival_kind,
                send_offset,
                scheduled_delay,
            );
            let request_body = match built {
                Ok(body) => body,
                Err(e) => {
                    drop(endpoint_lease);
                    drop(request_slot);
                    emit_preprocess_failure(
                        &sink_task,
                        &record_tx,
                        seq,
                        warmup_requests,
                        &endpoint_name,
                        run_start,
                        &run_id_task,
                        arrival_kind,
                        scheduled_delay,
                        queue_delay,
                        format!("request body build failed: {e}"),
                    );
                    return;
                }
            };
            let started_at = Utc::now();
            let send_instant = Instant::now();
            let connect_slot = metrum_ai_bench::connect_timing::ConnectSlot::new();
            let result = metrum_ai_bench::connect_timing::with_connect_slot(
                Arc::clone(&connect_slot),
                make_request(
                    &client_loop,
                    &url,
                    request_body,
                    request_timeout,
                    &api_key,
                    &selected_images,
                    streaming,
                ),
            )
            .await;
            let http_trace = connect_slot.trace();
            // InFlightSlot leaves the gauge before freeing the permit (#189).
            drop(endpoint_lease);
            drop(request_slot);

            let tokenizer = match metrum_ai_bench::tokenizer::LocalTokenizer::from_file(
                tokenizer_path.as_deref(),
            ) {
                Ok(t) => t,
                Err(_) => metrum_ai_bench::tokenizer::LocalTokenizer::from_file(None)
                    .expect("disabled tokenizer"),
            };

            let record = match result {
                Ok((
                    response_time,
                    first_byte,
                    ttft,
                    prompt_tokens,
                    completion_tokens,
                    total_tokens,
                    image_stats,
                    first_reasoning,
                    itl,
                    completion_text,
                    reasoning_tokens,
                    output_error,
                    finish_reason,
                    usage_complete,
                    usage_presence,
                )) => {
                    let completed_at =
                        metrum_ai_bench::runner::completed_at_from_start(started_at, response_time);
                    let tokenized_prompt_tokens = tokenizer.count(&prompt_text).ok().flatten();
                    let tokenized_completion_tokens =
                        tokenizer.count(&completion_text).ok().flatten();
                    let usage_missing = !usage_complete;
                    let resolved = metrum_ai_bench::measurement::resolve_ttft_with_fallback(
                        streaming,
                        ttft.map(|d| d.as_secs_f64()),
                        first_reasoning.map(|d| d.as_secs_f64()),
                        Some(first_byte.as_secs_f64()),
                        infer_ttft,
                        first_token_fallback,
                    );
                    let mut rec = metrum_ai_bench::record::RequestRecord::success(
                        seq,
                        phase,
                        endpoint_name.clone(),
                        started_at,
                        completed_at,
                        response_time,
                        ttft,
                        first_reasoning,
                        itl,
                        prompt_tokens,
                        completion_tokens,
                        total_tokens,
                    )
                    .with_reasoning_tokens(reasoning_tokens)
                    .with_first_byte(first_byte)
                    .with_resolved_ttft(resolved)
                    .with_in_flight(in_flight_at_send)
                    .with_send_offset(send_offset);
                    if record_schedule {
                        rec = rec.with_schedule(scheduled_delay, queue_delay);
                    }
                    rec = rec.with_chat_outcome(output_error, strict_reasoning);
                    rec.finish_reason = finish_reason;
                    rec = rec.with_http_trace(http_trace);
                    rec.tokenized_prompt_tokens = tokenized_prompt_tokens;
                    rec.tokenized_completion_tokens = tokenized_completion_tokens;
                    rec.usage_missing = usage_missing;
                    rec.usage_prompt_tokens_present = Some(usage_presence.0);
                    rec.usage_completion_tokens_present = Some(usage_presence.1);
                    // Payload size is what the server actually received, so it
                    // reflects --max-image-dimension and --reencode-jpeg.
                    rec.modality_metrics
                        .insert("image_count".to_string(), image_stats.len() as f64);
                    rec.modality_metrics.insert(
                        "image_bytes".to_string(),
                        image_stats.iter().map(|(size, _)| *size).sum::<u64>() as f64,
                    );
                    // Carry image dims for console metrics via modality_metrics.
                    for (idx, (size, (w, h))) in image_stats.iter().enumerate() {
                        rec.modality_metrics
                            .insert(format!("image_{idx}_bytes"), *size as f64);
                        rec.modality_metrics
                            .insert(format!("image_{idx}_width"), f64::from(*w));
                        rec.modality_metrics
                            .insert(format!("image_{idx}_height"), f64::from(*h));
                    }
                    rec.with_run_id(run_id_task)
                }
                Err(e) => {
                    // The error Display can embed the full request URL
                    // (reqwest embeds it), so redact reqwest errors before
                    // they reach the error log (#332).
                    let primary = match e.downcast_ref::<reqwest::Error>() {
                        Some(req_err) => metrum_ai_bench::endpoints::redact_reqwest_error(req_err),
                        None => format!("{e}"),
                    };
                    error!("Request failed: {primary}");
                    let mut source_opt = e.source();
                    while let Some(source) = source_opt {
                        error!("Caused by: {}", source);
                        source_opt = source.source();
                    }
                    if let Some(req_err) = e.downcast_ref::<reqwest::Error>() {
                        if let Some(status) = req_err.status() {
                            error!("HTTP Status: {}", status);
                        }
                        if let Some(url) = req_err.url() {
                            error!(
                                "URL: {}",
                                metrum_ai_bench::endpoints::redact_url(url.as_str())
                            );
                        }
                        if req_err.is_timeout() {
                            error!("Timeout occurred during request");
                        }
                        if req_err.is_body() {
                            error!(
                                "Error reading body: {}",
                                metrum_ai_bench::endpoints::redact_reqwest_error(req_err)
                            );
                        }
                    }
                    let latency = send_instant.elapsed();
                    let completed_at =
                        metrum_ai_bench::runner::completed_at_from_start(started_at, latency);
                    let request_error =
                        metrum_ai_bench::error::RequestError::from_error(e.as_ref());
                    if matches!(request_error, metrum_ai_bench::error::RequestError::Connect) {
                        endpoint_selector.note_connect_failure(&endpoint_name);
                    }
                    let mut rec = metrum_ai_bench::record::RequestRecord::failed(
                        seq,
                        phase,
                        endpoint_name.clone(),
                        started_at,
                        completed_at,
                        latency,
                        request_error,
                    )
                    .with_http_trace(http_trace)
                    .with_in_flight(in_flight_at_send)
                    .with_send_offset(send_offset);
                    if let Some(failure) =
                        e.downcast_ref::<metrum_ai_bench::chat_stream::ChatStreamFailure>()
                    {
                        rec.prompt_tokens = failure.usage.prompt_tokens;
                        rec.completion_tokens = failure.usage.completion_tokens;
                        rec.total_tokens = failure.usage.total_tokens;
                        rec = rec.with_reasoning_tokens(failure.usage.reasoning_tokens);
                        rec.usage_missing = !failure.usage.usage_complete;
                        rec.usage_prompt_tokens_present = Some(failure.usage.prompt_tokens_present);
                        rec.usage_completion_tokens_present =
                            Some(failure.usage.completion_tokens_present);
                    } else {
                        rec.usage_prompt_tokens_present = Some(false);
                        rec.usage_completion_tokens_present = Some(false);
                    }
                    if record_schedule {
                        rec = rec.with_schedule(scheduled_delay, queue_delay);
                    }
                    rec.with_run_id(run_id_task)
                }
            };

            if let Err(e) = sink_task.write(&record) {
                warn!("Failed to write request JSONL: {e}");
            }
            let _ = record_tx.send(record);
        });
        handles.push(handle);

        debug!("Launching request {}", i + 1);

        if (i + 1).is_multiple_of(100) {
            info!("Launched {} requests...", i + 1);
        }

        // Add delay between requests during ramp-up to control concurrency
        if let Some(ramp_up) = args.ramp_up_seconds {
            if ramp_up_start.elapsed().as_secs_f64() < ramp_up as f64 {
                let delay = (ramp_up as f64 / current_concurrency as f64) * 1000.0;
                tokio::time::sleep(Duration::from_millis(delay as u64)).await;
            }
        }
    }
    // Both channels must close for the consumer to exit (#312): the record
    // channel closes when every request task has sent; the boundary channel
    // closes here, once issuance is over (no more boundary requests can
    // arrive).
    drop(record_tx);
    drop(boundary_tx);

    info!("All requests launched. Waiting for completion...");

    // Join the record consumer (#310): it returns once every request task
    // has finished sending, with the session, records and counters.
    let (telemetry, records, completed, mut errors) = match consumer.await {
        Ok(outcome) => outcome,
        Err(e) => {
            error!("Record consumer task failed: {e}");
            return Err(anyhow::anyhow!("record consumer task failed: {e}").into());
        }
    };

    errors += warmup_barrier.join_errors();
    for handle in handles {
        if let Err(e) = handle.await {
            error!("Task join error: {e}");
            errors += 1;
        }
    }

    info!(
        "Completed {} out of {} requests ({} errors)",
        completed, args.num_requests, errors
    );
    let (telemetry_info, telemetry_verdict) =
        metrum_ai_bench::telemetry::close_session(telemetry, stop.is_stopped()).await;
    // No measured span means an undefined rate, not elapsed setup/warmup time.
    let window_seconds = metrum_ai_bench::runner::window_seconds_from_records(&records);
    let slos = args.common.parse_slos()?;
    let vlm_system = args
        .common
        .effective_system_prompt("You are a helpful assistant capable of understanding images.");
    let image_detail_str = format!("{}", args.image_detail);
    let mut body_template = build_request_body(
        &args.model,
        args.max_tokens,
        args.temperature,
        "{{prompt}}",
        &[],
        &image_detail_str,
        args.server_side_download,
        args.streaming,
        args.common.ignore_eos,
        args.common.min_tokens,
        args.common.extra_body_json.as_deref(),
        args.common.system_prompt.as_deref(),
    )?;
    if let Some(messages) = body_template["messages"].as_array_mut() {
        if let Some(user) = messages.iter_mut().find(|m| m["role"] == "user") {
            if let Some(content) = user["content"].as_array_mut() {
                content.push(json!({
                    "type": "image_url",
                    "image_url": {
                        "url": "<redacted>",
                        "detail": image_detail_str
                    }
                }));
            }
        }
    }
    let mut shared_summary = metrum_ai_bench::summary::RunSummary::from_records_with_options(
        &records,
        window_seconds,
        stop.is_stopped(),
        &slos,
        args.common.throughput_bin_seconds,
    )
    .with_config(metrum_ai_bench::summary::EffectiveRunConfig {
        run_id: run_id.clone(),
        common: metrum_ai_bench::args_common::EffectiveCommonArgs::from(&args.common)
            .with_scenario(Some(args.scenario.clone())),
        effective_max_concurrency: concurrency_cap,
        effective_max_concurrency_source: Some(
            metrum_ai_bench::runner::effective_max_concurrency_source(
                arrival_kind,
                args.common.max_concurrency.is_some(),
            )
            .to_string(),
        ),
        effective_system_prompt: vlm_system,
        body_template,
        unique_prompt_nonce_template:
            metrum_ai_bench::args_common::CommonBenchArgs::unique_prompt_nonce_template(
                args.common.unique_prompts,
            ),
        modality: {
            let mut map: std::collections::BTreeMap<String, serde_json::Value> = [
                (
                    "reencode_jpeg".into(),
                    serde_json::json!(args.reencode_jpeg),
                ),
                (
                    "image_detail".into(),
                    serde_json::json!(format!("{}", args.image_detail)),
                ),
                (
                    "max_image_dimension".into(),
                    serde_json::json!(args.max_image_dimension),
                ),
                (
                    "server_side_download".into(),
                    serde_json::json!(args.server_side_download),
                ),
            ]
            .into_iter()
            .collect();
            if let Some(fallback) = &args.ttft_fallback {
                map.insert("ttft_fallback".into(), serde_json::json!(fallback));
            }
            if args.allow_missing_ttft {
                map.insert("allow_missing_ttft".into(), serde_json::json!(true));
            }
            map.insert(
                "strict_reasoning_truncation".into(),
                serde_json::json!(args.strict_reasoning_truncation || args.common.ci_safety),
            );
            if args.infer_ttft_from_first_byte {
                map.insert("infer_ttft_from_first_byte".into(), serde_json::json!(true));
            }
            map
        },
    });
    shared_summary.environment = metrum_ai_bench::environment::collect(
        ntp_offset_ms,
        Some(args.model.clone()),
        redact_hostname,
    );
    let price = metrum_ai_bench::summary::resolve_price_per_hour(
        args.common.price_per_hour,
        sut_block.as_ref(),
    );
    let ttft_audit = metrum_ai_bench::measurement::audit_chat_request_records(
        &records,
        args.streaming,
        args.infer_ttft_from_first_byte,
        args.ttft_fallback.is_some(),
        args.allow_missing_ttft,
    );
    shared_summary = shared_summary
        .with_sut(sut_block)
        .with_telemetry(telemetry_info)
        .with_price(price)
        .with_observed_concurrency(Some(inflight_tracker.snapshot()))
        .with_ttft_audit(
            ttft_audit.as_ref().map_or(0, |a| a.approx_count),
            ttft_audit.as_ref().ok().and_then(|a| a.warning.clone()),
        );
    if let Err(e) = sink.write(&shared_summary) {
        warn!("Failed to write summary JSONL: {e}");
    }
    if let Some(export) = args.output.export("vlm", &run_id) {
        export.modality(
            &records,
            &shared_summary,
            args.telemetry.ndjson.as_deref(),
            None,
        )?;
    }
    shared_summary.print_console();
    let truncated = shared_summary.ttft_coverage.reasoning_truncated;
    if truncated > 0 {
        eprintln!("warning: {truncated}/{} measured requests exhausted the token budget on reasoning without an answer", shared_summary.attempted);
    }
    ttft_audit?;
    telemetry_verdict?;
    let measure_errors = records
        .iter()
        .filter(|r| r.phase == metrum_ai_bench::record::Phase::Measure && !r.is_success())
        .count();
    if (args.strict_reasoning_truncation && truncated > 0)
        || (args.common.fail_on_error && measure_errors > 0)
    {
        Err("Test completed with errors".into())
    } else if args.common.fail_on_partial && stop.is_stopped() {
        // Interrupted run rejected by the agent/CI preset (#303). The
        // partial summary and data log were already written; only the exit
        // verdict changes.
        Err("Run was interrupted before completing all planned requests (rejected by --fail-on-partial / --ci-safety)".into())
    } else {
        Ok(())
    }
}
