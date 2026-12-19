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

    // 1. Cold run: builds Tier 1 (sysroot) dep-bundle once while keeping the selected crate on hot args.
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
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        let cold_zl = cold_report.zero_link.expect("cold zero_link summary");
        assert!(
            (1..=2).contains(&cold_zl.sysroot_bundles_built),
            "expected 1-2 shared sysroot bundles (test + optional bin), got: {cold_zl:?}"
        );
        assert_eq!(
            cold_zl.fallbacks, 0,
            "unexpected static fallback on cold run: {cold_zl:?}"
        );
        assert!(
            cold_zl.sysroot_cache_hits >= 1,
            "expected >= 1 sysroot cache hit, got: {cold_zl:?}"
        );
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    assert!(cold_report.zero_link.is_none());

    // 2. Edit integration test ONLY -> 0 bundles rebuilt (100% cache hit!).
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
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        let te_zl = test_edit_report
            .zero_link
            .expect("test-edit zero_link summary");
        assert_eq!(
            te_zl.sysroot_bundles_built, 0,
            "editing tests/t1.rs must NOT rebuild Tier 1 sysroot bundle: {te_zl:?}"
        );
        assert_eq!(
            te_zl.deps_bundles_built, 0,
            "editing tests/t1.rs must NOT rebuild Tier 2 deps bundle: {te_zl:?}"
        );
        assert!(te_zl.hot_links >= 1);
        assert_eq!(te_zl.fallbacks, 0);
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    assert!(test_edit_report.zero_link.is_none());

    // 3. Edit `src/lib.rs` (changing length + content so Cargo always detects the edit even
    //    within coarse filesystem mtime granularity) -> STILL 0 bundle rebuilds because selected
    //    crate `.rlib` stays on hot args, while tests immediately observe the broken implementation.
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
        "expected tests to FAIL after changing src/lib.rs double() to x * 3 + 100"
    );
    let lib_edit_report: RunReport =
        serde_json::from_slice(&lib_edit.stdout).expect("valid lib-edit JSON");
    assert_eq!(lib_edit_report.counts.failed, 2);
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        let le_zl = lib_edit_report
            .zero_link
            .expect("lib-edit zero_link summary");
        assert_eq!(
            le_zl.sysroot_bundles_built, 0,
            "editing src/lib.rs must NOT rebuild Tier 1 sysroot bundle: {le_zl:?}"
        );
        assert_eq!(
            le_zl.deps_bundles_built, 0,
            "editing src/lib.rs must NOT rebuild Tier 2 deps bundle: {le_zl:?}"
        );
        assert!(le_zl.hot_links >= 2);
        assert_eq!(le_zl.fallbacks, 0);
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    assert!(lib_edit_report.zero_link.is_none());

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
