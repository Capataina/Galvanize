use galv_core::run_metrics::{MatrixCellStatus, MatrixReport, ParityStatus};

use crate::{
    phase_bar::{
        BOLD, CYAN, DIM, GREEN, RED, RESET, YELLOW, format_bytes, format_duration_ms,
        format_speedup,
    },
    test_report_view::RenderOptions,
};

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

/// Renders a ranked combinatorial `galv matrix` report cleanly in ANSI or `NO_COLOR` mode.
pub fn render_matrix_report(report: &MatrixReport, opts: RenderOptions) -> String {
    let p = Palette { color: opts.color };
    let mut lines = Vec::new();
    let has_edit = report.baseline_edit_ms.is_some();

    let mode_label = if has_edit { "cold + edit-loop" } else { "cold" };
    lines.push(format!(
        "{} {} · {} · {} ({} tests · {mode_label})",
        p.bold(&p.cyan("galv")),
        p.dim(concat!("v", env!("CARGO_PKG_VERSION"))),
        p.bold("matrix"),
        p.bold(&report.workspace_name),
        report.total_tests,
    ));
    lines.push(String::new());

    if has_edit {
        lines.push(format!(
            "  {}  {}  {}  {}  {}  {}  {}",
            p.bold(&format!("{:<26}", "Combination")),
            p.dim(&format!("{:>9}", "Cold")),
            p.dim(&format!("{:>9}", "Edit")),
            p.dim(&format!("{:>8}", "Link")),
            p.dim(&format!("{:>9}", "Disk")),
            p.dim(&format!("{:>10}", "Parity")),
            p.dim("Status"),
        ));
    } else {
        lines.push(format!(
            "  {}  {}  {}  {}  {}  {}",
            p.bold(&format!("{:<26}", "Combination")),
            p.dim(&format!("{:>9}", "Wall")),
            p.dim(&format!("{:>8}", "Link")),
            p.dim(&format!("{:>9}", "Disk")),
            p.dim(&format!("{:>10}", "Parity")),
            p.dim("Status"),
        ));
    }

    for cell in &report.cells {
        let is_winner = cell.label == report.winner_label;
        let cold_str = if cell.status == MatrixCellStatus::Error {
            "—".to_string()
        } else {
            format_duration_ms(cell.timings.wall_ms)
        };
        let link_str = if cell.status == MatrixCellStatus::Error {
            "—".to_string()
        } else {
            format_duration_ms(cell.timings.link_ms)
        };
        let disk_str = if cell.status == MatrixCellStatus::Error {
            "—".to_string()
        } else {
            format_bytes(cell.timings.bytes_written)
        };
        let parity_str = match cell.parity {
            ParityStatus::Verified { expected, actual } => format!("{actual}/{expected}"),
            ParityStatus::Mismatch { expected, actual } => format!("{actual}/{expected}!"),
            ParityStatus::ObservedOnly { actual } => format!("{actual}"),
        };

        let status_str = match cell.status {
            MatrixCellStatus::Reference => {
                if is_winner {
                    p.green("★ fastest safe (reference)")
                } else {
                    p.dim("reference")
                }
            }
            MatrixCellStatus::Passed => {
                let speed_note = match cell.edit_speedup {
                    Some(es) => format!(
                        "{} cold · {} edit",
                        format_speedup(cell.wall_speedup),
                        format_speedup(es)
                    ),
                    None => format_speedup(cell.wall_speedup),
                };
                if is_winner {
                    p.bold(&p.green(&format!("★ fastest safe ({speed_note})")))
                } else if cell.edit_speedup.unwrap_or(cell.wall_speedup) >= 1.0 {
                    p.green(&speed_note)
                } else {
                    p.yellow(&format!("slower ({speed_note})"))
                }
            }
            MatrixCellStatus::ParityMismatch => p.red(&format!(
                "✗ PARITY MISMATCH{}",
                cell.error
                    .as_deref()
                    .map(|e| format!(" ({e})"))
                    .unwrap_or_default()
            )),
            MatrixCellStatus::Error => p.red(&format!(
                "✗ ERROR{}",
                cell.error
                    .as_deref()
                    .map(|e| format!(" ({e})"))
                    .unwrap_or_default()
            )),
        };

        let label_styled = if is_winner {
            p.bold(&format!("{:<26}", cell.label))
        } else {
            format!("{:<26}", cell.label)
        };

        if has_edit {
            let edit_str = cell
                .edit_wall_ms
                .map(format_duration_ms)
                .unwrap_or_else(|| "—".to_string());
            lines.push(format!(
                "  {label_styled}  {:>9}  {:>9}  {:>8}  {:>9}  {:>10}  {status_str}",
                cold_str, edit_str, link_str, disk_str, parity_str
            ));
        } else {
            lines.push(format!(
                "  {label_styled}  {:>9}  {:>8}  {:>9}  {:>10}  {status_str}",
                cold_str, link_str, disk_str, parity_str
            ));
        }
    }

    lines.push(String::new());
    if report.winner_passes.is_empty() {
        lines.push(format!(
            "{}  vanilla `cargo test` was fastest on this workspace",
            p.bold("Recommended")
        ));
    } else {
        let flags = report
            .winner_passes
            .iter()
            .map(|id| id.flag())
            .collect::<Vec<_>>()
            .join(" ");
        let save_hint = if report.saved_to_config {
            p.green("saved to galv.toml")
        } else {
            p.dim("run `galv matrix --save` to lock in galv.toml")
        };
        lines.push(format!(
            "{}  `galv test {flags}`  ({save_hint})",
            p.bold("Recommended")
        ));
    }

    lines.join("\n")
}
