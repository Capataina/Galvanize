use std::collections::BTreeMap;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use galv_core::{run_metrics::LinkerTimingRecord, workspace_graph::WorkspaceGraph};
use serde::{Deserialize, Serialize};

use crate::EngineError;

pub const ENV_WRAPPER_MODE: &str = "GALV_WRAPPER_MODE";
pub const ENV_CAPTURE_OUT: &str = "GALV_CAPTURE_OUT";
pub const ENV_LINKER_LOG: &str = "GALV_LINKER_LOG";
pub const ENV_REAL_LINKER: &str = "GALV_REAL_LINKER";
pub const PROBE_CFG_NAME: &str = "galv_probe";
pub const CAPTURE_SENTINEL_EXIT: i32 = 88;

const RUSTC_SHIM_NAME: &str = "galv-rustc-shim";
const LINKER_SHIM_NAME: &str = "galv-link-shim";

/// Stable multi-call shim symlinks under `target/galv/bin/`.
#[derive(Debug, Clone)]
pub struct WrapperShims {
    pub rustc_shim: PathBuf,
    pub linker_shim: PathBuf,
}

/// Captured exact `rustc` invocation recorded by `galv-rustc-shim` during carrier probing.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CapturedRustcInvocation {
    pub rustc: PathBuf,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub cwd: PathBuf,
}

/// Self-dispatched entry point for `galv` when invoked via multi-call shims
/// (`galv-rustc-shim` / `galv-link-shim`) or `GALV_WRAPPER_MODE`.
///
/// Distinct `argv[0]` shim names let `RUSTC_WORKSPACE_WRAPPER` and
/// `CARGO_TARGET_<TRIPLE>_LINKER` run concurrently inside the same Cargo process
/// without colliding on a shared environment variable.
pub fn maybe_handle_wrapper_mode() -> Option<i32> {
    if let Some(arg0) = env::args_os().next()
        && let Some(name) = Path::new(&arg0).file_name().and_then(|n| n.to_str())
    {
        if name == RUSTC_SHIM_NAME {
            return Some(handle_capture_wrapper());
        }
        if name == LINKER_SHIM_NAME {
            return Some(handle_linker_wrapper());
        }
    }

    let mode = env::var(ENV_WRAPPER_MODE).ok()?;
    match mode.as_str() {
        "capture" => Some(handle_capture_wrapper()),
        "linker" => Some(handle_linker_wrapper()),
        _ => None,
    }
}

fn handle_capture_wrapper() -> i32 {
    let args: Vec<String> = env::args().collect();
    if args.len() < 2 {
        eprintln!("galv capture wrapper: missing rustc executable argument");
        return 2;
    }

    let rustc = PathBuf::from(&args[1]);
    let rustc_args = &args[2..];

    if let Some(stripped_args) = strip_probe_cfg(rustc_args) {
        let Some(out_path) = env::var_os(ENV_CAPTURE_OUT) else {
            eprintln!("galv capture wrapper: {ENV_CAPTURE_OUT} not set");
            return 2;
        };

        let mut env_map = BTreeMap::new();
        for (k, v) in env::vars() {
            if is_safe_compiler_env(&k) {
                env_map.insert(k, v);
            }
        }

        let payload = CapturedRustcInvocation {
            rustc,
            args: stripped_args,
            env: env_map,
            cwd: env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        };

        match serde_json::to_vec_pretty(&payload).and_then(|bytes| {
            write_private_file(Path::new(&out_path), &bytes).map_err(serde_json::Error::io)
        }) {
            Ok(()) => return CAPTURE_SENTINEL_EXIT,
            Err(err) => {
                eprintln!("galv capture wrapper: failed to write capture payload: {err}");
                return 2;
            }
        }
    }

    // Not the probed carrier target — forward transparently to real rustc.
    let status = Command::new(&rustc)
        .args(rustc_args)
        .env_remove(ENV_WRAPPER_MODE)
        .env_remove(ENV_CAPTURE_OUT)
        .status();

    match status {
        Ok(s) => s.code().unwrap_or(1),
        Err(err) => {
            eprintln!(
                "galv capture wrapper: failed to exec {}: {err}",
                rustc.display()
            );
            1
        }
    }
}

fn handle_linker_wrapper() -> i32 {
    let args: Vec<String> = env::args().skip(1).collect();
    let real_linker = env::var(ENV_REAL_LINKER).unwrap_or_else(|_| "cc".to_string());
    let output_path = extract_linker_output_path(&args);

    let start_epoch_ms = unix_epoch_ms();
    let start = Instant::now();
    let status = Command::new(&real_linker)
        .args(&args)
        .env_remove(ENV_WRAPPER_MODE)
        .env_remove(ENV_LINKER_LOG)
        .env_remove(ENV_REAL_LINKER)
        .status();
    let duration_ms = start.elapsed().as_millis() as u64;
    let end_epoch_ms = unix_epoch_ms().max(start_epoch_ms + duration_ms);

    let code = match status {
        Ok(s) => s.code().unwrap_or(1),
        Err(err) => {
            eprintln!("galv linker wrapper: failed to exec {real_linker}: {err}");
            return 1;
        }
    };

    if let Ok(log_path) = env::var(ENV_LINKER_LOG) {
        let output_bytes = output_path
            .as_ref()
            .and_then(|p| fs::metadata(p).ok())
            .map(|m| m.len())
            .unwrap_or(0);
        let record = LinkerTimingRecord {
            start_ms: start_epoch_ms,
            end_ms: end_epoch_ms,
            duration_ms,
            output_path,
            output_bytes,
        };
        if let Ok(line) = serde_json::to_string(&record)
            && let Ok(mut file) = OpenOptions::new().create(true).append(true).open(log_path)
        {
            let _ = writeln!(file, "{line}");
        }
    }

    code
}

/// Prepares stable `galv-rustc-shim` and `galv-link-shim` paths under `target/galv/bin/`.
///
/// Keeping shim paths stable across runs prevents Cargo from invalidating proc-macro and
/// build-script fingerprints on every invocation (`CARGO_TARGET_<TRIPLE>_LINKER` is hashed
/// into Cargo's unit fingerprints). Atomic temp + rename ensures concurrent runs never see
/// a missing shim.
pub fn prepare_wrapper_shims(
    galv_exe: &Path,
    graph: &WorkspaceGraph,
) -> Result<WrapperShims, EngineError> {
    let exe_canon = fs::canonicalize(galv_exe).unwrap_or_else(|_| galv_exe.to_path_buf());
    let target_canon = fs::canonicalize(&graph.target_directory)
        .unwrap_or_else(|_| graph.target_directory.clone());

    let bin_dir = graph.galv_dir().join("bin");
    fs::create_dir_all(&bin_dir)?;

    let backing_exe = if exe_canon.starts_with(&target_canon) {
        let staged = bin_dir.join("galv-self");
        let tmp = bin_dir.join(format!(".galv-self-{}.tmp", std::process::id()));
        fs::copy(&exe_canon, &tmp)?;
        fs::rename(&tmp, &staged)?;
        staged
    } else {
        exe_canon
    };

    let rustc_shim = bin_dir.join(RUSTC_SHIM_NAME);
    let linker_shim = bin_dir.join(LINKER_SHIM_NAME);
    create_or_update_shim_atomic(&backing_exe, &rustc_shim)?;
    create_or_update_shim_atomic(&backing_exe, &linker_shim)?;

    Ok(WrapperShims {
        rustc_shim,
        linker_shim,
    })
}

fn create_or_update_shim_atomic(target_exe: &Path, shim_path: &Path) -> Result<(), EngineError> {
    if fs::read_link(shim_path).ok().as_deref() == Some(target_exe) {
        return Ok(());
    }
    let tmp = shim_path.with_extension(format!("tmp-{}", std::process::id()));
    let _ = fs::remove_file(&tmp);
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target_exe, &tmp)?;
    }
    #[cfg(not(unix))]
    {
        fs::copy(target_exe, &tmp)?;
    }
    fs::rename(&tmp, shim_path)?;
    Ok(())
}

pub fn apply_linker_shim_env(
    cmd: &mut Command,
    shims: &WrapperShims,
    host_triple: &str,
    linker_log: Option<&Path>,
) {
    let var_name = linker_env_var_name(host_triple);
    let real_linker = env::var(&var_name).unwrap_or_else(|_| "cc".to_string());
    cmd.env(var_name, &shims.linker_shim)
        .env(ENV_REAL_LINKER, real_linker);
    if let Some(log) = linker_log {
        cmd.env(ENV_LINKER_LOG, log);
    } else {
        cmd.env_remove(ENV_LINKER_LOG);
    }
}

pub fn linker_env_var_name(triple: &str) -> String {
    let upper = triple.to_ascii_uppercase().replace('-', "_");
    format!("CARGO_TARGET_{upper}_LINKER")
}

pub fn detect_host_triple() -> Result<String, EngineError> {
    let out = Command::new("rustc").arg("-vV").output()?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    for line in stdout.lines() {
        if let Some(host) = line.strip_prefix("host:") {
            return Ok(host.trim().to_string());
        }
    }
    Err(EngineError::RustcFailed {
        status: out.status.code().unwrap_or(1),
        stderr: "could not determine host triple from `rustc -vV`".to_string(),
    })
}

/// Strips `--cfg galv_probe` (or `--cfg=galv_probe`) if present; returns `None` otherwise.
pub fn strip_probe_cfg(args: &[String]) -> Option<Vec<String>> {
    let mut found = false;
    let mut out = Vec::with_capacity(args.len());
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--cfg" && args.get(i + 1).map(|s| s.as_str()) == Some(PROBE_CFG_NAME) {
            found = true;
            i += 2;
            continue;
        }
        if args[i] == format!("--cfg={PROBE_CFG_NAME}") {
            found = true;
            i += 1;
            continue;
        }
        out.push(args[i].clone());
        i += 1;
    }
    found.then_some(out)
}

pub fn extract_linker_output_path(args: &[String]) -> Option<PathBuf> {
    let mut i = 0;
    while i < args.len() {
        if args[i] == "-o" {
            if let Some(next) = args.get(i + 1) {
                return Some(PathBuf::from(next));
            }
        } else if let Some(rest) = args[i].strip_prefix("-o")
            && !rest.is_empty()
        {
            return Some(PathBuf::from(rest));
        }
        i += 1;
    }
    None
}

fn is_safe_compiler_env(key: &str) -> bool {
    if key.starts_with("GALV_") || key == "RUSTC_WRAPPER" || key == "RUSTC_WORKSPACE_WRAPPER" {
        return false;
    }
    key.starts_with("CARGO_")
        || key.starts_with("RUSTC")
        || key.starts_with("RUSTFLAGS")
        || key.starts_with("DYLD_")
        || key.starts_with("LD_")
        || key.starts_with("PKG_CONFIG")
        || key.starts_with("LC_")
        || matches!(
            key,
            "OUT_DIR"
                | "PATH"
                | "HOME"
                | "TMPDIR"
                | "TEMP"
                | "TMP"
                | "SDKROOT"
                | "DEVELOPER_DIR"
                | "MACOSX_DEPLOYMENT_TARGET"
                | "CC"
                | "CXX"
                | "AR"
                | "TARGET"
                | "HOST"
                | "OPT_LEVEL"
                | "DEBUG"
                | "PROFILE"
                | "NUM_JOBS"
                | "LANG"
                | "RUSTUP_TOOLCHAIN"
                | "RUSTUP_HOME"
                | "RUST_BACKTRACE"
        )
}

fn write_private_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(path)?;
    file.write_all(bytes)
}

pub const PROBE_PRINT_ARG: &str = "--print=crate-name";

/// Parses the `Running \`[KEY=VAL ...] rustc ... --print=crate-name\`` line emitted by
/// `cargo rustc -vv -- --print=crate-name`.
///
/// Using `-vv -- --print=crate-name` captures Cargo's exact resolved `--extern`, `-L`, `--cfg`,
/// and `CARGO_*` / `OUT_DIR` env vars in ~200 ms with zero `RUSTC_WRAPPER` /
/// `RUSTC_WORKSPACE_WRAPPER` fingerprint invalidation across sibling workspace crates,
/// and never writes secrets or capture files to disk.
pub fn parse_cargo_vv_rustc_line(stderr: &str, cwd: &Path) -> Option<CapturedRustcInvocation> {
    let mut matched_cmd: Option<&str> = None;
    for line in stderr.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix("Running `") else {
            continue;
        };
        let Some(inner) = rest.strip_suffix('`') else {
            continue;
        };
        if inner.contains(PROBE_PRINT_ARG) {
            matched_cmd = Some(inner);
        }
    }

    let tokens = shell_split(matched_cmd?)?;
    let mut env_map = BTreeMap::new();
    let mut idx = 0;

    // Leading `KEY=VALUE` assignments emitted by `cargo -vv`.
    while idx < tokens.len() {
        let tok = &tokens[idx];
        if let Some((k, v)) = tok.split_once('=')
            && !k.is_empty()
            && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            env_map.insert(k.to_string(), v.to_string());
            idx += 1;
            continue;
        }
        break;
    }

    let rustc_token = tokens.get(idx)?;
    let rustc = PathBuf::from(rustc_token);
    let args: Vec<String> = tokens[idx + 1..]
        .iter()
        .filter(|arg| arg.as_str() != PROBE_PRINT_ARG)
        .cloned()
        .collect();

    Some(CapturedRustcInvocation {
        rustc,
        args,
        env: env_map,
        cwd: cwd.to_path_buf(),
    })
}

/// POSIX single/double-quote tokenizer matching Cargo's `shell_escape` formatting in `-vv` output.
pub fn shell_split(input: &str) -> Option<Vec<String>> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        match ch {
            ' ' | '\t' | '\n' | '\r' => {
                if in_token {
                    tokens.push(std::mem::take(&mut current));
                    in_token = false;
                }
            }
            '\'' => {
                in_token = true;
                for inner in chars.by_ref() {
                    if inner == '\'' {
                        break;
                    }
                    current.push(inner);
                }
            }
            '"' => {
                in_token = true;
                while let Some(inner) = chars.next() {
                    if inner == '"' {
                        break;
                    }
                    if inner == '\\'
                        && let Some(esc) = chars.next()
                    {
                        current.push(esc);
                        continue;
                    }
                    current.push(inner);
                }
            }
            '\\' => {
                in_token = true;
                if let Some(esc) = chars.next() {
                    current.push(esc);
                }
            }
            other => {
                in_token = true;
                current.push(other);
            }
        }
    }

    if in_token {
        tokens.push(current);
    }
    (!tokens.is_empty()).then_some(tokens)
}

/// Returns current process env filtered of `GALV_*` wrapper variables, for safe in-memory
/// inheritance when executing `rustc` directly.
pub fn inherited_clean_env() -> BTreeMap<String, String> {
    env::vars()
        .filter(|(k, _)| {
            !k.starts_with("GALV_") && k != "RUSTC_WRAPPER" && k != "RUSTC_WORKSPACE_WRAPPER"
        })
        .collect()
}

fn unix_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cargo_vv_running_line_with_quotes_and_env() {
        let stderr = r#"   Compiling burn-core v0.1.0
     Running `CARGO=/usr/bin/cargo CARGO_PKG_DESCRIPTION='hello world' CARGO_BIN_EXE_demo=/tmp/demo rustc --crate-name alpha --edition=2024 tests/alpha.rs --cfg 'feature="default"' '--allow=clippy::all' --print=crate-name`
"#;
        let cap = parse_cargo_vv_rustc_line(stderr, Path::new("/repo")).expect("parsed line");
        assert_eq!(cap.rustc, PathBuf::from("rustc"));
        assert_eq!(
            cap.env.get("CARGO_PKG_DESCRIPTION").map(String::as_str),
            Some("hello world")
        );
        assert_eq!(
            cap.env.get("CARGO_BIN_EXE_demo").map(String::as_str),
            Some("/tmp/demo")
        );
        assert!(cap.args.contains(&"feature=\"default\"".to_string()));
        assert!(cap.args.contains(&"--allow=clippy::all".to_string()));
        assert!(!cap.args.contains(&"--print=crate-name".to_string()));
    }

    #[test]
    fn strips_probe_cfg_in_both_forms() {
        let a = vec![
            "--crate-name".into(),
            "foo".into(),
            "--cfg".into(),
            "galv_probe".into(),
            "--test".into(),
        ];
        assert_eq!(
            strip_probe_cfg(&a),
            Some(vec!["--crate-name".into(), "foo".into(), "--test".into()])
        );

        let b = vec!["--cfg=galv_probe".into(), "--test".into()];
        assert_eq!(strip_probe_cfg(&b), Some(vec!["--test".into()]));

        let c = vec!["--cfg".into(), "feature=\"x\"".into()];
        assert_eq!(strip_probe_cfg(&c), None);
    }

    #[test]
    fn extracts_linker_output_path() {
        let args = vec![
            "-arch".into(),
            "arm64".into(),
            "-o".into(),
            "/tmp/bin".into(),
        ];
        assert_eq!(
            extract_linker_output_path(&args),
            Some(PathBuf::from("/tmp/bin"))
        );

        let compact = vec!["-o/tmp/bin2".into()];
        assert_eq!(
            extract_linker_output_path(&compact),
            Some(PathBuf::from("/tmp/bin2"))
        );
    }

    #[test]
    fn linker_env_var_formats_triple() {
        assert_eq!(
            linker_env_var_name("aarch64-apple-darwin"),
            "CARGO_TARGET_AARCH64_APPLE_DARWIN_LINKER"
        );
    }

    #[test]
    fn safe_compiler_env_excludes_secrets_and_wrappers() {
        assert!(is_safe_compiler_env("CARGO_MANIFEST_DIR"));
        assert!(is_safe_compiler_env("OUT_DIR"));
        assert!(!is_safe_compiler_env("AWS_SECRET_ACCESS_KEY"));
        assert!(!is_safe_compiler_env("GITHUB_TOKEN"));
        assert!(!is_safe_compiler_env("RUSTC_WORKSPACE_WRAPPER"));
    }
}
