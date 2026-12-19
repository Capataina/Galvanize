mod common;

use galv_core::{
    pass_contract::PassId,
    run_metrics::{CompareReport, ParityStatus, RunReport},
};

#[test]
fn zero_link_composes_with_fuse_bins_and_skips_release_profile() {
    let fixture = common::create_fixture(
        "zl_compose",
        "",
        &[
            (
                "tests/a.rs",
                "#[test]\nfn a_ok() { assert_eq!(zl_compose::double(2), 4); }\n",
            ),
            (
                "tests/b.rs",
                "#[test]\nfn b_ok() { assert_eq!(zl_compose::double(3), 6); }\n",
            ),
            (
                "tests/c.rs",
                "#[test]\nfn c_ok() { assert_eq!(zl_compose::double(4), 8); }\n",
            ),
            (
                "tests/d.rs",
                "#[test]\n#[should_panic(expected = \"composed-boom\")]\nfn d_panic() { panic!(\"composed-boom\"); }\n",
            ),
        ],
    );

    // 1. `--fuse-bins --zero-link --compare` composes both passes with exact parity.
    let composed = common::run_galv(
        fixture.path(),
        &["test", "--fuse-bins", "--zero-link", "--compare", "--json"],
    );
    assert!(
        composed.status.success(),
        "composed run failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&composed.stdout),
        String::from_utf8_lossy(&composed.stderr)
    );
    let cmp: CompareReport =
        serde_json::from_slice(&composed.stdout).expect("valid CompareReport JSON");
    assert_eq!(
        cmp.parity,
        ParityStatus::Verified {
            expected: 5,
            actual: 5
        }
    );
    assert_eq!(
        cmp.accelerated.passes,
        vec![PassId::FuseBins, PassId::ZeroLink]
    );
    assert!(
        cmp.accelerated.timings.binaries_linked < cmp.baseline.timings.binaries_linked,
        "expected fusion to reduce linked binary count: {} vs {}",
        cmp.accelerated.timings.binaries_linked,
        cmp.baseline.timings.binaries_linked
    );
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        let zl = cmp
            .accelerated
            .zero_link
            .expect("expected ZeroLinkSummary in composed run");
        assert!(zl.hot_links >= 1);
        assert_eq!(zl.fallbacks, 0);
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    assert!(cmp.accelerated.zero_link.is_none());

    // 2. `--release` passes straight through to static linking (zero-link disabled).
    let rel = common::run_galv(
        fixture.path(),
        &[
            "test",
            "--zero-link",
            "--release",
            "--integration-only",
            "--json",
        ],
    );
    assert!(
        rel.status.success(),
        "release run failed: {}",
        String::from_utf8_lossy(&rel.stderr)
    );
    let rel_report: RunReport = serde_json::from_slice(&rel.stdout).expect("valid release JSON");
    assert_eq!(rel_report.counts.passed, 4);
    assert!(
        rel_report.zero_link.is_none(),
        "zero-link must stay disabled on --release"
    );
    assert!(
        rel_report
            .plans
            .iter()
            .any(|p| p.pass == PassId::ZeroLink && p.headline.contains("kept static")),
        "expected kept-static plan headline on --release, got {:?}",
        rel_report.plans
    );

    // 3. Running from an unrelated working directory via `--manifest-path` must STILL fuse
    //    cleanly (regression test: Cargo executes `rustc` from `workspace_root`, not `opts.cwd`).
    let external_cwd = tempfile::tempdir().unwrap();
    let manifest_arg = fixture.path().join("Cargo.toml");
    let manifest_str = manifest_arg.to_string_lossy().to_string();
    let ext_out = common::run_galv(
        external_cwd.path(),
        &[
            "test",
            "--fuse-bins",
            "--zero-link",
            "--integration-only",
            "--manifest-path",
            &manifest_str,
            "--json",
        ],
    );
    assert!(
        ext_out.status.success(),
        "external-cwd --manifest-path run failed: {}",
        String::from_utf8_lossy(&ext_out.stderr)
    );
    let ext_report: RunReport =
        serde_json::from_slice(&ext_out.stdout).expect("valid external-cwd JSON");
    assert_eq!(ext_report.counts.passed, 4);
    assert!(
        ext_report
            .plans
            .iter()
            .any(|p| p.pass == PassId::FuseBins && p.items_transformed == 4),
        "expected all 4 integration tests to fuse via --manifest-path without fallback, got plans={:?} notes={:?}",
        ext_report.plans,
        ext_report.notes
    );
}
