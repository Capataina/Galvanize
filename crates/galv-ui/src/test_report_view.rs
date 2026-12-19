use std::env;
use std::io::IsTerminal;

use galv_core::{
    pass_contract::{PassId, PassPlanSummary},
    run_metrics::{CompareReport, ParityStatus, RunReport, StreamSummary, ZeroLinkSummary},
};

use crate::phase_bar::{
    BOLD, CYAN, DIM, GREEN, RED, RESET, YELLOW, format_bytes, format_duration_ms, format_pct_delta,
    format_speedup, render_phase_bar,
};

#[derive(Debug, Clone, Copy)]
pub struct RenderOptions {
    pub color: bool,
}

impl RenderOptions {
    pub fn detect() -> Self {
        let no_color = env::var_os("NO_COLOR").is_some();
        let is_tty = std::io::stdout().is_terminal();
        Self {
            color: is_tty && !no_color,
        }
    }
}

struct Palette {
    color: bool,
}

impl Palette {
    fn paint(&self, code: &str, text: &str) -> String {
        if self.color {
            format!("{code}{text}{RESET}")
        } else {
            text.to_string()
        }
    }

    fn bold(&self, text: &str) -> String {
        self.paint(BOLD, text)
    }

    fn dim(&self, text: &str) -> String {
        self.paint(DIM, text)
    }

    fn cyan(&self, text: &str) -> String {
        self.paint(CYAN, text)
    }

    fn green(&self, text: &str) -> String {
        self.paint(GREEN, text)
    }

    fn red(&self, text: &str) -> String {
        self.paint(RED, text)
    }

    fn yellow(&self, text: &str) -> String {
        self.paint(YELLOW, text)
    }
}

/// Renders a single `galv test` run report with clean visual hierarchy.
pub fn render_run_report(report: &RunReport, opts: RenderOptions) -> String {
    let p = Palette { color: opts.color };
    let mut lines = Vec::new();

    let passes_str = if report.passes.is_empty() {
        "vanilla".to_string()
    } else {
        report
            .passes
            .iter()
            .map(|id| id.flag())
            .collect::<Vec<_>>()
            .join(" ")
    };

    let status_badge = if report.exit_code == 0 && !report.parity.is_mismatch() {
        let ignored_part = if report.counts.ignored > 0 {
            format!(" · {} ignored", report.counts.ignored)
        } else {
            String::new()
        };
        p.green(&format!(
            "✓ {} passed · {} failed{ignored_part}",
            report.counts.passed, report.counts.failed
        ))
    } else {
        p.red(&format!(
            "✗ FAILED (exit {}) · {} passed · {} failed",
            report.exit_code, report.counts.passed, report.counts.failed
        ))
    };

    lines.push(format!(
        "{} {} · {} · {}   {}",
        p.bold(&p.cyan("galv")),
        p.dim(concat!("v", env!("CARGO_PKG_VERSION"))),
        p.bold(&report.workspace_name),
        p.cyan(&passes_str),
        status_badge,
    ));

    let t = report.timings;
    let bar = render_phase_bar(t, t.wall_ms, 34, true, opts.color);
    lines.push(String::new());
    lines.push(format!(
        "{}  {}  {bar}",
        p.bold(&format!("{:<8}", "Finished")),
        p.bold(&format!("{:<7}", format_duration_ms(t.wall_ms))),
    ));
    lines.push(format!(
        "          {}",
        p.dim(&format!(
            "Compile {} · Link {} ({} bin{} · {}) · Run {}",
            format_duration_ms(t.compile_ms),
            format_duration_ms(t.link_ms),
            t.binaries_linked,
            if t.binaries_linked == 1 { "" } else { "s" },
            format_bytes(t.bytes_written),
            format_duration_ms(t.run_ms),
        ))
    ));

    append_plans_section(
        &mut lines,
        &report.plans,
        report.zero_link.as_ref(),
        report.stream.as_ref(),
        &p,
    );
    append_notes(&mut lines, &report.notes, &p);

    lines.join("\n")
}

/// Renders a side-by-side comparison of vanilla `cargo test` vs. accelerated `galv test`.
pub fn render_compare_report(report: &CompareReport, opts: RenderOptions) -> String {
    let p = Palette { color: opts.color };
    let mut lines = Vec::new();

    let passes_str = report
        .accelerated
        .passes
        .iter()
        .map(|id| id.flag())
        .collect::<Vec<_>>()
        .join(" ");

    // 1. Header + Parity Badge
    lines.push(format!(
        "{} {} · {} · {}   {}",
        p.bold(&p.cyan("galv")),
        p.dim(concat!("v", env!("CARGO_PKG_VERSION"))),
        p.bold(&report.workspace_name),
        p.cyan(&passes_str),
        format_compare_badge(report, &p),
    ));

    // 2. Headline Speedup + Visual Bars
    let base_t = report.baseline.timings;
    let acc_t = report.accelerated.timings;
    let max_ms = base_t.wall_ms.max(acc_t.wall_ms).max(1);
    let wall_speedup = report.wall_speedup();
    let wall_diff_ms = base_t.wall_ms as i64 - acc_t.wall_ms as i64;

    let speedup_headline = if wall_diff_ms >= 0 {
        p.bold(&p.green(&format!(
            "{} faster  (-{})",
            format_speedup(wall_speedup),
            format_duration_ms(wall_diff_ms as u64)
        )))
    } else {
        p.bold(&p.yellow(&format!(
            "{}  (+{})",
            format_speedup(wall_speedup),
            format_duration_ms((-wall_diff_ms) as u64)
        )))
    };

    let bar_width = 36;
    let base_bar = render_phase_bar(base_t, max_ms, bar_width, false, opts.color);
    let acc_bar = render_phase_bar(acc_t, max_ms, bar_width, true, opts.color);

    lines.push(String::new());
    lines.push(format!(
        "{}  {}",
        p.bold(&format!("{:<8}", "Speedup")),
        speedup_headline
    ));
    lines.push(format!(
        "  {} {}  {}",
        p.dim(&format!("{:<12}", "cargo test")),
        base_bar,
        p.dim(&format!("{:>7}", format_duration_ms(base_t.wall_ms)))
    ));
    lines.push(format!(
        "  {} {}  {}",
        p.bold(&format!("{:<12}", "galv")),
        acc_bar,
        p.bold(&p.green(&format!("{:>7}", format_duration_ms(acc_t.wall_ms))))
    ));

    // 3. Clean Aligned Phase Breakdown Table
    lines.push(String::new());
    lines.push(format!(
        "{}  {}  {}  {}",
        p.bold(&format!("{:<18}", "Breakdown")),
        p.dim(&format!("{:>11}", "cargo test")),
        p.dim(&format!("{:>11}", "galv")),
        p.dim(&format!("{:>8}", "delta")),
    ));

    lines.push(format_table_row(
        "Compile",
        &format_duration_ms(base_t.compile_ms),
        &format_duration_ms(acc_t.compile_ms),
        base_t.compile_ms,
        acc_t.compile_ms,
        None,
        &p,
    ));

    let link_label = format!(
        "Link ({} → {})",
        base_t.binaries_linked, acc_t.binaries_linked
    );
    lines.push(format_table_row(
        &link_label,
        &format_duration_ms(base_t.link_ms),
        &format_duration_ms(acc_t.link_ms),
        base_t.link_ms,
        acc_t.link_ms,
        report.link_speedup().filter(|&r| r >= 1.15),
        &p,
    ));

    lines.push(format_table_row(
        "Run",
        &format_duration_ms(base_t.run_ms),
        &format_duration_ms(acc_t.run_ms),
        base_t.run_ms,
        acc_t.run_ms,
        report.run_speedup().filter(|&r| r >= 1.15),
        &p,
    ));

    lines.push(format_table_row(
        "Disk written",
        &format_bytes(base_t.bytes_written),
        &format_bytes(acc_t.bytes_written),
        base_t.bytes_written,
        acc_t.bytes_written,
        None,
        &p,
    ));

    // 4. Plain-English Fusion / Zero-Link / Stream / Pass Plan Summary
    append_plans_section(
        &mut lines,
        &report.accelerated.plans,
        report.accelerated.zero_link.as_ref(),
        report.accelerated.stream.as_ref(),
        &p,
    );
    append_notes(&mut lines, &report.accelerated.notes, &p);

    lines.join("\n")
}

fn format_table_row(
    label: &str,
    before_str: &str,
    after_str: &str,
    before_val: u64,
    after_val: u64,
    speedup_badge: Option<f64>,
    p: &Palette,
) -> String {
    let delta_raw = format!("{:>8}", format_pct_delta(before_val, after_val));
    let delta_styled = if after_val < before_val {
        p.green(&delta_raw)
    } else if after_val > before_val && before_val > 0 {
        p.yellow(&delta_raw)
    } else {
        p.dim(&delta_raw)
    };

    let badge = match speedup_badge {
        Some(ratio) => format!(
            "   {}",
            p.green(&format!("{} faster", format_speedup(ratio)))
        ),
        None => String::new(),
    };

    format!(
        "  {:<16}  {}  {:>11}  {}{}",
        label,
        p.dim(&format!("{:>11}", before_str)),
        after_str,
        delta_styled,
        badge
    )
}

fn append_plans_section(
    lines: &mut Vec<String>,
    plans: &[PassPlanSummary],
    zero_link: Option<&ZeroLinkSummary>,
    stream: Option<&StreamSummary>,
    p: &Palette,
) {
    if plans.is_empty() && zero_link.is_none() && stream.is_none() {
        return;
    }

    lines.push(String::new());
    let mut rendered_zl = false;
    let mut rendered_stream = false;
    for plan in plans {
        if plan.pass == PassId::ZeroLink
            && let Some(zl) = zero_link
            && (zl.hot_links > 0 || zl.fallbacks > 0)
        {
            append_zero_link_lines(lines, zl, p);
            rendered_zl = true;
            continue;
        }
        if plan.pass == PassId::Stream
            && let Some(st) = stream
            && st.binaries_streamed > 0
        {
            append_stream_lines(lines, st, p);
            rendered_stream = true;
            continue;
        }
        let heading = match plan.pass {
            PassId::FuseBins => "Fusion",
            PassId::ZeroLink => "Zero-Link",
            PassId::Stream => "Stream",
            other => other.slug(),
        };
        lines.push(format!(
            "{}  {}",
            p.bold(&format!("{:<9}", heading)),
            plan.headline
        ));

        let shown = plan.isolated.len().min(5);
        for (idx, item) in plan.isolated.iter().take(shown).enumerate() {
            let is_last = idx + 1 == shown && plan.isolated.len() <= shown;
            let branch = if is_last { "└" } else { "├" };
            lines.push(format!(
                "           {} {}  {}",
                p.dim(branch),
                item.target,
                p.dim(&format!("({})", item.reason))
            ));
        }
        if plan.isolated.len() > shown {
            lines.push(format!(
                "           {} {}",
                p.dim("└"),
                p.dim(&format!(
                    "+{} more kept standalone",
                    plan.isolated.len() - shown
                ))
            ));
        }
    }

    if !rendered_zl
        && let Some(zl) = zero_link
        && (zl.hot_links > 0 || zl.fallbacks > 0)
    {
        append_zero_link_lines(lines, zl, p);
    }
    if !rendered_stream
        && let Some(st) = stream
        && st.binaries_streamed > 0
    {
        append_stream_lines(lines, st, p);
    }
}

fn append_stream_lines(lines: &mut Vec<String>, st: &StreamSummary, p: &Palette) {
    let ttft = st
        .first_test_start_ms
        .map(|ms| format!(" · first test @ {}", format_duration_ms(ms)))
        .unwrap_or_default();
    let ttff = st
        .first_failure_ms
        .map(|ms| format!(" · first failure @ {}", format_duration_ms(ms)))
        .unwrap_or_default();
    lines.push(format!(
        "{}  {} overlapped with build ({}/{} bin{}){}{}",
        p.bold(&format!("{:<9}", "Stream")),
        format_duration_ms(st.overlap_ms),
        st.overlapped_binaries,
        st.binaries_streamed,
        if st.binaries_streamed == 1 { "" } else { "s" },
        ttft,
        ttff,
    ));

    let mut details = vec![
        format!(
            "peak {} worker{}",
            st.peak_workers,
            if st.peak_workers == 1 { "" } else { "s" }
        ),
        format!("exec span {}", format_duration_ms(st.exec_active_ms)),
    ];
    if st.doctests_overlapped {
        details.push("doctests overlapped".to_string());
    }
    if st.history_prioritized > 0 {
        details.push(format!("{} history-prioritized", st.history_prioritized));
    }
    lines.push(format!(
        "           {} {}",
        p.dim("└"),
        p.dim(&details.join(" · "))
    ));
}

fn append_zero_link_lines(lines: &mut Vec<String>, zl: &ZeroLinkSummary, p: &Palette) {
    let total_built = zl.sysroot_bundles_built + zl.deps_bundles_built;
    let headline = if total_built > 0 {
        let mut parts = Vec::new();
        if zl.sysroot_bundles_built > 0 {
            parts.push(format!(
                "{} sysroot {} in {}",
                zl.sysroot_bundles_built,
                format_bytes(zl.sysroot_bundle_bytes),
                format_duration_ms(zl.sysroot_bundle_build_ms)
            ));
        }
        if zl.deps_bundles_built > 0 {
            parts.push(format!(
                "{} deps {} in {}",
                zl.deps_bundles_built,
                format_bytes(zl.deps_bundle_bytes),
                format_duration_ms(zl.deps_bundle_build_ms)
            ));
        }
        format!(
            "{total_built} bundle{} built ({})",
            if total_built == 1 { "" } else { "s" },
            parts.join(" · ")
        )
    } else {
        format!(
            "0 bundles built · 100% cache hit ({} sysroot / {} deps hits)",
            zl.sysroot_cache_hits, zl.deps_cache_hits
        )
    };
    lines.push(format!(
        "{}  {}",
        p.bold(&format!("{:<9}", "Zero-Link")),
        headline
    ));

    let fb_text = if zl.fallbacks == 0 {
        "0 static fallbacks".to_string()
    } else {
        format!(
            "{} static fallback{} ({})",
            zl.fallbacks,
            if zl.fallbacks == 1 { "" } else { "s" },
            zl.fallback_reasons.join("; ")
        )
    };
    lines.push(format!(
        "           {} {}",
        p.dim("└"),
        p.dim(&format!(
            "{} hot link{} (avg {} · {} sysroot / {} deps hits) · {fb_text}",
            zl.hot_links,
            if zl.hot_links == 1 { "" } else { "s" },
            format_duration_ms(zl.avg_hot_link_ms()),
            zl.sysroot_cache_hits,
            zl.deps_cache_hits
        ))
    ));
}

fn append_notes(lines: &mut Vec<String>, notes: &[String], p: &Palette) {
    if notes.is_empty() {
        return;
    }
    lines.push(String::new());
    for note in notes {
        lines.push(p.dim(&format!("note: {note}")));
    }
}

fn format_compare_badge(report: &CompareReport, p: &Palette) -> String {
    match report.parity {
        ParityStatus::Verified { expected, actual } => {
            if report.accelerated.exit_code == 0 {
                p.green(&format!("✓ {actual}/{expected} tests · exact parity"))
            } else {
                p.yellow(&format!(
                    "✓ {actual}/{expected} tests · exact failure parity (exit {})",
                    report.accelerated.exit_code
                ))
            }
        }
        ParityStatus::Mismatch { expected, actual } => p.red(&format!(
            "✗ PARITY MISMATCH (expected {expected}, observed {actual})"
        )),
        ParityStatus::ObservedOnly { actual } => p.green(&format!("✓ {actual} tests")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use galv_core::{
        pass_contract::{IsolatedItem, PassId, PassPlanSummary},
        run_metrics::{PhaseTimings, TestCounts},
    };

    #[test]
    fn renders_clean_no_color_compare_table() {
        let base = RunReport {
            workspace_name: "demo".into(),
            passes: vec![],
            plans: vec![],
            timings: PhaseTimings::from_phases(20_000, 15_000, 3_000, 23_000, 500_000_000, 12),
            counts: TestCounts {
                passed: 42,
                failed: 0,
                ignored: 1,
                filtered_out: 0,
            },
            test_outcomes: std::collections::BTreeMap::new(),
            parity: ParityStatus::ObservedOnly { actual: 43 },
            exit_code: 0,
            notes: vec![],
            zero_link: None,
            stream: None,
        };
        let acc = RunReport {
            workspace_name: "demo".into(),
            passes: vec![PassId::FuseBins],
            plans: vec![PassPlanSummary {
                pass: PassId::FuseBins,
                headline: "11/12 integration tests → 1 binary · 1 kept standalone".into(),
                items_transformed: 11,
                items_total: 12,
                isolated: vec![IsolatedItem {
                    package: "demo".into(),
                    target: "custom".into(),
                    reason: "custom test harness".into(),
                }],
            }],
            timings: PhaseTimings::from_phases(6_500, 1_500, 3_000, 9_500, 50_000_000, 2),
            counts: base.counts,
            test_outcomes: std::collections::BTreeMap::new(),
            parity: ParityStatus::Verified {
                expected: 43,
                actual: 43,
            },
            exit_code: 0,
            notes: vec![],
            zero_link: None,
            stream: None,
        };
        let cmp = CompareReport {
            workspace_name: "demo".into(),
            baseline: base,
            accelerated: acc,
            parity: ParityStatus::Verified {
                expected: 43,
                actual: 43,
            },
        };

        let rendered = render_compare_report(&cmp, RenderOptions { color: false });
        assert!(!rendered.contains("\x1b["));
        assert!(rendered.contains("43/43 tests · exact parity"));
        assert!(rendered.contains("Breakdown"));
        assert!(rendered.contains("Link (12 → 2)"));
        assert!(rendered.contains("10.0× faster"));
        assert!(rendered.contains("-90%"));
        assert!(rendered.contains("custom test harness"));
    }
}
