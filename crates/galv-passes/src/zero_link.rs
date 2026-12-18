pub mod dep_graph_audit;

use galv_core::{
    CoreError,
    pass_contract::{
        OptimizationPass, PassDescriptor, PassId, PassPlanSummary, PassTarget, RiskTier,
    },
    workspace_graph::{PackageInfo, WorkspaceGraph},
};
use galv_engine::{EngineError, EnginePass, ZeroLinkEnv, pipeline_runner::PipelineContext};

use self::dep_graph_audit::audit_zero_link_workspace;

/// Pass #2 (`--zero-link`): splits static links into a 2-tier cached shared dep-bundle
/// (`libgalv_sysroot_<hash>` for Rust sysroot `.rlib`s, `libgalv_deps_<hash>` for third-party
/// and non-selected upstream `.rlib`s via superset reuse) while keeping selected workspace crates
/// on hot args for dead-stripping and zero-rebuild edit loops.
#[derive(Debug, Default)]
pub struct ZeroLinkPass;

impl OptimizationPass for ZeroLinkPass {
    fn descriptor(&self) -> PassDescriptor {
        PassDescriptor {
            id: PassId::ZeroLink,
            summary: "Split static links into 2-tier cached .rlib dep bundles + fast hot crate links",
            targets: &[PassTarget::Build, PassTarget::Run, PassTarget::Test],
            risk: RiskTier::ZeroRisk,
            conflicts_with: &[],
        }
    }

    fn plan(&self, workspace: &WorkspaceGraph) -> Result<PassPlanSummary, CoreError> {
        let packages: Vec<PackageInfo> = workspace
            .selected_packages(&[], false)?
            .into_iter()
            .cloned()
            .collect();
        let audit = audit_zero_link_workspace(workspace, &packages, false, None, &[]);
        Ok(audit.to_plan_summary(packages.len()))
    }
}

impl EnginePass for ZeroLinkPass {
    fn prepare_build(
        &self,
        ctx: &mut PipelineContext,
    ) -> Result<Option<PassPlanSummary>, EngineError> {
        let audit = audit_zero_link_workspace(
            &ctx.graph,
            &ctx.selected_packages,
            ctx.opts.release,
            ctx.opts.profile.as_deref(),
            &ctx.config.zero_link.exclude_crates,
        );

        let summary = audit.to_plan_summary(ctx.selected_packages.len());
        if !audit.active {
            if let Some(reason) = audit.reason_disabled {
                ctx.notes.push(format!("zero-link kept static: {reason}"));
            }
            return Ok(Some(summary));
        }

        let dep_bundles_dir = ctx.effective_galv_dir().join("dep-bundles");
        let log_path = ctx.run_dir.join("zero_link.jsonl");
        let mut hot_crates: Vec<String> = ctx
            .graph
            .hot_crate_names(&ctx.selected_packages)
            .into_iter()
            .collect();
        hot_crates.sort_unstable();
        let max_cache_mb = ctx
            .opts
            .zero_link_max_cache_mb
            .unwrap_or(ctx.config.zero_link.max_cache_mb);

        ctx.zero_link_env = Some(ZeroLinkEnv {
            dep_bundles_dir,
            log_path,
            ws_crates_csv: hot_crates.join(","),
            exclude_crates_csv: ctx.config.zero_link.exclude_crates.join(","),
            max_cache_mb,
        });

        Ok(Some(summary))
    }
}
