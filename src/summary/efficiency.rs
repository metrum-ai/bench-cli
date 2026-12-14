// Copyright (c) 2026 Metrum AI, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Hardware normalization, measured-window board energy and explicit-price analytics.

use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pricing {
    pub gpu_hour_usd: Option<f64>,
    pub blend: Option<TokenPriceBlend>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TokenPriceBlend {
    pub input_usd_per_million: f64,
    pub output_usd_per_million: f64,
    pub cached_input_usd_per_million: Option<f64>,
    pub input_weight: f64,
    pub output_weight: f64,
    #[serde(default)]
    pub cached_input_weight: f64,
}

impl Pricing {
    fn validate(&self) -> Result<()> {
        ensure!(
            self.gpu_hour_usd.is_some() || self.blend.is_some(),
            "cost analytics require an explicit GPU-hour price or token price blend"
        );
        let nonnegative = |v: f64| v.is_finite() && v >= 0.0;
        if let Some(price) = self.gpu_hour_usd {
            ensure!(
                nonnegative(price),
                "GPU-hour price must be finite and nonnegative"
            );
        }
        if let Some(b) = &self.blend {
            ensure!(
                [
                    b.input_usd_per_million,
                    b.output_usd_per_million,
                    b.input_weight,
                    b.output_weight,
                    b.cached_input_weight
                ]
                .into_iter()
                .all(nonnegative)
                    && b.cached_input_usd_per_million.is_none_or(nonnegative),
                "token prices and weights must be finite and nonnegative"
            );
            let weight = b.input_weight + b.output_weight + b.cached_input_weight;
            ensure!(
                weight.is_finite() && weight > 0.0,
                "token blend requires positive total weight"
            );
            ensure!(
                b.cached_input_weight == 0.0 || b.cached_input_usd_per_million.is_some(),
                "a cached-input price is required for positive cached-input weight"
            );
        }
        Ok(())
    }
}

fn ratio(numerator: Option<f64>, denominator: Option<f64>) -> Option<f64> {
    let n = numerator?;
    let d = denominator?;
    let quotient = n / d;
    (d > 0.0 && quotient.is_finite()).then_some(quotient)
}

fn count(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str()?.parse().ok())
        .filter(|n| *n > 0)
}

fn launch_count(sut: &Value, flags: &[&str]) -> Option<u64> {
    let mut args = sut.pointer("/runtime/config")?.as_str()?.split_whitespace();
    while let Some(arg) = args.next() {
        let (flag, assigned) = arg
            .split_once('=')
            .map_or((arg, None), |(k, v)| (k, Some(v)));
        if flags.contains(&flag) {
            return assigned
                .or_else(|| args.next())?
                .parse::<u64>()
                .ok()
                .filter(|v| *v > 0);
        }
    }
    None
}

fn hardware(sut: &Value) -> (Option<u64>, Option<u64>) {
    let gpus = count(&sut["gpu"]["count"])
        .or_else(|| count(&sut["extra"]["tensor_parallel_size"]))
        .or_else(|| launch_count(sut, &["--tensor-parallel-size", "-tp"]));
    let nodes = count(&sut["extra"]["node_count"]).or_else(|| launch_count(sut, &["--nnodes"]));
    (gpus, nodes)
}

// Ranked hardware families follow the existing offline telemetry report. Avoid
// summing overlapping exporters, chassis power and board power.
const POWER: &[&str] = &[
    "all_smi_gpu_power_consumption_watts",
    "DCGM_FI_DEV_POWER_USAGE",
    "nvidia_smi_power_draw_watts",
    "nv_gpu_power_usage",
    "gpu_power_usage",
    "gpu_package_power",
    "hw_power",
];
const ENERGY: &[&str] = &[
    "all_smi_gpu_energy_hw_millijoules_total",
    "DCGM_FI_DEV_TOTAL_ENERGY_CONSUMPTION",
    "nvidia_smi_energy_joules_total",
    "nv_energy_consumption",
    "gpu_energy_consumed",
    "hw_energy",
];

type Samples = BTreeMap<u64, f64>;

pub(super) struct Window {
    pub(super) start: u64,
    pub(super) end: u64,
}

pub(super) fn window(rows: &[Value], id: &str, stage: Option<f64>) -> Option<Window> {
    let mut measured = rows.iter().filter(|r| {
        r["kind"] == "stage"
            && r["phase"] == "measure"
            && r["run_id"] == id
            && stage.is_none_or(|s| r["stage"].as_f64() == Some(s))
    });
    let r = measured.next()?;
    // A run-level token total cannot be assigned to an arbitrary sweep stage.
    if measured.next().is_some() {
        return None;
    }
    let start = r["t_start_ns"].as_u64()?;
    let end = r["t_end_ns"].as_u64()?;
    (start < end).then_some(Window { start, end })
}

pub(super) fn at(samples: &Samples, t: u64) -> Option<f64> {
    let (&before, &a) = samples.range(..=t).next_back()?;
    if before == t {
        return Some(a);
    }
    let (&after, &b) = samples.range(t..).next()?;
    Some(a + (b - a) * (t - before) as f64 / (after - before) as f64)
}

struct BoardSeries<'a> {
    metric: &'a str,
    devices: BTreeMap<String, Samples>,
}

fn collect<'a>(
    rows: &[&Value],
    families: &'a [&'a str],
    gpu_count: Option<u64>,
    window: &Window,
    intervals: &BTreeMap<&str, u64>,
) -> Option<BoardSeries<'a>> {
    let metric = *families.iter().find(|m| {
        rows.iter().any(|r| {
            r["metric"].as_str() == Some(**m)
                && r["t_ns"]
                    .as_u64()
                    .is_some_and(|t| (window.start..=window.end).contains(&t))
        })
    })?;
    let mut devices: BTreeMap<String, (String, Samples)> = BTreeMap::new();
    for row in rows.iter().filter(|r| r["metric"] == metric) {
        let (t, v) = (row["t_ns"].as_u64()?, row["value"].as_f64()?);
        if !v.is_finite() || v < 0.0 {
            return None;
        }
        let unit = row["unit"].as_str();
        let v = if ENERGY.contains(&metric) {
            if unit == Some("mJ")
                || (row["raw"].is_null()
                    && (metric.contains("millijoul")
                        || metric == "DCGM_FI_DEV_TOTAL_ENERGY_CONSUMPTION"))
            {
                v * 0.001
            } else if unit == Some("J") || unit == Some("1") || unit.is_none() {
                v
            } else {
                return None;
            }
        } else if unit == Some("W") || unit == Some("1") || unit.is_none() {
            v
        } else {
            return None;
        };
        let src = row["src"].as_str()?;
        let labels = &row["labels"];
        let board = ["gpu_uuid", "UUID", "uuid"]
            .iter()
            .find_map(|k| labels[*k].as_str())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("{src}:{labels}"));
        let (source, series) = devices
            .entry(board)
            .or_insert_with(|| (src.to_owned(), Samples::new()));
        // Duplicate exporters for one GPU UUID make its source ambiguous.
        if source != src {
            return None;
        }
        if series.insert(t, v).is_some_and(|old| old != v) {
            return None;
        }
    }
    if gpu_count.is_some_and(|n| n != devices.len() as u64) {
        return None;
    }
    for (source, samples) in devices.values_mut() {
        let mut inside = samples.range(window.start..=window.end);
        let (&first, &first_value) = inside.next()?;
        // A worker can finish before the next periodic scrape. Extend board
        // gauges by at most the source's declared scrape interval. Counters
        // require bracketing observations to support a measured-window delta.
        if POWER.contains(&metric) {
            let interval = intervals.get(source.as_str()).copied().unwrap_or(0);
            let (&last, &last_value) = inside.next_back().unwrap_or((&first, &first_value));
            if samples.first_key_value()?.0 == &first && first - window.start <= interval {
                samples.insert(window.start, first_value);
            }
            if samples.last_key_value()?.0 == &last && window.end - last <= interval {
                samples.insert(window.end, last_value);
            }
        }
    }
    Some(BoardSeries {
        metric,
        devices: devices.into_iter().map(|(k, (_, s))| (k, s)).collect(),
    })
}

fn power_trace(boards: &BoardSeries<'_>, window: &Window) -> Vec<(u64, f64)> {
    let times: BTreeSet<u64> = boards
        .devices
        .values()
        .flat_map(|s| s.keys().copied())
        .filter(|t| *t >= window.start && *t <= window.end)
        .chain([window.start, window.end])
        .collect();
    times
        .into_iter()
        .filter_map(|t| {
            let sum = boards
                .devices
                .values()
                .map(|s| at(s, t))
                .sum::<Option<f64>>()?;
            Some((t, sum))
        })
        .collect()
}

fn counter_energy(boards: &BoardSeries<'_>, w: &Window) -> Option<f64> {
    boards
        .devices
        .values()
        .map(|s| {
            let a = at(s, w.start)?;
            let b = at(s, w.end)?;
            let mut prev = a;
            for curr in s.range(w.start..w.end).map(|(_, v)| *v).chain([b]) {
                // A reset loses energy accrued between the last sample and reset.
                if curr < prev {
                    return None;
                }
                prev = curr;
            }
            Some(b - a)
        })
        .sum()
}

fn energy(
    summary: &Value,
    rows: &[Value],
    stage: Option<f64>,
    gpus: Option<u64>,
) -> (Value, Value) {
    let Some(id) = summary["config"]["run_id"]
        .as_str()
        .or(summary["run_id"].as_str())
    else {
        return (Value::Null, json!([]));
    };
    let Some(w) = window(rows, id, stage) else {
        return (Value::Null, json!([]));
    };
    // Keep the nearest measurements bracketing each boundary. Interpolate
    // at the edges; neither warmup time nor post-measure time is integrated.
    let intervals: BTreeMap<_, _> = rows
        .iter()
        .find(|r| r["kind"] == "run" && r["run_id"] == id)
        .and_then(|r| r["telemetry_sources"].as_array())
        .into_iter()
        .flatten()
        .filter_map(|src| {
            Some((
                src["name"].as_str()?,
                src["interval_ms"].as_u64()?.checked_mul(1_000_000)?,
            ))
        })
        .collect();
    let rows: Vec<_> = rows
        .iter()
        .filter(|r| r["run_id"] == id && r["kind"] == "telemetry")
        .collect();
    let power = collect(&rows, POWER, gpus, &w, &intervals);
    let counters = collect(&rows, ENERGY, gpus, &w, &intervals);
    let trace = power
        .as_ref()
        .map(|p| power_trace(p, &w))
        .unwrap_or_default();
    let covered =
        trace.first().is_some_and(|p| p.0 == w.start) && trace.last().is_some_and(|p| p.0 == w.end);
    let power_j = covered.then(|| {
        trace
            .windows(2)
            .map(|p| (p[0].1 + p[1].1) * 0.5 * ((p[1].0 - p[0].0) as f64 / 1e9))
            .sum::<f64>()
    });
    let counter_j = counters.as_ref().and_then(|c| counter_energy(c, &w));
    let joules = counter_j.or(power_j);
    let chart = Value::Array(
        trace
            .iter()
            .map(|(t, v)| json!({"t_ns":t,"power_watts":v}))
            .collect(),
    );
    if joules.is_none() && trace.is_empty() {
        return (Value::Null, chart);
    }
    let duration = (w.end - w.start) as f64 / 1e9;
    let output = summary["completion_tokens_total"].as_f64();
    let total = output
        .zip(summary["prompt_tokens_total"].as_f64())
        .map(|(a, b)| a + b);
    let avg = ratio(power_j.or(counter_j), Some(duration));
    let result = json!({
        "energy_metric":if counter_j.is_some(){counters.as_ref().map(|c|c.metric)}else{power.as_ref().map(|p|p.metric)},
        "power_metric":power.as_ref().map(|p|p.metric),
        "window_start_ns":w.start, "window_end_ns":w.end,
        "energy_joules":joules, "average_power_watts":avg,
        "peak_power_watts":covered.then(||trace.iter().map(|p|p.1).reduce(f64::max)).flatten(),
        "output_tokens_per_joule":ratio(output,joules), "total_tokens_per_joule":ratio(total,joules),
        "output_tokens_per_second_per_watt":ratio(ratio(output,Some(duration)),avg),
        "total_tokens_per_second_per_watt":ratio(ratio(total,Some(duration)),avg),
        "joules_per_completed_request":ratio(joules,summary["successes"].as_f64()),
        "joules_per_million_output_tokens":ratio(joules,output).map(|v|v*1e6),
        "joules_per_million_total_tokens":ratio(joules,total).map(|v|v*1e6)
    });
    (result, chart)
}

pub fn analyze(
    summary: &Value,
    telemetry: &[Value],
    stage: Option<f64>,
    pricing: Option<&Pricing>,
) -> Result<Value> {
    let (gpus, nodes) = hardware(&summary["sut"]);
    let seconds = summary["window_seconds"].as_f64();
    let output = summary["completion_tokens_total"].as_f64();
    let total = output
        .zip(summary["prompt_tokens_total"].as_f64())
        .map(|(out, input)| out + input);
    let rate = ratio(output, seconds);
    let per_gpu = ratio(rate, gpus.map(|n| n as f64));
    let requests = summary["successes"].as_f64();
    let normalization = json!({
        "gpu_count":gpus, "node_count":nodes,
        "output_tokens_per_second":rate, "output_tokens_per_second_per_gpu":per_gpu,
        "output_tokens_per_second_per_node":ratio(rate,nodes.map(|n|n as f64)),
        "total_tokens_per_second":ratio(total,seconds),
        "total_tokens_per_second_per_gpu":ratio(ratio(total,seconds),gpus.map(|n|n as f64)),
        "total_tokens_per_second_per_node":ratio(ratio(total,seconds),nodes.map(|n|n as f64)),
        "completed_requests_per_second":ratio(requests,seconds),
        "completed_requests_per_second_per_gpu":ratio(ratio(requests,seconds),gpus.map(|n|n as f64)),
        "completed_requests_per_second_per_node":ratio(ratio(requests,seconds),nodes.map(|n|n as f64))
    });
    let cost = if let Some(p) = pricing {
        p.validate()?;
        let spent = p
            .gpu_hour_usd
            .zip(gpus)
            .zip(seconds)
            .map(|((price, g), s)| price * g as f64 * s / 3600.);
        let blended = p.blend.as_ref().map(|b| {
            let weight = b.input_weight + b.output_weight + b.cached_input_weight;
            b.input_weight / weight * b.input_usd_per_million
                + b.output_weight / weight * b.output_usd_per_million
                + b.cached_input_weight / weight * b.cached_input_usd_per_million.unwrap_or(0.)
        });
        json!({
            "pricing":p, "measured_gpu_cost_usd":spent,
            "usd_per_million_output_tokens":p.gpu_hour_usd.zip(per_gpu).and_then(|(price,r)|super::cost_per_million_output_tokens(price,r)),
            "output_tokens_per_dollar":ratio(output,spent), "total_tokens_per_dollar":ratio(total,spent),
            "usd_per_completed_request":ratio(spent,requests),
            "blended_usd_per_million_tokens":blended
        })
    } else {
        Value::Null
    };
    let (energy, trace) = energy(summary, telemetry, stage, gpus);
    Ok(
        json!({"normalization":normalization, "cost":cost, "energy":energy, "power_trace":trace,
        "definitions":{
            "normalization":"Reported successful output tokens (including reported reasoning tokens), input plus output tokens, or completed requests divided by the measured window in seconds. Per-GPU and per-node rates divide the aggregate by the declared counts. GPU count falls back to the declared tensor-parallel width. Missing counts yield null.",
            "energy":"GPU board energy over the selected measured stage only. Sum per-board hardware energy-counter deltas in joules or integrate aggregate board power by trapezoids. Interpolate observations at the stage boundaries; a board gauge may hold its nearest in-window reading for at most one declared scrape interval at either edge. Missing coverage or a reset makes the affected estimate unavailable. Average watts = integrated board power / measured seconds (counter joules / seconds if no complete power trace); peak watts = largest simultaneous board-power sum. Tokens/J uses measured joules; tokens/s/W uses the measured token rate divided by average watts. Joules/request or per million tokens divides energy by successful requests or reported token count and scales accordingly.",
            "power_trace":"JSON rows with monotonic run offset in nanoseconds (t_ns) and summed GPU board power in watts (power_watts). Sample times from different boards are aligned by linear interpolation. Only the measured stage is returned.",
            "cost":"Explicit USD per GPU-hour times GPU count and measured hours gives measured GPU cost. Cost per million output tokens = USD/GPU-hour / (output tokens/s/GPU × 3600) × 1e6. Tokens/dollar divides reported output or total tokens by measured GPU cost. Cost per completed request divides measured GPU cost by successes. Blended USD per million tokens is the weighted mean of supplied uncached input, output and cached-input prices; the three weights are non-overlapping token counts or ratios."
        }}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEC: u64 = 1_000_000_000;

    fn summary() -> Value {
        json!({"config":{"run_id":"a"}, "sut":{"gpu":{"count":2},"extra":{"node_count":"1"}},
            "window_seconds":2,"completion_tokens_total":100,"prompt_tokens_total":50,"successes":5})
    }

    fn row(metric: &str, device: &str, t: u64, value: f64) -> Value {
        json!({"kind":"telemetry","run_id":"a","src":"boards","metric":metric,"unit":if metric==POWER[0] {"W"} else {"J"},
            "labels":{"gpu_uuid":device},"t_ns":t*SEC,"value":value})
    }

    fn stage() -> Value {
        json!({"kind":"stage","run_id":"a","stage":0,"phase":"measure","t_start_ns":SEC,"t_end_ns":3*SEC})
    }

    #[test]
    fn normalizes_aggregate_tokens_and_requests_by_declared_topology() {
        let mut s = summary();
        let value = analyze(&s, &[], None, None).unwrap();
        let norm = &value["normalization"];
        assert_eq!(norm["output_tokens_per_second"], 50.);
        assert_eq!(norm["output_tokens_per_second_per_gpu"], 25.);
        assert_eq!(norm["total_tokens_per_second_per_gpu"], 37.5);
        assert_eq!(norm["completed_requests_per_second_per_node"], 2.5);
        s["sut"] =
            json!({"runtime":{"config":"vllm serve model --tensor-parallel-size=4 --nnodes 2"}});
        let v = analyze(&s, &[], None, None).unwrap();
        assert_eq!(v["normalization"]["output_tokens_per_second_per_gpu"], 12.5);
        assert_eq!(v["normalization"]["output_tokens_per_second_per_node"], 25.);
        s["sut"] = Value::Null;
        let v = analyze(&s, &[], None, None).unwrap();
        assert!(v["normalization"]["output_tokens_per_second_per_gpu"].is_null());
        assert!(v["normalization"]["output_tokens_per_second_per_node"].is_null());
        assert!(v["cost"].is_null());
    }

    #[test]
    fn clips_and_aligns_boards_before_integrating() {
        let mut rows = vec![stage()];
        for (gpu, samples) in [
            ("a", vec![(0, 0.), (2, 20.), (4, 40.)]),
            ("b", vec![(1, 20.), (3, 20.)]),
        ] {
            rows.extend(samples.into_iter().map(|(t, v)| row(POWER[0], gpu, t, v)));
        }
        rows.push(json!({"kind":"stage","run_id":"a","stage":0,"phase":"warmup","t_start_ns":0,"t_end_ns":SEC}));
        let v = analyze(&summary(), &rows, Some(0.), None).unwrap();
        // Board a contributes 10..30 W, board b 20 W; 40 W × 2 seconds.
        assert_eq!(
            v["power_trace"],
            json!([{"t_ns":SEC,"power_watts":30.},{"t_ns":2*SEC,"power_watts":40.},{"t_ns":3*SEC,"power_watts":50.}])
        );
        let e = &v["energy"];
        assert_eq!(e["energy_joules"], 80.);
        assert_eq!(e["average_power_watts"], 40.);
        assert_eq!(e["peak_power_watts"], 50.);
        assert_eq!(e["output_tokens_per_joule"], 1.25);
        assert_eq!(e["total_tokens_per_joule"], 1.875);
        assert_eq!(e["output_tokens_per_second_per_watt"], 1.25);
        assert_eq!(e["total_tokens_per_second_per_watt"], 1.875);
        assert_eq!(e["joules_per_completed_request"], 16.);
        assert_eq!(e["joules_per_million_output_tokens"], 800000.);
        assert_eq!(
            e["joules_per_million_total_tokens"].as_f64(),
            Some(80. / 150. * 1e6)
        );
        assert!(analyze(&summary(), &rows, Some(1.), None).unwrap()["energy"].is_null());
    }

    #[test]
    fn power_edges_hold_for_at_most_the_recorded_scrape_interval() {
        let mut s = summary();
        s["sut"]["gpu"]["count"] = json!(1);
        let mut rows = vec![
            stage(),
            row(POWER[0], "a", 1, 30.),
            row(POWER[0], "a", 2, 50.),
        ];
        rows.push(json!({"kind":"run","run_id":"a","telemetry_sources":[{"name":"boards","interval_ms":1000}]}));
        let e = analyze(&s, &rows, None, None).unwrap();
        assert_eq!(e["energy"]["energy_joules"], 90.);
        assert_eq!(e["energy"]["average_power_watts"], 45.);
        assert_eq!(e["power_trace"][2]["t_ns"], 3 * SEC);
        rows[3]["telemetry_sources"][0]["interval_ms"] = json!(500);
        let e = analyze(&s, &rows, None, None).unwrap();
        assert!(e["energy"]["energy_joules"].is_null());
        assert_eq!(e["power_trace"].as_array().unwrap().len(), 2);
        rows[0]["t_start_ns"] = json!(10 * SEC);
        rows[0]["t_end_ns"] = json!(12 * SEC);
        assert!(analyze(&s, &rows, None, None).unwrap()["energy"].is_null());
    }

    #[test]
    fn energy_only_readings_require_full_coverage_and_monotone_counters() {
        let mut rows = vec![stage()];
        for dev in ["a", "b"] {
            rows.push(row(ENERGY[0], dev, 1, 20_000.));
            rows.push(row(ENERGY[0], dev, 3, 30_000.));
        }
        let v = analyze(&summary(), &rows, None, None).unwrap();
        assert_eq!(v["energy"]["energy_joules"], 20.);
        assert_eq!(v["energy"]["average_power_watts"], 10.);
        assert!(v["energy"]["peak_power_watts"].is_null());
        assert_eq!(v["power_trace"], json!([]));
        rows[2]["value"] = json!(10.);
        assert!(analyze(&summary(), &rows, None, None).unwrap()["energy"].is_null());
        rows.pop();
        assert!(analyze(&summary(), &rows, None, None).unwrap()["energy"].is_null());
    }

    #[test]
    fn explicit_gpu_time_and_weighted_token_prices_have_distinct_denominators() {
        let p: Pricing = serde_json::from_value(json!({"gpu_hour_usd":3.6,"blend":{
            "input_usd_per_million":2,"output_usd_per_million":10,"cached_input_usd_per_million":1,
            "input_weight":2,"output_weight":1,"cached_input_weight":1}}))
        .unwrap();
        let v = analyze(&summary(), &[], None, Some(&p)).unwrap();
        let c = &v["cost"];
        assert_eq!(c["measured_gpu_cost_usd"], 0.004);
        assert_eq!(c["usd_per_million_output_tokens"], 40.);
        assert_eq!(c["usd_per_completed_request"], 0.0008);
        assert_eq!(c["output_tokens_per_dollar"], 25000.);
        assert_eq!(c["total_tokens_per_dollar"], 37500.);
        assert_eq!(c["blended_usd_per_million_tokens"], 3.75);
        for invalid in [
            json!({}),
            json!({"gpu_hour_usd":-1}),
            json!({"blend":{
            "input_usd_per_million":1,"output_usd_per_million":1,"input_weight":0,"output_weight":0,"cached_input_weight":1}}),
        ] {
            let p = serde_json::from_value(invalid).unwrap();
            assert!(analyze(&summary(), &[], None, Some(&p)).is_err());
        }
    }
}
