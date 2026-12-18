mod common;

use galv_core::{
    galv_config::GalvConfig,
    pass_contract::PassId,
    run_metrics::{MatrixCellStatus, MatrixReport},
};

#[test]
fn galv_matrix_tests_all_eight_combinations_verifies_parity_and_saves_winner() {
    let fixture = common::create_fixture(
        "matrix_demo",
        "",
        &[
            (
                "tests/t1.rs",
                "#[test]\nfn one() { assert_eq!(matrix_demo::double(2), 4); }\n",
            ),
            (
                "tests/t2.rs",
                "#[test]\nfn two() { assert_eq!(matrix_demo::double(3), 6); }\n",
            ),
            (
                "tests/t3.rs",
                "#[test]\nfn three() { assert_eq!(matrix_demo::double(4), 8); }\n",
            ),
        ],
    );

    let out = common::run_galv(
        fixture.path(),
        &["matrix", "--mode", "both", "--save", "--json"],
    );
    assert!(
        out.status.success(),
        "galv matrix failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let report: MatrixReport =
        serde_json::from_slice(&out.stdout).expect("valid MatrixReport JSON");
    assert_eq!(report.total_tests, 4);
    // 8 cells: baseline + all 2^3 - 1 non-empty subsets of {fuse-bins, zero-link, stream}.
    assert_eq!(report.cells.len(), 8, "expected 8 matrix cells");
    assert_eq!(report.cells[0].status, MatrixCellStatus::Reference);
    assert!(report.cells[0].passes.is_empty());
    assert!(report.cells[0].edit_wall_ms.is_some());

    for cell in &report.cells[1..] {
        assert_eq!(
            cell.status,
            MatrixCellStatus::Passed,
            "expected cell `{}` to pass parity, got {:?}",
            cell.label,
            cell
        );
        assert!(cell.edit_wall_ms.is_some());
    }

    assert!(
        report
            .cells
            .iter()
            .any(|c| c.passes == vec![PassId::FuseBins])
    );
    assert!(
        report
            .cells
            .iter()
            .any(|c| c.passes == vec![PassId::ZeroLink])
    );
    assert!(
        report
            .cells
            .iter()
            .any(|c| c.passes == vec![PassId::Stream])
    );
    assert!(
        report
            .cells
            .iter()
            .any(|c| c.passes == vec![PassId::FuseBins, PassId::ZeroLink])
    );
    assert!(
        report
            .cells
            .iter()
            .any(|c| c.passes == vec![PassId::FuseBins, PassId::Stream])
    );
    assert!(
        report
            .cells
            .iter()
            .any(|c| c.passes == vec![PassId::ZeroLink, PassId::Stream])
    );
    assert!(
        report
            .cells
            .iter()
            .any(|c| c.passes == vec![PassId::FuseBins, PassId::ZeroLink, PassId::Stream])
    );

    // `--save` wrote `galv.toml` with the exact selected winner passes.
    assert!(report.saved_to_config);
    assert!(fixture.path().join("galv.toml").is_file());
    let cfg = GalvConfig::load_optional(fixture.path()).expect("valid saved galv.toml");
    assert_eq!(cfg.passes.enabled, Some(report.winner_passes));
}
