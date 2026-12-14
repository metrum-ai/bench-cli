// Copyright (c) 2026 Metrum AI, Inc.
// SPDX-License-Identifier: Apache-2.0

//! BC-CLI-003 exercises the stdio wire protocol using an independent client.
#![cfg(unix)]

mod common;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const SECRET: &str = "fixture-only-credential-for-redaction";

struct Client {
    child: Child,
    input: ChildStdin,
    output: mpsc::Receiver<String>,
    sequence: u64,
    progress: usize,
    resource_updates: usize,
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Client {
    fn start(dir: &Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_metrum-ai-bench-cli"))
            .args(["mcp", "--config", "config.json"])
            .current_dir(dir)
            .env("TMPDIR", dir)
            .env_remove("OPENAI_API_KEY")
            .env_remove("METRUM_AI_BENCH_API_KEY")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, output) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout)
                .lines()
                .map_while(std::result::Result::ok)
            {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            input,
            output,
            sequence: 0,
            progress: 0,
            resource_updates: 0,
        }
    }
    fn rpc(&mut self, method: &str, params: Value) -> Value {
        self.sequence += 1;
        writeln!(
            self.input,
            "{}",
            json!({"jsonrpc":"2.0","id":self.sequence,"method":method,"params":params})
        )
        .unwrap();
        loop {
            let line = self
                .output
                .recv_timeout(Duration::from_secs(15))
                .expect("MCP response deadline");
            assert!(!line.contains(SECRET), "credential appeared on MCP stdout");
            let msg: Value = serde_json::from_str(&line).unwrap();
            if msg["method"] == "notifications/progress" {
                self.progress += 1;
            }
            if msg["method"] == "notifications/resources/updated" {
                self.resource_updates += 1;
            }
            if msg["id"] == self.sequence {
                return msg;
            }
        }
    }
    fn tool(&mut self, name: &str, args: Value) -> Value {
        self.rpc("tools/call", json!({"name":name,"arguments":args,"_meta":{"progressToken":format!("p{}",self.sequence)}}))
    }
    fn ok(&mut self, name: &str, args: Value) -> Value {
        let msg = self.tool(name, args);
        assert!(
            msg.get("error").is_none() && msg["result"]["isError"] != true,
            "{msg}"
        );
        msg["result"]["structuredContent"].clone()
    }
    fn rejected(&mut self, name: &str, args: Value) {
        let msg = self.tool(name, args);
        assert!(
            msg.get("error").is_some() || msg["result"]["isError"] == true,
            "{msg}"
        );
    }
    fn wait_run(&mut self, run: &Value) -> Value {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let status = self.ok("run_status", json!({"run_id":run}));
            if !matches!(status["state"].as_str(), Some("running" | "cancelling")) {
                return status;
            }
            assert!(Instant::now() < deadline, "run did not finish");
            std::thread::sleep(Duration::from_millis(15));
        }
    }
    fn plan_and_start(&mut self, requests: u32, rate: f64, bytes: u64) -> Value {
        let plan = self.ok(
            "plan_run",
            json!({"workload":"chat","requests":requests,"request_rate":rate,"output_bytes":bytes}),
        );
        let args = json!({"plan_hash":plan["plan_hash"]});
        let id = self.ok("start_run", args.clone())["run_id"].clone();
        self.rejected("start_run", args);
        id
    }
}

#[test]
fn catalog_mcp_workflow_and_limits() {
    let dummy = common::spawn_dummy(&["-latency", "5ms"])
        .expect("certification requires dummy-model-server");
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    let url = dummy.url("/v1/chat/completions");
    std::fs::write(
        dir.join("endpoints.json"),
        json!([{"name":format!("local-{SECRET}"),"url":url,"api_key":SECRET}]).to_string(),
    )
    .unwrap();
    std::fs::write(dir.join("prompts.jsonl"), "{\"prompt\":\"Hi\"}\n").unwrap();
    common::flaky_telemetry_yaml(dir, common::spawn_flaky_metrics(usize::MAX));
    let cap = 512 * 1024;
    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    silent.set_nonblocking(true).unwrap();
    let silent_url = format!(
        "http://{}/v1/chat/completions",
        silent.local_addr().unwrap()
    );
    std::fs::write(
        dir.join("silent.json"),
        json!([{"url":silent_url,"api_key":SECRET}]).to_string(),
    )
    .unwrap();
    let mut config = json!({"caps":{"requests":20,"concurrency":2,"request_rate":10.0,"duration_s":10,"output_bytes":cap},
      "workloads":{"chat":{"modality":"llm","model":"dummy","dataset":"prompts.jsonl","endpoints_file":"endpoints.json","telemetry":"telemetry.yaml"}}});
    config["workloads"]["plan-only"] = json!({"modality":"llm","model":"dummy","dataset":"prompts.jsonl","endpoints_file":"silent.json"});
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("test-data");
    for (modality, route, record) in [
        (
            "asr",
            "/v1/audio/transcriptions",
            json!({"id":"test","path":fixtures.join("asr/1089-134686-0030.wav"),"format":"wav"}),
        ),
        (
            "vlm",
            "/v1/chat/completions",
            json!({"prompt":"Describe this.","image_url":fixtures.join("vlm/shapes-512.png")}),
        ),
        ("imagegen", "/v1", json!({"id":"test","prompt":"A tree"})),
    ] {
        let endpoints = format!("{modality}-endpoints.json");
        let dataset = format!("{modality}.jsonl");
        let file = if modality == "imagegen" {
            json!({"endpoints":[{"name":"local","url":dummy.url(route)}]})
        } else {
            json!([{"name":"local","url":dummy.url(route),"api_key":SECRET}])
        };
        std::fs::write(dir.join(&endpoints), file.to_string()).unwrap();
        std::fs::write(dir.join(&dataset), format!("{record}\n")).unwrap();
        config["workloads"][modality] = json!({"modality":modality,"model":"dummy","dataset":dataset,"endpoints_file":endpoints});
    }
    config["workloads"]["parquet"] = json!({"modality":"llm","model":"dummy","dataset":"prompts.jsonl","endpoints_file":"endpoints.json","output_format":"parquet","telemetry":"telemetry.yaml"});
    std::fs::write(
        dir.join("sut.json"),
        json!({"gpu":{"count":2,"model":"test"},"runtime":{"name":"dummy","version":"1"}})
            .to_string(),
    )
    .unwrap();
    config["workloads"]["chat"]["sut"] = json!("sut.json");
    let archive = dir.join("archived-run.json");
    std::fs::write(&archive, "{}").unwrap();
    config["analytics_archives"] = json!({"fixture":"archived-run.json"});
    std::fs::write(dir.join("config.json"), config.to_string()).unwrap();
    let mut c = Client::start(dir);
    let init=c.rpc("initialize",json!({"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"protocol-test","version":"1"}}));
    assert!(
        init["result"]["capabilities"]["tools"].is_object(),
        "{init}"
    );
    assert_eq!(init["result"]["serverInfo"]["name"], "metrum-ai-bench-cli");
    assert_eq!(
        init["result"]["serverInfo"]["version"],
        env!("CARGO_PKG_VERSION")
    );
    writeln!(
        c.input,
        "{}",
        json!({"jsonrpc":"2.0","method":"notifications/initialized"})
    )
    .unwrap();
    let tools = c.rpc("tools/list", json!({}));
    assert_eq!(tools["result"]["tools"].as_array().unwrap().len(), 9);
    assert_eq!(
        c.rpc("resources/list", json!({}))["result"]["resources"],
        json!([])
    );
    let capabilities = c.ok("list_capabilities", json!({}));
    assert!(capabilities["workloads"]
        .as_array()
        .unwrap()
        .iter()
        .any(|w| w["name"] == "chat"));
    c.ok("plan_run", json!({"workload":"plan-only"}));
    assert_eq!(
        silent.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    let plan = c.ok("plan_run", json!({"workload":"chat","requests":2}));
    assert_eq!(plan["plan"]["endpoints"], json!([url]));
    assert_eq!(plan["plan"]["telemetry_sources"], json!(["flaky"]));
    c.rejected("plan_run", json!({"workload":"https://unlisted.example"}));
    for (key, v) in [
        ("requests", json!(21)),
        ("concurrency", json!(3)),
        ("request_rate", json!(11)),
        ("duration_s", json!(11)),
        ("output_bytes", json!(cap + 1)),
        ("api_key", json!(SECRET)),
        ("endpoint", json!("https://unlisted.example")),
    ] {
        c.rejected("plan_run", json!({"workload":"chat",(key):v}));
    }
    c.rejected("start_run", json!({"plan_hash":"unplanned"}));
    c.rejected(
        "start_run",
        json!({"plan_hash":plan["plan_hash"],"api_key":SECRET}),
    );
    let mut ids = Vec::new();
    let mut rates = Vec::new();
    for _ in 0..2 {
        let id = c.plan_and_start(2, 10.0, cap);
        let status_uri = format!("bench://runs/{}/status.json", id.as_str().unwrap());
        assert!(c
            .rpc("resources/subscribe", json!({"uri":status_uri}))
            .get("error")
            .is_none());
        let status = c.wait_run(&id);
        assert_eq!(status["state"], "complete", "{status}");
        assert_eq!(status["requests_completed"], 2);
        assert_eq!(status["errors"], 0);
        let summary = c.ok("get_summary", json!({"run_id":id}));
        let uri = format!("bench://runs/{}/requests.jsonl", id.as_str().unwrap());
        let resource = c.rpc("resources/read", json!({"uri":uri}));
        let text = resource["result"]["contents"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("[REDACTED]"),
            "fixture endpoint alias should exercise redaction"
        );
        let disk = std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.path().join(id.as_str().unwrap()).join("requests.jsonl"))
            .find(|p| p.is_file())
            .unwrap();
        let cli_text = std::fs::read_to_string(&disk).unwrap();
        assert!(
            cli_text.contains(SECRET),
            "positive control for credential redaction"
        );
        let expected: Vec<Value> = cli_text
            .replace(SECRET, "[REDACTED]")
            .lines()
            .map(|s| serde_json::from_str(s).unwrap())
            .collect();
        let cli_rows: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(cli_rows, expected);
        assert_eq!(cli_rows.last().unwrap(), &summary);
        assert!(cli_rows
            .iter()
            .filter(|r| r["schema_version"] == metrum_ai_bench::record::SCHEMA_VERSION_REQUEST)
            .all(|r| r["run_id"] == id));
        let manifest = dir.join("analysis.json");
        let telem = disk.with_file_name("telemetry.ndjson");
        let options =
            json!({"point":{"ttft_s":1.0,"reasoning_enabled":false,"cache_hit_share":0.0}});
        c.rejected("analyze_runs", json!({"runs":[{"run_id":id}]}));
        std::fs::write(
            &manifest,
            serde_json::to_vec(
                &json!({"runs":[{"data_log":disk,"telemetry":telem}],"options":options}),
            )
            .unwrap(),
        )
        .unwrap();
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_metrum-ai-bench-cli"))
            .arg("analytics")
            .arg("--manifest")
            .arg(&manifest)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let cli_analysis: Value = serde_json::from_slice(&output.stdout).unwrap();
        let mcp_analysis = c.ok(
            "analyze_runs",
            json!({"runs":[{"run_id":id}],"options":options}),
        );
        assert_eq!(mcp_analysis, cli_analysis);
        assert_eq!(mcp_analysis["points"][0]["normalization"]["gpu_count"], 2);
        std::fs::write(
            &archive,
            serde_json::to_vec(&json!({"runs":[{"data_log":disk,"telemetry":telem}]})).unwrap(),
        )
        .unwrap();
        assert_eq!(
            c.ok(
                "analyze_runs",
                json!({"runs":[{"archive":"fixture"}],"options":options})
            ),
            cli_analysis
        );
        c.rejected(
            "analyze_runs",
            json!({"runs":[{"archive":"../../config.json"}]}),
        );
        let schema: Value = serde_json::from_str(include_str!(
            "../external-docs/static/schemas/metrum-ai-bench-cli.analytics.v1.schema.json"
        ))
        .unwrap();
        assert!(jsonschema::validator_for(&schema)
            .unwrap()
            .is_valid(&cli_analysis));
        c.rejected(
            "analyze_runs",
            json!({"runs":[{"run_id":id}],"options":{"include_cost":true}}),
        );
        rates.push(summary["requests_per_second"].as_f64().unwrap());
        let telemetry = c.ok("query_telemetry", json!({"run_id":id}));
        assert!(telemetry["aggregates"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["metric"] == "all_smi_gpu_utilization" && r["distribution"]["min"] == 50.0));
        ids.push(id);
    }
    for modality in ["vlm", "asr", "imagegen"] {
        let plan = c.ok("plan_run", json!({"workload":modality}));
        let id = c.ok("start_run", json!({"plan_hash":plan["plan_hash"]}))["run_id"].clone();
        let status = c.wait_run(&id);
        assert_eq!(status["state"], "complete", "{modality}: {status}");
        assert_eq!(status["requests_completed"], 1, "{modality}");
        assert_eq!(status["errors"], 0, "{modality}");
    }
    check_parquet_resources(&mut c);
    let comparison = c.ok("compare_runs", json!({"run_ids":ids}));
    assert_eq!(
        comparison["schema_version"],
        "metrum-ai-bench-cli.cross-run.v1"
    );
    assert_eq!(comparison["runs"], 2);
    assert_eq!(
        comparison["requests_per_second"]["min"].as_f64(),
        Some(rates[0].min(rates[1]))
    );
    let uri = format!(
        "bench://runs/{}/../../config.json",
        ids[0].as_str().unwrap()
    );
    assert!(c
        .rpc("resources/read", json!({"uri":uri}))
        .get("error")
        .is_some());

    let cancel = c.plan_and_start(20, 2.0, cap);
    let uri = format!("bench://runs/{}/status.json", cancel.as_str().unwrap());
    c.rpc("resources/subscribe", json!({"uri":uri}));
    let initial = c.resource_updates;
    let deadline = Instant::now() + Duration::from_secs(5);
    while c.resource_updates == initial {
        let status = c.ok("run_status", json!({"run_id":cancel}));
        assert_eq!(status["state"], "running");
        assert!(
            Instant::now() < deadline,
            "missing progress during background run"
        );
        std::thread::sleep(Duration::from_millis(30));
    }
    c.rpc("resources/unsubscribe", json!({"uri":uri}));
    c.ok("cancel_run", json!({"run_id":cancel}));
    let status = c.wait_run(&cancel);
    assert_eq!(status["state"], "cancelled");
    assert!(status["requests_completed"].as_u64().unwrap() < 20);
    assert_eq!(
        c.ok("get_summary", json!({"run_id":cancel}))["partial"],
        true
    );
    let deadline_plan = c.ok(
        "plan_run",
        json!({"workload":"chat","requests":20,"request_rate":1,"duration_s":1}),
    );
    let timed =
        c.ok("start_run", json!({"plan_hash":deadline_plan["plan_hash"]}))["run_id"].clone();
    let status = c.wait_run(&timed);
    assert_eq!(status["state"], "timed_out");
    assert!(status["requests_completed"].as_u64().unwrap() < 20);
    let limited = c.plan_and_start(2, 10.0, 128);
    assert_ne!(c.wait_run(&limited)["state"], "complete");
    let out = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path().join(limited.as_str().unwrap()))
        .find(|p| p.is_dir())
        .unwrap();
    let bytes: u64 = std::fs::read_dir(out)
        .unwrap()
        .map(|e| e.unwrap().metadata().unwrap().len())
        .sum();
    assert!(bytes <= 128);
    assert!(c.progress > 0);
    // A changed operator file must never redirect a previously resolved plan.
    let plan = c.ok("plan_run", json!({"workload":"chat"}));
    std::fs::copy(dir.join("silent.json"), dir.join("endpoints.json")).unwrap();
    let id = c.ok("start_run", json!({"plan_hash":plan["plan_hash"]}))["run_id"].clone();
    assert_eq!(c.wait_run(&id)["state"], "failed");
    assert_eq!(
        silent.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

fn check_parquet_resources(c: &mut Client) {
    let plan = c.ok("plan_run", json!({"workload":"parquet"}));
    let id = c.ok("start_run", json!({"plan_hash":plan["plan_hash"]}))["run_id"].clone();
    assert_eq!(c.wait_run(&id)["state"], "complete");
    let names = c.rpc("resources/list", json!({}));
    assert!(names["result"]["resources"]
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r["uri"] == format!("bench://runs/{}/request.parquet", id.as_str().unwrap())));
    let uri = format!("bench://runs/{}/request.parquet", id.as_str().unwrap());
    assert!(
        c.rpc("resources/read", json!({"uri":uri}))
            .get("error")
            .is_some(),
        "binary containing synthetic credential should be withheld"
    );
    let uri = format!("bench://runs/{}/telemetry.parquet", id.as_str().unwrap());
    let blob = c.rpc("resources/read", json!({"uri":uri}));
    assert_eq!(
        blob["result"]["contents"][0]["mimeType"], "application/vnd.apache.parquet",
        "{blob}"
    );
    use base64::Engine;
    let file = base64::engine::general_purpose::STANDARD
        .decode(blob["result"]["contents"][0]["blob"].as_str().unwrap())
        .unwrap();
    assert_eq!(&file[..4], b"PAR1");
    assert_eq!(&file[file.len() - 4..], b"PAR1");
    use parquet::file::reader::{FileReader, SerializedFileReader};
    let parquet = SerializedFileReader::new(bytes::Bytes::from(file)).unwrap();
    let metadata = parquet.metadata().file_metadata();
    assert!(metadata
        .key_value_metadata()
        .unwrap()
        .iter()
        .any(|kv| kv.key == "schema_version"
            && kv.value.as_deref() == Some("metrum-ai-bench-cli.telemetry.v3")));
    assert!(metadata.num_rows() > 0);
}
