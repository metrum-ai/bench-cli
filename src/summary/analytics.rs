// Copyright (c) 2026 Metrum AI, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Standard analytics over a measured load point and its captured request rows.

use crate::stats::{percentile_type7, sort_finite, DistSummary};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct PointOptions {
    pub percentile: f64,
    pub ttft_s: Option<f64>,
    pub tpot_s: Option<f64>,
    pub itl_s: Option<f64>,
    pub output_tokens: u64,
    pub reasoning_enabled: Option<bool>,
    pub cache_hit_share: Option<f64>,
}

impl Default for PointOptions {
    fn default() -> Self {
        Self {
            percentile: 99.0,
            ttft_s: None,
            tpot_s: None,
            itl_s: None,
            output_tokens: 500,
            reasoning_enabled: None,
            cache_hit_share: None,
        }
    }
}

impl PointOptions {
    fn validate(&self) -> Result<()> {
        ensure!(
            (0.0..=100.0).contains(&self.percentile),
            "percentile must be in [0, 100]"
        );
        ensure!(self.output_tokens > 0, "output_tokens must be positive");
        for bound in [self.ttft_s, self.tpot_s, self.itl_s].into_iter().flatten() {
            ensure!(
                bound.is_finite() && bound >= 0.0,
                "SLO bounds must be finite nonnegative seconds"
            );
        }
        ensure!(
            self.cache_hit_share
                .is_none_or(|v| (0.0..=1.0).contains(&v)),
            "cache_hit_share must be in [0, 1]"
        );
        Ok(())
    }
}

fn workload_context(summary: &Value, opts: &PointOptions) -> Result<Value> {
    let config = &summary["config"];
    let sut = &summary["sut"];
    let model = [
        config.pointer("/body_template/model"),
        config.get("model"),
        sut.pointer("/model/id"),
        summary.pointer("/environment/server_model"),
    ]
    .into_iter()
    .flatten()
    .filter_map(Value::as_str)
    .find(|s| !s.trim().is_empty())
    .context("analytics requires a recorded model")?;
    let concurrency = config
        .get("effective_max_concurrency")
        .or(config.get("concurrency"))
        .and_then(Value::as_u64)
        .filter(|v| *v > 0);
    let request_rate = config
        .pointer("/common/request_rate")
        .or(config.get("request_rate"))
        .and_then(Value::as_f64)
        .filter(|v| *v > 0.0);
    ensure!(
        concurrency.is_some() || request_rate.is_some(),
        "analytics requires recorded concurrency or request rate"
    );
    let run_id = config["run_id"]
        .as_str()
        .filter(|v| !v.is_empty())
        .context("analytics requires a recorded run_id")?;
    let extra_body: Option<Value> = config
        .pointer("/modality/extra_body_json")
        .and_then(Value::as_str)
        .and_then(|v| serde_json::from_str(v).ok());
    let recorded_reasoning = config
        .pointer("/body_template/chat_template_kwargs/enable_thinking")
        .or_else(|| {
            extra_body
                .as_ref()?
                .pointer("/chat_template_kwargs/enable_thinking")
        })
        .and_then(Value::as_bool);
    if let (Some(recorded), Some(declared)) = (recorded_reasoning, opts.reasoning_enabled) {
        ensure!(
            recorded == declared,
            "declared reasoning setting conflicts with captured workload"
        );
    }
    let recorded_share = summary["cache_hit_share"]
        .as_f64()
        .filter(|v| (0.0..=1.0).contains(v));
    ensure!(
        recorded_share
            .zip(opts.cache_hit_share)
            .is_none_or(|(a, b)| a == b),
        "declared cache-hit share conflicts with captured workload"
    );
    Ok(json!({
        "run_id":run_id, "model":model, "concurrency":concurrency, "request_rate":request_rate,
        "isl_tokens":summary["isl_tokens"], "osl_tokens":summary["osl_tokens"],
        "dataset":config.get("dataset").or_else(||config.pointer("/modality/dataset")).or_else(|| config.pointer("/modality/prompts")).and_then(Value::as_str),
        "scenario":config.pointer("/common/scenario").or(config.get("scenario")).and_then(Value::as_str),
        "isl_target":config.pointer("/common/isl_target").or(config.get("isl_target")).and_then(Value::as_u64),
        "osl_target":config.pointer("/common/osl_target").or(config.get("osl_target")).and_then(Value::as_u64),
        "reasoning_enabled":recorded_reasoning.or(opts.reasoning_enabled),
        "reasoning_source":provenance(recorded_reasoning.is_some(),opts.reasoning_enabled.is_some()),
        "cache_hit_share":recorded_share.or(opts.cache_hit_share),
        "cache_hit_share_source":provenance(recorded_share.is_some(),opts.cache_hit_share.is_some()),
        "engine":{"name":sut["runtime"]["name"],"version":sut["runtime"]["version"]},
        "hardware":{"gpu":sut["gpu"],"cpu":sut["cpu"],"memory_gb":sut["memory_gb"]},
    }))
}

fn provenance(captured: bool, declared: bool) -> &'static str {
    if captured {
        "captured"
    } else if declared {
        "operator_declared"
    } else {
        "unknown"
    }
}

fn distribution(values: &[f64], unit: &str, definition: &str, include_cdf: bool) -> Value {
    let sorted = sort_finite(values.iter().copied());
    let mut result = json!(DistSummary::from_values(&sorted));
    result["definition"] = json!(definition);
    result["unit"] = json!(unit);
    if include_cdf {
        // A tied group contributes one ECDF step at its rightmost rank.
        let cdf: Vec<_> = sorted
            .iter()
            .enumerate()
            .filter(|(i, t)| sorted.get(i + 1) != Some(*t))
            .map(|(i, t)| json!({"seconds":t,"fraction":(i+1) as f64/sorted.len() as f64}))
            .collect();
        result["cdf"] = json!(cdf);
    }
    result
}

#[derive(Default)]
struct Samples {
    ttft: Vec<f64>,
    first_any: Vec<f64>,
    answer: Vec<f64>,
    tpot: Vec<f64>,
    itl: Vec<f64>,
    latency: Vec<f64>,
    including: Vec<f64>,
    excluding: Vec<f64>,
    synthetic: Vec<f64>,
    speeds: Vec<Value>,
    meeting: usize,
    covered: usize,
}

fn seconds(row: &Value, key: &str) -> Option<f64> {
    row[key].as_f64().filter(|s| s.is_finite() && *s >= 0.0)
}

fn within(value: Option<f64>, bound: Option<f64>) -> bool {
    bound.is_none_or(|max| value.is_some_and(|v| v <= max))
}

impl Samples {
    fn observe(&mut self, row: &Value, opts: &PointOptions) -> Result<()> {
        let success = row["error"].is_null();
        let completed = success
            || matches!(
                row["outcome"].as_str(),
                Some("reasoning_truncated" | "no_output_token")
            );
        let ttft = seconds(row, "ttft_s");
        if completed {
            self.ttft.extend(ttft);
        }
        self.answer.extend(seconds(row, "ttft_visible_answer_s"));
        let observed_ttft = (row["ttft_source"] == "stream").then_some(ttft).flatten();
        self.first_any.extend(
            [
                seconds(row, "ttft_first_any_s"),
                seconds(row, "first_reasoning_s"),
                observed_ttft,
            ]
            .into_iter()
            .flatten()
            .reduce(f64::min),
        );
        if !success {
            return Ok(());
        }
        let latency = seconds(row, "latency_s")
            .context("successful request lacks a nonnegative latency_s")?;
        self.latency.push(latency);
        // Strategic rows additionally stamp admission queue time in latency_s.
        // Streaming clocks and token rates start at actual send.
        let service = seconds(row, "service_latency_s").unwrap_or(latency);
        let tokens = row["completion_tokens"].as_u64().filter(|_| {
            row["usage_missing"] != true && row["usage_completion_tokens_present"] != false
        });
        let including = tokens.and_then(|n| crate::measurement::user_tps(true, service, n));
        let tpot = tokens.and_then(|n| crate::measurement::tpot_s(service, ttft, n));
        let excluding = tpot.map(f64::recip);
        let synthetic = if opts.output_tokens == 1 {
            ttft
        } else {
            ttft.zip(tpot)
                .map(|(t, p)| t + (opts.output_tokens - 1) as f64 * p)
        };
        self.including.extend(including);
        self.excluding.extend(excluding);
        self.synthetic.extend(synthetic);
        self.tpot.extend(tpot);
        self.speeds
            .push(json!({"seq":row["seq"], "including_ttft_tps":including,
            "excluding_ttft_tps":excluding,"synthetic_e2e_s":synthetic}));
        let itl = row["itl_s"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|v| {
                v.as_f64()
                    .filter(|t| *t >= 0.0)
                    .context("invalid inter-token interval")
            })
            .collect::<Result<Vec<_>>>()?;
        let request_itl = percentile_type7(&sort_finite(itl.iter().copied()), opts.percentile);
        self.itl.extend(itl);
        let covered = (opts.ttft_s.is_none() || ttft.is_some())
            && (opts.tpot_s.is_none() || tpot.is_some())
            && (opts.itl_s.is_none() || request_itl.is_some());
        self.covered += usize::from(covered);
        self.meeting += usize::from(
            within(ttft, opts.ttft_s)
                && within(tpot, opts.tpot_s)
                && within(request_itl, opts.itl_s),
        );
        Ok(())
    }
}

impl Samples {
    fn latencies(&self) -> Value {
        json!({
            "ttft_s":distribution(&self.ttft,"s","Send to headline first token on a completed response; request.v5 uses the first reasoning or visible token, including configured fallback timing.",true),
            "ttft_first_any_s":distribution(&self.first_any,"s","Send to first observed reasoning or visible token; excludes HTTP-header approximations.",true),
            "ttft_visible_answer_s":distribution(&self.answer,"s","Send to first visible answer token; excludes reasoning-only output.",true),
            "tpot_s":distribution(&self.tpot,"s/token","Successful requests with at least two reported completion tokens: (send-to-completion seconds minus TTFT)/(completion tokens minus one). Completion tokens include reported reasoning.",true),
            "itl_s":distribution(&self.itl,"s","Pooled intervals between consecutive visible output chunks on successful requests; excludes TTFT and reasoning-only chunks. A chunk may contain multiple tokens.",true),
            "latency_s":distribution(&self.latency,"s","Successful request end-to-end seconds including TTFT; strategic end-to-end measurements include admission queue time.",true),
        })
    }

    fn output_speed(&self, options: &PointOptions) -> Value {
        let mean_tpot = crate::stats::mean(&self.tpot);
        json!({
            "definition":"Per measured successful request, using server-reported completion tokens (including reasoning). Missing usage and zero-duration rates are unavailable.",
            "requests":self.speeds, "output_tokens":options.output_tokens,
            "including_ttft_tps":distribution(&self.including,"tokens/s","Reported completion tokens divided by send-to-completion seconds, including TTFT.",false),
            "excluding_ttft_tps":distribution(&self.excluding,"tokens/s","Reciprocal TPOT: (completion tokens minus one) divided by post-TTFT seconds.",false),
            "synthetic_e2e_s":distribution(&self.synthetic,"s","Projected duration for N output tokens: TTFT + (N - 1) times the request TPOT.",false),
            "interactivity_tps":mean_tpot.filter(|p| *p > 0.0).map(f64::recip),
            "interactivity_definition":"Tokens/s per user is the reciprocal of the arithmetic mean of eligible request TPOT values."
        })
    }

    fn goodput(&self, opts: &PointOptions, summary: &Value, attempts: usize) -> Value {
        let configured = opts.ttft_s.is_some() || opts.tpot_s.is_some() || opts.itl_s.is_some();
        let percentile = |values: &[f64]| {
            percentile_type7(&sort_finite(values.iter().copied()), opts.percentile)
        };
        let measured = [
            percentile(&self.ttft),
            percentile(&self.tpot),
            percentile(&self.itl),
        ];
        let qualifies = configured
            && attempts != 0
            && self.covered == attempts
            && summary["partial"] != true
            && within(measured[0], opts.ttft_s)
            && within(measured[1], opts.tpot_s)
            && within(measured[2], opts.itl_s);
        json!({
            "definition":"A complete load point qualifies when all attempted requests succeeded and have every constrained observation, and each constrained type-7 percentile meets its inclusive limit. ITL uses pooled intervals for the point and per-request interval percentiles for the share. Qualified rates use the original measured window.",
            "percentile":opts.percentile, "limits_s":{"ttft":opts.ttft_s,"tpot":opts.tpot_s,"itl":opts.itl_s},
            "observed_s":{"ttft":measured[0],"tpot":measured[1],"itl":measured[2]},
            "qualifies":configured.then_some(qualifies),"attempted":attempts,
            "share_meeting_slo":(configured && attempts>0).then(||self.meeting as f64/attempts as f64),
            "requests_per_second":qualifies.then(||&summary["requests_per_second"]),
            "output_tokens_per_second":qualifies.then(||&summary["completion_tokens_per_second"])
        })
    }
}

/// Prefix-cache hit tokens divided by queried tokens during a measured window.
/// Both counters must cover the boundaries for every captured engine/label set.
pub fn recorded_cache_hit_share(rows: &[Value], id: &str, stage: Option<f64>) -> Option<f64> {
    let window = super::efficiency::window(rows, id, stage)?;
    let mut series: BTreeMap<(String, String), [BTreeMap<u64, f64>; 2]> = BTreeMap::new();
    for row in rows
        .iter()
        .filter(|r| r["kind"] == "telemetry" && r["run_id"] == id)
    {
        let slot = match row["metric"].as_str() {
            Some("vllm:prefix_cache_hits_total") => 0,
            Some("vllm:prefix_cache_queries_total") => 1,
            _ => continue,
        };
        let key = (row["src"].as_str()?.to_owned(), row["labels"].to_string());
        let t = row["t_ns"].as_u64()?;
        let value = row["value"].as_f64().filter(|v| *v >= 0.)?;
        if series.entry(key).or_default()[slot]
            .insert(t, value)
            .is_some_and(|other| other != value)
        {
            return None;
        }
    }
    let mut totals = [0.; 2];
    for pair in series.values() {
        let mut delta = [0.; 2];
        for (i, samples) in pair.iter().enumerate() {
            let start = super::efficiency::at(samples, window.start)?;
            let end = super::efficiency::at(samples, window.end)?;
            let mut previous = start;
            for &value in samples
                .range(window.start..=window.end)
                .map(|(_, v)| v)
                .chain(std::iter::once(&end))
            {
                if value < previous {
                    return None;
                }
                previous = value;
            }
            delta[i] = end - start;
        }
        if delta[0] > delta[1] {
            return None;
        }
        totals[0] += delta[0];
        totals[1] += delta[1];
    }
    (totals[1] > 0.)
        .then(|| totals[0] / totals[1])
        .filter(|v| v.is_finite())
}

/// Build workload context and metrics for one run or one stage of a sweep.
pub fn point(summary: &Value, requests: &[Value], options: &PointOptions) -> Result<Value> {
    options.validate()?;
    let context = workload_context(summary, options)?;
    let mut samples = Samples::default();
    let mut attempts = 0;
    for request in requests.iter().filter(|r| r["phase"] == "measure") {
        ensure!(
            request["run_id"].is_null() || request["run_id"] == context["run_id"],
            "request and summary run IDs differ"
        );
        samples.observe(request, options)?;
        attempts += 1;
    }
    ensure!(attempts > 0, "analytics requires measured request rows");
    if let Some(expected) = summary["attempted"].as_u64() {
        ensure!(
            attempts as u64 == expected,
            "request count does not match summary"
        );
    }
    Ok(
        json!({"context":context,"latency":samples.latencies(),"output_speed":samples.output_speed(options),"goodput":samples.goodput(options,summary,attempts)}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (Value, Vec<Value>) {
        let summary = json!({"config":{"run_id":"r","effective_max_concurrency":2,"common":{"scenario":"fixture","isl_target":12},
            "body_template":{"model":"demo","chat_template_kwargs":{"enable_thinking":true}}},"sut":{"runtime":{"name":"engine","version":"1"},"gpu":{"count":2,"model":"test"}},
            "isl_tokens":{"n":2,"p50":12},"osl_tokens":{"n":2,"p50":5},"requests_per_second":0.5,"completion_tokens_per_second":2.5,"attempted":2});
        let measured = json!({"run_id":"r","phase":"measure","seq":1,"ttft_s":1,"ttft_source":"stream","first_reasoning_s":1,
            "ttft_visible_answer_s":2,"latency_s":3,"completion_tokens":5,"itl_s":[0.5,0.5],"error":null});
        let mut second = measured.clone();
        second["seq"] = json!(2);
        second["latency_s"] = json!(5);
        second["ttft_s"] = json!(3);
        second["first_reasoning_s"] = json!(3);
        second["ttft_visible_answer_s"] = json!(4);
        second["itl_s"] = json!([1.5]);
        let mut warmup = measured.clone();
        warmup["phase"] = json!("warmup");
        warmup["latency_s"] = json!(50);
        (summary, vec![measured, warmup, second])
    }

    fn close(actual: &Value, expected: f64) {
        let value = actual.as_f64().unwrap();
        assert!(
            (value - expected).abs() < 1e-9,
            "{value} differs from {expected}"
        );
    }

    #[test]
    fn distribution_uses_visible_answer_timing_and_right_continuous_ecdf() {
        let (summary, rows) = fixture();
        let p = point(&summary, &rows, &PointOptions::default()).unwrap();
        let l = &p["latency"];
        close(&l["ttft_s"]["p50"], 2.);
        close(&l["ttft_s"]["p90"], 2.8);
        close(&l["ttft_s"]["p95"], 2.9);
        close(&l["ttft_s"]["p99"], 2.98);
        close(&l["ttft_s"]["max"], 3.);
        close(&l["ttft_visible_answer_s"]["p50"], 3.);
        close(&l["ttft_first_any_s"]["p50"], 2.);
        close(&l["latency_s"]["p50"], 4.);
        close(&l["tpot_s"]["avg"], 0.5);
        let cdf = l["itl_s"]["cdf"].as_array().unwrap();
        assert_eq!(cdf.len(), 2);
        close(&cdf[0]["seconds"], 0.5);
        close(&cdf[0]["fraction"], 2. / 3.);
        close(&cdf[1]["seconds"], 1.5);
        close(&cdf[1]["fraction"], 1.);
    }

    #[test]
    fn qualifies_sustained_rates_and_counts_individual_compliance() {
        let (summary, rows) = fixture();
        let opts = PointOptions {
            percentile: 50.,
            ttft_s: Some(2.),
            tpot_s: Some(0.5),
            ..Default::default()
        };
        let p = point(&summary, &rows, &opts).unwrap();
        let g = &p["goodput"];
        assert_eq!(g["qualifies"], true);
        close(&g["share_meeting_slo"], 0.5);
        close(&g["requests_per_second"], 0.5);
        close(&g["output_tokens_per_second"], 2.5);
        let p = point(
            &summary,
            &rows,
            &PointOptions {
                percentile: 99.,
                ..opts
            },
        )
        .unwrap();
        assert_eq!(p["goodput"]["qualifies"], false);
        assert!(p["goodput"]["requests_per_second"].is_null());
        let p = point(
            &summary,
            &rows,
            &PointOptions {
                itl_s: Some(1.),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(p["goodput"]["qualifies"], false);
        close(&p["goodput"]["share_meeting_slo"], 0.5);
        let mut partial = summary;
        partial["partial"] = true.into();
        assert_eq!(
            point(&partial, &rows, &opts).unwrap()["goodput"]["qualifies"],
            false
        );
    }

    #[test]
    fn speeds_use_per_request_token_counts_and_predict_remaining_tokens() {
        let (summary, rows) = fixture();
        let p = point(&summary, &rows, &PointOptions::default()).unwrap();
        let o = &p["output_speed"];
        assert_eq!(o["requests"].as_array().unwrap().len(), 2);
        close(&o["requests"][0]["including_ttft_tps"], 5. / 3.);
        close(&o["requests"][1]["including_ttft_tps"], 1.);
        close(&o["requests"][0]["excluding_ttft_tps"], 2.);
        close(&o["interactivity_tps"], 2.);
        close(&o["requests"][0]["synthetic_e2e_s"], 250.5);
        close(&o["requests"][1]["synthetic_e2e_s"], 252.5);
        let p = point(
            &summary,
            &rows,
            &PointOptions {
                output_tokens: 3,
                ..Default::default()
            },
        )
        .unwrap();
        close(&p["output_speed"]["requests"][0]["synthetic_e2e_s"], 2.);
    }

    #[test]
    fn strategic_queue_time_and_single_token_projections_use_distinct_clocks() {
        let (summary, mut rows) = fixture();
        rows[0]["service_latency_s"] = 3.into();
        rows[0]["latency_s"] = 8.into();
        rows[2]["completion_tokens"] = 1.into();
        let p = point(
            &summary,
            &rows,
            &PointOptions {
                output_tokens: 1,
                ..Default::default()
            },
        )
        .unwrap();
        close(&p["latency"]["latency_s"]["max"], 8.);
        close(
            &p["output_speed"]["requests"][0]["including_ttft_tps"],
            5. / 3.,
        );
        close(&p["output_speed"]["requests"][0]["excluding_ttft_tps"], 2.);
        assert!(p["output_speed"]["requests"][1]["excluding_ttft_tps"].is_null());
        close(&p["output_speed"]["requests"][1]["synthetic_e2e_s"], 3.);
    }

    #[test]
    fn context_uses_recorded_configuration_and_explicit_optional_inputs() {
        let (mut summary, rows) = fixture();
        let opts = PointOptions {
            cache_hit_share: Some(0.25),
            ..Default::default()
        };
        let p = point(&summary, &rows, &opts).unwrap();
        let c = &p["context"];
        assert_eq!(c["model"], "demo");
        assert_eq!(c["concurrency"], 2);
        assert_eq!(c["reasoning_enabled"], true);
        assert_eq!(c["engine"]["version"], "1");
        assert_eq!(c["hardware"]["gpu"]["count"], 2);
        assert_eq!(c["scenario"], "fixture");
        assert_eq!(c["isl_target"], 12);
        close(&c["cache_hit_share"], 0.25);
        assert_eq!(c["cache_hit_share_source"], "operator_declared");
        assert!(point(
            &summary,
            &rows,
            &PointOptions {
                reasoning_enabled: Some(false),
                ..Default::default()
            }
        )
        .is_err());
        assert!(point(
            &summary,
            &rows,
            &PointOptions {
                cache_hit_share: Some(1.1),
                ..Default::default()
            }
        )
        .is_err());
        summary["config"]["body_template"]["model"] = Value::Null;
        assert!(point(&summary, &rows, &opts).is_err());
    }

    #[test]
    fn cache_hit_context_uses_paired_counters_only_with_boundary_coverage() {
        let mut rows = vec![
            json!({"run_id":"r","kind":"stage","stage":1,"phase":"measure","t_start_ns":10,"t_end_ns":20}),
        ];
        for (metric, baseline, slope) in [
            ("vllm:prefix_cache_hits_total", 100., 1.),
            ("vllm:prefix_cache_queries_total", 1000., 4.),
        ] {
            for t in [0, 10, 30] {
                rows.push(
                    json!({"run_id":"r","kind":"telemetry","src":"engine","metric":metric,
                    "t_ns":t,"labels":{"model_name":"demo"},"value":baseline+slope*f64::from(t)}),
                );
            }
        }
        assert_eq!(recorded_cache_hit_share(&rows, "r", Some(1.)), Some(0.25));
        assert_eq!(recorded_cache_hit_share(&rows, "r", Some(2.)), None);
        let mut reset = rows[2].clone();
        reset["t_ns"] = 15.into();
        reset["value"] = 1.into();
        rows.push(reset);
        assert_eq!(recorded_cache_hit_share(&rows, "r", None), None);
        rows.pop();
        rows.pop(); // remove final query observation: missing end boundary
        assert_eq!(recorded_cache_hit_share(&rows, "r", None), None);
    }

    #[test]
    fn missing_tokens_and_errors_keep_coverage_visible() {
        let (summary, mut rows) = fixture();
        rows[0]["usage_missing"] = true.into();
        rows[2]["error"] = json!({"kind":"reasoning_truncated"});
        rows[2]["outcome"] = json!("reasoning_truncated");
        let p = point(
            &summary,
            &rows,
            &PointOptions {
                tpot_s: Some(1.),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(p["latency"]["ttft_s"]["n"], 2);
        assert_eq!(p["output_speed"]["excluding_ttft_tps"]["n"], 0);
        close(&p["goodput"]["share_meeting_slo"], 0.);
        assert_eq!(p["goodput"]["qualifies"], false);
    }
}
