// Copyright (c) 2026 Metrum AI, Inc.
// SPDX-License-Identifier: Apache-2.0

//! VLM end-to-end checks against dummy-model-server. Skipped if `go` is missing.

mod common;

use common::{request_records, run_config, skip, spawn_dummy, summary_record, tiny_png};
use std::io::Write;
use std::process::Command;

fn vlm_bin() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_BIN_EXE_metrum-ai-bench-cli-vlm"))
}

struct Fixture {
    _dir: tempfile::TempDir,
    prompts: std::path::PathBuf,
    image: std::path::PathBuf,
    data_log: std::path::PathBuf,
    debug_log: std::path::PathBuf,
    error_log: std::path::PathBuf,
}

fn fixture() -> Fixture {
    fixture_with_rows(|image| {
        vec![format!(
            r#"{{"prompt":"Describe this image","image_url":"{}"}}"#,
            image.to_str().unwrap()
        )]
    })
}

/// Fixture whose prompt file rows are built from the on-disk PNG path.
fn fixture_with_rows(rows: impl Fn(&std::path::Path) -> Vec<String>) -> Fixture {
    let dir = tempfile::tempdir().expect("tmpdir");
    let image = dir.path().join("pixel.png");
    std::fs::write(&image, tiny_png()).expect("write png");

    let prompts = dir.path().join("prompts.jsonl");
    let mut file = std::fs::File::create(&prompts).expect("create prompts");
    for row in rows(&image) {
        writeln!(file, "{row}").expect("write prompts");
    }

    Fixture {
        prompts,
        image,
        data_log: dir.path().join("out.jsonl"),
        debug_log: dir.path().join("debug.log"),
        error_log: dir.path().join("error.log"),
        _dir: dir,
    }
}

fn run_vlm(fixture: &Fixture, url: &str, requests: u32, extra: &[&str]) {
    assert!(
        run_vlm_status(fixture, url, requests, extra),
        "vlm bench failed"
    );
}

fn run_vlm_status(fixture: &Fixture, url: &str, requests: u32, extra: &[&str]) -> bool {
    let requests = requests.to_string();
    let mut args: Vec<String> = [
        "--url",
        url,
        "--api-key",
        "dummy",
        "--scenario",
        "e2e-vlm",
        "--num-requests",
        &requests,
        "--concurrency",
        "1",
        "--prompts",
        fixture.prompts.to_str().unwrap(),
        "--model",
        "dummy",
        "--max-tokens",
        "20",
        "--data-log",
        fixture.data_log.to_str().unwrap(),
        "--debug-log",
        fixture.debug_log.to_str().unwrap(),
        "--error-log",
        fixture.error_log.to_str().unwrap(),
        "--log-level",
        "error",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    args.extend(extra.iter().map(|s| s.to_string()));

    let status = Command::new(vlm_bin())
        .args(&args)
        .status()
        .expect("run vlm");
    status.success()
}

/// Streaming TTFT must come from the first content token, not be fabricated,
/// and image preprocessing must sit outside the measured window.
#[test]
fn vlm_streaming_measures_real_ttft_and_itl() {
    let Some(dummy) = spawn_dummy(&["-latency", "120ms", "-chunk-interval", "20ms"]) else {
        skip("go dummy-model-server not available");
        return;
    };
    let fixture = fixture();
    run_vlm(
        &fixture,
        &dummy.url("/v1/chat/completions"),
        2,
        &["--streaming"],
    );

    let records = request_records(&fixture.data_log);
    assert_eq!(records.len(), 2, "expected one record per request");
    for record in &records {
        common::assert_http_trace(record);
        let ttft = record["ttft_s"].as_f64().expect("ttft_s");
        let latency = record["latency_s"].as_f64().expect("latency_s");
        // Server holds 120ms, then streams a chunk every 20ms.
        assert!(
            (0.100..0.400).contains(&ttft),
            "ttft {ttft}s outside dummy-server bounds"
        );
        assert!(
            latency > ttft,
            "latency {latency}s must exceed ttft {ttft}s"
        );
        // Image decode and base64 happen during preload, so a 2x2 PNG cannot
        // add measurable time; a fabricated TTFT would equal latency exactly.
        assert!(
            (latency - ttft) > 0.010,
            "ttft {ttft}s looks fabricated from latency {latency}s"
        );

        let itl: Vec<f64> = record["itl_s"]
            .as_array()
            .expect("itl_s array")
            .iter()
            .filter_map(serde_json::Value::as_f64)
            .collect();
        assert!(!itl.is_empty(), "streaming run recorded no ITL samples");
        let mean = itl.iter().sum::<f64>() / itl.len() as f64;
        assert!(
            (0.005..0.060).contains(&mean),
            "mean ITL {mean}s (dummy streams every 20ms)"
        );
    }
    assert!(
        summary_record(&fixture.data_log).is_some(),
        "run wrote no summary record"
    );
}

/// Non-streaming runs report latency without inventing a TTFT.
#[test]
fn vlm_non_streaming_reports_no_ttft() {
    let Some(dummy) = spawn_dummy(&["-latency", "50ms"]) else {
        skip("go dummy-model-server not available");
        return;
    };
    let fixture = fixture();
    run_vlm(&fixture, &dummy.url("/v1/chat/completions"), 2, &[]);

    for record in request_records(&fixture.data_log) {
        assert!(
            record["ttft_s"].is_null(),
            "non-streaming record reported ttft {:?}",
            record["ttft_s"]
        );
        assert!(record["ttft_visible_answer_s"].is_null());
        assert_eq!(record["answer_completed"], true);
        assert_eq!(record["outcome"], "answer");
        assert!(record["latency_s"].as_f64().expect("latency_s") >= 0.050);
    }
    let summary = summary_record(&fixture.data_log).unwrap();
    assert_eq!(summary["answered_requests"], 2);
}

// BC-MODE-002: VLM non-streaming header approximations remain labelled.
#[test]
fn vlm_nonstreaming_first_byte_is_only_an_approximation() {
    let dummy = spawn_dummy(&["-latency", "1ms"]).expect("catalog requires dummy-model-server");
    let f = fixture();
    assert!(run_vlm_status(
        &f,
        &dummy.url("/v1/chat/completions"),
        1,
        &["--infer-ttft-from-first-byte"]
    ));
    let rows = request_records(&f.data_log);
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row["ttft_source"], "first_byte_approx");
    assert_eq!(row["ttft_s"], row["first_byte_s"]);
    assert!(row["ttft_visible_answer_s"].is_null());
    assert!(row["ttft_first_any_s"].is_null());
    assert_eq!(row["answer_completed"], true);
    assert_eq!(row["usage_missing"], false);
}

// BC-CLI-002 / BC-SSE-002: VLM must apply the same truncation exit policy.
#[test]
fn vlm_reasoning_truncation_strict_exit_matrix() {
    let dummy = spawn_dummy(&["-reasoning-only", "-chunk-interval", "1ms"])
        .expect("catalog certification requires the dummy-model-server");
    let url = dummy.url("/v1/chat/completions");
    for (flags, strict) in [
        (&[][..], false),
        (&["--ci-safety"][..], true),
        (&["--strict-reasoning-truncation"][..], true),
        (&["--streaming"][..], false),
        (&["--streaming", "--fail-on-error"][..], false),
        (&["--streaming", "--strict-reasoning-truncation"][..], true),
        (&["--streaming", "--ci-safety"][..], true),
    ] {
        let f = fixture();
        assert_eq!(run_vlm_status(&f, &url, 2, flags), !strict, "{flags:?}");
        for row in request_records(&f.data_log) {
            assert_eq!(row["outcome"], "reasoning_truncated");
            assert_eq!(row["answer_completed"], false);
            assert_eq!(row["error"].is_null(), !strict);
        }
        let summary = summary_record(&f.data_log).unwrap();
        assert_eq!(summary["ttft_coverage"]["reasoning_truncated"], 2);
        assert_eq!(summary["goodput"]["count"], 0);
    }
}

#[test]
fn vlm_reasoning_only_fallback_reports_unanswered_outcomes() {
    let Some(dummy) = spawn_dummy(&["-reasoning-only", "-chunk-interval", "1ms"]) else {
        skip("go dummy-model-server not available");
        return;
    };
    let fixture = fixture();
    run_vlm(
        &fixture,
        &dummy.url("/v1/chat/completions"),
        2,
        &["--streaming", "--ttft-fallback", "first-token"],
    );
    for record in request_records(&fixture.data_log) {
        assert!(record["error"].is_null());
        assert_eq!(record["outcome"], "reasoning_truncated");
        assert_eq!(record["answer_completed"], false);
        assert_eq!(record["ttft_source"], "stream");
        assert_eq!(record["reasoning_tokens"], 20);
    }
    let summary = summary_record(&fixture.data_log).expect("summary");
    assert_eq!(summary["successes"], 2);
    assert_eq!(summary["goodput"]["count"], 0);
    assert_eq!(summary["ttft_coverage"]["reasoning_truncated"], 2);
    assert_eq!(summary["ttft_first_any_s"]["n"], 2);
    assert_eq!(summary["observed_reasoning_tokens_total"], 40);
}

/// #192: VLM reads server-reported reasoning tokens from the usage payload,
/// streaming and non-streaming, and derives visible completion tokens.
#[test]
fn vlm_reasoning_tokens_match_dummy_usage() {
    let Some(dummy) = spawn_dummy(&["-reasoning-tokens", "4", "-chunk-interval", "2ms"]) else {
        skip("go dummy-model-server not available");
        return;
    };
    for extra in [&["--streaming"][..], &[][..]] {
        let fixture = fixture();
        run_vlm(&fixture, &dummy.url("/v1/chat/completions"), 2, extra);
        for record in request_records(&fixture.data_log) {
            assert_eq!(record["reasoning_tokens"], 4, "{extra:?}");
            assert_eq!(record["completion_tokens"], 24, "{extra:?}");
            assert_eq!(record["visible_completion_tokens"], 20, "{extra:?}");
        }
        let summary = summary_record(&fixture.data_log).expect("summary");
        assert_eq!(summary["reasoning_tokens_total"], 8, "{extra:?}");
        assert_eq!(summary["visible_completion_tokens_total"], 40, "{extra:?}");
    }
}

/// By default the original image bytes are sent; `--reencode-jpeg` opts in to
/// re-encoding. The payload size difference makes the choice observable.
#[test]
fn vlm_sends_original_bytes_unless_reencode_requested() {
    let Some(dummy) = spawn_dummy(&[]) else {
        skip("go dummy-model-server not available");
        return;
    };
    let url = dummy.url("/v1/chat/completions");

    let original = fixture();
    let source_bytes = std::fs::metadata(&original.image).expect("stat png").len() as f64;
    run_vlm(&original, &url, 2, &[]);

    let reencoded = fixture();
    run_vlm(&reencoded, &url, 2, &["--reencode-jpeg"]);

    let image_bytes = |data_log: &std::path::Path| -> f64 {
        let records = request_records(data_log);
        assert!(!records.is_empty(), "no request records");
        let bytes = records[0]["modality_metrics"]["image_bytes"]
            .as_f64()
            .expect("image_bytes");
        assert_eq!(
            records[0]["modality_metrics"]["image_count"].as_f64(),
            Some(1.0)
        );
        bytes
    };

    assert_eq!(
        image_bytes(&original.data_log),
        source_bytes,
        "default run must send the source bytes unchanged"
    );
    assert_ne!(
        image_bytes(&reencoded.data_log),
        source_bytes,
        "--reencode-jpeg must replace the source bytes"
    );

    assert_eq!(
        run_config(&original.data_log)["reencode_jpeg"],
        serde_json::json!(false)
    );
    assert_eq!(
        run_config(&reencoded.data_log)["reencode_jpeg"],
        serde_json::json!(true)
    );
}

/// Warmup requests must still be written to the data log (tagged `warmup`),
/// not dropped by a completion-order skip. Shared summary excludes them.
#[test]
fn vlm_warmup_requests_are_logged_not_dropped() {
    let Some(dummy) = spawn_dummy(&[]) else {
        skip("go dummy-model-server not available");
        return;
    };
    let fixture = fixture();
    run_vlm(
        &fixture,
        &dummy.url("/v1/chat/completions"),
        3,
        &["--warmup-requests", "1"],
    );

    let records = request_records(&fixture.data_log);
    assert_eq!(
        records.len(),
        3,
        "warmup requests must still be logged as request records"
    );
    let warmup = records.iter().filter(|r| r["phase"] == "warmup").count();
    assert_eq!(warmup, 1, "expected one warmup-phase record");
    let measure = records.iter().filter(|r| r["phase"] == "measure").count();
    assert_eq!(measure, 2, "expected two measure-phase records");

    let summary = summary_record(&fixture.data_log).expect("shared summary");
    assert_eq!(
        summary["latency_s"]["n"], 2,
        "warmup request must not be measured"
    );
}

/// F-10: VLM honors --system-prompt (empty disables), --min-tokens, and stamps
/// effective_system_prompt like the LLM binary.
#[test]
fn vlm_honors_system_prompt_and_min_tokens() {
    let Some(dummy) = spawn_dummy(&[]) else {
        skip("go dummy-model-server not available");
        return;
    };
    let fixture = fixture();
    run_vlm(
        &fixture,
        &dummy.url("/v1/chat/completions"),
        1,
        &["--system-prompt", "", "--min-tokens", "3", "--ignore-eos"],
    );

    let summary = summary_record(&fixture.data_log).expect("shared summary");
    let config = summary.get("config").expect("config");
    assert!(
        config["effective_system_prompt"].is_null(),
        "empty --system-prompt must disable the system message"
    );
    assert_eq!(config["common"]["min_tokens"], 3);
    assert_eq!(config["common"]["ignore_eos"], true);
    let body = &config["body_template"];
    let body_str = body.to_string();
    assert!(
        !body_str.contains("\"role\":\"system\"") && !body_str.contains("\"role\": \"system\""),
        "body_template must omit system message when disabled: {body_str}"
    );
    assert_eq!(body["min_tokens"], 3);
    assert_eq!(body["ignore_eos"], true);
}

#[test]
fn vlm_mid_stream_error_is_api_error() {
    let Some(dummy) = spawn_dummy(&["-error-rate", "1"]) else {
        skip("go dummy-model-server not available");
        return;
    };
    let fixture = fixture();
    run_vlm(
        &fixture,
        &dummy.url("/v1/chat/completions"),
        1,
        &["--streaming"],
    );
    let records = request_records(&fixture.data_log);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["error"]["kind"], "api_error");
}

fn png_data_url() -> String {
    use base64::Engine;
    format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(tiny_png())
    )
}

/// Inline base64 `data:` image URLs load like local files instead of being
/// read as a file path.
#[test]
fn vlm_accepts_base64_data_url_images() {
    let Some(dummy) = spawn_dummy(&[]) else {
        skip("go dummy-model-server not available");
        return;
    };
    let fixture = fixture_with_rows(|_| {
        vec![format!(
            r#"{{"prompt":"Describe this image","image_url":"{}"}}"#,
            png_data_url()
        )]
    });
    run_vlm(&fixture, &dummy.url("/v1/chat/completions"), 2, &[]);

    let records = request_records(&fixture.data_log);
    assert_eq!(records.len(), 2, "expected one record per request");
    for record in &records {
        assert!(
            record["error"].is_null(),
            "data: URL request failed: {}",
            record["error"]
        );
        assert_eq!(record["modality_metrics"]["image_count"], 1.0);
        assert_eq!(
            record["modality_metrics"]["image_bytes"].as_f64(),
            Some(tiny_png().len() as f64),
            "data: URL bytes must be sent unchanged"
        );
    }
}

/// One prompt file can mix local paths, data: URLs, and image_urls arrays
/// holding both.
#[test]
fn vlm_mixed_file_and_data_url_prompt_file() {
    let Some(dummy) = spawn_dummy(&[]) else {
        skip("go dummy-model-server not available");
        return;
    };
    let fixture = fixture_with_rows(|image| {
        let path = image.to_str().unwrap().to_string();
        let data = png_data_url();
        vec![
            format!(r#"{{"prompt":"File","image_url":"{path}"}}"#),
            format!(r#"{{"prompt":"Inline","image_url":"{data}"}}"#),
            format!(r#"{{"prompt":"Both","image_urls":["{path}","{data}"]}}"#),
        ]
    });
    run_vlm(&fixture, &dummy.url("/v1/chat/completions"), 3, &[]);

    let records = request_records(&fixture.data_log);
    assert_eq!(records.len(), 3, "expected one record per prompt row");
    let mut counts: Vec<f64> = records
        .iter()
        .map(|r| {
            assert!(r["error"].is_null(), "request failed: {}", r["error"]);
            r["modality_metrics"]["image_count"]
                .as_f64()
                .expect("image_count")
        })
        .collect();
    counts.sort_by(f64::total_cmp);
    assert_eq!(counts, vec![1.0, 1.0, 2.0]);
}

/// A corrupt data: URL becomes a classified per-request error that names the
/// scheme, not a crash or a misleading "file not found".
#[test]
fn vlm_corrupt_data_url_is_a_named_error_record() {
    let Some(dummy) = spawn_dummy(&[]) else {
        skip("go dummy-model-server not available");
        return;
    };
    let fixture = fixture_with_rows(|_| {
        vec![r#"{"prompt":"Bad","image_url":"data:image/png;base64,***not-base64***"}"#.to_string()]
    });
    run_vlm(&fixture, &dummy.url("/v1/chat/completions"), 1, &[]);

    let records = request_records(&fixture.data_log);
    assert_eq!(records.len(), 1);
    let error = records[0]["error"].to_string();
    assert!(
        error.contains("invalid base64 in data: URL"),
        "error must name the data: scheme: {error}"
    );
    assert!(
        !error.contains("Failed to read local image file"),
        "data: URL must not be read as a path: {error}"
    );
}

fn one_pixel_png() -> Vec<u8> {
    let image = image::RgbaImage::from_pixel(1, 1, image::Rgba([0, 0, 0, 255]));
    let mut bytes = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(image)
        .write_to(&mut bytes, image::ImageFormat::Png)
        .expect("encode png");
    bytes.into_inner()
}

/// Under -strict-media the dummy rejects a 1x1 image the way vision encoders
/// do; the client records a classified HTTP error, not a crash.
#[test]
fn vlm_strict_media_rejects_one_pixel_image_as_classified_error() {
    let run = |dummy: &common::Dummy| -> Vec<serde_json::Value> {
        let fixture = fixture();
        std::fs::write(&fixture.image, one_pixel_png()).expect("write 1x1 png");
        run_vlm(&fixture, &dummy.url("/v1/chat/completions"), 1, &[]);
        request_records(&fixture.data_log)
    };

    let Some(strict) = spawn_dummy(&[]) else {
        skip("go dummy-model-server not available");
        return;
    };
    let records = run(&strict);
    assert_eq!(records.len(), 1);
    let error = &records[0]["error"];
    assert_eq!(error["kind"], "http_status", "error record: {error}");
    assert_eq!(error["status"], 400, "error record: {error}");

    let Some(permissive) = common::spawn_dummy_permissive(&[]) else {
        skip("go dummy-model-server not available");
        return;
    };
    let records = run(&permissive);
    assert!(
        records[0]["error"].is_null(),
        "permissive dummy accepts a 1x1 image: {}",
        records[0]["error"]
    );
}
