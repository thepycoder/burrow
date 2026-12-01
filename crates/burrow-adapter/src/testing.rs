//! Test support shared by the adapter and daemon test suites.

use std::path::PathBuf;
use std::sync::OnceLock;

/// Path to the `fake-claude` binary, building it on first use.
///
/// `BURROW_FAKE_CLAUDE` overrides the path. Otherwise runs
/// `cargo build -p fake-claude` into the same target dir as the running test.
pub fn fake_claude_bin() -> PathBuf {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        if let Some(p) = std::env::var_os("BURROW_FAKE_CLAUDE") {
            return PathBuf::from(p);
        }
        // target/<profile>/deps/<test-exe>  →  target/<profile>
        let exe = std::env::current_exe().expect("current_exe");
        let profile_dir = exe
            .parent()
            .and_then(|p| p.parent())
            .expect("target dir")
            .to_path_buf();
        let target_dir = profile_dir.parent().expect("target root").to_path_buf();
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
        let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../Cargo.toml");
        let mut cmd = std::process::Command::new(cargo);
        cmd.args(["build", "--quiet", "-p", "fake-claude", "--manifest-path"])
            .arg(&manifest)
            .env("CARGO_TARGET_DIR", &target_dir);
        if profile_dir.file_name().is_some_and(|n| n == "release") {
            cmd.arg("--release");
        }
        let status = cmd.status().expect("run cargo build -p fake-claude");
        assert!(status.success(), "building fake-claude failed");
        let bin = profile_dir.join(format!("fake-claude{}", std::env::consts::EXE_SUFFIX));
        assert!(bin.exists(), "fake-claude not found at {}", bin.display());
        bin
    })
    .clone()
}
