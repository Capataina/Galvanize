mod common;

use std::fs;

use galv_core::run_metrics::RunReport;

#[test]
fn respects_galv_toml_exclusions_without_touching_source_files() {
    let fixture = common::create_fixture(
        "cfg_demo",
        "",
        &[
            ("tests/a.rs", "#[test]\nfn ta() {}\n"),
            ("tests/b.rs", "#[test]\nfn tb() {}\n"),
            ("tests/c.rs", "#[test]\nfn tc() {}\n"),
        ],
    );

    fs::write(
        fixture.path().join("galv.toml"),
        "[passes]\nenabled = [\"fuse-bins\"]\n\n[fuse_bins]\nexclude = [\"c\"]\n",
    )
    .unwrap();

    let out = common::run_galv(fixture.path(), &["test", "--json"]);
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let report: RunReport = serde_json::from_slice(&out.stdout).expect("parse RunReport JSON");
    assert_eq!(report.counts.passed, 4);
    let plan = &report.plans[0];
    assert_eq!(plan.items_transformed, 2);
    assert_eq!(plan.isolated.len(), 1);
    assert_eq!(plan.isolated[0].target, "c");
    assert_eq!(plan.isolated[0].reason, "excluded in galv.toml");
}
