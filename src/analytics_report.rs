// Copyright (c) 2026 Metrum AI, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Assemble offline reports from the same measured rows for each client.

use crate::compare::analytics::{summarize, ComparisonOptions};
use crate::record::{SCHEMA_VERSION_REQUEST, SCHEMA_VERSION_SUMMARY};
use crate::strategic::{stage_window_seconds, BenchRecord};
use crate::summary::analytics::{point, PointOptions};
use crate::summary::efficiency::{analyze, Pricing};
use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use serde_json::{json, Value};

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

pub const VERSION: &str = "metrum-ai-bench-cli.analytics.v1";

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Options {
    pub point: PointOptions,
    pub comparison: ComparisonOptions,
    pub pricing: Option<Pricing>,
    pub include_cost: bool,
}

impl Options {
    fn validate(&self) -> Result<()> {
        ensure!(
            self.pricing.is_some()
                || (!self.include_cost
                    && !self
                        .comparison
                        .leaderboard_metric
                        .iter()
                        .chain(self.comparison.filters.iter().map(|f| &f.metric))
                        .any(|metric| metric.starts_with("/cost/"))),
            "cost requires an explicit price"
        );
        Ok(())
    }
}

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ContextOverrides {
    pub reasoning_enabled: Option<bool>,
    pub cache_hit_share: Option<f64>,
}

pub struct Dataset {
    pub context: ContextOverrides,
    pub summary: Value,
    pub requests: Vec<Value>,
    pub telemetry: Vec<Value>,
    pub group: String,
    pub stage: Option<f64>,
}

pub fn report(datasets: Vec<Dataset>, options: &Options) -> Result<Value> {
    options.validate()?;
    ensure!(!datasets.is_empty(), "at least one run is required");
    let mut points = Vec::new();
    let mut seen = BTreeSet::new();
    for mut data in datasets {
        let id = data
            .summary
            .pointer("/config/run_id")
            .and_then(Value::as_str)
            .context("missing run ID")?
            .to_owned();
        ensure!(
            seen.insert((id.to_owned(), data.stage.map(f64::to_bits))),
            "duplicate run and load point"
        );
        if let Some(share) =
            crate::summary::analytics::recorded_cache_hit_share(&data.telemetry, &id, data.stage)
        {
            data.summary["cache_hit_share"] = json!(share);
        }
        let mut point_options = options.point.clone();
        point_options.reasoning_enabled = data
            .context
            .reasoning_enabled
            .or(point_options.reasoning_enabled);
        point_options.cache_hit_share = data
            .context
            .cache_hit_share
            .or(point_options.cache_hit_share);
        let mut result = point(&data.summary, &data.requests, &point_options)?;
        let context = &result["context"];
        for path in [
            "/reasoning_enabled",
            "/cache_hit_share",
            "/engine/name",
            "/engine/version",
            "/isl_tokens/n",
            "/osl_tokens/n",
        ] {
            ensure!(
                context.pointer(path).is_some_and(|value| !value.is_null()),
                "missing workload context {path} for run {id}"
            );
        }
        ensure!(
            context
                .pointer("/hardware/gpu/model")
                .and_then(Value::as_str)
                .is_some_and(|model| !model.is_empty())
                || context
                    .pointer("/hardware/cpu")
                    .and_then(Value::as_str)
                    .is_some_and(|model| !model.is_empty()),
            "missing SUT hardware for run {id}"
        );
        let efficiency = analyze(
            &data.summary,
            &data.telemetry,
            data.stage,
            options.pricing.as_ref(),
        )?;
        let object = result.as_object_mut().context("expected point metrics")?;
        object.extend(
            efficiency
                .as_object()
                .context("expected efficiency metrics")?
                .clone(),
        );
        result["run_id"] = json!(id);
        result["group"] = json!(data.group);
        result["load"] = data.stage.map_or_else(
            || {
                data.summary
                    .pointer("/config/common/request_rate")
                    .filter(|v| v.is_number())
                    .unwrap_or(&data.summary["config"]["effective_max_concurrency"])
                    .clone()
            },
            |load| json!(load),
        );
        points.push(result);
    }
    let overview = summarize(&points, &options.comparison)?;
    let mut report = json!({"schema_version":VERSION,"points":points,"overview":overview});
    report["run_id"] = json!(digest(&report)?);
    Ok(report)
}

fn digest(value: &Value) -> Result<String> {
    Ok(crate::imagegen::hex_sha256(&serde_json::to_vec(value)?))
}

pub fn datasets(
    rows: Vec<Value>,
    telemetry: Vec<Value>,
    group: Option<&str>,
) -> Result<Vec<Dataset>> {
    let mut requests: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    let mut summaries = Vec::new();
    for row in rows {
        match row["schema_version"].as_str() {
            Some(SCHEMA_VERSION_REQUEST) => requests
                .entry(
                    row["run_id"]
                        .as_str()
                        .context("request lacks run ID")?
                        .to_owned(),
                )
                .or_default()
                .push(row),
            Some(SCHEMA_VERSION_SUMMARY) => summaries.push(row),
            Some("metrum-ai-bench-cli.cross-run.v1") => (),
            _ => anyhow::bail!("expected request.v5 or summary.v5 data log"),
        }
    }
    let mut result = Vec::new();
    for summary in summaries {
        let id = summary
            .pointer("/config/run_id")
            .and_then(Value::as_str)
            .context("summary lacks run ID")?;
        let measured = requests
            .remove(id)
            .context("summary has no matching request rows")?;
        result.push(Dataset {
            context: ContextOverrides::default(),
            requests: measured,
            group: group.unwrap_or(id).to_owned(),
            telemetry: telemetry
                .iter()
                .filter(|r| r["run_id"] == id)
                .cloned()
                .collect(),
            summary,
            stage: None,
        });
    }
    ensure!(
        requests.is_empty() && !result.is_empty(),
        "data log contains an incomplete run"
    );
    Ok(result)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    runs: Vec<Input>,
    #[serde(default)]
    options: Options,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    #[serde(default)]
    context: ContextOverrides,
    data_log: Option<PathBuf>,
    strategic_report: Option<PathBuf>,
    requests_csv: Option<PathBuf>,
    telemetry: Option<PathBuf>,
    group: Option<String>,
}

fn rows(path: &Path) -> Result<Vec<Value>> {
    BufReader::new(File::open(path)?)
        .lines()
        .map(|line| Ok(serde_json::from_str(&line?)?))
        .collect()
}

pub fn from_manifest(path: &Path) -> Result<Value> {
    let manifest: Manifest = serde_json::from_reader(File::open(path)?)?;
    manifest.options.validate()?;
    let dir = path.parent().unwrap_or(Path::new("."));
    report(read_inputs(manifest.runs, dir)?, &manifest.options)
}

/// Resolve a server-owned input manifest and return its measurements. Query options
/// come from the MCP request, exactly as they do for live run IDs.
pub fn archived_inputs(path: &Path) -> Result<Vec<Dataset>> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Archive {
        runs: Vec<Input>,
    }
    let archive: Archive = serde_json::from_reader(File::open(path)?)?;
    read_inputs(archive.runs, path.parent().unwrap_or(Path::new(".")))
}

fn read_inputs(inputs: Vec<Input>, dir: &Path) -> Result<Vec<Dataset>> {
    let mut all = Vec::new();
    for input in inputs {
        let first = all.len();
        let telemetry = input
            .telemetry
            .map(|p| rows(&dir.join(p)))
            .transpose()?
            .unwrap_or_default();
        match (input.data_log, input.strategic_report, input.requests_csv) {
            (Some(log), None, None) => all.extend(datasets(
                rows(&dir.join(log))?,
                telemetry,
                input.group.as_deref(),
            )?),
            (None, Some(report), Some(csv)) => {
                let sweep = serde_json::from_reader(File::open(dir.join(report))?)?;
                let records = csv::Reader::from_path(dir.join(csv))?
                    .deserialize()
                    .collect::<Result<Vec<BenchRecord>, _>>()?;
                all.extend(sweep_points(
                    sweep,
                    records,
                    telemetry,
                    input.group.as_deref(),
                )?);
            }
            _ => anyhow::bail!("supply data_log or both strategic_report and requests_csv"),
        }
        for dataset in &mut all[first..] {
            dataset.context = input.context;
        }
    }
    Ok(all)
}

fn sweep_points(
    sweep: Value,
    records: Vec<BenchRecord>,
    telemetry: Vec<Value>,
    group: Option<&str>,
) -> Result<Vec<Dataset>> {
    ensure!(
        sweep["schema_version"] == "metrum-ai-bench-cli.strategic.v3",
        "expected strategic.v3 report"
    );
    let stamps: Vec<_> = telemetry.iter().filter(|r| r["kind"] == "run").collect();
    ensure!(stamps.len() <= 1, "supply telemetry for one strategic run");
    let id = match stamps.first() {
        Some(row) => {
            ensure!(
                row["config"]["model"] == sweep["config"]["model"]
                    && row["config"]["sweep_by"] == sweep["config"]["sweep_by"],
                "strategic telemetry context differs"
            );
            row["run_id"]
                .as_str()
                .context("telemetry run lacks ID")?
                .to_owned()
        }
        None => digest(&sweep)?,
    };
    let axis = sweep["config"]["sweep_by"]
        .as_str()
        .context("missing sweep axis")?;
    let points = sweep["points"].as_array().context("missing sweep points")?;
    ensure!(
        records
            .iter()
            .filter(|r| !r.warmup)
            .all(|r| points.iter().any(|p| p["load"].as_f64() == Some(r.stage))),
        "CSV includes a load missing from the strategic report"
    );
    let mut result = Vec::new();
    for mut summary in points.iter().cloned() {
        let load = summary["load"].as_f64().context("missing stage load")?;
        let measured: Vec<_> = records
            .iter()
            .filter(|r| !r.warmup && r.stage == load)
            .collect();
        ensure!(
            Some(measured.len() as u64) == summary["n"].as_u64(),
            "strategic CSV count differs from report"
        );
        let latency: Vec<_> = measured
            .iter()
            .filter(|r| r.success)
            .map(|r| r.latency_s)
            .collect();
        let observed = crate::stats::DistSummary::from_values(&latency);
        ensure!(
            observed.p50.zip(summary["p50_s"].as_f64()).map_or_else(
                || observed.p50.is_none() && summary["p50_s"].is_null(),
                |(a, b)| (a - b).abs() <= 1e-12 * a.abs().max(1.0)
            ),
            "strategic CSV latency differs from its report"
        );
        summary["successes"] = json!(measured.iter().filter(|r| r.success).count());
        summary["partial"] = sweep["partial"].clone();
        summary["attempted"] = json!(measured.len());
        summary["window_seconds"] = json!(stage_window_seconds(measured.iter().copied()));
        summary["requests_per_second"] = summary["throughput"].clone();
        summary["environment"] = sweep["environment"].clone();
        summary["environment"]["server_model"] = sweep["config"]["model"].clone();
        summary["sut"] = sweep["sut"].clone();
        summary["config"] = json!({"run_id":id,"common":{},"modality":sweep["config"]});
        match axis {
            "rate" => summary["config"]["common"]["request_rate"] = json!(load),
            "concurrency" => summary["config"]["effective_max_concurrency"] = json!(load as u64),
            _ => anyhow::bail!("unknown sweep axis"),
        }
        let mut requests = Vec::new();
        for r in measured {
            let mut row = serde_json::to_value(r)?;
            row["run_id"] = json!(id);
            row["phase"] = json!("measure");
            row["latency_s"] = json!(r.latency_s);
            row["prompt_tokens"] = json!(r.input_tokens);
            row["completion_tokens"] = json!(r.output_tokens);
            row["itl_s"] = json!(r.itl_s);
            row["ttft_first_any_s"] = json!(r.first_any_s());
            if !r.success && row["error"].is_null() {
                row["error"] = json!("request failed");
            }
            requests.push(row);
        }
        result.push(Dataset {
            context: ContextOverrides::default(),
            summary,
            requests,
            telemetry: telemetry.clone(),
            group: group.unwrap_or(&id).to_owned(),
            stage: Some(load),
        });
    }
    Ok(result)
}
