/// Structured lifecycle events emitted by `galv-engine` and `galv-passes` during execution.
///
/// Consumed by `galv-ui::live_region::LiveProgressView` on `stderr` so `galv-engine` stays
/// decoupled from terminal rendering and `--json` `stdout` remains 100% machine-readable.
#[derive(Debug, Clone)]
pub enum ProgressEvent {
    /// Entered a new pipeline stage (e.g. `warm`, `baseline`, `build`, `fuse-bins`, `run`, `doctests`).
    Stage { phase: &'static str, detail: String },
    /// One compiled test binary finished executing.
    BinaryFinished {
        package: String,
        target: String,
        passed: usize,
        failed: usize,
        ignored: usize,
        elapsed_ms: u64,
        completed: usize,
        total: usize,
        failure_snippet: Option<String>,
    },
    /// Completed a notable phase with a concise metric summary.
    PhaseSummary { phase: &'static str, detail: String },
}

/// Thread-safe progress sink passed through `galv-engine` pipelines.
pub trait ProgressSink: Send + Sync {
    fn on_event(&self, event: ProgressEvent);
    fn finish(&self) {}
}

/// Silent no-op progress sink used in unit tests and programmatic callers.
#[derive(Debug, Default, Clone, Copy)]
pub struct NullProgressSink;

impl ProgressSink for NullProgressSink {
    fn on_event(&self, _event: ProgressEvent) {}
}
