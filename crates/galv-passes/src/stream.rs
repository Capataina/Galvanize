use galv_core::{
    CoreError,
    pass_contract::{
        OptimizationPass, PassDescriptor, PassId, PassPlanSummary, PassTarget, RiskTier,
    },
    workspace_graph::WorkspaceGraph,
};
use galv_engine::{
    EngineError, EnginePass,
    pipeline_runner::PipelineContext,
    stream_scheduler::{CoreBudget, StreamPlan},
};

/// Pass #3 (`--stream`): eliminates the compile-to-run barrier and serial execution tail by
/// streaming test binaries into a two-gear `CoreBudget` worker pool the millisecond Cargo or
/// `--fuse-bins` finishes linking each executable, overlapping `cargo test --doc` once Cargo
/// releases `.cargo-lock`, and ordering queued binaries via fail-fast + LPT history.
#[derive(Debug, Default)]
pub struct StreamPass;

fn available_cores() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2)
}

impl OptimizationPass for StreamPass {
    fn descriptor(&self) -> PassDescriptor {
        PassDescriptor {
            id: PassId::Stream,
            summary: "Overlap compilation and test execution with two-gear DAG streaming",
            targets: &[PassTarget::Test],
            risk: RiskTier::SemanticIdentical,
            conflicts_with: &[],
        }
    }

    fn plan(&self, workspace: &WorkspaceGraph) -> Result<PassPlanSummary, CoreError> {
        let packages = workspace.selected_packages(&[], false)?;
        let budget = CoreBudget::compute(available_cores(), None, &[]);
        Ok(PassPlanSummary {
            pass: PassId::Stream,
            headline: format!(
                "enabled ({} compile / {} exec workers · {} crate(s))",
                budget.compile_workers,
                budget.exec_workers,
                packages.len()
            ),
            items_transformed: packages.len(),
            items_total: packages.len(),
            isolated: Vec::new(),
        })
    }
}

impl EnginePass for StreamPass {
    fn prepare_build(
        &self,
        ctx: &mut PipelineContext,
    ) -> Result<Option<PassPlanSummary>, EngineError> {
        let total = ctx.selected_packages.len();
        if ctx.opts.no_run {
            return Ok(Some(PassPlanSummary {
                pass: PassId::Stream,
                headline: "skipped (--no-run)".to_string(),
                items_transformed: 0,
                items_total: total,
                isolated: Vec::new(),
            }));
        }

        let max_jobs = ctx.opts.stream_jobs.or(ctx.config.stream.max_jobs);
        let budget = CoreBudget::compute(available_cores(), max_jobs, &ctx.opts.test_args);
        let use_history = !ctx.opts.no_cache && ctx.config.stream.history;
        let history_path = ctx.effective_galv_dir().join("stream-history.json");

        ctx.stream_plan = Some(StreamPlan {
            budget,
            history_path,
            use_history,
        });

        let headline = if budget.strict_serial {
            "enabled (strict serial via --test-threads=1)".to_string()
        } else {
            let hist = if use_history {
                "history on"
            } else {
                "history off"
            };
            format!(
                "enabled ({} compile / {} exec workers · {hist})",
                budget.compile_workers, budget.exec_workers
            )
        };

        Ok(Some(PassPlanSummary {
            pass: PassId::Stream,
            headline,
            items_transformed: total,
            items_total: total,
            isolated: Vec::new(),
        }))
    }
}
