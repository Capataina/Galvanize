use std::collections::HashSet;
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
pub struct PackageInfo {
    pub id: String,
    pub name: String,
    pub manifest_path: PathBuf,
    pub edition: String,
    pub targets: Vec<TargetInfo>,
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

impl WorkspaceGraph {
    /// Runs `cargo metadata --format-version 1 --no-deps` in `cwd` (or against `manifest_path`).
    pub fn load(cwd: &Path, manifest_path: Option<&Path>) -> Result<Self, CoreError> {
        let mut cmd = Command::new("cargo");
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

    /// Returns workspace packages selected by optional `-p <pkg>` filter;
    /// when `filter` is empty, returns workspace members (default members if present).
    ///
    /// Rejects any unmatched `-p` specification loudly to prevent silent empty runs.
    pub fn selected_packages(
        &self,
        filter: &[String],
        all_workspace: bool,
    ) -> Result<Vec<&PackageInfo>, CoreError> {
        if !filter.is_empty() {
            let mut matched = Vec::new();
            for wanted in filter {
                let pkg = self
                    .packages
                    .iter()
                    .find(|p| self.workspace_members.contains(&p.id) && &p.name == wanted)
                    .ok_or_else(|| CoreError::UnknownPackage(wanted.clone()))?;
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
            .filter(|p| member_ids.contains(&p.id))
            .collect())
    }
}

impl PackageInfo {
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

    pub fn integration_tests(&self) -> Vec<&TargetInfo> {
        self.targets
            .iter()
            .filter(|t| t.kind.iter().any(|k| k == "test"))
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
}
