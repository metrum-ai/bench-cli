// Copyright (c) 2026 Metrum AI, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Compare library-computed observations from benchmark runs and sweeps.

use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};

const INTERACTIVITY: &str = "/output_speed/interactivity_tps";
const THROUGHPUT: &str = "/normalization/output_tokens_per_second_per_gpu";
const SLO_REQUESTS: &str = "/goodput/requests_per_second";
const SLO_TOKENS: &str = "/goodput/output_tokens_per_second";
const LATENCIES: [&str; 6] = [
    "ttft_s",
    "ttft_first_any_s",
    "ttft_visible_answer_s",
    "tpot_s",
    "itl_s",
    "latency_s",
];
const QUANTILES: [&str; 6] = ["p50", "p90", "p95", "p99", "max", "n"];

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ComparisonOptions {
    /// Reference configuration label; the first observation supplies the default.
    pub baseline: Option<String>,
    /// JSON Pointer to a numeric point metric.
    pub leaderboard_metric: Option<String>,
    pub ascending: bool,
    /// Inclusive numeric bounds. All filters must match.
    pub filters: Vec<MetricFilter>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MetricFilter {
    pub metric: String,
    pub min: Option<f64>,
    pub max: Option<f64>,
}

#[derive(Clone, Copy)]
struct Point<'a> {
    data: &'a Value,
    context: &'a Value,
    run_id: &'a str,
    group: &'a str,
    load: f64,
    axis: &'static str,
}

impl<'a> Point<'a> {
    fn parse(data: &'a Value) -> Result<Self> {
        let context = data
            .get("context")
            .filter(|value| value.is_object())
            .context("point requires workload context")?;
        let run_id = data["run_id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .context("point requires a run_id")?;
        let group = data["group"]
            .as_str()
            .filter(|s| !s.is_empty())
            .context("point requires a configuration group")?;
        let load = data["load"]
            .as_f64()
            .filter(|v| v.is_finite() && *v > 0.0)
            .context("point requires a positive load")?;
        ensure!(
            context["run_id"].as_str() == Some(run_id),
            "point run_id differs from its workload context"
        );
        let (axis, observed_load) = if let Some(rate) = context["request_rate"].as_f64() {
            ("request_rate", rate)
        } else {
            (
                "concurrency",
                context["concurrency"]
                    .as_f64()
                    .context("workload context requires request_rate or concurrency")?,
            )
        };
        ensure!(
            load == observed_load,
            "point load differs from its workload context"
        );
        Ok(Self {
            data,
            context,
            run_id,
            group,
            load,
            axis,
        })
    }

    fn entry(&self) -> Value {
        json!({"run_id":self.run_id,"group":self.group,"load":self.load,"load_axis":self.axis,"context":self.context})
    }

    fn value(&self, metric: &str) -> Option<f64> {
        self.data
            .pointer(metric)?
            .as_f64()
            .filter(|v| v.is_finite())
    }
}

fn frontier(points: &[Point<'_>]) -> Vec<Value> {
    let candidates: Vec<_> = points
        .iter()
        .filter(|p| p.axis == "concurrency")
        .filter_map(|p| Some((p, p.value(INTERACTIVITY)?, p.value(THROUGHPUT)?)))
        .collect();
    let coordinates: Vec<_> = candidates.iter().map(|(_, x, y)| (*x, *y)).collect();
    let optimal = crate::strategic::throughput_interactivity_frontier(&coordinates);
    candidates
        .into_iter()
        .zip(optimal)
        .map(|((point, x, y), optimal)| {
            let mut entry = point.entry();
            entry["tokens_per_second_per_user"] = json!(x);
            entry["output_tokens_per_second_per_gpu"] = json!(y);
            entry["pareto_optimal"] = optimal.into();
            entry
        })
        .collect()
}

fn goodput(points: &[Point<'_>]) -> Value {
    let mut series = Vec::new();
    let mut max_requests = None;
    let mut max_tokens = None;
    for point in points {
        let mut row = point.entry();
        row["qualifies"] = point.data["goodput"]["qualifies"].clone();
        row["share_meeting_slo"] = point.data["goodput"]["share_meeting_slo"].clone();
        row["requests_per_second"] = json!(point.value(SLO_REQUESTS));
        row["output_tokens_per_second"] = json!(point.value(SLO_TOKENS));
        row["tokens_per_second_per_user"] = json!(point.value(INTERACTIVITY));
        if row["qualifies"].as_bool() == Some(true) {
            if let Some(v) = point.value(SLO_REQUESTS) {
                max_requests = Some(max_requests.map_or(v, |best: f64| best.max(v)));
            }
            if let Some(v) = point.value(SLO_TOKENS) {
                max_tokens = Some(max_tokens.map_or(v, |best: f64| best.max(v)));
            }
        }
        series.push(row);
    }
    for row in &mut series {
        let qualifies = row["qualifies"].as_bool() == Some(true);
        row["max_request_throughput"] = json!(
            qualifies
                && max_requests.is_some()
                && row["requests_per_second"].as_f64() == max_requests
        );
        row["max_token_throughput"] = json!(
            qualifies
                && max_tokens.is_some()
                && row["output_tokens_per_second"].as_f64() == max_tokens
        );
    }
    json!(series)
}

fn load_latency(points: &[Point<'_>]) -> Vec<Value> {
    points
        .iter()
        .map(|p| {
            let mut entry = p.entry();
            for name in LATENCIES {
                let distribution = &p.data["latency"][name];
                entry[name] = Value::Object(
                    QUANTILES
                        .iter()
                        .filter_map(|key| {
                            Some(((*key).to_owned(), distribution.get(*key)?.clone()))
                        })
                        .collect(),
                );
            }
            entry
        })
        .collect()
}

fn metric_catalog(points: &[Point<'_>]) -> BTreeSet<String> {
    fn collect(value: &Value, path: &str, catalog: &mut BTreeSet<String>) {
        match value {
            Value::Object(object) => {
                for (name, child) in object {
                    let escaped = name.replace('~', "~0").replace('/', "~1");
                    collect(child, &format!("{path}/{escaped}"), catalog);
                }
            }
            Value::Number(_) | Value::Null => {
                catalog.insert(path.to_owned());
            }
            _ => (),
        }
    }
    let mut metrics = BTreeSet::new();
    for point in points {
        for field in [
            "concurrency",
            "request_rate",
            "isl_tokens",
            "osl_tokens",
            "cache_hit_share",
            "isl_target",
            "osl_target",
        ] {
            if let Some(value) = point.context.get(field) {
                collect(value, &format!("/context/{field}"), &mut metrics);
            }
        }
        for category in [
            "output_speed",
            "latency",
            "goodput",
            "normalization",
            "energy",
            "cost",
        ] {
            if let Some(data) = point.data.get(category).filter(|v| v.is_object()) {
                collect(data, &format!("/{category}"), &mut metrics);
            }
        }
    }
    metrics
}

fn leaderboard(
    points: &[Point<'_>],
    options: &ComparisonOptions,
    metrics: &BTreeSet<String>,
) -> Result<Vec<Value>> {
    let metric = options.leaderboard_metric.as_deref().unwrap_or(THROUGHPUT);
    ensure!(
        metrics.contains(metric),
        "unknown leaderboard metric {metric}"
    );
    for filter in &options.filters {
        ensure!(
            metrics.contains(&filter.metric),
            "unknown filter metric {}",
            filter.metric
        );
        ensure!(
            filter.min.is_some() || filter.max.is_some(),
            "filter requires a minimum or maximum"
        );
        ensure!(
            filter.min.zip(filter.max).is_none_or(|(lo, hi)| lo <= hi)
                && filter.min.is_none_or(f64::is_finite)
                && filter.max.is_none_or(f64::is_finite),
            "invalid filter bounds"
        );
    }
    let mut ranked: Vec<_> = points
        .iter()
        .filter(|p| {
            options.filters.iter().all(|f| {
                p.value(&f.metric).is_some_and(|v| {
                    f.min.is_none_or(|lo| v >= lo) && f.max.is_none_or(|hi| v <= hi)
                })
            })
        })
        .filter_map(|p| Some((p, p.value(metric)?)))
        .collect();
    ranked.sort_by(|(a, va), (b, vb)| {
        let order = if options.ascending {
            va.total_cmp(vb)
        } else {
            vb.total_cmp(va)
        };
        order
            .then_with(|| a.run_id.cmp(b.run_id))
            .then_with(|| a.load.total_cmp(&b.load))
    });
    Ok(ranked
        .into_iter()
        .map(|(p, v)| {
            let mut entry = p.entry();
            entry["metric"] = metric.into();
            entry["value"] = json!(v);
            entry["tokens_per_second_per_user"] = json!(p.value(INTERACTIVITY));
            entry
        })
        .collect())
}

fn comparable_workload(a: &Value, b: &Value) -> bool {
    [
        "scenario",
        "dataset",
        "isl_target",
        "osl_target",
        "reasoning_enabled",
    ]
    .iter()
    .all(|key| a.get(*key) == b.get(*key))
}

struct Repeats<'a> {
    points: Vec<Point<'a>>,
    ids: BTreeSet<&'a str>,
}

impl<'a> Repeats<'a> {
    fn add(&mut self, point: Point<'a>) -> Result<()> {
        ensure!(
            self.ids.insert(point.run_id),
            "duplicate run {} at load {} in {}",
            point.run_id,
            point.load,
            point.group
        );
        if let Some(first) = self.points.first() {
            let same_config = ["model", "engine", "hardware", "concurrency", "request_rate"]
                .iter()
                .all(|key| first.context.get(*key) == point.context.get(*key));
            ensure!(
                same_config && comparable_workload(first.context, point.context),
                "inconsistent repeat configuration or workload in {}",
                point.group
            );
        }
        self.points.push(point);
        Ok(())
    }

    fn contexts(&self) -> Vec<&Value> {
        self.points.iter().map(|point| point.context).collect()
    }

    fn samples(&self, metric: &str) -> Vec<f64> {
        self.points.iter().filter_map(|p| p.value(metric)).collect()
    }
}

fn workload_difference(base: &Repeats<'_>, candidate: &Repeats<'_>) -> Option<&'static str> {
    let reference = base.points[0].context;
    if !comparable_workload(reference, candidate.points[0].context) {
        return Some("different_workloads");
    }
    if reference["dataset"].as_str().is_some_and(|s| !s.is_empty())
        || (reference["isl_target"].is_number() && reference["osl_target"].is_number())
    {
        return None;
    }
    if reference["scenario"].as_str().is_none_or(str::is_empty) {
        return Some("unidentified_workload");
    }
    // Scenario names can describe several prompt and output lengths. In the
    // absence of a dataset or target lengths, require overlapping repeat ranges
    // for the observed median input and output lengths in that scenario.
    for metric in ["/context/isl_tokens/p50", "/context/osl_tokens/p50"] {
        let a = base.samples(metric);
        let b = candidate.samples(metric);
        if a.len() != base.points.len() || b.len() != candidate.points.len() {
            return Some("unidentified_workload");
        }
        let (a_min, a_max) = observed_range(&a);
        let (b_min, b_max) = observed_range(&b);
        if a_min > b_max || b_min > a_max {
            return Some("different_workloads");
        }
    }
    None
}

// Callers require a complete nonempty sample of finite values.
fn observed_range(values: &[f64]) -> (f64, f64) {
    values
        .iter()
        .fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), &v| {
            (lo.min(v), hi.max(v))
        })
}

fn delta(
    baseline: &[f64],
    candidate: &[f64],
    workload_status: Option<&str>,
    complete: bool,
) -> Option<Value> {
    let a = crate::stats::mean(baseline)?;
    let b = crate::stats::mean(candidate)?;
    let (change, percent) = super::change_from_baseline(b, a);
    let mut bounds = None;
    let mut verdict = None;
    let mut status = "within_repeat_noise";
    if let Some(reason) = workload_status {
        status = reason;
    } else if !complete {
        status = "incomplete_metric_coverage";
    } else if baseline.len() < 2 || candidate.len() < 2 {
        status = "insufficient_repeats";
    } else {
        let (a_min, a_max) = observed_range(baseline);
        let (b_min, b_max) = observed_range(candidate);
        let lo = b_min - a_max;
        let hi = b_max - a_min;
        bounds = Some([lo, hi]);
        if lo > 0.0 || hi < 0.0 {
            status = "outside_repeat_noise";
            verdict = Some(if lo > 0.0 { "higher" } else { "lower" });
        }
    }
    Some(
        json!({"baseline_mean":a,"candidate_mean":b,"delta":change,"delta_percent":percent,
        "baseline_repeats":baseline.len(),"candidate_repeats":candidate.len(),"delta_bounds":bounds,"status":status,"verdict":verdict}),
    )
}

fn comparisons(
    points: &[Point<'_>],
    baseline: &str,
    metrics: &BTreeSet<String>,
) -> Result<Vec<Value>> {
    let mut loads = BTreeMap::<(&str, u64), BTreeMap<&str, Repeats>>::new();
    let mut run_groups = BTreeMap::new();
    for &point in points {
        ensure!(
            run_groups
                .insert(point.run_id, point.group)
                .is_none_or(|previous| previous == point.group),
            "one run cannot be counted as independent configurations"
        );
        loads
            .entry((point.axis, point.load.to_bits()))
            .or_default()
            .entry(point.group)
            .or_insert_with(|| Repeats {
                points: vec![],
                ids: BTreeSet::new(),
            })
            .add(point)?;
    }
    let mut result = Vec::new();
    for ((axis, bits), groups) in loads {
        let Some(base) = groups.get(baseline) else {
            continue;
        };
        for (&group, candidate) in &groups {
            if group == baseline {
                continue;
            }
            let workload_status = workload_difference(base, candidate);
            let mut deltas = Map::new();
            for metric in metrics {
                let a = base.samples(metric);
                let b = candidate.samples(metric);
                let complete = a.len() == base.points.len() && b.len() == candidate.points.len();
                if let Some(d) = delta(&a, &b, workload_status, complete) {
                    deltas.insert(metric.clone(), d);
                }
            }
            result.push(json!({"baseline":baseline,"candidate":group,"load":f64::from_bits(bits),"load_axis":axis,
                "baseline_contexts":base.contexts(),"candidate_contexts":candidate.contexts(),"metrics":deltas}));
        }
    }
    Ok(result)
}

/// Join enriched per-run measurements without discarding context or treating load points as repeats.
pub fn summarize(points: &[Value], options: &ComparisonOptions) -> Result<Value> {
    let points = points
        .iter()
        .map(Point::parse)
        .collect::<Result<Vec<_>>>()?;
    let Some(first) = points.first() else {
        bail!("analytics requires at least one point")
    };
    let baseline = options.baseline.as_deref().unwrap_or(first.group);
    ensure!(
        points.iter().any(|p| p.group == baseline),
        "unknown baseline configuration {baseline}"
    );
    let mut points = points;
    points.sort_by(|a, b| {
        a.group
            .cmp(b.group)
            .then_with(|| a.axis.cmp(b.axis))
            .then_with(|| a.load.total_cmp(&b.load))
            .then_with(|| a.run_id.cmp(b.run_id))
    });
    let metrics = metric_catalog(&points);
    Ok(json!({
        "baseline":baseline,
        "frontier":frontier(&points),
        "goodput":goodput(&points),
        "load_latency":load_latency(&points),
        "leaderboard":leaderboard(&points,options,&metrics)?,
        "comparisons":comparisons(&points,baseline,&metrics)?,
        "definitions":{
            "frontier":"Observed concurrency-sweep points with reciprocal mean TPOT (tokens/s/user) and measured output tokens/s/GPU. A point is Pareto-optimal when no observed point is at least as high on both axes and strictly higher on one. Exact ties retain all run IDs.",
            "goodput":"At each measured load, report the share of requests meeting the specified SLOs. Among percentile-qualified points, mark every maximum sustained request-throughput and output-token-throughput point independently.",
            "load_latency":"Type-7 latency percentiles and maximum in seconds at the recorded concurrency or offered request rate. Sample count is per distribution.",
            "leaderboard":"Measured observations with a numeric sort metric passing every inclusive numeric filter, sorted by that metric. Metric paths are JSON Pointers into the point report.",
            "comparisons":"At the same load and load-axis, subtract the baseline repeat mean from the candidate repeat mean. For at least two complete independent runs per group, delta bounds are candidate minimum minus baseline maximum to candidate maximum minus baseline minimum. A direction requires the observed interval to exclude zero. These observed ranges are not confidence intervals. Differing or unidentified workloads have descriptive deltas only."
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn observation(id: &str, group: &str, load: u32, interactivity: f64, throughput: f64) -> Value {
        json!({
            "group":group,"run_id":id,"load":load,
            "context":{"run_id":id,"model":"fixture","dataset":"fixture","concurrency":load,
                "request_rate":null, "reasoning_enabled":false,
                "engine":{"name":"fixture","version":"1"},"hardware":{"gpu":{"count":2}}},
            "normalization":{"output_tokens_per_second_per_gpu":throughput},
            "output_speed":{"interactivity_tps":interactivity},
            "latency":{"ttft_s":{"p50":0.1,"p90":0.2,"p95":0.3,"p99":0.4,"max":0.5,"n":10}},
            "goodput":{"qualifies":true,"share_meeting_slo":0.9,"requests_per_second":3.0,
                "output_tokens_per_second":2.0*throughput},
        })
    }

    #[test]
    fn frontier_keeps_ties_and_both_tradeoffs() {
        let mut open_loop = observation("offered", "A", 10, 1000.0, 1000.0);
        open_loop["context"]["request_rate"] = json!(10);
        let points = [
            observation("a", "A", 1, 10.0, 20.0),
            observation("b", "A", 2, 8.0, 30.0),
            observation("c", "A", 3, 8.0, 25.0),
            observation("d", "B", 2, 8.0, 30.0),
            observation("e", "B", 4, 5.0, 15.0),
            open_loop,
        ];
        let report = summarize(&points, &ComparisonOptions::default()).unwrap();
        let frontier = report["frontier"].as_array().unwrap();
        assert_eq!(frontier.len(), 5);
        let optimal: BTreeSet<_> = frontier
            .iter()
            .filter(|p| p["pareto_optimal"] == true)
            .map(|p| p["run_id"].as_str().unwrap())
            .collect();
        assert_eq!(optimal, BTreeSet::from(["a", "b", "d"]));
        assert_eq!(frontier[0]["tokens_per_second_per_user"], 10.0);
        assert_eq!(frontier[0]["output_tokens_per_second_per_gpu"], 20.0);
    }

    #[test]
    fn qualified_maxima_and_load_latency_preserve_stage_context() {
        let a = observation("a", "A", 1, 10.0, 20.0);
        let mut b = observation("b", "A", 2, 8.0, 30.0);
        b["goodput"]["requests_per_second"] = json!(2);
        let mut c = observation("c", "A", 3, 5.0, 40.0);
        c["goodput"]["qualifies"] = json!(false);
        c["goodput"]["share_meeting_slo"] = json!(0.4);
        let report = summarize(&[c, b, a], &ComparisonOptions::default()).unwrap();
        let rows = report["goodput"].as_array().unwrap();
        assert_eq!(rows[0]["max_request_throughput"], true);
        assert_eq!(rows[0]["max_token_throughput"], false);
        assert_eq!(rows[1]["max_token_throughput"], true);
        assert_eq!(rows[1]["max_request_throughput"], false);
        assert_eq!(rows[2]["max_request_throughput"], false);
        assert_eq!(rows[2]["max_token_throughput"], false);
        assert_eq!(rows[2]["share_meeting_slo"], 0.4);
        let trace = &report["load_latency"][1];
        assert_eq!(trace["load"], 2.0);
        assert_eq!(trace["ttft_s"]["p99"], 0.4);
        assert_eq!(trace["context"]["run_id"], "b");
    }

    #[test]
    fn comparisons_refuse_noise_and_use_only_independent_complete_repeats() {
        let base = [
            observation("a1", "A", 1, 8.0, 10.0),
            observation("a2", "A", 1, 8.0, 12.0),
        ];
        let mut b = observation("b1", "B", 1, 8.0, 16.0);
        let mut c = observation("b2", "B", 1, 8.0, 18.0);
        let test = |b: &Value, c: &Value| {
            let r = summarize(
                &[base[0].clone(), base[1].clone(), b.clone(), c.clone()],
                &ComparisonOptions::default(),
            )
            .unwrap();
            r["comparisons"][0]["metrics"][THROUGHPUT].clone()
        };
        let d = test(&b, &c);
        assert_eq!(d["delta"], 6.0);
        assert_eq!(d["delta_bounds"], json!([4.0, 8.0]));
        assert_eq!(d["verdict"], "higher");
        b["normalization"]["output_tokens_per_second_per_gpu"] = json!(11);
        let d = test(&b, &c);
        assert_eq!(d["delta_bounds"], json!([-1.0, 8.0]));
        assert_eq!(d["verdict"], Value::Null);
        assert_eq!(d["status"], "within_repeat_noise");
        c["normalization"]["output_tokens_per_second_per_gpu"] = Value::Null;
        assert_eq!(test(&b, &c)["status"], "incomplete_metric_coverage");
        let r = summarize(&[base[0].clone(), b.clone()], &ComparisonOptions::default()).unwrap();
        assert_eq!(
            r["comparisons"][0]["metrics"][THROUGHPUT]["status"],
            "insufficient_repeats"
        );
        b["context"]["dataset"] = json!("different");
        c["context"]["dataset"] = json!("different");
        assert_eq!(test(&b, &c)["status"], "different_workloads");
    }

    #[test]
    fn leaderboard_filters_an_independent_metric_and_rejects_unknown_paths() {
        let points = [
            observation("a", "A", 1, 10.0, 20.0),
            observation("b", "A", 2, 8.0, 30.0),
            observation("c", "A", 3, 6.0, 40.0),
        ];
        let mut options = ComparisonOptions {
            leaderboard_metric: Some(INTERACTIVITY.into()),
            ascending: true,
            filters: vec![MetricFilter {
                metric: THROUGHPUT.into(),
                min: Some(20.0),
                max: Some(30.0),
            }],
            ..Default::default()
        };
        let report = summarize(&points, &options).unwrap();
        let ranked = report["leaderboard"].as_array().unwrap();
        assert_eq!(ranked.len(), 2);
        assert_eq!(ranked[0]["run_id"], "b");
        assert_eq!(ranked[1]["run_id"], "a");
        assert_eq!(ranked[0]["value"], 8.0);
        options.filters[0].metric = "/unknown".into();
        assert!(summarize(&points, &options).is_err());
    }

    #[test]
    fn scenario_only_verdict_requires_observed_length_coverage_and_overlap() {
        let mut points = vec![
            observation("a1", "A", 1, 6.0, 10.0),
            observation("a2", "A", 1, 6.0, 12.0),
            observation("b1", "B", 1, 8.0, 18.0),
            observation("b2", "B", 1, 8.0, 20.0),
        ];
        for point in &mut points {
            point["context"]["dataset"] = Value::Null;
            point["context"]["scenario"] = json!("chat");
        }
        let status = |points: &[Value]| {
            summarize(points, &ComparisonOptions::default()).unwrap()["comparisons"][0]["metrics"]
                [THROUGHPUT]["status"]
                .clone()
        };
        assert_eq!(status(&points), "unidentified_workload");
        for point in &mut points {
            point["context"]["isl_tokens"] = json!({"p50":128});
            point["context"]["osl_tokens"] = json!({"p50":64});
        }
        assert_eq!(status(&points), "outside_repeat_noise");
        for point in &mut points[2..] {
            point["context"]["isl_tokens"] = json!({"p50":512});
        }
        assert_eq!(status(&points), "different_workloads");
    }

    #[test]
    fn duplicate_runs_or_unstable_repeat_config_are_rejected() {
        let run = observation("a1", "A", 1, 10.0, 20.0);
        assert!(summarize(&[run.clone(), run.clone()], &ComparisonOptions::default()).is_err());
        let mut mislabeled = run.clone();
        mislabeled["group"] = json!("B");
        assert!(summarize(&[run.clone(), mislabeled], &ComparisonOptions::default()).is_err());
        let mut changed = observation("a2", "A", 1, 8.0, 15.0);
        changed["context"]["engine"]["version"] = json!("different");
        assert!(summarize(&[run, changed], &ComparisonOptions::default()).is_err());
    }
}
