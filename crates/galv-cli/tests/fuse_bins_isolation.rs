mod common;

use galv_core::run_metrics::{CompareReport, ParityStatus};

#[test]
fn isolates_incompatible_targets_and_fuses_remaining_compatible_ones() {
    let fixture = common::create_fixture(
        "iso_demo",
        "[[test]]\nname = \"custom_harness\"\nharness = false\n",
        &[
            ("tests/common/mod.rs", "pub fn num() -> i32 { 5 }\n"),
            (
                "tests/fusable_a.rs",
                "mod common;\n#[test]\nfn fa() { assert_eq!(common::num(), 5); }\n",
            ),
            (
                "tests/fusable_b.rs",
                "#[test]\nfn fb() { assert_eq!(iso_demo::double(4), 8); }\n",
            ),
            (
                "tests/fusable_c.rs",
                "#[test]\nfn fc() { assert_eq!(iso_demo::double(5), 10); }\n",
            ),
            (
                "tests/global_alloc.rs",
                "#[global_allocator]\nstatic ALLOC: std::alloc::System = std::alloc::System;\n#[test]\nfn ga() { assert_eq!(iso_demo::double(1), 2); }\n",
            ),
            (
                "tests/uses_crate_root.rs",
                "mod common;\nuse crate::common::num;\n#[test]\nfn cr() { assert_eq!(num(), 5); }\n",
            ),
            (
                "tests/custom_harness.rs",
                "fn main() { assert_eq!(iso_demo::double(2), 4); }\n",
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

    // 1 unit + 3 fused + 2 isolated harness tests = 6 harness tests (custom_harness has harness=false).
    assert_eq!(
        report.parity,
        ParityStatus::Verified {
            expected: 6,
            actual: 6
        }
    );

    let plan = &report.accelerated.plans[0];
    assert_eq!(plan.items_transformed, 3);
    assert_eq!(plan.items_total, 6);

    let isolated_reasons: std::collections::HashMap<_, _> = plan
        .isolated
        .iter()
        .map(|i| (i.target.as_str(), i.reason.as_str()))
        .collect();
    assert_eq!(isolated_reasons["custom_harness"], "custom test harness");
    assert!(isolated_reasons["global_alloc"].contains("global allocator"));
    assert!(isolated_reasons["uses_crate_root"].contains("crate::"));
}
