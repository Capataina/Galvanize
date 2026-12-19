use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::pass_contract::{PassId, PassPlanSummary};

/// Per-test outcome parsed from `libtest` output lines (`test <name> ... ok|FAILED|ignored`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TestOutcome {
    Ok,
    Failed,
    Ignored,
}

/// Parses individual `test <name> ... ok|FAILED|ignored` lines emitted by `libtest`.
///
/// `key_transform` maps each raw test name emitted by the binary into a canonical
/// `<package>::<target>::<test_name>` identity so fused binaries (which prefix `<mod>::`)
/// normalize identically to vanilla Cargo binaries.
pub fn parse_libtest_identities<F>(
    output: &str,
    mut key_transform: F,
) -> BTreeMap<String, TestOutcome>
where
    F: FnMut(&str) -> String,
{
    let mut map = BTreeMap::new();
    for line in output.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix("test ") else {
            continue;
        };
        let Some((raw_name, raw_status)) = rest.rsplit_once(" ... ") else {
            continue;
        };
        let outcome = if raw_status == "ok" {
            TestOutcome::Ok
        } else if raw_status == "FAILED" {
            TestOutcome::Failed
        } else if raw_status == "ignored" || raw_status.starts_with("ignored,") {
            TestOutcome::Ignored
        } else {
            continue;
        };
        map.insert(key_transform(raw_name.trim()), outcome);
    }
    map
}

/// Diffs baseline vs. accelerated per-test identity maps, returning human-readable
/// mismatch descriptions (empty when every individual test matches 1-for-1).
pub fn diff_test_identities(
    baseline: &BTreeMap<String, TestOutcome>,
    accelerated: &BTreeMap<String, TestOutcome>,
) -> Vec<String> {
    let mut diffs = Vec::new();
    for (name, &base_out) in baseline {
        match accelerated.get(name) {
            Some(&acc_out) if acc_out == base_out => {}
            Some(&acc_out) => {
                diffs.push(format!("{name}: baseline={base_out:?}, galv={acc_out:?}"))
            }
            None => diffs.push(format!("{name}: missing in galv (baseline={base_out:?})")),
        }
    }
    for (name, &acc_out) in accelerated {
        if !baseline.contains_key(name) {
            diffs.push(format!("{name}: unexpected in galv ({acc_out:?})"));
        }
    }
    diffs
}

/// Aggregated test counts parsed from `libtest` summary lines.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestCounts {
    pub passed: usize,
    pub failed: usize,
    pub ignored: usize,
    pub filtered_out: usize,
}

impl TestCounts {
    pub fn add(&mut self, other: TestCounts) {
        self.passed += other.passed;
        self.failed += other.failed;
        self.ignored += other.ignored;
        self.filtered_out += other.filtered_out;
    }

    /// Total non-filtered tests accounted for (`passed + failed + ignored`).
    pub fn total_accounted(&self) -> usize {
        self.passed + self.failed + self.ignored
    }

    /// Parses every `test result: <ok|FAILED>. X passed; Y failed; Z ignored; ...; W filtered out;`
    /// line emitted by Rust's standard test harness across one or more binaries.
    pub fn parse_libtest_output(output: &str) -> Self {
        let mut total = TestCounts::default();

        for line in output.lines() {
            let trimmed = line.trim();
            let Some(rest) = trimmed.strip_prefix("test result:") else {
                continue;
            };
            let Some((_, counts_part)) = rest.split_once('.') else {
                continue;
            };
            for segment in counts_part.split(';') {
                let mut parts = segment.split_whitespace();
                let Some(num_str) = parts.next() else {
                    continue;
                };
                let Ok(value) = num_str.parse::<usize>() else {
                    continue;
                };
                let label: String = parts.collect::<Vec<_>>().join(" ");
                match label.as_str() {
                    "passed" => total.passed += value,
                    "failed" => total.failed += value,
                    "ignored" => total.ignored += value,
                    "filtered out" => total.filtered_out += value,
                    _ => {}
                }
            }
        }

        total
    }
}

/// Phase-level wall-clock timings and emitted artifact weight.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhaseTimings {
    pub compile_ms: u64,
    pub link_ms: u64,
    pub run_ms: u64,
    pub wall_ms: u64,
    pub bytes_written: u64,
    pub binaries_linked: usize,
}

impl PhaseTimings {
    pub fn from_phases(
        build_wall_ms: u64,
        link_ms: u64,
        run_ms: u64,
        wall_ms: u64,
        bytes_written: u64,
        binaries_linked: usize,
    ) -> Self {
        let clamped_link = link_ms.min(build_wall_ms);
        let compile_ms = build_wall_ms.saturating_sub(clamped_link);
        Self {
            compile_ms,
            link_ms: clamped_link,
            run_ms,
            wall_ms: wall_ms.max(compile_ms + clamped_link + run_ms),
            bytes_written,
            binaries_linked,
        }
    }

    /// Computes non-inflated phase timings when build and test execution overlap (`--stream`).
    ///
    /// `run_ms` represents the post-build execution tail not hidden behind compilation so
    /// `compile_ms + link_ms + run_ms == wall_ms` holds strictly, while `StreamSummary` surfaces
    /// total active execution and overlap saved.
    pub fn from_overlapping_phases(
        build_wall_ms: u64,
        link_ms: u64,
        wall_ms: u64,
        bytes_written: u64,
        binaries_linked: usize,
    ) -> Self {
        let effective_wall = wall_ms.max(build_wall_ms);
        let clamped_link = link_ms.min(build_wall_ms);
        let compile_ms = build_wall_ms.saturating_sub(clamped_link);
        let tail_run_ms = effective_wall.saturating_sub(build_wall_ms);
        Self {
            compile_ms,
            link_ms: clamped_link,
            run_ms: tail_run_ms,
            wall_ms: effective_wall,
            bytes_written,
            binaries_linked,
        }
    }
}

/// One linker invocation recorded by `galv`'s self-dispatched linker timer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkerTimingRecord {
    #[serde(default)]
    pub start_ms: u64,
    #[serde(default)]
    pub end_ms: u64,
    pub duration_ms: u64,
    pub output_path: Option<PathBuf>,
    pub output_bytes: u64,
}

impl LinkerTimingRecord {
    pub fn read_jsonl(path: &Path) -> Vec<Self> {
        let Ok(raw) = fs::read_to_string(path) else {
            return Vec::new();
        };
        raw.lines()
            .flat_map(|line| {
                serde_json::Deserializer::from_str(line)
                    .into_iter::<Self>()
                    .flatten()
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    /// Returns `(wall_link_ms, total_bytes, binaries_linked)`.
    ///
    /// Merges overlapping `(start_ms, end_ms)` intervals across concurrent parallel linker
    /// processes so parallel link wall time is never over-counted.
    pub fn summarize(records: &[Self]) -> (u64, u64, usize) {
        let total_bytes = records.iter().map(|r| r.output_bytes).sum();
        let has_intervals = records.iter().any(|r| r.end_ms > r.start_ms);
        let wall_ms = if has_intervals {
            let mut intervals: Vec<(u64, u64)> = records
                .iter()
                .filter(|r| r.end_ms >= r.start_ms && r.start_ms > 0)
                .map(|r| (r.start_ms, r.end_ms.max(r.start_ms + r.duration_ms)))
                .collect();
            intervals.sort_unstable_by_key(|&(s, _)| s);
            let mut merged_ms = 0u64;
            let mut current: Option<(u64, u64)> = None;
            for (s, e) in intervals {
                match current {
                    Some((cs, ce)) if s <= ce => {
                        current = Some((cs, ce.max(e)));
                    }
                    Some((cs, ce)) => {
                        merged_ms += ce.saturating_sub(cs);
                        current = Some((s, e));
                    }
                    None => current = Some((s, e)),
                }
            }
            if let Some((cs, ce)) = current {
                merged_ms += ce.saturating_sub(cs);
            }
            merged_ms
        } else {
            records.iter().map(|r| r.duration_ms).sum()
        };
        (wall_ms, total_bytes, records.len())
    }
}

/// Test-count and exit-outcome parity verification state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ParityStatus {
    Verified { expected: usize, actual: usize },
    Mismatch { expected: usize, actual: usize },
    ObservedOnly { actual: usize },
}

impl ParityStatus {
    /// Verifies exact equality across passed/failed/ignored counts, exit status, AND
    /// per-test identity outcomes (so 2 different failing tests out of 1,000 never pass parity).
    pub fn compare_outcomes(
        baseline: TestCounts,
        baseline_exit: i32,
        baseline_identities: &BTreeMap<String, TestOutcome>,
        accelerated: TestCounts,
        accelerated_exit: i32,
        accelerated_identities: &BTreeMap<String, TestOutcome>,
    ) -> (Self, Vec<String>) {
        let expected = baseline.total_accounted();
        let actual = accelerated.total_accounted();
        let diffs = diff_test_identities(baseline_identities, accelerated_identities);
        let counts_match = baseline.passed == accelerated.passed
            && baseline.failed == accelerated.failed
            && baseline.ignored == accelerated.ignored
            && (baseline_exit == 0) == (accelerated_exit == 0);
        if counts_match && diffs.is_empty() {
            (Self::Verified { expected, actual }, diffs)
        } else {
            (Self::Mismatch { expected, actual }, diffs)
        }
    }

    pub fn is_mismatch(&self) -> bool {
        matches!(self, Self::Mismatch { .. })
    }
}

/// One linker event recorded by `--zero-link`'s `galv-link-shim` driver (`zero_link.jsonl`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ZeroLinkEvent {
    HotLink {
        sysroot_bundle_built: bool,
        sysroot_bundle_ms: u64,
        sysroot_bundle_bytes: u64,
        sysroot_rlib_count: usize,
        deps_bundle_built: bool,
        deps_bundle_ms: u64,
        deps_bundle_bytes: u64,
        deps_rlib_count: usize,
        hot_link_ms: u64,
        output_bytes: u64,
    },
    PassThrough {
        reason: String,
    },
    Fallback {
        reason: String,
    },
}

impl ZeroLinkEvent {
    pub fn read_jsonl(path: &Path) -> Vec<Self> {
        let Ok(raw) = fs::read_to_string(path) else {
            return Vec::new();
        };
        raw.lines()
            .flat_map(|line| {
                serde_json::Deserializer::from_str(line)
                    .into_iter::<Self>()
                    .flatten()
                    .collect::<Vec<_>>()
            })
            .collect()
    }
}

/// Aggregated `--zero-link` telemetry attached to a `RunReport` for terminal & JSON receipts.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ZeroLinkSummary {
    #[serde(alias = "ext_bundles_built")]
    pub sysroot_bundles_built: usize,
    #[serde(alias = "ext_bundle_build_ms")]
    pub sysroot_bundle_build_ms: u64,
    #[serde(alias = "ext_bundle_bytes")]
    pub sysroot_bundle_bytes: u64,
    #[serde(alias = "ws_bundles_built")]
    pub deps_bundles_built: usize,
    #[serde(alias = "ws_bundle_build_ms")]
    pub deps_bundle_build_ms: u64,
    #[serde(alias = "ws_bundle_bytes")]
    pub deps_bundle_bytes: u64,
    pub hot_links: usize,
    pub hot_link_total_ms: u64,
    #[serde(alias = "ext_cache_hits")]
    pub sysroot_cache_hits: usize,
    #[serde(alias = "ws_cache_hits")]
    pub deps_cache_hits: usize,
    pub pass_throughs: usize,
    pub fallbacks: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fallback_reasons: Vec<String>,
}

impl ZeroLinkSummary {
    pub fn from_events(events: &[ZeroLinkEvent]) -> Self {
        let mut s = Self::default();
        for ev in events {
            match ev {
                ZeroLinkEvent::HotLink {
                    sysroot_bundle_built,
                    sysroot_bundle_ms,
                    sysroot_bundle_bytes,
                    deps_bundle_built,
                    deps_bundle_ms,
                    deps_bundle_bytes,
                    deps_rlib_count,
                    hot_link_ms,
                    ..
                } => {
                    s.hot_links += 1;
                    s.hot_link_total_ms += *hot_link_ms;
                    if *sysroot_bundle_built {
                        s.sysroot_bundles_built += 1;
                        s.sysroot_bundle_build_ms += *sysroot_bundle_ms;
                        s.sysroot_bundle_bytes += *sysroot_bundle_bytes;
                    } else {
                        s.sysroot_cache_hits += 1;
                    }
                    if *deps_rlib_count > 0 {
                        if *deps_bundle_built {
                            s.deps_bundles_built += 1;
                            s.deps_bundle_build_ms += *deps_bundle_ms;
                            s.deps_bundle_bytes += *deps_bundle_bytes;
                        } else {
                            s.deps_cache_hits += 1;
                        }
                    }
                }
                ZeroLinkEvent::PassThrough { .. } => {
                    s.pass_throughs += 1;
                }
                ZeroLinkEvent::Fallback { reason } => {
                    s.fallbacks += 1;
                    if !s.fallback_reasons.contains(reason) && s.fallback_reasons.len() < 8 {
                        s.fallback_reasons.push(reason.clone());
                    }
                }
            }
        }
        s
    }

    pub fn avg_hot_link_ms(&self) -> u64 {
        if self.hot_links == 0 {
            0
        } else {
            self.hot_link_total_ms / self.hot_links as u64
        }
    }
}

/// Aggregated `--stream` telemetry attached to a `RunReport` for terminal & JSON receipts.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamSummary {
    pub binaries_streamed: usize,
    pub overlapped_binaries: usize,
    /// Wall milliseconds where build and test execution ran concurrently.
    pub overlap_ms: u64,
    /// Total active test-execution wall span (merged intervals across workers).
    pub exec_active_ms: u64,
    /// Milliseconds from pipeline start until the first test binary began executing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_test_start_ms: Option<u64>,
    /// Milliseconds from pipeline start until the first failing binary reported (fail-fast receipt).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_failure_ms: Option<u64>,
    pub peak_workers: usize,
    pub doctests_overlapped: bool,
    pub history_prioritized: usize,
}

/// Result of a single `galv test` (or baseline `cargo test`) invocation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunReport {
    pub workspace_name: String,
    pub passes: Vec<PassId>,
    pub plans: Vec<PassPlanSummary>,
    pub timings: PhaseTimings,
    pub counts: TestCounts,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub test_outcomes: BTreeMap<String, TestOutcome>,
    pub parity: ParityStatus,
    pub exit_code: i32,
    pub notes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zero_link: Option<ZeroLinkSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream: Option<StreamSummary>,
}

/// Side-by-side comparison of vanilla `cargo test` vs. accelerated `galv test`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompareReport {
    pub workspace_name: String,
    pub baseline: RunReport,
    pub accelerated: RunReport,
    pub parity: ParityStatus,
}

impl CompareReport {
    pub fn wall_speedup(&self) -> f64 {
        if self.accelerated.timings.wall_ms == 0 {
            return 1.0;
        }
        self.baseline.timings.wall_ms as f64 / self.accelerated.timings.wall_ms as f64
    }

    pub fn link_speedup(&self) -> Option<f64> {
        let base_link = self.baseline.timings.link_ms;
        let acc_link = self.accelerated.timings.link_ms;
        if base_link == 0 || acc_link == 0 {
            return None;
        }
        Some(base_link as f64 / acc_link as f64)
    }

    pub fn run_speedup(&self) -> Option<f64> {
        let base_run = self.baseline.timings.run_ms;
        let acc_run = self.accelerated.timings.run_ms;
        if base_run == 0 || acc_run == 0 {
            return None;
        }
        Some(base_run as f64 / acc_run as f64)
    }

    pub fn bytes_delta_pct(&self) -> Option<f64> {
        let base = self.baseline.timings.bytes_written;
        if base == 0 {
            return None;
        }
        let acc = self.accelerated.timings.bytes_written;
        Some(((acc as f64 - base as f64) / base as f64) * 100.0)
    }
}

/// Verification status of one cell in a `galv matrix` combinatorial run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatrixCellStatus {
    Reference,
    Passed,
    ParityMismatch,
    Error,
}

/// One tested pass combination inside a `galv matrix` report.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MatrixCell {
    pub label: String,
    pub passes: Vec<PassId>,
    pub timings: PhaseTimings,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edit_wall_ms: Option<u64>,
    pub counts: TestCounts,
    pub parity: ParityStatus,
    pub status: MatrixCellStatus,
    pub wall_speedup: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edit_speedup: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zero_link: Option<ZeroLinkSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream: Option<StreamSummary>,
}

/// Complete combinatorial pass-matrix evaluation (`baseline` + all compatible `2^N - 1` subsets).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MatrixReport {
    pub workspace_name: String,
    pub baseline_wall_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_edit_ms: Option<u64>,
    pub total_tests: usize,
    pub cells: Vec<MatrixCell>,
    /// Label of the fastest 100% parity-verified combination (may be `"baseline"` if no pass wins).
    pub winner_label: String,
    pub winner_passes: Vec<PassId>,
    pub saved_to_config: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_multiple_libtest_summaries() {
        let sample = "\
running 12 tests
test a ... ok
test result: ok. 11 passed; 0 failed; 1 ignored; 0 measured; 2 filtered out; finished in 0.01s

running 4 tests
test b ... FAILED
test result: FAILED. 3 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.02s
";
        let counts = TestCounts::parse_libtest_output(sample);
        assert_eq!(
            counts,
            TestCounts {
                passed: 14,
                failed: 1,
                ignored: 1,
                filtered_out: 2,
            }
        );
        assert_eq!(counts.total_accounted(), 16);
    }

    #[test]
    fn computes_speedup_and_bytes_delta() {
        let base = RunReport {
            workspace_name: "demo".into(),
            passes: vec![],
            plans: vec![],
            timings: PhaseTimings::from_phases(20_000, 15_000, 3_000, 23_000, 1_000_000, 10),
            counts: TestCounts {
                passed: 40,
                failed: 0,
                ignored: 0,
                filtered_out: 0,
            },
            test_outcomes: BTreeMap::new(),
            parity: ParityStatus::ObservedOnly { actual: 40 },
            exit_code: 0,
            notes: vec![],
            zero_link: None,
            stream: None,
        };
        let acc = RunReport {
            timings: PhaseTimings::from_phases(6_500, 1_500, 3_000, 9_500, 100_000, 1),
            passes: vec![PassId::FuseBins],
            ..base.clone()
        };
        let (parity, diffs) = ParityStatus::compare_outcomes(
            base.counts,
            0,
            &base.test_outcomes,
            acc.counts,
            0,
            &acc.test_outcomes,
        );
        assert!(diffs.is_empty());
        let cmp = CompareReport {
            workspace_name: "demo".into(),
            parity,
            baseline: base,
            accelerated: acc,
        };
        assert!((cmp.wall_speedup() - (23_000.0 / 9_500.0)).abs() < 1e-6);
        assert!((cmp.link_speedup().unwrap() - 10.0).abs() < 1e-6);
        assert!((cmp.bytes_delta_pct().unwrap() - (-90.0)).abs() < 1e-6);

        let ov = PhaseTimings::from_overlapping_phases(12_000, 4_000, 16_000, 500, 10);
        assert_eq!(ov.compile_ms, 8_000);
        assert_eq!(ov.link_ms, 4_000);
        assert_eq!(ov.run_ms, 4_000);
        assert_eq!(ov.compile_ms + ov.link_ms + ov.run_ms, ov.wall_ms);
    }

    #[test]
    fn parity_rejects_swapped_pass_fail_and_swapped_identities() {
        let base = TestCounts {
            passed: 9,
            failed: 1,
            ignored: 0,
            filtered_out: 0,
        };
        let acc = TestCounts {
            passed: 10,
            failed: 0,
            ignored: 0,
            filtered_out: 0,
        };
        let (status, _) =
            ParityStatus::compare_outcomes(base, 101, &BTreeMap::new(), acc, 0, &BTreeMap::new());
        assert!(status.is_mismatch());

        // Same counts (1 passed, 1 failed) and same exit code (101), but DIFFERENT tests failed!
        let same_counts = TestCounts {
            passed: 1,
            failed: 1,
            ignored: 0,
            filtered_out: 0,
        };
        let base_ids = BTreeMap::from([
            ("pkg::a::t1".into(), TestOutcome::Failed),
            ("pkg::b::t2".into(), TestOutcome::Ok),
        ]);
        let acc_ids = BTreeMap::from([
            ("pkg::a::t1".into(), TestOutcome::Ok),
            ("pkg::b::t2".into(), TestOutcome::Failed),
        ]);
        let (status2, diffs) =
            ParityStatus::compare_outcomes(same_counts, 101, &base_ids, same_counts, 101, &acc_ids);
        assert!(status2.is_mismatch());
        assert_eq!(diffs.len(), 2);
    }

    #[test]
    fn linker_interval_union_merges_overlapping_parallel_links() {
        let recs = vec![
            LinkerTimingRecord {
                start_ms: 1_000,
                end_ms: 5_000,
                duration_ms: 4_000,
                output_path: None,
                output_bytes: 100,
            },
            LinkerTimingRecord {
                start_ms: 1_000,
                end_ms: 5_000,
                duration_ms: 4_000,
                output_path: None,
                output_bytes: 200,
            },
            LinkerTimingRecord {
                start_ms: 6_000,
                end_ms: 7_000,
                duration_ms: 1_000,
                output_path: None,
                output_bytes: 50,
            },
        ];
        let (wall_ms, bytes, count) = LinkerTimingRecord::summarize(&recs);
        assert_eq!(wall_ms, 5_000);
        assert_eq!(bytes, 350);
        assert_eq!(count, 3);
    }
}
