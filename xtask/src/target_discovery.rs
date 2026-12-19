use std::collections::BTreeMap;
use std::path::{Component, Path};
use std::process::Command;

use galv_core::workspace_graph::{PackageInfo, WorkspaceGraph};
use galv_passes::fuse_bins::test_target_audit::{
    PackageFusePlan, audit_package_tests_with_features,
};
use serde::{Deserialize, Serialize};

/// Non-core workspace subtrees excluded by generic discovery unless explicitly overridden.
const EXCLUDED_DIR_NAMES: &[&str] = &[
    "examples", "example", "benches", "bench", "fuzz", "xtask", "xtasks",
];

#[derive(Debug, Clone)]
pub struct DiscoveryOptions {
    pub top: Option<usize>,
    pub all_features: bool,
    pub no_default_features: bool,
    pub features: Vec<String>,
    pub packages: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub skip_preflight: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SelectedCrate {
    pub name: String,
    pub fusable_bins: usize,
    pub total_integration_bins: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkippedCrate {
    pub name: String,
    pub fusable_bins: usize,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveryPlan {
    pub workspace_name: String,
    pub workspace_members_total: usize,
    pub core_members_scanned: usize,
    pub eligible_crates_total: usize,
    pub selected: Vec<SelectedCrate>,
    pub skipped: Vec<SkippedCrate>,
    pub is_control_fallback: bool,
}

/// Returns `true` if `manifest_path` lives under a non-core subtree such as
/// `examples/`, `benches/`, `fuzz/`, or `xtask/` relative to `workspace_root`.
pub fn is_non_core_crate_path(workspace_root: &Path, manifest_path: &Path) -> bool {
    let rel = manifest_path
        .strip_prefix(workspace_root)
        .unwrap_or(manifest_path);
    let parent = rel.parent().unwrap_or(rel);
    parent.components().any(|comp| match comp {
        Component::Normal(os) => os
            .to_str()
            .is_some_and(|s| EXCLUDED_DIR_NAMES.contains(&s.to_ascii_lowercase().as_str())),
        _ => false,
    })
}

/// Discovers applicable benchmark crates in any Cargo workspace without hand-maintained lists:
/// 1. Loads `WorkspaceGraph` via `cargo metadata`.
/// 2. Drops `examples/`, `benches/`, `fuzz/`, and `xtask/` members automatically.
/// 3. Audits every remaining crate with `galv-passes`, ranking by fusable bin count descending.
/// 4. Runs a fast `cargo check --tests` host preflight so unavailable hardware backends
///    (CUDA/ROCm/LibTorch on macOS) are skipped cleanly with an explicit reason.
pub fn discover_bench_targets(
    repo_dir: &Path,
    opts: &DiscoveryOptions,
) -> Result<DiscoveryPlan, String> {
    let graph = WorkspaceGraph::load(repo_dir, None)
        .map_err(|e| format!("failed to load workspace metadata: {e}"))?;

    let all_members = graph
        .selected_packages(&[], true)
        .map_err(|e| format!("failed to list workspace members: {e}"))?;
    let workspace_members_total = all_members.len();
    let preflight_target_dir = graph.galv_dir().join("preflight-target");

    if !opts.packages.is_empty() {
        let mut pinned_plans = Vec::with_capacity(opts.packages.len());
        let mut pkg_specs = Vec::with_capacity(opts.packages.len());
        for wanted in &opts.packages {
            let Some(pkg) = all_members.iter().copied().find(|p| &p.name == wanted) else {
                return Err(format!(
                    "pinned corpus package `{wanted}` not found in workspace `{}`",
                    graph.display_name()
                ));
            };
            pkg_specs.push(pkg.cargo_pkg_spec());
            pinned_plans.push(audit_package_tests_with_features(
                pkg,
                &[],
                opts.all_features,
                opts.no_default_features,
                &opts.features,
            ));
        }

        if !opts.skip_preflight {
            // Preflight all pinned packages in a single Cargo invocation so workspace-qualified
            // feature selectors like `diesel_derives/sqlite` validate against the full package set.
            host_preflight_packages(repo_dir, &pkg_specs, opts, &preflight_target_dir)?;
        }

        let selected: Vec<SelectedCrate> = pinned_plans
            .iter()
            .map(|plan| SelectedCrate {
                name: plan.package.name.clone(),
                fusable_bins: plan.fusable.len(),
                total_integration_bins: plan.total_integration_tests(),
            })
            .collect();
        let count = selected.len();
        return Ok(DiscoveryPlan {
            workspace_name: graph.display_name(),
            workspace_members_total,
            core_members_scanned: count,
            eligible_crates_total: count,
            selected,
            skipped: Vec::new(),
            is_control_fallback: false,
        });
    }

    let core_members: Vec<&PackageInfo> = all_members
        .into_iter()
        .filter(|pkg| !is_non_core_crate_path(&graph.workspace_root, &pkg.manifest_path))
        .collect();
    let core_members_scanned = core_members.len();

    let mut audited: Vec<PackageFusePlan> = core_members
        .iter()
        .map(|pkg| {
            audit_package_tests_with_features(
                pkg,
                &[],
                opts.all_features,
                opts.no_default_features,
                &opts.features,
            )
        })
        .collect();

    audited.sort_by(|a, b| {
        b.fusable
            .len()
            .cmp(&a.fusable.len())
            .then_with(|| {
                b.total_integration_tests()
                    .cmp(&a.total_integration_tests())
            })
            .then_with(|| a.package.name.cmp(&b.package.name))
    });

    let mut is_control_fallback = false;
    let mut candidates: Vec<&PackageFusePlan> =
        audited.iter().filter(|p| p.fusable.len() >= 2).collect();

    if candidates.is_empty() {
        is_control_fallback = true;
        candidates = audited
            .iter()
            .filter(|p| p.total_integration_tests() >= 1)
            .collect();
    }

    let eligible_crates_total = candidates.len();

    let mut selected = Vec::new();
    let mut skipped = Vec::new();

    for plan in candidates {
        if let Some(limit) = opts.top
            && selected.len() >= limit
        {
            break;
        }

        if !opts.skip_preflight
            && let Err(reason) = host_preflight_packages(
                repo_dir,
                &[plan.package.cargo_pkg_spec()],
                opts,
                &preflight_target_dir,
            )
        {
            skipped.push(SkippedCrate {
                name: plan.package.name.clone(),
                fusable_bins: plan.fusable.len(),
                reason,
            });
            continue;
        }

        selected.push(SelectedCrate {
            name: plan.package.name.clone(),
            fusable_bins: plan.fusable.len(),
            total_integration_bins: plan.total_integration_tests(),
        });
    }

    Ok(DiscoveryPlan {
        workspace_name: graph.display_name(),
        workspace_members_total,
        core_members_scanned,
        eligible_crates_total,
        selected,
        skipped,
        is_control_fallback,
    })
}

fn host_preflight_packages(
    repo_dir: &Path,
    package_specs: &[String],
    opts: &DiscoveryOptions,
    preflight_target_dir: &Path,
) -> Result<(), String> {
    let mut cmd = Command::new("cargo");
    cmd.arg("check")
        .arg("--tests")
        .current_dir(repo_dir)
        .env("CARGO_TARGET_DIR", preflight_target_dir)
        .envs(&opts.env);

    for pkg_spec in package_specs {
        cmd.arg("-p").arg(pkg_spec);
    }
    if opts.no_default_features {
        cmd.arg("--no-default-features");
    }
    if opts.all_features {
        cmd.arg("--all-features");
    }
    if !opts.features.is_empty() {
        cmd.arg("--features").arg(opts.features.join(","));
    }

    let out = cmd
        .output()
        .map_err(|e| format!("failed to spawn cargo check: {e}"))?;
    if out.status.success() {
        return Ok(());
    }

    let stderr = String::from_utf8_lossy(&out.stderr);
    Err(summarize_cargo_error(&stderr))
}

fn summarize_cargo_error(stderr: &str) -> String {
    for line in stderr.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("error:") || trimmed.starts_with("error[") {
            return truncate_reason(trimmed, 96);
        }
    }
    for line in stderr.lines().rev() {
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            return truncate_reason(trimmed, 96);
        }
    }
    "host preflight failed".to_string()
}

fn truncate_reason(raw: &str, max_chars: usize) -> String {
    if raw.chars().count() <= max_chars {
        raw.to_string()
    } else {
        let clipped: String = raw.chars().take(max_chars.saturating_sub(1)).collect();
        format!("{clipped}…")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn excludes_non_core_workspace_subtrees() {
        let root = PathBuf::from("/repo/burn");
        assert!(is_non_core_crate_path(
            &root,
            &root.join("examples/mnist/Cargo.toml")
        ));
        assert!(is_non_core_crate_path(
            &root,
            &root.join("xtask/Cargo.toml")
        ));
        assert!(is_non_core_crate_path(
            &root,
            &root.join("benches/matmul/Cargo.toml")
        ));
        assert!(is_non_core_crate_path(&root, &root.join("fuzz/Cargo.toml")));
        assert!(!is_non_core_crate_path(
            &root,
            &root.join("crates/burn-core/Cargo.toml")
        ));
        assert!(!is_non_core_crate_path(&root, &root.join("Cargo.toml")));
    }

    #[test]
    fn extracts_first_compiler_error_line() {
        let stderr = "Compiling foo v0.1.0\nerror: failed to run custom build command for `cuda-sys`\nCaused by:\n  nvcc not found\n";
        assert_eq!(
            summarize_cargo_error(stderr),
            "error: failed to run custom build command for `cuda-sys`"
        );
    }
}
