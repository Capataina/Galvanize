use std::fs;
use std::sync::Arc;

use galv_core::{
    galv_config::GalvConfig,
    progress_events::{NullProgressSink, ProgressEvent, ProgressSink},
    run_metrics::{CompareReport, ParityStatus},
    workspace_graph::{PackageInfo, WorkspaceGraph},
};

use crate::{
    CompareOutcome, EngineError, EngineOptions, EnginePass,
    cargo_exec::{clean_selected_packages, warm_workspace_deps},
    linker_timer::{detect_host_triple, prepare_wrapper_shims},
    pipeline_runner::{RunDirGuard, make_run_dir, run_pipeline_in_dir, run_vanilla_baseline},
    zero_link_driver::AdvisoryLock,
};

/// Runs an apples-to-apples `--compare` benchmark for any set of active `EnginePass`es
/// inside an isolated `target/galv/compare-target/` directory so the user's normal
/// `target/debug/` artifacts are never cleaned or disturbed.
///
/// This same engine primitive will power `galv matrix` (#9) once multiple passes exist.
pub fn run_compare(
    opts: &EngineOptions,
    passes: &[&dyn EnginePass],
) -> Result<CompareOutcome, EngineError> {
    run_compare_with_progress(opts, passes, Arc::new(NullProgressSink))
}

/// Same as [`run_compare`], emitting live progress events to `progress`.
pub fn run_compare_with_progress(
    opts: &EngineOptions,
    passes: &[&dyn EnginePass],
    progress: Arc<dyn ProgressSink>,
) -> Result<CompareOutcome, EngineError> {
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

    let compare_target_dir = graph.galv_dir().join("compare-target");
    fs::create_dir_all(&compare_target_dir)?;
    // Serialize concurrent `--compare` invocations sharing `compare-target/` through test execution.
    let _bench_lock = AdvisoryLock::acquire(&compare_target_dir.join(".galv-bench.lock"))
        .map_err(std::io::Error::other)?;

    // Always disable the warm fused binary cache inside `--compare` so vanilla vs. galv
    // compares honest cold-package rebuilds apples-to-apples.
    let mut compare_opts = opts.clone();
    compare_opts.no_cache = true;

    let run_guard = RunDirGuard(make_run_dir(&graph.galv_dir(), "compare")?);
    let shims = prepare_wrapper_shims(&compare_opts.galv_exe, &graph)?;

    // 1. Pre-warm shared dependencies in compare-target using the exact same linker shim.
    progress.on_event(ProgressEvent::Stage {
        phase: "warm",
        detail: format!("warming shared deps for {} crate(s)", selected_refs.len()),
    });
    warm_workspace_deps(
        &compare_opts,
        &selected_refs,
        &active_triple,
        &shims,
        Some(&compare_target_dir),
    )?;

    // 2. Vanilla baseline on clean selected packages inside compare-target.
    clean_selected_packages(&compare_opts, &selected_refs, Some(&compare_target_dir))?;
    let base_dir = run_guard.0.join("baseline");
    fs::create_dir_all(&base_dir)?;
    let baseline = run_vanilla_baseline(
        &compare_opts,
        &graph,
        &selected_refs,
        &active_triple,
        &shims,
        &base_dir,
        Some(&compare_target_dir),
        progress.as_ref(),
    )?;

    // 3. Accelerated run on identical clean selected packages inside compare-target.
    // Wipe isolated compare dep-bundles before a cold compare so cold bundle builds are measured honestly.
    let _ = fs::remove_dir_all(compare_target_dir.join("galv").join("dep-bundles"));
    clean_selected_packages(&compare_opts, &selected_refs, Some(&compare_target_dir))?;
    let acc_dir = run_guard.0.join("accelerated");
    fs::create_dir_all(&acc_dir)?;
    let mut accelerated = run_pipeline_in_dir(
        &compare_opts,
        graph.clone(),
        config,
        selected_owned,
        active_triple,
        shims,
        &acc_dir,
        Some(compare_target_dir),
        passes,
        progress,
    )?;

    let (parity, identity_diffs) = ParityStatus::compare_outcomes(
        baseline.report.counts,
        baseline.report.exit_code,
        &baseline.report.test_outcomes,
        accelerated.report.counts,
        accelerated.report.exit_code,
        &accelerated.report.test_outcomes,
    );
    accelerated.report.parity = parity;
    for diff in identity_diffs.iter().take(10) {
        accelerated
            .report
            .notes
            .push(format!("parity diff: {diff}"));
    }
    if identity_diffs.len() > 10 {
        accelerated.report.notes.push(format!(
            "parity diff: +{} more mismatched tests",
            identity_diffs.len() - 10
        ));
    }

    let mut failure_output = String::new();
    if !baseline.failure_output.is_empty() {
        failure_output.push_str("=== baseline (cargo test) failures ===\n");
        failure_output.push_str(&baseline.failure_output);
    }
    if !accelerated.failure_output.is_empty() {
        if !failure_output.is_empty() {
            failure_output.push('\n');
        }
        failure_output.push_str("=== galv failures ===\n");
        failure_output.push_str(&accelerated.failure_output);
    }

    let report = CompareReport {
        workspace_name: graph.display_name(),
        baseline: baseline.report,
        accelerated: accelerated.report,
        parity,
    };

    Ok(CompareOutcome {
        report,
        failure_output,
    })
}
