pub mod cargo_exec;
pub mod compare_bench;
pub mod linker_timer;
pub mod pipeline_runner;

use std::path::PathBuf;

use galv_core::{
    pass_contract::{OptimizationPass, PassPlanSummary},
    run_metrics::{CompareReport, RunReport},
};
use thiserror::Error;

use self::{cargo_exec::CompiledBinary, pipeline_runner::PipelineContext};

#[derive(Debug, Error)]
pub enum EngineError {
    #[error(transparent)]
    Core(#[from] galv_core::CoreError),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("JSON serialization error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("cargo invocation failed (exit {status}): {stderr}")]
    CargoFailed { status: i32, stderr: String },

    #[error("rustc invocation failed (exit {status}): {stderr}")]
    RustcFailed { status: i32, stderr: String },

    #[error("failed to capture rustc invocation for {package}::{target}: {detail}")]
    CaptureFailed {
        package: String,
        target: String,
        detail: String,
    },
}

/// Shared options controlling a `galv test` (or `--compare`) execution.
#[derive(Debug, Clone)]
pub struct EngineOptions {
    pub cwd: PathBuf,
    pub manifest_path: Option<PathBuf>,
    pub packages: Vec<String>,
    pub all_workspace: bool,
    pub features: Vec<String>,
    pub all_features: bool,
    pub no_default_features: bool,
    pub test_args: Vec<String>,
    pub galv_exe: PathBuf,
    /// When true, skips unit tests (`--lib`/`--bins`) and doctests, running integration tests only.
    pub integration_only: bool,
}

#[derive(Debug, Clone)]
pub struct RunOutcome {
    pub report: RunReport,
    pub failure_output: String,
}

#[derive(Debug, Clone)]
pub struct CompareOutcome {
    pub report: CompareReport,
    pub failure_output: String,
}

/// Executable plug-in contract implemented by every Galvanize pass in `galv-passes`.
///
/// `galv-engine`'s fixed pipeline runs every active pass through these lifecycle hooks so
/// passes compose cleanly without duplicating Cargo, linker, timing, or parity plumbing.
pub trait EnginePass: OptimizationPass {
    /// Stage 1: Inspect workspace targets, claim any targets this pass will build itself,
    /// and optionally attach a `PassPlanSummary`.
    fn prepare_build(
        &self,
        _ctx: &mut PipelineContext,
    ) -> Result<Option<PassPlanSummary>, EngineError> {
        Ok(None)
    }

    /// Stage 2: Build custom binaries for any targets claimed during `prepare_build`
    /// (e.g. `--fuse-bins` compiling 1 consolidated binary, or `--zero-link` emitting stubs).
    fn build_stage_binaries(
        &self,
        _ctx: &mut PipelineContext,
    ) -> Result<Vec<CompiledBinary>, EngineError> {
        Ok(Vec::new())
    }

    /// Stage 3: Transform or filter compiled binaries prior to execution
    /// (future hook for `--stream`, `--memoize`, `--mmu-rollback`, `--warp-time`).
    fn transform_execution(
        &self,
        _ctx: &mut PipelineContext,
        _binaries: &mut Vec<CompiledBinary>,
    ) -> Result<(), EngineError> {
        Ok(())
    }
}
