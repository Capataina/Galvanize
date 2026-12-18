mod common;

use std::fs;

use galv_core::{
    pass_contract::PassId,
    run_metrics::{CompareReport, ParityStatus, RunReport},
};
use tempfile::TempDir;

#[test]
fn stream_overlaps_test_execution_with_slow_crate_compilation_and_respects_serial_flags() {
    let dir = TempDir::new().expect("temp workspace");
    let root = dir.path();

    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"fast_crate\", \"slow_crate\"]\nresolver = \"2\"\n",
    )
    .unwrap();

    // Crate 1: compiles quickly and sleeps briefly in its test so overlap is clearly measurable.
    fs::create_dir_all(root.join("fast_crate/src")).unwrap();
    fs::create_dir_all(root.join("fast_crate/tests")).unwrap();
    fs::write(
        root.join("fast_crate/Cargo.toml"),
        "[package]\nname = \"fast_crate\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    fs::write(
        root.join("fast_crate/src/lib.rs"),
        "pub fn add(a: i32, b: i32) -> i32 { a + b }\n",
    )
    .unwrap();
    fs::write(
        root.join("fast_crate/tests/fast_it.rs"),
        r#"
use std::thread;
use std::time::Duration;

#[test]
fn fast_starts_before_slow_finishes_building() {
    thread::sleep(Duration::from_millis(250));
    assert_eq!(fast_crate::add(2, 3), 5);
}
"#,
    )
    .unwrap();

    // Crate 2: delays compilation via build.rs so Cargo emits fast_crate's binary well before
    // Stage 2 finishes compiling slow_crate.
    fs::create_dir_all(root.join("slow_crate/src")).unwrap();
    fs::create_dir_all(root.join("slow_crate/tests")).unwrap();
    fs::write(
        root.join("slow_crate/Cargo.toml"),
        "[package]\nname = \"slow_crate\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    fs::write(
        root.join("slow_crate/build.rs"),
        r#"
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    std::thread::sleep(std::time::Duration::from_millis(750));
}
"#,
    )
    .unwrap();
    fs::write(
        root.join("slow_crate/src/lib.rs"),
        "pub fn mul(a: i32, b: i32) -> i32 { a * b }\n",
    )
    .unwrap();
    fs::write(
        root.join("slow_crate/tests/slow_it.rs"),
        "#[test]\nfn slow_passes() { assert_eq!(slow_crate::mul(3, 4), 12); }\n",
    )
    .unwrap();

    // 1. `--stream --compare` proves live overlap AND 100% exact parity.
    let cmp_out = common::run_galv(
        root,
        &[
            "test",
            "--workspace",
            "--stream",
            "--integration-only",
            "--compare",
            "--json",
        ],
    );
    assert!(
        cmp_out.status.success(),
        "stream compare failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&cmp_out.stdout),
        String::from_utf8_lossy(&cmp_out.stderr)
    );
    let cmp: CompareReport =
        serde_json::from_slice(&cmp_out.stdout).expect("valid CompareReport JSON");
    assert_eq!(
        cmp.parity,
        ParityStatus::Verified {
            expected: 2,
            actual: 2
        }
    );
    assert_eq!(cmp.accelerated.passes, vec![PassId::Stream]);
    let t = cmp.accelerated.timings;
    assert_eq!(
        t.compile_ms + t.link_ms + t.run_ms,
        t.wall_ms,
        "overlapping phase timings must sum strictly to wall_ms: {t:?}"
    );
    let st = cmp
        .accelerated
        .stream
        .expect("expected StreamSummary on --stream run");
    assert_eq!(st.binaries_streamed, 2);
    assert!(
        st.overlapped_binaries >= 1,
        "expected fast_crate binary to start executing before slow_crate finished building: {st:?}"
    );
    assert!(
        st.overlap_ms > 0,
        "expected positive build/test overlap_ms: {st:?}"
    );

    // 2. `-- --test-threads=1` enforces strict serial mode (`peak_workers == 1`).
    let serial_out = common::run_galv(
        root,
        &[
            "test",
            "--workspace",
            "--stream",
            "--integration-only",
            "--json",
            "--",
            "--test-threads=1",
        ],
    );
    assert!(serial_out.status.success());
    let serial_rep: RunReport =
        serde_json::from_slice(&serial_out.stdout).expect("valid serial JSON");
    assert_eq!(serial_rep.counts.passed, 2);
    let serial_st = serial_rep.stream.expect("serial stream summary");
    assert!(
        serial_st.peak_workers <= 1,
        "expected strict serial workers <= 1 under --test-threads=1, got {serial_st:?}"
    );

    // 3. `--no-run` cleanly skips streaming without executing binaries.
    let norun_out = common::run_galv(
        root,
        &["test", "--workspace", "--stream", "--no-run", "--json"],
    );
    assert!(norun_out.status.success());
    let norun_rep: RunReport =
        serde_json::from_slice(&norun_out.stdout).expect("valid --no-run JSON");
    assert!(norun_rep.stream.is_none());
    assert!(
        norun_rep
            .plans
            .iter()
            .any(|p| p.pass == PassId::Stream && p.headline.contains("skipped"))
    );
}
