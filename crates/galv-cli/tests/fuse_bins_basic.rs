mod common;

use std::process::Command;

use galv_core::run_metrics::{CompareReport, ParityStatus, TestCounts};

#[test]
fn fuses_multiple_integration_tests_with_exact_parity_and_zero_target_pollution() {
    let fixture = common::create_fixture(
        "fuse_demo",
        "",
        &[
            ("tests/common/mod.rs", "pub fn base_value() -> i32 { 10 }\n"),
            (
                "tests/alpha.rs",
                "#![allow(dead_code)]\nmod common;\n#[test]\nfn alpha_uses_lib_and_common() {\n    assert_eq!(fuse_demo::double(common::base_value()), 20);\n}\n",
            ),
            (
                "tests/beta.rs",
                "#![cfg(not(target_os = \"plan9\"))]\n#[test]\nfn beta_checks_manifest_dir() {\n    let dir = env!(\"CARGO_MANIFEST_DIR\");\n    assert!(std::path::Path::new(dir).join(\"Cargo.toml\").is_file());\n}\n",
            ),
            (
                "tests/gamma.rs",
                "#[test]\nfn gamma_invokes_cargo_bin_exe() {\n    let exe = env!(\"CARGO_BIN_EXE_fuse_demo\");\n    let out = std::process::Command::new(exe).output().unwrap();\n    assert!(out.status.success());\n    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), \"hello-from-fuse_demo\");\n}\n",
            ),
            (
                "tests/delta.rs",
                "#[test]\nfn delta_one() { assert_eq!(fuse_demo::double(3), 6); }\n#[test]\n#[ignore]\nfn delta_ignored() {}\n",
            ),
            (
                "tests/epsilon.rs",
                "#[test]\nfn epsilon_ok() { assert_eq!(fuse_demo::double(0), 0); }\n",
            ),
        ],
    );

    let out = common::run_galv(
        fixture.path(),
        &["test", "--fuse-bins", "--compare", "--json"],
    );
    assert!(
        out.status.success(),
        "galv failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let report: CompareReport =
        serde_json::from_slice(&out.stdout).expect("parse CompareReport JSON");

    // 1 unit test + 6 integration tests (5 passed + 1 ignored) = 7 total accounted tests.
    assert_eq!(
        report.parity,
        ParityStatus::Verified {
            expected: 7,
            actual: 7
        }
    );
    assert_eq!(report.baseline.counts.passed, 6);
    assert_eq!(report.baseline.counts.ignored, 1);
    assert_eq!(report.accelerated.counts, report.baseline.counts);

    assert!(
        report.accelerated.timings.binaries_linked < report.baseline.timings.binaries_linked,
        "expected fewer linked binaries: base={} acc={}",
        report.baseline.timings.binaries_linked,
        report.accelerated.timings.binaries_linked
    );
    assert!(
        report.accelerated.timings.bytes_written < report.baseline.timings.bytes_written,
        "expected fewer bytes written: base={} acc={}",
        report.baseline.timings.bytes_written,
        report.accelerated.timings.bytes_written
    );

    // Zero repo mutation & zero target/debug pollution: vanilla `cargo test` immediately afterward
    // must still pass with exact same counts.
    let vanilla = Command::new("cargo")
        .arg("test")
        .current_dir(fixture.path())
        .output()
        .expect("run post-galv vanilla cargo test");
    assert!(vanilla.status.success());
    let vanilla_counts =
        TestCounts::parse_libtest_output(&String::from_utf8_lossy(&vanilla.stdout));
    assert_eq!(vanilla_counts.passed, 6);
    assert_eq!(vanilla_counts.ignored, 1);
}
