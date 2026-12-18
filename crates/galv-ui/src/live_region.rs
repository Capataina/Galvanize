use std::env;
use std::io::{self, IsTerminal, Write};
use std::sync::Mutex;
use std::time::Instant;

use galv_core::progress_events::{ProgressEvent, ProgressSink};

use crate::phase_bar::format_duration_ms;

/// Output mode selected automatically for live progress on `stderr`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveMode {
    /// Interactive terminal with ANSI in-place cursor redraws (`\x1b[<N>A\x1b[J`).
    TtyAnsi,
    /// Non-TTY pipe, CI log, or coding agent: compact append-only plain lines on `stderr`.
    PlainLines,
    /// Completely silent (e.g. `GALV_QUIET=1`).
    Silent,
}

#[derive(Debug)]
struct LiveState {
    phase: &'static str,
    detail: String,
    passed: usize,
    failed: usize,
    ignored: usize,
    bins_done: usize,
    bins_total: usize,
    drawn_lines: usize,
    started: Instant,
    finished: bool,
}

impl Default for LiveState {
    fn default() -> Self {
        Self {
            phase: "init",
            detail: String::new(),
            passed: 0,
            failed: 0,
            ignored: 0,
            bins_done: 0,
            bins_total: 0,
            drawn_lines: 0,
            started: Instant::now(),
            finished: false,
        }
    }
}

/// Stdlib-only inline ANSI live region on `stderr` that automatically degrades to
/// token-clean append-only lines in non-TTY / CI / agent environments.
pub struct LiveProgressView {
    mode: LiveMode,
    state: Mutex<LiveState>,
}

impl LiveProgressView {
    pub fn detect() -> Self {
        if env::var_os("GALV_QUIET").is_some() {
            return Self::with_mode(LiveMode::Silent);
        }
        let no_color = env::var_os("NO_COLOR").is_some();
        let is_tty = io::stderr().is_terminal();
        let mode = if is_tty && !no_color {
            LiveMode::TtyAnsi
        } else {
            LiveMode::PlainLines
        };
        Self::with_mode(mode)
    }

    pub fn with_mode(mode: LiveMode) -> Self {
        Self {
            mode,
            state: Mutex::new(LiveState::default()),
        }
    }

    pub fn mode(&self) -> LiveMode {
        self.mode
    }
}

impl ProgressSink for LiveProgressView {
    fn on_event(&self, event: ProgressEvent) {
        if self.mode == LiveMode::Silent {
            return;
        }
        let Ok(mut st) = self.state.lock() else {
            return;
        };
        if st.finished {
            return;
        }

        let mut stderr = io::stderr().lock();
        match event {
            ProgressEvent::Stage { phase, detail } => {
                st.phase = phase;
                st.detail = detail.clone();
                if phase == "baseline" || phase == "galv" || phase == "verify" {
                    if phase != "verify" {
                        st.passed = 0;
                        st.failed = 0;
                        st.ignored = 0;
                    }
                    st.bins_done = 0;
                    st.bins_total = 0;
                }
                match self.mode {
                    LiveMode::TtyAnsi => redraw_tty(&mut stderr, &mut st, None),
                    LiveMode::PlainLines => {
                        let _ = writeln!(stderr, "[galv] {phase}: {detail}");
                        let _ = stderr.flush();
                    }
                    LiveMode::Silent => {}
                }
            }
            ProgressEvent::BinaryFinished {
                package,
                target,
                passed,
                failed,
                ignored,
                elapsed_ms,
                completed,
                total,
                failure_snippet,
            } => {
                if st.phase != "verify" {
                    st.passed += passed;
                    st.failed += failed;
                    st.ignored += ignored;
                }
                st.bins_done = st.bins_done.max(completed);
                st.bins_total = total;
                st.detail = format!("{package}::{target} ({})", format_duration_ms(elapsed_ms));

                match self.mode {
                    LiveMode::TtyAnsi => {
                        let alert = failure_snippet.as_deref().map(|snippet| {
                            format!("FAIL {package}::{target}\n{}", trim_snippet(snippet, 12))
                        });
                        redraw_tty(&mut stderr, &mut st, alert.as_deref());
                    }
                    LiveMode::PlainLines => {
                        if let Some(snippet) = failure_snippet {
                            let _ = writeln!(
                                stderr,
                                "[galv] FAIL {package}::{target} ({failed} failed):\n{}",
                                trim_snippet(&snippet, 8)
                            );
                        } else if total >= 25 && (completed % 25 == 0 || completed == total) {
                            let _ = writeln!(
                                stderr,
                                "[galv] run: {completed}/{total} bins · {} passed · {} failed ({})",
                                st.passed,
                                st.failed,
                                format_duration_ms(st.started.elapsed().as_millis() as u64)
                            );
                        }
                        let _ = stderr.flush();
                    }
                    LiveMode::Silent => {}
                }
            }
            ProgressEvent::PhaseSummary { phase, detail } => {
                st.phase = phase;
                st.detail = detail.clone();
                match self.mode {
                    LiveMode::TtyAnsi => redraw_tty(&mut stderr, &mut st, None),
                    LiveMode::PlainLines => {
                        let _ = writeln!(stderr, "[galv] {phase}: {detail}");
                        let _ = stderr.flush();
                    }
                    LiveMode::Silent => {}
                }
            }
        }
    }

    fn finish(&self) {
        let Ok(mut st) = self.state.lock() else {
            return;
        };
        if st.finished {
            return;
        }
        st.finished = true;
        if self.mode == LiveMode::TtyAnsi && st.drawn_lines > 0 {
            let mut stderr = io::stderr().lock();
            clear_drawn_lines(&mut stderr, st.drawn_lines);
            st.drawn_lines = 0;
            let _ = stderr.flush();
        }
    }
}

impl Drop for LiveProgressView {
    fn drop(&mut self) {
        self.finish();
    }
}

fn clear_drawn_lines(out: &mut impl Write, lines: usize) {
    if lines > 0 {
        let _ = write!(out, "\x1b[{lines}A\x1b[J");
    }
}

fn redraw_tty(out: &mut impl Write, st: &mut LiveState, above_block: Option<&str>) {
    clear_drawn_lines(out, st.drawn_lines);
    if let Some(block) = above_block {
        let _ = writeln!(out, "\x1b[31m{block}\x1b[0m");
    }

    let elapsed = format_duration_ms(st.started.elapsed().as_millis() as u64);
    let lines = format_tty_lines(st, &elapsed);
    for line in &lines {
        let _ = writeln!(out, "{line}");
    }
    st.drawn_lines = lines.len();
    let _ = out.flush();
}

fn format_tty_lines(st: &LiveState, elapsed: &str) -> Vec<String> {
    let mut lines = Vec::with_capacity(3);
    lines.push(format!(
        "\x1b[1;36mgalv\x1b[0m · \x1b[1m{}\x1b[0m \x1b[2m({elapsed})\x1b[0m",
        st.phase
    ));
    if !st.detail.is_empty() {
        lines.push(format!("  \x1b[2m{}\x1b[0m", truncate_line(&st.detail, 88)));
    }
    if st.bins_total > 0 {
        let fail_part = if st.failed > 0 {
            format!("\x1b[31m{} failed\x1b[0m", st.failed)
        } else {
            "0 failed".to_string()
        };
        lines.push(format!(
            "  bins {}/{} · \x1b[32m{} passed\x1b[0m · {fail_part} · {} ignored",
            st.bins_done, st.bins_total, st.passed, st.ignored
        ));
    }
    lines
}

fn truncate_line(raw: &str, max_chars: usize) -> String {
    let first_line = raw.lines().next().unwrap_or(raw);
    if first_line.chars().count() <= max_chars {
        first_line.to_string()
    } else {
        let clipped: String = first_line
            .chars()
            .take(max_chars.saturating_sub(1))
            .collect();
        format!("{clipped}…")
    }
}

fn trim_snippet(raw: &str, max_lines: usize) -> String {
    let lines: Vec<&str> = raw.lines().take(max_lines).collect();
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_tty_lines_cleanly_for_stage_and_binary_counts() {
        let st = LiveState {
            phase: "run",
            detail: "burn-core::fused(10) (420ms)".to_string(),
            passed: 120,
            failed: 0,
            ignored: 2,
            bins_done: 3,
            bins_total: 5,
            drawn_lines: 0,
            started: Instant::now(),
            finished: false,
        };
        let lines = format_tty_lines(&st, "1.20s");
        assert_eq!(lines.len(), 3);
        assert!(lines[0].contains("galv"));
        assert!(lines[0].contains("1.20s"));
        assert!(lines[2].contains("bins 3/5"));
        assert!(lines[2].contains("120 passed"));
    }
}
