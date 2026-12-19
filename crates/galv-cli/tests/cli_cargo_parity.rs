mod common;

use galv_core::run_metrics::RunReport;

#[test]
fn supports_positional_filter_no_run_sharding_and_target_tmpdir() {
    let fixture = common::create_fixture(
        "parity_demo",
        "",
        &[
            (
                "tests/t1.rs",
                "#[test]\nfn alpha_only() {\n    let tmp = std::env::var(\"CARGO_TARGET_TMPDIR\").expect(\"CARGO_TARGET_TMPDIR set\");\n    assert!(std::path::Path::new(&tmp).is_dir());\n}\n",
            ),
            (
                "tests/t2.rs",
                "#[test]\nfn beta_case() { assert_eq!(parity_demo::double(5), 10); }\n",
            ),
            (
                "tests/t3.rs",
                "#[test]\nfn gamma_case() { assert_eq!(parity_demo::double(6), 12); }\n",
            ),
            (
                "tests/t4.rs",
                "#[test]\nfn delta_case() { assert_eq!(parity_demo::double(7), 14); }\n",
            ),
        ],
    );

    // 1. Sharded fusion (`--fuse-shards 2`) + `CARGO_TARGET_TMPDIR` set inside fused shards.
    let sharded = common::run_galv(
        fixture.path(),
        &[
            "test",
            "--fuse-bins",
            "--integration-only",
            "--fuse-shards",
            "2",
            "--json",
        ],
    );
    assert!(
        sharded.status.success(),
        "sharded run failed: {}",
        String::from_utf8_lossy(&sharded.stderr)
    );
    let sharded_report: RunReport =
        serde_json::from_slice(&sharded.stdout).expect("valid sharded JSON");
    assert_eq!(sharded_report.counts.passed, 4);
    assert!(
        sharded_report.plans[0].headline.contains("→ 2 binaries"),
        "expected 2 shards in headline, got: {}",
        sharded_report.plans[0].headline
    );

    // 2. Positional filter matching a test name runs exactly that test, while filtering by
    //    the file stem (`t1`) must NOT match synthetic `t1::alpha_only` (Cargo parity).
    let filtered = common::run_galv(
        fixture.path(),
        &[
            "test",
            "alpha_only",
            "--fuse-bins",
            "--integration-only",
            "--json",
        ],
    );
    assert!(
        filtered.status.success(),
        "filtered run failed: {}",
        String::from_utf8_lossy(&filtered.stderr)
    );
    let filtered_report: RunReport =
        serde_json::from_slice(&filtered.stdout).expect("valid filtered JSON");
    assert_eq!(filtered_report.counts.passed, 1);
    assert_eq!(filtered_report.counts.filtered_out, 3);

    let file_stem_filter = common::run_galv(
        fixture.path(),
        &["test", "t1", "--fuse-bins", "--integration-only", "--json"],
    );
    assert!(file_stem_filter.status.success());
    let stem_report: RunReport =
        serde_json::from_slice(&file_stem_filter.stdout).expect("valid stem JSON");
    assert_eq!(
        stem_report.counts.passed, 0,
        "filter `t1` must not match synthetic `t1::` prefix"
    );
    assert_eq!(stem_report.counts.filtered_out, 4);

    // 3. `--no-run` compiles cleanly without executing tests.
    let no_run = common::run_galv(
        fixture.path(),
        &["test", "--fuse-bins", "--no-run", "--json"],
    );
    assert!(
        no_run.status.success(),
        "--no-run failed: {}",
        String::from_utf8_lossy(&no_run.stderr)
    );
    let no_run_report: RunReport =
        serde_json::from_slice(&no_run.stdout).expect("valid no-run JSON");
    assert_eq!(no_run_report.counts.total_accounted(), 0);
}

#[test]
fn proc_macro_crate_unit_tests_resolve_sysroot_dylibs_without_manual_env() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname = \"pm_unit_demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[lib]\nproc-macro = true\n",
    )
    .expect("write Cargo.toml");
    std::fs::create_dir_all(dir.path().join("src")).expect("mkdir src");
    std::fs::write(
        dir.path().join("src/lib.rs"),
        r#"extern crate proc_macro;
use proc_macro::TokenStream;

#[proc_macro]
pub fn id_macro(input: TokenStream) -> TokenStream {
    input
}

#[cfg(test)]
mod tests {
    #[test]
    fn proc_macro_helper_logic_runs() {
        assert_eq!(2 + 2, 4);
    }
}
"#,
    )
    .expect("write src/lib.rs");

    let out = common::run_galv(
        dir.path(),
        &["test", "--zero-link", "--stream", "--compare", "--json"],
    );
    assert!(
        out.status.success(),
        "proc-macro unit test run failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let cmp: galv_core::run_metrics::CompareReport =
        serde_json::from_slice(&out.stdout).expect("valid compare JSON");
    assert_eq!(cmp.baseline.exit_code, 0);
    assert_eq!(cmp.accelerated.exit_code, 0);
    assert_eq!(cmp.baseline.counts.passed, 1);
    assert_eq!(cmp.accelerated.counts.passed, 1);
    assert!(!cmp.parity.is_mismatch());
}
