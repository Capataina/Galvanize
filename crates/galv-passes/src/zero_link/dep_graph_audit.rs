use std::fs;
use std::path::Path;

use galv_core::{
    pass_contract::{IsolatedItem, PassId, PassPlanSummary},
    workspace_graph::{PackageInfo, WorkspaceGraph},
};
use galv_engine::zero_link_driver::PlatformLinker;

/// Upfront static eligibility audit for `--zero-link` before Cargo invokes the linker.
#[derive(Debug, Clone)]
pub struct ZeroLinkAudit {
    pub active: bool,
    pub reason_disabled: Option<String>,
    pub platform_label: &'static str,
    pub isolated: Vec<IsolatedItem>,
    pub workspace_crates_count: usize,
}

/// Audits workspace configuration and build profile upfront so `--zero-link` reports an honest
/// plan summary before linking starts (mirroring `fuse_bins/test_target_audit.rs`).
pub fn audit_zero_link_workspace(
    graph: &WorkspaceGraph,
    selected_packages: &[PackageInfo],
    release: bool,
    profile: Option<&str>,
    excluded_crates: &[String],
) -> ZeroLinkAudit {
    let platform = PlatformLinker::current();
    let platform_label = match platform {
        PlatformLinker::MacOsMachO => "macOS Mach-O 2-tier dep-bundle",
        PlatformLinker::LinuxElf => "Linux ELF 2-tier dep-bundle",
        PlatformLinker::Unsupported => "unsupported platform",
    };

    let ws_count = graph.workspace_crate_names().len();

    if release || profile == Some("release") || profile == Some("bench") {
        return ZeroLinkAudit {
            active: false,
            reason_disabled: Some("release/bench profile (always links statically)".to_string()),
            platform_label,
            isolated: Vec::new(),
            workspace_crates_count: ws_count,
        };
    }

    if cargo_config_enables_crt_static(&graph.workspace_root) {
        return ZeroLinkAudit {
            active: false,
            reason_disabled: Some("+crt-static detected in .cargo/config".to_string()),
            platform_label,
            isolated: Vec::new(),
            workspace_crates_count: ws_count,
        };
    }

    if platform == PlatformLinker::Unsupported {
        return ZeroLinkAudit {
            active: false,
            reason_disabled: Some("unsupported platform (macOS/Linux only in v1)".to_string()),
            platform_label,
            isolated: Vec::new(),
            workspace_crates_count: ws_count,
        };
    }

    let mut isolated = Vec::new();
    for pkg in selected_packages {
        if excluded_crates.iter().any(|ex| ex == &pkg.name) {
            isolated.push(IsolatedItem {
                package: pkg.name.clone(),
                target: "*".to_string(),
                reason: "excluded in galv.toml".to_string(),
            });
        }
    }

    ZeroLinkAudit {
        active: true,
        reason_disabled: None,
        platform_label,
        isolated,
        workspace_crates_count: ws_count,
    }
}

impl ZeroLinkAudit {
    pub fn to_plan_summary(&self, total_packages: usize) -> PassPlanSummary {
        let headline = if self.active {
            format!(
                "enabled ({} · {} workspace crate{})",
                self.platform_label,
                self.workspace_crates_count,
                if self.workspace_crates_count == 1 {
                    ""
                } else {
                    "s"
                }
            )
        } else {
            format!(
                "kept static: {}",
                self.reason_disabled.as_deref().unwrap_or("disabled")
            )
        };

        let transformed = if self.active {
            total_packages.saturating_sub(self.isolated.len())
        } else {
            0
        };

        PassPlanSummary {
            pass: PassId::ZeroLink,
            headline,
            items_transformed: transformed,
            items_total: total_packages,
            isolated: self.isolated.clone(),
        }
    }
}

fn cargo_config_enables_crt_static(workspace_root: &Path) -> bool {
    for rel in [".cargo/config.toml", ".cargo/config"] {
        let path = workspace_root.join(rel);
        if let Ok(raw) = fs::read_to_string(path)
            && raw.contains("+crt-static")
        {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn sample_graph(root: &Path) -> WorkspaceGraph {
        WorkspaceGraph {
            workspace_root: root.to_path_buf(),
            target_directory: root.join("target"),
            packages: vec![],
            workspace_members: vec![],
            workspace_default_members: vec![],
        }
    }

    #[test]
    fn disables_zero_link_on_release_and_crt_static() {
        let tmp = TempDir::new().unwrap();
        let graph = sample_graph(tmp.path());

        let rel = audit_zero_link_workspace(&graph, &[], true, None, &[]);
        assert!(!rel.active);
        assert!(rel.reason_disabled.unwrap().contains("release"));

        fs::create_dir_all(tmp.path().join(".cargo")).unwrap();
        fs::write(
            tmp.path().join(".cargo/config.toml"),
            "[build]\nrustflags = [\"-C\", \"target-feature=+crt-static\"]\n",
        )
        .unwrap();
        let crt = audit_zero_link_workspace(&graph, &[], false, None, &[]);
        assert!(!crt.active);
        assert!(crt.reason_disabled.unwrap().contains("crt-static"));
    }
}
