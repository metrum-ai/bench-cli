// Copyright (c) 2026 Metrum AI, Inc.
// SPDX-License-Identifier: Apache-2.0

mod common;

use serde_json::Value;
use std::{fs, path::Path, process::Command};

fn schema(id: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("external-docs/static/schemas")
        .join(format!("{id}.schema.json"));
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

fn validate(id: &str, row: &Value) {
    let validator = jsonschema::validator_for(&schema(id)).unwrap();
    if let Some(err) = validator.iter_errors(row).next() {
        panic!("{id} at {}: {err}", err.instance_path());
    };
}

fn rows(path: &Path) -> Vec<Value> {
    fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn versioned(row: &Value) {
    validate(row["schema_version"].as_str().unwrap(), row);
}

fn run(cmd: &mut Command) -> Vec<u8> {
    let result = cmd.output().unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    result.stdout
}

#[test]
fn published_schemas_validate_dummy_outputs() {
    let Some(dummy) = common::spawn_dummy(&["-latency", "2ms", "-chunk-interval", "1ms"]) else {
        common::skip("Go dummy server unavailable");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let url = dummy.url("/v1/chat/completions");
    let prompts = Path::new(env!("CARGO_MANIFEST_DIR")).join("test-data/llm-hi.jsonl");
    let cli = env!("CARGO_BIN_EXE_metrum-ai-bench-cli");
    run(Command::new(cli).current_dir(dir.path()).args([
        "llm",
        "--api-key",
        "dummy",
        "--runs",
        "2",
        "--url",
        &url,
        "--scenario",
        "schema",
        "--num-requests",
        "1",
        "--concurrency",
        "1",
        "--prompts",
        prompts.to_str().unwrap(),
        "--mode",
        "chat",
        "--streaming",
        "--model",
        "dummy",
        "--max-tokens",
        "8",
        "--data-log",
        "out.jsonl",
        "--ndjson",
        "telemetry.jsonl",
        "--sse-trace-first-n",
        "1",
    ]));
    let mut versions = std::collections::BTreeSet::new();
    for name in ["out.jsonl", "out.jsonl.sse-trace.jsonl"] {
        for row in rows(&dir.path().join(name)) {
            versioned(&row);
            versions.insert(row["schema_version"].as_str().unwrap().to_owned());
        }
    }
    for suffix in ["request.v5", "summary.v5", "sse-trace.v1", "cross-run.v1"] {
        assert!(versions.contains(&format!("metrum-ai-bench-cli.{suffix}")));
    }
    let rows = rows(&dir.path().join("telemetry.jsonl"));
    assert!(rows.iter().any(|r| r["kind"] == "request"));
    for row in rows {
        validate("metrum-ai-bench-cli.telemetry.v3", &row);
    }
    let strategic = run(
        Command::new(env!("CARGO_BIN_EXE_metrum-ai-bench-cli-strategic"))
            .current_dir(dir.path())
            .args([
                "--url",
                &url,
                "--model",
                "dummy",
                "--requests-per-stage",
                "2",
                "--sweep",
                "1,2",
                "--csv",
                "requests.csv",
                "--html",
                "report.html",
            ]),
    );
    let report = serde_json::from_slice(&strategic).unwrap();
    versioned(&report);
    fs::write(dir.path().join("report.json"), strategic).unwrap();
    let compare = run(Command::new(cli).current_dir(dir.path()).args([
        "compare",
        "report.json",
        "requests.csv",
        "--format",
        "json",
    ]));
    versioned(&serde_json::from_slice(&compare).unwrap());
    let csv_schema = schema("metrum-ai-bench-cli.strategic-request-csv.v3");
    let mut csv = csv::Reader::from_path(dir.path().join("requests.csv")).unwrap();
    let columns: Vec<_> = csv_schema["required"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(csv.headers().unwrap().iter().collect::<Vec<_>>(), columns);
}

#[test]
fn historical_contracts_validate_released_rows() {
    for fixture in [
        include_str!("fixtures/v171-released-request-summary.json"),
        include_str!("fixtures/v172-request-summary.json"),
    ] {
        let pair: Value = serde_json::from_str(fixture).unwrap();
        for key in ["record", "summary"] {
            versioned(&pair[key]);
        }
    }
}

#[test]
fn reference_lists_each_published_field() {
    let reference = include_str!("../docs/OUTPUT_SCHEMA.md");
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("external-docs/static/schemas");
    for entry in fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let id = path
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .strip_suffix(".schema.json")
            .unwrap();
        let doc = schema(id);
        jsonschema::validator_for(&doc).unwrap();
        let variants: Vec<&Value> = match doc["oneOf"].as_array() {
            Some(rows) => rows.iter().collect(),
            None => vec![&doc],
        };
        let fields: std::collections::BTreeSet<_> = variants
            .iter()
            .flat_map(|v| {
                v["properties"]
                    .as_object()
                    .unwrap()
                    .keys()
                    .map(String::as_str)
            })
            .collect();
        let prefix = format!("| [{id}](../external-docs/static/schemas/{id}.schema.json) | ");
        let row = reference
            .lines()
            .find_map(|line| line.strip_prefix(&prefix))
            .expect("missing schema reference");
        assert_eq!(
            row.strip_suffix(" |")
                .unwrap()
                .split(", ")
                .collect::<Vec<_>>(),
            fields.into_iter().collect::<Vec<_>>(),
            "{id}"
        );
    }
}

#[test]
fn contracts_reject_drift_in_published_fields() {
    let fixture: Value =
        serde_json::from_str(include_str!("fixtures/v172-request-summary.json")).unwrap();
    let record = &fixture["record"];
    let validator =
        jsonschema::validator_for(&schema(record["schema_version"].as_str().unwrap())).unwrap();
    let mut added = record.clone();
    added["new_measurement"] = true.into();
    assert!(!validator.is_valid(&added));
    let mut missing = record.clone();
    missing.as_object_mut().unwrap().remove("seq");
    assert!(!validator.is_valid(&missing));
    let mut changed = record.clone();
    changed["seq"] = "1".into();
    assert!(!validator.is_valid(&changed));
}
