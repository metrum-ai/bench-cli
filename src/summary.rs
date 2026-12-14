// Copyright (c) 2026 Metrum AI, Inc.
// SPDX-License-Identifier: Apache-2.0

pub mod analytics;
pub mod efficiency;

use crate::args_common::EffectiveCommonArgs;
use crate::concurrency::ObservedConcurrency;
use crate::isl_osl::IslOslValidation;
use crate::record::{Phase, RequestRecord, SCHEMA_VERSION_SUMMARY};
use crate::stats::{bootstrap_mean_ci, ConfidenceInterval, DistSummary};
use crate::sut::Sut;
use crate::time_weighted::{RequestSpan, TimeWeightedMetrics};
use serde::Serialize;
use std::collections::BTreeMap;

/// Effective workload configuration stamped onto `summary.v3`.
#[derive(Debug, Clone, Serialize)]
pub struct EffectiveRunConfig {
    pub run_id: String,
    pub common: EffectiveCommonArgs,
    /// Cap actually used for outstanding requests (`max_concurrency` or
    /// closed-loop `--concurrency` when the former is unset) (F-09).
    pub effective_max_concurrency: u32,
    /// Where the cap came from (#309 review): "max-concurrency" (explicit),
    /// "uncapped-burst" (whole population in flight), or "concurrency"
    /// (the closed-loop --concurrency flag). Optional and additive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_max_concurrency_source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effective_system_prompt: Option<String>,
    pub body_template: serde_json::Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unique_prompt_nonce_template: Option<String>,
    /// Modality-specific fields (e.g. ASR `normalizer`, VLM `reencode_jpeg`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub modality: BTreeMap<String, serde_json::Value>,
}

/// Coverage over measured requests; source counts partition the population.
#[derive(Debug, Clone, Default, Serialize)]
pub struct TtftCoverage {
    pub measured: usize,
    pub visible: usize,
    pub reasoning_only: usize,
    pub reasoning_truncated: usize,
    pub no_token: usize,
    pub missing_visible: usize,
    pub stream: usize,
    pub first_token_fallback: usize,
    pub first_byte_approx: usize,
    pub unresolved: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct RunSummary {
    pub schema_version: &'static str,
    pub attempted: usize,
    pub successes: usize,
    pub errors: usize,
    pub error_rate: f64,
    pub errors_by_type: BTreeMap<String, usize>,
    pub ttft_coverage: TtftCoverage,
    /// Server-reported token totals on measured completed streams, including no-answer failures.
    pub observed_reasoning_tokens: DistSummary,
    pub observed_reasoning_tokens_total: Option<u64>,
    pub observed_visible_completion_tokens: DistSummary,
    pub observed_visible_completion_tokens_total: Option<u64>,
    pub fallback_ttft_s: DistSummary,
    pub window_seconds: f64,
    pub requests_per_second: Option<f64>,
    pub usage_missing_count: usize,
    pub completion_tokens_per_second: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completion_tokens_source: Option<&'static str>,
    /// Sum of prompt tokens over measured successes (server `usage`, tokenizer
    /// fills `usage_missing` rows); null when no row reports tokens or a gap is unfilled.
    pub prompt_tokens_total: Option<u64>,
    /// Sum of completion tokens behind `completion_tokens_per_second`; null when that is null.
    pub completion_tokens_total: Option<u64>,
    /// `prompt_tokens_total / window_seconds`; null when the total is null.
    pub input_tokens_per_second: Option<f64>,
    /// `(prompt_tokens_total + completion_tokens_total) / window_seconds`; null unless both totals exist.
    pub total_tokens_per_second: Option<f64>,
    pub latency_s: DistSummary,
    pub coordinated_omission_latency_s: DistSummary,
    pub ttft_s: DistSummary,
    pub ttft_visible_answer_s: DistSummary,
    pub answered_requests: usize,
    pub answered_requests_per_second: Option<f64>,
    /// Legacy v1.7.2 success-only numerator and last-success window.
    pub legacy_success_completion_tokens_per_second: Option<f64>,
    pub non_reasoning_completion_tokens_per_second: Option<f64>,
    pub tpot_s: DistSummary,
    pub itl_s: DistSummary,
    /// TCP/TLS connector duration (`0` = pool hit).
    pub connect_s: DistSummary,
    /// Prefill proxy (`ttft - connect` when connect present, else `ttft`).
    pub prefill_s: DistSummary,
    /// Decode proxy (`e2e - ttft`).
    pub decode_s: DistSummary,
    /// Completion tokens per decode second.
    pub decode_tok_s: DistSummary,
    /// Send to response headers (HTTP time to first byte).
    pub first_byte_s: DistSummary,
    /// Intended arrival to actual send; open-loop successes only (`n = 0` closed loop).
    pub queue_delay_s: DistSummary,
    /// Send to first reasoning chunk; streaming thinking models only.
    pub first_reasoning_s: DistSummary,
    /// First actual visible or reasoning delta, including completed no-answer streams.
    pub ttft_first_any_s: DistSummary,
    /// DNS lookup inside the connector (`0` = no lookup: pool hit or IP literal).
    pub dns_s: DistSummary,
    /// Response headers to last body chunk.
    pub receive_s: DistSummary,
    /// Request body bytes per request (headers excluded).
    pub bytes_sent: DistSummary,
    /// Response body bytes per request after content decoding (headers excluded).
    pub bytes_received: DistSummary,
    /// Response body chunks per request as yielded by the HTTP client.
    pub chunks_received: DistSummary,
    /// Successes that rode a pooled connection; null when no row carries the flag.
    pub connections_reused: Option<usize>,
    /// `connections_reused` over successes carrying the flag; null when none do.
    pub connection_reuse_rate: Option<f64>,
    /// Per-request prefill rate `isl_tokens / min(first_reasoning_s, ttft_s)`; rows with both values
    /// and visible-token TTFT (first-byte approximations excluded).
    pub prefill_tps_per_user: DistSummary,
    /// Per-request `ttft_visible_answer_s + itl_s[0]`; at least two visible chunks.
    pub time_to_second_token_s: DistSummary,
    /// Per-request `completion_tokens / latency_s` (same definition as the `user_tps=` SLO).
    pub user_tps: DistSummary,
    /// Per-request input tokens (server `usage`, tokenizer fills `usage_missing` rows).
    pub isl_tokens: DistSummary,
    /// Provenance of `isl_tokens`: `server_usage`, `tokenizer_fallback`, or `mixed`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub isl_tokens_source: Option<&'static str>,
    /// Per-request output tokens (server `usage`, tokenizer fills `usage_missing` rows).
    pub osl_tokens: DistSummary,
    /// Provenance of `osl_tokens`: `server_usage`, `tokenizer_fallback`, or `mixed`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub osl_tokens_source: Option<&'static str>,
    /// Per-request server-reported reasoning tokens (rows that reported none are skipped).
    pub reasoning_tokens: DistSummary,
    /// Sum of `reasoning_tokens` over measured successes that reported it; null when `n = 0`.
    pub reasoning_tokens_total: Option<u64>,
    /// Per-request `completion_tokens - reasoning_tokens` (reasoning-reporting rows only).
    pub visible_completion_tokens: DistSummary,
    /// Sum of `visible_completion_tokens`; null when `n = 0`.
    pub visible_completion_tokens_total: Option<u64>,
    pub throughput_bins_rps: DistSummary,
    pub goodput: GoodputSummary,
    pub pooled_mixture: bool,
    pub per_endpoint: BTreeMap<String, EndpointSummary>,
    pub environment: serde_json::Value,
    /// Operator-declared system under test. Always present; `null` when absent.
    pub sut: Option<Sut>,
    /// Declared `$ / hour` used for cost (CLI or SUT); null when absent.
    pub price_per_hour: Option<f64>,
    /// Provenance of `price_per_hour`: `"cli"` or `"sut"`.
    pub price_provenance: Option<&'static str>,
    /// `$ / 1M output tokens` from price and measured output tok/s; null when absent.
    pub cost_per_million_output_tokens: Option<f64>,
    /// Client-observed outstanding concurrency vs configured cap.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observed_concurrency: Option<ObservedConcurrency>,
    /// Time-weighted blocks over measured successes (#195): `effective_concurrency`,
    /// `effective_prefill_concurrency`, `effective_decode_concurrency`,
    /// `tokens_in_flight`, `effective_prefill_throughput`, `effective_decode_throughput`.
    #[serde(flatten)]
    pub time_weighted: TimeWeightedMetrics,
    /// Runtime ISL/OSL vs optional targets; omitted when no targets configured.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub isl_osl: Option<IslOslValidation>,
    /// Count of measured successes whose TTFT came from HTTP time-to-first-byte.
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub ttft_approx_count: usize,
    /// Human-readable note when TTFT was approximated or left unmeasured.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ttft_warning: Option<String>,
    /// NDJSON telemetry stamp (`--ndjson`): file path and row counts per
    /// kind. Omitted when the run wrote no NDJSON (#196).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub telemetry: Option<crate::telemetry::TelemetryRunInfo>,
    pub partial: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config: Option<EffectiveRunConfig>,
}

fn is_zero_usize(value: &usize) -> bool {
    *value == 0
}

#[derive(Debug, Clone, Default)]
pub struct SloConfig {
    pub ttft_s: Option<f64>,
    pub tpot_s: Option<f64>,
    pub e2e_s: Option<f64>,
    /// Minimum output tokens/second per in-flight user (higher is better).
    pub user_tps: Option<f64>,
}

impl SloConfig {
    pub fn parse(values: &[String]) -> anyhow::Result<Self> {
        let mut config = Self::default();
        for value in values {
            let (name, raw) = value
                .split_once('=')
                .ok_or_else(|| anyhow::anyhow!("SLO must be METRIC=VALUE: {value}"))?;
            match name {
                "ttft" => config.ttft_s = Some(parse_duration_seconds(raw)?),
                "tpot" => config.tpot_s = Some(parse_duration_seconds(raw)?),
                "e2e" | "latency" => config.e2e_s = Some(parse_duration_seconds(raw)?),
                "user_tps" => {
                    let rate: f64 = raw
                        .trim()
                        .parse()
                        .map_err(|e| anyhow::anyhow!("user_tps rate must be a number: {e}"))?;
                    if !rate.is_finite() || rate < 0.0 {
                        anyhow::bail!("user_tps must be finite and non-negative");
                    }
                    config.user_tps = Some(rate);
                }
                _ => anyhow::bail!("unknown SLO metric '{name}'"),
            }
        }
        Ok(config)
    }
}

/// `$ / 1M output tokens` = `price_per_hour / (tok_per_s * 3600) * 1e6`.
///
/// Returns `None` when token throughput is missing, zero, or non-finite.
pub fn cost_per_million_output_tokens(price_per_hour: f64, toks_per_sec: f64) -> Option<f64> {
    if !price_per_hour.is_finite() || price_per_hour < 0.0 {
        return None;
    }
    if !toks_per_sec.is_finite() || toks_per_sec <= 0.0 {
        return None;
    }
    Some(price_per_hour / (toks_per_sec * 3600.0) * 1_000_000.0)
}

/// Resolve declared hourly price: CLI `--price-per-hour` wins over `sut.cost`.
pub fn resolve_price_per_hour(
    cli_price_per_hour: Option<f64>,
    sut: Option<&Sut>,
) -> Option<(f64, &'static str)> {
    if let Some(price) = cli_price_per_hour {
        return Some((price, "cli"));
    }
    sut.and_then(|s| s.cost.as_ref())
        .and_then(|c| c.price_per_hour)
        .map(|price| (price, "sut"))
}

fn parse_duration_seconds(raw: &str) -> anyhow::Result<f64> {
    let (number, scale) = if let Some(v) = raw.strip_suffix("ms") {
        (v, 0.001)
    } else if let Some(v) = raw.strip_suffix('s') {
        (v, 1.0)
    } else {
        (raw, 1.0)
    };
    let value: f64 = number.parse()?;
    if !value.is_finite() || value < 0.0 {
        anyhow::bail!("SLO duration must be finite and non-negative");
    }
    Ok(value * scale)
}

#[derive(Debug, Clone, Serialize)]
pub struct GoodputSummary {
    pub count: usize,
    pub requests_per_second: Option<f64>,
    pub fraction_of_attempted: f64,
    pub thresholds_s: BTreeMap<String, f64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct EndpointSummary {
    pub attempted: usize,
    pub successes: usize,
    pub errors: usize,
    pub latency_s: DistSummary,
    pub ttft_s: DistSummary,
    pub tpot_s: DistSummary,
    pub itl_s: DistSummary,
    pub first_byte_s: DistSummary,
    pub queue_delay_s: DistSummary,
    pub first_reasoning_s: DistSummary,
    pub isl_tokens: DistSummary,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub isl_tokens_source: Option<&'static str>,
    pub osl_tokens: DistSummary,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub osl_tokens_source: Option<&'static str>,
    pub reasoning_tokens: DistSummary,
    pub visible_completion_tokens: DistSummary,
}

/// HTTP phase trace aggregates over measured successes (#194). Rows from a
/// path without the trace contribute no sample, so absent means `n = 0`.
struct HttpTraceDists {
    dns_s: DistSummary,
    receive_s: DistSummary,
    bytes_sent: DistSummary,
    bytes_received: DistSummary,
    chunks_received: DistSummary,
    connections_reused: Option<usize>,
    connection_reuse_rate: Option<f64>,
}

impl HttpTraceDists {
    fn from_successes(successes: &[&RequestRecord]) -> Self {
        let dist = |pick: fn(&RequestRecord) -> Option<f64>| {
            DistSummary::from_values(&successes.iter().filter_map(|r| pick(r)).collect::<Vec<_>>())
        };
        let flags: Vec<bool> = successes
            .iter()
            .filter_map(|r| r.connection_reused)
            .collect();
        let reused = flags.iter().filter(|&&reused| reused).count();
        Self {
            dns_s: dist(|r| r.dns_s),
            receive_s: dist(|r| r.receive_s),
            bytes_sent: dist(|r| r.bytes_sent.map(|b| b as f64)),
            bytes_received: dist(|r| r.bytes_received.map(|b| b as f64)),
            chunks_received: dist(|r| r.chunks_received.map(|c| c as f64)),
            connections_reused: (!flags.is_empty()).then_some(reused),
            connection_reuse_rate: (!flags.is_empty()).then(|| reused as f64 / flags.len() as f64),
        }
    }
}

/// Distributions over fields already recorded per request (#191).
struct RecordedFieldDists {
    first_byte_s: DistSummary,
    queue_delay_s: DistSummary,
    first_reasoning_s: DistSummary,
    prefill_tps_per_user: DistSummary,
    time_to_second_token_s: DistSummary,
    user_tps: DistSummary,
    isl_tokens: DistSummary,
    isl_tokens_source: Option<&'static str>,
    osl_tokens: DistSummary,
    osl_tokens_source: Option<&'static str>,
    reasoning_tokens: DistSummary,
    reasoning_tokens_total: Option<u64>,
    visible_completion_tokens: DistSummary,
    visible_completion_tokens_total: Option<u64>,
}

impl RecordedFieldDists {
    /// Build from successful records. Never fabricates a value: absent
    /// timings, closed-loop queue delay, and rows with no token accounting
    /// (ASR, imagegen) contribute no sample.
    fn from_successes(successes: &[&RequestRecord]) -> Self {
        let first_byte: Vec<f64> = successes.iter().filter_map(|r| r.first_byte_s).collect();
        // Queue delay is only measured when a request had an intended arrival.
        let queue_delay: Vec<f64> = successes
            .iter()
            .filter(|r| r.scheduled_offset_s.is_some())
            .map(|r| r.queue_delay_s)
            .collect();
        let first_reasoning: Vec<f64> = successes
            .iter()
            .filter_map(|r| r.first_reasoning_s)
            .collect();
        let prefill_rates: Vec<f64> = successes
            .iter()
            .filter(|r| !ttft_is_first_byte_approx(r.ttft_source))
            .filter_map(|r| {
                match (
                    record_isl_tokens(r),
                    first_generated_token_s(r.ttft_s, r.first_reasoning_s),
                ) {
                    (Some(isl), Some(first)) if isl > 0 && first > 0.0 => Some(isl as f64 / first),
                    _ => None,
                }
            })
            .collect();
        let second_token: Vec<f64> = successes
            .iter()
            .filter_map(|r| {
                let visible = r.ttft_visible_answer_s.or_else(|| {
                    (r.first_reasoning_s.is_none() && !ttft_is_first_byte_approx(r.ttft_source))
                        .then_some(r.ttft_s)
                        .flatten()
                })?;
                Some(visible + r.itl_s.first()?)
            })
            .collect();
        let user_rates: Vec<f64> = successes.iter().filter_map(|r| r.user_tps()).collect();
        let isl = token_samples(successes, |r| (r.prompt_tokens, r.tokenized_prompt_tokens));
        let osl = token_samples(successes, |r| {
            (r.completion_tokens, r.tokenized_completion_tokens)
        });
        // Reasoning counts come only from server usage; no tokenizer fallback.
        let reasoning: Vec<u64> = successes
            .iter()
            .filter_map(|r| r.reasoning_tokens)
            .collect();
        let visible: Vec<u64> = successes
            .iter()
            .filter_map(|r| r.visible_completion_tokens)
            .collect();
        Self {
            first_byte_s: DistSummary::from_values(&first_byte),
            queue_delay_s: DistSummary::from_values(&queue_delay),
            first_reasoning_s: DistSummary::from_values(&first_reasoning),
            prefill_tps_per_user: DistSummary::from_values(&prefill_rates),
            time_to_second_token_s: DistSummary::from_values(&second_token),
            user_tps: DistSummary::from_values(&user_rates),
            isl_tokens: DistSummary::from_values(&isl.values),
            isl_tokens_source: isl.source(),
            osl_tokens: DistSummary::from_values(&osl.values),
            osl_tokens_source: osl.source(),
            reasoning_tokens: DistSummary::from_values(&as_f64(&reasoning)),
            reasoning_tokens_total: total(&reasoning),
            visible_completion_tokens: DistSummary::from_values(&as_f64(&visible)),
            visible_completion_tokens_total: total(&visible),
        }
    }
}

fn as_f64(values: &[u64]) -> Vec<f64> {
    values.iter().map(|&v| v as f64).collect()
}

/// Sum of reported counts; `None` (not `0`) when nothing was reported.
/// Saturates so a bogus server count cannot overflow the total.
pub(crate) fn total(values: &[u64]) -> Option<u64> {
    (!values.is_empty()).then(|| values.iter().fold(0u64, |acc, &v| acc.saturating_add(v)))
}

struct TokenSamples {
    values: Vec<f64>,
    server: usize,
    tokenizer: usize,
}

impl TokenSamples {
    fn source(&self) -> Option<&'static str> {
        match (self.server > 0, self.tokenizer > 0) {
            (true, false) => Some("server_usage"),
            (false, true) => Some("tokenizer_fallback"),
            (true, true) => Some("mixed"),
            (false, false) => None,
        }
    }
}

/// First-byte TTFT can land before prefill ends, which would inflate an
/// ISL / TTFT rate, so prefill rates use visible-token TTFT only.
pub(crate) fn ttft_is_first_byte_approx(source: Option<crate::measurement::TtftSource>) -> bool {
    matches!(
        source,
        Some(crate::measurement::TtftSource::FirstByteApprox)
    )
}

/// Prefill end for `prefill_tps_per_user`: the first generated token of any
/// kind. A thinking model's first reasoning token ends prefill; visible TTFT
/// would fold the whole reasoning phase into the denominator.
pub(crate) fn first_generated_token_s(
    ttft_s: Option<f64>,
    first_reasoning_s: Option<f64>,
) -> Option<f64> {
    let ttft = ttft_s?;
    Some(first_reasoning_s.map_or(ttft, |reasoning| reasoning.min(ttft)))
}

/// Prompt tokens for one row with the same rule as `isl_tokens`: server
/// `usage` wins, the tokenizer fills `usage_missing` rows, and a row with no
/// token accounting at all yields `None`.
fn record_isl_tokens(record: &RequestRecord) -> Option<u64> {
    record_tokens(record, record.prompt_tokens, record.tokenized_prompt_tokens)
}

/// Completion tokens for one row with the same rule as `osl_tokens`.
fn record_osl_tokens(record: &RequestRecord) -> Option<u64> {
    record_tokens(
        record,
        record.completion_tokens,
        record.tokenized_completion_tokens,
    )
}

fn record_tokens(record: &RequestRecord, server: u64, tokenized: Option<u64>) -> Option<u64> {
    if record.usage_missing {
        tokenized
    } else if record.prompt_tokens > 0 || record.completion_tokens > 0 || record.total_tokens > 0 {
        Some(server)
    } else {
        None
    }
}

/// Prefill end for the time-weighted phase split: the first generated token
/// (reasoning or visible), clamped by [`crate::time_weighted::compute`].
/// First-byte TTFT is not a token and gives no split.
pub(crate) fn phase_split_s(
    ttft_s: Option<f64>,
    ttft_source: Option<crate::measurement::TtftSource>,
    first_reasoning_s: Option<f64>,
) -> Option<f64> {
    if ttft_is_first_byte_approx(ttft_source) {
        return None;
    }
    first_generated_token_s(ttft_s, first_reasoning_s)
}

/// Time-weighted blocks over measured successes. The window starts at the
/// first measured send (any outcome), as `runner::window_seconds_from_records`.
fn time_weighted(
    measured: &[&RequestRecord],
    successes: &[&RequestRecord],
    window_seconds: f64,
) -> TimeWeightedMetrics {
    let start = measured
        .iter()
        .map(|r| crate::runner::send_offset_seconds(r))
        .fold(f64::INFINITY, f64::min);
    let spans: Vec<RequestSpan> = successes
        .iter()
        .map(|r| RequestSpan {
            start_s: crate::runner::send_offset_seconds(r),
            latency_s: r.latency_s,
            prefill_end_s: phase_split_s(r.ttft_s, r.ttft_source, r.first_reasoning_s),
            input_tokens: record_isl_tokens(r),
            output_tokens: record_osl_tokens(r),
        })
        .collect();
    crate::time_weighted::compute(&spans, start, window_seconds)
}

/// Per-request token counts. Server `usage` wins; the tokenizer fills only
/// rows flagged `usage_missing`. A row that reports no usage and is not
/// flagged (non-token modalities) is skipped rather than counted as zero.
fn token_samples(
    successes: &[&RequestRecord],
    pick: impl Fn(&RequestRecord) -> (u64, Option<u64>),
) -> TokenSamples {
    let mut samples = TokenSamples {
        values: Vec::new(),
        server: 0,
        tokenizer: 0,
    };
    for record in successes {
        let (server, tokenized) = pick(record);
        if record.usage_missing {
            if let Some(tokens) = tokenized {
                samples.values.push(tokens as f64);
                samples.tokenizer += 1;
            }
        } else if record.prompt_tokens > 0
            || record.completion_tokens > 0
            || record.total_tokens > 0
        {
            samples.values.push(server as f64);
            samples.server += 1;
        }
    }
    samples
}

#[derive(Debug, Clone, Serialize)]
pub struct CrossRunSummary {
    pub runs: usize,
    pub requests_per_second: DistSummary,
    pub requests_per_second_ci95: ConfidenceInterval,
    pub completion_tokens_per_second: DistSummary,
    pub completion_tokens_per_second_ci95: ConfidenceInterval,
}

impl RunSummary {
    /// Summarize measurement-phase records. Warmup/drain excluded from latency
    /// distributions. Error rate uses attempted = successes + errors in the
    /// supplied slice (caller should pass measurement-phase records only, or
    /// all records - attempted is the slice length).
    /// Derive an e2e threshold from the same measured answered cohort. This is
    /// an exploratory cohort-relative threshold, not a prospective service SLO.
    pub fn answered_e2e_median(records: &[RequestRecord]) -> Result<f64, &'static str> {
        if records
            .iter()
            .any(|r| r.phase == Phase::Measure && r.queue_delay_s != 0.0)
        {
            return Err("same-cohort raw e2e requires zero scheduling delay");
        }
        let mut values: Vec<f64> = records
            .iter()
            .filter(|r| {
                r.phase == Phase::Measure && r.is_success() && r.answer_completed == Some(true)
            })
            .map(|r| r.latency_s)
            .collect();
        if values.len() < 2 || values.iter().any(|v| !v.is_finite() || *v <= 0.0) {
            return Err(
                "same-cohort median requires at least two finite positive answered latencies",
            );
        }
        values.sort_by(f64::total_cmp);
        if values.first() == values.last() {
            return Err("same-cohort median requires distinct answered latencies");
        }
        let middle = values.len() / 2;
        Ok(if values.len().is_multiple_of(2) {
            values[middle - 1] / 2.0 + values[middle] / 2.0
        } else {
            values[middle]
        })
    }

    pub fn from_records(records: &[RequestRecord], window_seconds: f64, partial: bool) -> Self {
        Self::from_records_with_options(
            records,
            window_seconds,
            partial,
            &SloConfig::default(),
            10.0,
        )
    }

    pub fn from_records_with_options(
        records: &[RequestRecord],
        window_seconds: f64,
        partial: bool,
        slos: &SloConfig,
        bin_seconds: f64,
    ) -> Self {
        let measured: Vec<&RequestRecord> = records
            .iter()
            .filter(|r| r.phase == Phase::Measure)
            .collect();
        let attempted = measured.len();
        let pool = measured;
        let successes: Vec<&RequestRecord> =
            pool.iter().copied().filter(|r| r.is_success()).collect();
        let errors: Vec<&RequestRecord> =
            pool.iter().copied().filter(|r| !r.is_success()).collect();
        let mut errors_by_type = BTreeMap::new();
        for e in &errors {
            if let Some(err) = &e.error {
                *errors_by_type
                    .entry(err.type_name().to_string())
                    .or_insert(0) += 1;
            }
        }
        let lat: Vec<f64> = successes.iter().map(|r| r.latency_s).collect();
        let corrected_lat: Vec<f64> = successes.iter().map(|r| r.corrected_latency_s()).collect();
        let ttft: Vec<f64> = pool
            .iter()
            .filter(|r| r.is_completed_response())
            .filter_map(|r| r.ttft_s)
            .collect();
        let visible_ttft: Vec<f64> = pool
            .iter()
            .filter_map(|r| r.ttft_visible_answer_s)
            .collect();
        let answered_requests = pool
            .iter()
            .filter(|r| r.answer_completed == Some(true))
            .count();
        let tpot: Vec<f64> = successes.iter().filter_map(|r| r.tpot_s()).collect();
        let itl: Vec<f64> = successes
            .iter()
            .flat_map(|r| r.itl_s.iter().copied())
            .collect();
        let connect: Vec<f64> = successes.iter().filter_map(|r| r.connect_s).collect();
        let prefill: Vec<f64> = successes.iter().filter_map(|r| r.prefill_s).collect();
        let decode: Vec<f64> = successes.iter().filter_map(|r| r.decode_s).collect();
        let decode_tok: Vec<f64> = successes.iter().filter_map(|r| r.decode_tok_s).collect();
        let completion = token_sum_accounting(&pool, |r| (r.completion_tokens, None));
        let prompt = token_sum_accounting(&pool, |r| (r.prompt_tokens, None));
        // v1.7.2 classified reasoning-only truncation as a failure even
        // when this version records it as non-failing by default.
        let legacy_successes: Vec<&RequestRecord> = successes
            .iter()
            .copied()
            .filter(|r| r.outcome.as_deref() != Some("reasoning_truncated"))
            .collect();
        let legacy_completion = token_sum_accounting(&legacy_successes, |r| {
            (r.completion_tokens, r.tokenized_completion_tokens)
        });
        let legacy_window = pool
            .iter()
            .map(|r| crate::runner::send_offset_seconds(r))
            .min_by(f64::total_cmp)
            .and_then(|start| {
                legacy_successes
                    .iter()
                    .map(|r| crate::runner::send_offset_seconds(r) + r.latency_s)
                    .max_by(f64::total_cmp)
                    .map(|end| end - start)
            });
        let legacy_success_completion_tokens_per_second = legacy_window
            .filter(|w| *w > 0.0)
            .and_then(|w| legacy_completion.total().map(|t| t as f64 / w));
        let usage_missing_count = completion.usage_missing_count;
        let completion_tokens_total = completion.total();
        let prompt_tokens_total = prompt.total();
        let valid_window = window_seconds.is_finite() && window_seconds > 0.0;
        // Bins use a harmless internal width only when the public rates are null.
        let window = if valid_window { window_seconds } else { 1.0 };
        let good: Vec<_> = successes
            .iter()
            .filter(|record| record.answer_completed != Some(false) && meets_slos(record, slos))
            .collect();
        let thresholds_s = {
            let mut map: BTreeMap<String, f64> = [
                ("ttft", slos.ttft_s),
                ("tpot", slos.tpot_s),
                ("e2e", slos.e2e_s),
            ]
            .into_iter()
            .filter_map(|(name, value)| value.map(|v| (name.to_string(), v)))
            .collect();
            if let Some(rate) = slos.user_tps {
                map.insert("user_tps".to_string(), rate);
            }
            map
        };
        let per_endpoint = endpoint_summaries(&pool);
        let recorded = RecordedFieldDists::from_successes(&successes);
        let mut coverage = TtftCoverage {
            measured: attempted,
            ..TtftCoverage::default()
        };
        let mut first_reasoning = Vec::new();
        let mut first_any = Vec::new();
        let mut fallback_ttft = Vec::new();
        let mut observed_reasoning = Vec::new();
        let mut observed_visible = Vec::new();
        for r in &pool {
            match r.ttft_source {
                Some(crate::measurement::TtftSource::Stream) => {
                    coverage.stream += 1;
                }
                Some(crate::measurement::TtftSource::FirstTokenFallback) => {
                    coverage.first_token_fallback += 1;
                }
                Some(crate::measurement::TtftSource::FirstByteApprox) => {
                    coverage.first_byte_approx += 1;
                }
                None => {
                    coverage.unresolved += 1;
                }
            }
            if r.ttft_visible_answer_s.is_some() {
                coverage.visible += 1;
            }
            if r.outcome.as_deref() == Some("reasoning_truncated")
                || (r.first_reasoning_s.is_some() && r.ttft_visible_answer_s.is_none())
            {
                coverage.reasoning_only += 1;
            }
            if r.outcome.as_deref() == Some("reasoning_truncated")
                || matches!(
                    r.error,
                    Some(crate::error::RequestError::ReasoningTruncated)
                )
            {
                coverage.reasoning_truncated += 1;
            }
            if matches!(r.error, Some(crate::error::RequestError::NoOutputToken))
                && r.first_reasoning_s.is_none()
            {
                coverage.no_token += 1;
            }
            if let Some(value) = r.first_reasoning_s {
                first_reasoning.push(value);
            }
            let visible = if r.ttft_source == Some(crate::measurement::TtftSource::Stream) {
                r.ttft_s
            } else {
                None
            };
            let observed_any = [r.ttft_first_any_s, visible, r.first_reasoning_s]
                .into_iter()
                .flatten()
                .reduce(f64::min);
            if let Some(value) = observed_any {
                first_any.push(value);
            }
            if !r.is_success()
                && matches!(
                    r.ttft_source,
                    Some(
                        crate::measurement::TtftSource::FirstTokenFallback
                            | crate::measurement::TtftSource::FirstByteApprox
                    )
                )
            {
                if let Some(value) = r.ttft_s {
                    fallback_ttft.push(value);
                }
            }
            if let Some(value) = r.reasoning_tokens {
                observed_reasoning.push(value);
            }
            if let Some(value) = r.visible_completion_tokens {
                observed_visible.push(value);
            }
        }
        coverage.missing_visible = attempted - coverage.visible;
        let http = HttpTraceDists::from_successes(&successes);
        let bins = if valid_window {
            throughput_bins(&successes, open_loop_anchor(&pool), window, bin_seconds)
        } else {
            Vec::new()
        };
        let time_weighted = time_weighted(&pool, &successes, window_seconds);
        let completion_tokens_per_second = completion_tokens_total
            .filter(|_| valid_window)
            .map(|t| t as f64 / window);
        let non_reasoning_completion_tokens_per_second = if valid_window
            && !pool.is_empty()
            && pool
                .iter()
                .all(|r| !r.usage_missing && r.visible_completion_tokens.is_some())
        {
            Some(
                pool.iter()
                    .filter_map(|r| r.visible_completion_tokens)
                    .sum::<u64>() as f64
                    / window,
            )
        } else {
            None
        };
        let input_tokens_per_second = prompt_tokens_total
            .filter(|_| valid_window)
            .map(|t| t as f64 / window);
        let total_tokens_per_second = match (prompt_tokens_total, completion_tokens_total) {
            (Some(p), Some(c)) if valid_window => Some(p.saturating_add(c) as f64 / window),
            _ => None,
        };
        Self {
            schema_version: SCHEMA_VERSION_SUMMARY,
            attempted,
            successes: successes.len(),
            errors: errors.len(),
            error_rate: if attempted == 0 {
                0.0
            } else {
                errors.len() as f64 / attempted as f64
            },
            errors_by_type,
            ttft_coverage: coverage,
            observed_reasoning_tokens: DistSummary::from_values(&as_f64(&observed_reasoning)),
            observed_reasoning_tokens_total: total(&observed_reasoning),
            observed_visible_completion_tokens: DistSummary::from_values(&as_f64(
                &observed_visible,
            )),
            observed_visible_completion_tokens_total: total(&observed_visible),
            fallback_ttft_s: DistSummary::from_values(&fallback_ttft),
            window_seconds,
            requests_per_second: valid_window
                .then(|| pool.iter().filter(|r| r.is_completed_response()).count() as f64 / window),
            usage_missing_count,
            completion_tokens_per_second,
            completion_tokens_source: completion.source,
            prompt_tokens_total,
            completion_tokens_total,
            input_tokens_per_second,
            total_tokens_per_second,
            latency_s: DistSummary::from_values(&lat),
            coordinated_omission_latency_s: DistSummary::from_values(&corrected_lat),
            ttft_s: DistSummary::from_values(&ttft),
            ttft_visible_answer_s: DistSummary::from_values(&visible_ttft),
            answered_requests,
            answered_requests_per_second: valid_window.then_some(answered_requests as f64 / window),
            legacy_success_completion_tokens_per_second,
            non_reasoning_completion_tokens_per_second,
            tpot_s: DistSummary::from_values(&tpot),
            itl_s: DistSummary::from_values(&itl),
            connect_s: DistSummary::from_values(&connect),
            prefill_s: DistSummary::from_values(&prefill),
            decode_s: DistSummary::from_values(&decode),
            decode_tok_s: DistSummary::from_values(&decode_tok),
            first_byte_s: recorded.first_byte_s,
            queue_delay_s: recorded.queue_delay_s,
            first_reasoning_s: DistSummary::from_values(&first_reasoning),
            ttft_first_any_s: DistSummary::from_values(&first_any),
            dns_s: http.dns_s,
            receive_s: http.receive_s,
            bytes_sent: http.bytes_sent,
            bytes_received: http.bytes_received,
            chunks_received: http.chunks_received,
            connections_reused: http.connections_reused,
            connection_reuse_rate: http.connection_reuse_rate,
            prefill_tps_per_user: recorded.prefill_tps_per_user,
            time_to_second_token_s: recorded.time_to_second_token_s,
            user_tps: recorded.user_tps,
            isl_tokens: recorded.isl_tokens,
            isl_tokens_source: recorded.isl_tokens_source,
            osl_tokens: recorded.osl_tokens,
            osl_tokens_source: recorded.osl_tokens_source,
            reasoning_tokens: recorded.reasoning_tokens,
            reasoning_tokens_total: recorded.reasoning_tokens_total,
            visible_completion_tokens: recorded.visible_completion_tokens,
            visible_completion_tokens_total: recorded.visible_completion_tokens_total,
            throughput_bins_rps: DistSummary::from_values(&bins),
            goodput: GoodputSummary {
                count: good.len(),
                requests_per_second: valid_window.then_some(good.len() as f64 / window),
                fraction_of_attempted: if attempted == 0 {
                    0.0
                } else {
                    good.len() as f64 / attempted as f64
                },
                thresholds_s,
            },
            pooled_mixture: per_endpoint.len() > 1,
            per_endpoint,
            environment: crate::environment::collect(None, None, false),
            sut: None,
            price_per_hour: None,
            price_provenance: None,
            cost_per_million_output_tokens: None,
            observed_concurrency: None,
            time_weighted,
            isl_osl: None,
            ttft_approx_count: 0,
            ttft_warning: None,
            telemetry: None,
            partial,
            config: None,
        }
    }

    /// Stamp effective run configuration after summary construction.
    pub fn with_config(mut self, config: EffectiveRunConfig) -> Self {
        self.config = Some(config);
        self
    }

    /// Embed an operator-declared SUT block (`None` serializes as JSON `null`).
    pub fn with_sut(mut self, sut: Option<Sut>) -> Self {
        self.sut = sut;
        self
    }

    /// Attach the NDJSON telemetry stamp written by `--ndjson`.
    pub fn with_telemetry(mut self, telemetry: Option<crate::telemetry::TelemetryRunInfo>) -> Self {
        self.telemetry = telemetry;
        self
    }

    /// Attach client-observed concurrency snapshot.
    pub fn with_observed_concurrency(mut self, observed: Option<ObservedConcurrency>) -> Self {
        self.observed_concurrency = observed;
        self
    }

    /// Attach runtime ISL/OSL validation block.
    pub fn with_isl_osl(mut self, isl_osl: Option<IslOslValidation>) -> Self {
        self.isl_osl = isl_osl;
        self
    }

    /// Stamp TTFT approximation count and optional warning text.
    pub fn with_ttft_audit(mut self, approx_count: usize, warning: Option<String>) -> Self {
        self.ttft_approx_count = approx_count;
        self.ttft_warning = warning;
        self
    }

    /// Apply declared hourly price and derive `cost_per_million_output_tokens`.
    pub fn with_price(mut self, price: Option<(f64, &'static str)>) -> Self {
        match price {
            Some((price_per_hour, provenance)) => {
                self.price_per_hour = Some(price_per_hour);
                self.price_provenance = Some(provenance);
                self.cost_per_million_output_tokens = self
                    .completion_tokens_per_second
                    .and_then(|rate| cost_per_million_output_tokens(price_per_hour, rate));
            }
            None => {
                self.price_per_hour = None;
                self.price_provenance = None;
                self.cost_per_million_output_tokens = None;
            }
        }
        self
    }

    /// Print human-readable stats from this summary (Hyndman–Fan type 7).
    pub fn print_console(&self) {
        print_run_summary(self);
    }
}

fn fmt_opt(value: Option<f64>, precision: usize) -> String {
    match value {
        Some(v) => format!("{v:.precision$}"),
        None => "n/a".into(),
    }
}

fn print_dist(label: &str, dist: &DistSummary) {
    print_dist_unit(label, dist, "s");
}

fn print_dist_unit(label: &str, dist: &DistSummary, unit: &str) {
    if dist.n == 0 {
        println!("  {label}: n=0");
        return;
    }
    let mut flags = Vec::new();
    if dist.p90_unreliable {
        flags.push("p90*");
    }
    if dist.p95_unreliable {
        flags.push("p95*");
    }
    if dist.p99_unreliable {
        flags.push("p99*");
    }
    let flag = if flags.is_empty() {
        String::new()
    } else {
        format!(" [{}]", flags.join(","))
    };
    println!(
        "  {label}: n={} avg={}{unit} p50={}{unit} p90={}{unit} p95={}{unit} p99={}{unit}{flag}",
        dist.n,
        fmt_opt(dist.avg, 3),
        fmt_opt(dist.p50, 3),
        fmt_opt(dist.p90, 3),
        fmt_opt(dist.p95, 3),
        fmt_opt(dist.p99, 3),
    );
}

fn print_time_weighted(label: &str, stat: &crate::time_weighted::TimeWeightedStat) {
    if stat.n == 0 {
        return;
    }
    println!(
        "  {label}: n={} avg={} active_avg={} max={} active={}s",
        stat.n,
        fmt_opt(stat.avg, 3),
        fmt_opt(stat.active_avg, 3),
        fmt_opt(stat.max, 3),
        fmt_opt(stat.active_s, 3),
    );
}

/// Render a [`RunSummary`] to stdout using DistSummary percentiles only.
pub fn print_run_summary(summary: &RunSummary) {
    println!("\n=== Run summary ({}) ===", summary.schema_version);
    if summary.partial {
        println!("  (partial - interrupted)");
    }
    println!(
        "  Attempted: {}  Successes: {}  Errors: {}  Error rate: {:.3}",
        summary.attempted, summary.successes, summary.errors, summary.error_rate
    );
    if !summary.errors_by_type.is_empty() {
        println!("  Errors by type: {:?}", summary.errors_by_type);
    }
    println!(
        "  Window: {:.3}s  Requests/sec: {}",
        summary.window_seconds,
        fmt_opt(summary.requests_per_second, 3)
    );
    match summary.completion_tokens_per_second {
        Some(rate) => println!(
            "  Completion tokens/sec: {:.3} ({})",
            rate,
            summary.completion_tokens_source.unwrap_or("unknown")
        ),
        None => {
            // Prefer modality metrics over a misleading n/a token line for ASR/imagegen.
            // Callers that only have token work still see the usage_missing note.
            if summary.ttft_s.n == 0 && summary.usage_missing_count == 0 {
                // Non-token modality: omit completion-token line (N-07).
            } else {
                println!(
                    "  Completion tokens/sec: n/a (usage_missing_count={})",
                    summary.usage_missing_count
                );
            }
        }
    }
    if let (Some(prompt), Some(rate)) =
        (summary.prompt_tokens_total, summary.input_tokens_per_second)
    {
        println!("  Prompt tokens: {prompt}  Input tokens/sec: {rate:.3}");
    }
    if let Some(completion) = summary.completion_tokens_total {
        println!("  Completion tokens: {completion}");
    }
    if let Some(rate) = summary.total_tokens_per_second {
        println!("  Total tokens/sec: {rate:.3}");
    }
    print_dist("Latency", &summary.latency_s);
    print_dist(
        "CO-corrected latency",
        &summary.coordinated_omission_latency_s,
    );
    print_dist("TTFT (first-any; approximations labelled)", &summary.ttft_s);
    let coverage = &summary.ttft_coverage;
    println!("  TTFT coverage: visible={} reasoning-only={} truncated={} first-token-fallback={} first-byte-approx={} unresolved={} / {} measured",
        coverage.visible, coverage.reasoning_only, coverage.reasoning_truncated,
        coverage.first_token_fallback, coverage.first_byte_approx, coverage.unresolved, coverage.measured);
    if summary.fallback_ttft_s.n > 0 {
        print_dist("No-answer fallback TTFT", &summary.fallback_ttft_s);
    }
    print_dist("First token (any)", &summary.ttft_first_any_s);
    if let Some(total) = summary.observed_reasoning_tokens_total {
        println!("  Observed reasoning tokens (including no-answer streams): {total}");
    }
    if summary.ttft_approx_count > 0 {
        println!(
            "  TTFT approximated from first-byte: {}",
            summary.ttft_approx_count
        );
    }
    if let Some(warning) = &summary.ttft_warning {
        println!("  TTFT warning: {warning}");
    }
    print_dist("TPOT", &summary.tpot_s);
    print_dist("ITL", &summary.itl_s);
    if summary.connect_s.n > 0 {
        print_dist("Connect", &summary.connect_s);
    }
    if summary.prefill_s.n > 0 {
        print_dist("Prefill (proxy)", &summary.prefill_s);
    }
    if summary.decode_s.n > 0 {
        print_dist("Decode", &summary.decode_s);
    }
    if summary.decode_tok_s.n > 0 {
        println!(
            "  Decode tok/s: n={} avg={} p50={}",
            summary.decode_tok_s.n,
            fmt_opt(summary.decode_tok_s.avg, 3),
            fmt_opt(summary.decode_tok_s.p50, 3),
        );
    }
    if summary.time_to_second_token_s.n > 0 {
        print_dist(
            "Time to second visible chunk",
            &summary.time_to_second_token_s,
        );
    }
    if summary.prefill_tps_per_user.n > 0 {
        print_dist_unit("Prefill tok/s per user", &summary.prefill_tps_per_user, "");
    }
    if summary.user_tps.n > 0 {
        print_dist_unit("User tok/s", &summary.user_tps, "");
    }
    if summary.first_byte_s.n > 0 {
        print_dist("First byte", &summary.first_byte_s);
    }
    if summary.queue_delay_s.n > 0 {
        print_dist("Queue delay", &summary.queue_delay_s);
    }
    if summary.first_reasoning_s.n > 0 {
        print_dist("First reasoning", &summary.first_reasoning_s);
    }
    if summary.receive_s.n > 0 {
        print_dist("Receive", &summary.receive_s);
    }
    if summary.dns_s.n > 0 {
        print_dist("DNS", &summary.dns_s);
    }
    for (label, dist) in [
        ("Bytes sent", &summary.bytes_sent),
        ("Bytes received", &summary.bytes_received),
        ("Chunks received", &summary.chunks_received),
    ] {
        if dist.n > 0 {
            print_dist_unit(label, dist, "");
        }
    }
    if let (Some(reused), Some(rate)) = (summary.connections_reused, summary.connection_reuse_rate)
    {
        println!("  Connections reused: {reused} ({:.1}%)", rate * 100.0);
    }
    if summary.isl_tokens.n > 0 {
        print_dist_unit(
            &format!(
                "ISL tokens ({})",
                summary.isl_tokens_source.unwrap_or("unknown")
            ),
            &summary.isl_tokens,
            "",
        );
    }
    if summary.osl_tokens.n > 0 {
        print_dist_unit(
            &format!(
                "OSL tokens ({})",
                summary.osl_tokens_source.unwrap_or("unknown")
            ),
            &summary.osl_tokens,
            "",
        );
    }
    if summary.reasoning_tokens.n > 0 {
        print_dist_unit("Reasoning tokens", &summary.reasoning_tokens, "");
        println!(
            "  Reasoning tokens total: {}",
            summary.reasoning_tokens_total.unwrap_or(0)
        );
    }
    if summary.visible_completion_tokens.n > 0 {
        print_dist_unit(
            "Visible completion tokens",
            &summary.visible_completion_tokens,
            "",
        );
    }
    if let Some(obs) = &summary.observed_concurrency {
        println!(
            "  Observed concurrency: mean={} p50={} max={} cap={} engagement={}",
            fmt_opt(obs.in_flight_mean, 2),
            fmt_opt(obs.in_flight_p50, 2),
            fmt_opt(obs.in_flight_max, 2),
            obs.cap,
            fmt_opt(obs.cap_engagement_fraction, 3),
        );
    }
    let tw = &summary.time_weighted;
    for (label, stat) in [
        ("Effective concurrency", &tw.effective_concurrency),
        (
            "Effective prefill concurrency",
            &tw.effective_prefill_concurrency,
        ),
        (
            "Effective decode concurrency",
            &tw.effective_decode_concurrency,
        ),
        ("Tokens in flight", &tw.tokens_in_flight),
        ("Effective prefill tok/s", &tw.effective_prefill_throughput),
        ("Effective decode tok/s", &tw.effective_decode_throughput),
    ] {
        print_time_weighted(label, stat);
    }
    if let Some(v) = &summary.isl_osl {
        println!(
            "  ISL/OSL: isl_mean={} osl_mean={} isl_mismatch={} osl_mismatch={} (targets isl={:?} osl={:?})",
            fmt_opt(v.isl_mean, 1),
            fmt_opt(v.osl_mean, 1),
            v.isl_mismatch_count,
            v.osl_mismatch_count,
            v.isl_target,
            v.osl_target,
        );
    }
    println!(
        "  Goodput: {} req/s ({}/{} attempted; thresholds={:?})",
        fmt_opt(summary.goodput.requests_per_second, 3),
        summary.goodput.count,
        summary.attempted,
        summary.goodput.thresholds_s
    );
    if summary.pooled_mixture {
        for (name, ep) in &summary.per_endpoint {
            println!(
                "\n=== Endpoint: {name} (attempted={}, ok={}, err={}) ===",
                ep.attempted, ep.successes, ep.errors
            );
            print_dist("Latency", &ep.latency_s);
            print_dist("TTFT", &ep.ttft_s);
            print_dist("TPOT", &ep.tpot_s);
        }
    }
}

/// Run-level token sum for one usage field (prompt or completion).
struct TokenSum {
    usage_missing_count: usize,
    sum: u64,
    /// `None` when the sum is not reportable (unfilled gap or no token work).
    source: Option<&'static str>,
}

impl TokenSum {
    fn total(&self) -> Option<u64> {
        self.source.map(|_| self.sum)
    }
}

/// Sum one token field over successes. Server `usage` wins; the tokenizer
/// fills `usage_missing` rows. Any unfilled gap makes the sum unreportable.
fn token_sum_accounting(
    successes: &[&RequestRecord],
    pick: impl Fn(&RequestRecord) -> (u64, Option<u64>),
) -> TokenSum {
    let mut usage_missing_count = 0usize;
    let mut sum = 0u64;
    let mut used_tokenizer_fallback = false;
    let mut any_unfilled_gap = false;
    for record in successes {
        let (server, tokenized) = pick(record);
        if record.usage_missing {
            usage_missing_count += 1;
            if let Some(tokens) = tokenized {
                sum = sum.saturating_add(tokens);
                used_tokenizer_fallback = true;
            } else {
                any_unfilled_gap = true;
            }
        } else {
            sum = sum.saturating_add(server);
        }
    }
    let source = if any_unfilled_gap || successes.is_empty() {
        None
    } else if used_tokenizer_fallback {
        Some("tokenizer_fallback")
    } else if sum > 0
        || usage_missing_count > 0
        || successes.iter().any(|record| {
            record.usage_prompt_tokens_present == Some(true)
                && record.usage_completion_tokens_present == Some(true)
        })
    {
        // An explicitly reported zero is known usage, not missing accounting.
        Some("server_usage")
    } else {
        // Non-token modalities (ASR/imagegen) report 0 tokens without a
        // usage gap; do not claim server_usage token throughput (N-07).
        None
    };
    TokenSum {
        usage_missing_count,
        sum,
        source,
    }
}

/// Build the same versioned cross-run report for CLI and MCP consumers.
pub fn cross_run_report(summaries: &[serde_json::Value], seed: u64) -> serde_json::Value {
    let request_rates: Vec<f64> = summaries
        .iter()
        .filter_map(|value| value["requests_per_second"].as_f64())
        .collect();
    let token_rates: Vec<f64> = summaries
        .iter()
        .filter_map(|value| value["completion_tokens_per_second"].as_f64())
        .collect();
    let metrics = CrossRunSummary::from_rates(summaries.len(), &request_rates, &token_rates, seed);
    let mut report = serde_json::to_value(metrics).expect("cross-run summary serializes");
    report["schema_version"] = serde_json::json!("metrum-ai-bench-cli.cross-run.v1");
    report
}

impl CrossRunSummary {
    pub fn from_runs(runs: &[RunSummary], seed: u64) -> Self {
        let request_rates: Vec<_> = runs.iter().filter_map(|r| r.requests_per_second).collect();
        let token_rates: Vec<_> = runs
            .iter()
            .filter_map(|r| r.completion_tokens_per_second)
            .collect();
        Self::from_rates(runs.len(), &request_rates, &token_rates, seed)
    }

    fn from_rates(runs: usize, request_rates: &[f64], token_rates: &[f64], seed: u64) -> Self {
        Self {
            runs,
            requests_per_second: DistSummary::from_values(request_rates),
            requests_per_second_ci95: bootstrap_mean_ci(request_rates, 0.95, 10_000, seed),
            completion_tokens_per_second: DistSummary::from_values(token_rates),
            completion_tokens_per_second_ci95: bootstrap_mean_ci(
                token_rates,
                0.95,
                10_000,
                seed.wrapping_add(1),
            ),
        }
    }
}

fn meets_slos(record: &&RequestRecord, slos: &SloConfig) -> bool {
    slos.e2e_s
        .is_none_or(|limit| record.corrected_latency_s() <= limit)
        && slos
            .ttft_s
            .is_none_or(|limit| record.ttft_s.is_some_and(|value| value <= limit))
        && slos
            .tpot_s
            .is_none_or(|limit| record.tpot_s().is_some_and(|value| value <= limit))
        && slos
            .user_tps
            .is_none_or(|min| record.user_tps().is_some_and(|value| value >= min))
}

fn endpoint_summaries(records: &[&RequestRecord]) -> BTreeMap<String, EndpointSummary> {
    let mut grouped: BTreeMap<String, Vec<&RequestRecord>> = BTreeMap::new();
    for record in records {
        grouped
            .entry(record.endpoint.clone())
            .or_default()
            .push(record);
    }
    grouped
        .into_iter()
        .map(|(name, rows)| {
            let success: Vec<_> = rows.iter().copied().filter(|r| r.is_success()).collect();
            // Same estimator as the pooled block (service latency). Coordinated-omission
            // correction lives only on coordinated_omission_latency_s.
            let lat: Vec<_> = success.iter().map(|r| r.latency_s).collect();
            let ttft: Vec<_> = success.iter().filter_map(|r| r.ttft_s).collect();
            let tpot: Vec<_> = success.iter().filter_map(|r| r.tpot_s()).collect();
            let itl: Vec<_> = success
                .iter()
                .flat_map(|r| r.itl_s.iter().copied())
                .collect();
            let recorded = RecordedFieldDists::from_successes(&success);
            (
                name,
                EndpointSummary {
                    attempted: rows.len(),
                    successes: success.len(),
                    errors: rows.len() - success.len(),
                    latency_s: DistSummary::from_values(&lat),
                    ttft_s: DistSummary::from_values(&ttft),
                    tpot_s: DistSummary::from_values(&tpot),
                    itl_s: DistSummary::from_values(&itl),
                    first_byte_s: recorded.first_byte_s,
                    queue_delay_s: recorded.queue_delay_s,
                    first_reasoning_s: recorded.first_reasoning_s,
                    isl_tokens: recorded.isl_tokens,
                    isl_tokens_source: recorded.isl_tokens_source,
                    osl_tokens: recorded.osl_tokens,
                    osl_tokens_source: recorded.osl_tokens_source,
                    reasoning_tokens: recorded.reasoning_tokens,
                    visible_completion_tokens: recorded.visible_completion_tokens,
                },
            )
        })
        .collect()
}

/// First measured `scheduled_offset_s` (successes and failures), the origin
/// of open-loop throughput bins (#226).
fn open_loop_anchor(measured: &[&RequestRecord]) -> Option<f64> {
    measured
        .iter()
        .filter_map(|r| r.scheduled_offset_s)
        .min_by(f64::total_cmp)
}

fn throughput_bins(
    records: &[&RequestRecord],
    open_loop_anchor: Option<f64>,
    window: f64,
    bin_seconds: f64,
) -> Vec<f64> {
    if records.is_empty() || !bin_seconds.is_finite() || bin_seconds <= 0.0 {
        return Vec::new();
    }
    let count = (window / bin_seconds).ceil().max(1.0) as usize;
    let mut bins = vec![0usize; count];
    let any_open_loop = records.iter().any(|r| r.scheduled_offset_s.is_some());
    if any_open_loop {
        // Open loop: bin by scheduled offset from the first measured slot, so
        // warmup (and the #226 barrier shift) cannot push measured requests
        // past the last bin.
        let min_sched = open_loop_anchor.unwrap_or(0.0);
        for record in records {
            if let Some(offset) = record.scheduled_offset_s {
                let index = ((offset - min_sched) / bin_seconds).floor() as usize;
                if let Some(bin) = bins.get_mut(index) {
                    *bin += 1;
                }
            }
        }
    } else {
        // Closed loop: bin by monotonic send offset from the first measured send.
        let min_send = records
            .iter()
            .map(|r| crate::runner::send_offset_seconds(r))
            .fold(f64::INFINITY, f64::min);
        if min_send.is_finite() {
            for record in records {
                let offset = crate::runner::send_offset_seconds(record) - min_send;
                let index = (offset / bin_seconds).floor() as usize;
                if let Some(bin) = bins.get_mut(index) {
                    *bin += 1;
                }
            }
        }
    }
    if bins.iter().all(|count| *count == 0) {
        return vec![records.len() as f64 / window.max(f64::EPSILON)];
    }
    // Normalize each bin by its actual width: trailing (and sole short-window)
    // bins use the remainder of `window`, not the full `bin_seconds` (N-06).
    bins.into_iter()
        .enumerate()
        .map(|(index, count)| {
            let start = index as f64 * bin_seconds;
            let width = (window - start).clamp(f64::EPSILON, bin_seconds);
            count as f64 / width
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args_common::{EffectiveCommonArgs, LoadBalancer};
    use crate::error::RequestError;
    use crate::record::Phase;
    use chrono::Utc;
    use std::time::Duration;

    fn with_times(started: chrono::DateTime<Utc>, latency: Duration) -> chrono::DateTime<Utc> {
        started + chrono::Duration::from_std(latency).unwrap()
    }

    fn ok(seq: u64, lat_ms: u64, ttft_ms: u64, tokens: u64, itl_ms: &[u64]) -> RequestRecord {
        let started = Utc::now();
        let latency = Duration::from_millis(lat_ms);
        RequestRecord::success(
            seq,
            Phase::Measure,
            "ep".into(),
            started,
            with_times(started, latency),
            latency,
            Some(Duration::from_millis(ttft_ms)),
            None,
            itl_ms.iter().map(|m| Duration::from_millis(*m)).collect(),
            18,
            tokens,
            18 + tokens,
        )
    }

    fn sample_common() -> EffectiveCommonArgs {
        EffectiveCommonArgs {
            scenario: Some("unit-test".into()),
            seed: 7,
            warmup_requests: 0,
            request_rate: None,
            arrival: "constant".into(),
            max_concurrency: None,
            load_balancer: LoadBalancer::RoundRobin,
            ignore_eos: false,
            min_tokens: None,
            extra_body_json: None,
            system_prompt: None,
            unique_prompts: false,
            tokenizer: None,
            slos: vec![],
            throughput_bin_seconds: 10.0,
            insecure: false,
            ca_cert: None,
            fail_on_error: false,
            price_per_hour: None,
            isl_target: None,
            osl_target: None,
            isl_tolerance: 0.0,
            osl_tolerance: 0.0,
            prompt_mix_report: None,
            fail_on_osl_mismatch: false,
            sut: None,
            require_sut: false,
            redact_hostname: false,
        }
    }

    // BC-MATH-001: overlapping sends, late error, missing usage, and warmup.
    #[test]
    fn bc_math_001_all_terminal_window_and_usage_coverage() {
        let mut answered = ok(0, 4000, 200, 8, &[]).with_send_offset(Duration::from_secs(0));
        answered.answer_completed = Some(true);
        let mut truncated = ok(1, 4000, 100, 16, &[]).with_send_offset(Duration::from_secs(1));
        truncated.answer_completed = Some(false);
        truncated.outcome = Some("reasoning_truncated".into());
        let started = Utc::now();
        let latency = Duration::from_secs(8);
        let mut failed = RequestRecord::failed(
            2,
            Phase::Measure,
            "ep".into(),
            started,
            with_times(started, latency),
            latency,
            RequestError::Timeout,
        )
        .with_send_offset(Duration::from_secs(2));
        // The error explicitly reports zero completion tokens, not missing usage.
        failed.usage_missing = false;
        failed.prompt_tokens = 1;
        let mut warmup = ok(3, 20000, 100, 999, &[]).with_send_offset(Duration::from_secs(0));
        warmup.phase = Phase::Warmup;
        let mut rows = vec![answered, truncated, failed, warmup];
        let window = crate::runner::window_seconds_from_records(&rows);
        assert_eq!(window, 10.0);
        let summary = RunSummary::from_records(&rows, window, false);
        assert_eq!(summary.completion_tokens_total, Some(24));
        assert_eq!(summary.completion_tokens_per_second, Some(2.4));
        rows[2].usage_missing = true;
        let incomplete = RunSummary::from_records(&rows, window, false);
        assert!(incomplete.completion_tokens_total.is_none());
        assert!(incomplete.completion_tokens_per_second.is_none());
    }

    // BC-MATH-002: completion, answer and SLO-goodput populations differ.
    #[test]
    fn bc_math_002_completed_answered_and_slo_populations() {
        let mut first = ok(0, 1000, 100, 8, &[]);
        first.answer_completed = Some(true);
        let mut second = ok(1, 1000, 400, 8, &[]);
        second.answer_completed = Some(true);
        let mut truncated = ok(2, 1000, 50, 16, &[]);
        truncated.answer_completed = Some(false);
        truncated.outcome = Some("reasoning_truncated".into());
        let slos = SloConfig {
            ttft_s: Some(0.2),
            ..Default::default()
        };
        let summary = RunSummary::from_records_with_options(
            &[first, second, truncated],
            10.0,
            false,
            &slos,
            10.0,
        );
        assert!((summary.requests_per_second.unwrap() - 0.3).abs() < 1e-12);
        assert_eq!(summary.answered_requests, 2);
        assert!((summary.answered_requests_per_second.unwrap() - 0.2).abs() < 1e-12);
        assert_eq!(summary.goodput.count, 1);
        assert!((summary.goodput.requests_per_second.unwrap() - 0.1).abs() < 1e-12);
        assert!((summary.goodput.fraction_of_attempted - 1.0 / 3.0).abs() < 1e-12);
    }

    #[test]
    fn same_cohort_e2e_median_requires_distinct_measured_answers() {
        let mut first = ok(0, 1000, 100, 8, &[]);
        first.answer_completed = Some(true);
        let mut second = ok(1, 3000, 100, 8, &[]);
        second.answer_completed = Some(true);
        let mut truncated = ok(2, 9000, 100, 8, &[]);
        truncated.answer_completed = Some(false);
        assert_eq!(
            RunSummary::answered_e2e_median(&[first.clone(), second.clone(), truncated]),
            Ok(2.0)
        );
        assert!(RunSummary::answered_e2e_median(&[first.clone()]).is_err());
        assert!(RunSummary::answered_e2e_median(&[first.clone(), first.clone()]).is_err());
        second.latency_s = f64::NAN;
        assert!(RunSummary::answered_e2e_median(&[first, second]).is_err());
    }

    // BC-MATH-002: a completed empty response is an error but not a transport failure.
    #[test]
    fn completed_empty_response_is_not_answered_or_goodput() {
        let mut empty =
            ok(0, 1000, 100, 0, &[]).with_chat_outcome(Some(RequestError::NoOutputToken), false);
        empty.ttft_s = None;
        empty.ttft_first_any_s = None;
        empty.ttft_visible_answer_s = None;
        empty.answer_completed = Some(false);
        assert!(!empty.is_success());
        assert!(empty.is_completed_response());
        let summary = RunSummary::from_records(&[empty], 10.0, false);
        assert_eq!(summary.errors, 1);
        assert_eq!(summary.requests_per_second, Some(0.1));
        assert_eq!(summary.answered_requests, 0);
        assert_eq!(summary.goodput.count, 0);
        let strategic = crate::strategic::BenchRecord {
            success: false,
            outcome: Some("no_output_token".into()),
            answer_completed: Some(false),
            ..Default::default()
        };
        let point =
            crate::strategic::summarize_stage(1.0, &[strategic], 10.0, &SloConfig::default(), None);
        assert_eq!(point.throughput, Some(0.1));
        assert_eq!(point.answered_requests, 0);
        assert_eq!(point.goodput, Some(0.0));
    }

    // BC-SSE-004 / BC-MATH-003: reported zero remains distinct from missing.
    #[test]
    fn reported_zero_token_usage_is_not_missing() {
        let mut row = ok(0, 1000, 100, 0, &[]);
        row.prompt_tokens = 0;
        row.total_tokens = 0;
        row.usage_prompt_tokens_present = Some(true);
        row.usage_completion_tokens_present = Some(true);
        let summary = RunSummary::from_records(&[row], 2.0, false);
        assert_eq!(summary.prompt_tokens_total, Some(0));
        assert_eq!(summary.completion_tokens_total, Some(0));
        assert_eq!(summary.input_tokens_per_second, Some(0.0));
        assert_eq!(summary.completion_tokens_per_second, Some(0.0));
        assert_eq!(summary.total_tokens_per_second, Some(0.0));
        assert_eq!(summary.completion_tokens_source, Some("server_usage"));
    }

    // BC-MATH-005: independently recompute all rate populations in three
    // fixed-time error orderings, with complete and missing usage and zero window.
    #[test]
    fn bc_math_005_mixed_error_ordering_all_rates() {
        use crate::strategic::{stage_window_seconds, summarize_stage, BenchRecord};
        for (error_latency, expected_window) in [(1.0, 5.0), (8.0, 10.0), (2.5, 5.0)] {
            let mut answer = ok(0, 4000, 100, 8, &[])
                .with_send_offset(Duration::ZERO)
                .with_reasoning_tokens(Some(3));
            answer.prompt_tokens = 4;
            answer.total_tokens = 12;
            answer.answer_completed = Some(true);
            let mut truncated = ok(1, 4000, 100, 8, &[])
                .with_send_offset(Duration::from_secs(1))
                .with_reasoning_tokens(Some(3));
            truncated.prompt_tokens = 4;
            truncated.total_tokens = 12;
            truncated.answer_completed = Some(false);
            truncated.outcome = Some("reasoning_truncated".into());
            let now = Utc::now();
            let duration = Duration::from_secs_f64(error_latency);
            let mut failure = RequestRecord::failed(
                2,
                Phase::Measure,
                "ep".into(),
                now,
                with_times(now, duration),
                duration,
                RequestError::Timeout,
            )
            .with_send_offset(Duration::from_secs(2));
            failure.usage_missing = false;
            failure.prompt_tokens = 4;
            failure.completion_tokens = 8;
            failure.total_tokens = 12;
            failure = failure.with_reasoning_tokens(Some(3));
            let mut rows = vec![answer, truncated, failure];
            let window = crate::runner::window_seconds_from_records(&rows);
            assert_eq!(window, expected_window);
            let summary = RunSummary::from_records(&rows, window, false);
            let close = |actual: Option<f64>, expected: f64| {
                assert!((actual.unwrap() - expected).abs() < 1e-9)
            };
            close(summary.requests_per_second, 2.0 / expected_window);
            close(summary.answered_requests_per_second, 1.0 / expected_window);
            close(summary.goodput.requests_per_second, 1.0 / expected_window);
            close(summary.input_tokens_per_second, 12.0 / expected_window);
            close(summary.completion_tokens_per_second, 24.0 / expected_window);
            close(summary.total_tokens_per_second, 36.0 / expected_window);
            close(
                summary.non_reasoning_completion_tokens_per_second,
                15.0 / expected_window,
            );
            close(summary.legacy_success_completion_tokens_per_second, 2.0);
            let mut strategic: Vec<BenchRecord> = rows
                .iter()
                .map(|r| BenchRecord {
                    seq: r.seq,
                    stage: 1.0,
                    sent_unix_ns: (r.send_offset_s.unwrap() * 1e9) as u128,
                    send_offset_s: r.send_offset_s,
                    latency_s: r.latency_s,
                    service_latency_s: r.latency_s,
                    success: r.is_success(),
                    input_tokens: r.prompt_tokens,
                    output_tokens: r.completion_tokens,
                    reasoning_tokens: r.reasoning_tokens,
                    usage_missing: r.usage_missing,
                    outcome: r.outcome.clone(),
                    answer_completed: r.answer_completed,
                    ..Default::default()
                })
                .collect();
            assert_eq!(stage_window_seconds(&strategic), Some(expected_window));
            let point = summarize_stage(
                1.0,
                &strategic,
                expected_window,
                &SloConfig::default(),
                None,
            );
            close(point.throughput, 2.0 / expected_window);
            close(point.answered_requests_per_second, 1.0 / expected_window);
            close(point.goodput, 1.0 / expected_window);
            close(point.input_tokens_per_second, 12.0 / expected_window);
            close(point.completion_tokens_per_second, 24.0 / expected_window);
            close(point.total_tokens_per_second, 36.0 / expected_window);
            close(
                point.non_reasoning_completion_tokens_per_second,
                15.0 / expected_window,
            );
            close(point.legacy_success_completion_tokens_per_second, 2.0);
            rows[2].usage_missing = true;
            strategic[2].usage_missing = true;
            let missing = RunSummary::from_records(&rows, expected_window, false);
            assert!(
                missing.completion_tokens_per_second.is_none()
                    && missing.input_tokens_per_second.is_none()
                    && missing.total_tokens_per_second.is_none()
                    && missing.non_reasoning_completion_tokens_per_second.is_none()
            );
            let missing_stage = summarize_stage(
                1.0,
                &strategic,
                expected_window,
                &SloConfig::default(),
                None,
            );
            assert!(
                missing_stage.completion_tokens_per_second.is_none()
                    && missing_stage.input_tokens_per_second.is_none()
                    && missing_stage.total_tokens_per_second.is_none()
                    && missing_stage
                        .non_reasoning_completion_tokens_per_second
                        .is_none()
            );
            let zero = RunSummary::from_records(&rows, 0.0, false);
            let zero_stage = summarize_stage(1.0, &strategic, 0.0, &SloConfig::default(), None);
            assert!(
                zero.requests_per_second.is_none() && zero.goodput.requests_per_second.is_none()
            );
            assert!(zero_stage.throughput.is_none() && zero_stage.goodput.is_none());
        }
    }

    #[test]
    fn undefined_window_has_null_rates_and_no_infinite_bins() {
        let mut record = ok(0, 0, 0, 20, &[]);
        record.answer_completed = Some(true);
        for window in [0.0, -1.0, f64::INFINITY] {
            let summary = RunSummary::from_records(&[record.clone()], window, false);
            assert_eq!(summary.requests_per_second, None);
            assert_eq!(summary.answered_requests_per_second, None);
            assert_eq!(summary.goodput.requests_per_second, None);
            assert_eq!(summary.completion_tokens_per_second, None);
            assert_eq!(summary.input_tokens_per_second, None);
            assert_eq!(summary.total_tokens_per_second, None);
            assert_eq!(summary.throughput_bins_rps.n, 0);
            let json = serde_json::to_value(summary).unwrap();
            assert!(json["requests_per_second"].is_null());
        }
    }

    #[test]
    fn excludes_no_output_token_from_ttft() {
        let mut recs = vec![ok(0, 500, 120, 20, &[20; 19])];
        let started = Utc::now();
        let latency = Duration::from_millis(300);
        recs.push(RequestRecord::failed(
            1,
            Phase::Measure,
            "ep".into(),
            started,
            with_times(started, latency),
            latency,
            RequestError::NoOutputToken,
        ));
        let s = RunSummary::from_records(&recs, 1.0, false);
        assert_eq!(s.ttft_s.n, 1);
        assert_eq!(s.errors_by_type.get("no_output_token").copied(), Some(1));
        assert!((s.error_rate - 0.5).abs() < 1e-9);
    }

    #[test]
    fn error_rate_uses_attempted() {
        let recs: Vec<_> = (0..120)
            .map(|i| {
                if i < 10 {
                    let started = Utc::now();
                    let latency = Duration::from_millis(10);
                    RequestRecord::failed(
                        i,
                        Phase::Measure,
                        "ep".into(),
                        started,
                        with_times(started, latency),
                        latency,
                        RequestError::RateLimit,
                    )
                } else {
                    ok(i, 100, 20, 8, &[])
                }
            })
            .collect();
        let s = RunSummary::from_records(&recs, 1.0, false);
        assert!((s.error_rate - 10.0 / 120.0).abs() < 1e-9);
    }

    #[test]
    fn per_endpoint_and_goodput_are_independent() {
        let mut a = ok(0, 100, 20, 8, &[10]);
        a.endpoint = "fast".into();
        let mut b = ok(1, 500, 200, 8, &[50]);
        b.endpoint = "slow".into();
        let records = [a, b];
        let slo = SloConfig::parse(&["e2e=250ms".into()]).unwrap();
        let summary = RunSummary::from_records_with_options(&records, 1.0, false, &slo, 0.5);
        assert!(summary.pooled_mixture);
        assert_eq!(summary.per_endpoint.len(), 2);
        assert_eq!(summary.goodput.count, 1);
    }

    #[test]
    fn cross_run_summary_reports_dispersion_and_seeded_ci() {
        let records = [ok(0, 100, 20, 8, &[])];
        let a = RunSummary::from_records(&records, 1.0, false);
        let b = RunSummary::from_records(&records, 0.5, false);
        let summary = CrossRunSummary::from_runs(&[a, b], 9);
        assert_eq!(summary.runs, 2);
        assert_eq!(summary.requests_per_second.n, 2);
        assert_eq!(summary.requests_per_second.avg, Some(1.5));
        assert!(summary.requests_per_second_ci95.low.is_some());
    }

    #[test]
    fn usage_missing_nulls_ctps_without_tokenizer() {
        let mut rec = ok(0, 100, 20, 0, &[]);
        rec.usage_missing = true;
        let summary = RunSummary::from_records(&[rec], 1.0, false);
        assert_eq!(summary.usage_missing_count, 1);
        assert!(summary.completion_tokens_per_second.is_none());
        assert!(summary.completion_tokens_source.is_none());
        let value = serde_json::to_value(&summary).unwrap();
        assert!(value["completion_tokens_per_second"].is_null());
    }

    #[test]
    fn usage_missing_tokenizer_does_not_fill_headline() {
        let mut rec = ok(0, 100, 20, 0, &[]);
        rec.usage_missing = true;
        rec.tokenized_completion_tokens = Some(20);
        let summary = RunSummary::from_records(&[rec], 1.0, false);
        assert_eq!(summary.usage_missing_count, 1);
        assert_eq!(summary.completion_tokens_per_second, None);
        assert_eq!(summary.completion_tokens_source, None);
    }

    #[test]
    fn server_usage_source_when_present() {
        let summary = RunSummary::from_records(&[ok(0, 100, 20, 8, &[])], 1.0, false);
        assert_eq!(summary.usage_missing_count, 0);
        assert_eq!(summary.completion_tokens_per_second, Some(8.0));
        assert_eq!(summary.completion_tokens_source, Some("server_usage"));
    }

    #[test]
    fn with_config_stamps_effective_run_config() {
        let summary = RunSummary::from_records(&[ok(0, 100, 20, 8, &[])], 1.0, false).with_config(
            EffectiveRunConfig {
                run_id: "run-1".into(),
                common: sample_common(),
                effective_max_concurrency: 8,
                effective_max_concurrency_source: None,
                effective_system_prompt: Some("You are a helpful assistant.".into()),
                body_template: serde_json::json!({"prompt": "{{prompt}}"}),
                unique_prompt_nonce_template: None,
                modality: BTreeMap::new(),
            },
        );
        let cfg = summary.config.expect("config stamped");
        assert_eq!(cfg.run_id, "run-1");
        assert_eq!(cfg.common.seed, 7);
    }

    #[test]
    fn trailing_partial_bin_uses_actual_width() {
        // Window 12.15 s, bin 10 s: first bin full width, trailing 2.15 s.
        // 247 requests in first 10 s + 52 in the last 2.15 s.
        let t0 = Utc::now();
        let mut records = Vec::new();
        for i in 0..247 {
            let offset = (i as f64) * (10.0 / 247.0);
            records.push(ok(i, 100, 20, 8, &[]).with_send_offset(Duration::from_secs_f64(offset)));
            records.last_mut().unwrap().started_at = t0;
        }
        for i in 0..52 {
            let offset = 10.0 + (i as f64) * (2.15 / 52.0);
            records.push(
                ok(247 + i, 100, 20, 8, &[]).with_send_offset(Duration::from_secs_f64(offset)),
            );
            records.last_mut().unwrap().started_at = t0;
        }
        let bins = throughput_bins(&records.iter().collect::<Vec<_>>(), None, 12.15, 10.0);
        assert_eq!(bins.len(), 2);
        assert!(
            (bins[0] - 24.7).abs() < 0.5,
            "full bin rps={}, expected ~24.7",
            bins[0]
        );
        assert!(
            (bins[1] - (52.0 / 2.15)).abs() < 1.0,
            "trailing bin rps={}, expected ~{}",
            bins[1],
            52.0 / 2.15
        );
    }

    #[test]
    fn open_loop_bins_start_at_first_measured_slot() {
        // Measured slots scheduled after 5 s of warmup and barrier wait
        // (#226): 10 req/s over a 2 s window must fill both bins, not fall
        // past them.
        let records: Vec<_> = (0..20)
            .map(|i| {
                let at = Duration::from_secs(5) + Duration::from_millis(i * 100);
                ok(i, 50, 10, 4, &[])
                    .with_send_offset(at)
                    .with_schedule(at, Duration::ZERO)
            })
            .collect();
        let measured: Vec<&RequestRecord> = records.iter().collect();
        let bins = throughput_bins(&measured, open_loop_anchor(&measured), 2.0, 1.0);
        assert_eq!(bins.len(), 2);
        assert!(
            bins.iter().all(|rps| (rps - 10.0).abs() < 1e-6),
            "bins={bins:?}"
        );
    }

    #[test]
    fn open_loop_anchor_includes_failed_first_slot() {
        let started = Utc::now();
        let latency = Duration::from_millis(10);
        let failed = RequestRecord::failed(
            0,
            Phase::Measure,
            "ep".into(),
            started,
            with_times(started, latency),
            latency,
            RequestError::RateLimit,
        )
        .with_schedule(Duration::from_secs(3), Duration::ZERO);
        let later = ok(1, 50, 10, 4, &[]).with_schedule(Duration::from_secs(4), Duration::ZERO);
        assert_eq!(open_loop_anchor(&[&failed, &later]), Some(3.0));
        assert_eq!(open_loop_anchor(&[]), None);
    }

    #[test]
    fn short_window_bin_uses_window_not_full_bin_seconds() {
        let t0 = Utc::now();
        let records: Vec<_> = (0..10)
            .map(|i| {
                let mut r = ok(i, 50, 10, 4, &[]).with_send_offset(Duration::from_millis(i * 20));
                r.started_at = t0;
                r
            })
            .collect();
        // Window 0.2 s with bin_seconds 1.0 must not report 10.0 / 1.0 = 10 rps.
        let bins = throughput_bins(&records.iter().collect::<Vec<_>>(), None, 0.2, 1.0);
        assert_eq!(bins.len(), 1);
        assert!(
            (bins[0] - 50.0).abs() < 1e-6,
            "short-window rps={}, expected 50",
            bins[0]
        );
    }

    #[test]
    fn parses_user_tps_slo_and_filters_goodput() {
        let slo = SloConfig::parse(&["user_tps=25".into()]).unwrap();
        assert_eq!(slo.user_tps, Some(25.0));
        // 20 tokens in 0.5s => 40 tok/s (meets); 8 tokens in 0.5s => 16 tok/s (fails).
        let fast = ok(0, 500, 100, 20, &[20; 19]);
        let slow = ok(1, 500, 100, 8, &[50; 7]);
        let summary = RunSummary::from_records_with_options(&[fast, slow], 1.0, false, &slo, 10.0);
        assert_eq!(summary.goodput.count, 1);
        assert_eq!(summary.goodput.thresholds_s.get("user_tps"), Some(&25.0));
    }

    #[test]
    fn cost_per_million_from_price_and_token_rate() {
        let expected = 3.6 / (100.0 * 3600.0) * 1_000_000.0;
        assert!((cost_per_million_output_tokens(3.6, 100.0).unwrap() - expected).abs() < 1e-9);
        assert!(cost_per_million_output_tokens(3.6, 0.0).is_none());
        let records = [ok(0, 100, 20, 10, &[])];
        let summary = RunSummary::from_records(&records, 1.0, false).with_price(Some((3.6, "cli")));
        assert_eq!(summary.price_provenance, Some("cli"));
        assert!(summary.cost_per_million_output_tokens.is_some());
        let value = serde_json::to_value(&summary).unwrap();
        assert!(value["cost_per_million_output_tokens"].is_number());
        let null_summary = RunSummary::from_records(&records, 1.0, false).with_price(None);
        let null_value = serde_json::to_value(&null_summary).unwrap();
        assert!(null_value["cost_per_million_output_tokens"].is_null());
    }

    #[test]
    fn summary_includes_phase_and_concurrency_blocks() {
        let mut rec = ok(0, 500, 120, 20, &[20; 19]).with_connect(0.02);
        rec = rec.with_in_flight(3);
        let summary = RunSummary::from_records(&[rec], 1.0, false).with_observed_concurrency(Some(
            crate::concurrency::ObservedConcurrency {
                cap: 8,
                in_flight_mean: Some(3.0),
                in_flight_p50: Some(3.0),
                in_flight_max: Some(4.0),
                cap_engagement_fraction: Some(0.25),
                acquire_count: 4,
                wait_count: 1,
            },
        ));
        assert_eq!(summary.connect_s.n, 1);
        assert_eq!(summary.prefill_s.n, 1);
        assert_eq!(summary.decode_s.n, 1);
        assert!(summary.decode_tok_s.avg.unwrap() > 0.0);
        assert_eq!(summary.observed_concurrency.as_ref().unwrap().cap, 8);
        let isl = crate::isl_osl::validate_records(
            &[ok(0, 100, 20, 8, &[])],
            &crate::isl_osl::IslOslTargets {
                isl_target: Some(18.0),
                osl_target: Some(8.0),
                isl_tolerance: 0.0,
                osl_tolerance: 0.0,
                source: Some("cli"),
            },
        )
        .unwrap();
        assert_eq!(isl.osl_mismatch_count, 0);
        assert_eq!(isl.isl_mismatch_count, 0);
    }
    #[test]
    fn recorded_fields_present_on_streaming_chat_records() {
        let mut a = ok(0, 500, 120, 20, &[20; 19]).with_first_byte(Duration::from_millis(40));
        a.first_reasoning_s = Some(0.05);
        let mut b = ok(1, 600, 130, 30, &[20; 29]).with_first_byte(Duration::from_millis(50));
        b.first_reasoning_s = Some(0.07);
        b.endpoint = "other".into();
        let summary = RunSummary::from_records(&[a, b], 1.0, false);
        assert_eq!(summary.first_byte_s.n, 2);
        assert_eq!(summary.first_reasoning_s.n, 2);
        assert_eq!(summary.isl_tokens.n, 2);
        assert_eq!(summary.isl_tokens.avg, Some(18.0));
        assert_eq!(summary.osl_tokens.n, 2);
        assert_eq!(summary.osl_tokens.avg, Some(25.0));
        assert_eq!(summary.isl_tokens_source, Some("server_usage"));
        assert_eq!(summary.osl_tokens_source, Some("server_usage"));
        // Closed loop: no intended arrival, so queue delay is not applicable.
        assert_eq!(summary.queue_delay_s.n, 0);
        let ep = &summary.per_endpoint["other"];
        assert_eq!(ep.first_byte_s.n, 1);
        assert_eq!(ep.osl_tokens.avg, Some(30.0));
        assert_eq!(ep.osl_tokens_source, Some("server_usage"));
        let value = serde_json::to_value(&summary).unwrap();
        assert_eq!(value["first_byte_s"]["n"], 2);
        assert_eq!(value["per_endpoint"]["ep"]["isl_tokens"]["n"], 1);
    }

    #[test]
    fn queue_delay_only_from_scheduled_requests() {
        let open = ok(0, 100, 20, 8, &[])
            .with_schedule(Duration::from_millis(10), Duration::from_millis(3));
        let closed = ok(1, 100, 20, 8, &[]);
        let summary = RunSummary::from_records(&[open, closed], 1.0, false);
        assert_eq!(summary.queue_delay_s.n, 1);
        assert!((summary.queue_delay_s.avg.unwrap() - 0.003).abs() < 1e-12);
    }

    #[test]
    fn recorded_fields_never_fabricated_for_non_token_rows() {
        // ASR / imagegen shape: zero usage and no usage_missing flag.
        let rec = ok(0, 100, 20, 0, &[]);
        let mut rec = rec;
        rec.prompt_tokens = 0;
        rec.total_tokens = 0;
        rec.ttft_s = None;
        let summary = RunSummary::from_records(&[rec], 1.0, false);
        for dist in [
            &summary.first_byte_s,
            &summary.queue_delay_s,
            &summary.first_reasoning_s,
            &summary.isl_tokens,
            &summary.osl_tokens,
        ] {
            assert_eq!(dist.n, 0);
            assert!(dist.avg.is_none());
        }
        assert!(summary.isl_tokens_source.is_none());
        let value = serde_json::to_value(&summary).unwrap();
        assert!(value.get("osl_tokens_source").is_none());
    }

    #[test]
    fn reasoning_tokens_summarized_only_from_reporting_rows() {
        let a = ok(0, 500, 120, 20, &[20; 19]).with_reasoning_tokens(Some(6));
        let mut b = ok(1, 600, 130, 30, &[20; 29]).with_reasoning_tokens(Some(10));
        b.endpoint = "other".into();
        // Server reported no reasoning count: excluded, not counted as zero.
        let c = ok(2, 500, 120, 20, &[20; 19]);
        let summary = RunSummary::from_records(&[a, b, c], 1.0, false);
        assert_eq!(summary.reasoning_tokens.n, 2);
        assert_eq!(summary.reasoning_tokens.avg, Some(8.0));
        assert_eq!(summary.reasoning_tokens_total, Some(16));
        assert_eq!(summary.visible_completion_tokens.n, 2);
        assert_eq!(summary.visible_completion_tokens.avg, Some(17.0));
        assert_eq!(summary.visible_completion_tokens_total, Some(34));
        assert_eq!(summary.per_endpoint["other"].reasoning_tokens.n, 1);
        assert_eq!(
            summary.per_endpoint["other"].visible_completion_tokens.avg,
            Some(20.0)
        );
    }

    #[test]
    fn reasoning_total_saturates_instead_of_overflowing() {
        assert_eq!(total(&[u64::MAX, 5]), Some(u64::MAX));
        assert_eq!(total(&[]), None);
    }

    #[test]
    fn reasoning_tokens_absent_serialize_as_null() {
        let rec = ok(0, 500, 120, 20, &[20; 19]);
        let record_value = serde_json::to_value(&rec).unwrap();
        assert!(record_value["reasoning_tokens"].is_null());
        assert!(record_value["visible_completion_tokens"].is_null());
        assert!(record_value
            .as_object()
            .unwrap()
            .contains_key("reasoning_tokens"));
        let summary = RunSummary::from_records(&[rec], 1.0, false);
        assert_eq!(summary.reasoning_tokens.n, 0);
        let value = serde_json::to_value(&summary).unwrap();
        assert!(value["reasoning_tokens_total"].is_null());
        assert!(value["visible_completion_tokens_total"].is_null());
        assert_eq!(value["reasoning_tokens"]["n"], 0);
    }

    #[test]
    fn token_totals_and_rates_cross_check_per_request() {
        let mut records = vec![
            ok(0, 500, 100, 20, &[20; 19]),
            ok(1, 1000, 200, 40, &[50, 30]),
            // Unary: no TTFT and no ITL.
            RequestRecord::success(
                2,
                Phase::Measure,
                "ep".into(),
                Utc::now(),
                Utc::now(),
                Duration::from_millis(400),
                None,
                None,
                Vec::new(),
                30,
                10,
                40,
            ),
        ];
        // Errors and warmup never count.
        let mut warm = ok(3, 500, 100, 20, &[20]);
        warm.phase = Phase::Warmup;
        records.push(warm);
        let window = 4.0;
        let summary = RunSummary::from_records(&records, window, false);

        // Recompute every value from the per-request rows.
        let measured: Vec<&RequestRecord> = records
            .iter()
            .filter(|r| r.phase == Phase::Measure && r.is_success())
            .collect();
        let prompt: u64 = measured.iter().map(|r| r.prompt_tokens).sum();
        let completion: u64 = measured.iter().map(|r| r.completion_tokens).sum();
        assert_eq!(summary.prompt_tokens_total, Some(prompt));
        assert_eq!(summary.completion_tokens_total, Some(completion));
        assert_eq!(
            summary.input_tokens_per_second,
            Some(prompt as f64 / window)
        );
        assert_eq!(
            summary.total_tokens_per_second,
            Some((prompt + completion) as f64 / window)
        );
        assert_eq!(
            summary.completion_tokens_per_second,
            Some(completion as f64 / window)
        );

        let prefill: Vec<f64> = measured
            .iter()
            .filter_map(|r| Some(r.prompt_tokens as f64 / r.ttft_s?))
            .collect();
        let second: Vec<f64> = measured
            .iter()
            .filter_map(|r| Some(r.ttft_s? + r.itl_s.first()?))
            .collect();
        let user: Vec<f64> = measured
            .iter()
            .map(|r| r.completion_tokens as f64 / r.latency_s)
            .collect();
        for (dist, values) in [
            (&summary.prefill_tps_per_user, &prefill),
            (&summary.time_to_second_token_s, &second),
            (&summary.user_tps, &user),
        ] {
            let expected = DistSummary::from_values(values);
            assert_eq!(dist.n, expected.n);
            assert!((dist.avg.unwrap() - expected.avg.unwrap()).abs() < 1e-9);
            assert!((dist.p50.unwrap() - expected.p50.unwrap()).abs() < 1e-9);
        }
        assert_eq!(summary.prefill_tps_per_user.n, 2);
        assert!((summary.prefill_tps_per_user.p50.unwrap() - 135.0).abs() < 1e-9);
        assert_eq!(summary.time_to_second_token_s.n, 2);
        assert_eq!(summary.user_tps.n, 3);

        let value = serde_json::to_value(&summary).unwrap();
        for key in [
            "prompt_tokens_total",
            "completion_tokens_total",
            "input_tokens_per_second",
            "total_tokens_per_second",
            "prefill_tps_per_user",
            "time_to_second_token_s",
            "user_tps",
        ] {
            assert!(value.get(key).is_some(), "{key} missing");
        }
    }

    #[test]
    fn token_totals_null_without_token_work_or_with_unfilled_gap() {
        // ASR/imagegen-style rows: no usage, not flagged missing.
        let mut bare = ok(0, 500, 100, 0, &[]);
        bare.prompt_tokens = 0;
        bare.total_tokens = 0;
        let none = RunSummary::from_records(&[bare], 1.0, false);
        assert!(none.prompt_tokens_total.is_none());
        assert!(none.completion_tokens_total.is_none());
        assert!(none.input_tokens_per_second.is_none());
        assert!(none.total_tokens_per_second.is_none());
        assert_eq!(none.prefill_tps_per_user.n, 0);
        assert_eq!(none.user_tps.n, 0);
        let value = serde_json::to_value(&none).unwrap();
        assert!(value["prompt_tokens_total"].is_null());
        assert!(value["total_tokens_per_second"].is_null());

        // A usage gap with no tokenizer count makes totals unreportable.
        let server = ok(0, 500, 100, 8, &[]);
        let mut gap = ok(1, 500, 100, 0, &[]);
        gap.usage_missing = true;
        gap.prompt_tokens = 0;
        gap.total_tokens = 0;
        let unfilled = RunSummary::from_records(&[server.clone(), gap.clone()], 1.0, false);
        assert!(unfilled.prompt_tokens_total.is_none());
        assert!(unfilled.completion_tokens_total.is_none());
        assert!(unfilled.total_tokens_per_second.is_none());

        // Visible-text tokenization cannot fill the reported-usage headline.
        gap.tokenized_prompt_tokens = Some(17);
        gap.tokenized_completion_tokens = Some(12);
        let filled = RunSummary::from_records(&[server, gap], 2.0, false);
        assert_eq!(filled.prompt_tokens_total, None);
        assert_eq!(filled.completion_tokens_total, None);
        assert_eq!(filled.total_tokens_per_second, None);
        assert_eq!(filled.prefill_tps_per_user.n, 2);

        // First-byte approximated TTFT is excluded from the prefill rate only.
        let mut approx = ok(0, 500, 100, 20, &[]);
        approx.ttft_source = Some(crate::measurement::TtftSource::FirstByteApprox);
        let summary = RunSummary::from_records(&[approx], 1.0, false);
        assert_eq!(summary.prefill_tps_per_user.n, 0);
        assert_eq!(summary.ttft_s.n, 1);
        assert_eq!(summary.prompt_tokens_total, Some(18));
    }

    #[test]
    fn token_dists_label_tokenizer_fallback_and_mixed() {
        let server = ok(0, 100, 20, 8, &[]);
        let mut gap = ok(1, 100, 20, 0, &[]);
        gap.usage_missing = true;
        gap.prompt_tokens = 0;
        gap.total_tokens = 0;
        gap.tokenized_prompt_tokens = Some(17);
        gap.tokenized_completion_tokens = Some(12);
        let mut unfilled = gap.clone();
        unfilled.tokenized_prompt_tokens = None;
        unfilled.tokenized_completion_tokens = None;
        let only_gap = RunSummary::from_records(&[gap.clone(), unfilled.clone()], 1.0, false);
        assert_eq!(only_gap.isl_tokens.n, 1);
        assert_eq!(only_gap.isl_tokens.avg, Some(17.0));
        assert_eq!(only_gap.osl_tokens_source, Some("tokenizer_fallback"));
        let mixed = RunSummary::from_records(&[server, gap, unfilled], 1.0, false);
        assert_eq!(mixed.osl_tokens.n, 2);
        assert_eq!(mixed.osl_tokens.avg, Some(10.0));
        assert_eq!(mixed.osl_tokens_source, Some("mixed"));
        assert_eq!(mixed.isl_tokens_source, Some("mixed"));
    }

    #[test]
    fn http_trace_aggregates_skip_untraced_rows() {
        let trace = |reused: bool, received: u64| crate::connect_timing::HttpTrace {
            connect_s: if reused { 0.0 } else { 0.004 },
            connection_reused: reused,
            dns_s: if reused { 0.0 } else { 0.001 },
            bytes_sent: Some(100),
            receive_s: Some(0.2),
            bytes_received: Some(received),
            chunks_received: Some(received / 10),
        };
        let first = ok(0, 500, 120, 20, &[20; 19]).with_http_trace(trace(false, 300));
        let second = ok(1, 500, 120, 20, &[20; 19]).with_http_trace(trace(true, 500));
        let untraced = ok(2, 500, 120, 20, &[20; 19]);
        let summary = RunSummary::from_records(&[first, second, untraced.clone()], 1.0, false);
        assert_eq!(summary.connections_reused, Some(1));
        assert_eq!(summary.connection_reuse_rate, Some(0.5));
        assert_eq!(summary.bytes_received.n, 2);
        assert_eq!(summary.bytes_received.avg, Some(400.0));
        assert_eq!(summary.chunks_received.avg, Some(40.0));
        assert_eq!(summary.bytes_sent.n, 2);
        assert_eq!(summary.receive_s.n, 2);
        assert_eq!(summary.dns_s.n, 2);
        assert_eq!(summary.dns_s.max, Some(0.001));
        // No traced row: not applicable, so n = 0 and null rather than 0.
        let none = RunSummary::from_records(&[untraced], 1.0, false);
        assert_eq!(none.connections_reused, None);
        assert_eq!(none.connection_reuse_rate, None);
        assert_eq!(none.receive_s.n, 0);
        let value = serde_json::to_value(&none).unwrap();
        assert!(value["connection_reuse_rate"].is_null());
        assert_eq!(value["bytes_received"]["n"], 0);
    }

    #[test]
    fn prefill_rate_ends_at_first_reasoning_token() {
        // Thinking row: reasoning starts at 50 ms, visible content at 400 ms.
        let mut reasoning = ok(0, 800, 400, 20, &[20; 19]);
        reasoning.first_reasoning_s = Some(0.050);
        let plain = ok(1, 800, 100, 20, &[20; 19]);
        let summary = RunSummary::from_records(&[reasoning, plain], 1.0, false);
        assert_eq!(summary.prefill_tps_per_user.n, 2);
        // 18 prompt tokens / 0.050 s and 18 / 0.100 s, not 18 / 0.400 s.
        assert!((summary.prefill_tps_per_user.max.unwrap() - 360.0).abs() < 1e-9);
        assert!((summary.prefill_tps_per_user.min.unwrap() - 180.0).abs() < 1e-9);
        assert_eq!(first_generated_token_s(Some(0.4), Some(0.05)), Some(0.05));
        assert_eq!(first_generated_token_s(Some(0.1), Some(0.3)), Some(0.1));
        assert_eq!(first_generated_token_s(Some(0.1), None), Some(0.1));
        assert_eq!(first_generated_token_s(None, Some(0.05)), None);
    }

    /// #195: time-weighted blocks from synthetic intervals, end to end through
    /// `RunSummary` (same intervals as `time_weighted::tests`).
    #[test]
    fn time_weighted_blocks_from_synthetic_intervals() {
        let row = |seq, send: f64, lat_ms, ttft_ms, prompt: u64, completion: u64| {
            let mut r = ok(seq, lat_ms, ttft_ms, completion, &[]);
            r.send_offset_s = Some(send);
            r.prompt_tokens = prompt;
            r.total_tokens = prompt + completion;
            r
        };
        let a = row(0, 10.0, 2000, 500, 100, 30);
        let b = row(1, 11.0, 2000, 1500, 50, 10);
        // First-byte TTFT: in flight, but no prefill/decode split.
        let mut c = row(2, 13.0, 500, 100, 7, 7);
        c.ttft_source = Some(crate::measurement::TtftSource::FirstByteApprox);
        let failed = RequestRecord::failed(
            3,
            Phase::Measure,
            "ep".into(),
            Utc::now(),
            Utc::now(),
            Duration::from_secs(9),
            RequestError::Timeout,
        )
        .with_send_offset(Duration::from_secs(10));
        let mut warmup = row(4, 10.0, 4000, 100, 999, 999);
        warmup.phase = Phase::Warmup;
        let summary = RunSummary::from_records(&[a, b, c, failed, warmup], 4.0, false);
        let tw = &summary.time_weighted;
        let close = |got: Option<f64>, want: f64| {
            let got = got.expect("value");
            assert!((got - want).abs() < 1e-12, "{got} != {want}");
        };
        // Integral 4 + 0.5 over the 4 s window; failed and warmup rows excluded.
        assert_eq!(tw.effective_concurrency.n, 3);
        close(tw.effective_concurrency.avg, 4.5 / 4.0);
        close(tw.effective_concurrency.active_avg, 4.5 / 3.5);
        close(tw.effective_concurrency.max, 2.0);
        assert_eq!(tw.effective_prefill_concurrency.n, 2);
        close(tw.effective_prefill_concurrency.avg, 0.5);
        close(tw.effective_decode_concurrency.avg, 0.5);
        close(tw.tokens_in_flight.avg, 325.0 / 4.0);
        close(tw.tokens_in_flight.max, 180.0);
        close(tw.effective_prefill_throughput.avg, 37.5);
        close(tw.effective_prefill_throughput.max, 200.0);
        close(tw.effective_decode_throughput.avg, 10.0);
        close(tw.effective_decode_throughput.active_avg, 20.0);

        let json = serde_json::to_value(&summary).expect("json");
        for key in [
            "effective_concurrency",
            "effective_prefill_concurrency",
            "effective_decode_concurrency",
            "tokens_in_flight",
            "effective_prefill_throughput",
            "effective_decode_throughput",
        ] {
            assert!(json[key]["n"].is_u64(), "{key}: {}", json[key]);
        }
    }

    /// #223 review: a thinking row splits prefill and decode at its first
    /// reasoning token, not at visible TTFT.
    #[test]
    fn time_weighted_split_at_first_reasoning_token() {
        // Send 0, done 2 s, reasoning at 0.5 s, visible content at 1.5 s.
        let mut row = ok(0, 2000, 1500, 30, &[]);
        row.send_offset_s = Some(0.0);
        row.first_reasoning_s = Some(0.5);
        row.prompt_tokens = 100;
        row.total_tokens = 130;
        let summary = RunSummary::from_records(&[row], 2.0, false);
        let tw = &summary.time_weighted;
        let close = |got: Option<f64>, want: f64| {
            let got = got.expect("value");
            assert!((got - want).abs() < 1e-12, "{got} != {want}");
        };
        // Prefill [0, 0.5), decode [0.5, 2): a TTFT split would give 0.75 / 0.25.
        close(tw.effective_prefill_concurrency.avg, 0.25);
        close(tw.effective_prefill_concurrency.active_s, 0.5);
        close(tw.effective_decode_concurrency.avg, 0.75);
        close(tw.effective_decode_concurrency.active_s, 1.5);
        // 100 prompt tokens over 0.5 s; 30 output tokens over 1.5 s.
        close(tw.effective_prefill_throughput.max, 200.0);
        close(tw.effective_decode_throughput.max, 20.0);
        // 100 * 2 + 30 * 1.5 / 2 = 222.5 token-seconds over 2 s.
        close(tw.tokens_in_flight.avg, 111.25);
    }

    #[test]
    fn time_weighted_blocks_null_without_successes() {
        let summary = RunSummary::from_records(&[], 0.0, false);
        let json = serde_json::to_value(&summary).expect("json");
        assert_eq!(json["effective_concurrency"]["n"], 0);
        assert!(json["effective_concurrency"]["avg"].is_null());
        assert!(json["tokens_in_flight"]["max"].is_null());
    }
}

#[cfg(test)]
mod first_any_tests {
    use super::*;
    use chrono::Utc;

    /// First-any is always present and takes the earlier real token clock.
    #[test]
    fn ttft_first_any_tracks_visible_and_reasoning() {
        let base = |ttft: Option<f64>, reasoning: Option<f64>| {
            let now = Utc::now();
            RequestRecord::success(
                0,
                crate::record::Phase::Measure,
                "default".into(),
                now,
                now,
                std::time::Duration::from_secs_f64(1.0),
                ttft.map(std::time::Duration::from_secs_f64),
                reasoning.map(std::time::Duration::from_secs_f64),
                Vec::new(),
                5,
                10,
                15,
            )
        };
        // Without reasoning, first-any is the visible clock.
        let without = vec![base(Some(1.0), None)];
        let summary = RunSummary::from_records(&without, 1.0, false);
        assert_eq!(summary.ttft_first_any_s.p50, Some(1.0));
        // With reasoning: first-any = min(first-visible, first-reasoning).
        let with = vec![base(Some(1.0), Some(0.3))];
        let summary = RunSummary::from_records(&with, 1.0, false);
        let first_any = summary.ttft_first_any_s;
        assert!(
            (first_any.p50.unwrap() - 0.3).abs() < 1e-9,
            "first-any is the earlier clock: {:?}",
            first_any.p50
        );
        // Headline is first-any, while the unchanged visible clock stays separate.
        assert!((summary.ttft_s.p50.unwrap() - 0.3).abs() < 1e-9);
        assert!((summary.ttft_visible_answer_s.p50.unwrap() - 1.0).abs() < 1e-9);
    }
}
