// Copyright (c) 2026 Metrum AI, Inc.
// SPDX-License-Identifier: Apache-2.0

use serde_json::Value;
use std::{fs, path::Path, process::Command};

#[test]
fn native_start_preserves_manifest_arguments_and_records_observed_engine() {
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("state");
    let serve_out = root.path().join("serve-out");
    let serving = Path::new(".claude/skills/campaign/serving/ci-smoke.yaml");
    let fixture = root.path().join(serving);
    fs::create_dir_all(fixture.parent().unwrap()).unwrap();
    fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join(serving),
        fixture,
    )
    .unwrap();
    fs::create_dir(&state).unwrap();
    let helper = root.path().join("scripts/validation/cert/native_server.py");
    fs::create_dir_all(helper.parent().unwrap()).unwrap();
    let wrapper = Path::new("scripts/validation/cert/native_python.sh");
    // Exercise xtask's command and evidence contract with an offline stand-in
    // for the native launcher. The native launcher has its own runtime tests.
    fs::write(
        root.path().join(wrapper),
        "exec /usr/bin/python3 -I -S \"$@\"\n",
    )
    .unwrap();
    let config = root.path().join("frozen.json");
    fs::write(&config, "{}").unwrap();
    fs::write(&helper, concat!(
        "import json,pathlib,sys\n",
        "assert sys.argv[1] == 'start' and '--image' not in sys.argv\n",
        "state = pathlib.Path(sys.argv[sys.argv.index('--state-dir')+1])\n",
        "flags = sys.argv[sys.argv.index('--')+1:]\n",
        "assert flags == ['--chat-template', 'template with spaces']\n",
        "assert sys.argv[sys.argv.index('--modality')+1] == 'llm'\n",
        "(state/'native-provenance.json').write_text(json.dumps({'engine':'vllm','version':'1.2'}))\n"
    )).unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .env("SERVE_OUT", &serve_out)
        .args(["serve", "llm", "start", "--root"])
        .arg(root.path())
        .args([
            "--mode",
            "native",
            "--cert-owner",
            &"a".repeat(32),
            "--native-state-dir",
        ])
        .arg(state)
        .args(["--native-config"])
        .arg(config)
        .args([
            "--model-revision",
            &"b".repeat(40),
            "--native-args-json",
            r#"["--chat-template","template with spaces"]"#,
            "--notes",
            "Fixture engine",
            "--sources",
            "https://example.org/",
        ])
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let sut: Value =
        serde_json::from_slice(&fs::read(serve_out.join("sut.json")).unwrap()).unwrap();
    assert_eq!(sut["runtime"]["name"], "vllm");
    assert_eq!(sut["runtime"]["version"], "1.2");
    assert!(sut["extra"]["native_provenance"].is_string());
    assert!(sut["extra"].get("image").is_none());
}
