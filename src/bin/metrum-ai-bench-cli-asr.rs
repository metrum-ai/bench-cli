// Copyright (c) 2026 Metrum AI, Inc.
// SPDX-License-Identifier: Apache-2.0
#![allow(clippy::too_many_arguments)]

use chrono::Utc;
use clap::Parser;
use log::{debug, error, info, warn};
use metrum_ai_bench::asr::{
    download_audio_file, load_audio_samples, load_ground_truth, AudioSample,
};
use metrum_ai_bench::endpoints::resolve_endpoints;
use metrum_ai_bench::unique_id;
use rand::SeedableRng;
use reqwest::Client;
use serde_json::json;
use simplelog::*;
use std::{
    error::Error,
    fs::File,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::Semaphore;

const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Parser, Debug)]
#[command(author, version, about = "A tool for benchmarking audio transcription APIs", long_about = None)]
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
    scenario: Option<String>,

    #[arg(
        long,
        requires = "api_key",
        help = "URL of the audio transcription API endpoint. Required with --api-key. Invalid URLs exit 2 before traffic."
    )]
    url: Option<String>,

    #[arg(long, value_parser = clap::value_parser!(u32).range(1..), help = "Number of requests to send (must be >= 1 when set)")]
    num_requests: Option<u32>,

    #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u32).range(1..), help = "Number of concurrent requests (must be >= 1)")]
    concurrency: u32,

    #[arg(
        long,
        help = "Path or http(s) URL to a JSONL file listing audio samples (id, path or url, optional format/duration)"
    )]
    input: Option<String>,

    #[arg(
        long,
        default_value = "info",
        help = "Log level: error, warn, info, debug, trace"
    )]
    log_level: String,

    #[arg(long, help = "Model identifier (e.g., 'whisper-1')")]
    model: Option<String>,

    #[arg(
        long,
        default_value = "results.jsonl",
        help = "Path to the data log file"
    )]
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

    #[arg(
        long,
        help = "Path to YAML file with endpoints (url, api_key, name?, weight?); mutually exclusive with --url/--api-key"
    )]
    endpoints_file: Option<String>,

    #[arg(long, help = "Stop sending new requests after N seconds")]
    stop_after_seconds: Option<u64>,

    #[arg(
        long,
        help = "Path or http(s) URL to a JSONL file with ground-truth transcripts (id, transcript per line)"
    )]
    ground_truth: Option<String>,

    #[arg(
        long,
        default_value = "verbose-json",
        value_enum,
        help = "Response format: verbose_json, json, text, srt, vtt"
    )]
    response_format: MetrumAiBenchASRResponseFormat,

    #[arg(
        long,
        default_value = "en",
        help = "Language code for transcription (e.g. en, es, fr). Sent in the multipart request to avoid vLLM returning null language in verbose_json responses."
    )]
    language: String,

    #[arg(
        long,
        value_enum,
        default_value_t,
        help = "Text normalization applied to both sides of WER/CER"
    )]
    normalizer: metrum_ai_bench::asr::Normalizer,
}

#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
enum MetrumAiBenchASRResponseFormat {
    VerboseJson,
    Json,
    Text,
    Srt,
    Vtt,
}

impl std::fmt::Display for MetrumAiBenchASRResponseFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MetrumAiBenchASRResponseFormat::VerboseJson => write!(f, "verbose_json"),
            MetrumAiBenchASRResponseFormat::Json => write!(f, "json"),
            MetrumAiBenchASRResponseFormat::Text => write!(f, "text"),
            MetrumAiBenchASRResponseFormat::Srt => write!(f, "srt"),
            MetrumAiBenchASRResponseFormat::Vtt => write!(f, "vtt"),
        }
    }
}

/// Read a sample's audio bytes. Callers do this before taking the request's
/// send offset, so the file read stays outside the request window (#227).
async fn read_audio(audio_sample: &AudioSample) -> Result<Vec<u8>, Box<dyn Error + Send + Sync>> {
    let local_file_path = match &audio_sample.local_file_path {
        Some(path) => path,
        None => return Err("No local file path available for audio sample".into()),
    };
    debug!("Using local file: {}", local_file_path);
    let file_content = tokio::fs::read(local_file_path).await?;
    debug!("File size: {} bytes", file_content.len());
    Ok(file_content)
}

/// Build the multipart form for one sample from its audio bytes. Callers do
/// this before taking the send offset, like the file read (#227, #242). The
/// bytes move into the form without a copy. Returns the form and the audio
/// size in bytes.
fn audio_form(
    audio_sample: &AudioSample,
    file_content: Vec<u8>,
    model: &str,
    response_format: &str,
    language: &str,
) -> Result<(reqwest::multipart::Form, usize), Box<dyn Error + Send + Sync>> {
    let local_file_path = match &audio_sample.local_file_path {
        Some(path) => path,
        None => return Err("No local file path available for audio sample".into()),
    };
    let content_size = file_content.len();
    // Use basename only for multipart filename (do not leak full path); MIME from format
    let basename = Path::new(local_file_path)
        .file_name()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| format!("audio.{}", audio_sample.format));
    let form = metrum_ai_bench::asr::transcription_form(
        model,
        response_format,
        language,
        basename,
        &audio_sample.format,
        bytes::Bytes::from(file_content),
    )?;
    Ok((form, content_size))
}

#[allow(clippy::too_many_arguments)]
async fn make_request(
    client: &Client,
    url: &str,
    model: &str,
    form: reqwest::multipart::Form,
    content_size: usize,
    request_timeout: u64,
    api_key: &str,
    response_format: &str,
) -> Result<
    (Duration, Duration, String, f64, &'static str, usize, usize),
    Box<dyn Error + Send + Sync>,
> {
    debug!(
        "Request URL: {}",
        metrum_ai_bench::endpoints::redact_url(url)
    );
    debug!("Model: {}", model);
    debug!("Response format: {}", response_format);

    // The caller read the file and built the form before the request clock.
    let start_time = Instant::now();

    let response = match metrum_ai_bench::connect_timing::send(
        client
            .post(url)
            .header("Authorization", format!("Bearer {}", api_key))
            .multipart(form)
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
        let error_body = response
            .text()
            .await
            .unwrap_or_else(|_| "No error body".to_string());
        warn!(
            "Request failed with status: {} - Body: {}",
            status, error_body
        );
        return Err(metrum_ai_bench::error::RequestError::from_status(status.as_u16()).into());
    }

    // Get the response text and track bytes received
    let body = metrum_ai_bench::connect_timing::read_body(response).await?;
    let response_text = String::from_utf8_lossy(&body).into_owned();
    let response_size = response_text.len();
    debug!("Response body size: {} bytes", response_size);

    // Parse response based on format; a missing or invalid server
    // inference_time falls back to the client clock.
    let parsed = metrum_ai_bench::asr::parse_transcription(response_format, &response_text)?;
    let transcription = parsed.text;
    let (inference_time, inference_time_source) = match parsed.server_time {
        Some(t) => (t, "server"),
        None => (start_time.elapsed().as_secs_f64(), "client"),
    };

    let total_time = start_time.elapsed();

    Ok((
        total_time,
        first_byte,
        transcription,
        inference_time,
        inference_time_source,
        content_size,
        response_size,
    ))
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error + Send + Sync>> {
    metrum_ai_bench::runner::apply_mcp_file_limit()?;
    let mut args = Args::parse();
    args.output.load_config()?;
    // Agent/CI preset (#303): expand before anything reads the gate flags.
    args.common.apply_ci_safety_preset();

    // Check for version-only flag first
    if args.version_only {
        println!("metrum-ai-bench-cli-asr version {}", VERSION);
        return Ok(());
    }

    metrum_ai_bench::banner::print_banner(VERSION, "metrum-ai-bench-cli-asr", args.common.quiet);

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
        if let Err(msg) = metrum_ai_bench::runner::uncapped_burst_fd_guard(u64::from(
            args.num_requests.unwrap_or(0),
        )) {
            eprintln!("Error: {msg}");
            std::process::exit(2);
        }
    }

    let telemetry_cfg = args.telemetry.resolve_config()?;

    // Required: scenario, num_requests, input, model
    if args.scenario.is_none()
        || args.num_requests.is_none()
        || args.input.is_none()
        || args.model.is_none()
    {
        eprintln!("Error: When not using --version-only, the following arguments are required:");
        eprintln!("  --scenario, --num-requests, --input, --model");
        return Err("Missing required arguments".into());
    }
    metrum_ai_bench::measurement::ensure_warmup_leaves_measurement(
        u64::from(args.common.warmup_requests),
        u64::from(args.num_requests.unwrap()),
    )?;
    // Endpoint source: exactly one of (--url + --api-key) or --endpoints-file
    // Invalid URLs exit 2 (the configuration/usage code clap uses) before
    // traffic (#304 review).
    let resolved_endpoints = match resolve_endpoints(
        args.url.as_deref(),
        args.api_key.as_deref(),
        args.endpoints_file.as_deref(),
    ) {
        Ok(endpoints) => endpoints,
        Err(e) => {
            eprintln!("Error: {}", e);
            metrum_ai_bench::endpoints::exit_2_if_url_validation_error(e.as_ref());
            return Err(e);
        }
    };
    metrum_ai_bench::sut::warn_remote_benchmark_urls(resolved_endpoints.urls());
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
        _ => LevelFilter::Info,
    };

    // Create log directory if it doesn't exist
    if let Some(parent) = Path::new(&args.debug_log).parent() {
        if !parent.exists() {
            std::fs::create_dir_all(parent)?;
        }
    }
    if let Some(parent) = Path::new(&args.error_log).parent() {
        if !parent.exists() {
            std::fs::create_dir_all(parent)?;
        }
    }
    if let Some(parent) = Path::new(&args.data_log).parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
            std::fs::create_dir_all(parent)?;
        }
    }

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

    let num_requests = args.num_requests.unwrap();
    info!(
        "Starting audio transcription benchmark with {} requests at {} concurrency",
        num_requests, args.concurrency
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

    // Load audio samples from input JSONL file
    let mut audio_samples = load_audio_samples(args.input.as_ref().unwrap())?;
    info!(
        "Loaded {} audio samples from '{}'",
        audio_samples.len(),
        args.input.as_ref().unwrap()
    );

    // Download audio files from URLs if needed; per-sample failures are recorded, not fatal
    info!("Preparing audio files...");
    for sample in &mut audio_samples {
        if sample.local_file_path.is_some() {
            let path = sample.local_file_path.as_ref().unwrap();
            if !std::path::Path::new(path).exists() {
                sample.local_file_path = None;
                continue;
            }
            let metadata = std::fs::metadata(path)?;
            info!(
                "Using local audio file for sample {}: {} (size: {} bytes)",
                sample.id,
                path,
                metadata.len()
            );
            continue;
        }
        if let Some(url) = &sample.url {
            match download_audio_file(&client, url, &sample.format).await {
                Ok(local_path) => {
                    sample.local_file_path = Some(local_path);
                    info!("Downloaded audio file for sample {}", sample.id);
                }
                Err(_e) => {
                    sample.local_file_path = None;
                }
            }
        } else {
            sample.local_file_path = None;
        }
    }
    let mut audio_samples: Vec<AudioSample> = audio_samples
        .into_iter()
        .filter(|s| s.local_file_path.is_some())
        .collect();
    if audio_samples.is_empty() {
        return Err(
            "No audio samples available after preparation (all downloads or paths failed)".into(),
        );
    }
    info!("All audio files ready ({} samples)", audio_samples.len());

    // Load ground truth transcriptions if provided
    let ground_truth = if let Some(gt_path) = &args.ground_truth {
        info!("Loading ground truth transcriptions from '{}'", gt_path);
        let gt = load_ground_truth(gt_path)?;
        info!("Loaded {} ground truth transcriptions", gt.len());

        for sample in &mut audio_samples {
            if let Some(transcript) = gt.get(&sample.id) {
                sample.ground_truth = Some(transcript.clone());
            }
        }
        Some(gt)
    } else {
        None
    };

    // Burst (#309): the whole population is issued at once unless
    // --max-concurrency is set (the explicit transport limit).
    let concurrency_cap = match args.common.max_concurrency {
        Some(cap) => cap,
        None if matches!(arrival_kind, metrum_ai_bench::load::ArrivalKind::Burst) => num_requests,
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

    // Total number of requests to send
    let num_requests = args.num_requests.unwrap();
    // Must have at least one audio sample
    if audio_samples.is_empty() {
        return Err("No audio samples to process".into());
    }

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
                    "binary": "metrum-ai-bench-cli-asr",
                    "scenario": args.scenario,
                    "model": args.model,
                    "num_requests": num_requests,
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

    let mut arrival_rng = rand::rngs::StdRng::seed_from_u64(args.common.seed);
    let slots = metrum_ai_bench::load::schedule(
        arrival_kind,
        u64::from(num_requests),
        args.common.request_rate.unwrap_or(0.0),
        &mut arrival_rng,
    );
    let mut warmup_barrier =
        metrum_ai_bench::runner::WarmupBarrier::new(args.common.warmup_requests)
            .with_tracker(Arc::clone(&inflight_tracker));

    // Record consumer (#310): runs concurrently with issuance so tagged
    // request rows are emitted to the NDJSON stream as requests complete,
    // interleaved with live telemetry scrapes on the same writer, instead
    // of only after the issuing loop finishes. Emission order is channel
    // receive order (per-request completion order, not seq order); the
    // ordered summary termination is unchanged. Returns the session,
    // records and counters once all request tasks have sent.
    let consumer_num_requests = num_requests;
    let consumer = tokio::spawn(async move {
        let mut record_rx = record_rx;
        let mut boundary_rx = boundary_rx;
        let mut telemetry = telemetry;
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
                                let inference_time = rec
                                    .modality_metrics
                                    .get("inference_time_s")
                                    .copied()
                                    .unwrap_or(0.0);
                                let _inference_time_duration = Duration::from_secs_f64(inference_time);
                                let word_count = rec
                                    .modality_metrics
                                    .get("word_count")
                                    .copied()
                                    .unwrap_or(0.0) as usize;
                                let char_count = rec
                                    .modality_metrics
                                    .get("char_count")
                                    .copied()
                                    .unwrap_or(0.0) as usize;
                                let _words_per_second = rec
                                    .modality_metrics
                                    .get("words_per_second")
                                    .copied()
                                    .unwrap_or(0.0);
                                let _chars_per_second = rec
                                    .modality_metrics
                                    .get("chars_per_second")
                                    .copied()
                                    .unwrap_or(0.0);
                                let _bytes_sent = rec
                                    .modality_metrics
                                    .get("bytes_sent")
                                    .copied()
                                    .unwrap_or(0.0) as usize;
                                let _bytes_received = rec
                                    .modality_metrics
                                    .get("bytes_received")
                                    .copied()
                                    .unwrap_or(0.0) as usize;
                                let _rtf = rec.modality_metrics.get("rtf").copied();
                                let _audio_duration = rec.modality_metrics.get("audio_duration_s").copied();
                                let _wer = rec.modality_metrics.get("wer").copied();
                                let _cer = rec.modality_metrics.get("cer").copied();

                                if phase == metrum_ai_bench::record::Phase::Warmup {
                                    records.push(rec);
                                    continue;
                                }
                                completed += 1;
                                debug!(
                                    "Request completed - RT: {:?}, Words: {}, Chars: {}",
                                    response_time, word_count, char_count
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
        if let Some(stop_after) = args.stop_after_seconds {
            if start_time.elapsed().as_secs() >= stop_after {
                info!(
                    "Reached time limit of {} seconds. Stopping new requests...",
                    stop_after
                );
                break 'request_loop;
            }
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

        let delay = slot.scheduled_delay.saturating_sub(start_time.elapsed());
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        let permit = metrum_ai_bench::concurrency::acquire_with_engagement(
            semaphore.clone(),
            &inflight_tracker,
        )
        .await?;
        let client = client.clone();
        let i = slot.seq as u32;

        // Get the next audio sample (round-robin if fewer samples than requests)
        let sample = audio_samples[(i as usize) % audio_samples.len()].clone();

        let ((url, api_key, endpoint_name), endpoint_lease) =
            endpoint_selector.select(&resolved_endpoints, args.common.load_balancer);
        let endpoint_selector = endpoint_selector.clone();
        let model = args.model.as_ref().unwrap().clone();
        let request_timeout = args.request_timeout;
        let response_format_str = format!("{}", args.response_format);
        let language_str = args.language.clone();
        let ground_truth_sample = if let Some(gt) = &sample.ground_truth {
            Some(gt.clone())
        } else {
            ground_truth
                .as_ref()
                .and_then(|gt| gt.get(&sample.id).cloned())
        };

        let sample_duration = sample.duration;
        let sample_id = sample.id.clone();
        let phase = metrum_ai_bench::record::Phase::for_seq(slot.seq, args.common.warmup_requests);
        let scheduled_delay = slot.scheduled_delay;
        let record_schedule = metrum_ai_bench::runner::should_record_schedule(arrival_kind);
        let normalizer = args.normalizer;
        let sink_task = sink.clone();
        let record_tx = record_tx.clone();
        let run_id_task = run_id.clone();
        let run_start = start_time;
        let tracker_task = Arc::clone(&inflight_tracker);

        let handle = tokio::spawn(async move {
            let request_slot =
                metrum_ai_bench::concurrency::InFlightSlot::new(&tracker_task, permit);
            let in_flight_at_send = request_slot.in_flight();
            // Read the audio before the send offset so t_sent_ns, latency_s
            // and the telemetry join exclude the file read (#227).
            // The multipart form is built here too, so its assembly is not
            // timed either (#242).
            let audio = read_audio(&sample).await.and_then(|content| {
                audio_form(
                    &sample,
                    content,
                    &model,
                    &response_format_str,
                    &language_str,
                )
            });
            let send_offset = run_start.elapsed();
            // From the send offset, so send - scheduled == queue_delay_s
            // with the file read on the client side of the send.
            let queue_delay = metrum_ai_bench::runner::queue_delay_for_slot(
                arrival_kind,
                send_offset,
                scheduled_delay,
            );
            let started_at = Utc::now();
            let send_instant = Instant::now();
            let connect_slot = metrum_ai_bench::connect_timing::ConnectSlot::new();
            let result = match audio {
                Ok((form, content_size)) => {
                    metrum_ai_bench::connect_timing::with_connect_slot(
                        Arc::clone(&connect_slot),
                        make_request(
                            &client,
                            &url,
                            &model,
                            form,
                            content_size,
                            request_timeout,
                            &api_key,
                            &response_format_str,
                        ),
                    )
                    .await
                }
                Err(err) => Err(err),
            };
            let http_trace = connect_slot.trace();
            // InFlightSlot leaves the gauge before freeing the permit (#189).
            drop(endpoint_lease);
            drop(request_slot);

            let record = match result {
                Ok((
                    response_time,
                    first_byte,
                    transcription,
                    inference_time,
                    inference_time_source,
                    bytes_sent,
                    bytes_received,
                )) => {
                    let completed_at =
                        metrum_ai_bench::runner::completed_at_from_start(started_at, response_time);
                    let word_count = transcription.split_whitespace().count();
                    let char_count = transcription.chars().count();
                    let words_per_second = if inference_time > 0.0 {
                        word_count as f64 / inference_time
                    } else {
                        0.0
                    };
                    let chars_per_second = if inference_time > 0.0 {
                        char_count as f64 / inference_time
                    } else {
                        0.0
                    };
                    let (rtf, audio_duration) = sample_duration
                        .filter(|duration| *duration > 0.0)
                        .map(|duration| (inference_time / duration, duration))
                        .unzip();
                    let rtfx = sample_duration
                        .and_then(|d| metrum_ai_bench::asr::rtfx(d, response_time.as_secs_f64()));
                    let (wer, cer) = ground_truth_sample
                        .as_ref()
                        .map(|gt| {
                            metrum_ai_bench::asr::transcript_error_rates(
                                gt,
                                &transcription,
                                normalizer,
                            )
                        })
                        .unzip();
                    let mut rec = metrum_ai_bench::record::RequestRecord::success(
                        slot.seq,
                        phase,
                        endpoint_name.clone(),
                        started_at,
                        completed_at,
                        response_time,
                        None,
                        None,
                        Vec::new(),
                        0,
                        0,
                        0,
                    )
                    .with_first_byte(first_byte)
                    .with_http_trace(http_trace)
                    .with_in_flight(in_flight_at_send)
                    .with_send_offset(send_offset);
                    if record_schedule {
                        rec = rec.with_schedule(scheduled_delay, queue_delay);
                    }
                    if let Some(value) = rtfx {
                        rec.modality_metrics.insert("rtfx_client".into(), value);
                    }
                    if let Some(value) = wer {
                        rec.modality_metrics.insert("wer".into(), value);
                    }
                    if let Some(value) = cer {
                        rec.modality_metrics.insert("cer".into(), value);
                    }
                    if let Some(value) = rtf {
                        rec.modality_metrics.insert("rtf".into(), value);
                    }
                    if let Some(value) = audio_duration {
                        rec.modality_metrics
                            .insert("audio_duration_s".into(), value);
                    }
                    rec.modality_metrics
                        .insert("inference_time_s".into(), inference_time);
                    rec.modality_metrics
                        .insert("word_count".into(), word_count as f64);
                    rec.modality_metrics
                        .insert("char_count".into(), char_count as f64);
                    rec.modality_metrics
                        .insert("words_per_second".into(), words_per_second);
                    rec.modality_metrics
                        .insert("chars_per_second".into(), chars_per_second);
                    rec.modality_metrics
                        .insert("bytes_sent".into(), bytes_sent as f64);
                    rec.modality_metrics
                        .insert("bytes_received".into(), bytes_received as f64);
                    rec.modality_metrics.insert(
                        format!("inference_seconds_{inference_time_source}"),
                        inference_time,
                    );
                    if let Some(audio_duration) = sample_duration {
                        debug!(
                            "RTF for sample {}: {:.2} (duration: {:.2}s, inference: {:.2}s)",
                            sample_id,
                            inference_time / audio_duration,
                            audio_duration,
                            inference_time
                        );
                    }
                    if ground_truth_sample.is_some() {
                        debug!(
                            "Accuracy for sample {}: WER={:.2}%, CER={:.2}%",
                            sample_id,
                            wer.unwrap_or(0.0) * 100.0,
                            cer.unwrap_or(0.0) * 100.0
                        );
                    }
                    rec.with_run_id(run_id_task)
                }
                Err(e) => {
                    error!("Request failed for sample {}: {}", sample_id, e);
                    if let Some(source) = std::error::Error::source(&*e) {
                        error!("Caused by: {}", source);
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
                        slot.seq,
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
        completed, num_requests, errors
    );
    let (telemetry_info, telemetry_verdict) =
        metrum_ai_bench::telemetry::close_session(telemetry, stop.is_stopped()).await;
    // No measured span means an undefined rate, not elapsed setup/warmup time.
    let window_seconds = metrum_ai_bench::runner::window_seconds_from_records(&records);
    let slos = args.common.parse_slos()?;
    let body_template = json!({
        "multipart_fields": ["file", "model", "response_format", "language", "timestamp_granularities[]"],
        "model": args.model,
        "response_format": format!("{}", args.response_format),
        "language": args.language,
        "timestamp_granularities": ["word"],
        "file": "<redacted audio bytes>"
    });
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
            .with_scenario(args.scenario.clone()),
        effective_max_concurrency: concurrency_cap,
        effective_max_concurrency_source: Some(
            metrum_ai_bench::runner::effective_max_concurrency_source(
                arrival_kind,
                args.common.max_concurrency.is_some(),
            )
            .to_string(),
        ),
        effective_system_prompt: None,
        body_template,
        unique_prompt_nonce_template: None,
        modality: [
            (
                "normalizer".into(),
                serde_json::json!(format!("{}", args.normalizer)),
            ),
            (
                "response_format".into(),
                serde_json::json!(format!("{}", args.response_format)),
            ),
            ("language".into(), serde_json::json!(args.language)),
        ]
        .into_iter()
        .collect(),
    });
    shared_summary.environment =
        metrum_ai_bench::environment::collect(ntp_offset_ms, args.model.clone(), redact_hostname);
    let price = metrum_ai_bench::summary::resolve_price_per_hour(
        args.common.price_per_hour,
        sut_block.as_ref(),
    );
    shared_summary = shared_summary
        .with_sut(sut_block)
        .with_telemetry(telemetry_info)
        .with_price(price)
        .with_observed_concurrency(Some(inflight_tracker.snapshot()));
    if let Err(e) = sink.write(&shared_summary) {
        warn!("Failed to write summary JSONL: {e}");
    }
    if let Some(export) = args.output.export("asr", &run_id) {
        export.modality(
            &records,
            &shared_summary,
            args.telemetry.ndjson.as_deref(),
            None,
        )?;
    }
    shared_summary.print_console();
    telemetry_verdict?;

    // Clean up temporary files
    info!("Cleaning up temporary audio files...");
    if let Err(e) = cleanup_temp_files() {
        warn!("Failed to clean up temporary files: {}", e);
    }

    // Function to clean up temporary files
    fn cleanup_temp_files() -> Result<(), Box<dyn Error + Send + Sync>> {
        // Note: We're not removing the "audio" directory anymore since it's now part of the test fixtures
        // If needed, we can clear specific files but keep the directory

        // For now, we'll just log that we're keeping the files for debugging
        info!("Audio files kept in the audio directory for future testing");
        Ok(())
    }

    let measure_errors = records
        .iter()
        .filter(|r| r.phase == metrum_ai_bench::record::Phase::Measure && !r.is_success())
        .count();
    if args.common.fail_on_error && measure_errors > 0 {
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
