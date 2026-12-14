// Copyright (c) 2026 Metrum AI, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Typed columnar exports. The published column manifests are the writer's contracts.

use anyhow::{bail, Context, Result};
use parquet::basic::Compression;
use parquet::data_type::{BoolType, ByteArray, ByteArrayType, DoubleType, Int64Type};
use parquet::file::metadata::KeyValue;
use parquet::file::properties::WriterProperties;
use parquet::file::writer::SerializedFileWriter;
use parquet::schema::parser::parse_message_type;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(
    Clone, Copy, Debug, Default, clap::ValueEnum, Deserialize, serde::Serialize, PartialEq, Eq,
)]
#[serde(rename_all = "lowercase")]
pub enum OutputFormat {
    #[default]
    Json,
    Parquet,
}

#[derive(Clone, Debug, Default, clap::Args, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OutputArgs {
    /// Also export run datasets as partitioned Parquet.
    #[arg(long, value_enum, value_name = "FORMAT")]
    pub output_format: Option<OutputFormat>,
    /// Root directory for Parquet datasets.
    #[arg(long, value_name = "DIR")]
    pub output_dir: Option<PathBuf>,
    /// YAML defaults for output_format and output_dir. Command-line flags take precedence.
    #[arg(long, value_name = "FILE")]
    #[serde(skip)]
    pub output_config: Option<PathBuf>,
}

#[derive(Deserialize)]
struct Table {
    table: String,
    schema_version: String,
    columns: BTreeMap<String, Column>,
}

#[derive(Deserialize)]
struct Column {
    #[serde(rename = "type")]
    kind: Kind,
    nullable: bool,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Int64,
    Double,
    Boolean,
    String,
    Json,
    Timestamp,
    UnixNsAsTimestamp,
}

impl Kind {
    fn physical(self) -> &'static str {
        match self {
            Self::Int64 => "INT64",
            Self::Double => "DOUBLE",
            Self::Boolean => "BOOLEAN",
            Self::String | Self::Json => "BYTE_ARRAY",
            Self::Timestamp | Self::UnixNsAsTimestamp => "INT64",
        }
    }
    fn annotation(self) -> &'static str {
        match self {
            Self::Timestamp | Self::UnixNsAsTimestamp => "(TIMESTAMP(MICROS,true))",
            Self::Json => "(JSON)",
            Self::String => "(UTF8)",
            _ => "",
        }
    }
}

macro_rules! contract {
    ($name:literal) => {
        include_str!(concat!(
            "../external-docs/static/schemas/parquet/",
            $name,
            ".json"
        ))
    };
}

pub struct Export<'a> {
    root: &'a Path,
    modality: &'a str,
    run_id: &'a str,
    files: Vec<(tempfile::NamedTempFile, PathBuf)>,
}

impl OutputArgs {
    pub fn load_config(&mut self) -> Result<()> {
        if let Some(path) = &self.output_config {
            let settings: OutputArgs = serde_saphyr::from_str(&std::fs::read_to_string(path)?)
                .with_context(|| format!("read output settings from {}", path.display()))?;
            self.output_format = self.output_format.or(settings.output_format);
            self.output_dir = self.output_dir.take().or(settings.output_dir);
        }
        Ok(())
    }

    pub fn export<'a>(&'a self, modality: &'a str, run_id: &'a str) -> Option<Export<'a>> {
        (self.output_format == Some(OutputFormat::Parquet)).then_some(Export {
            root: self
                .output_dir
                .as_deref()
                .unwrap_or_else(|| Path::new("parquet")),
            modality,
            run_id,
            files: Vec::new(),
        })
    }
}

impl Export<'_> {
    fn write(
        &mut self,
        manifest: &str,
        rows: impl IntoIterator<Item = Result<Value>>,
    ) -> Result<()> {
        for component in [self.modality, self.run_id] {
            if component.is_empty()
                || !component
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            {
                bail!("invalid Parquet partition component");
            }
        }
        let table: Table = serde_json::from_str(manifest)?;
        let dir = self
            .root
            .join(&table.table)
            .join(format!("modality={}", self.modality))
            .join(format!("run_id={}", self.run_id));
        std::fs::create_dir_all(&dir)?;
        let mut tmp = tempfile::NamedTempFile::new_in(&dir)?;
        let mut schema = format!("message {} {{", table.table);
        for (name, col) in &table.columns {
            let repetition = if col.nullable { "OPTIONAL" } else { "REQUIRED" };
            schema.push_str(&format!(
                " {repetition} {} {name} {};",
                col.kind.physical(),
                col.kind.annotation()
            ));
        }
        schema.push('}');
        let props = WriterProperties::builder()
            .set_compression(Compression::ZSTD(Default::default()))
            .set_key_value_metadata(Some(vec![KeyValue::new(
                "schema_version".into(),
                table.schema_version,
            )]))
            .build();
        let mut writer = SerializedFileWriter::new(
            tmp.as_file_mut(),
            Arc::new(parse_message_type(&schema)?),
            Arc::new(props),
        )?;
        let mut batch = Vec::with_capacity(512);
        let mut iter = rows.into_iter();
        loop {
            batch.clear();
            for row in iter.by_ref().take(512) {
                let mut row = row?;
                let object = row.as_object_mut().context("expected a dataset object")?;
                if object
                    .get("run_id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| id != self.run_id)
                {
                    bail!("run_id mismatch in {}", table.table);
                }
                object.insert("run_id".into(), json!(self.run_id));
                if let Some(key) = object
                    .keys()
                    .find(|name| !table.columns.contains_key(*name))
                {
                    bail!("unknown column {}.{key}", table.table);
                }
                batch.push(row);
            }
            if batch.is_empty() {
                break;
            }
            let mut group = writer.next_row_group()?;
            for (name, col) in &table.columns {
                let mut output = group.next_column()?.context("missing physical column")?;
                let mut definitions = Vec::new();
                let mut values = Vec::new();
                for row in &batch {
                    let value = &row[name];
                    definitions.push(i16::from(!value.is_null()));
                    if !value.is_null() {
                        values.push(value);
                    } else if !col.nullable {
                        bail!("missing required column {}.{name}", table.table);
                    }
                }
                let defs = col.nullable.then_some(definitions.as_slice());
                let invalid = || anyhow::anyhow!("invalid value for {}.{name}", table.table);
                match col.kind {
                    Kind::Int64 | Kind::Timestamp | Kind::UnixNsAsTimestamp => {
                        let data: Vec<i64> = values
                            .into_iter()
                            .map(|v| match col.kind {
                                Kind::Timestamp => Ok(chrono::DateTime::parse_from_rfc3339(
                                    v.as_str().ok_or_else(invalid)?,
                                )?
                                .timestamp_micros()),
                                Kind::UnixNsAsTimestamp => {
                                    Ok(v.as_i64().ok_or_else(invalid)? / 1000)
                                }
                                _ => v.as_i64().ok_or_else(invalid),
                            })
                            .collect::<Result<_>>()?;
                        output.typed::<Int64Type>().write_batch(&data, defs, None)?;
                    }
                    Kind::Double => {
                        let data = values
                            .into_iter()
                            .map(|v| v.as_f64().ok_or_else(invalid))
                            .collect::<Result<Vec<_>>>()?;
                        output
                            .typed::<DoubleType>()
                            .write_batch(&data, defs, None)?;
                    }
                    Kind::Boolean => {
                        let data = values
                            .into_iter()
                            .map(|v| v.as_bool().ok_or_else(invalid))
                            .collect::<Result<Vec<_>>>()?;
                        output.typed::<BoolType>().write_batch(&data, defs, None)?;
                    }
                    Kind::String | Kind::Json => {
                        let data = values
                            .into_iter()
                            .map(|v| match col.kind {
                                Kind::Json => Ok(ByteArray::from(serde_json::to_vec(v)?)),
                                _ => Ok(ByteArray::from(v.as_str().ok_or_else(invalid)?)),
                            })
                            .collect::<Result<Vec<_>>>()?;
                        output
                            .typed::<ByteArrayType>()
                            .write_batch(&data, defs, None)?;
                    }
                }
                output.close()?;
            }
            group.close()?;
        }
        writer.close()?;
        self.files.push((tmp, dir.join("part-0.parquet")));
        Ok(())
    }

    fn publish(self) -> Result<()> {
        let mut published = Vec::new();
        for (file, path) in self.files {
            if let Err(error) = file.persist_noclobber(&path) {
                for owned in published {
                    std::fs::remove_file(owned)?;
                }
                return Err(error).with_context(|| format!("publish {}", path.display()));
            }
            published.push(path);
        }
        Ok(())
    }

    fn write_ndjson(&mut self, manifest: &str, path: &Path, kind: Option<&str>) -> Result<()> {
        let run_id = self.run_id;
        let rows = BufReader::new(File::open(path)?)
            .lines()
            .filter_map(|line| {
                let parsed = line
                    .map_err(anyhow::Error::from)
                    .and_then(|s| Ok(serde_json::from_str::<Value>(&s)?));
                match parsed {
                    Ok(row)
                        if row["run_id"] != run_id || kind.is_some_and(|k| row["kind"] != k) =>
                    {
                        None
                    }
                    result => Some(result),
                }
            });
        self.write(manifest, rows)
    }

    fn supplementary(
        mut self,
        sut: Option<&Value>,
        provenance: Value,
        ndjson: Option<&Path>,
    ) -> Result<()> {
        if let Some(sut) = sut.filter(|s| !s.is_null()) {
            self.write(contract!("sut"), [Ok(sut.clone())])?;
        }
        if let Some(path) = ndjson {
            self.write_ndjson(contract!("telemetry"), path, Some("telemetry"))?;
        }
        // Publish provenance last so readers can use it as a completion marker.
        self.write(contract!("provenance"), [Ok(provenance)])?;
        self.publish()
    }

    pub fn modality(
        mut self,
        records: &[crate::record::RequestRecord],
        summary: &crate::summary::RunSummary,
        ndjson: Option<&Path>,
        trace: Option<&Path>,
    ) -> Result<()> {
        self.write(
            contract!("request"),
            records.iter().map(|r| Ok(serde_json::to_value(r)?)),
        )?;
        let summary = serde_json::to_value(summary)?;
        self.write(contract!("summary"), [Ok(summary.clone())])?;
        if let Some(path) = trace {
            self.write_ndjson(contract!("sse_trace"), path, None)?;
        }
        let mut versions = vec![
            crate::record::SCHEMA_VERSION_REQUEST,
            crate::record::SCHEMA_VERSION_SUMMARY,
        ];
        if ndjson.is_some() {
            versions.push(crate::telemetry::TELEMETRY_SCHEMA_VERSION);
        }
        if trace.is_some() {
            versions.push("metrum-ai-bench-cli.sse-trace.v1");
        }
        self.supplementary(summary.get("sut"), json!({
            "tool_version": env!("CARGO_PKG_VERSION"), "git_sha": option_env!("BENCH_BUILD_GIT_SHA"),
            "schema_versions":versions,
            "endpoint": records.iter().map(|r| &r.endpoint).collect::<std::collections::BTreeSet<_>>(),
            "model":summary["environment"]["server_model"],
            "started_at": records.iter().map(|r| r.started_at).min(),
            "completed_at": records.iter().map(|r| r.completed_at).max()
        }),ndjson)
    }

    pub fn analytics(mut self, report: &Value) -> Result<()> {
        self.write(contract!("analytics"), [Ok(report.clone())])?;
        self.publish()
    }

    pub fn cross_run(mut self, mut aggregate: Value, member_runs: Vec<&Value>) -> Result<()> {
        aggregate["member_run_ids"] = json!(member_runs);
        self.write(contract!("cross_run"), [Ok(aggregate)])?;
        self.publish()
    }

    pub fn strategic(
        mut self,
        records: &[crate::strategic::BenchRecord],
        points: &[crate::strategic::SweepPoint],
        report: &Value,
        model: &str,
        ndjson: Option<&Path>,
    ) -> Result<()> {
        self.write(
            contract!("strategic_requests"),
            records
                .iter()
                .map(|r| Ok(serde_json::to_value(crate::strategic::CsvRow(r))?)),
        )?;
        self.write(
            contract!("strategic_points"),
            points.iter().map(|p| Ok(serde_json::to_value(p)?)),
        )?;
        let started = records.iter().map(|r| r.sent_unix_ns).min();
        let ended = records
            .iter()
            .map(|r| r.sent_unix_ns + (r.service_latency_s * 1e9) as u128)
            .max();
        let wall = |ns: u128| {
            i64::try_from(ns / 1000)
                .ok()
                .and_then(chrono::DateTime::from_timestamp_micros)
        };
        self.write(contract!("strategic_report"), [Ok(report.clone())])?;
        let mut versions = vec!["metrum-ai-bench-cli.strategic.v3"];
        if ndjson.is_some() {
            versions.push(crate::telemetry::TELEMETRY_SCHEMA_VERSION);
        }
        self.supplementary(report.get("sut"), json!({
            "tool_version": env!("CARGO_PKG_VERSION"), "git_sha":option_env!("BENCH_BUILD_GIT_SHA"),
            "schema_versions":versions,
            "endpoint":records.iter().map(|r| &r.endpoint).collect::<std::collections::BTreeSet<_>>(),
            "model":model, "started_at":started.and_then(wall), "completed_at":ended.and_then(wall)
        }), ndjson)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jsonl::JsonlSink;
    use crate::record::{Phase, RequestRecord};
    use chrono::{DateTime, Utc};
    use clap::Parser;
    use std::time::Duration;

    #[derive(Parser)]
    struct Flags {
        #[command(flatten)]
        output: OutputArgs,
    }

    #[test]
    fn batch_boundaries_and_collision_rollback() {
        use parquet::file::reader::{FileReader, SerializedFileReader};
        let directory = tempfile::tempdir().unwrap();
        let output = OutputArgs {
            output_format: Some(OutputFormat::Parquet),
            output_dir: Some(directory.path().to_owned()),
            ..Default::default()
        };
        let stamp = DateTime::<Utc>::from_timestamp(1, 0).unwrap();
        let records: Vec<_> = (0..513)
            .map(|seq| {
                RequestRecord::success(
                    seq,
                    Phase::Measure,
                    "fixture".into(),
                    stamp,
                    stamp,
                    Duration::from_secs(1),
                    None,
                    None,
                    vec![],
                    2,
                    3,
                    5,
                )
            })
            .collect();
        let summary = crate::summary::RunSummary::from_records(&records, 1.0, false);
        let part = |table: &str| {
            directory
                .path()
                .join(table)
                .join("modality=llm/run_id=one/part-0.parquet")
        };
        // A collision after the request table has been linked must preserve the prior file.
        std::fs::create_dir_all(part("summary").parent().unwrap()).unwrap();
        std::fs::write(part("summary"), b"existing").unwrap();
        assert!(output
            .export("llm", "one")
            .unwrap()
            .modality(&records, &summary, None, None)
            .is_err());
        assert_eq!(std::fs::read(part("summary")).unwrap(), b"existing");
        assert!(!part("request").exists());
        assert!(!part("provenance").exists());
        std::fs::remove_file(part("summary")).unwrap();
        output
            .export("llm", "one")
            .unwrap()
            .modality(&records, &summary, None, None)
            .unwrap();
        let reader = SerializedFileReader::new(File::open(part("request")).unwrap()).unwrap();
        assert_eq!(reader.num_row_groups(), 2);
        assert_eq!(reader.metadata().file_metadata().num_rows(), 513);
        assert!(part("summary").exists() && part("provenance").exists());
    }

    #[test]
    fn default_format_preserves_request_bytes() {
        let now = DateTime::<Utc>::from_timestamp(1, 0).unwrap();
        let row = RequestRecord::success(
            0,
            Phase::Measure,
            "local".into(),
            now,
            now,
            Duration::from_secs(1),
            None,
            None,
            vec![],
            2,
            3,
            5,
        );
        let expected = concat!(
            r#"{"schema_version":"metrum-ai-bench-cli.request.v5","seq":0,"phase":"measure","endpoint":"local","#,
            r#""started_at":"1970-01-01T00:00:01Z","completed_at":"1970-01-01T00:00:01Z","#,
            r#""queue_delay_s":0.0,"latency_s":1.0,"prompt_tokens":2,"completion_tokens":3,"total_tokens":5,"#,
            r#""reasoning_tokens":null,"visible_completion_tokens":null,"usage_missing":false,"partial":false}"#,
            "\n"
        );
        let directory = tempfile::tempdir().unwrap();
        for (i, args) in [vec!["bench"], vec!["bench", "--output-format", "json"]]
            .iter()
            .enumerate()
        {
            let flags = Flags::try_parse_from(args).unwrap();
            assert!(flags.output.export("llm", "run").is_none());
            let path = directory.path().join(i.to_string());
            JsonlSink::create(path.to_str().unwrap())
                .unwrap()
                .write(&row)
                .unwrap();
            assert_eq!(std::fs::read(path).unwrap(), expected.as_bytes());
        }
    }
}
