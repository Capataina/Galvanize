mod common;

use std::fs;

use galv_core::run_metrics::RunReport;

#[test]
fn warm_cache_reuses_fused_binary_and_invalidates_on_include_str_edit() {
    let fixture = common::create_fixture(
        "cache_demo",
        "",
        &[
            ("tests/data.txt", "version-1"),
            (
                "tests/alpha.rs",
                "#[test]\nfn reads_embedded_data() {\n    let s = include_str!(\"data.txt\");\n    assert!(s.starts_with(\"version-\"));\n}\n",
            ),
            (
                "tests/beta.rs",
                "#[test]\nfn beta_math() { assert_eq!(cache_demo::double(3), 6); }\n",
            ),
            (
                "tests/gamma.rs",
                "#[test]\nfn gamma_math() { assert_eq!(cache_demo::double(4), 8); }\n",
            ),
        ],
    );

    // 1. Cold run: compiles & links 1 fused binary and populates 1-slot warm cache.
    let cold = common::run_galv(
        fixture.path(),
        &[
            "test",
            "--fuse-bins",
            "--integration-only",
            "--fuse-shards",
            "1",
            "--json",
        ],
    );
    assert!(
        cold.status.success(),
        "cold run failed: {}",
        String::from_utf8_lossy(&cold.stderr)
    );
    let cold_report: RunReport = serde_json::from_slice(&cold.stdout).expect("valid cold JSON");
    assert_eq!(cold_report.counts.passed, 3);
    assert!(
        cold_report.timings.binaries_linked >= 1,
        "expected cold run to link fused binary"
    );

    // 2. Warm re-run: zero edits -> cache HIT (0 links, headline mentions `cached`).
    let warm = common::run_galv(
        fixture.path(),
        &[
            "test",
            "--fuse-bins",
            "--integration-only",
            "--fuse-shards",
            "1",
            "--json",
        ],
    );
    assert!(
        warm.status.success(),
        "warm run failed: {}",
        String::from_utf8_lossy(&warm.stderr)
    );
    let warm_report: RunReport = serde_json::from_slice(&warm.stdout).expect("valid warm JSON");
    assert_eq!(warm_report.counts.passed, 3);
    assert_eq!(
        warm_report.timings.binaries_linked, 0,
        "expected 0 links on warm cache hit, got {:?}",
        warm_report.timings
    );
    assert!(
        warm_report.plans[0].headline.contains("cached"),
        "expected cached headline, got: {}",
        warm_report.plans[0].headline
    );

    // 3. Edit non-.rs `include_str!` data file -> dep-info MUST invalidate cache and rebuild.
    fs::write(fixture.path().join("tests/data.txt"), "version-2-changed").unwrap();
    fs::write(
        fixture.path().join("tests/alpha.rs"),
        "#[test]\nfn reads_embedded_data() {\n    assert_eq!(include_str!(\"data.txt\"), \"version-2-changed\");\n}\n",
    )
    .unwrap();
    let edited = common::run_galv(
        fixture.path(),
        &[
            "test",
            "--fuse-bins",
            "--integration-only",
            "--fuse-shards",
            "1",
            "--json",
        ],
    );
    assert!(
        edited.status.success(),
        "edited run failed: {}",
        String::from_utf8_lossy(&edited.stderr)
    );
    let edited_report: RunReport =
        serde_json::from_slice(&edited.stdout).expect("valid edited JSON");
    assert_eq!(edited_report.counts.passed, 3);
    assert!(
        edited_report.timings.binaries_linked >= 1,
        "expected rebuild after include_str! edit"
    );

    // 3b. Edit linked workspace `src/lib.rs` (changing length + content so Cargo always rebuilds
    //     the `.rlib` at the same path) -> MUST invalidate warm cache!
    fs::write(
        fixture.path().join("src/lib.rs"),
        "pub fn double(x: i32) -> i32 { x * 3 + 100 }\n",
    )
    .unwrap();
    let lib_edited = common::run_galv(
        fixture.path(),
        &[
            "test",
            "--fuse-bins",
            "--integration-only",
            "--fuse-shards",
            "1",
            "--json",
        ],
    );
    assert!(
        !lib_edited.status.success(),
        "expected tests to FAIL after breaking src/lib.rs (must not return stale warm cache hit)"
    );
    let lib_report: RunReport =
        serde_json::from_slice(&lib_edited.stdout).expect("valid lib-edited JSON");
    assert_eq!(lib_report.counts.failed, 2);

    // Restore `src/lib.rs` before `--no-cache` check.
    fs::write(
        fixture.path().join("src/lib.rs"),
        "pub fn double(x: i32) -> i32 { x * 2 }\n",
    )
    .unwrap();

    // 4. `--no-cache` escape hatch forces rebuild even with zero edits.
    let forced = common::run_galv(
        fixture.path(),
        &[
            "test",
            "--fuse-bins",
            "--integration-only",
            "--fuse-shards",
            "1",
            "--no-cache",
            "--json",
        ],
    );
    assert!(forced.status.success());
    let forced_report: RunReport =
        serde_json::from_slice(&forced.stdout).expect("valid forced JSON");
    assert!(
        forced_report.timings.binaries_linked >= 1,
        "expected --no-cache to bypass warm cache"
    );
}
