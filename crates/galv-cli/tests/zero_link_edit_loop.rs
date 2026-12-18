mod common;

use std::fs;

use galv_core::run_metrics::RunReport;

#[test]
fn two_tier_bundles_cache_hit_across_test_and_lib_edits_and_support_galv_run() {
    let fixture = common::create_fixture(
        "zl_edit_loop",
        "",
        &[
            (
                "src/main.rs",
                "fn main() { println!(\"zl-run:{}\", zl_edit_loop::double(9)); }\n",
            ),
            (
                "tests/t1.rs",
                "#[test]\nfn check_one() { assert_eq!(zl_edit_loop::double(3), 6); }\n",
            ),
            (
                "tests/t2.rs",
                "#[test]\nfn check_two() { assert_eq!(zl_edit_loop::double(4), 8); }\n",
            ),
        ],
    );

    // 1. Cold run: builds Tier 1 (ext) and Tier 2 (ws) dep-bundles.
    let cold = common::run_galv(
        fixture.path(),
        &["test", "--zero-link", "--integration-only", "--json"],
    );
    assert!(
        cold.status.success(),
        "cold zero-link failed: {}",
        String::from_utf8_lossy(&cold.stderr)
    );
    let cold_report: RunReport = serde_json::from_slice(&cold.stdout).expect("valid cold JSON");
    assert_eq!(cold_report.counts.passed, 2);
    let cold_zl = cold_report.zero_link.expect("cold zero_link summary");
    assert!(cold_zl.ext_bundles_built >= 1, "expected ext bundle built");
    assert!(cold_zl.ws_bundles_built >= 1, "expected ws bundle built");
    assert_eq!(cold_zl.fallbacks, 0);

    // 2. Edit integration test ONLY -> BOTH Tier 1 (ext) AND Tier 2 (ws) MUST be 100% cache hits!
    fs::write(
        fixture.path().join("tests/t1.rs"),
        "#[test]\nfn check_one() { assert_eq!(zl_edit_loop::double(5), 10); }\n",
    )
    .unwrap();
    let test_edit = common::run_galv(
        fixture.path(),
        &["test", "--zero-link", "--integration-only", "--json"],
    );
    assert!(
        test_edit.status.success(),
        "test-edit zero-link failed: {}",
        String::from_utf8_lossy(&test_edit.stderr)
    );
    let test_edit_report: RunReport =
        serde_json::from_slice(&test_edit.stdout).expect("valid test-edit JSON");
    assert_eq!(test_edit_report.counts.passed, 2);
    let te_zl = test_edit_report
        .zero_link
        .expect("test-edit zero_link summary");
    assert_eq!(
        te_zl.ext_bundles_built, 0,
        "editing tests/t1.rs must NOT rebuild Tier 1 ext bundle: {te_zl:?}"
    );
    assert_eq!(
        te_zl.ws_bundles_built, 0,
        "editing tests/t1.rs must NOT rebuild Tier 2 ws bundle: {te_zl:?}"
    );
    assert!(te_zl.hot_links >= 1);
    assert_eq!(te_zl.fallbacks, 0);

    // 3. Edit `src/lib.rs` (changing length + content so Cargo always detects the edit even
    //    within coarse filesystem mtime granularity) -> Tier 1 (ext) MUST STILL be 0 builds,
    //    while Tier 2 (ws) rebuilds cleanly and tests observe the broken implementation.
    fs::write(
        fixture.path().join("src/lib.rs"),
        "pub fn double(x: i32) -> i32 { x * 3 + 100 }\n",
    )
    .unwrap();
    let lib_edit = common::run_galv(
        fixture.path(),
        &["test", "--zero-link", "--integration-only", "--json"],
    );
    assert!(
        !lib_edit.status.success(),
        "expected tests to FAIL after changing src/lib.rs double() to x * 3"
    );
    let lib_edit_report: RunReport =
        serde_json::from_slice(&lib_edit.stdout).expect("valid lib-edit JSON");
    assert_eq!(lib_edit_report.counts.failed, 2);
    let le_zl = lib_edit_report
        .zero_link
        .expect("lib-edit zero_link summary");
    assert_eq!(
        le_zl.ext_bundles_built, 0,
        "editing src/lib.rs must NOT rebuild Tier 1 ext bundle: {le_zl:?}"
    );
    assert!(
        le_zl.ws_bundles_built >= 1,
        "editing src/lib.rs must rebuild Tier 2 ws bundle: {le_zl:?}"
    );
    assert_eq!(le_zl.fallbacks, 0);

    // 4. `galv run --zero-link` builds and runs the binary cleanly.
    fs::write(
        fixture.path().join("src/lib.rs"),
        "pub fn double(x: i32) -> i32 { x * 2 }\n",
    )
    .unwrap();
    let run_out = common::run_galv(fixture.path(), &["run", "--zero-link"]);
    assert!(
        run_out.status.success(),
        "galv run --zero-link failed: {}",
        String::from_utf8_lossy(&run_out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&run_out.stdout).contains("zl-run:18"),
        "expected zl-run:18 stdout, got: {}",
        String::from_utf8_lossy(&run_out.stdout)
    );
}
