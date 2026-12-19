mod common;

use std::fs;

use galv_core::{
    pass_contract::PassId,
    run_metrics::{CompareReport, ParityStatus},
};

#[test]
fn triple_composition_fuse_zero_link_stream_preserves_bin_env_doctests_and_custom_harness() {
    let fixture = common::create_fixture(
        "triple_comp",
        "[[test]]\nname = \"custom_h\"\nharness = false\n",
        &[
            (
                "tests/t1.rs",
                "#[test]\nfn one() { assert_eq!(triple_comp::double(2), 4); }\n",
            ),
            (
                "tests/t2.rs",
                "#[test]\nfn two() { assert_eq!(triple_comp::double(3), 6); }\n",
            ),
            (
                "tests/t3.rs",
                r#"
#[test]
fn invokes_cargo_bin_exe_through_bin_env_gate() {
    let exe = std::env::var("CARGO_BIN_EXE_triple_comp")
        .expect("CARGO_BIN_EXE_triple_comp must be injected by BinEnvGate");
    let out = std::process::Command::new(exe).output().expect("spawn bin");
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("hello-from-triple_comp"));
}
"#,
            ),
            (
                "tests/t4.rs",
                "#[test]\n#[should_panic(expected = \"triple-boom\")]\nfn panics_cleanly() { panic!(\"triple-boom\"); }\n",
            ),
            (
                "tests/custom_h.rs",
                "fn main() { assert_eq!(triple_comp::double(5), 10); }\n",
            ),
        ],
    );

    // Add a real doctest to `src/lib.rs` to prove overlapped doctest execution + parity.
    fs::write(
        fixture.path().join("src/lib.rs"),
        r#"
/// Doubles an integer.
///
/// ```
/// assert_eq!(triple_comp::double(7), 14);
/// ```
pub fn double(x: i32) -> i32 {
    x * 2
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unit_double() {
        assert_eq!(double(21), 42);
    }
}
"#,
    )
    .unwrap();

    let out = common::run_galv(
        fixture.path(),
        &[
            "test",
            "--fuse-bins",
            "--zero-link",
            "--stream",
            "--compare",
            "--json",
        ],
    );
    assert!(
        out.status.success(),
        "triple composition compare failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let cmp: CompareReport = serde_json::from_slice(&out.stdout).expect("valid CompareReport JSON");
    // 1 unit test + 4 integration tests (custom_h is harness=false) + 1 doctest = 6 accounted tests.
    assert_eq!(
        cmp.parity,
        ParityStatus::Verified {
            expected: 6,
            actual: 6
        }
    );
    assert_eq!(
        cmp.accelerated.passes,
        vec![PassId::FuseBins, PassId::ZeroLink, PassId::Stream]
    );
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        let zl = cmp.accelerated.zero_link.expect("expected ZeroLinkSummary");
        assert!(zl.hot_links >= 1);
        assert_eq!(zl.fallbacks, 0);
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    assert!(
        cmp.accelerated.zero_link.is_none(),
        "expected --zero-link to pass through cleanly on unsupported host"
    );

    let st = cmp.accelerated.stream.expect("expected StreamSummary");
    assert!(st.binaries_streamed >= 2);
    assert!(
        st.doctests_overlapped,
        "expected doctests to run overlapped when --integration-only is false"
    );
    let t = cmp.accelerated.timings;
    assert_eq!(t.compile_ms + t.link_ms + t.run_ms, t.wall_ms);
}
