use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::Path;
use std::process::Command;

use galv_core::workspace_graph::{PackageInfo, TargetInfo};
use galv_engine::{
    EngineError, EngineOptions,
    cargo_exec::{CompiledBinary, cargo_base_cmd, compile_standalone_tests},
    linker_timer::{
        CapturedRustcInvocation, ENV_CAPTURE_OUT, ENV_LINKER_LOG, ENV_REAL_LINKER, PROBE_CFG_NAME,
        WrapperShims, apply_linker_shim_env, linker_env_var_name,
    },
};

use super::{
    shadow_harness_gen::{sanitize_slug, synthesise_fused_root},
    test_target_audit::{IsolatedTestTarget, PackageFusePlan},
};

#[allow(clippy::too_many_arguments)]
pub fn build_fused_package_binaries(
    opts: &EngineOptions,
    plan: &mut PackageFusePlan,
    run_dir: &Path,
    bins_dir: &Path,
    linker_log: &Path,
    host_triple: &str,
    shims: &WrapperShims,
    target_dir_override: Option<&Path>,
    notes: &mut Vec<String>,
) -> Result<Vec<CompiledBinary>, EngineError> {
    let pkg = &plan.package;
    let carrier = plan.fusable[0].clone();
    let capture_path = run_dir.join(format!("capture_{}.json", sanitize_slug(&pkg.name)));

    let captured = capture_carrier_invocation(
        opts,
        pkg,
        &carrier,
        &capture_path,
        host_triple,
        shims,
        target_dir_override,
    )?;

    let mut result_bins = Vec::new();
    let mut attempt = 0usize;

    loop {
        attempt += 1;
        let synth = synthesise_fused_root(run_dir, &pkg.name, &plan.fusable)?;
        let fused_bin_path = bins_dir.join(format!("{}_fused", sanitize_slug(&pkg.name)));
        let _ = fs::remove_file(&fused_bin_path);

        let (rewritten, captured_linker) = rewrite_rustc_args(
            &captured,
            &carrier.src_path,
            &synth.root_rs,
            &fused_bin_path,
            &pkg.name,
            &shims.linker_shim,
        );

        let real_linker = captured_linker
            .filter(|l| Path::new(l) != shims.linker_shim)
            .or_else(|| env::var(linker_env_var_name(host_triple)).ok())
            .unwrap_or_else(|| "cc".to_string());

        let mut cmd = Command::new(&captured.rustc);
        cmd.args(&rewritten)
            .current_dir(&captured.cwd)
            .env_clear()
            .envs(&captured.env)
            .env(ENV_LINKER_LOG, linker_log)
            .env(ENV_REAL_LINKER, real_linker);

        let out = cmd.output()?;
        if out.status.success() {
            let mut runtime_env = BTreeMap::new();
            for (k, v) in &captured.env {
                if k.starts_with("CARGO_") || k == "OUT_DIR" {
                    runtime_env.insert(k.clone(), v.clone());
                }
            }
            result_bins.push(CompiledBinary {
                package_name: pkg.name.clone(),
                target_name: format!("{}::fused({})", pkg.name, plan.fusable.len()),
                executable: fused_bin_path,
                manifest_dir: pkg.manifest_dir().to_path_buf(),
                extra_env: runtime_env,
                is_harness: true,
            });
            return Ok(result_bins);
        }

        let stderr = String::from_utf8_lossy(&out.stderr).to_string();

        // Fail-closed targeted isolation retry: if rustc points at specific fused files,
        // move those files to standalone and retry fusion once for the remaining files.
        if attempt == 1 {
            let offending = find_offending_targets(&stderr, &plan.fusable);
            if !offending.is_empty() && plan.fusable.len().saturating_sub(offending.len()) >= 2 {
                let mut moved = Vec::new();
                plan.fusable.retain(|t| {
                    if offending.contains(&t.name) {
                        moved.push(t.clone());
                        false
                    } else {
                        true
                    }
                });
                notes.push(format!(
                    "{}: kept {} standalone after fusion compile conflict, retrying remaining {}",
                    pkg.name,
                    offending.join(", "),
                    plan.fusable.len()
                ));
                let standalone_bins = compile_standalone_tests(
                    opts,
                    pkg,
                    &moved,
                    host_triple,
                    shims,
                    linker_log,
                    target_dir_override,
                )?;
                result_bins.extend(standalone_bins);
                for target in moved {
                    plan.isolated.push(IsolatedTestTarget {
                        target,
                        reason: "fusion compile fallback".to_string(),
                    });
                }
                continue;
            }
        }

        return Err(EngineError::RustcFailed {
            status: out.status.code().unwrap_or(1),
            stderr,
        });
    }
}

fn find_offending_targets(stderr: &str, fusable: &[TargetInfo]) -> Vec<String> {
    let mut offending = Vec::new();
    for target in fusable {
        let full = target.src_path.to_string_lossy();
        let file_name = target
            .src_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("");
        if stderr.contains(full.as_ref())
            || (!file_name.is_empty() && stderr.contains(&format!("tests/{file_name}")))
        {
            offending.push(target.name.clone());
        }
    }
    offending
}

fn capture_carrier_invocation(
    opts: &EngineOptions,
    pkg: &PackageInfo,
    carrier: &TargetInfo,
    capture_path: &Path,
    host_triple: &str,
    shims: &WrapperShims,
    target_dir_override: Option<&Path>,
) -> Result<CapturedRustcInvocation, EngineError> {
    let _ = fs::remove_file(capture_path);

    let mut cmd = cargo_base_cmd(opts, "rustc", target_dir_override);
    cmd.arg("-p")
        .arg(&pkg.name)
        .arg("--test")
        .arg(&carrier.name)
        .arg("--")
        .arg("--cfg")
        .arg(PROBE_CFG_NAME)
        .env("RUSTC_WORKSPACE_WRAPPER", &shims.rustc_shim)
        .env(ENV_CAPTURE_OUT, capture_path);
    apply_linker_shim_env(&mut cmd, shims, host_triple, None);

    let out = cmd.output()?;
    if capture_path.is_file() {
        let raw = fs::read_to_string(capture_path)?;
        let _ = fs::remove_file(capture_path);
        let captured: CapturedRustcInvocation = serde_json::from_str(&raw)?;
        return Ok(captured);
    }

    Err(EngineError::CaptureFailed {
        package: pkg.name.clone(),
        target: carrier.name.clone(),
        detail: String::from_utf8_lossy(&out.stderr).trim().to_string(),
    })
}

fn rewrite_rustc_args(
    captured: &CapturedRustcInvocation,
    carrier_src: &Path,
    fused_root: &Path,
    fused_bin: &Path,
    pkg_name: &str,
    linker_shim: &Path,
) -> (Vec<String>, Option<String>) {
    let carrier_canon = fs::canonicalize(carrier_src).unwrap_or_else(|_| carrier_src.to_path_buf());
    let fused_crate_name = format!("{}_galv_fused", sanitize_slug(pkg_name).replace('-', "_"));

    let mut out = Vec::with_capacity(captured.args.len() + 6);
    let mut i = 0;
    let mut replaced_source = false;
    let mut captured_linker: Option<String> = None;

    while i < captured.args.len() {
        let arg = &captured.args[i];

        if arg == "--crate-name" && i + 1 < captured.args.len() {
            out.push("--crate-name".to_string());
            out.push(fused_crate_name.clone());
            i += 2;
            continue;
        }

        if arg == "--out-dir" && i + 1 < captured.args.len() {
            i += 2;
            continue;
        }

        if arg == "-o" && i + 1 < captured.args.len() {
            i += 2;
            continue;
        }

        if arg.starts_with("--emit=") {
            out.push("--emit=link".to_string());
            i += 1;
            continue;
        }

        if arg == "-C" && i + 1 < captured.args.len() {
            let val = &captured.args[i + 1];
            if let Some(linker) = val.strip_prefix("linker=") {
                captured_linker = Some(linker.to_string());
                i += 2;
                continue;
            }
            if val.starts_with("extra-filename=") || val.starts_with("metadata=") {
                i += 2;
                continue;
            }
        }

        if let Some(rest) = arg.strip_prefix("-C") {
            if let Some(linker) = rest.strip_prefix("linker=") {
                captured_linker = Some(linker.to_string());
                i += 1;
                continue;
            }
            if rest.starts_with("extra-filename=") || rest.starts_with("metadata=") {
                i += 1;
                continue;
            }
        }

        if !replaced_source && is_matching_source_path(arg, &captured.cwd, &carrier_canon) {
            out.push(fused_root.to_string_lossy().to_string());
            replaced_source = true;
            i += 1;
            continue;
        }

        out.push(arg.clone());
        i += 1;
    }

    if !replaced_source {
        out.push(fused_root.to_string_lossy().to_string());
    }

    out.push("-o".to_string());
    out.push(fused_bin.to_string_lossy().to_string());
    out.push("-C".to_string());
    out.push(format!("linker={}", linker_shim.display()));
    (out, captured_linker)
}

fn is_matching_source_path(arg: &str, cwd: &Path, carrier_canon: &Path) -> bool {
    if !arg.ends_with(".rs") {
        return false;
    }
    let p = Path::new(arg);
    let candidate = if p.is_absolute() {
        p.to_path_buf()
    } else {
        cwd.join(p)
    };
    let canon = fs::canonicalize(&candidate).unwrap_or(candidate);
    canon == carrier_canon
}
