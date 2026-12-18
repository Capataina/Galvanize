use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use galv_core::{
    run_metrics::{TestCounts, TestOutcome, parse_libtest_identities},
    workspace_graph::{PackageInfo, TargetInfo},
};

use crate::{
    EngineError, EngineOptions,
    linker_timer::{WrapperShims, apply_linker_shim_env},
};

/// A compiled test executable (unit, standalone integration, or pass-synthesised binary)
/// ready to be executed by the engine.
#[derive(Debug, Clone)]
pub struct CompiledBinary {
    pub package_name: String,
    pub target_name: String,
    pub executable: PathBuf,
    pub manifest_dir: PathBuf,
    pub extra_env: BTreeMap<String, String>,
    pub is_harness: bool,
    /// For fused integration binaries, maps each synthesised module ident (`my_test`)
    /// back to its original Cargo test target name (`my-test`) for exact per-test identity parity.
    pub fused_mod_map: HashMap<String, String>,
}

pub fn cargo_base_cmd(
    opts: &EngineOptions,
    subcommand: &str,
    target_dir_override: Option<&Path>,
) -> Command {
    let mut cmd = Command::new("cargo");
    cmd.arg(subcommand).current_dir(&opts.cwd);
    if let Some(manifest) = &opts.manifest_path {
        cmd.arg("--manifest-path").arg(manifest);
    }
    if let Some(target_dir) = target_dir_override {
        cmd.env("CARGO_TARGET_DIR", target_dir);
    }
    if opts.all_features {
        cmd.arg("--all-features");
    }
    if opts.no_default_features {
        cmd.arg("--no-default-features");
    }
    if !opts.features.is_empty() {
        cmd.arg("--features").arg(opts.features.join(","));
    }
    cmd
}

pub fn apply_package_selection(cmd: &mut Command, opts: &EngineOptions, selected: &[&PackageInfo]) {
    if !opts.packages.is_empty() {
        for pkg in &opts.packages {
            cmd.arg("-p").arg(pkg);
        }
    } else if opts.all_workspace {
        cmd.arg("--workspace");
    } else {
        for pkg in selected {
            cmd.arg("-p").arg(&pkg.name);
        }
    }
}

pub fn target_features_satisfied(target: &TargetInfo, opts: &EngineOptions) -> bool {
    if target.required_features.is_empty() || opts.all_features {
        return true;
    }
    let enabled: HashSet<&str> = opts
        .features
        .iter()
        .flat_map(|f| f.split([',', ' ']))
        .filter(|s| !s.is_empty())
        .collect();
    target
        .required_features
        .iter()
        .all(|req| enabled.contains(req.as_str()))
}

pub fn compile_standalone_tests(
    opts: &EngineOptions,
    pkg: &PackageInfo,
    targets: &[TargetInfo],
    host_triple: &str,
    shims: &WrapperShims,
    linker_log: &Path,
    target_dir_override: Option<&Path>,
) -> Result<Vec<CompiledBinary>, EngineError> {
    if targets.is_empty() {
        return Ok(Vec::new());
    }

    let mut cmd = cargo_base_cmd(opts, "test", target_dir_override);
    cmd.arg("--no-run")
        .arg("--message-format=json")
        .arg("-p")
        .arg(&pkg.name);
    for t in targets {
        cmd.arg("--test").arg(&t.name);
    }
    apply_linker_shim_env(&mut cmd, shims, host_triple, Some(linker_log));

    let out = cmd.output()?;
    if !out.status.success() {
        return Err(EngineError::CargoFailed {
            status: out.status.code().unwrap_or(1),
            stderr: String::from_utf8_lossy(&out.stderr).to_string(),
        });
    }

    Ok(parse_compiled_binaries(&out.stdout, &[pkg], true))
}

pub fn parse_compiled_binaries(
    cargo_json_stdout: &[u8],
    packages: &[&PackageInfo],
    integration_only: bool,
) -> Vec<CompiledBinary> {
    let pkg_by_id: HashMap<&str, &PackageInfo> =
        packages.iter().map(|p| (p.id.as_str(), *p)).collect();
    let non_harness_by_pkg: HashMap<&str, HashSet<String>> = packages
        .iter()
        .map(|p| (p.id.as_str(), p.non_harness_test_names()))
        .collect();

    let mut bin_exes_by_pkg: HashMap<String, BTreeMap<String, String>> = HashMap::new();
    let mut test_bins: Vec<CompiledBinary> = Vec::new();

    let text = String::from_utf8_lossy(cargo_json_stdout);
    for line in text.lines() {
        let Ok(val) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if val.get("reason").and_then(|v| v.as_str()) != Some("compiler-artifact") {
            continue;
        }
        let Some(executable) = val.get("executable").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(pkg_id) = val.get("package_id").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(&pkg) = pkg_by_id.get(pkg_id) else {
            continue;
        };
        let target_name = val
            .pointer("/target/name")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown")
            .to_string();
        let is_test_profile = val
            .pointer("/profile/test")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let target_kinds: Vec<&str> = val
            .pointer("/target/kind")
            .and_then(|v| v.as_array())
            .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect())
            .unwrap_or_default();

        if !is_test_profile && target_kinds.contains(&"bin") {
            bin_exes_by_pkg.entry(pkg.id.clone()).or_default().insert(
                format!("CARGO_BIN_EXE_{target_name}"),
                executable.to_string(),
            );
            continue;
        }

        if is_test_profile {
            if integration_only && !target_kinds.contains(&"test") {
                continue;
            }
            let meta_harness = val
                .pointer("/target/test")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let manifest_non_harness = non_harness_by_pkg
                .get(pkg.id.as_str())
                .is_some_and(|set| set.contains(&target_name));
            let is_harness = meta_harness && !manifest_non_harness;
            test_bins.push(CompiledBinary {
                package_name: pkg.name.clone(),
                target_name,
                executable: PathBuf::from(executable),
                manifest_dir: pkg.manifest_dir().to_path_buf(),
                extra_env: BTreeMap::new(),
                is_harness,
                fused_mod_map: HashMap::new(),
            });
        }
    }

    for bin in &mut test_bins {
        if let Some(pkg) = packages.iter().find(|p| p.name == bin.package_name)
            && let Some(env_map) = bin_exes_by_pkg.get(&pkg.id)
        {
            bin.extra_env.extend(env_map.clone());
        }
    }

    test_bins
}

pub fn execute_binaries(
    binaries: &[CompiledBinary],
    test_args: &[String],
) -> Result<(TestCounts, BTreeMap<String, TestOutcome>, i32, String), EngineError> {
    let mut total_counts = TestCounts::default();
    let mut identities = BTreeMap::new();
    let mut exit_code = 0i32;
    let mut failure_output = String::new();

    for bin in binaries {
        let mut cmd = Command::new(&bin.executable);
        cmd.current_dir(&bin.manifest_dir)
            .env("CARGO_MANIFEST_DIR", &bin.manifest_dir)
            .env("CARGO_PKG_NAME", &bin.package_name);
        for (k, v) in &bin.extra_env {
            cmd.env(k, v);
        }
        if bin.is_harness {
            cmd.args(test_args);
        }

        let out = cmd.output()?;
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);

        if bin.is_harness {
            total_counts.add(TestCounts::parse_libtest_output(&stdout));
            let bin_ids = parse_libtest_identities(&stdout, |raw_name| {
                if !bin.fused_mod_map.is_empty()
                    && let Some((mod_ident, rest)) = raw_name.split_once("::")
                    && let Some(orig_target) = bin.fused_mod_map.get(mod_ident)
                {
                    return format!("{}::{}::{}", bin.package_name, orig_target, rest);
                }
                format!("{}::{}::{}", bin.package_name, bin.target_name, raw_name)
            });
            identities.extend(bin_ids);
        }

        if !out.status.success() {
            if exit_code == 0 {
                exit_code = out.status.code().unwrap_or(101);
            }
            failure_output.push_str(&format!(
                "--- failed: {}::{} ---\n",
                bin.package_name, bin.target_name
            ));
            if !stdout.trim().is_empty() {
                failure_output.push_str(&stdout);
                if !stdout.ends_with('\n') {
                    failure_output.push('\n');
                }
            }
            if !stderr.trim().is_empty() {
                failure_output.push_str(&stderr);
                if !stderr.ends_with('\n') {
                    failure_output.push('\n');
                }
            }
        }
    }

    Ok((total_counts, identities, exit_code, failure_output))
}

#[allow(clippy::too_many_arguments)]
pub fn run_doctests(
    opts: &EngineOptions,
    selected: &[&PackageInfo],
    host_triple: &str,
    shims: &WrapperShims,
    target_dir_override: Option<&Path>,
    counts: &mut TestCounts,
    identities: &mut BTreeMap<String, TestOutcome>,
    exit_code: &mut i32,
    failure_output: &mut String,
) -> Result<(), EngineError> {
    let lib_pkgs: Vec<&PackageInfo> = selected.iter().copied().filter(|p| p.has_lib()).collect();
    if lib_pkgs.is_empty() {
        return Ok(());
    }

    let mut cmd = cargo_base_cmd(opts, "test", target_dir_override);
    cmd.arg("--doc");
    for pkg in &lib_pkgs {
        cmd.arg("-p").arg(&pkg.name);
    }
    // Preserve identical linker shim path (unlogged) so `cargo test --doc` never flips
    // Cargo's proc-macro/build-script linker fingerprint between benchmark phases.
    apply_linker_shim_env(&mut cmd, shims, host_triple, None);
    if !opts.test_args.is_empty() {
        cmd.arg("--").args(&opts.test_args);
    }

    let out = cmd.output()?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    counts.add(TestCounts::parse_libtest_output(&stdout));
    identities.extend(parse_libtest_identities(&stdout, |raw_name| {
        format!("doctest::{raw_name}")
    }));

    if !out.status.success() {
        if *exit_code == 0 {
            *exit_code = out.status.code().unwrap_or(101);
        }
        failure_output.push_str("--- failed: doctests ---\n");
        if !stdout.trim().is_empty() {
            failure_output.push_str(&stdout);
        }
        if !stderr.trim().is_empty() {
            failure_output.push_str(&stderr);
        }
    }
    Ok(())
}

pub fn warm_workspace_deps(
    opts: &EngineOptions,
    selected: &[&PackageInfo],
    host_triple: &str,
    shims: &WrapperShims,
    target_dir_override: Option<&Path>,
) -> Result<(), EngineError> {
    for pkg in selected {
        if !pkg.has_lib() && !pkg.has_bins() {
            continue;
        }
        let mut cmd = cargo_base_cmd(opts, "test", target_dir_override);
        cmd.arg("--no-run").arg("-p").arg(&pkg.name);
        if pkg.has_lib() {
            cmd.arg("--lib");
        }
        if pkg.has_bins() {
            cmd.arg("--bins");
        }
        apply_linker_shim_env(&mut cmd, shims, host_triple, None);
        let out = cmd.output()?;
        if !out.status.success() {
            return Err(EngineError::CargoFailed {
                status: out.status.code().unwrap_or(1),
                stderr: String::from_utf8_lossy(&out.stderr).to_string(),
            });
        }
    }
    Ok(())
}

pub fn clean_selected_packages(
    opts: &EngineOptions,
    selected: &[&PackageInfo],
    target_dir_override: Option<&Path>,
) -> Result<(), EngineError> {
    for pkg in selected {
        let mut cmd = Command::new("cargo");
        cmd.arg("clean")
            .arg("-p")
            .arg(&pkg.name)
            .current_dir(&opts.cwd);
        if let Some(manifest) = &opts.manifest_path {
            cmd.arg("--manifest-path").arg(manifest);
        }
        if let Some(target_dir) = target_dir_override {
            cmd.env("CARGO_TARGET_DIR", target_dir);
        }
        let out = cmd.output()?;
        if !out.status.success() {
            return Err(EngineError::CargoFailed {
                status: out.status.code().unwrap_or(1),
                stderr: String::from_utf8_lossy(&out.stderr).to_string(),
            });
        }
    }
    Ok(())
}
