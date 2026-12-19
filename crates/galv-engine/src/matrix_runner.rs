use std::fs;
use std::sync::Arc;

use galv_core::{
    galv_config::GalvConfig,
    pass_contract::{PassDescriptor, PassId, PassTarget, validate_selection},
    progress_events::{NullProgressSink, ProgressEvent, ProgressSink},
    run_metrics::{MatrixCell, MatrixCellStatus, MatrixReport, ParityStatus},
    workspace_graph::{PackageInfo, WorkspaceGraph},
};

use crate::{
    EngineError, EngineOptions, EnginePass,
    cargo_exec::{clean_selected_packages, warm_workspace_deps},
    linker_timer::{detect_host_triple, prepare_wrapper_shims},
    pipeline_runner::{RunDirGuard, make_run_dir, run_pipeline_in_dir, run_vanilla_baseline},
    zero_link_driver::AdvisoryLock,
};

/// Controls whether `galv matrix` benchmarks cold runs only or both cold and warm edit-loop rebuilds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MatrixMode {
    Cold,
    #[default]
    ColdAndEdit,
}

/// Generates all non-empty compatible subsets of passes supporting `target`, ordered by subset
/// size ascending (singles, pairs, triples, ...) and pruned via `validate_selection`.
pub fn generate_compatible_subsets(
    descriptors: &[PassDescriptor],
    target: PassTarget,
) -> Vec<Vec<PassId>> {
    let eligible: Vec<PassDescriptor> = descriptors
        .iter()
        .copied()
        .filter(|d| d.supports(target))
        .collect();
    let n = eligible.len();
    if n == 0 {
        return Vec::new();
    }

    let mut subsets = Vec::new();
    for size in 1..=n {
        let mut current = Vec::with_capacity(size);
        collect_combinations(
            &eligible,
            0,
            size,
            &mut current,
            descriptors,
            target,
            &mut subsets,
        );
    }
    subsets
}

fn collect_combinations(
    eligible: &[PassDescriptor],
    start: usize,
    remaining: usize,
    current: &mut Vec<PassId>,
    all_descriptors: &[PassDescriptor],
    target: PassTarget,
    out: &mut Vec<Vec<PassId>>,
) {
    if remaining == 0 {
        if validate_selection(all_descriptors, current, target).is_ok() {
            out.push(current.clone());
        }
        return;
    }
    for i in start..=eligible.len().saturating_sub(remaining) {
        current.push(eligible[i].id);
        collect_combinations(
            eligible,
            i + 1,
            remaining - 1,
            current,
            all_descriptors,
            target,
            out,
        );
        current.pop();
    }
}

/// Selects the fastest 100% parity-verified combination from `cells` (may be `"baseline"` if
/// no pass combination beats vanilla `cargo test`).
pub fn select_matrix_winner(cells: &[MatrixCell], prefer_edit: bool) -> (String, Vec<PassId>) {
    let metric = |cell: &MatrixCell| -> u64 {
        if prefer_edit {
            cell.edit_wall_ms.unwrap_or(cell.timings.wall_ms)
        } else {
            cell.timings.wall_ms
        }
    };

    let best = cells
        .iter()
        .filter(|c| match c.status {
            MatrixCellStatus::Reference => true,
            MatrixCellStatus::Passed => {
                // Disqualify any cell requesting `--zero-link` when zero dynamic hot links ran
                // (e.g. Windows static pass-through or `+crt-static`), so `galv.toml` never saves
                // an inactive `zero-link` pass on timing noise.
                !(c.passes.contains(&PassId::ZeroLink)
                    && c.zero_link.as_ref().is_none_or(|zl| zl.hot_links == 0))
            }
            MatrixCellStatus::ParityMismatch | MatrixCellStatus::Error => false,
        })
        .min_by_key(|c| metric(c));

    match best {
        Some(winner) => (winner.label.clone(), winner.passes.clone()),
        None => ("baseline".to_string(), Vec::new()),
    }
}

/// Runs the full combinatorial pass matrix (`baseline` + every compatible subset of
/// `available_passes`) inside an isolated `target/galv/matrix-target/` directory.
pub fn run_matrix(
    opts: &EngineOptions,
    available_passes: &[&dyn EnginePass],
    mode: MatrixMode,
    save_winner: bool,
) -> Result<MatrixReport, EngineError> {
    run_matrix_with_progress(
        opts,
        available_passes,
        mode,
        save_winner,
        Arc::new(NullProgressSink),
    )
}

pub fn run_matrix_with_progress(
    opts: &EngineOptions,
    available_passes: &[&dyn EnginePass],
    mode: MatrixMode,
    save_winner: bool,
    progress: Arc<dyn ProgressSink>,
) -> Result<MatrixReport, EngineError> {
    let graph = WorkspaceGraph::load(&opts.cwd, opts.manifest_path.as_deref())?;
    let config = GalvConfig::load_optional(&graph.workspace_root)?;
    let selected_refs =
        graph.selected_packages_with_exclude(&opts.packages, &opts.exclude, opts.all_workspace)?;
    let selected_owned: Vec<PackageInfo> = selected_refs.iter().map(|p| (*p).clone()).collect();
    let active_triple = match &opts.target {
        Some(t) => t.clone(),
        None => std::env::var("CARGO_BUILD_TARGET")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(Ok)
            .unwrap_or_else(detect_host_triple)?,
    };

    let descriptors: Vec<PassDescriptor> =
        available_passes.iter().map(|p| p.descriptor()).collect();
    let subsets = generate_compatible_subsets(&descriptors, PassTarget::Test);

    let matrix_target_dir = graph.galv_dir().join("matrix-target");
    fs::create_dir_all(&matrix_target_dir)?;
    let _matrix_lock = AdvisoryLock::acquire(&matrix_target_dir.join(".galv-bench.lock"))
        .map_err(std::io::Error::other)?;

    let mut matrix_opts = opts.clone();
    matrix_opts.no_cache = true;

    let run_guard = RunDirGuard(make_run_dir(&graph.galv_dir(), "matrix")?);
    let shims = prepare_wrapper_shims(&matrix_opts.galv_exe, &graph)?;

    progress.on_event(ProgressEvent::Stage {
        phase: "matrix",
        detail: format!(
            "warming shared deps for {} crate(s) ({} combinations)",
            selected_refs.len(),
            subsets.len() + 1
        ),
    });
    warm_workspace_deps(
        &matrix_opts,
        &selected_refs,
        &active_triple,
        &shims,
        Some(&matrix_target_dir),
    )?;

    // 1. Baseline cell (`cargo test` with zero passes).
    clean_selected_packages(&matrix_opts, &selected_refs, Some(&matrix_target_dir))?;
    let base_dir = run_guard.0.join("cell-0-baseline");
    fs::create_dir_all(&base_dir)?;
    progress.on_event(ProgressEvent::Stage {
        phase: "matrix",
        detail: format!("[1/{}] baseline (cargo test)", subsets.len() + 1),
    });
    let baseline = run_vanilla_baseline(
        &matrix_opts,
        &graph,
        &selected_refs,
        &active_triple,
        &shims,
        &base_dir,
        Some(&matrix_target_dir),
        progress.as_ref(),
    )?;

    let baseline_edit_ms = if mode == MatrixMode::ColdAndEdit {
        clean_selected_packages(&matrix_opts, &selected_refs, Some(&matrix_target_dir))?;
        let base_edit_dir = run_guard.0.join("cell-0-baseline-edit");
        fs::create_dir_all(&base_edit_dir)?;
        let edit_run = run_vanilla_baseline(
            &matrix_opts,
            &graph,
            &selected_refs,
            &active_triple,
            &shims,
            &base_edit_dir,
            Some(&matrix_target_dir),
            progress.as_ref(),
        )?;
        Some(edit_run.report.timings.wall_ms)
    } else {
        None
    };

    let baseline_wall_ms = baseline.report.timings.wall_ms;
    let total_tests = baseline.report.counts.total_accounted();
    let mut cells = Vec::with_capacity(subsets.len() + 1);
    cells.push(MatrixCell {
        label: "baseline (cargo test)".to_string(),
        passes: Vec::new(),
        timings: baseline.report.timings,
        edit_wall_ms: baseline_edit_ms,
        counts: baseline.report.counts,
        parity: ParityStatus::Verified {
            expected: total_tests,
            actual: total_tests,
        },
        status: MatrixCellStatus::Reference,
        wall_speedup: 1.0,
        edit_speedup: baseline_edit_ms.map(|_| 1.0),
        error: None,
        zero_link: None,
        stream: None,
    });

    // 2. Evaluate every compatible non-empty pass combination cleanly in isolation.
    let total_cells = subsets.len() + 1;
    for (idx, subset) in subsets.iter().enumerate() {
        let label = subset
            .iter()
            .map(|id| id.flag())
            .collect::<Vec<_>>()
            .join(" ");
        let pass_refs: Vec<&dyn EnginePass> = subset
            .iter()
            .filter_map(|id| available_passes.iter().find(|p| p.descriptor().id == *id))
            .copied()
            .collect();

        progress.on_event(ProgressEvent::Stage {
            phase: "matrix",
            detail: format!("[{}/{total_cells}] {label}", idx + 2),
        });

        // Reset pass-local caches before each cold cell so cells never cross-contaminate.
        let matrix_galv = matrix_target_dir.join("galv");
        let _ = fs::remove_dir_all(matrix_galv.join("dep-bundles"));
        let _ = fs::remove_dir_all(matrix_galv.join("cache"));
        let _ = fs::remove_dir_all(matrix_galv.join("inc"));
        clean_selected_packages(&matrix_opts, &selected_refs, Some(&matrix_target_dir))?;

        let cell_dir = run_guard.0.join(format!("cell-{}", idx + 1));
        fs::create_dir_all(&cell_dir)?;

        let run_res = run_pipeline_in_dir(
            &matrix_opts,
            graph.clone(),
            config.clone(),
            selected_owned.clone(),
            active_triple.clone(),
            shims.clone(),
            &cell_dir,
            Some(matrix_target_dir.clone()),
            &pass_refs,
            progress.clone(),
        );

        match run_res {
            Ok(outcome) => {
                let (parity, diffs) = ParityStatus::compare_outcomes(
                    baseline.report.counts,
                    baseline.report.exit_code,
                    &baseline.report.test_outcomes,
                    outcome.report.counts,
                    outcome.report.exit_code,
                    &outcome.report.test_outcomes,
                );
                let wall_speedup = if outcome.report.timings.wall_ms == 0 {
                    1.0
                } else {
                    baseline_wall_ms as f64 / outcome.report.timings.wall_ms as f64
                };

                let (status, error, edit_wall_ms, edit_speedup) = if parity.is_mismatch() {
                    let msg = diffs
                        .first()
                        .cloned()
                        .unwrap_or_else(|| "test count/outcome mismatch".to_string());
                    (MatrixCellStatus::ParityMismatch, Some(msg), None, None)
                } else if mode == MatrixMode::ColdAndEdit {
                    // Clean ONLY the selected workspace crate(s) and fused incremental state (so
                    // every contestant faces identical Cargo incremental reset conditions) while
                    // keeping Tier 1 `dep-bundles/` warm.
                    let _ = fs::remove_dir_all(matrix_galv.join("inc"));
                    clean_selected_packages(
                        &matrix_opts,
                        &selected_refs,
                        Some(&matrix_target_dir),
                    )?;
                    let edit_dir = run_guard.0.join(format!("cell-{}-edit", idx + 1));
                    fs::create_dir_all(&edit_dir)?;
                    match run_pipeline_in_dir(
                        &matrix_opts,
                        graph.clone(),
                        config.clone(),
                        selected_owned.clone(),
                        active_triple.clone(),
                        shims.clone(),
                        &edit_dir,
                        Some(matrix_target_dir.clone()),
                        &pass_refs,
                        progress.clone(),
                    ) {
                        Ok(edit_out) => {
                            let (ep, ediffs) = ParityStatus::compare_outcomes(
                                baseline.report.counts,
                                baseline.report.exit_code,
                                &baseline.report.test_outcomes,
                                edit_out.report.counts,
                                edit_out.report.exit_code,
                                &edit_out.report.test_outcomes,
                            );
                            if ep.is_mismatch() {
                                (
                                    MatrixCellStatus::ParityMismatch,
                                    ediffs.into_iter().next(),
                                    Some(edit_out.report.timings.wall_ms),
                                    None,
                                )
                            } else {
                                let ems = edit_out.report.timings.wall_ms;
                                let es = baseline_edit_ms
                                    .map(|b| if ems == 0 { 1.0 } else { b as f64 / ems as f64 });
                                (MatrixCellStatus::Passed, None, Some(ems), es)
                            }
                        }
                        Err(err) => (MatrixCellStatus::Error, Some(err.to_string()), None, None),
                    }
                } else {
                    (MatrixCellStatus::Passed, None, None, None)
                };

                cells.push(MatrixCell {
                    label,
                    passes: subset.clone(),
                    timings: outcome.report.timings,
                    edit_wall_ms,
                    counts: outcome.report.counts,
                    parity,
                    status,
                    wall_speedup,
                    edit_speedup,
                    error,
                    zero_link: outcome.report.zero_link,
                    stream: outcome.report.stream,
                });
            }
            Err(err) => {
                cells.push(MatrixCell {
                    label,
                    passes: subset.clone(),
                    timings: Default::default(),
                    edit_wall_ms: None,
                    counts: Default::default(),
                    parity: ParityStatus::Mismatch {
                        expected: total_tests,
                        actual: 0,
                    },
                    status: MatrixCellStatus::Error,
                    wall_speedup: 0.0,
                    edit_speedup: None,
                    error: Some(err.to_string()),
                    zero_link: None,
                    stream: None,
                });
            }
        }
    }

    let (winner_label, winner_passes) =
        select_matrix_winner(&cells, mode == MatrixMode::ColdAndEdit);

    let mut saved_to_config = false;
    if save_winner {
        GalvConfig::save_enabled_passes(&graph.workspace_root, &winner_passes)?;
        saved_to_config = true;
    }

    Ok(MatrixReport {
        workspace_name: graph.display_name(),
        baseline_wall_ms,
        baseline_edit_ms,
        total_tests,
        cells,
        winner_label,
        winner_passes,
        saved_to_config,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use galv_core::pass_contract::RiskTier;

    #[test]
    fn generates_power_set_and_prunes_conflicting_pairs() {
        let descs = vec![
            PassDescriptor {
                id: PassId::FuseBins,
                summary: "fuse",
                targets: &[PassTarget::Test],
                risk: RiskTier::ZeroRisk,
                conflicts_with: &[],
            },
            PassDescriptor {
                id: PassId::ZeroLink,
                summary: "zl",
                targets: &[PassTarget::Build, PassTarget::Run, PassTarget::Test],
                risk: RiskTier::ZeroRisk,
                conflicts_with: &[],
            },
            PassDescriptor {
                id: PassId::MmuRollback,
                summary: "mmu",
                targets: &[PassTarget::Test],
                risk: RiskTier::SemanticIdentical,
                conflicts_with: &[PassId::HotPatch],
            },
            PassDescriptor {
                id: PassId::HotPatch,
                summary: "hp",
                targets: &[PassTarget::Run, PassTarget::Test],
                risk: RiskTier::SemanticIdentical,
                conflicts_with: &[PassId::MmuRollback],
            },
        ];

        let subsets = generate_compatible_subsets(&descs, PassTarget::Test);
        // 4 passes -> 2^4 - 1 = 15 subsets; pairs containing {MmuRollback, HotPatch} = 4 subsets pruned -> 11.
        assert_eq!(subsets.len(), 11);
        assert!(
            subsets
                .iter()
                .all(|s| { !(s.contains(&PassId::MmuRollback) && s.contains(&PassId::HotPatch)) })
        );
    }

    #[test]
    fn winner_selection_disqualifies_mismatches_and_allows_baseline_to_win() {
        let base = MatrixCell {
            label: "baseline (cargo test)".into(),
            passes: vec![],
            timings: galv_core::run_metrics::PhaseTimings::from_phases(
                500, 200, 500, 1000, 10_000, 4,
            ),
            edit_wall_ms: Some(900),
            counts: Default::default(),
            parity: ParityStatus::Verified {
                expected: 10,
                actual: 10,
            },
            status: MatrixCellStatus::Reference,
            wall_speedup: 1.0,
            edit_speedup: Some(1.0),
            error: None,
            zero_link: None,
            stream: None,
        };
        let faster_but_broken = MatrixCell {
            label: "--fuse-bins".into(),
            passes: vec![PassId::FuseBins],
            timings: galv_core::run_metrics::PhaseTimings::from_phases(100, 50, 100, 200, 2_000, 1),
            edit_wall_ms: Some(150),
            status: MatrixCellStatus::ParityMismatch,
            ..base.clone()
        };
        let slower_safe = MatrixCell {
            label: "--zero-link".into(),
            passes: vec![PassId::ZeroLink],
            timings: galv_core::run_metrics::PhaseTimings::from_phases(
                600, 250, 600, 1200, 8_000, 4,
            ),
            edit_wall_ms: Some(1100),
            status: MatrixCellStatus::Passed,
            zero_link: Some(galv_core::run_metrics::ZeroLinkSummary {
                hot_links: 4,
                ..Default::default()
            }),
            ..base.clone()
        };
        let faster_noop_zero_link = MatrixCell {
            label: "--fuse-bins --zero-link".into(),
            passes: vec![PassId::FuseBins, PassId::ZeroLink],
            timings: galv_core::run_metrics::PhaseTimings::from_phases(120, 60, 120, 240, 3_000, 2),
            edit_wall_ms: Some(180),
            status: MatrixCellStatus::Passed,
            zero_link: None,
            ..base.clone()
        };

        let (label, passes) = select_matrix_winner(
            &[base, faster_but_broken, slower_safe, faster_noop_zero_link],
            true,
        );
        assert_eq!(label, "baseline (cargo test)");
        assert!(passes.is_empty());
    }
}
