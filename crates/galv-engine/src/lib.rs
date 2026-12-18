pub mod artifact_cache;
pub mod cargo_exec;
pub mod compare_bench;
pub mod linker_timer;
pub mod matrix_runner;
pub mod pipeline_runner;
pub mod stream_scheduler;
pub mod zero_link_driver;

use std::path::PathBuf;
use std::str::FromStr;

use galv_core::{
    pass_contract::{OptimizationPass, PassPlanSummary},
    run_metrics::{CompareReport, RunReport},
};
use thiserror::Error;

use self::{cargo_exec::CompiledBinary, pipeline_runner::PipelineContext};

/// Controls how `--fuse-bins` partitions a crate's fusable integration tests into binaries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FuseShardsMode {
    /// Choose shard count adaptively from `(available_cores, active_fused_crates, fusable_count)`.
    #[default]
    Auto,
    /// Pin a fixed shard count per fused crate (`>= 1`).
    Fixed(usize),
}

impl FromStr for FuseShardsMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let trimmed = s.trim();
        if trimmed.eq_ignore_ascii_case("auto") {
            return Ok(Self::Auto);
        }
        let n = trimmed.parse::<usize>().map_err(|_| {
            format!("invalid --fuse-shards value `{s}` (expected `auto` or positive integer)")
        })?;
        if n == 0 {
            return Err("invalid --fuse-shards value `0` (must be >= 1 or `auto`)".to_string());
        }
        Ok(Self::Fixed(n))
    }
}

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
    pub exclude: Vec<String>,
    pub all_workspace: bool,
    pub features: Vec<String>,
    pub all_features: bool,
    pub no_default_features: bool,
    pub release: bool,
    pub profile: Option<String>,
    pub no_run: bool,
    pub locked: bool,
    pub offline: bool,
    pub frozen: bool,
    pub target: Option<String>,
    pub test_args: Vec<String>,
    pub galv_exe: PathBuf,
    /// When true, skips unit tests (`--lib`/`--bins`) and doctests, running integration tests only.
    pub integration_only: bool,
    /// Shard count policy for `--fuse-bins` (`auto` or fixed `N`).
    pub fuse_shards: FuseShardsMode,
    /// Disables reading/writing the 1-slot warm fused binary cache (`--no-cache` / `GALV_NO_CACHE=1`).
    pub no_cache: bool,
    /// Optional soft LRU cache budget in MB for `--zero-link` dep bundles (`target/galv/dep-bundles/`).
    pub zero_link_max_cache_mb: Option<u64>,
    /// Optional cap on concurrent test-binary workers for `--stream` (`--stream-jobs <N>`).
    pub stream_jobs: Option<usize>,
}

/// Environment payload injected into `galv-link-shim` when `--zero-link` is active.
#[derive(Debug, Clone)]
pub struct ZeroLinkEnv {
    pub dep_bundles_dir: PathBuf,
    pub log_path: PathBuf,
    pub ws_crates_csv: String,
    pub exclude_crates_csv: String,
    pub max_cache_mb: u64,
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
