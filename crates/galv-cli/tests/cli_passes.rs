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
