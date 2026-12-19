use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use galv_core::{
    progress_events::{ProgressEvent, ProgressSink},
    run_metrics::{TestCounts, TestOutcome, parse_libtest_identities},
    workspace_graph::{PackageInfo, TargetInfo},
};

use crate::{
    EngineError, EngineOptions, ZeroLinkEnv,
    linker_timer::{WrapperShims, apply_linker_shim_env, apply_zero_link_env, shell_split},
};

/// A compiled test executable (unit, standalone integration, or pass-synthesised binary)
/// ready to be executed by the engine.
#[derive(Debug, Clone)]
pub struct CompiledBinary {
    pub package_name: String,
    pub target_name: String,
    /// Primary Cargo target kind (`"lib"`, `"bin"`, `"test"`, `"example"`, ...), used to
    /// disambiguate same-named lib/bin targets in identity maps and scheduler history.
    pub target_kind: String,
    pub executable: PathBuf,
    pub manifest_dir: PathBuf,
    pub extra_env: BTreeMap<String, String>,
    pub is_harness: bool,
    pub is_integration_test: bool,
    /// For fused integration binaries, maps each synthesised module ident (`my_test`)
    /// back to its original Cargo test target name (`my-test`) for exact per-test identity parity.
    pub fused_mod_map: HashMap<String, String>,
    /// Constituent integration test targets inside a fused shard (empty for non-fused binaries),
    /// enabling fail-closed standalone verification if a fused shard hits a hidden process-global
    /// collision or abort at runtime.
    pub fused_targets: Vec<TargetInfo>,
}

/// Execution outcome of one compiled test binary.
#[derive(Debug, Clone)]
pub struct BinaryExecOutcome {
    pub counts: TestCounts,
    pub identities: BTreeMap<String, TestOutcome>,
    pub exit_code: i32,
    pub failure_output: String,
    /// Present when a binary exited non-zero without reporting any libtest test failure
    /// (for example, dynamic-loader error, abort signal, or startup crash).
    pub launch_crash: Option<String>,
}

pub const LAUNCH_CRASH_NOTE_PREFIX: &str = "binary launch/crash failure:";

pub fn collect_launch_crashes(items: &[BinaryExecOutcome]) -> Vec<String> {
    items
        .iter()
        .filter_map(|item| item.launch_crash.clone())
        .collect()
}

pub fn cargo_base_cmd(
    opts: &EngineOptions,
    subcommand: &str,
    target_dir_override: Option<&Path>,
) -> Command {
    let mut cmd = Command::new(galv_core::workspace_graph::cargo_program());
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
    if opts.release {
        cmd.arg("--release");
    }
    if let Some(profile) = &opts.profile {
        cmd.arg("--profile").arg(profile);
    }
    if opts.locked {
        cmd.arg("--locked");
    }
    if opts.offline {
        cmd.arg("--offline");
    }
    if opts.frozen {
        cmd.arg("--frozen");
    }
    if let Some(target) = &opts.target {
        cmd.arg("--target").arg(target);
    }
    cmd
}

/// Emits explicit `-p <pkg>` flags from the already-resolved `selected` package list so
/// planner, build, fallback, and doctests share one authoritative package selection (even
/// when `--workspace --exclude '<glob>'` is used).
pub fn apply_package_selection(
    cmd: &mut Command,
    _opts: &EngineOptions,
    selected: &[&PackageInfo],
) {
    for pkg in selected {
        cmd.arg("-p").arg(pkg.cargo_pkg_spec());
    }
}

pub fn target_features_satisfied(
    pkg: &PackageInfo,
    target: &TargetInfo,
    opts: &EngineOptions,
) -> bool {
    pkg.target_features_satisfied(
        target,
        opts.all_features,
        opts.no_default_features,
        &opts.features,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn compile_standalone_tests(
    opts: &EngineOptions,
    all_selected: &[&PackageInfo],
    pkg: &PackageInfo,
    targets: &[TargetInfo],
    host_triple: &str,
    shims: &WrapperShims,
    linker_log: &Path,
    target_dir_override: Option<&Path>,
    zero_link_env: Option<&ZeroLinkEnv>,
) -> Result<Vec<CompiledBinary>, EngineError> {
    if targets.is_empty() {
        return Ok(Vec::new());
    }

    let mut cmd = cargo_base_cmd(opts, "test", target_dir_override);
    cmd.arg("--no-run").arg("--message-format=json");
    // Pass the full selected package set so Cargo preserves exact workspace feature
    // unification even when compiling fallback or isolated tests for one package.
    if all_selected.len() > 1 {
        apply_package_selection(&mut cmd, opts, all_selected);
    } else {
        cmd.arg("-p").arg(pkg.cargo_pkg_spec());
    }
    for t in targets {
        cmd.arg("--test").arg(&t.name);
    }
    apply_linker_shim_env(&mut cmd, shims, host_triple, Some(linker_log));
    apply_zero_link_env(&mut cmd, zero_link_env);

    let out = cmd.output()?;
    if !out.status.success() {
        return Err(EngineError::CargoFailed {
            status: out.status.code().unwrap_or(1),
            stderr: String::from_utf8_lossy(&out.stderr).to_string(),
        });
    }

    let wanted: HashSet<&str> = targets.iter().map(|t| t.name.as_str()).collect();
    let bins = parse_compiled_binaries(&out.stdout, &[pkg], true)
        .into_iter()
        .filter(|b| b.package_name == pkg.name && wanted.contains(b.target_name.as_str()))
        .collect();
    Ok(bins)
}

/// One parsed Cargo `--message-format=json` `compiler-artifact` event.
#[derive(Debug, Clone)]
pub enum ParsedArtifactLine {
    BinExe {
        pkg_id: String,
        bin_name: String,
        executable: String,
        fresh: bool,
    },
    TestBinary {
        pkg_id: String,
        binary: CompiledBinary,
        fresh: bool,
    },
}

/// Parses one NDJSON line emitted by `cargo test --no-run --message-format=json` into a
/// `BinExe` (for `CARGO_BIN_EXE_*` env propagation) or a runnable `TestBinary`.
pub fn parse_single_artifact_line(
    line: &str,
    pkg_by_id: &HashMap<&str, &PackageInfo>,
    non_harness_by_pkg: &HashMap<&str, HashSet<String>>,
    integration_only: bool,
) -> Option<ParsedArtifactLine> {
    let val = serde_json::from_str::<serde_json::Value>(line).ok()?;
    if val.get("reason").and_then(|v| v.as_str()) != Some("compiler-artifact") {
        return None;
    }
    let executable = val.get("executable").and_then(|v| v.as_str())?;
    let pkg_id = val.get("package_id").and_then(|v| v.as_str())?;
    let &pkg = pkg_by_id.get(pkg_id)?;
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

    let fresh = val.get("fresh").and_then(|v| v.as_bool()).unwrap_or(false);
    if !is_test_profile && target_kinds.contains(&"bin") {
        return Some(ParsedArtifactLine::BinExe {
            pkg_id: pkg.id.clone(),
            bin_name: target_name,
            executable: executable.to_string(),
            fresh,
        });
    }

    if is_test_profile {
        if integration_only && !target_kinds.contains(&"test") {
            return None;
        }
        let meta_harness = val
            .pointer("/target/test")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let manifest_non_harness = non_harness_by_pkg
            .get(pkg.id.as_str())
            .is_some_and(|set| set.contains(&target_name));
        let is_harness = meta_harness && !manifest_non_harness;
        let is_integration_test = target_kinds.contains(&"test");
        let target_kind = if is_integration_test {
            "test"
        } else if target_kinds.contains(&"bin") {
            "bin"
        } else if target_kinds.contains(&"example") {
            "example"
        } else {
            "lib"
        }
        .to_string();
        return Some(ParsedArtifactLine::TestBinary {
            pkg_id: pkg.id.clone(),
            binary: CompiledBinary {
                package_name: pkg.name.clone(),
                target_name,
                target_kind,
                executable: PathBuf::from(executable),
                manifest_dir: pkg.manifest_dir().to_path_buf(),
                extra_env: BTreeMap::new(),
                is_harness,
                is_integration_test,
                fused_mod_map: HashMap::new(),
                fused_targets: Vec::new(),
            },
            fresh,
        });
    }

    None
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
        match parse_single_artifact_line(line, &pkg_by_id, &non_harness_by_pkg, integration_only) {
            Some(ParsedArtifactLine::BinExe {
                pkg_id,
                bin_name,
                executable,
                ..
            }) => {
                bin_exes_by_pkg
                    .entry(pkg_id)
                    .or_default()
                    .insert(format!("CARGO_BIN_EXE_{bin_name}"), executable);
            }
            Some(ParsedArtifactLine::TestBinary { binary, .. }) => {
                test_bins.push(binary);
            }
            None => {}
        }
    }

    for bin in &mut test_bins {
        if let Some(pkg) = packages.iter().find(|p| p.name == bin.package_name)
            && let Some(env_map) = bin_exes_by_pkg.get(&pkg.id)
        {
            bin.extra_env.extend(env_map.clone());
        }
    }

    // Match Cargo's deterministic test-unit order (package -> non-integration lib/bin before
    // integration tests -> target name) instead of parallel compiler completion order.
    test_bins.sort_by(|a, b| {
        a.package_name
            .cmp(&b.package_name)
            .then_with(|| a.is_integration_test.cmp(&b.is_integration_test))
            .then_with(|| a.target_name.cmp(&b.target_name))
    });

    test_bins
}

/// Resolves Cargo's `target.<triple>.runner` setting from `CARGO_TARGET_<TRIPLE>_RUNNER`
/// or `.cargo/config.toml` / `.cargo/config` walking up from `cwd` to `workspace_root`.
pub fn resolve_target_runner(
    cwd: &Path,
    workspace_root: &Path,
    triple: &str,
) -> Option<Vec<String>> {
    let upper = triple.to_ascii_uppercase().replace('-', "_");
    let env_key = format!("CARGO_TARGET_{upper}_RUNNER");
    if let Ok(val) = env::var(&env_key)
        && !val.trim().is_empty()
        && let Some(parts) = shell_split(&val)
    {
        return Some(parts);
    }

    let mut dir = Some(cwd);
    while let Some(cur) = dir {
        for rel in [".cargo/config.toml", ".cargo/config"] {
            let cfg_path = cur.join(rel);
            if let Ok(raw) = fs::read_to_string(&cfg_path)
                && let Some(mut runner) = parse_runner_from_cargo_config(&raw, triple)
            {
                // Resolve relative runner binaries against the config's parent directory (not
                // a workspace member's manifest_dir), matching Cargo's config semantics.
                if let Some(exe) = runner.first_mut()
                    && (exe.contains('/') || exe.contains('\\'))
                    && !Path::new(exe).is_absolute()
                {
                    *exe = cur.join(exe.as_str()).to_string_lossy().to_string();
                }
                return Some(runner);
            }
        }
        if cur == workspace_root {
            break;
        }
        dir = cur.parent();
    }
    None
}

fn parse_runner_from_cargo_config(raw: &str, triple: &str) -> Option<Vec<String>> {
    let doc = raw.parse::<toml::Table>().ok()?;
    let target_tbl = doc.get("target")?.as_table()?;
    let entry = target_tbl.get(triple)?.as_table()?;
    let runner_val = entry.get("runner")?;
    if let Some(s) = runner_val.as_str() {
        return shell_split(s);
    }
    if let Some(arr) = runner_val.as_array() {
        let parts: Vec<String> = arr
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect();
        return (!parts.is_empty()).then_some(parts);
    }
    None
}

#[allow(clippy::too_many_arguments)]
pub fn execute_binaries(
    binaries: &[CompiledBinary],
    test_args: &[String],
    target_tmpdir: &Path,
    runner: Option<&[String]>,
    parallel: bool,
    sink: &dyn ProgressSink,
) -> Result<(TestCounts, BTreeMap<String, TestOutcome>, i32, String), EngineError> {
    let items =
        execute_binaries_per_item(binaries, test_args, target_tmpdir, runner, parallel, sink)?;
    Ok(aggregate_binary_outcomes(items))
}

pub fn aggregate_binary_outcomes(
    items: Vec<BinaryExecOutcome>,
) -> (TestCounts, BTreeMap<String, TestOutcome>, i32, String) {
    let mut total_counts = TestCounts::default();
    let mut identities = BTreeMap::new();
    let mut exit_code = 0i32;
    let mut failure_output = String::new();

    for item in items {
        total_counts.add(item.counts);
        identities.extend(item.identities);
        if exit_code == 0 && item.exit_code != 0 {
            exit_code = item.exit_code;
        }
        failure_output.push_str(&item.failure_output);
    }

    (total_counts, identities, exit_code, failure_output)
}

/// Executes one compiled test binary cleanly (capturing stdout/stderr, normalizing fused test
/// identities, and flushing `--nocapture`/`--show-output` under an `io::stderr().lock()`).
///
/// `extra_harness_args` (such as `--stream`'s budgeted `--test-threads=N`) are passed ONLY to
/// standard libtest harness binaries (`bin.is_harness == true`), never `harness = false` targets.
pub fn run_single_binary(
    bin: &CompiledBinary,
    test_args: &[String],
    extra_harness_args: &[String],
    target_tmpdir: &Path,
    runner: Option<&[String]>,
    show_passing_output: bool,
) -> Result<(BinaryExecOutcome, u64, Option<String>), EngineError> {
    let started = Instant::now();
    let mut cmd = if let Some((runner_exe, runner_args)) = runner.and_then(|r| r.split_first()) {
        let mut c = Command::new(runner_exe);
        c.args(runner_args).arg(&bin.executable);
        c
    } else {
        Command::new(&bin.executable)
    };
    cmd.current_dir(&bin.manifest_dir)
        .env("CARGO_MANIFEST_DIR", &bin.manifest_dir)
        .env("CARGO_PKG_NAME", &bin.package_name)
        .env("CARGO_TARGET_TMPDIR", target_tmpdir);
    for (k, v) in &bin.extra_env {
        cmd.env(k, v);
    }
    apply_dynamic_library_path_env(&mut cmd, bin);
    if bin.is_harness {
        cmd.args(extra_harness_args);
        cmd.args(test_args);
    }

    let out = cmd.output()?;
    let elapsed_ms = started.elapsed().as_millis() as u64;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);

    let mut counts = TestCounts::default();
    let mut identities = BTreeMap::new();
    if bin.is_harness {
        counts = TestCounts::parse_libtest_output(&stdout);
        identities = parse_libtest_identities(&stdout, |raw_name| {
            if !bin.fused_mod_map.is_empty()
                && let Some((mod_ident, rest)) = raw_name.split_once("::")
                && let Some(orig_target) = bin.fused_mod_map.get(mod_ident)
            {
                return format!("{}::{}::{}", bin.package_name, orig_target, rest);
            }
            if bin.target_kind == "bin" || bin.target_kind == "example" {
                format!(
                    "{}::{}:{}::{}",
                    bin.package_name, bin.target_kind, bin.target_name, raw_name
                )
            } else {
                format!("{}::{}::{}", bin.package_name, bin.target_name, raw_name)
            }
        });
    }

    let mut exit_code = 0i32;
    let mut failure_output = String::new();
    let mut failure_snippet = None;
    let mut launch_crash = None;

    if !out.status.success() {
        exit_code = out.status.code().unwrap_or(101);
        if out.status.code().is_none() || (bin.is_harness && counts.failed == 0) {
            launch_crash = Some(format!(
                "{LAUNCH_CRASH_NOTE_PREFIX} {}::{} exited {:?} with 0 failed tests",
                bin.package_name,
                bin.target_name,
                out.status.code()
            ));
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
        failure_snippet = Some(failure_output.clone());
    } else if show_passing_output {
        // Stream requested diagnostics to stderr so `--json` stdout stays machine-clean
        // while interactive `--nocapture` / `--show-output` runs never swallow output.
        let mut err_stream = io::stderr().lock();
        if !stdout.is_empty() {
            let _ = err_stream.write_all(stdout.as_bytes());
        }
        if !stderr.is_empty() {
            let _ = err_stream.write_all(stderr.as_bytes());
        }
        let _ = err_stream.flush();
    }

    Ok((
        BinaryExecOutcome {
            counts,
            identities,
            exit_code,
            failure_output,
            launch_crash,
        },
        elapsed_ms,
        failure_snippet,
    ))
}

#[allow(clippy::too_many_arguments)]
pub fn execute_binaries_per_item(
    binaries: &[CompiledBinary],
    test_args: &[String],
    target_tmpdir: &Path,
    runner: Option<&[String]>,
    parallel: bool,
    sink: &dyn ProgressSink,
) -> Result<Vec<BinaryExecOutcome>, EngineError> {
    if binaries.is_empty() {
        return Ok(Vec::new());
    }

    let _ = fs::create_dir_all(target_tmpdir);
    let total = binaries.len();
    let progress_lock = Mutex::new(0usize);
    let force_serial = test_args_request_single_thread(test_args);
    let show_passing_output = test_args
        .iter()
        .any(|a| a == "--nocapture" || a == "--show-output");

    let run_one = |bin: &CompiledBinary| -> Result<BinaryExecOutcome, EngineError> {
        let (outcome, elapsed_ms, failure_snippet) = run_single_binary(
            bin,
            test_args,
            &[],
            target_tmpdir,
            runner,
            show_passing_output,
        )?;

        if let Ok(mut done) = progress_lock.lock() {
            *done += 1;
            sink.on_event(ProgressEvent::BinaryFinished {
                package: bin.package_name.clone(),
                target: bin.target_name.clone(),
                passed: outcome.counts.passed,
                failed: outcome.counts.failed,
                ignored: outcome.counts.ignored,
                elapsed_ms,
                completed: *done,
                total,
                failure_snippet,
            });
        }

        Ok(outcome)
    };

    let per_bin_results: Vec<Result<BinaryExecOutcome, EngineError>> =
        if parallel && !force_serial && binaries.len() > 1 {
            let cores = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(2);
            // Bound concurrent test-binary processes so we saturate I/O and small-suite binaries
            // without oversubscribing libtest's internal thread pools.
            let workers = (cores / 2).clamp(2, 4).min(binaries.len());
            let next_idx = AtomicUsize::new(0);
            let slots: Vec<std::sync::Mutex<Option<Result<BinaryExecOutcome, EngineError>>>> = (0
                ..binaries.len())
                .map(|_| std::sync::Mutex::new(None))
                .collect();

            std::thread::scope(|scope| {
                for _ in 0..workers {
                    let next_ref = &next_idx;
                    let slots_ref = &slots;
                    let run_ref = &run_one;
                    scope.spawn(move || {
                        loop {
                            let idx = next_ref.fetch_add(1, Ordering::Relaxed);
                            if idx >= binaries.len() {
                                break;
                            }
                            let res = run_ref(&binaries[idx]);
                            if let Ok(mut guard) = slots_ref[idx].lock() {
                                *guard = Some(res);
                            }
                        }
                    });
                }
            });

            slots
                .into_iter()
                .map(|m| {
                    m.into_inner().ok().flatten().unwrap_or_else(|| {
                        Err(EngineError::RustcFailed {
                            status: 1,
                            stderr: "test execution worker panicked".to_string(),
                        })
                    })
                })
                .collect()
        } else {
            binaries.iter().map(run_one).collect()
        };

    per_bin_results.into_iter().collect()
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
        cmd.arg("-p").arg(pkg.cargo_pkg_spec());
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
    let any_lib = selected.iter().any(|p| p.has_lib());
    let any_bins = selected.iter().any(|p| p.has_bins());
    if !any_lib && !any_bins {
        return Ok(());
    }

    let mut cmd = cargo_base_cmd(opts, "test", target_dir_override);
    cmd.arg("--no-run");
    apply_package_selection(&mut cmd, opts, selected);
    if any_lib {
        cmd.arg("--lib");
    }
    if any_bins {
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
    Ok(())
}

pub fn clean_selected_packages(
    opts: &EngineOptions,
    selected: &[&PackageInfo],
    target_dir_override: Option<&Path>,
) -> Result<(), EngineError> {
    for pkg in selected {
        let mut cmd = Command::new(galv_core::workspace_graph::cargo_program());
        cmd.arg("clean")
            .arg("-p")
            .arg(pkg.cargo_pkg_spec())
            .current_dir(&opts.cwd);
        if let Some(manifest) = &opts.manifest_path {
            cmd.arg("--manifest-path").arg(manifest);
        }
        if opts.release {
            cmd.arg("--release");
        }
        if let Some(profile) = &opts.profile {
            cmd.arg("--profile").arg(profile);
        }
        if let Some(target) = &opts.target {
            cmd.arg("--target").arg(target);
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

pub fn test_args_request_single_thread(test_args: &[String]) -> bool {
    let mut iter = test_args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--test-threads=1" {
            return true;
        }
        if arg == "--test-threads" && iter.next().map(String::as_str) == Some("1") {
            return true;
        }
    }
    false
}

pub fn test_args_specify_test_threads(test_args: &[String]) -> bool {
    test_args
        .iter()
        .any(|arg| arg == "--test-threads" || arg.starts_with("--test-threads="))
}

/// Platform dynamic-loader search path variable matching Cargo's own test-runner contract.
/// Without `rustc`'s sysroot/target libdirs here, `proc-macro = true` crates with unit tests
/// (which dynamically link `libstd-<hash>.dylib`/`.so`) fail to load at runtime.
#[cfg(target_os = "macos")]
const DYLIB_SEARCH_PATH_VAR: &str = "DYLD_FALLBACK_LIBRARY_PATH";
#[cfg(all(unix, not(target_os = "macos")))]
const DYLIB_SEARCH_PATH_VAR: &str = "LD_LIBRARY_PATH";
#[cfg(windows)]
const DYLIB_SEARCH_PATH_VAR: &str = "PATH";

fn rustc_sysroot_libdirs(cwd: &Path) -> Vec<PathBuf> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, Vec<PathBuf>>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let key = cwd.to_path_buf();
    if let Ok(guard) = cache.lock()
        && let Some(cached) = guard.get(&key)
    {
        return cached.clone();
    }

    let rustc = env::var_os("CARGO_BUILD_RUSTC")
        .or_else(|| env::var_os("RUSTC"))
        .unwrap_or_else(|| "rustc".into());
    let mut dirs = Vec::new();
    if let Ok(out) = Command::new(&rustc)
        .args(["--print", "target-libdir"])
        .current_dir(cwd)
        .output()
        && out.status.success()
    {
        let p = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
        if p.is_dir() {
            dirs.push(p);
        }
    }
    if let Ok(out) = Command::new(&rustc)
        .args(["--print", "sysroot"])
        .current_dir(cwd)
        .output()
        && out.status.success()
    {
        let lib = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim()).join("lib");
        if lib.is_dir() && !dirs.contains(&lib) {
            dirs.push(lib);
        }
    }

    if let Ok(mut guard) = cache.lock() {
        guard.insert(key, dirs.clone());
    }
    dirs
}

fn build_dynamic_library_search_paths(
    executable: &Path,
    sysroot_dirs: &[PathBuf],
    existing_raw: Option<&std::ffi::OsStr>,
) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = Vec::new();
    let mut push_unique = |p: PathBuf| {
        if !p.as_os_str().is_empty() && !paths.contains(&p) {
            paths.push(p);
        }
    };

    if let Some(parent) = executable.parent() {
        push_unique(parent.to_path_buf());
        if let Some(grand) = parent.parent() {
            let deps = grand.join("deps");
            if deps.is_dir() {
                push_unique(deps);
            }
        }
    }
    for dir in sysroot_dirs {
        push_unique(dir.clone());
    }
    if let Some(raw) = existing_raw {
        for p in env::split_paths(raw) {
            push_unique(p);
        }
    }
    #[cfg(target_os = "macos")]
    {
        // Setting `DYLD_FALLBACK_LIBRARY_PATH` overrides dyld's implicit defaults; append
        // Cargo's standard system fallback directories so native system dylibs still resolve.
        if let Some(home) = env::var_os("HOME") {
            let home_lib = PathBuf::from(home).join("lib");
            if home_lib.is_dir() {
                push_unique(home_lib);
            }
        }
        for sys in ["/usr/local/lib", "/usr/lib"] {
            push_unique(PathBuf::from(sys));
        }
    }
    paths
}

fn apply_dynamic_library_path_env(cmd: &mut Command, bin: &CompiledBinary) {
    let sysroot_dirs = rustc_sysroot_libdirs(&bin.manifest_dir);
    let existing = bin
        .extra_env
        .get(DYLIB_SEARCH_PATH_VAR)
        .map(std::ffi::OsString::from)
        .or_else(|| env::var_os(DYLIB_SEARCH_PATH_VAR));
    let paths =
        build_dynamic_library_search_paths(&bin.executable, &sysroot_dirs, existing.as_deref());
    if let Ok(joined) = env::join_paths(&paths) {
        cmd.env(DYLIB_SEARCH_PATH_VAR, joined);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dynamic_library_paths_include_exe_parent_sysroot_and_preserve_existing_deduped() {
        let exe = Path::new("/tmp/ws/target/debug/deps/my_proc_macro-abc123");
        let sysroot = vec![
            PathBuf::from("/opt/rust/lib/rustlib/host/lib"),
            PathBuf::from("/opt/rust/lib"),
        ];
        let existing = env::join_paths([
            PathBuf::from("/opt/rust/lib"),
            PathBuf::from("/custom/native/lib"),
        ])
        .unwrap();

        let paths = build_dynamic_library_search_paths(exe, &sysroot, Some(existing.as_os_str()));
        assert_eq!(paths[0], PathBuf::from("/tmp/ws/target/debug/deps"));
        assert_eq!(paths[1], PathBuf::from("/opt/rust/lib/rustlib/host/lib"));
        assert_eq!(paths[2], PathBuf::from("/opt/rust/lib"));
        assert_eq!(paths[3], PathBuf::from("/custom/native/lib"));
        // Verify `/opt/rust/lib` is not duplicated even when present in both sysroot and existing.
        let count = paths
            .iter()
            .filter(|p| *p == Path::new("/opt/rust/lib"))
            .count();
        assert_eq!(count, 1);
    }
}
