use galv_core::run_metrics::PhaseTimings;

pub const RESET: &str = "\x1b[0m";
pub const BOLD: &str = "\x1b[1m";
pub const DIM: &str = "\x1b[2m";
pub const RED: &str = "\x1b[31m";
pub const GREEN: &str = "\x1b[32m";
pub const YELLOW: &str = "\x1b[33m";
pub const CYAN: &str = "\x1b[36m";

pub fn format_duration_ms(ms: u64) -> String {
    if ms < 1_000 {
        format!("{ms}ms")
    } else if ms < 10_000 {
        format!("{:.2}s", ms as f64 / 1_000.0)
    } else {
        format!("{:.1}s", ms as f64 / 1_000.0)
    }
}

pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1_024.0;
    const MB: f64 = 1_024.0 * 1_024.0;
    const GB: f64 = 1_024.0 * 1_024.0 * 1_024.0;

    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

pub fn format_speedup(ratio: f64) -> String {
    if ratio >= 10.0 {
        format!("{ratio:.1}×")
    } else {
        format!("{ratio:.2}×")
    }
}

pub fn format_pct_delta(before: u64, after: u64) -> String {
    if before == 0 {
        return "—".to_string();
    }
    let pct = ((after as f64 - before as f64) / before as f64) * 100.0;
    if pct.abs() < 0.5 {
        "0%".to_string()
    } else {
        format!("{pct:+.0}%")
    }
}

/// Renders a fixed-width segmented bar representing compile, link, and run phases
/// proportional to `max_ms`.
pub fn render_phase_bar(
    timings: PhaseTimings,
    max_ms: u64,
    width: usize,
    highlight_good: bool,
    color: bool,
) -> String {
    let denom = max_ms.max(1) as f64;
    let total_used = (timings.compile_ms + timings.link_ms + timings.run_ms).min(max_ms);
    let used_cells = ((total_used as f64 / denom) * width as f64).round() as usize;
    let used_cells = used_cells.min(width);

    let (compile_cells, link_cells, run_cells) = if used_cells == 0 {
        (0, 0, 0)
    } else {
        let sum = (timings.compile_ms + timings.link_ms + timings.run_ms).max(1) as f64;
        let mut c = ((timings.compile_ms as f64 / sum) * used_cells as f64).round() as usize;
        let mut l = ((timings.link_ms as f64 / sum) * used_cells as f64).round() as usize;
        let mut r = used_cells.saturating_sub(c + l);

        if timings.link_ms > 0 && l == 0 && used_cells >= 2 {
            l = 1;
            if c > 1 {
                c -= 1;
            } else {
                r = r.saturating_sub(1);
            }
        }
        if timings.run_ms > 0 && r == 0 && used_cells >= 3 {
            r = 1;
            if c > 1 {
                c -= 1;
            } else {
                l = l.saturating_sub(1);
            }
        }
        let overflow = (c + l + r).saturating_sub(width);
        if overflow > 0 {
            c = c.saturating_sub(overflow);
        }
        (c, l, r)
    };

    let empty_cells = width.saturating_sub(compile_cells + link_cells + run_cells);

    if color {
        let link_col = if highlight_good { GREEN } else { RED };
        let mut out = String::new();
        if compile_cells > 0 {
            out.push_str(CYAN);
            out.push_str(&"█".repeat(compile_cells));
        }
        if link_cells > 0 {
            out.push_str(link_col);
            out.push_str(&"█".repeat(link_cells));
        }
        if run_cells > 0 {
            out.push_str(YELLOW);
            out.push_str(&"█".repeat(run_cells));
        }
        if empty_cells > 0 {
            out.push_str(DIM);
            out.push_str(&"░".repeat(empty_cells));
        }
        out.push_str(RESET);
        out
    } else {
        format!(
            "{}{}{}{}",
            "█".repeat(compile_cells),
            "▓".repeat(link_cells),
            "▒".repeat(run_cells),
            "░".repeat(empty_cells),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_durations_bytes_and_deltas_cleanly() {
        assert_eq!(format_duration_ms(42), "42ms");
        assert_eq!(format_duration_ms(1_480), "1.48s");
        assert_eq!(format_duration_ms(24_800), "24.8s");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(148 * 1024), "148 KB");
        assert_eq!(format_bytes(184 * 1024 * 1024), "184.0 MB");
        assert_eq!(format_pct_delta(1_000, 300), "-70%");
    }

    #[test]
    fn phase_bar_respects_exact_width_without_ansi() {
        let timings = PhaseTimings::from_phases(10_000, 7_000, 2_000, 12_000, 0, 1);
        let bar = render_phase_bar(timings, 12_000, 30, false, false);
        assert_eq!(bar.chars().count(), 30);
        assert!(!bar.contains("\x1b["));
    }
}
