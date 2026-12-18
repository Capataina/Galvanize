use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use galv_core::workspace_graph::{PackageInfo, TargetInfo};
use syn::{
    Attribute, Item, Path as SynPath, UseTree,
    visit::{self, Visit},
};

/// Crate-root-only inner attributes that cannot legally live inside a fused submodule.
const CRATE_ONLY_INNER_ATTRS: &[&str] = &[
    "no_std",
    "no_core",
    "no_main",
    "feature",
    "recursion_limit",
    "type_length_limit",
    "windows_subsystem",
    "crate_type",
    "crate_name",
    "macro_use",
    "register_tool",
    "proc_macro",
];

/// Item attributes that affect global symbols, allocators, or crate-root macro namespaces
/// and therefore collide when multiple integration test files share one binary.
const GLOBAL_COLLISION_ATTRS: &[&str] = &[
    "global_allocator",
    "panic_handler",
    "no_mangle",
    "export_name",
    "link_section",
    "macro_export",
];

/// Function names whose invocation mutates process-wide state (`env` / `cwd`), which is
/// unsafe to run concurrently inside a single fused binary alongside sibling test files.
const PROCESS_GLOBAL_MUTATORS: &[&str] = &["set_var", "remove_var", "set_current_dir"];

#[derive(Debug, Clone)]
pub struct IsolatedTestTarget {
    pub target: TargetInfo,
    pub reason: String,
}

#[derive(Debug, Clone)]
pub struct PackageFusePlan {
    pub package: PackageInfo,
    pub fusable: Vec<TargetInfo>,
    pub isolated: Vec<IsolatedTestTarget>,
}

impl PackageFusePlan {
    pub fn total_integration_tests(&self) -> usize {
        self.fusable.len() + self.isolated.len()
    }

    /// Fusion only saves link steps when at least 2 compatible integration tests exist.
    pub fn needs_fusion(&self) -> bool {
        self.fusable.len() >= 2
    }
}

/// Inspects metadata and ASTs of every `tests/*.rs` target in `pkg` and partitions them
/// into `fusable` vs. `isolated` (fail-closed on any incompatibility or parse error).
pub fn audit_package_tests(pkg: &PackageInfo, exclude_list: &[String]) -> PackageFusePlan {
    let mut fusable = Vec::new();
    let mut isolated = Vec::new();
    let non_harness = pkg.non_harness_test_names();

    for target in pkg.integration_tests() {
        match audit_single_target(pkg, target, exclude_list, &non_harness) {
            Ok(()) => fusable.push(target.clone()),
            Err(reason) => isolated.push(IsolatedTestTarget {
                target: target.clone(),
                reason,
            }),
        }
    }

    // Sort deterministically so generated fused_tests.rs is stable across runs.
    fusable.sort_by(|a, b| a.name.cmp(&b.name));
    isolated.sort_by(|a, b| a.target.name.cmp(&b.target.name));

    PackageFusePlan {
        package: pkg.clone(),
        fusable,
        isolated,
    }
}

fn audit_single_target(
    pkg: &PackageInfo,
    target: &TargetInfo,
    exclude_list: &[String],
    non_harness: &HashSet<String>,
) -> Result<(), String> {
    if exclude_list.iter().any(|ex| ex == &target.name) {
        return Err("excluded in galv.toml".to_string());
    }

    if !target.test || non_harness.contains(&target.name) {
        return Err("custom test harness".to_string());
    }

    if !target.required_features.is_empty() {
        return Err(format!(
            "requires feature {}",
            target.required_features.join(", ")
        ));
    }

    if target.edition != pkg.edition {
        return Err(format!(
            "edition {} differs from crate ({})",
            target.edition, pkg.edition
        ));
    }

    let mut visited_files = HashSet::new();
    audit_source_file(&target.src_path, true, &mut visited_files)
}

fn audit_source_file(
    path: &Path,
    is_root_file: bool,
    visited: &mut HashSet<PathBuf>,
) -> Result<(), String> {
    let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if !visited.insert(canonical) {
        return Ok(());
    }

    let source = fs::read_to_string(path).map_err(|e| format!("unreadable source ({e})"))?;
    let ast = syn::parse_file(&source).map_err(|_| "syntax parse failed".to_string())?;

    if is_root_file {
        for attr in &ast.attrs {
            if let Some(ident) = attr_root_ident(attr)
                && CRATE_ONLY_INNER_ATTRS.contains(&ident.as_str())
            {
                return Err(format!("crate-level #![{ident}]"));
            }
        }

        for item in &ast.items {
            match item {
                Item::Fn(func) if func.sig.ident == "main" => {
                    return Err("defines fn main()".to_string());
                }
                Item::ExternCrate(ext)
                    if ext
                        .attrs
                        .iter()
                        .any(|a| attr_root_ident(a).as_deref() == Some("macro_use")) =>
                {
                    return Err("#[macro_use] extern crate".to_string());
                }
                _ => {}
            }
        }
    }

    let mut visitor = CompatibilityVisitor::default();
    visitor.visit_file(&ast);

    if let Some(reason) = visitor.incompatibility {
        return Err(reason);
    }

    // Recursively inspect sibling helper modules (e.g. `mod common;`) so a `crate::`
    // path or process-global mutation hidden inside a helper doesn't break fusion.
    if let Some(parent_dir) = path.parent() {
        for submod_name in visitor.external_mods {
            if let Some(submod_path) = resolve_external_mod(parent_dir, &submod_name) {
                audit_source_file(&submod_path, false, visited)?;
            }
        }
    }

    Ok(())
}

fn resolve_external_mod(base_dir: &Path, mod_name: &str) -> Option<PathBuf> {
    let flat = base_dir.join(format!("{mod_name}.rs"));
    if flat.is_file() {
        return Some(flat);
    }
    let nested = base_dir.join(mod_name).join("mod.rs");
    if nested.is_file() {
        return Some(nested);
    }
    None
}

fn attr_root_ident(attr: &Attribute) -> Option<String> {
    attr.path()
        .segments
        .first()
        .map(|seg| seg.ident.to_string())
}

#[derive(Default)]
struct CompatibilityVisitor {
    incompatibility: Option<String>,
    external_mods: Vec<String>,
}

impl CompatibilityVisitor {
    fn reject(&mut self, reason: impl Into<String>) {
        if self.incompatibility.is_none() {
            self.incompatibility = Some(reason.into());
        }
    }

    fn check_attrs(&mut self, attrs: &[Attribute]) {
        for attr in attrs {
            if let Some(ident) = attr_root_ident(attr)
                && GLOBAL_COLLISION_ATTRS.contains(&ident.as_str())
            {
                self.reject(format_collision_attr_reason(&ident));
                return;
            }
        }
    }
}

fn format_collision_attr_reason(ident: &str) -> String {
    match ident {
        "global_allocator" => "sets global allocator".to_string(),
        "panic_handler" => "sets panic handler".to_string(),
        other => format!("uses #[{other}]"),
    }
}

impl<'ast> Visit<'ast> for CompatibilityVisitor {
    fn visit_attribute(&mut self, attr: &'ast Attribute) {
        if self.incompatibility.is_some() {
            return;
        }
        if let Some(ident) = attr_root_ident(attr)
            && GLOBAL_COLLISION_ATTRS.contains(&ident.as_str())
        {
            self.reject(format_collision_attr_reason(&ident));
            return;
        }
        visit::visit_attribute(self, attr);
    }

    fn visit_item_mod(&mut self, item_mod: &'ast syn::ItemMod) {
        if self.incompatibility.is_some() {
            return;
        }
        self.check_attrs(&item_mod.attrs);
        if item_mod.content.is_none() {
            let has_path_attr = item_mod
                .attrs
                .iter()
                .any(|a| attr_root_ident(a).as_deref() == Some("path"));
            if !has_path_attr {
                self.external_mods.push(item_mod.ident.to_string());
            }
        }
        visit::visit_item_mod(self, item_mod);
    }

    fn visit_use_tree(&mut self, tree: &'ast UseTree) {
        if self.incompatibility.is_some() {
            return;
        }
        if let UseTree::Path(use_path) = tree
            && use_path.ident == "crate"
        {
            self.reject("uses crate:: imports");
            return;
        }
        visit::visit_use_tree(self, tree);
    }

    fn visit_path(&mut self, path: &'ast SynPath) {
        if self.incompatibility.is_some() {
            return;
        }
        if let Some(first) = path.segments.first()
            && first.ident == "crate"
        {
            self.reject("uses crate:: imports");
            return;
        }
        if let Some(last) = path.segments.last() {
            let name = last.ident.to_string();
            if PROCESS_GLOBAL_MUTATORS.contains(&name.as_str()) {
                let is_env_or_fs_like = path.segments.len() == 1
                    || path
                        .segments
                        .iter()
                        .any(|s| matches!(s.ident.to_string().as_str(), "env" | "std"));
                if is_env_or_fs_like {
                    self.reject(format!("mutates process env/cwd ({name})"));
                    return;
                }
            }
        }
        visit::visit_path(self, path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn make_pkg(dir: &Path, targets: Vec<TargetInfo>) -> PackageInfo {
        PackageInfo {
            id: "demo 0.1.0".into(),
            name: "demo".into(),
            manifest_path: dir.join("Cargo.toml"),
            edition: "2024".into(),
            targets,
        }
    }

    fn test_target(name: &str, src: PathBuf, harness: bool) -> TargetInfo {
        TargetInfo {
            name: name.into(),
            kind: vec!["test".into()],
            src_path: src,
            edition: "2024".into(),
            test: harness,
            required_features: vec![],
        }
    }

    #[test]
    fn classifies_fusable_and_incompatible_integration_tests() {
        let tmp = TempDir::new().unwrap();
        let tests_dir = tmp.path().join("tests");
        fs::create_dir_all(tests_dir.join("common")).unwrap();
        fs::write(
            tests_dir.join("common/mod.rs"),
            "pub fn helper() -> usize { 42 }\n",
        )
        .unwrap();

        let ok_a = tests_dir.join("ok_a.rs");
        fs::write(
            &ok_a,
            "#![allow(dead_code)]\nmod common;\n#[test] fn a() { assert_eq!(common::helper(), 42); }\n",
        )
        .unwrap();

        let ok_b = tests_dir.join("ok_b.rs");
        fs::write(
            &ok_b,
            "#![cfg(not(target_os = \"plan9\"))]\n#[test] fn b() {}\n",
        )
        .unwrap();

        let no_std_file = tests_dir.join("nostd.rs");
        fs::write(&no_std_file, "#![no_std]\n#[test] fn n() {}\n").unwrap();

        let alloc_file = tests_dir.join("alloc.rs");
        fs::write(
            &alloc_file,
            "#[global_allocator]\nstatic A: std::alloc::System = std::alloc::System;\n#[test] fn a() {}\n",
        )
        .unwrap();

        let crate_path_file = tests_dir.join("crate_path.rs");
        fs::write(
            &crate_path_file,
            "mod common;\nuse crate::common::helper;\n#[test] fn c() { let _ = helper(); }\n",
        )
        .unwrap();

        let env_mut_file = tests_dir.join("env_mut.rs");
        fs::write(
            &env_mut_file,
            "#[test] fn e() { unsafe { std::env::set_var(\"K\", \"V\"); } }\n",
        )
        .unwrap();

        let custom_harness = tests_dir.join("custom.rs");
        fs::write(&custom_harness, "fn main() {}\n").unwrap();

        let pkg = make_pkg(
            tmp.path(),
            vec![
                test_target("ok_a", ok_a, true),
                test_target("ok_b", ok_b, true),
                test_target("nostd", no_std_file, true),
                test_target("alloc", alloc_file, true),
                test_target("crate_path", crate_path_file, true),
                test_target("env_mut", env_mut_file, true),
                test_target("custom", custom_harness, false),
            ],
        );

        let plan = audit_package_tests(&pkg, &[]);
        let fusable_names: Vec<_> = plan.fusable.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(fusable_names, vec!["ok_a", "ok_b"]);
        assert!(plan.needs_fusion());

        let isolated_map: std::collections::HashMap<_, _> = plan
            .isolated
            .iter()
            .map(|i| (i.target.name.as_str(), i.reason.as_str()))
            .collect();
        assert!(isolated_map["nostd"].contains("no_std"));
        assert!(isolated_map["alloc"].contains("global allocator"));
        assert!(isolated_map["crate_path"].contains("crate::"));
        assert!(isolated_map["env_mut"].contains("set_var"));
        assert_eq!(isolated_map["custom"], "custom test harness");
    }
}
