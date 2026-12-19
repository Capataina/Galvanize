use std::collections::{BTreeMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};

use crate::CoreError;

/// Parsed representation of `cargo metadata --format-version 1 --no-deps`.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct WorkspaceGraph {
    pub workspace_root: PathBuf,
    pub target_directory: PathBuf,
    pub packages: Vec<PackageInfo>,
    pub workspace_members: Vec<String>,
    #[serde(default)]
    pub workspace_default_members: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PackageDep {
    pub name: String,
    #[serde(default)]
    pub path: Option<PathBuf>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PackageInfo {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub version: String,
    pub manifest_path: PathBuf,
    pub edition: String,
    pub targets: Vec<TargetInfo>,
    #[serde(default)]
    pub features: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub dependencies: Vec<PackageDep>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TargetInfo {
    pub name: String,
    pub kind: Vec<String>,
    pub src_path: PathBuf,
    pub edition: String,
    #[serde(default = "default_true")]
    pub test: bool,
    #[serde(default, rename = "required-features")]
    pub required_features: Vec<String>,
}

fn default_true() -> bool {
    true
}

/// Resolves the `cargo` executable selected by the parent Cargo dispatch (`$CARGO`, e.g. from
/// `cargo +nightly galv ...` or an explicit binary path), falling back to `"cargo"` on `PATH`.
pub fn cargo_program() -> std::ffi::OsString {
    std::env::var_os("CARGO")
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| std::ffi::OsString::from("cargo"))
}

impl WorkspaceGraph {
    /// Runs `cargo metadata --format-version 1 --no-deps` in `cwd` (or against `manifest_path`).
    pub fn load(cwd: &Path, manifest_path: Option<&Path>) -> Result<Self, CoreError> {
        let mut cmd = Command::new(cargo_program());
        cmd.arg("metadata")
            .arg("--format-version")
            .arg("1")
            .arg("--no-deps")
            .current_dir(cwd);

        if let Some(manifest) = manifest_path {
            cmd.arg("--manifest-path").arg(manifest);
        }

        let output = cmd.output()?;
        if !output.status.success() {
            return Err(CoreError::CargoMetadataFailed {
                status: output.status.code().unwrap_or(-1),
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
            });
        }

        let graph: WorkspaceGraph = serde_json::from_slice(&output.stdout)?;
        Ok(graph)
    }

    pub fn from_json(raw: &str) -> Result<Self, CoreError> {
        Ok(serde_json::from_str(raw)?)
    }

    /// Root directory under `target/` where all Galvanize ephemeral artifacts live.
    pub fn galv_dir(&self) -> PathBuf {
        self.target_directory.join("galv")
    }

    /// Display name for the workspace root folder.
    pub fn display_name(&self) -> String {
        self.workspace_root
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("workspace")
            .to_string()
    }

    /// Normalized Rust crate identifiers (`-` → `_`) for all workspace member packages and
    /// their library targets.
    pub fn workspace_crate_names(&self) -> HashSet<String> {
        let member_set: HashSet<&str> = self.workspace_members.iter().map(String::as_str).collect();
        let mut names = HashSet::new();
        for pkg in &self.packages {
            if !member_set.contains(pkg.id.as_str()) {
                continue;
            }
            collect_package_crate_names(pkg, &mut names);
        }
        names
    }

    /// Computes the upward closure in the workspace dependency DAG starting from `selected`:
    /// every selected package plus any workspace member that transitively depends on a selected
    /// package. Keeping this upward-closed set on `hot_args` guarantees that the complementary
    /// `deps` bundle (third-party crates + non-selected upstream workspace crates like `burn-tensor`)
    /// is 100% downward-closed and never invalidated when editing a selected crate.
    pub fn hot_crate_names(&self, selected: &[PackageInfo]) -> HashSet<String> {
        let member_set: HashSet<&str> = self.workspace_members.iter().map(String::as_str).collect();
        let members: Vec<&PackageInfo> = self
            .packages
            .iter()
            .filter(|p| member_set.contains(p.id.as_str()))
            .collect();

        // Build reverse workspace edges: dep_pkg_name -> dependent workspace packages.
        let mut dependents: BTreeMap<&str, Vec<&PackageInfo>> = BTreeMap::new();
        for pkg in &members {
            for dep in &pkg.dependencies {
                if dep.path.is_some() || members.iter().any(|m| m.name == dep.name) {
                    dependents.entry(dep.name.as_str()).or_default().push(pkg);
                }
            }
        }

        let mut visited: HashSet<String> = HashSet::new();
        let mut queue: VecDeque<String> = VecDeque::new();
        let mut names = HashSet::new();

        for pkg in selected {
            if visited.insert(pkg.name.clone()) {
                collect_package_crate_names(pkg, &mut names);
                queue.push_back(pkg.name.clone());
            }
        }

        while let Some(cur_name) = queue.pop_front() {
            if let Some(rev_deps) = dependents.get(cur_name.as_str()) {
                for dep_pkg in rev_deps {
                    if visited.insert(dep_pkg.name.clone()) {
                        collect_package_crate_names(dep_pkg, &mut names);
                        queue.push_back(dep_pkg.name.clone());
                    }
                }
            }
        }

        names
    }

    /// Returns workspace packages selected by optional `-p <pkg>` filter;
    /// when `filter` is empty, returns workspace members (default members if present).
    ///
    /// Rejects any unmatched `-p` specification loudly to prevent silent empty runs.
    pub fn selected_packages(
        &self,
        filter: &[String],
        all_workspace: bool,
    ) -> Result<Vec<&PackageInfo>, CoreError> {
        self.selected_packages_with_exclude(filter, &[], all_workspace)
    }

    /// Same as [`selected_packages`], excluding any package names or globs listed in `exclude`
    /// (matching `cargo test --workspace --exclude <SPEC>`).
    pub fn selected_packages_with_exclude(
        &self,
        filter: &[String],
        exclude: &[String],
        all_workspace: bool,
    ) -> Result<Vec<&PackageInfo>, CoreError> {
        let is_excluded = |name: &str| exclude.iter().any(|pat| glob_matches(pat, name));

        if !filter.is_empty() {
            let mut matched = Vec::new();
            for wanted in filter {
                let pkg = self
                    .packages
                    .iter()
                    .find(|p| {
                        self.workspace_members.contains(&p.id)
                            && (&p.name == wanted
                                || &p.id == wanted
                                || &p.cargo_pkg_spec() == wanted)
                    })
                    .ok_or_else(|| CoreError::UnknownPackage(wanted.clone()))?;
                if is_excluded(&pkg.name) {
                    continue;
                }
                if !matched
                    .iter()
                    .any(|existing: &&PackageInfo| existing.id == pkg.id)
                {
                    matched.push(pkg);
                }
            }
            return Ok(matched);
        }

        let member_ids = if !all_workspace && !self.workspace_default_members.is_empty() {
            &self.workspace_default_members
        } else {
            &self.workspace_members
        };

        Ok(self
            .packages
            .iter()
            .filter(|p| member_ids.contains(&p.id) && !is_excluded(&p.name))
            .collect())
    }
}

impl PackageInfo {
    /// Unambiguous Cargo `-p` PackageIdSpec (`path+file://...#<name>@<ver>` when emitted by
    /// modern `cargo metadata`), preventing `specification '<name>' is ambiguous` even when a
    /// workspace's dev-deps pull the exact same version of itself from `crates.io` (`serde_json`).
    pub fn cargo_pkg_spec(&self) -> String {
        if self.id.starts_with("path+") || self.id.starts_with("registry+") {
            self.id.clone()
        } else {
            self.name.clone()
        }
    }

    pub fn manifest_dir(&self) -> &Path {
        self.manifest_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
    }

    pub fn has_lib(&self) -> bool {
        self.targets.iter().any(|t| {
            t.kind.iter().any(|k| {
                matches!(
                    k.as_str(),
                    "lib" | "rlib" | "dylib" | "cdylib" | "staticlib" | "proc-macro"
                )
            })
        })
    }

    pub fn has_bins(&self) -> bool {
        self.targets
            .iter()
            .any(|t| t.kind.iter().any(|k| k == "bin"))
    }

    pub fn has_examples(&self) -> bool {
        self.targets
            .iter()
            .any(|t| t.kind.iter().any(|k| k == "example"))
    }

    /// Computes the set of features enabled on this package given Cargo feature flags,
    /// including `default` (unless `no_default_features`), `pkg/feat` prefixes, and
    /// transitive feature implications declared in `[features]`.
    pub fn resolved_enabled_features(
        &self,
        all_features: bool,
        no_default_features: bool,
        cli_features: &[String],
    ) -> HashSet<String> {
        let mut enabled = HashSet::new();
        let mut queue = VecDeque::new();

        if all_features {
            for feat in self.features.keys() {
                if enabled.insert(feat.clone()) {
                    queue.push_back(feat.clone());
                }
            }
        } else {
            if !no_default_features && self.features.contains_key("default") {
                enabled.insert("default".to_string());
                queue.push_back("default".to_string());
            }
            for raw in cli_features {
                for token in raw.split([',', ' ']).filter(|s| !s.is_empty()) {
                    let feat = if let Some((pkg, sub)) = token.split_once('/') {
                        if pkg == self.name { sub } else { continue }
                    } else {
                        token
                    };
                    if enabled.insert(feat.to_string()) {
                        queue.push_back(feat.to_string());
                    }
                }
            }
        }

        while let Some(cur) = queue.pop_front() {
            if let Some(deps) = self.features.get(&cur) {
                for dep in deps {
                    let local = dep
                        .strip_prefix("dep:")
                        .or_else(|| dep.split_once('/').map(|(p, _)| p))
                        .unwrap_or(dep);
                    if !local.is_empty() && enabled.insert(local.to_string()) {
                        queue.push_back(local.to_string());
                    }
                    if enabled.insert(dep.clone()) {
                        queue.push_back(dep.clone());
                    }
                }
            }
        }

        enabled
    }

    pub fn target_features_satisfied(
        &self,
        target: &TargetInfo,
        all_features: bool,
        no_default_features: bool,
        cli_features: &[String],
    ) -> bool {
        if target.required_features.is_empty() || all_features {
            return true;
        }
        let enabled = self.resolved_enabled_features(false, no_default_features, cli_features);
        target
            .required_features
            .iter()
            .all(|req| enabled.contains(req))
    }

    pub fn integration_tests(&self) -> Vec<&TargetInfo> {
        self.targets
            .iter()
            .filter(|t| t.kind.iter().any(|k| k == "test"))
            .collect()
    }

    /// Returns `[[example]]` targets marked `test = true` (which `cargo test` executes).
    pub fn testable_examples(&self) -> Vec<&TargetInfo> {
        self.targets
            .iter()
            .filter(|t| t.test && t.kind.iter().any(|k| k == "example"))
            .collect()
    }

    /// Reads `[[test]]` entries from `Cargo.toml` to detect `harness = false` targets.
    ///
    /// `cargo metadata --format-version 1` omits `harness = false` (`target.test` stays `true`),
    /// so parsing `Cargo.toml` directly catches custom harnesses including macro-generated `main()`.
    pub fn non_harness_test_names(&self) -> HashSet<String> {
        let Ok(raw) = fs::read_to_string(&self.manifest_path) else {
            return HashSet::new();
        };
        let Ok(doc) = raw.parse::<toml::Table>() else {
            return HashSet::new();
        };
        let Some(tests) = doc.get("test").and_then(|v| v.as_array()) else {
            return HashSet::new();
        };
        let mut out = HashSet::new();
        for entry in tests {
            let Some(tbl) = entry.as_table() else {
                continue;
            };
            if tbl.get("harness").and_then(|v| v.as_bool()) == Some(false)
                && let Some(name) = tbl.get("name").and_then(|v| v.as_str())
            {
                out.insert(name.to_string());
            }
        }
        out
    }
}

fn collect_package_crate_names(pkg: &PackageInfo, names: &mut HashSet<String>) {
    names.insert(pkg.name.replace('-', "_"));
    for target in &pkg.targets {
        if target.kind.iter().any(|k| {
            matches!(
                k.as_str(),
                "lib" | "rlib" | "dylib" | "cdylib" | "staticlib"
            )
        }) {
            names.insert(target.name.replace('-', "_"));
        }
    }
}

/// Simple `*` / `?` glob matcher matching Cargo's `--exclude` package pattern semantics.
pub fn glob_matches(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_idx: Option<usize> = None;
    let mut match_idx = 0usize;

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_idx = Some(pi);
            match_idx = ti;
            pi += 1;
        } else if let Some(si) = star_idx {
            pi = si + 1;
            match_idx += 1;
            ti = match_idx;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_workspace_metadata_and_identifies_targets() {
        let json = r#"{
            "workspace_root": "/repo/demo",
            "target_directory": "/repo/demo/target",
            "workspace_members": ["pkg-a 0.1.0"],
            "workspace_default_members": ["pkg-a 0.1.0"],
            "packages": [{
                "id": "pkg-a 0.1.0",
                "name": "pkg-a",
                "manifest_path": "/repo/demo/Cargo.toml",
                "edition": "2024",
                "targets": [
                    {"name": "pkg_a", "kind": ["lib"], "src_path": "/repo/demo/src/lib.rs", "edition": "2024", "test": true},
                    {"name": "alpha", "kind": ["test"], "src_path": "/repo/demo/tests/alpha.rs", "edition": "2024", "test": true},
                    {"name": "custom", "kind": ["test"], "src_path": "/repo/demo/tests/custom.rs", "edition": "2024", "test": false, "required-features": ["extra"]}
                ]
            }]
        }"#;

        let graph = WorkspaceGraph::from_json(json).expect("valid metadata json");
        assert_eq!(graph.display_name(), "demo");
        assert_eq!(graph.galv_dir(), PathBuf::from("/repo/demo/target/galv"));

        let pkgs = graph.selected_packages(&[], false).expect("select default");
        assert_eq!(pkgs.len(), 1);
        assert!(
            graph
                .selected_packages(&["nonexistent".into()], false)
                .is_err()
        );
        assert!(pkgs[0].has_lib());
        assert!(!pkgs[0].has_bins());
        let tests = pkgs[0].integration_tests();
        assert_eq!(tests.len(), 2);
        assert!(tests[0].test);
        assert!(!tests[1].test);
        assert_eq!(tests[1].required_features, vec!["extra"]);
    }

    #[test]
    fn hot_crate_names_computes_upward_closure_only() {
        let json = r#"{
            "workspace_root": "/repo/ws",
            "target_directory": "/repo/ws/target",
            "workspace_members": ["base 0.1.0", "mid 0.1.0", "top 0.1.0"],
            "workspace_default_members": ["top 0.1.0"],
            "packages": [
                {
                    "id": "base 0.1.0",
                    "name": "base",
                    "manifest_path": "/repo/ws/base/Cargo.toml",
                    "edition": "2024",
                    "targets": [{"name": "base", "kind": ["lib"], "src_path": "/repo/ws/base/src/lib.rs", "edition": "2024", "test": true}],
                    "dependencies": []
                },
                {
                    "id": "mid 0.1.0",
                    "name": "mid",
                    "manifest_path": "/repo/ws/mid/Cargo.toml",
                    "edition": "2024",
                    "targets": [{"name": "mid", "kind": ["lib"], "src_path": "/repo/ws/mid/src/lib.rs", "edition": "2024", "test": true}],
                    "dependencies": [{"name": "base", "path": "/repo/ws/base"}]
                },
                {
                    "id": "top 0.1.0",
                    "name": "top",
                    "manifest_path": "/repo/ws/top/Cargo.toml",
                    "edition": "2024",
                    "targets": [{"name": "top", "kind": ["lib"], "src_path": "/repo/ws/top/src/lib.rs", "edition": "2024", "test": true}],
                    "dependencies": [{"name": "mid", "path": "/repo/ws/mid"}]
                }
            ]
        }"#;
        let graph = WorkspaceGraph::from_json(json).expect("valid ws json");
        let selected: Vec<PackageInfo> = graph
            .selected_packages(&["mid".into()], false)
            .unwrap()
            .into_iter()
            .cloned()
            .collect();
        let hot = graph.hot_crate_names(&selected);
        assert!(hot.contains("mid"));
        assert!(hot.contains("top"));
        assert!(
            !hot.contains("base"),
            "upstream non-selected workspace dep must go into deps bundle, not hot_args"
        );
    }
}
