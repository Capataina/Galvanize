mod common;

use std::process::Command;

#[test]
fn passes_subcommand_lists_fuse_bins() {
    let out = Command::new(common::galv_bin())
        .arg("passes")
        .output()
        .expect("run galv passes");
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("--fuse-bins"), "stdout was:\n{stdout}");
    assert!(stdout.contains("[test]"), "stdout was:\n{stdout}");
}

#[test]
fn help_mentions_test_and_compare_flags() {
    let out = Command::new(common::galv_bin())
        .args(["test", "--help"])
        .output()
        .expect("run galv test --help");
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("--fuse-bins"));
    assert!(stdout.contains("--compare"));
    assert!(stdout.contains("--integration-only"));
}

#[test]
fn cargo_galv_subcommand_handles_cargo_dispatch() {
    let cargo_galv = std::path::PathBuf::from(env!("CARGO_BIN_EXE_cargo-galv"));
    let bin_dir = cargo_galv.parent().expect("cargo-galv parent dir");

    // 1. Simulated `cargo galv passes` argv (`["cargo-galv", "galv", "passes"]`).
    let direct = Command::new(&cargo_galv)
        .args(["galv", "passes"])
        .output()
        .expect("run cargo-galv galv passes");
    assert!(direct.status.success());
    let direct_out = String::from_utf8_lossy(&direct.stdout);
    assert!(direct_out.contains("--fuse-bins"));
    assert!(direct_out.contains("--zero-link"));
    assert!(direct_out.contains("--stream"));

    // 2. Real `cargo galv --version` dispatch through Cargo's PATH subcommand discovery.
    let mut path_entries = vec![bin_dir.to_path_buf()];
    if let Some(existing) = std::env::var_os("PATH") {
        path_entries.extend(std::env::split_paths(&existing));
    }
    let joined_path = std::env::join_paths(path_entries).expect("join PATH");

    let via_cargo = Command::new(env!("CARGO"))
        .args(["galv", "--version"])
        .env("PATH", joined_path)
        .output()
        .expect("run cargo galv --version");
    assert!(
        via_cargo.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&via_cargo.stderr)
    );
    let version_out = String::from_utf8_lossy(&via_cargo.stdout);
    assert!(
        version_out.contains(env!("CARGO_PKG_VERSION")),
        "unexpected version output: {version_out}"
    );
}
