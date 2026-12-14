// Copyright (c) 2026 Metrum AI, Inc.
// SPDX-License-Identifier: Apache-2.0

use anyhow::{ensure, Context, Result};
use metrum_ai_bench::endpoints::{parse_endpoints_file, parse_imagegen_endpoints, redact_url};
pub(super) use metrum_ai_bench::parquet_output::OutputFormat;
use metrum_ai_bench::telemetry::TelemetryConfig;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Limits {
    pub concurrency: u32,
    pub requests: u32,
    pub request_rate: f64,
    pub duration_s: u32,
    pub output_bytes: u64,
}

impl Limits {
    pub fn valid(&self) -> bool {
        self.concurrency > 0
            && self.requests > 0
            && self.request_rate.is_finite()
            && self.request_rate > 0.0
            && std::time::Duration::try_from_secs_f64(1.0 / self.request_rate).is_ok()
            && self.duration_s > 0
            && self.output_bytes >= 2
    }
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Modality {
    Llm,
    Vlm,
    Asr,
    Imagegen,
}

impl Modality {
    pub fn name(self) -> &'static str {
        match self {
            Self::Llm => "llm",
            Self::Vlm => "vlm",
            Self::Asr => "asr",
            Self::Imagegen => "imagegen",
        }
    }
    pub fn binary(self) -> &'static str {
        match self {
            Self::Llm => "metrum-ai-bench-cli-llm",
            Self::Vlm => "metrum-ai-bench-cli-vlm",
            Self::Asr => "metrum-ai-bench-cli-asr",
            Self::Imagegen => "metrum-ai-bench-cli-imagegen",
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Workload {
    pub modality: Modality,
    pub model: String,
    pub endpoints_file: PathBuf,
    pub dataset: PathBuf,
    pub telemetry: Option<PathBuf>,
    pub sut: Option<PathBuf>,
    pub max_tokens: Option<u32>,
    #[serde(default)]
    pub output_format: OutputFormat,
    #[serde(skip)]
    pub urls: Vec<String>,
    #[serde(skip)]
    pub sources: Vec<String>,
    #[serde(skip)]
    pub endpoints_hash: String,
    #[serde(skip)]
    pub telemetry_hash: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Config {
    pub workloads: BTreeMap<String, Workload>,
    #[serde(default)]
    pub analytics_archives: BTreeMap<String, PathBuf>,
    pub caps: Limits,
    #[serde(skip)]
    secrets: Vec<String>,
}

impl Config {
    pub fn contains_secret(&self, text: &str) -> bool {
        self.secrets.iter().any(|secret| text.contains(secret))
    }

    pub fn load(path: &Path) -> Result<Self> {
        let mut config: Self = serde_json::from_slice(&std::fs::read(path)?)
            .map_err(|_| anyhow::anyhow!("invalid MCP configuration"))?;
        ensure!(
            !config.workloads.is_empty() && config.caps.valid(),
            "invalid workload list or caps"
        );
        let base = path
            .canonicalize()?
            .parent()
            .context("missing config directory")?
            .to_owned();
        for path in config.analytics_archives.values_mut() {
            *path = base.join(&*path).canonicalize()?;
            ensure!(
                path.is_file(),
                "analytics archive manifest must be a local file"
            );
        }
        for (name, work) in &mut config.workloads {
            ensure!(
                name.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_".contains(c))
                    && !name.is_empty(),
                "invalid workload name"
            );
            ensure!(!work.model.is_empty(), "missing model");
            if let Some(path) = &mut work.sut {
                *path = base.join(&*path).canonicalize()?;
                metrum_ai_bench::sut::load_sut(path).context("invalid workload SUT")?;
            }
            work.dataset = base.join(&work.dataset).canonicalize()?;
            ensure!(work.dataset.is_file(), "dataset must be a local file");
            work.endpoints_file = base.join(&work.endpoints_file).canonicalize()?;
            let input = std::fs::read_to_string(&work.endpoints_file)?;
            work.endpoints_hash = metrum_ai_bench::imagegen::hex_sha256(input.as_bytes());
            let endpoints: Vec<(String, String)> = match work.modality {
                Modality::Imagegen => parse_imagegen_endpoints(&input, "configured endpoint file")
                    .map(|records| {
                        records
                            .into_iter()
                            .map(|record| {
                                (
                                    record.url,
                                    record.api_key.unwrap_or_else(|| "dummy-api-key".into()),
                                )
                            })
                            .collect()
                    }),
                _ => {
                    parse_endpoints_file(&input, "configured endpoint file").map(|(records, _)| {
                        records
                            .into_iter()
                            .map(|(url, key, _)| (url, key))
                            .collect()
                    })
                }
            }
            .map_err(|_| anyhow::anyhow!("invalid endpoint configuration"))?;
            for (url, key) in endpoints {
                let parsed = reqwest::Url::parse(&url)?;
                ensure!(
                    parsed.username().is_empty()
                        && parsed.password().is_none()
                        && parsed.query().is_none()
                        && parsed.fragment().is_none(),
                    "endpoint URL must contain no credentials, query, or fragment"
                );
                let url = redact_url(&url);
                if !work.urls.contains(&url) {
                    work.urls.push(url);
                }
                config.secrets.push(key);
            }
            if let Some(path) = &mut work.telemetry {
                *path = base.join(&path).canonicalize()?;
                let input = std::fs::read_to_string(&*path)?;
                work.telemetry_hash = metrum_ai_bench::imagegen::hex_sha256(input.as_bytes());
                let metrics = TelemetryConfig::parse(&input, path)
                    .map_err(|_| anyhow::anyhow!("invalid telemetry configuration"))?;
                for source in metrics.sources {
                    let url = reqwest::Url::parse(&source.url)?;
                    ensure!(url.username().is_empty() && url.password().is_none() && url.query().is_none() && url.fragment().is_none(), "use the existing telemetry environment authentication fields for credentials");

                    work.sources.push(source.name);
                    for variable in [source.bearer_env, source.basic_auth_env]
                        .into_iter()
                        .flatten()
                    {
                        if let Ok(value) = std::env::var(variable) {
                            config.secrets.push(value);
                        }
                    }
                }
            }
        }
        config.secrets.retain(|s| !s.is_empty());
        config.secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
        config.secrets.dedup();
        Ok(config)
    }

    /// Replace known credentials before sending strings (including dynamic map keys) to a peer.
    pub fn redact(&self, value: &mut serde_json::Value) {
        use serde_json::Value;
        let scrub = |s: &str| {
            self.secrets
                .iter()
                .fold(s.to_owned(), |s, key| s.replace(key, "[REDACTED]"))
        };
        match value {
            Value::String(s) => *s = scrub(s),
            Value::Array(items) => items.iter_mut().for_each(|item| self.redact(item)),
            Value::Object(map) => {
                for (key, mut item) in std::mem::take(map) {
                    self.redact(&mut item);
                    map.insert(scrub(&key), item);
                }
            }
            _ => {}
        }
    }
}
