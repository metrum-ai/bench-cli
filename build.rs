// Copyright (c) 2026 Metrum AI, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Capture the rustc version used for this build (no wall-clock datetime).

fn git(args: &[&str]) -> Option<String> {
    let output = std::process::Command::new("git").args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8(output.stdout).ok()?.trim().to_string())
}

fn source_revision() -> Option<String> {
    println!("cargo:rerun-if-env-changed=BENCH_BUILD_GIT_SHA");
    if let Some(value) = std::env::var_os("BENCH_BUILD_GIT_SHA") {
        let sha = value
            .to_str()
            .filter(|sha| sha.len() == 40 && sha.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .expect("BENCH_BUILD_GIT_SHA must be exactly 40 hexadecimal characters");
        return Some(sha.to_ascii_lowercase());
    }
    let package_stamp = std::path::Path::new(".cargo_vcs_info.json");
    if package_stamp.exists() {
        println!("cargo:rerun-if-changed={}", package_stamp.display());
        let stamp: serde_json::Value =
            serde_json::from_slice(&std::fs::read(package_stamp).ok()?).ok()?;
        return stamp["git"]["sha1"].as_str().map(str::to_owned);
    }
    if !std::path::Path::new(".git").exists() {
        return None;
    }
    // Track HEAD in detached checkouts and the branch ref in worktrees.
    for reference in [
        Some("HEAD".to_owned()),
        git(&["symbolic-ref", "-q", "HEAD"]),
    ]
    .into_iter()
    .flatten()
    {
        if let Some(path) = git(&["rev-parse", "--git-path", &reference]) {
            println!("cargo:rerun-if-changed={path}");
        }
    }
    git(&["rev-parse", "HEAD"])
}

fn main() {
    if let Some(sha) = source_revision()
        .filter(|sha| sha.len() == 40 && sha.bytes().all(|byte| byte.is_ascii_hexdigit()))
    {
        println!("cargo:rustc-env=BENCH_BUILD_GIT_SHA={sha}");
    }
    let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".to_string());
    let output = std::process::Command::new(&rustc)
        .arg("--version")
        .output()
        .unwrap_or_else(|e| panic!("failed to run `{rustc} --version`: {e}"));
    let version = String::from_utf8_lossy(&output.stdout);
    let version = version.trim();
    println!("cargo:rustc-env=RUSTC_VERSION_STRING={version}");
    println!("cargo:rerun-if-env-changed=RUSTC");
}
