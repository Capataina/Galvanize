use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use galv_core::{
    galv_config::GalvConfig,
    pass_contract::{PassId, PassPlanSummary},
    run_metrics::{LinkerTimingRecord, ParityStatus, PhaseTimings, RunReport},
    workspace_graph::{PackageInfo, WorkspaceGraph},
};

use crate::{
    EngineError, EngineOptions, EnginePass, RunOutcome,
    cargo_exec::{
        CompiledBinary, apply_package_selection, cargo_base_cmd, execute_binaries,
        parse_compiled_binaries, run_doctests, target_features_satisfied,
    },
    linker_timer::{
        WrapperShims, apply_linker_shim_env, detect_host_triple, prepare_wrapper_shims,
    },
};

/// RAII cleanup guard for per-invocation temporary directories under `target/galv/runs/`.
pub struct RunDirGuard(pub PathBuf);

impl Drop for RunDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Shared execution context passed through every stage of the fixed `galv-engine` lifecycle.
pub struct PipelineContext {
    pub opts: EngineOptions,
    pub graph: WorkspaceGraph,
    pub config: GalvConfig,
    pub selected_packages: Vec<PackageInfo>,
    pub host_triple: String,
    pub shims: WrapperShims,
    pub run_dir: PathBuf,
    pub linker_log: PathBuf,
    pub target_dir_override: Option<PathBuf>,
    /// Integration test target names claimed per package by a build-transform pass
    /// (e.g. `--fuse-bins`), so Phase 1 Cargo compilation skips building them standalone.
    pub claimed_integration_tests: HashMap<String, HashSet<String>>,
    pub plans: Vec<PassPlanSummary>,
    pub notes: Vec<String>,
}

impl PipelineContext {
    pub fn claim_integration_tests<I: IntoIterator<Item = String>>(
        &mut self,
        package_name: &str,
        target_names: I,
    ) {
        self.claimed_integration_tests
            .entry(package_name.to_string())
            .or_default()
            .extend(target_names);
    }

    pub fn update_plan_summary(&mut self, updated: PassPlanSummary) {
        if let Some(slot) = self.plans.iter_mut().find(|p| p.pass == updated.pass) {
            *slot = updated;
        } else {
            self.plans.push(updated);
        }
    }
}

/// Executes a standalone `galv test` pipeline with the selected `EnginePass`es.
pub fn run_pipeline(
    opts: &EngineOptions,
    passes: &[&dyn EnginePass],
) -> Result<RunOutcome, EngineError> {
    let graph = WorkspaceGraph::load(&opts.cwd, opts.manifest_path.as_deref())?;
    let config = GalvConfig::load_optional(&graph.workspace_root)?;
    let selected_refs = graph.selected_packages(&opts.packages, opts.all_workspace)?;
    let selected: Vec<PackageInfo> = selected_refs.into_iter().cloned().collect();
    let host_triple = detect_host_triple()?;
    let shims = prepare_wrapper_shims(&opts.galv_exe, &graph)?;
    let run_guard = RunDirGuard(make_run_dir(&graph.galv_dir(), "run")?);

    run_pipeline_in_dir(
        opts,
        graph,
        config,
        selected,
        host_triple,
        shims,
        &run_guard.0,
        None,
        passes,
    )
}

/// Executes vanilla `cargo test` inside `run_dir` using the exact same linker timing shim
/// and doctest runner as `run_pipeline`, for apples-to-apples benchmarking.
pub fn run_vanilla_baseline(
    opts: &EngineOptions,
    graph: &WorkspaceGraph,
    selected: &[&PackageInfo],
    host_triple: &str,
    shims: &WrapperShims,
    run_dir: &Path,
    target_dir_override: Option<&Path>,
) -> Result<RunOutcome, EngineError> {
    let linker_log = run_dir.join("linker.jsonl");

    let wall_start = Instant::now();
    let build_start = Instant::now();

    let mut cmd = cargo_base_cmd(opts, "test", target_dir_override);
    cmd.arg("--no-run").arg("--message-format=json");
    apply_package_selection(&mut cmd, opts, selected);
    if opts.integration_only {
        cmd.arg("--tests");
    }
    apply_linker_shim_env(&mut cmd, shims, host_triple, Some(&linker_log));

    let output = cmd.output()?;
    let build_ms = build_start.elapsed().as_millis() as u64;

    if !output.status.success() {
        return Err(EngineError::CargoFailed {
            status: output.status.code().unwrap_or(1),
            stderr: String::from_utf8_lossy(&output.stderr).to_string(),
        });
    }

    let binaries = parse_compiled_binaries(&output.stdout, selected, opts.integration_only);
    let linker_records = LinkerTimingRecord::read_jsonl(&linker_log);
    let (link_ms, bytes_written, binaries_linked) = LinkerTimingRecord::summarize(&linker_records);

    let run_start = Instant::now();
    let (mut counts, mut identities, mut exit_code, mut failure_output) =
        execute_binaries(&binaries, &opts.test_args)?;
    if !opts.integration_only {
        run_doctests(
            opts,
            selected,
            host_triple,
            shims,
            target_dir_override,
            &mut counts,
            &mut identities,
            &mut exit_code,
            &mut failure_output,
        )?;
    }
    let run_ms = run_start.elapsed().as_millis() as u64;
    let wall_ms = wall_start.elapsed().as_millis() as u64;

    let report = RunReport {
        workspace_name: graph.display_name(),
        passes: vec![],
        plans: vec![],
        timings: PhaseTimings::from_phases(
            build_ms,
            link_ms,
            run_ms,
            wall_ms,
            bytes_written,
            binaries_linked,
        ),
        counts,
        test_outcomes: identities,
        parity: ParityStatus::ObservedOnly {
            actual: counts.total_accounted(),
        },
        exit_code,
        notes: vec![],
    };

    Ok(RunOutcome {
        report,
        failure_output,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn run_pipeline_in_dir(
    opts: &EngineOptions,
    graph: WorkspaceGraph,
    config: GalvConfig,
    selected: Vec<PackageInfo>,
    host_triple: String,
    shims: WrapperShims,
    run_dir: &Path,
    target_dir_override: Option<PathBuf>,
    passes: &[&dyn EnginePass],
) -> Result<RunOutcome, EngineError> {
    let linker_log = run_dir.join("linker.jsonl");
    let workspace_name = graph.display_name();
    let pass_ids: Vec<PassId> = passes.iter().map(|p| p.descriptor().id).collect();

    let mut ctx = PipelineContext {
        opts: opts.clone(),
        graph,
        config,
        selected_packages: selected,
        host_triple,
        shims,
        run_dir: run_dir.to_path_buf(),
        linker_log,
        target_dir_override,
        claimed_integration_tests: HashMap::new(),
        plans: Vec::new(),
        notes: Vec::new(),
    };

    // Stage 1: Allow each pass to inspect workspace targets and claim targets it will build.
    for pass in passes {
        if let Some(summary) = pass.prepare_build(&mut ctx)? {
            ctx.plans.push(summary);
        }
    }

    let wall_start = Instant::now();
    let build_start = Instant::now();

    let mut all_binaries: Vec<CompiledBinary> = Vec::new();

    // Stage 2a: Batch all packages with zero pass-claimed targets into one parallel Cargo build.
    let unclaimed_pkgs: Vec<&PackageInfo> = ctx
        .selected_packages
        .iter()
        .filter(|pkg| {
            ctx.claimed_integration_tests
                .get(&pkg.name)
                .is_none_or(|set| set.is_empty())
        })
        .collect();

    if !unclaimed_pkgs.is_empty() {
        let mut cmd = cargo_base_cmd(&ctx.opts, "test", ctx.target_dir_override.as_deref());
        cmd.arg("--no-run").arg("--message-format=json");
        for pkg in &unclaimed_pkgs {
            cmd.arg("-p").arg(&pkg.name);
        }
        if ctx.opts.integration_only {
            cmd.arg("--tests");
        }
        apply_linker_shim_env(
            &mut cmd,
            &ctx.shims,
            &ctx.host_triple,
            Some(&ctx.linker_log),
        );

        let out = cmd.output()?;
        if !out.status.success() {
            return Err(EngineError::CargoFailed {
                status: out.status.code().unwrap_or(1),
                stderr: String::from_utf8_lossy(&out.stderr).to_string(),
            });
        }
        all_binaries.extend(parse_compiled_binaries(
            &out.stdout,
            &unclaimed_pkgs,
            ctx.opts.integration_only,
        ));
    }

    // Stage 2b: For packages with pass-claimed integration tests, compile unit tests, bins
    // (for CARGO_BIN_EXE_*), and any unclaimed eligible integration tests via Cargo.
    for pkg in &ctx.selected_packages {
        let Some(claimed) = ctx.claimed_integration_tests.get(&pkg.name) else {
            continue;
        };
        if claimed.is_empty() {
            continue;
        }

        let need_lib = !ctx.opts.integration_only && pkg.has_lib();
        let need_bins = pkg.has_bins();
        let unclaimed_tests: Vec<&str> = pkg
            .integration_tests()
            .into_iter()
            .filter(|t| !claimed.contains(&t.name) && target_features_satisfied(t, &ctx.opts))
            .map(|t| t.name.as_str())
            .collect();

        if need_lib || need_bins || !unclaimed_tests.is_empty() {
            let mut cmd = cargo_base_cmd(&ctx.opts, "test", ctx.target_dir_override.as_deref());
            cmd.arg("--no-run")
                .arg("--message-format=json")
                .arg("-p")
                .arg(&pkg.name);
            if need_lib {
                cmd.arg("--lib");
            }
            if need_bins {
                cmd.arg("--bins");
            }
            for test_name in &unclaimed_tests {
                cmd.arg("--test").arg(test_name);
            }
            apply_linker_shim_env(
                &mut cmd,
                &ctx.shims,
                &ctx.host_triple,
                Some(&ctx.linker_log),
            );

            let out = cmd.output()?;
            if !out.status.success() {
                return Err(EngineError::CargoFailed {
                    status: out.status.code().unwrap_or(1),
                    stderr: String::from_utf8_lossy(&out.stderr).to_string(),
                });
            }
            all_binaries.extend(parse_compiled_binaries(
                &out.stdout,
                &[pkg],
                ctx.opts.integration_only,
            ));
        }
    }

    // Stage 2c: Let each active pass build its custom binaries (e.g. fused integration bins).
    for pass in passes {
        let built = pass.build_stage_binaries(&mut ctx)?;
        all_binaries.extend(built);
    }

    let build_ms = build_start.elapsed().as_millis() as u64;
    let linker_records = LinkerTimingRecord::read_jsonl(&ctx.linker_log);
    let (link_ms, bytes_written, binaries_linked) = LinkerTimingRecord::summarize(&linker_records);

    // Stage 3: Let execution-layer passes schedule/filter/wrap binaries prior to running.
    for pass in passes {
        pass.transform_execution(&mut ctx, &mut all_binaries)?;
    }

    // Stage 4: Execute all test binaries (+ doctests unless --integration-only).
    let run_start = Instant::now();
    let (mut counts, mut identities, mut exit_code, mut failure_output) =
        execute_binaries(&all_binaries, &ctx.opts.test_args)?;
    if !ctx.opts.integration_only {
        let pkg_refs: Vec<&PackageInfo> = ctx.selected_packages.iter().collect();
        run_doctests(
            &ctx.opts,
            &pkg_refs,
            &ctx.host_triple,
            &ctx.shims,
            ctx.target_dir_override.as_deref(),
            &mut counts,
            &mut identities,
            &mut exit_code,
            &mut failure_output,
        )?;
    }
    let run_ms = run_start.elapsed().as_millis() as u64;
    let wall_ms = wall_start.elapsed().as_millis() as u64;

    let report = RunReport {
        workspace_name,
        passes: pass_ids,
        plans: ctx.plans,
        timings: PhaseTimings::from_phases(
            build_ms,
            link_ms,
            run_ms,
            wall_ms,
            bytes_written,
            binaries_linked,
        ),
        counts,
        test_outcomes: identities,
        parity: ParityStatus::ObservedOnly {
            actual: counts.total_accounted(),
        },
        exit_code,
        notes: ctx.notes,
    };

    Ok(RunOutcome {
        report,
        failure_output,
    })
}

pub fn make_run_dir(galv_dir: &Path, label: &str) -> Result<PathBuf, EngineError> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = galv_dir
        .join("runs")
        .join(format!("{label}-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir)?;
    Ok(dir)
}
