use std::collections::{BTreeMap, HashMap};
use std::env;
use std::fs;
use std::path::Path;
use std::process::Command;

use galv_core::workspace_graph::{PackageInfo, TargetInfo};
use galv_engine::{
    EngineError, EngineOptions, ZeroLinkEnv,
    artifact_cache::{
        CacheSlot, check_cache_hit_and_pin, commit_cache_slot, extract_extern_artifact_paths,
        sha256_hex,
    },
    cargo_exec::{CompiledBinary, cargo_base_cmd, compile_standalone_tests},
    linker_timer::{
        CapturedRustcInvocation, ENV_LINKER_LOG, ENV_REAL_LINKER, PROBE_PRINT_ARG, WrapperShims,
        append_linker_timing_record, apply_linker_shim_env, apply_zero_link_env,
        inherited_clean_env, linker_env_var_name, parse_cargo_vv_rustc_line, supports_linker_shim,
    },
};

use super::shadow_harness_gen::{sanitize_slug, synthesise_fused_shard};

pub struct ShardBuildResult {
    pub binaries: Vec<CompiledBinary>,
    pub isolated_targets: Vec<TargetInfo>,
    pub cache_hit: bool,
}

/// Captures exact `rustc` invocation for `carrier` once per package (either reusing
/// Stage 2's unified multi-package capture or running a zero-link `-vv -- --print=crate-name`
/// probe for single-package runs).
#[allow(clippy::too_many_arguments)]
pub fn resolve_carrier_invocation(
    opts: &EngineOptions,
    workspace_root: &Path,
    pkg: &PackageInfo,
    carrier: &TargetInfo,
    pre_captured: Option<&CapturedRustcInvocation>,
    host_triple: &str,
    shims: &WrapperShims,
    target_dir_override: Option<&Path>,
) -> Result<CapturedRustcInvocation, EngineError> {
    if let Some(cap) = pre_captured {
        return Ok(cap.clone());
    }
    capture_carrier_invocation(
        opts,
        workspace_root,
        pkg,
        carrier,
        host_triple,
        shims,
        target_dir_override,
    )
}

/// Compiles one fused shard (with per-shard `-C incremental` and 1-slot `--emit=dep-info`
/// warm cache under `<effective_galv_dir>/cache/`), failing closed via targeted isolation
/// if a specific test file triggers a compile conflict.
#[allow(clippy::too_many_arguments)]
pub fn build_fused_shard_binaries(
    opts: &EngineOptions,
    all_selected: &[&PackageInfo],
    pkg: &PackageInfo,
    shard_targets: &mut Vec<TargetInfo>,
    shard_idx: usize,
    total_shards: usize,
    carrier: &TargetInfo,
    captured: &CapturedRustcInvocation,
    effective_galv_dir: &Path,
    run_dir: &Path,
    bins_dir: &Path,
    linker_log: &Path,
    host_triple: &str,
    shims: &WrapperShims,
    target_dir_override: Option<&Path>,
    zero_link_env: Option<&ZeroLinkEnv>,
    notes: &mut Vec<String>,
) -> Result<ShardBuildResult, EngineError> {
    let pkg_slug = sanitize_slug(&pkg.name);
    let cache_dir = effective_galv_dir.join("cache");
    let inc_dir = effective_galv_dir
        .join("inc")
        .join(format!("{pkg_slug}-s{shard_idx}"));

    let mut result_bins = Vec::new();
    let mut isolated_targets = Vec::new();
    let mut attempt = 0usize;

    loop {
        attempt += 1;
        // Generate shadow root inside this run's private `run_dir` so concurrent overlapping
        // `galv` processes never clobber each other's generated source while `rustc` reads it.
        let synth = synthesise_fused_shard(run_dir, &pkg.name, Some(shard_idx), shard_targets)?;
        let (base_args, captured_linker) = rewrite_rustc_base_args(
            captured,
            &carrier.src_path,
            &synth.root_rs,
            &pkg.name,
            shard_idx,
        );

        let mut merged_env = inherited_clean_env();
        merged_env.extend(captured.env.clone());

        let fingerprint = compute_shard_fingerprint(
            captured,
            &base_args,
            &synth.root_rs,
            &synth.source,
            zero_link_env,
        );
        let slot = CacheSlot::for_shard(&cache_dir, &pkg_slug, shard_idx, &fingerprint);
        let exe_ext = env::consts::EXE_SUFFIX;
        let run_bin_path = bins_dir.join(format!("{pkg_slug}-s{shard_idx}-a{attempt}{exe_ext}"));
        let tmp_dep_path = bins_dir.join(format!("{pkg_slug}-s{shard_idx}-a{attempt}.d"));

        if !opts.no_cache
            && let Some(meta) =
                check_cache_hit_and_pin(&slot, &fingerprint, &merged_env, &run_bin_path)
        {
            result_bins.push(CompiledBinary {
                package_name: pkg.name.clone(),
                target_name: meta.target_name,
                target_kind: "test".to_string(),
                executable: run_bin_path,
                manifest_dir: pkg.manifest_dir().to_path_buf(),
                extra_env: meta.runtime_env,
                is_harness: true,
                is_integration_test: true,
                fused_mod_map: meta.fused_mod_map,
                fused_targets: if meta.fused_targets.is_empty() {
                    shard_targets.clone()
                } else {
                    meta.fused_targets
                },
            });
            return Ok(ShardBuildResult {
                binaries: result_bins,
                isolated_targets,
                cache_hit: true,
            });
        }

        let _ = fs::remove_file(&run_bin_path);
        let _ = fs::remove_file(&tmp_dep_path);
        let _ = fs::create_dir_all(&inc_dir);

        let extra_extern_deps = extract_extern_artifact_paths(&base_args, &captured.cwd);
        let mut args = base_args;
        args.push(format!("--emit=dep-info={},link", tmp_dep_path.display()));
        args.push("-o".to_string());
        args.push(run_bin_path.to_string_lossy().to_string());
        args.push("-C".to_string());
        args.push(format!("incremental={}", inc_dir.display()));
        let use_shim = supports_linker_shim(host_triple);
        if use_shim {
            args.push("-C".to_string());
            args.push(format!("linker={}", shims.linker_shim.display()));
        } else if let Some(ref orig_linker) = captured_linker
            && Path::new(orig_linker) != shims.linker_shim
        {
            args.push("-C".to_string());
            args.push(format!("linker={orig_linker}"));
        }

        let mut cmd = Command::new(&captured.rustc);
        cmd.args(&args)
            .current_dir(&captured.cwd)
            .env_clear()
            .envs(&merged_env);
        if use_shim {
            let real_linker = captured_linker
                .filter(|l| Path::new(l) != shims.linker_shim)
                .or_else(|| env::var(linker_env_var_name(host_triple)).ok())
                .unwrap_or_else(|| "cc".to_string());
            cmd.env(ENV_LINKER_LOG, linker_log)
                .env(ENV_REAL_LINKER, real_linker);
            apply_zero_link_env(&mut cmd, zero_link_env);
        }

        let out = cmd.output()?;
        if out.status.success() {
            if !use_shim {
                append_linker_timing_record(linker_log, 0, &run_bin_path);
            }
            let mut runtime_env = BTreeMap::new();
            for (k, v) in &captured.env {
                if k.starts_with("CARGO_") || k == "OUT_DIR" {
                    runtime_env.insert(k.clone(), v.clone());
                }
            }
            let fused_mod_map: HashMap<String, String> = synth
                .entries
                .iter()
                .map(|e| (e.mod_ident.clone(), e.target.name.clone()))
                .collect();
            let target_name = if total_shards > 1 {
                format!(
                    "{}::fused-s{}/{}({})",
                    pkg.name,
                    shard_idx + 1,
                    total_shards,
                    shard_targets.len()
                )
            } else {
                format!("{}::fused({})", pkg.name, shard_targets.len())
            };

            if !opts.no_cache && tmp_dep_path.is_file() {
                let _ = commit_cache_slot(
                    &slot,
                    &run_bin_path,
                    &tmp_dep_path,
                    &captured.cwd,
                    &[synth.root_rs.as_path()],
                    &extra_extern_deps,
                    fingerprint,
                    target_name.clone(),
                    runtime_env.clone(),
                    fused_mod_map.clone(),
                    shard_targets.clone(),
                );
            }

            // Always execute the run-owned `run_bin_path` so concurrent cache updates or pruning
            // can never replace the executable before spawn.
            result_bins.push(CompiledBinary {
                package_name: pkg.name.clone(),
                target_name,
                target_kind: "test".to_string(),
                executable: run_bin_path,
                manifest_dir: pkg.manifest_dir().to_path_buf(),
                extra_env: runtime_env,
                is_harness: true,
                is_integration_test: true,
                fused_mod_map,
                fused_targets: shard_targets.clone(),
            });
            return Ok(ShardBuildResult {
                binaries: result_bins,
                isolated_targets,
                cache_hit: false,
            });
        }

        let stderr = String::from_utf8_lossy(&out.stderr).to_string();

        // Fail-closed targeted isolation retry: if rustc points at specific fused files,
        // move those files to standalone and retry fusion once for the remaining files.
        if attempt == 1 {
            let offending = find_offending_targets(&stderr, shard_targets);
            if !offending.is_empty() && shard_targets.len().saturating_sub(offending.len()) >= 2 {
                let mut moved = Vec::new();
                shard_targets.retain(|t| {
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
                    shard_targets.len()
                ));
                let standalone_bins = compile_standalone_tests(
                    opts,
                    all_selected,
                    pkg,
                    &moved,
                    host_triple,
                    shims,
                    linker_log,
                    target_dir_override,
                    zero_link_env,
                )?;
                result_bins.extend(standalone_bins);
                isolated_targets.extend(moved);
                continue;
            }
        }

        return Err(EngineError::RustcFailed {
            status: out.status.code().unwrap_or(1),
            stderr,
        });
    }
}

fn compute_shard_fingerprint(
    captured: &CapturedRustcInvocation,
    base_args: &[String],
    ephemeral_root_rs: &Path,
    synth_source: &str,
    zero_link_env: Option<&ZeroLinkEnv>,
) -> String {
    let root_str = ephemeral_root_rs.to_string_lossy();
    let mut buf = Vec::new();
    buf.extend_from_slice(captured.rustc.to_string_lossy().as_bytes());
    buf.push(0);
    buf.extend_from_slice(captured.cwd.to_string_lossy().as_bytes());
    buf.push(0);
    // Include effective zero-link policy so toggling `--zero-link` invalidates cached shards.
    match zero_link_env {
        Some(zl) => {
            buf.extend_from_slice(b"zl=1:");
            buf.extend_from_slice(zl.dep_bundles_dir.to_string_lossy().as_bytes());
            buf.push(b':');
            buf.extend_from_slice(zl.exclude_crates_csv.as_bytes());
        }
        None => buf.extend_from_slice(b"zl=0"),
    }
    buf.push(0);
    for arg in base_args {
        // Normalize the run-owned shadow root path so identical shadow contents hit across runs.
        if arg == root_str.as_ref() {
            buf.extend_from_slice(b"<fused_root_rs>");
        } else {
            buf.extend_from_slice(arg.as_bytes());
        }
        buf.push(0);
    }
    buf.push(1);
    for (k, v) in &captured.env {
        buf.extend_from_slice(k.as_bytes());
        buf.push(b'=');
        buf.extend_from_slice(v.as_bytes());
        buf.push(0);
    }
    buf.push(2);
    buf.extend_from_slice(synth_source.as_bytes());
    sha256_hex(&[&buf])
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
    workspace_root: &Path,
    pkg: &PackageInfo,
    carrier: &TargetInfo,
    host_triple: &str,
    shims: &WrapperShims,
    target_dir_override: Option<&Path>,
) -> Result<CapturedRustcInvocation, EngineError> {
    let mut cmd = cargo_base_cmd(opts, "rustc", target_dir_override);
    cmd.env("CARGO_TERM_COLOR", "never");
    cmd.arg("-p")
        .arg(pkg.cargo_pkg_spec())
        .arg("--test")
        .arg(&carrier.name)
        .arg("-vv")
        .arg("--")
        .arg(PROBE_PRINT_ARG);
    apply_linker_shim_env(&mut cmd, shims, host_triple, None);

    let out = cmd.output()?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    if out.status.success()
        && let Some(captured) = parse_cargo_vv_rustc_line(&stderr, workspace_root)
    {
        return Ok(captured);
    }

    Err(EngineError::CaptureFailed {
        package: pkg.name.clone(),
        target: carrier.name.clone(),
        detail: stderr.trim().to_string(),
    })
}

fn rewrite_rustc_base_args(
    captured: &CapturedRustcInvocation,
    carrier_src: &Path,
    fused_root: &Path,
    pkg_name: &str,
    shard_idx: usize,
) -> (Vec<String>, Option<String>) {
    let carrier_canon = fs::canonicalize(carrier_src).unwrap_or_else(|_| carrier_src.to_path_buf());
    let fused_crate_name = format!(
        "{}_galv_fused_s{shard_idx}",
        sanitize_slug(pkg_name).replace('-', "_")
    );

    let mut out = Vec::with_capacity(captured.args.len() + 8);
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
            if val.starts_with("extra-filename=")
                || val.starts_with("metadata=")
                || val.starts_with("incremental=")
            {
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
            if rest.starts_with("extra-filename=")
                || rest.starts_with("metadata=")
                || rest.starts_with("incremental=")
            {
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
