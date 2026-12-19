mod common;

#[test]
fn renders_clean_no_color_terminal_output() {
    let fixture = common::create_fixture(
        "ui_demo",
        "",
        &[
            (
                "tests/one.rs",
                "#[test]\nfn t1() { assert_eq!(ui_demo::double(1), 2); }\n",
            ),
            (
                "tests/two.rs",
                "#[test]\nfn t2() { assert_eq!(ui_demo::double(2), 4); }\n",
            ),
        ],
    );

    let out = common::run_galv(fixture.path(), &["test", "--fuse-bins"]);
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout.contains("\x1b["),
        "NO_COLOR output contained ANSI escapes"
    );
    assert!(stdout.contains(concat!("galv v", env!("CARGO_PKG_VERSION"))));
    assert!(stdout.contains("2/2 integration tests → 1 binary"));
    assert!(stdout.contains("3 passed"));
}
