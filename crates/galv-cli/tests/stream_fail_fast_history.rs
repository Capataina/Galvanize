mod common;

use std::fs;

use galv_core::run_metrics::RunReport;

#[test]
fn stream_persists_history_and_prioritizes_previously_failed_binary_first() {
    let fixture = common::create_fixture(
        "stream_hist",
        "",
        &[
            (
                "tests/a_slow_ok.rs",
                r#"
use std::fs::OpenOptions;
use std::io::Write;
use std::thread;
use std::time::Duration;

#[test]
fn slow_ok() {
    let log = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("order.log");
    let mut f = OpenOptions::new().create(true).append(true).open(log).unwrap();
    writeln!(f, "a_slow_ok").unwrap();
    thread::sleep(Duration::from_millis(250));
    assert_eq!(stream_hist::double(2), 4);
}
"#,
            ),
            (
                "tests/z_fail_me.rs",
                r#"
use std::fs::OpenOptions;
use std::io::Write;

#[test]
fn intentional_fail() {
    let log = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("order.log");
    let mut f = OpenOptions::new().create(true).append(true).open(log).unwrap();
    writeln!(f, "z_fail_me").unwrap();
    panic!("fail-fast-target");
}
"#,
            ),
        ],
    );

    // Run 1: builds and runs both binaries, recording `z_fail_me` as failed in stream-history.json.
    let run1 = common::run_galv(
        fixture.path(),
        &[
            "test",
            "--stream",
            "--stream-jobs",
            "1",
            "--integration-only",
            "--json",
        ],
    );
    assert!(!run1.status.success(), "expected run1 to fail on z_fail_me");
    let rep1: RunReport = serde_json::from_slice(&run1.stdout).expect("valid run1 JSON");
    assert_eq!(rep1.counts.passed, 1);
    assert_eq!(rep1.counts.failed, 1);
    let st1 = rep1.stream.expect("stream summary on run1");
    assert!(st1.first_failure_ms.is_some());
    assert!(
        fixture
            .path()
            .join("target/galv/stream-history.json")
            .is_file(),
        "expected target/galv/stream-history.json to be persisted"
    );

    // Run 2 (binaries are already compiled / warm, single worker): `z_fail_me` MUST jump ahead
    // of `a_slow_ok` in the priority queue because it failed on the previous run!
    let order_log = fixture.path().join("order.log");
    let _ = fs::remove_file(&order_log);

    let run2 = common::run_galv(
        fixture.path(),
        &[
            "test",
            "--stream",
            "--stream-jobs",
            "1",
            "--integration-only",
            "--json",
        ],
    );
    assert!(!run2.status.success());
    let rep2: RunReport = serde_json::from_slice(&run2.stdout).expect("valid run2 JSON");
    let st2 = rep2.stream.expect("stream summary on run2");
    assert!(
        st2.history_prioritized >= 2,
        "expected both binaries prioritized from history: {st2:?}"
    );
    let recorded = fs::read_to_string(&order_log).expect("order.log written");
    let lines: Vec<&str> = recorded.lines().collect();
    assert_eq!(
        lines.first().copied(),
        Some("z_fail_me"),
        "expected previously-failed z_fail_me to run BEFORE a_slow_ok, got order: {lines:?}"
    );
}
