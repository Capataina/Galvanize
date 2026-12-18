mod common;

use galv_core::run_metrics::RunReport;

#[test]
fn propagates_intentional_test_failure_with_nonzero_exit_and_diagnostics() {
    let fixture = common::create_fixture(
        "fail_demo",
        "",
        &[
            (
                "tests/good_one.rs",
                "#[test]\nfn passes_cleanly() { assert_eq!(fail_demo::double(2), 4); }\n",
            ),
            (
                "tests/broken_one.rs",
                "#[test]\nfn deliberately_fails() { assert_eq!(fail_demo::double(2), 999, \"expected failure sentinel\"); }\n",
            ),
        ],
    );

    let out = common::run_galv(fixture.path(), &["test", "--fuse-bins", "--json"]);
    assert!(
        !out.status.success(),
        "galv MUST exit non-zero on failing tests (zero false greens)"
    );

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("expected failure sentinel"),
        "expected failure message on stderr, got:\n{stderr}"
    );

    let report: RunReport = serde_json::from_slice(&out.stdout).expect("parse RunReport JSON");
    assert_eq!(report.counts.failed, 1);
    assert_eq!(report.counts.passed, 2);
    assert_ne!(report.exit_code, 0);
}

#[test]
fn rejects_unknown_package_spec_and_catches_failing_doctests() {
    let fixture = common::create_fixture(
        "docfail_demo",
        "",
        &[
            ("tests/a.rs", "#[test]\nfn ta() {}\n"),
            ("tests/b.rs", "#[test]\nfn tb() {}\n"),
        ],
    );

    // 1. Unknown `-p` must fail loudly (never false green with 0 tests).
    let bad_pkg = common::run_galv(
        fixture.path(),
        &["test", "--fuse-bins", "-p", "does-not-exist"],
    );
    assert!(!bad_pkg.status.success());
    assert!(
        String::from_utf8_lossy(&bad_pkg.stderr).contains("does-not-exist"),
        "expected unknown package error on stderr"
    );

    // 2. Failing doctest in src/lib.rs must fail default `galv test --fuse-bins`.
    std::fs::write(
        fixture.path().join("src/lib.rs"),
        "/// ```\n/// assert_eq!(docfail_demo::double(2), 999);\n/// ```\npub fn double(x: i32) -> i32 { x * 2 }\n",
    )
    .unwrap();

    let doc_fail = common::run_galv(fixture.path(), &["test", "--fuse-bins", "--json"]);
    assert!(
        !doc_fail.status.success(),
        "failing doctest must fail default galv test"
    );
    let report: RunReport = serde_json::from_slice(&doc_fail.stdout).expect("parse RunReport");
    assert_eq!(report.counts.failed, 1);
}
