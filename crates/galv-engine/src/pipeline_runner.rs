use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use galv_core::{
    galv_config::GalvConfig,
    pass_contract::{PassId, PassPlanSummary},
    progress_events::{NullProgressSink, ProgressEvent, ProgressSink},
    run_metrics::{
        LinkerTimingRecord, ParityStatus, PhaseTimings, RunReport, ZeroLinkEvent, ZeroLinkSummary,
    },
    workspace_graph::{PackageInfo, WorkspaceGraph},
};

use crate::{
    EngineError, EngineOptions, EnginePass, RunOutcome, ZeroLinkEnv,
    artifact_cache::{extract_extern_artifact_paths, record_auto_isolated},
    cargo_exec::{
        BinaryExecOutcome, CompiledBinary, aggregate_binary_outcomes, apply_package_selection,
        cargo_base_cmd, compile_standalone_tests, execute_binaries, execute_binaries_per_item,
        parse_compiled_binaries, resolve_target_runner, run_doctests, target_features_satisfied,
    },
    linker_timer::{
        CapturedRustcInvocation, WrapperShims, apply_linker_shim_env, apply_zero_link_env,
        captured_crate_name, detect_host_triple, parse_all_cargo_vv_rustc_invocations,
        prepare_wrapper_shims,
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
    /// Optional carrier integration test target per claimed package (`pkg -> target_name`)
    /// to include in Stage 2's unified multi-package Cargo build so passes inherit exact
    /// Cargo workspace feature unification without running single-package probes.
    pub carrier_targets: HashMap<String, String>,
    /// Unified `rustc` invocations captured from Stage 2's `-vv` output (or `Fresh` cache),
    /// keyed by package name.
    pub captured_carriers: HashMap<String, CapturedRustcInvocation>,
    /// `(package_name, target_name)` pairs of integration test targets already compiled by
    /// Stage 2 (carriers, isolated targets, or same-named tests across sibling crates), so
    /// passes never double-compile or duplicate them.
    pub already_built_integration_tests: HashSet<(String, String)>,
    pub plans: Vec<PassPlanSummary>,
    pub notes: Vec<String>,
    pub progress: Arc<dyn ProgressSink>,
    /// Optional `--zero-link` linker environment configured by `ZeroLinkPass::prepare_build`.
    pub zero_link_env: Option<ZeroLinkEnv>,
}

impl PipelineContext {
    pub fn effective_galv_dir(&self) -> PathBuf {
        self.target_dir_override
            .as_ref()
            .map(|d| d.join("galv"))
            .unwrap_or_else(|| self.graph.galv_dir())
    }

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

    pub fn register_carrier_target(&mut self, package_name: &str, target_name: String) {
        self.carrier_targets
            .insert(package_name.to_string(), target_name);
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
    run_pipeline_with_progress(opts, passes, Arc::new(NullProgressSink))
}

/// Executes a standalone `galv test` pipeline emitting live progress events to `progress`.
pub fn run_pipeline_with_progress(
    opts: &EngineOptions,
    passes: &[&dyn EnginePass],
    progress: Arc<dyn ProgressSink>,
) -> Result<RunOutcome, EngineError> {
    let graph = WorkspaceGraph::load(&opts.cwd, opts.manifest_path.as_deref())?;
    let config = GalvConfig::load_optional(&graph.workspace_root)?;
    let selected_refs =
        graph.selected_packages_with_exclude(&opts.packages, &opts.exclude, opts.all_workspace)?;
    let selected: Vec<PackageInfo> = selected_refs.into_iter().cloned().collect();
    let active_triple = match &opts.target {
        Some(t) => t.clone(),
        None => std::env::var("CARGO_BUILD_TARGET")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(Ok)
            .unwrap_or_else(detect_host_triple)?,
    };
    let shims = prepare_wrapper_shims(&opts.galv_exe, &graph)?;
    let run_guard = RunDirGuard(make_run_dir(&graph.galv_dir(), "run")?);

    run_pipeline_in_dir(
        opts,
        graph,
        config,
        selected,
        active_triple,
        shims,
        &run_guard.0,
        None,
        passes,
        progress,
    )
}

/// Executes vanilla `cargo test` inside `run_dir` using the exact same linker timing shim
/// and doctest runner as `run_pipeline`, for apples-to-apples benchmarking.
#[allow(clippy::too_many_arguments)]
pub fn run_vanilla_baseline(
    opts: &EngineOptions,
    graph: &WorkspaceGraph,
    selected: &[&PackageInfo],
    host_triple: &str,
    shims: &WrapperShims,
    run_dir: &Path,
    target_dir_override: Option<&Path>,
    progress: &dyn ProgressSink,
) -> Result<RunOutcome, EngineError> {
    let linker_log = run_dir.join("linker.jsonl");
    progress.on_event(ProgressEvent::Stage {
        phase: "baseline",
        detail: format!("building vanilla cargo test ({} crate(s))", selected.len()),
    });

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
    progress.on_event(ProgressEvent::PhaseSummary {
        phase: "baseline",
        detail: format!(
            "built {} bin(s) in {:.2}s (link {:.2}s)",
            binaries_linked,
            build_ms as f64 / 1000.0,
            link_ms as f64 / 1000.0
        ),
    });

    let run_start = Instant::now();
    let (counts, identities, exit_code, failure_output) = if opts.no_run {
        (Default::default(), Default::default(), 0, String::new())
    } else {
        let target_tmpdir = target_dir_override
            .map(|d| d.join("tmp"))
            .unwrap_or_else(|| graph.target_directory.join("tmp"));
        let runner = resolve_target_runner(&opts.cwd, &graph.workspace_root, host_triple);
        progress.on_event(ProgressEvent::Stage {
            phase: "baseline",
            detail: format!("running {} test binary(ies) serially", binaries.len()),
        });
        let (mut c, mut ids, mut ec, mut fail) = execute_binaries(
            &binaries,
            &opts.test_args,
            &target_tmpdir,
            runner.as_deref(),
            false,
            progress,
        )?;
        if !opts.integration_only {
            progress.on_event(ProgressEvent::Stage {
                phase: "baseline",
                detail: "running doctests".to_string(),
            });
            run_doctests(
                opts,
                selected,
                host_triple,
                shims,
                target_dir_override,
                &mut c,
                &mut ids,
                &mut ec,
                &mut fail,
            )?;
        }
        (c, ids, ec, fail)
    };
    let run_ms = run_start.elapsed().as_millis() as u64;
    let wall_ms = wall_start.elapsed().as_millis() as u64;

    progress.on_event(ProgressEvent::PhaseSummary {
        phase: "baseline",
        detail: format!(
            "{} passed · {} failed · {} ignored ({:.2}s wall)",
            counts.passed,
            counts.failed,
            counts.ignored,
            wall_ms as f64 / 1000.0
        ),
    });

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
        zero_link: None,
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
    progress: Arc<dyn ProgressSink>,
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
        carrier_targets: HashMap::new(),
        captured_carriers: HashMap::new(),
        already_built_integration_tests: HashSet::new(),
        plans: Vec::new(),
        notes: Vec::new(),
        progress,
        zero_link_env: None,
    };

    ctx.progress.on_event(ProgressEvent::Stage {
        phase: "galv",
        detail: format!(
            "planning passes for {} crate(s)",
            ctx.selected_packages.len()
        ),
    });

    // Stage 1: Allow each pass to inspect workspace targets and claim targets it will build.
    for pass in passes {
        if let Some(summary) = pass.prepare_build(&mut ctx)? {
            ctx.progress.on_event(ProgressEvent::Stage {
                phase: "build",
                detail: summary.headline.clone(),
            });
            ctx.plans.push(summary);
        }
    }

    let wall_start = Instant::now();
    let build_start = Instant::now();

    let mut all_binaries: Vec<CompiledBinary> = Vec::new();
    let selected_refs: Vec<&PackageInfo> = ctx.selected_packages.iter().collect();
    let any_claimed = ctx
        .claimed_integration_tests
        .values()
        .any(|set| !set.is_empty());

    // Stage 2: Run ONE unified Cargo build across the full selected package set so Cargo
    // preserves 100% identical workspace feature unification to vanilla `cargo test`.
    if !any_claimed {
        let mut cmd = cargo_base_cmd(&ctx.opts, "test", ctx.target_dir_override.as_deref());
        cmd.arg("--no-run").arg("--message-format=json");
        apply_package_selection(&mut cmd, &ctx.opts, &selected_refs);
        if ctx.opts.integration_only {
            cmd.arg("--tests");
        }
        apply_linker_shim_env(
            &mut cmd,
            &ctx.shims,
            &ctx.host_triple,
            Some(&ctx.linker_log),
        );
        apply_zero_link_env(&mut cmd, ctx.zero_link_env.as_ref());

        let out = cmd.output()?;
        if !out.status.success() {
            return Err(EngineError::CargoFailed {
                status: out.status.code().unwrap_or(1),
                stderr: String::from_utf8_lossy(&out.stderr).to_string(),
            });
        }
        all_binaries.extend(parse_compiled_binaries(
            &out.stdout,
            &selected_refs,
            ctx.opts.integration_only,
        ));
    } else {
        let any_lib = !ctx.opts.integration_only && selected_refs.iter().any(|p| p.has_lib());
        let any_bins = selected_refs.iter().any(|p| p.has_bins());
        let mut wanted_examples: BTreeSet<String> = BTreeSet::new();
        if !ctx.opts.integration_only {
            for pkg in &selected_refs {
                for target in pkg.testable_examples() {
                    if target_features_satisfied(pkg, target, &ctx.opts) {
                        wanted_examples.insert(target.name.clone());
                    }
                }
            }
        }

        // Enumerate every integration test target that Cargo should build directly:
        // - all eligible tests on unclaimed packages
        // - all unclaimed (isolated) eligible tests on claimed packages
        // - 1 registered carrier test per claimed package (in multi-package mode)
        let mut wanted_tests: BTreeSet<String> = BTreeSet::new();
        for pkg in &selected_refs {
            let claimed = ctx.claimed_integration_tests.get(&pkg.name);
            let carrier = ctx.carrier_targets.get(&pkg.name);
            for target in pkg.integration_tests() {
                if !target_features_satisfied(pkg, target, &ctx.opts) {
                    continue;
                }
                let is_claimed = claimed.is_some_and(|set| set.contains(&target.name));
                let is_carrier = carrier.is_some_and(|c| c == &target.name);
                if !is_claimed || is_carrier {
                    wanted_tests.insert(target.name.clone());
                }
            }
        }

        if any_lib || any_bins || !wanted_examples.is_empty() || !wanted_tests.is_empty() {
            let need_vv_capture = !ctx.carrier_targets.is_empty();
            let mut cmd = cargo_base_cmd(&ctx.opts, "test", ctx.target_dir_override.as_deref());
            cmd.arg("--no-run").arg("--message-format=json");
            if need_vv_capture {
                cmd.arg("-vv");
            }
            apply_package_selection(&mut cmd, &ctx.opts, &selected_refs);
            if any_lib {
                cmd.arg("--lib");
            }
            if any_bins {
                cmd.arg("--bins");
            }
            for example_name in &wanted_examples {
                cmd.arg("--example").arg(example_name);
            }
            for test_name in &wanted_tests {
                cmd.arg("--test").arg(test_name);
            }
            apply_linker_shim_env(
                &mut cmd,
                &ctx.shims,
                &ctx.host_triple,
                Some(&ctx.linker_log),
            );
            apply_zero_link_env(&mut cmd, ctx.zero_link_env.as_ref());

            let out = cmd.output()?;
            if !out.status.success() {
                return Err(EngineError::CargoFailed {
                    status: out.status.code().unwrap_or(1),
                    stderr: String::from_utf8_lossy(&out.stderr).to_string(),
                });
            }

            let stage2_bins =
                parse_compiled_binaries(&out.stdout, &selected_refs, ctx.opts.integration_only);
            for bin in &stage2_bins {
                if bin.is_integration_test {
                    ctx.already_built_integration_tests
                        .insert((bin.package_name.clone(), bin.target_name.clone()));
                }
            }
            all_binaries.extend(stage2_bins);

            if need_vv_capture {
                let stderr = String::from_utf8_lossy(&out.stderr);
                // Cargo always executes `rustc` with `workspace_root` as its working directory
                // (even when `galv` is invoked from a subdirectory or via `--manifest-path`).
                let invocations =
                    parse_all_cargo_vv_rustc_invocations(&stderr, &ctx.graph.workspace_root);
                capture_and_cache_carriers(&mut ctx, &invocations);
            }
        }
    }

    // Stage 2c: Let each active pass build its custom binaries (e.g. fused integration bins).
    for pass in passes {
        let built = pass.build_stage_binaries(&mut ctx)?;
        all_binaries.extend(built);
    }

    let build_ms = build_start.elapsed().as_millis() as u64;
    let linker_records = LinkerTimingRecord::read_jsonl(&ctx.linker_log);
    let (build_link_ms, _, build_bins_linked) = LinkerTimingRecord::summarize(&linker_records);
    ctx.progress.on_event(ProgressEvent::PhaseSummary {
        phase: "build",
        detail: format!(
            "ready: {} bin(s) ({} linked in {:.2}s, {:.2}s build)",
            all_binaries.len(),
            build_bins_linked,
            build_link_ms as f64 / 1000.0,
            build_ms as f64 / 1000.0
        ),
    });

    // Stage 3: Let execution-layer passes schedule/filter/wrap binaries prior to running.
    for pass in passes {
        pass.transform_execution(&mut ctx, &mut all_binaries)?;
    }

    // Stage 4: Execute all test binaries serially (matching `cargo test` and `run_vanilla_baseline`
    // so build/link passes never claim hidden concurrency wins before Pass #3 `--stream`).
    // Layer 2 fail-closed safety: if any fused shard exits non-zero (hidden library process-global
    // singleton collision or abort), re-verify that shard's targets standalone so fusion never
    // produces a false failure or drops tests on abort (0ms overhead when all shards pass).
    let run_start = Instant::now();
    let (counts, identities, exit_code, failure_output) = if ctx.opts.no_run {
        (Default::default(), Default::default(), 0, String::new())
    } else {
        let target_tmpdir = ctx
            .target_dir_override
            .as_ref()
            .map(|d| d.join("tmp"))
            .unwrap_or_else(|| ctx.graph.target_directory.join("tmp"));
        let runner =
            resolve_target_runner(&ctx.opts.cwd, &ctx.graph.workspace_root, &ctx.host_triple);
        ctx.progress.on_event(ProgressEvent::Stage {
            phase: "run",
            detail: format!("running {} test binary(ies) serially", all_binaries.len()),
        });
        let mut per_bin = execute_binaries_per_item(
            &all_binaries,
            &ctx.opts.test_args,
            &target_tmpdir,
            runner.as_deref(),
            false,
            ctx.progress.as_ref(),
        )?;

        let pkg_refs: Vec<&PackageInfo> = ctx.selected_packages.iter().collect();
        for (idx, bin) in all_binaries.iter().enumerate() {
            if per_bin[idx].exit_code == 0 || bin.fused_targets.is_empty() {
                continue;
            }
            let Some(pkg) = ctx
                .selected_packages
                .iter()
                .find(|p| p.name == bin.package_name)
            else {
                continue;
            };
            // Surgical fail-closed verification:
            // - If libtest reported specific failing test identities (e.g. 1 timing-sensitive
            //   file out of 86 in `tokio`), re-verify ONLY those failing target file(s) standalone
            //   and splice their authoritative outcomes back into the shard.
            // - If the fused binary aborted/crashed before completing (`failed == 0` or no
            //   mapped failing target), re-verify the entire shard standalone so zero tests drop.
            let failed_target_names: HashSet<String> = per_bin[idx]
                .identities
                .iter()
                .filter(|(_, outcome)| **outcome == galv_core::run_metrics::TestOutcome::Failed)
                .filter_map(|(key, _)| key.split("::").nth(1).map(str::to_string))
                .collect();
            let surgical_targets: Vec<galv_core::workspace_graph::TargetInfo> =
                if !failed_target_names.is_empty() && per_bin[idx].counts.failed > 0 {
                    bin.fused_targets
                        .iter()
                        .filter(|t| failed_target_names.contains(&t.name))
                        .cloned()
                        .collect()
                } else {
                    Vec::new()
                };
            let is_surgical =
                !surgical_targets.is_empty() && surgical_targets.len() < bin.fused_targets.len();
            let targets_to_verify = if is_surgical {
                surgical_targets
            } else {
                bin.fused_targets.clone()
            };

            ctx.progress.on_event(ProgressEvent::Stage {
                phase: "verify",
                detail: format!(
                    "re-verifying {} ({} target(s)) standalone after non-zero exit",
                    bin.target_name,
                    targets_to_verify.len()
                ),
            });
            if let Ok(standalone_bins) = compile_standalone_tests(
                &ctx.opts,
                &pkg_refs,
                pkg,
                &targets_to_verify,
                &ctx.host_triple,
                &ctx.shims,
                &ctx.linker_log,
                ctx.target_dir_override.as_deref(),
                ctx.zero_link_env.as_ref(),
            ) && let Ok((s_counts, s_ids, s_exit, s_fail)) = execute_binaries(
                &standalone_bins,
                &ctx.opts.test_args,
                &target_tmpdir,
                runner.as_deref(),
                false,
                ctx.progress.as_ref(),
            ) {
                if s_exit == 0 {
                    let isolated_names: Vec<String> =
                        targets_to_verify.iter().map(|t| t.name.clone()).collect();
                    if !ctx.opts.no_cache {
                        record_auto_isolated(&ctx.effective_galv_dir(), &pkg.name, &isolated_names);
                    }
                    ctx.notes.push(format!(
                        "{}: suspected process-state collision in {} — verified [{}] standalone (passed; auto-isolated for future runs)",
                        pkg.name,
                        bin.target_name,
                        isolated_names.join(", ")
                    ));
                }
                if is_surgical {
                    let verified_set: HashSet<&str> =
                        targets_to_verify.iter().map(|t| t.name.as_str()).collect();
                    let mut merged_ids = per_bin[idx].identities.clone();
                    merged_ids.retain(|k, _| {
                        k.split("::")
                            .nth(1)
                            .is_none_or(|t| !verified_set.contains(t))
                    });
                    merged_ids.extend(s_ids);
                    let mut merged_counts = galv_core::run_metrics::TestCounts::default();
                    for outcome in merged_ids.values() {
                        match outcome {
                            galv_core::run_metrics::TestOutcome::Ok => merged_counts.passed += 1,
                            galv_core::run_metrics::TestOutcome::Failed => {
                                merged_counts.failed += 1
                            }
                            galv_core::run_metrics::TestOutcome::Ignored => {
                                merged_counts.ignored += 1
                            }
                        }
                    }
                    merged_counts.filtered_out = per_bin[idx].counts.filtered_out;
                    per_bin[idx] = BinaryExecOutcome {
                        counts: merged_counts,
                        identities: merged_ids,
                        exit_code: s_exit,
                        failure_output: s_fail,
                    };
                } else {
                    per_bin[idx] = BinaryExecOutcome {
                        counts: s_counts,
                        identities: s_ids,
                        exit_code: s_exit,
                        failure_output: s_fail,
                    };
                }
            }
        }

        let (mut c, mut ids, mut ec, mut fail) = aggregate_binary_outcomes(per_bin);
        if !ctx.opts.integration_only {
            ctx.progress.on_event(ProgressEvent::Stage {
                phase: "doctests",
                detail: "running doctests".to_string(),
            });
            run_doctests(
                &ctx.opts,
                &pkg_refs,
                &ctx.host_triple,
                &ctx.shims,
                ctx.target_dir_override.as_deref(),
                &mut c,
                &mut ids,
                &mut ec,
                &mut fail,
            )?;
        }
        (c, ids, ec, fail)
    };
    let run_ms = run_start.elapsed().as_millis() as u64;
    let wall_ms = wall_start.elapsed().as_millis() as u64;

    // Re-read linker log after Stage 4 so any fail-closed standalone verification links are
    // honestly reflected in binaries_linked and bytes_written.
    let final_linker_records = LinkerTimingRecord::read_jsonl(&ctx.linker_log);
    let (link_ms, mut bytes_written, binaries_linked) =
        LinkerTimingRecord::summarize(&final_linker_records);

    let zero_link_summary = ctx.zero_link_env.as_ref().map(|zl| {
        let events = ZeroLinkEvent::read_jsonl(&zl.log_path);
        let summary = ZeroLinkSummary::from_events(&events);
        // Account honestly for newly written dep-bundle `.dylib`/`.so` bytes on cold builds.
        bytes_written = bytes_written
            .saturating_add(summary.sysroot_bundle_bytes)
            .saturating_add(summary.deps_bundle_bytes);
        if summary.sysroot_bundles_built > 0
            || summary.deps_bundles_built > 0
            || summary.hot_links > 0
        {
            ctx.progress.on_event(ProgressEvent::PhaseSummary {
                phase: "zero-link",
                detail: format!(
                    "{} hot link(s) (avg {}ms) · {} sysroot / {} deps bundle(s) built · {} fallback(s)",
                    summary.hot_links,
                    summary.avg_hot_link_ms(),
                    summary.sysroot_bundles_built,
                    summary.deps_bundles_built,
                    summary.fallbacks,
                ),
            });
        }
        summary
    });

    ctx.progress.on_event(ProgressEvent::PhaseSummary {
        phase: "galv",
        detail: format!(
            "{} passed · {} failed · {} ignored ({:.2}s wall)",
            counts.passed,
            counts.failed,
            counts.ignored,
            wall_ms as f64 / 1000.0
        ),
    });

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
        zero_link: zero_link_summary,
    };

    Ok(RunOutcome {
        report,
        failure_output,
    })
}

/// Runs `cargo build` or `cargo run` with active build/load passes (e.g. `--zero-link`),
/// inheriting stdio for interactive UX and returning `(exit_code, wall_ms, link_ms, binaries_linked, zero_link)`.
pub fn run_cargo_subcommand_with_passes(
    subcommand: &str,
    opts: &EngineOptions,
    passes: &[&dyn EnginePass],
    bin_name: Option<&str>,
    passthrough_args: &[String],
) -> Result<(i32, u64, u64, usize, Option<ZeroLinkSummary>), EngineError> {
    let graph = WorkspaceGraph::load(&opts.cwd, opts.manifest_path.as_deref())?;
    let config = GalvConfig::load_optional(&graph.workspace_root)?;
    let selected_refs =
        graph.selected_packages_with_exclude(&opts.packages, &opts.exclude, opts.all_workspace)?;
    let selected: Vec<PackageInfo> = selected_refs.into_iter().cloned().collect();
    let active_triple = match &opts.target {
        Some(t) => t.clone(),
        None => std::env::var("CARGO_BUILD_TARGET")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(Ok)
            .unwrap_or_else(detect_host_triple)?,
    };
    let shims = prepare_wrapper_shims(&opts.galv_exe, &graph)?;
    let run_guard = RunDirGuard(make_run_dir(&graph.galv_dir(), subcommand)?);
    let linker_log = run_guard.0.join("linker.jsonl");

    let mut ctx = PipelineContext {
        opts: opts.clone(),
        graph,
        config,
        selected_packages: selected,
        host_triple: active_triple.clone(),
        shims: shims.clone(),
        run_dir: run_guard.0.clone(),
        linker_log: linker_log.clone(),
        target_dir_override: None,
        claimed_integration_tests: HashMap::new(),
        carrier_targets: HashMap::new(),
        captured_carriers: HashMap::new(),
        already_built_integration_tests: HashSet::new(),
        plans: Vec::new(),
        notes: Vec::new(),
        progress: Arc::new(NullProgressSink),
        zero_link_env: None,
    };

    for pass in passes {
        let _ = pass.prepare_build(&mut ctx)?;
    }

    let wall_start = Instant::now();
    let mut cmd = cargo_base_cmd(opts, subcommand, None);
    if !opts.packages.is_empty() {
        for p in &opts.packages {
            cmd.arg("-p").arg(p);
        }
    } else if opts.all_workspace && subcommand == "build" {
        cmd.arg("--workspace");
    }
    if let Some(bin) = bin_name {
        cmd.arg("--bin").arg(bin);
    }
    if !passthrough_args.is_empty() {
        cmd.arg("--").args(passthrough_args);
    }
    apply_linker_shim_env(&mut cmd, &shims, &active_triple, Some(&linker_log));
    apply_zero_link_env(&mut cmd, ctx.zero_link_env.as_ref());

    let status = cmd.status()?;
    let wall_ms = wall_start.elapsed().as_millis() as u64;
    let records = LinkerTimingRecord::read_jsonl(&linker_log);
    let (link_ms, _, bins_linked) = LinkerTimingRecord::summarize(&records);
    let zl_summary = ctx.zero_link_env.as_ref().map(|zl| {
        let events = ZeroLinkEvent::read_jsonl(&zl.log_path);
        ZeroLinkSummary::from_events(&events)
    });

    Ok((
        status.code().unwrap_or(1),
        wall_ms,
        link_ms,
        bins_linked,
        zl_summary,
    ))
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

fn capture_and_cache_carriers(ctx: &mut PipelineContext, invocations: &[CapturedRustcInvocation]) {
    let cache_dir = ctx.graph.galv_dir().join("capture-cache");
    let _ = fs::create_dir_all(&cache_dir);

    for (pkg_name, carrier_name) in &ctx.carrier_targets {
        let expected_crate = carrier_name.replace('-', "_");
        let cache_path = cache_dir.join(format!(
            "{:016x}.json",
            carrier_cache_key(ctx, pkg_name, carrier_name)
        ));

        let matched = invocations.iter().rev().find(|cap| {
            cap.env.get("CARGO_PKG_NAME").map(String::as_str) == Some(pkg_name.as_str())
                && captured_crate_name(cap) == Some(expected_crate.as_str())
                && cap.args.iter().any(|a| a == "--test")
        });

        if let Some(cap) = matched {
            if let Ok(bytes) = serde_json::to_vec(cap) {
                let _ = fs::write(&cache_path, bytes);
            }
            ctx.captured_carriers.insert(pkg_name.clone(), cap.clone());
        } else if let Ok(raw) = fs::read(&cache_path)
            && let Ok(cached) = serde_json::from_slice::<CapturedRustcInvocation>(&raw)
            && carrier_externs_exist(&cached)
        {
            // Cargo reported this carrier as `Fresh` under the exact same selection, profile,
            // target, and features, and every linked `--extern` artifact is present on disk.
            ctx.captured_carriers.insert(pkg_name.clone(), cached);
        }
    }
}

fn carrier_externs_exist(cap: &CapturedRustcInvocation) -> bool {
    let externs = extract_extern_artifact_paths(&cap.args, &cap.cwd);
    externs.iter().all(|p| p.is_file())
}

fn carrier_cache_key(ctx: &PipelineContext, pkg_name: &str, carrier_name: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    ctx.graph.workspace_root.hash(&mut hasher);
    ctx.target_dir_override.hash(&mut hasher);
    ctx.host_triple.hash(&mut hasher);
    ctx.opts.release.hash(&mut hasher);
    ctx.opts.profile.hash(&mut hasher);
    ctx.opts.locked.hash(&mut hasher);
    ctx.opts.offline.hash(&mut hasher);
    ctx.opts.frozen.hash(&mut hasher);
    ctx.opts.all_features.hash(&mut hasher);
    ctx.opts.no_default_features.hash(&mut hasher);
    ctx.opts.features.hash(&mut hasher);
    let mut pkg_names: Vec<&str> = ctx
        .selected_packages
        .iter()
        .map(|p| p.name.as_str())
        .collect();
    pkg_names.sort_unstable();
    pkg_names.hash(&mut hasher);
    pkg_name.hash(&mut hasher);
    carrier_name.hash(&mut hasher);
    hasher.finish()
}
