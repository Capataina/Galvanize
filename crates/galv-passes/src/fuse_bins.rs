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
    workspace_graph::WorkspaceGraph,
};
use galv_engine::{
    EngineError, EnginePass,
    cargo_exec::{CompiledBinary, compile_standalone_tests},
    pipeline_runner::PipelineContext,
};

use self::{
    fused_rustc_driver::build_fused_package_binaries,
    test_target_audit::{IsolatedTestTarget, PackageFusePlan, audit_package_tests},
};

/// Pass #1 (`--fuse-bins`): consolidates compatible `tests/*.rs` integration test
/// targets per package into one shadow binary under `target/galv/runs/`.
#[derive(Debug, Default)]
pub struct FuseBinsPass {
    pub exclude: Vec<String>,
}

impl FuseBinsPass {
    pub fn with_exclusions(exclude: Vec<String>) -> Self {
        Self { exclude }
    }
}

impl OptimizationPass for FuseBinsPass {
    fn descriptor(&self) -> PassDescriptor {
        PassDescriptor {
            id: PassId::FuseBins,
            summary: "Consolidate compatible tests/*.rs integration tests into 1 binary per crate",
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
        Ok(summarize_plans(&plans))
    }
}

impl EnginePass for FuseBinsPass {
    fn prepare_build(
        &self,
        ctx: &mut PipelineContext,
    ) -> Result<Option<PassPlanSummary>, EngineError> {
        let exclusions = merged_exclusions(&self.exclude, &ctx.config.fuse_bins.exclude);
        let mut plans: Vec<PackageFusePlan> = ctx
            .selected_packages
            .iter()
            .map(|pkg| audit_package_tests(pkg, &exclusions))
            .collect();

        // Fail-closed on `--exact` test filters: fusing prefixes test names with `<file>::`,
        // which would cause `-- <test_name> --exact` to match zero tests.
        if ctx.opts.test_args.iter().any(|a| a == "--exact") {
            ctx.notes.push(
                "kept standalone: --exact test filter requires unmodified test names".to_string(),
            );
            for plan in &mut plans {
                for target in plan.fusable.drain(..) {
                    plan.isolated.push(IsolatedTestTarget {
                        target,
                        reason: "--exact filter".to_string(),
                    });
                }
            }
            return Ok(Some(summarize_plans(&plans)));
        }

        for plan in &plans {
            if plan.needs_fusion() {
                ctx.claim_integration_tests(
                    &plan.package.name,
                    plan.fusable.iter().map(|t| t.name.clone()),
                );
            }
        }

        Ok(Some(summarize_plans(&plans)))
    }

    fn build_stage_binaries(
        &self,
        ctx: &mut PipelineContext,
    ) -> Result<Vec<CompiledBinary>, EngineError> {
        let exclusions = merged_exclusions(&self.exclude, &ctx.config.fuse_bins.exclude);
        let bins_dir = ctx.run_dir.join("bins");
        fs::create_dir_all(&bins_dir)?;

        let mut plans: Vec<PackageFusePlan> = ctx
            .selected_packages
            .iter()
            .map(|pkg| audit_package_tests(pkg, &exclusions))
            .collect();

        let mut built_binaries = Vec::new();
        let mut plan_changed = false;

        for plan in &mut plans {
            let claimed = ctx
                .claimed_integration_tests
                .get(&plan.package.name)
                .is_some_and(|set| set.len() >= 2);
            if !claimed || !plan.needs_fusion() {
                continue;
            }

            let pkg_name = plan.package.name.clone();
            let original_fusable = plan.fusable.clone();
            let original_isolated = plan.isolated.clone();

            match build_fused_package_binaries(
                &ctx.opts,
                plan,
                &ctx.run_dir,
                &bins_dir,
                &ctx.linker_log,
                &ctx.host_triple,
                &ctx.shims,
                ctx.target_dir_override.as_deref(),
                &mut ctx.notes,
            ) {
                Ok(bins) => {
                    if plan.fusable.len() != original_fusable.len() {
                        plan_changed = true;
                    }
                    built_binaries.extend(bins);
                }
                Err(err) => {
                    // Fail-closed fallback: restore original fusable set so zero targets are
                    // ever dropped even if a retry isolated one file and then failed on attempt 2.
                    plan.fusable = original_fusable;
                    plan.isolated = original_isolated;
                    plan_changed = true;
                    ctx.notes.push(format!(
                        "{pkg_name}: fell back to standalone integration tests ({err})"
                    ));
                    let fallback_bins = compile_standalone_tests(
                        &ctx.opts,
                        &plan.package,
                        &plan.fusable,
                        &ctx.host_triple,
                        &ctx.shims,
                        &ctx.linker_log,
                        ctx.target_dir_override.as_deref(),
                    )?;
                    for target in plan.fusable.drain(..) {
                        plan.isolated.push(IsolatedTestTarget {
                            target,
                            reason: "fusion compile fallback".to_string(),
                        });
                    }
                    built_binaries.extend(fallback_bins);
                }
            }
        }

        if plan_changed {
            ctx.update_plan_summary(summarize_plans(&plans));
        }

        Ok(built_binaries)
    }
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

fn summarize_plans(plans: &[PackageFusePlan]) -> PassPlanSummary {
    let mut total_bins = 0usize;
    let mut fused_bins = 0usize;
    let mut fused_groups = 0usize;
    let mut isolated = Vec::new();

    for plan in plans {
        total_bins += plan.total_integration_tests();
        if plan.needs_fusion() {
            fused_bins += plan.fusable.len();
            fused_groups += 1;
        }
        for item in &plan.isolated {
            isolated.push(IsolatedItem {
                package: plan.package.name.clone(),
                target: item.target.name.clone(),
                reason: item.reason.clone(),
            });
        }
    }

    let headline = if fused_groups > 0 {
        let standalone_count = total_bins.saturating_sub(fused_bins);
        if standalone_count > 0 {
            format!(
                "{fused_bins}/{total_bins} integration tests → {fused_groups} binar{} · {standalone_count} kept standalone",
                if fused_groups == 1 { "y" } else { "ies" }
            )
        } else {
            format!(
                "{fused_bins}/{total_bins} integration tests → {fused_groups} binar{}",
                if fused_groups == 1 { "y" } else { "ies" }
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
