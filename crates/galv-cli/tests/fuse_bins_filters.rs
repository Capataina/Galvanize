mod common;

use galv_core::run_metrics::RunReport;

#[test]
fn forwards_test_filter_and_supports_integration_only_mode() {
    let fixture = common::create_fixture(
        "filter_demo",
        "",
        &[
            (
                "tests/first.rs",
                "#[test]\nfn needle_alpha() { assert_eq!(filter_demo::double(1), 2); }\n#[test]\nfn other_one() {}\n",
            ),
            (
                "tests/second.rs",
                "#[test]\nfn needle_beta() { assert_eq!(filter_demo::double(2), 4); }\n",
            ),
        ],
    );

    let out = common::run_galv(
        fixture.path(),
        &[
            "test",
            "--fuse-bins",
            "--integration-only",
            "--json",
            "--",
            "needle_",
        ],
    );
    assert!(
        out.status.success(),
        "galv failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let report: RunReport = serde_json::from_slice(&out.stdout).expect("parse RunReport JSON");
    assert_eq!(report.counts.passed, 2);
    assert_eq!(report.counts.failed, 0);
    assert_eq!(report.counts.filtered_out, 1);

    // Exact filter `-- needle_alpha --exact` must fall back to standalone so unprefixed names match.
    let exact = common::run_galv(
        fixture.path(),
        &[
            "test",
            "--fuse-bins",
            "--integration-only",
            "--json",
            "--",
            "needle_alpha",
            "--exact",
        ],
    );
    assert!(
        exact.status.success(),
        "exact filter failed:\n{}",
        String::from_utf8_lossy(&exact.stderr)
    );
    let exact_report: RunReport = serde_json::from_slice(&exact.stdout).expect("parse exact JSON");
    assert_eq!(exact_report.counts.passed, 1);
}
