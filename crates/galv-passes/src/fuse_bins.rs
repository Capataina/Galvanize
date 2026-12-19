pub mod fused_rustc_driver;
pub mod shadow_harness_gen;
pub mod test_target_audit;

use std::fs;

use galv_core::{
    CoreError,
    pass_contract::{
        IsolatedItem, OptimizationPass, PassDescriptor, PassId, PassPlanSummary, PassTarget,
        RiskTier,
    },
    progress_events::ProgressEvent,
    workspace_graph::{PackageInfo, TargetInfo, WorkspaceGraph},
};
use galv_engine::{
    EngineError, EnginePass, FuseShardsMode,
    artifact_cache::{load_auto_isolated, prune_extra_shards},
    cargo_exec::{CompiledBinary, compile_standalone_tests},
    pipeline_runner::PipelineContext,
};

use self::{
    fused_rustc_driver::{build_fused_shard_binaries, resolve_carrier_invocation},
    shadow_harness_gen::sanitize_slug,
    test_target_audit::{
        IsolatedTestTarget, PackageFusePlan, audit_package_tests, audit_package_tests_with_features,
    },
};

/// Pass #1 (`--fuse-bins`): consolidates compatible `tests/*.rs` integration test
/// targets per package into adaptive size-balanced shadow shards under `target/galv/`.
#[derive(Debug, Default)]
pub struct FuseBinsPass {
    pub exclude: Vec<String>,
}

impl FuseBinsPass {
    pub fn with_exclusions(exclude: Vec<String>) -> Self {
        Self { exclude }
    }
}

/// Pure heuristic selecting how many fused shards a single crate should compile into.
///
/// Goals:
/// - 2-core CI or small crates (`< 6` fusable files): always `1` shard (maximum link + disk savings).
/// - Multi-crate runs where crates already saturate CPU cores: `1` shard per crate (except massive
///   outlier crates like `tokio` with `>= 24` integration tests, which still benefit from 2–4 shards).
/// - Single-crate laptop runs (e.g. `burn-core` 11 tests on 10 cores): `2–4` balanced shards so
///   `rustc` compiles across multiple cores AND cuts links dramatically.
pub fn choose_shard_count(
    available_cores: usize,
    active_fused_crates: usize,
    fusable_count: usize,
    mode: FuseShardsMode,
) -> usize {
    if fusable_count < 2 {
        return 1;
    }
    match mode {
        FuseShardsMode::Fixed(k) => k.clamp(1, fusable_count),
        FuseShardsMode::Auto => {
            if available_cores <= 2 || fusable_count < 6 {
                return 1;
            }
            let max_by_files = (fusable_count / 3).max(1);
            let per_crate_budget = (available_cores / active_fused_crates.max(1)).max(1);
            let target = if fusable_count >= 24 {
                per_crate_budget.max(available_cores.min(4) / 2).max(2)
            } else {
                per_crate_budget
            };
            target.min(max_by_files).clamp(1, 4)
        }
    }
}

/// Partitions `targets` into `shard_count` size-balanced buckets using Longest Processing Time
/// (LPT) greedy bin-packing by source file size, preserving deterministic order within each shard.
pub fn partition_targets_balanced(
    targets: &[TargetInfo],
    shard_count: usize,
) -> Vec<Vec<TargetInfo>> {
    let k = shard_count.clamp(1, targets.len().max(1));
    if k == 1 || targets.len() <= 1 {
        return vec![targets.to_vec()];
    }

    let mut weighted: Vec<(u64, &TargetInfo)> = targets
        .iter()
        .map(|t| {
            let bytes = fs::metadata(&t.src_path).map(|m| m.len()).unwrap_or(1024);
            (bytes, t)
        })
        .collect();
    weighted.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.name.cmp(&b.1.name)));

    let mut loads = vec![0u64; k];
    let mut shards: Vec<Vec<TargetInfo>> = vec![Vec::new(); k];

    for (bytes, target) in weighted {
        let min_idx = loads
            .iter()
            .enumerate()
            .min_by_key(|&(_, load)| *load)
            .map(|(i, _)| i)
            .unwrap_or(0);
        loads[min_idx] = loads[min_idx].saturating_add(bytes);
        shards[min_idx].push(target.clone());
    }

    for shard in &mut shards {
        shard.sort_by(|a, b| a.name.cmp(&b.name));
    }
    shards.retain(|s| !s.is_empty());
    shards
}

impl OptimizationPass for FuseBinsPass {
    fn descriptor(&self) -> PassDescriptor {
        PassDescriptor {
            id: PassId::FuseBins,
            summary: "Consolidate compatible tests/*.rs integration tests into adaptive sharded binaries",
            targets: &[PassTarget::Test],
            risk: RiskTier::ZeroRisk,
            conflicts_with: &[],
        }
    }

    fn plan(&self, workspace: &WorkspaceGraph) -> Result<PassPlanSummary, CoreError> {
        let packages = workspace.selected_packages(&[], false)?;
        let plans: Vec<PackageFusePlan> = packages
            .into_iter()
            .map(|pkg| audit_package_tests(pkg, &self.exclude))
            .collect();
        let cores = available_cores();
        let active_crates = plans.iter().filter(|p| p.needs_fusion()).count();
        let shard_counts: Vec<usize> = plans
            .iter()
            .map(|p| {
                if p.needs_fusion() {
                    choose_shard_count(cores, active_crates, p.fusable.len(), FuseShardsMode::Auto)
                } else {
                    0
                }
            })
            .collect();
        Ok(summarize_plans(&plans, &shard_counts, 0))
    }
}

impl EnginePass for FuseBinsPass {
    fn prepare_build(
        &self,
        ctx: &mut PipelineContext,
    ) -> Result<Option<PassPlanSummary>, EngineError> {
        let base_exclusions = merged_exclusions(&self.exclude, &ctx.config.fuse_bins.exclude);
        let auto_isolated = if ctx.opts.no_cache {
            Default::default()
        } else {
            load_auto_isolated(&ctx.effective_galv_dir())
        };
        let mut plans: Vec<PackageFusePlan> = ctx
            .selected_packages
            .iter()
            .map(|pkg| {
                let mut pkg_exclusions = base_exclusions.clone();
                if let Some(extra) = auto_isolated.get(&pkg.name) {
                    pkg_exclusions.extend(extra.iter().cloned());
                }
                audit_package_tests_with_features(
                    pkg,
                    &pkg_exclusions,
                    ctx.opts.all_features,
                    ctx.opts.no_default_features,
                    &ctx.opts.features,
                )
            })
            .collect();

        // Fail-closed on name filters (`--exact`, `--skip`, or positional test name filters):
        // fusing prefixes test names with `<file>::`, which would cause substring/skip/exact
        // matching to accidentally include or exclude tests based on the synthetic file prefix.
        if test_args_contain_name_filter(&ctx.opts.test_args) {
            ctx.notes.push(
                "kept standalone: test name filter (--exact / --skip / positional) requires unmodified test names".to_string(),
            );
            for plan in &mut plans {
                for target in plan.fusable.drain(..) {
                    plan.isolated.push(IsolatedTestTarget {
                        target,
                        reason: "test name filter".to_string(),
                    });
                }
            }
            let zeros = vec![0; plans.len()];
            return Ok(Some(summarize_plans(&plans, &zeros, 0)));
        }

        let multi_package = ctx.selected_packages.len() > 1;
        let mut planned_fusable_counts = vec![0usize; plans.len()];
        for (idx, plan) in plans.iter().enumerate() {
            if multi_package {
                if plan.fusable.len() >= 3
                    && let Some(carrier) = pick_smallest_target(&plan.fusable)
                {
                    ctx.register_carrier_target(&plan.package.name, carrier.name.clone());
                    ctx.claim_integration_tests(
                        &plan.package.name,
                        plan.fusable
                            .iter()
                            .filter(|t| t.name != carrier.name)
                            .map(|t| t.name.clone()),
                    );
                    planned_fusable_counts[idx] = plan.fusable.len() - 1;
                }
            } else if plan.needs_fusion() {
                ctx.claim_integration_tests(
                    &plan.package.name,
                    plan.fusable.iter().map(|t| t.name.clone()),
                );
                planned_fusable_counts[idx] = plan.fusable.len();
            }
        }

        let cores = available_cores();
        let active_crates = planned_fusable_counts.iter().filter(|&&c| c >= 2).count();
        let shard_counts: Vec<usize> = planned_fusable_counts
            .iter()
            .map(|&count| {
                if count >= 2 {
                    choose_shard_count(cores, active_crates, count, ctx.opts.fuse_shards)
                } else {
                    0
                }
            })
            .collect();

        Ok(Some(summarize_plans(&plans, &shard_counts, 0)))
    }

    fn build_stage_binaries(
        &self,
        ctx: &mut PipelineContext,
    ) -> Result<Vec<CompiledBinary>, EngineError> {
        let base_exclusions = merged_exclusions(&self.exclude, &ctx.config.fuse_bins.exclude);
        let auto_isolated = if ctx.opts.no_cache {
            Default::default()
        } else {
            load_auto_isolated(&ctx.effective_galv_dir())
        };
        let bins_dir_buf = ctx.run_dir.join("bins");
        fs::create_dir_all(&bins_dir_buf)?;
        let bins_dir = bins_dir_buf.as_path();
        let run_dir = ctx.run_dir.as_path();
        let effective_galv_dir = ctx.effective_galv_dir();
        let cache_dir = effective_galv_dir.join("cache");

        let mut plans: Vec<PackageFusePlan> = ctx
            .selected_packages
            .iter()
            .map(|pkg| {
                let mut pkg_exclusions = base_exclusions.clone();
                if let Some(extra) = auto_isolated.get(&pkg.name) {
                    pkg_exclusions.extend(extra.iter().cloned());
                }
                audit_package_tests_with_features(
                    pkg,
                    &pkg_exclusions,
                    ctx.opts.all_features,
                    ctx.opts.no_default_features,
                    &ctx.opts.features,
                )
            })
            .collect();

        let opts = &ctx.opts;
        let workspace_root = ctx.graph.workspace_root.as_path();
        let linker_log = &ctx.linker_log;
        let host_triple = &ctx.host_triple;
        let shims = &ctx.shims;
        let target_dir_override = ctx.target_dir_override.as_deref();
        let zero_link_env = ctx.zero_link_env.as_ref();
        let stream_submitter = ctx.stream_submitter.clone();
        let claimed_map = &ctx.claimed_integration_tests;
        let carrier_targets = &ctx.carrier_targets;
        let captured_carriers = &ctx.captured_carriers;
        let already_built = &ctx.already_built_integration_tests;
        let all_selected: Vec<&PackageInfo> = ctx.selected_packages.iter().collect();
        let all_selected_slice = all_selected.as_slice();
        let progress = ctx.progress.as_ref();

        // Filter out targets already built by Stage 2, resolve carriers, and plan shard counts.
        let mut pkg_carriers: Vec<Option<TargetInfo>> = Vec::with_capacity(plans.len());
        let mut active_indices: Vec<usize> = Vec::new();
        for (idx, plan) in plans.iter_mut().enumerate() {
            let claimed = claimed_map
                .get(&plan.package.name)
                .is_some_and(|set| set.len() >= 2);
            if !claimed {
                pkg_carriers.push(None);
                continue;
            }
            let carrier = carrier_targets
                .get(&plan.package.name)
                .and_then(|name| plan.fusable.iter().find(|t| &t.name == name))
                .cloned()
                .or_else(|| plan.fusable.first().cloned());

            plan.fusable
                .retain(|t| !already_built.contains(&(plan.package.name.clone(), t.name.clone())));

            pkg_carriers.push(carrier);
            if !plan.fusable.is_empty() {
                active_indices.push(idx);
            }
        }

        let cores = available_cores();
        let active_fused_crates = active_indices
            .iter()
            .filter(|&&idx| plans[idx].needs_fusion())
            .count();

        let mut shard_counts = vec![0usize; plans.len()];
        for &idx in &active_indices {
            if plans[idx].needs_fusion() {
                shard_counts[idx] = choose_shard_count(
                    cores,
                    active_fused_crates,
                    plans[idx].fusable.len(),
                    opts.fuse_shards,
                );
            }
        }

        let total_planned_shards: usize = shard_counts.iter().sum();
        if total_planned_shards > 0 {
            let total_fusable: usize = active_indices
                .iter()
                .filter(|&&i| plans[i].needs_fusion())
                .map(|&i| plans[i].fusable.len())
                .sum();
            progress.on_event(ProgressEvent::Stage {
                phase: "fuse-bins",
                detail: format!(
                    "fusing {total_fusable} integration tests across {active_fused_crates} crate(s) into {total_planned_shards} shard(s)"
                ),
            });
        }

        struct PackageBuildOutput {
            binaries: Vec<CompiledBinary>,
            notes: Vec<String>,
            plan_changed: bool,
            cache_hits: usize,
            final_shards: usize,
        }

        // Compile every claimed package's shards concurrently across CPU cores.
        let results: Vec<Result<PackageBuildOutput, EngineError>> = std::thread::scope(|scope| {
            let handles: Vec<_> = plans
                .iter_mut()
                .enumerate()
                .map(|(idx, plan)| {
                    let carrier = pkg_carriers[idx].clone();
                    let planned_shards = shard_counts[idx];
                    let eff_galv = effective_galv_dir.as_path();
                    let cache_root = cache_dir.as_path();
                    let pkg_submitter = stream_submitter.clone();
                    scope.spawn(move || {
                        let Some(carrier) = carrier else {
                            return Ok(PackageBuildOutput {
                                binaries: Vec::new(),
                                notes: Vec::new(),
                                plan_changed: false,
                                cache_hits: 0,
                                final_shards: 0,
                            });
                        };

                        if plan.fusable.is_empty() {
                            return Ok(PackageBuildOutput {
                                binaries: Vec::new(),
                                notes: Vec::new(),
                                plan_changed: false,
                                cache_hits: 0,
                                final_shards: 0,
                            });
                        }

                        if !plan.needs_fusion() {
                            let remaining: Vec<TargetInfo> = std::mem::take(&mut plan.fusable);
                            let standalone = compile_standalone_tests(
                                opts,
                                all_selected_slice,
                                &plan.package,
                                &remaining,
                                host_triple,
                                shims,
                                linker_log,
                                target_dir_override,
                                zero_link_env,
                            )?;
                            return Ok(PackageBuildOutput {
                                binaries: standalone,
                                notes: Vec::new(),
                                plan_changed: true,
                                cache_hits: 0,
                                final_shards: 0,
                            });
                        }

                        let pkg_name = plan.package.name.clone();
                        let pkg_slug = sanitize_slug(&pkg_name);
                        let original_fusable = plan.fusable.clone();
                        let original_isolated = plan.isolated.clone();
                        let pre_captured = captured_carriers.get(&pkg_name);

                        let captured = match resolve_carrier_invocation(
                            opts,
                            workspace_root,
                            &plan.package,
                            &carrier,
                            pre_captured,
                            host_triple,
                            shims,
                            target_dir_override,
                        ) {
                            Ok(cap) => cap,
                            Err(err) => {
                                let fallback_bins = compile_standalone_tests(
                                    opts,
                                    all_selected_slice,
                                    &plan.package,
                                    &plan.fusable,
                                    host_triple,
                                    shims,
                                    linker_log,
                                    target_dir_override,
                                    zero_link_env,
                                )?;
                                for target in plan.fusable.drain(..) {
                                    plan.isolated.push(IsolatedTestTarget {
                                        target,
                                        reason: "fusion compile fallback".to_string(),
                                    });
                                }
                                return Ok(PackageBuildOutput {
                                    binaries: fallback_bins,
                                    notes: vec![format!(
                                        "{pkg_name}: fell back to standalone integration tests ({err})"
                                    )],
                                    plan_changed: true,
                                    cache_hits: 0,
                                    final_shards: 0,
                                });
                            }
                        };

                        let mut shards = partition_targets_balanced(&plan.fusable, planned_shards);
                        let original_shards = shards.clone();
                        let total_shards = shards.len();
                        if !opts.no_cache {
                            prune_extra_shards(cache_root, &pkg_slug, total_shards);
                        }

                        // Build all shards of this package in parallel too (critical for
                        // single-crate laptop runs like `burn-core` or 200-test `tokio`).
                        let shard_outcomes: Vec<
                            Result<(fused_rustc_driver::ShardBuildResult, Vec<String>), EngineError>,
                        > = std::thread::scope(|shard_scope| {
                            let pkg_ref = &plan.package;
                            let carrier_ref = &carrier;
                            let cap_ref = &captured;
                            let shard_handles: Vec<_> = shards
                                .iter_mut()
                                .enumerate()
                                .map(|(shard_idx, shard_targets)| {
                                    let shard_submitter = pkg_submitter.clone();
                                    shard_scope.spawn(move || {
                                        let mut shard_notes = Vec::new();
                                        let res = build_fused_shard_binaries(
                                            opts,
                                            all_selected_slice,
                                            pkg_ref,
                                            shard_targets,
                                            shard_idx,
                                            total_shards,
                                            carrier_ref,
                                            cap_ref,
                                            eff_galv,
                                            run_dir,
                                            bins_dir,
                                            linker_log,
                                            host_triple,
                                            shims,
                                            target_dir_override,
                                            zero_link_env,
                                            &mut shard_notes,
                                        )?;
                                        if let Some(sub) = &shard_submitter {
                                            for bin in &res.binaries {
                                                sub.push(bin.clone());
                                            }
                                        }
                                        Ok((res, shard_notes))
                                    })
                                })
                                .collect();
                            shard_handles
                                .into_iter()
                                .map(|h| {
                                    h.join().unwrap_or_else(|_| {
                                        Err(EngineError::RustcFailed {
                                            status: 1,
                                            stderr: "fused shard worker thread panicked".to_string(),
                                        })
                                    })
                                })
                                .collect()
                        });

                        let mut binaries = Vec::new();
                        let mut local_notes = Vec::new();
                        let mut cache_hits = 0usize;
                        let mut built_shards = 0usize;
                        let mut failed_targets: Vec<TargetInfo> = Vec::new();
                        let mut first_err = None;

                        for (shard_idx, outcome) in shard_outcomes.into_iter().enumerate() {
                            match outcome {
                                Ok((res, notes)) => {
                                    if res.cache_hit {
                                        cache_hits += 1;
                                    }
                                    built_shards += 1;
                                    for iso in res.isolated_targets {
                                        plan.fusable.retain(|t| t.name != iso.name);
                                        plan.isolated.push(IsolatedTestTarget {
                                            target: iso,
                                            reason: "fusion compile fallback".to_string(),
                                        });
                                    }
                                    binaries.extend(res.binaries);
                                    local_notes.extend(notes);
                                }
                                Err(err) => {
                                    if let Some(orig) = original_shards.get(shard_idx) {
                                        failed_targets.extend(orig.iter().cloned());
                                    }
                                    if first_err.is_none() {
                                        first_err = Some(err);
                                    }
                                }
                            }
                        }

                        if !failed_targets.is_empty() {
                            // Fail-closed per-shard fallback: preserve any sibling shards that
                            // already compiled (and may already be executing under `--stream`)
                            // and compile ONLY the failed shard's targets standalone so no target
                            // is ever dropped or double-executed.
                            let err = first_err.unwrap_or_else(|| EngineError::RustcFailed {
                                status: 1,
                                stderr: "shard compilation failed".to_string(),
                            });
                            local_notes.push(format!(
                                "{pkg_name}: fell back to standalone for {} target(s) after shard compile error ({err})",
                                failed_targets.len()
                            ));
                            let fallback_bins = compile_standalone_tests(
                                opts,
                                all_selected_slice,
                                &plan.package,
                                &failed_targets,
                                host_triple,
                                shims,
                                linker_log,
                                target_dir_override,
                                zero_link_env,
                            )?;
                            if let Some(sub) = &pkg_submitter {
                                for bin in &fallback_bins {
                                    sub.push(bin.clone());
                                }
                            }
                            binaries.extend(fallback_bins);
                            for target in failed_targets {
                                plan.fusable.retain(|t| t.name != target.name);
                                plan.isolated.push(IsolatedTestTarget {
                                    target,
                                    reason: "fusion compile fallback".to_string(),
                                });
                            }
                        }

                        let plan_changed = plan.fusable.len() != original_fusable.len()
                            || plan.isolated.len() != original_isolated.len();
                        Ok(PackageBuildOutput {
                            binaries,
                            notes: local_notes,
                            plan_changed,
                            cache_hits,
                            final_shards: built_shards,
                        })
                    })
                })
                .collect();

            handles
                .into_iter()
                .map(|h| {
                    h.join().unwrap_or_else(|_| {
                        Err(EngineError::RustcFailed {
                            status: 1,
                            stderr: "fused package worker thread panicked".to_string(),
                        })
                    })
                })
                .collect()
        });

        let mut built_binaries = Vec::new();
        let mut plan_changed = false;
        let mut total_cache_hits = 0usize;
        let mut final_shard_counts = Vec::with_capacity(plans.len());

        for outcome in results {
            let out = outcome?;
            built_binaries.extend(out.binaries);
            ctx.notes.extend(out.notes);
            total_cache_hits += out.cache_hits;
            final_shard_counts.push(out.final_shards);
            if out.plan_changed {
                plan_changed = true;
            }
        }

        if total_cache_hits > 0 {
            ctx.progress.on_event(ProgressEvent::PhaseSummary {
                phase: "cache",
                detail: format!("{total_cache_hits} fused shard(s) reused from warm cache (0ms)"),
            });
            plan_changed = true;
        }

        if plan_changed || final_shard_counts != shard_counts {
            ctx.update_plan_summary(summarize_plans(
                &plans,
                &final_shard_counts,
                total_cache_hits,
            ));
        }

        Ok(built_binaries)
    }
}

/// Returns true if `test_args` contains any libtest test-name filter (`--exact`, `--skip`, or
/// a positional substring filter). Fusing prefixes test names with `<file>::`, so any name
/// filter must fall back to standalone targets to match Cargo's exact selection semantics.
fn test_args_contain_name_filter(test_args: &[String]) -> bool {
    let mut iter = test_args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--exact" || arg == "--skip" || arg.starts_with("--skip=") {
            return true;
        }
        // Skip option values for known value-taking libtest flags so their values aren't
        // misclassified as positional test name filters.
        if matches!(
            arg.as_str(),
            "--format"
                | "--color"
                | "--test-threads"
                | "--logfile"
                | "--report-time"
                | "--shuffle-seed"
                | "-Z"
        ) {
            let _ = iter.next();
            continue;
        }
        if !arg.starts_with('-') {
            return true;
        }
    }
    false
}

fn available_cores() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2)
}

fn pick_smallest_target(targets: &[TargetInfo]) -> Option<&TargetInfo> {
    targets.iter().min_by_key(|t| {
        let size = fs::metadata(&t.src_path)
            .map(|m| m.len())
            .unwrap_or(u64::MAX);
        (size, t.name.as_str())
    })
}

fn merged_exclusions(pass_excludes: &[String], config_excludes: &[String]) -> Vec<String> {
    let mut out = pass_excludes.to_vec();
    for item in config_excludes {
        if !out.contains(item) {
            out.push(item.clone());
        }
    }
    out
}

fn summarize_plans(
    plans: &[PackageFusePlan],
    shard_counts: &[usize],
    cache_hits: usize,
) -> PassPlanSummary {
    let mut total_bins = 0usize;
    let mut fused_bins = 0usize;
    let mut total_shards = 0usize;
    let mut isolated = Vec::new();

    for (idx, plan) in plans.iter().enumerate() {
        total_bins += plan.total_integration_tests();
        let shards = shard_counts.get(idx).copied().unwrap_or(0);
        if shards > 0 && plan.needs_fusion() {
            fused_bins += plan.fusable.len();
            total_shards += shards;
        }
        for item in &plan.isolated {
            isolated.push(IsolatedItem {
                package: plan.package.name.clone(),
                target: item.target.name.clone(),
                reason: item.reason.clone(),
            });
        }
    }

    let cache_suffix = if cache_hits > 0 {
        format!(" · {cache_hits} cached")
    } else {
        String::new()
    };

    let headline = if total_shards > 0 {
        let standalone_count = total_bins.saturating_sub(fused_bins);
        let bin_word = if total_shards == 1 {
            "binary"
        } else {
            "binaries"
        };
        if standalone_count > 0 {
            format!(
                "{fused_bins}/{total_bins} integration tests → {total_shards} {bin_word} · {standalone_count} kept standalone{cache_suffix}"
            )
        } else {
            format!(
                "{fused_bins}/{total_bins} integration tests → {total_shards} {bin_word}{cache_suffix}"
            )
        }
    } else if total_bins > 0 {
        format!("no multi-test crates to fuse ({total_bins} standalone integration test(s))")
    } else {
        "no integration test files (tests/*.rs) in selected packages".to_string()
    };

    PassPlanSummary {
        pass: PassId::FuseBins,
        headline,
        items_transformed: fused_bins,
        items_total: total_bins,
        isolated,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn adaptive_shard_heuristic_scales_for_laptop_and_ci() {
        // 2-core CI always fuses into 1 binary per crate.
        assert_eq!(choose_shard_count(2, 1, 20, FuseShardsMode::Auto), 1);
        // Tiny crates stay 1 binary even on 10-core laptops.
        assert_eq!(choose_shard_count(10, 1, 5, FuseShardsMode::Auto), 1);
        // Single-crate burn-core (11 tests) on 10-core laptop splits into 3 balanced shards.
        assert_eq!(choose_shard_count(10, 1, 11, FuseShardsMode::Auto), 3);
        // 6-crate burn on 10 cores: 1 shard per crate (total 6 parallel rustc processes).
        assert_eq!(choose_shard_count(10, 6, 10, FuseShardsMode::Auto), 1);
        // Massive crate like tokio (200 tests) gets parallel shards even in multi-crate run.
        assert_eq!(choose_shard_count(10, 4, 200, FuseShardsMode::Auto), 2);
        // Fixed override is respected and clamped to fusable_count.
        assert_eq!(choose_shard_count(10, 1, 5, FuseShardsMode::Fixed(2)), 2);
        assert_eq!(choose_shard_count(10, 1, 3, FuseShardsMode::Fixed(8)), 3);
    }

    #[test]
    fn partitions_targets_deterministically_into_requested_shards() {
        let targets: Vec<TargetInfo> = (0..7)
            .map(|i| TargetInfo {
                name: format!("t{i}"),
                kind: vec!["test".into()],
                src_path: PathBuf::from(format!("/nonexistent/t{i}.rs")),
                edition: "2024".into(),
                test: true,
                required_features: vec![],
            })
            .collect();
        let shards = partition_targets_balanced(&targets, 3);
        assert_eq!(shards.len(), 3);
        let total: usize = shards.iter().map(Vec::len).sum();
        assert_eq!(total, 7);
    }
}
