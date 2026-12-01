//! Test support shared by the adapter and daemon test suites.

use std::path::PathBuf;
use std::sync::OnceLock;

/// Path to the `fake-claude` binary, building it on first use.
///
/// `BURROW_FAKE_CLAUDE` overrides the path. Otherwise runs
/// `cargo build -p fake-claude` (same profile and target dir as the running
/// test, inherited through the environment) and takes the executable's path
/// from cargo's JSON output, so it doesn't depend on the build-dir layout
/// (which changed in cargo 1.9x: test binaries no longer live in `deps/`).
pub fn fake_claude_bin() -> PathBuf {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        if let Some(p) = std::env::var_os("BURROW_FAKE_CLAUDE") {
            return PathBuf::from(p);
        }
        let exe = std::env::current_exe().expect("current_exe");
        let release = exe.components().any(|c| c.as_os_str() == "release");
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
        let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../Cargo.toml");
        let mut cmd = std::process::Command::new(cargo);
        cmd.args([
            "build",
            "--quiet",
            "-p",
            "fake-claude",
            "--message-format=json-render-diagnostics",
            "--manifest-path",
        ])
        .arg(&manifest)
        .stderr(std::process::Stdio::inherit());
        if release {
            cmd.arg("--release");
        }
        let out = cmd.output().expect("run cargo build -p fake-claude");
        assert!(out.status.success(), "building fake-claude failed");
        let bin = String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|v| v["reason"] == "compiler-artifact" && v["target"]["name"] == "fake-claude")
            .find_map(|v| v["executable"].as_str().map(PathBuf::from))
            .expect("cargo reported no fake-claude executable");
        assert!(bin.exists(), "fake-claude not found at {}", bin.display());
        bin
    })
    .clone()
}
