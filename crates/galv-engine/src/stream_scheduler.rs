use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use galv_core::{
    progress_events::{ProgressEvent, ProgressSink},
    run_metrics::StreamSummary,
    workspace_graph::PackageInfo,
};
use serde::{Deserialize, Serialize};

use crate::{
    EngineError, EngineOptions,
    cargo_exec::{
        BinaryExecOutcome, CompiledBinary, run_single_binary, target_features_satisfied,
        test_args_request_single_thread, test_args_specify_test_threads,
    },
    zero_link_driver::AdvisoryLock,
};

const MAX_HISTORY_ENTRIES: usize = 2048;

/// Adaptive two-gear concurrency budget for `--stream`:
/// - While Stage 2/2c compilation is active, caps test workers to `compile_workers` (`1..=2`)
///   so `rustc` and `ld64`/`lld` are never starved on 2–4 core CI runners.
/// - Once compilation finishes, shifts up to `exec_workers` (`2..=6` unless user-capped or
///   strictly serial under `--test-threads=1`) and dynamically widens `--test-threads` as the
///   remaining concurrent binary count drops so a lone heavy tail binary uses all logical cores.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CoreBudget {
    pub cores: usize,
    pub compile_workers: usize,
    pub compile_test_threads: usize,
    pub exec_workers: usize,
    pub exec_test_threads: usize,
    pub user_pinned_threads: bool,
    pub strict_serial: bool,
}

impl CoreBudget {
    pub fn compute(cores: usize, user_max_jobs: Option<usize>, test_args: &[String]) -> Self {
        let cores = cores.max(1);
        let strict_serial = test_args_request_single_thread(test_args);
        let user_pinned_threads = test_args_specify_test_threads(test_args);

        if strict_serial {
            return Self {
                cores,
                compile_workers: 1,
                compile_test_threads: 1,
                exec_workers: 1,
                exec_test_threads: 1,
                user_pinned_threads: true,
                strict_serial: true,
            };
        }

        let default_exec = (cores / 2).clamp(2, 6);
        let exec_workers = match user_max_jobs {
            Some(n) => n.max(1),
            None => default_exec,
        };
        let compile_workers = (cores / 4).clamp(1, 2).min(exec_workers);
        let compile_test_threads = (cores / 4).clamp(1, 4);
        let exec_test_threads = (cores / exec_workers).clamp(1, 4);

        Self {
            cores,
            compile_workers,
            compile_test_threads,
            exec_workers,
            exec_test_threads,
            user_pinned_threads,
            strict_serial: false,
        }
    }

    pub fn harness_args_for_gear(&self, compile_active: bool) -> Vec<String> {
        let pending = if compile_active {
            self.compile_workers
        } else {
            self.exec_workers
        };
        self.allocate_threads(compile_active, 0, 0, pending)
            .map(Self::harness_args_for_threads)
            .unwrap_or_default()
    }

    /// Total logical-core test-thread ceiling for the active gear:
    /// - Compile Gear (`compile_active == true`): half the host's cores (leaving half for `rustc`).
    /// - Exec Gear (`compile_active == false`): all logical cores on the host.
    pub fn thread_ceiling(&self, compile_active: bool) -> usize {
        if compile_active {
            (self.cores / 2).max(1)
        } else {
            self.cores.max(1)
        }
    }

    /// Allocates `--test-threads=<N>` for one new binary dispatch given currently reserved
    /// `active_threads` and `pending_bins` (including the binary being dispatched).
    /// Returns `None` when the gear ceiling is already saturated by active worker(s) so the
    /// caller waits until a reservation is released or Compile Gear transitions to Exec Gear.
    pub fn allocate_threads(
        &self,
        compile_active: bool,
        active_workers: usize,
        active_threads: usize,
        pending_bins: usize,
    ) -> Option<usize> {
        if self.user_pinned_threads {
            return Some(0);
        }
        let ceiling = self.thread_ceiling(compile_active);
        let remaining = ceiling.saturating_sub(active_threads);
        if active_workers > 0 && remaining == 0 {
            return None;
        }
        let allowed_workers = if compile_active {
            self.compile_workers.max(1)
        } else {
            self.exec_workers.max(1)
        };
        let free_worker_slots = allowed_workers.saturating_sub(active_workers).max(1);
        let slots = pending_bins.clamp(1, free_worker_slots);
        let effective_budget = remaining.max(1);
        let threads = if compile_active {
            let cap = 6.min(ceiling);
            (effective_budget / slots).clamp(1, cap)
        } else {
            (effective_budget / slots).clamp(1, self.cores.max(1))
        };
        Some(threads)
    }

    pub fn harness_args_for_threads(threads: usize) -> Vec<String> {
        if threads == 0 {
            Vec::new()
        } else {
            vec![format!("--test-threads={threads}")]
        }
    }
}

/// Active `--stream` plan configured by `StreamPass::prepare_build`.
#[derive(Debug, Clone)]
pub struct StreamPlan {
    pub budget: CoreBudget,
    pub history_path: PathBuf,
    pub use_history: bool,
}

/// Historical execution record for one test binary (`<package>::<target>`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamHistoryEntry {
    pub last_duration_ms: u64,
    pub last_failed: bool,
    pub updated_unix_secs: u64,
}

/// Persistent `target/galv/stream-history.json` backing fail-fast + LPT critical-path ordering.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct StreamHistory {
    #[serde(default)]
    pub entries: BTreeMap<String, StreamHistoryEntry>,
}

impl StreamHistory {
    pub fn load(path: &Path) -> Self {
        let Ok(raw) = fs::read_to_string(path) else {
            return Self::default();
        };
        serde_json::from_str(&raw).unwrap_or_default()
    }

    pub fn key_for(bin: &CompiledBinary) -> String {
        format!(
            "{}::{}::{}",
            bin.package_name, bin.target_kind, bin.target_name
        )
    }

    pub fn record(&mut self, key: String, duration_ms: u64, failed: bool) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        self.entries.insert(
            key,
            StreamHistoryEntry {
                last_duration_ms: duration_ms,
                last_failed: failed,
                updated_unix_secs: now,
            },
        );
        self.prune_if_needed();
    }

    fn prune_if_needed(&mut self) {
        if self.entries.len() <= MAX_HISTORY_ENTRIES {
            return;
        }
        let mut by_age: Vec<(u64, String)> = self
            .entries
            .iter()
            .map(|(k, v)| (v.updated_unix_secs, k.clone()))
            .collect();
        by_age.sort_unstable();
        let excess = self.entries.len().saturating_sub(MAX_HISTORY_ENTRIES);
        for (_, key) in by_age.into_iter().take(excess) {
            self.entries.remove(&key);
        }
    }

    /// Locks, reloads the latest on-disk `stream-history.json`, merges `updates`, and writes
    /// atomically so concurrent `galv test --stream` runs on different packages never drop updates.
    pub fn merge_and_save_locked(path: &Path, updates: &[(String, u64, bool)]) {
        if updates.is_empty() {
            return;
        }
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let lock_path = path.with_extension("lock");
        let _lock = AdvisoryLock::acquire(&lock_path).ok();
        let mut latest = Self::load(path);
        for (key, duration_ms, failed) in updates {
            latest.record(key.clone(), *duration_ms, *failed);
        }
        latest.save_atomic(path);
    }

    pub fn save_atomic(&self, path: &Path) {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(bytes) = serde_json::to_vec(self) {
            let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
            if fs::write(&tmp, bytes).is_ok() {
                let _ = fs::rename(&tmp, path);
            }
        }
    }
}

/// Holds integration tests of a package until all expected non-test `[[bin]]` targets of that
/// package have emitted `CARGO_BIN_EXE_<name>` so tests never race binary artifact emission.
#[derive(Debug, Default)]
pub struct BinEnvGate {
    expected_bins: HashMap<String, HashSet<String>>,
    ready_bins: HashMap<String, HashSet<String>>,
    ready_env: HashMap<String, BTreeMap<String, String>>,
    held_tests: HashMap<String, Vec<CompiledBinary>>,
}

impl BinEnvGate {
    pub fn from_packages(packages: &[&PackageInfo], opts: &EngineOptions) -> Self {
        let mut expected_bins: HashMap<String, HashSet<String>> = HashMap::new();
        for pkg in packages {
            let mut names = HashSet::new();
            for target in &pkg.targets {
                if target.kind.iter().any(|k| k == "bin")
                    && target_features_satisfied(pkg, target, opts)
                {
                    names.insert(target.name.clone());
                }
            }
            if !names.is_empty() {
                expected_bins.insert(pkg.id.clone(), names);
            }
        }
        Self {
            expected_bins,
            ready_bins: HashMap::new(),
            ready_env: HashMap::new(),
            held_tests: HashMap::new(),
        }
    }

    fn is_pkg_ready(&self, pkg_id: &str) -> bool {
        match self.expected_bins.get(pkg_id) {
            None => true,
            Some(expected) => self
                .ready_bins
                .get(pkg_id)
                .is_some_and(|ready| expected.is_subset(ready)),
        }
    }

    /// Registers one compiled non-test `[[bin]]` executable and releases any held tests for
    /// `pkg_id` once all expected `[[bin]]`s of that package are ready.
    pub fn register_bin_exe(
        &mut self,
        pkg_id: &str,
        bin_name: &str,
        executable: String,
    ) -> Vec<CompiledBinary> {
        self.ready_env
            .entry(pkg_id.to_string())
            .or_default()
            .insert(format!("CARGO_BIN_EXE_{bin_name}"), executable);
        self.ready_bins
            .entry(pkg_id.to_string())
            .or_default()
            .insert(bin_name.to_string());

        if self.is_pkg_ready(pkg_id) {
            self.release_held_for(pkg_id)
        } else {
            Vec::new()
        }
    }

    /// Accepts one compiled test binary. Returns `Some(bin)` with `CARGO_BIN_EXE_*` attached
    /// immediately if ready, or holds it until the package's expected `[[bin]]`s arrive.
    pub fn submit_test(&mut self, pkg_id: &str, mut bin: CompiledBinary) -> Option<CompiledBinary> {
        if !bin.is_integration_test || self.is_pkg_ready(pkg_id) {
            if let Some(env_map) = self.ready_env.get(pkg_id) {
                bin.extra_env.extend(env_map.clone());
            }
            Some(bin)
        } else {
            self.held_tests
                .entry(pkg_id.to_string())
                .or_default()
                .push(bin);
            None
        }
    }

    /// Flushes any remaining held tests at Stage 2 Cargo EOF (e.g. if a feature-gated bin was
    /// skipped by Cargo) so zero test binaries can ever be stranded.
    pub fn flush_all(&mut self) -> Vec<CompiledBinary> {
        let pkg_ids: Vec<String> = self.held_tests.keys().cloned().collect();
        let mut released = Vec::new();
        for pkg_id in pkg_ids {
            released.extend(self.release_held_for(&pkg_id));
        }
        released
    }

    fn release_held_for(&mut self, pkg_id: &str) -> Vec<CompiledBinary> {
        let Some(mut held) = self.held_tests.remove(pkg_id) else {
            return Vec::new();
        };
        if let Some(env_map) = self.ready_env.get(pkg_id) {
            for bin in &mut held {
                bin.extra_env.extend(env_map.clone());
            }
        }
        held
    }
}

/// Priority ordering key: `(was_last_failed, est_ms, cold_tier, Reverse(arrival_seq))`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct PriorityKey {
    pub was_last_failed: bool,
    pub est_ms: u64,
    pub cold_tier: u8,
    pub seq: Reverse<usize>,
}

impl PriorityKey {
    pub fn for_binary(
        bin: &CompiledBinary,
        history: Option<&StreamHistoryEntry>,
        arrival_seq: usize,
    ) -> Self {
        let cold_tier = if !bin.fused_targets.is_empty() {
            2
        } else if !bin.is_integration_test {
            1
        } else {
            0
        };
        match history {
            Some(h) => Self {
                was_last_failed: h.last_failed,
                est_ms: h.last_duration_ms,
                cold_tier,
                seq: Reverse(arrival_seq),
            },
            None => Self {
                was_last_failed: false,
                est_ms: 0,
                cold_tier,
                seq: Reverse(arrival_seq),
            },
        }
    }
}

struct QueuedBinary {
    priority: PriorityKey,
    bin: CompiledBinary,
}

impl PartialEq for QueuedBinary {
    fn eq(&self, other: &Self) -> bool {
        self.priority == other.priority
    }
}

impl Eq for QueuedBinary {}

impl PartialOrd for QueuedBinary {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for QueuedBinary {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.priority.cmp(&other.priority)
    }
}

/// One completed streamed binary outcome paired with its source binary and wall duration.
pub struct StreamedResult {
    pub binary: CompiledBinary,
    pub outcome: BinaryExecOutcome,
    pub duration_ms: u64,
}

struct QueueState {
    heap: BinaryHeap<QueuedBinary>,
    seen_keys: HashSet<(String, String, PathBuf)>,
    compile_active: bool,
    closed: bool,
    cancelled: bool,
    active_workers: usize,
    active_threads: usize,
    peak_workers: usize,
    arrival_seq: usize,
    total_pushed: usize,
    completed_count: usize,
    overlapped_binaries: usize,
    history_prioritized: usize,
    first_test_start_ms: Option<u64>,
    first_failure_ms: Option<u64>,
    build_end_ms: Option<u64>,
    exec_intervals: Vec<(u64, u64)>,
    results: Vec<StreamedResult>,
    first_error: Option<EngineError>,
}

struct SharedScheduler {
    state: Mutex<QueueState>,
    cvar: Condvar,
    budget: CoreBudget,
    history: StreamHistory,
    use_history: bool,
    wall_start: Instant,
    test_args: Vec<String>,
    target_tmpdir: PathBuf,
    runner: Option<Vec<String>>,
    show_passing_output: bool,
    progress: Arc<dyn ProgressSink>,
    cancelled_fast: AtomicBool,
}

/// Live DAG-pipelined test scheduler executing test binaries as soon as Cargo or `--fuse-bins`
/// finishes linking each binary, using a two-gear `CoreBudget` worker pool.
pub struct StreamScheduler {
    shared: Arc<SharedScheduler>,
    workers: Vec<JoinHandle<()>>,
}

impl StreamScheduler {
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        plan: &StreamPlan,
        wall_start: Instant,
        test_args: Vec<String>,
        target_tmpdir: PathBuf,
        runner: Option<Vec<String>>,
        progress: Arc<dyn ProgressSink>,
    ) -> Self {
        let _ = fs::create_dir_all(&target_tmpdir);
        let history = if plan.use_history {
            StreamHistory::load(&plan.history_path)
        } else {
            StreamHistory::default()
        };
        let show_passing_output = test_args
            .iter()
            .any(|a| a == "--nocapture" || a == "--show-output");

        let shared = Arc::new(SharedScheduler {
            state: Mutex::new(QueueState {
                heap: BinaryHeap::new(),
                seen_keys: HashSet::new(),
                compile_active: true,
                closed: false,
                cancelled: false,
                active_workers: 0,
                active_threads: 0,
                peak_workers: 0,
                arrival_seq: 0,
                total_pushed: 0,
                completed_count: 0,
                overlapped_binaries: 0,
                history_prioritized: 0,
                first_test_start_ms: None,
                first_failure_ms: None,
                build_end_ms: None,
                exec_intervals: Vec::new(),
                results: Vec::new(),
                first_error: None,
            }),
            cvar: Condvar::new(),
            budget: plan.budget,
            history,
            use_history: plan.use_history,
            wall_start,
            test_args,
            target_tmpdir,
            runner,
            show_passing_output,
            progress,
            cancelled_fast: AtomicBool::new(false),
        });

        let pool_size = plan.budget.exec_workers.max(1);
        let mut workers = Vec::with_capacity(pool_size);
        for _ in 0..pool_size {
            let s = Arc::clone(&shared);
            workers.push(thread::spawn(move || worker_loop(s)));
        }

        Self { shared, workers }
    }

    /// Returns a lightweight thread-safe submitter handle so Stage 2c passes (`--fuse-bins`)
    /// can stream finished binaries from parallel compiler threads the instant each links.
    pub fn handle(&self) -> StreamSubmitHandle {
        StreamSubmitHandle {
            shared: Arc::clone(&self.shared),
        }
    }

    /// Pushes one ready binary into the priority queue and wakes an eligible worker immediately.
    pub fn push(&self, bin: CompiledBinary) {
        self.handle().push(bin);
    }

    /// Atomically pushes a batch of simultaneously released binaries (e.g. from `BinEnvGate` or
    /// the initial `fresh: true` warm burst) under a single mutex lock before waking workers so
    /// the highest-priority binary pops first.
    pub fn push_batch(&self, bins: Vec<CompiledBinary>) {
        self.handle().push_batch(bins);
    }

    /// Signals that all compilation (Stage 2 + Stage 2c) is finished, shifting the worker pool
    /// from Compile Gear up to full Exec Gear immediately.
    pub fn mark_compile_finished(&self) {
        let mut guard = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.compile_active {
            guard.compile_active = false;
            guard.build_end_ms = Some(self.shared.wall_start.elapsed().as_millis() as u64);
            self.shared.cvar.notify_all();
        }
    }

    /// Cancels all queued work immediately (e.g. on Stage 2 Cargo compile failure) and joins
    /// any currently running worker threads cleanly so zero orphan child processes leak.
    pub fn cancel_and_join(mut self) {
        self.shared.cancelled_fast.store(true, Ordering::Relaxed);
        {
            let mut guard = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.cancelled = true;
            guard.closed = true;
            guard.heap.clear();
            self.shared.cvar.notify_all();
        }
        for h in self.workers.drain(..) {
            let _ = h.join();
        }
    }

    /// Closes the submission queue, waits for every queued binary to finish executing, and returns
    /// `(results, StreamSummary)`. History persistence runs strictly after Layer-2 verification so
    /// authoritative post-verification outcomes are recorded under lock.
    pub fn finish(
        mut self,
        doctests_overlapped: bool,
    ) -> Result<(Vec<StreamedResult>, StreamSummary), EngineError> {
        {
            let mut guard = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.compile_active {
                guard.compile_active = false;
                guard.build_end_ms = Some(self.shared.wall_start.elapsed().as_millis() as u64);
            }
            guard.closed = true;
            self.shared.cvar.notify_all();
        }

        for h in self.workers.drain(..) {
            let _ = h.join();
        }

        let mut guard = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(err) = guard.first_error.take() {
            return Err(err);
        }

        let build_end_ms = guard.build_end_ms.unwrap_or(0);
        let exec_active_ms = merge_interval_duration(&guard.exec_intervals, None);
        let overlap_ms = merge_interval_duration(&guard.exec_intervals, Some(build_end_ms));

        let summary = StreamSummary {
            binaries_streamed: guard.total_pushed,
            overlapped_binaries: guard.overlapped_binaries,
            overlap_ms,
            exec_active_ms,
            first_test_start_ms: guard.first_test_start_ms,
            first_failure_ms: guard.first_failure_ms,
            peak_workers: guard.peak_workers,
            doctests_overlapped,
            history_prioritized: guard.history_prioritized,
        };

        let results = std::mem::take(&mut guard.results);
        drop(guard);

        Ok((results, summary))
    }
}

/// Cloneable thread-safe handle allowing Stage 2c passes to stream finished binaries live.
#[derive(Clone)]
pub struct StreamSubmitHandle {
    shared: Arc<SharedScheduler>,
}

impl StreamSubmitHandle {
    pub fn push(&self, bin: CompiledBinary) {
        if self.shared.cancelled_fast.load(Ordering::Relaxed) {
            return;
        }
        let mut guard = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.cancelled || guard.closed {
            return;
        }
        let dedup_key = (
            bin.package_name.clone(),
            bin.target_name.clone(),
            bin.executable.clone(),
        );
        if !guard.seen_keys.insert(dedup_key) {
            return;
        }
        let seq = guard.arrival_seq;
        guard.arrival_seq += 1;
        guard.total_pushed += 1;

        let hist_entry = if self.shared.use_history {
            self.shared
                .history
                .entries
                .get(&StreamHistory::key_for(&bin))
        } else {
            None
        };
        if hist_entry.is_some() {
            guard.history_prioritized += 1;
        }
        let priority = PriorityKey::for_binary(&bin, hist_entry, seq);
        guard.heap.push(QueuedBinary { priority, bin });
        self.shared.cvar.notify_one();
    }

    pub fn push_batch(&self, bins: Vec<CompiledBinary>) {
        if bins.is_empty() || self.shared.cancelled_fast.load(Ordering::Relaxed) {
            return;
        }
        let mut guard = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.cancelled || guard.closed {
            return;
        }
        let mut pushed_any = false;
        for bin in bins {
            let dedup_key = (
                bin.package_name.clone(),
                bin.target_name.clone(),
                bin.executable.clone(),
            );
            if !guard.seen_keys.insert(dedup_key) {
                continue;
            }
            let seq = guard.arrival_seq;
            guard.arrival_seq += 1;
            guard.total_pushed += 1;
            let hist_entry = if self.shared.use_history {
                self.shared
                    .history
                    .entries
                    .get(&StreamHistory::key_for(&bin))
            } else {
                None
            };
            if hist_entry.is_some() {
                guard.history_prioritized += 1;
            }
            let priority = PriorityKey::for_binary(&bin, hist_entry, seq);
            guard.heap.push(QueuedBinary { priority, bin });
            pushed_any = true;
        }
        if pushed_any {
            self.shared.cvar.notify_all();
        }
    }
}

fn worker_loop(shared: Arc<SharedScheduler>) {
    loop {
        let (bin, reserved_threads) = {
            let mut guard = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if guard.cancelled {
                    return;
                }
                let allowed_workers = if guard.compile_active {
                    shared.budget.compile_workers
                } else {
                    shared.budget.exec_workers
                };
                if guard.active_workers < allowed_workers
                    && !guard.heap.is_empty()
                    && let Some(threads) = shared.budget.allocate_threads(
                        guard.compile_active,
                        guard.active_workers,
                        guard.active_threads,
                        guard.heap.len(),
                    )
                    && let Some(item) = guard.heap.pop()
                {
                    guard.active_workers += 1;
                    guard.active_threads += threads;
                    if guard.active_workers > guard.peak_workers {
                        guard.peak_workers = guard.active_workers;
                    }
                    if guard.compile_active {
                        guard.overlapped_binaries += 1;
                    }
                    let now_ms = shared.wall_start.elapsed().as_millis() as u64;
                    if guard.first_test_start_ms.is_none() {
                        guard.first_test_start_ms = Some(now_ms);
                    }
                    break (item.bin, threads);
                }
                if guard.closed && guard.heap.is_empty() {
                    return;
                }
                guard = shared.cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
            }
        };

        let start_ms = shared.wall_start.elapsed().as_millis() as u64;
        let extra_harness_args = CoreBudget::harness_args_for_threads(reserved_threads);
        let run_res = run_single_binary(
            &bin,
            &shared.test_args,
            &extra_harness_args,
            &shared.target_tmpdir,
            shared.runner.as_deref(),
            shared.show_passing_output,
        );
        let end_ms = shared.wall_start.elapsed().as_millis() as u64;

        let mut guard = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.active_workers = guard.active_workers.saturating_sub(1);
        guard.active_threads = guard.active_threads.saturating_sub(reserved_threads);
        guard.exec_intervals.push((start_ms, end_ms.max(start_ms)));

        match run_res {
            Ok((outcome, elapsed_ms, failure_snippet)) => {
                guard.completed_count += 1;
                if outcome.exit_code != 0 && guard.first_failure_ms.is_none() {
                    guard.first_failure_ms = Some(end_ms);
                }
                let completed = guard.completed_count;
                let total = guard.total_pushed.max(completed);
                let passed = outcome.counts.passed;
                let failed = outcome.counts.failed;
                let ignored = outcome.counts.ignored;
                let pkg = bin.package_name.clone();
                let target = bin.target_name.clone();
                guard.results.push(StreamedResult {
                    binary: bin,
                    outcome,
                    duration_ms: elapsed_ms,
                });
                shared.cvar.notify_all();
                drop(guard);

                shared.progress.on_event(ProgressEvent::BinaryFinished {
                    package: pkg,
                    target,
                    passed,
                    failed,
                    ignored,
                    elapsed_ms,
                    completed,
                    total,
                    failure_snippet,
                });
            }
            Err(err) => {
                if guard.first_error.is_none() {
                    guard.first_error = Some(err);
                }
                shared.cvar.notify_all();
            }
        }
    }
}

/// Computes merged duration (ms) of `intervals`, optionally clipped to `[0, clip_end_ms]`.
pub fn merge_interval_duration(intervals: &[(u64, u64)], clip_end_ms: Option<u64>) -> u64 {
    let mut clipped: Vec<(u64, u64)> = intervals
        .iter()
        .filter_map(|&(s, e)| {
            let end = match clip_end_ms {
                Some(cap) => e.min(cap),
                None => e,
            };
            if end > s { Some((s, end)) } else { None }
        })
        .collect();
    if clipped.is_empty() {
        return 0;
    }
    clipped.sort_unstable_by_key(|&(s, _)| s);
    let mut total = 0u64;
    let (mut cur_s, mut cur_e) = clipped[0];
    for (s, e) in clipped.into_iter().skip(1) {
        if s <= cur_e {
            cur_e = cur_e.max(e);
        } else {
            total += cur_e - cur_s;
            cur_s = s;
            cur_e = e;
        }
    }
    total + (cur_e - cur_s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use galv_core::workspace_graph::TargetInfo;

    fn dummy_bin(pkg: &str, target: &str, is_integration: bool, fused: bool) -> CompiledBinary {
        CompiledBinary {
            package_name: pkg.into(),
            target_name: target.into(),
            target_kind: if is_integration { "test" } else { "lib" }.into(),
            executable: PathBuf::from(format!("/tmp/{pkg}-{target}")),
            manifest_dir: PathBuf::from("/tmp"),
            extra_env: BTreeMap::new(),
            is_harness: true,
            is_integration_test: is_integration,
            fused_mod_map: HashMap::new(),
            fused_targets: if fused {
                vec![TargetInfo {
                    name: target.into(),
                    kind: vec!["test".into()],
                    src_path: PathBuf::from("tests/a.rs"),
                    edition: "2024".into(),
                    test: true,
                    required_features: vec![],
                }]
            } else {
                Vec::new()
            },
        }
    }

    #[test]
    fn core_budget_scales_across_hosts_and_respects_test_threads() {
        let ci2 = CoreBudget::compute(2, None, &[]);
        assert_eq!(ci2.compile_workers, 1);
        assert_eq!(ci2.exec_workers, 2);
        assert!(!ci2.strict_serial);

        let ci4 = CoreBudget::compute(4, None, &[]);
        assert_eq!(ci4.compile_workers, 1);
        assert_eq!(ci4.exec_workers, 2);

        let m5 = CoreBudget::compute(10, None, &[]);
        assert_eq!(m5.compile_workers, 2);
        assert_eq!(m5.exec_workers, 5);
        assert_eq!(m5.harness_args_for_gear(true), vec!["--test-threads=2"]);
        assert_eq!(m5.harness_args_for_gear(false), vec!["--test-threads=2"]);
        // Exec Gear tail expansion: lone straggler gets all logical cores instead of starving on 2.
        assert_eq!(m5.allocate_threads(false, 0, 0, 1), Some(10));
        assert_eq!(m5.allocate_threads(false, 0, 0, 2), Some(5));
        assert_eq!(m5.allocate_threads(false, 0, 0, 3), Some(3));
        assert_eq!(m5.allocate_threads(false, 0, 0, 8), Some(2));

        // Compile Gear reserves half the machine and tracks active_threads so a lone binary
        // gets 5 threads while a second arriving binary waits instead of oversubscribing to 7.
        assert_eq!(m5.allocate_threads(true, 0, 0, 1), Some(5));
        assert_eq!(m5.allocate_threads(true, 1, 5, 1), None);

        // Two simultaneous Compile-Gear binaries split the 5-thread ceiling (2 + 3 = 5).
        assert_eq!(m5.allocate_threads(true, 0, 0, 2), Some(2));
        assert_eq!(m5.allocate_threads(true, 1, 2, 1), Some(3));

        // Carrying a 5-thread Compile-Gear reservation across the Exec Gear transition keeps the
        // host within 10 total threads (5 + 1 + 1 + 1 + 2 = 10, never oversubscribing to 13).
        let mut active_threads = 5;
        for (active_workers, pending) in (1..).zip((1..=4).rev()) {
            let t = m5
                .allocate_threads(false, active_workers, active_threads, pending)
                .expect("remaining exec budget must admit waiting binary");
            active_threads += t;
        }
        assert_eq!(active_threads, 10);

        assert_eq!(ci4.allocate_threads(true, 0, 0, 1), Some(2));
        assert_eq!(ci4.allocate_threads(false, 0, 0, 1), Some(4));

        let serial = CoreBudget::compute(16, Some(8), &["--test-threads=1".into()]);
        assert!(serial.strict_serial);
        assert_eq!(serial.compile_workers, 1);
        assert_eq!(serial.exec_workers, 1);
        assert!(serial.harness_args_for_gear(false).is_empty());

        let pinned = CoreBudget::compute(16, None, &["--test-threads".into(), "4".into()]);
        assert!(!pinned.strict_serial);
        assert!(pinned.user_pinned_threads);
        assert!(pinned.harness_args_for_gear(false).is_empty());
    }

    #[test]
    fn bin_env_gate_holds_tests_until_all_bins_arrive_and_flushes_on_eof() {
        let pkg = PackageInfo {
            id: "pkg-a 0.1.0".into(),
            name: "pkg-a".into(),
            version: "0.1.0".into(),
            manifest_path: PathBuf::from("/tmp/Cargo.toml"),
            edition: "2024".into(),
            targets: vec![
                TargetInfo {
                    name: "cli_one".into(),
                    kind: vec!["bin".into()],
                    src_path: PathBuf::from("/tmp/src/main.rs"),
                    edition: "2024".into(),
                    test: true,
                    required_features: vec![],
                },
                TargetInfo {
                    name: "cli_two".into(),
                    kind: vec!["bin".into()],
                    src_path: PathBuf::from("/tmp/src/bin/two.rs"),
                    edition: "2024".into(),
                    test: true,
                    required_features: vec![],
                },
            ],
            features: BTreeMap::new(),
            dependencies: Vec::new(),
        };
        let opts = EngineOptions {
            cwd: PathBuf::from("/tmp"),
            manifest_path: None,
            packages: vec![],
            exclude: vec![],
            all_workspace: false,
            features: vec![],
            all_features: false,
            no_default_features: false,
            release: false,
            profile: None,
            no_run: false,
            locked: false,
            offline: false,
            frozen: false,
            target: None,
            test_args: vec![],
            galv_exe: PathBuf::from("galv"),
            integration_only: false,
            fuse_shards: Default::default(),
            no_cache: false,
            zero_link_max_cache_mb: None,
            stream_jobs: None,
        };
        let mut gate = BinEnvGate::from_packages(&[&pkg], &opts);

        // Unit test (--lib) releases immediately without waiting for [[bin]]s.
        let lib_test = dummy_bin("pkg-a", "pkg_a", false, false);
        assert!(gate.submit_test(&pkg.id, lib_test).is_some());

        // Integration test arrives BEFORE bins -> held.
        let integ = dummy_bin("pkg-a", "it_cli", true, false);
        assert!(gate.submit_test(&pkg.id, integ).is_none());

        // First bin arrives -> still waiting on cli_two.
        let rel1 = gate.register_bin_exe(&pkg.id, "cli_one", "/target/cli_one".into());
        assert!(rel1.is_empty());

        // Second bin arrives -> integration test releases with BOTH CARGO_BIN_EXE_* env vars!
        let rel2 = gate.register_bin_exe(&pkg.id, "cli_two", "/target/cli_two".into());
        assert_eq!(rel2.len(), 1);
        assert_eq!(
            rel2[0]
                .extra_env
                .get("CARGO_BIN_EXE_cli_one")
                .map(String::as_str),
            Some("/target/cli_one")
        );
        assert_eq!(
            rel2[0]
                .extra_env
                .get("CARGO_BIN_EXE_cli_two")
                .map(String::as_str),
            Some("/target/cli_two")
        );
    }

    #[test]
    fn priority_orders_prev_failed_then_lpt_then_cold_tier() {
        let failed = PriorityKey::for_binary(
            &dummy_bin("p", "a", true, false),
            Some(&StreamHistoryEntry {
                last_duration_ms: 50,
                last_failed: true,
                updated_unix_secs: 1,
            }),
            5,
        );
        let slow = PriorityKey::for_binary(
            &dummy_bin("p", "b", true, false),
            Some(&StreamHistoryEntry {
                last_duration_ms: 8_000,
                last_failed: false,
                updated_unix_secs: 1,
            }),
            1,
        );
        let fast = PriorityKey::for_binary(
            &dummy_bin("p", "c", true, false),
            Some(&StreamHistoryEntry {
                last_duration_ms: 200,
                last_failed: false,
                updated_unix_secs: 1,
            }),
            0,
        );
        let cold_fused = PriorityKey::for_binary(&dummy_bin("p", "d", true, true), None, 2);
        let cold_lib = PriorityKey::for_binary(&dummy_bin("p", "e", false, false), None, 3);
        let cold_it = PriorityKey::for_binary(&dummy_bin("p", "f", true, false), None, 4);

        assert!(failed > slow);
        assert!(slow > fast);
        assert!(cold_fused > cold_lib);
        assert!(cold_lib > cold_it);
    }

    #[test]
    fn merge_interval_duration_computes_exact_active_and_overlap_ms() {
        let intervals = vec![(100, 500), (300, 700), (900, 1200)];
        assert_eq!(merge_interval_duration(&intervals, None), 900);
        assert_eq!(merge_interval_duration(&intervals, Some(600)), 500);
    }
}
