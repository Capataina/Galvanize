use std::borrow::Cow;
use std::collections::BTreeMap;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use galv_core::{run_metrics::LinkerTimingRecord, workspace_graph::WorkspaceGraph};
use serde::{Deserialize, Serialize};

use crate::{
    EngineError, ZeroLinkEnv,
    zero_link_driver::{
        ENV_ZERO_LINK_DIR, ENV_ZERO_LINK_EXCLUDE, ENV_ZERO_LINK_LOG, ENV_ZERO_LINK_MAX_CACHE_MB,
        ENV_ZERO_LINK_WS_CRATES, expand_response_files, try_handle_zero_link,
    },
};

pub const ENV_WRAPPER_MODE: &str = "GALV_WRAPPER_MODE";
pub const ENV_LINKER_LOG: &str = "GALV_LINKER_LOG";
pub const ENV_REAL_LINKER: &str = "GALV_REAL_LINKER";

#[cfg(windows)]
const LINKER_SHIM_NAME: &str = "galv-link-shim.exe";
#[cfg(not(windows))]
const LINKER_SHIM_NAME: &str = "galv-link-shim";

/// Returns whether Galvanize should interpose `galv-link-shim` as the target linker.
///
/// On Windows MSVC, `rustc` locates `link.exe` via Visual Studio registry probing rather than
/// `PATH`; overriding `CARGO_TARGET_<TRIPLE>_LINKER` without an explicit user-configured linker
/// breaks native MSVC discovery (and `--zero-link` is Mach-O/ELF only). When a Windows user
/// explicitly sets `CARGO_TARGET_<TRIPLE>_LINKER`, interposition remains enabled.
pub fn supports_linker_shim(host_triple: &str) -> bool {
    if !host_triple.contains("windows") {
        return true;
    }
    env::var(linker_env_var_name(host_triple))
        .ok()
        .is_some_and(|v| !v.trim().is_empty())
}

/// Appends one serialized JSONL record in a single `write_all` call (`"{line}\n"`).
/// Using `writeln!(file, "{line}")` issues two separate `write()` syscalls (payload + `\n`),
/// which interleave under `O_APPEND` across concurrent `rustc` linker subprocesses and glue
/// two JSON objects onto the same line.
pub fn append_jsonl_line(path: &Path, line: &str) {
    let mut buf = String::with_capacity(line.len() + 1);
    buf.push_str(line);
    buf.push('\n');
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = file.write_all(buf.as_bytes());
    }
}

/// Appends one synthetic [`LinkerTimingRecord`] directly (used on hosts where the linker shim
/// is bypassed, such as Windows MSVC, so `binaries_linked` and `bytes_written` remain honest).
pub fn append_linker_timing_record(log_path: &Path, duration_ms: u64, output_path: &Path) {
    let output_bytes = fs::metadata(output_path).map(|m| m.len()).unwrap_or(0);
    let record = LinkerTimingRecord {
        start_ms: unix_epoch_ms(),
        end_ms: unix_epoch_ms().saturating_add(duration_ms),
        duration_ms,
        output_path: Some(output_path.to_path_buf()),
        output_bytes,
    };
    if let Ok(line) = serde_json::to_string(&record) {
        append_jsonl_line(log_path, &line);
    }
}

/// Stable multi-call shim symlink under `target/galv/bin/`.
#[derive(Debug, Clone)]
pub struct WrapperShims {
    pub linker_shim: PathBuf,
}

/// Captured exact `rustc` invocation parsed from `cargo rustc -vv -- --print=crate-name`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CapturedRustcInvocation {
    pub rustc: PathBuf,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub cwd: PathBuf,
}

/// Self-dispatched entry point for `galv` when invoked via `galv-link-shim`
/// or `GALV_WRAPPER_MODE=linker`.
pub fn maybe_handle_wrapper_mode() -> Option<i32> {
    if let Some(arg0) = env::args_os().next()
        && let Some(name) = Path::new(&arg0).file_name().and_then(|n| n.to_str())
        && name == LINKER_SHIM_NAME
    {
        return Some(handle_linker_wrapper());
    }

    let mode = env::var(ENV_WRAPPER_MODE).ok()?;
    match mode.as_str() {
        "linker" => Some(handle_linker_wrapper()),
        _ => None,
    }
}

fn handle_linker_wrapper() -> i32 {
    let args: Vec<String> = env::args().skip(1).collect();
    let real_linker = env::var(ENV_REAL_LINKER).unwrap_or_else(|_| "cc".to_string());
    let output_path = extract_linker_output_path(&args).or_else(|| {
        expand_response_files(&args)
            .ok()
            .and_then(|expanded| extract_linker_output_path(&expanded))
    });

    let start_epoch_ms = unix_epoch_ms();
    let start = Instant::now();
    let code =
        if let Some(zl_code) = try_handle_zero_link(&real_linker, &args, output_path.as_deref()) {
            zl_code
        } else {
            let status = Command::new(&real_linker)
                .args(&args)
                .env_remove(ENV_WRAPPER_MODE)
                .env_remove(ENV_LINKER_LOG)
                .env_remove(ENV_REAL_LINKER)
                .env_remove(ENV_ZERO_LINK_DIR)
                .env_remove(ENV_ZERO_LINK_LOG)
                .env_remove(ENV_ZERO_LINK_WS_CRATES)
                .env_remove(ENV_ZERO_LINK_EXCLUDE)
                .env_remove(ENV_ZERO_LINK_MAX_CACHE_MB)
                .status();
            match status {
                Ok(s) => s.code().unwrap_or(1),
                Err(err) => {
                    eprintln!("galv linker wrapper: failed to exec {real_linker}: {err}");
                    return 1;
                }
            }
        };
    let duration_ms = start.elapsed().as_millis() as u64;
    let end_epoch_ms = unix_epoch_ms().max(start_epoch_ms + duration_ms);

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
        if let Ok(line) = serde_json::to_string(&record) {
            append_jsonl_line(Path::new(&log_path), &line);
        }
    }

    code
}

/// Prepares stable `galv-link-shim` path under `target/galv/bin/`.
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
        let self_name = format!("galv-self{}", env::consts::EXE_SUFFIX);
        let staged = bin_dir.join(self_name);
        let tmp = bin_dir.join(format!(".galv-self-{}.tmp", std::process::id()));
        fs::copy(&exe_canon, &tmp)?;
        fs::rename(&tmp, &staged)?;
        staged
    } else {
        exe_canon
    };

    let linker_shim = bin_dir.join(LINKER_SHIM_NAME);
    create_or_update_shim_atomic(&backing_exe, &linker_shim)?;

    Ok(WrapperShims { linker_shim })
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
    if !supports_linker_shim(host_triple) {
        cmd.env_remove(ENV_LINKER_LOG).env_remove(ENV_REAL_LINKER);
        clear_zero_link_env(cmd);
        return;
    }
    let var_name = linker_env_var_name(host_triple);
    let real_linker = env::var(&var_name).unwrap_or_else(|_| "cc".to_string());
    cmd.env(var_name, &shims.linker_shim)
        .env(ENV_REAL_LINKER, real_linker);
    if let Some(log) = linker_log {
        cmd.env(ENV_LINKER_LOG, log);
    } else {
        cmd.env_remove(ENV_LINKER_LOG);
    }
    clear_zero_link_env(cmd);
}

pub fn apply_zero_link_env(cmd: &mut Command, zl: Option<&ZeroLinkEnv>) {
    if let Some(cfg) = zl {
        cmd.env(ENV_ZERO_LINK_DIR, &cfg.dep_bundles_dir)
            .env(ENV_ZERO_LINK_LOG, &cfg.log_path)
            .env(ENV_ZERO_LINK_WS_CRATES, &cfg.ws_crates_csv)
            .env(ENV_ZERO_LINK_EXCLUDE, &cfg.exclude_crates_csv)
            .env(ENV_ZERO_LINK_MAX_CACHE_MB, cfg.max_cache_mb.to_string());
    } else {
        clear_zero_link_env(cmd);
    }
}

pub fn clear_zero_link_env(cmd: &mut Command) {
    cmd.env_remove(ENV_ZERO_LINK_DIR)
        .env_remove(ENV_ZERO_LINK_LOG)
        .env_remove(ENV_ZERO_LINK_WS_CRATES)
        .env_remove(ENV_ZERO_LINK_EXCLUDE)
        .env_remove(ENV_ZERO_LINK_MAX_CACHE_MB);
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
        } else if args[i].len() > 5 && args[i][..5].eq_ignore_ascii_case("/out:") {
            return Some(PathBuf::from(&args[i][5..]));
        }
        i += 1;
    }
    None
}

pub const PROBE_PRINT_ARG: &str = "--print=crate-name";

/// Extracts every `Running \`...\`` command payload from `cargo -vv` stderr.
///
/// Scans across newlines while respecting single- and double-quoted strings so multi-line
/// `CARGO_PKG_DESCRIPTION` values (including embedded backticks like `` `tokio` ``) never
/// truncate or drop a `rustc` invocation.
pub fn extract_running_blocks(stderr: &str) -> Vec<&str> {
    let mut blocks = Vec::new();
    let bytes = stderr.as_bytes();
    let needle = b"Running `";
    let mut i = 0;

    while i + needle.len() <= bytes.len() {
        let at_line_boundary = i == 0 || bytes[i - 1] == b'\n' || bytes[i - 1] == b' ';
        if at_line_boundary && &bytes[i..i + needle.len()] == needle {
            let start = i + needle.len();
            let is_windows_cmd = stderr[start..].starts_with("set ");
            let mut j = start;
            let mut in_single = false;
            let mut in_double = false;
            let mut found_end = None;

            while j < bytes.len() {
                let b = bytes[j];
                if in_single {
                    if b == b'\'' {
                        in_single = false;
                    }
                    j += 1;
                } else if in_double {
                    if b == b'\\'
                        && j + 1 < bytes.len()
                        && (!is_windows_cmd || bytes[j + 1] == b'"')
                    {
                        j += 2;
                        continue;
                    }
                    if b == b'"' {
                        in_double = false;
                    }
                    j += 1;
                } else {
                    match b {
                        b'\'' => {
                            in_single = true;
                            j += 1;
                        }
                        b'"' => {
                            in_double = true;
                            j += 1;
                        }
                        b'\\' if !is_windows_cmd && j + 1 < bytes.len() => {
                            j += 2;
                        }
                        b'`' => {
                            found_end = Some(j);
                            break;
                        }
                        _ => j += 1,
                    }
                }
            }

            if let Some(end) = found_end {
                blocks.push(&stderr[start..end]);
                i = end + 1;
                continue;
            }
        }
        i += 1;
    }

    blocks
}

/// Parses one raw `Running \`...\`` payload into a [`CapturedRustcInvocation`].
///
/// Supports both POSIX (`KEY=VAL rustc ...`) and Windows `cmd.exe` (`set KEY=VAL&& rustc.exe ...`)
/// formatting emitted by `cargo -vv`.
fn parse_running_block(inner: &str, cwd: &Path) -> Option<CapturedRustcInvocation> {
    let mut env_map = BTreeMap::new();

    if inner.starts_with("set ") {
        let mut rest = inner;
        while let Some(after_set) = rest.strip_prefix("set ") {
            let end_idx = find_cmd_env_separator(after_set)?;
            let assignment = after_set[..end_idx].trim();
            let assignment = assignment
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .unwrap_or(assignment);
            if let Some((k, v)) = assignment.split_once('=')
                && !k.is_empty()
            {
                env_map.insert(k.to_string(), v.to_string());
            }
            rest = after_set[end_idx + 2..].trim_start();
        }
        let tokens = windows_cmd_split(rest)?;
        let rustc = PathBuf::from(tokens.first()?);
        let args: Vec<String> = tokens[1..]
            .iter()
            .filter(|arg| arg.as_str() != PROBE_PRINT_ARG)
            .cloned()
            .collect();
        return Some(CapturedRustcInvocation {
            rustc,
            args,
            env: env_map,
            cwd: cwd.to_path_buf(),
        });
    }

    let tokens = shell_split(inner)?;
    let mut idx = 0;

    // Leading `KEY=VALUE` assignments emitted by `cargo -vv`.
    // Cargo's `CARGO_BIN_EXE_<bin-name>` preserves hyphens in binary names, so `-` is valid
    // after the first character.
    while idx < tokens.len() {
        let tok = &tokens[idx];
        if let Some((k, v)) = tok.split_once('=')
            && !k.is_empty()
            && !k.starts_with('-')
            && k.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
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

/// Finds the unquoted `&&` terminator ending one Windows `set KEY=VALUE&& ` segment.
fn find_cmd_env_separator(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut in_double = false;
    let mut i = 0;
    while i + 1 < bytes.len() {
        match bytes[i] {
            b'"' => {
                in_double = !in_double;
                i += 1;
            }
            b'&' if !in_double && bytes[i + 1] == b'&' => return Some(i),
            _ => i += 1,
        }
    }
    None
}

/// Windows command-line tokenizer preserving literal backslashes in paths while handling
/// both single-quoted (`'clap=D:\...\libclap.rlib'` emitted by Cargo's `shell_escape`)
/// and double-quoted arguments with `\"` escapes.
fn windows_cmd_split(input: &str) -> Option<Vec<String>> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        match ch {
            ' ' | '\t' | '\n' | '\r' if !in_single && !in_double => {
                if in_token {
                    tokens.push(std::mem::take(&mut current));
                    in_token = false;
                }
            }
            '\'' if !in_double => {
                in_token = true;
                in_single = !in_single;
            }
            '"' if !in_single => {
                in_token = true;
                in_double = !in_double;
            }
            '\\' if !in_single => {
                in_token = true;
                if chars.peek() == Some(&'"') {
                    chars.next();
                    current.push('"');
                } else {
                    current.push('\\');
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

/// Strips ANSI CSI escape sequences (e.g. `\x1b[1m\x1b[92mRunning\x1b[0m` emitted when
/// `CARGO_TERM_COLOR=always` is set in CI such as GitHub Actions' `dtolnay/rust-toolchain`).
/// Returns `Cow::Borrowed` with zero allocation when no ESC byte is present.
fn strip_ansi_escapes(input: &str) -> Cow<'_, str> {
    if !input.as_bytes().contains(&0x1b) {
        return Cow::Borrowed(input);
    }
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'[' {
            i += 2;
            while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                i += 1;
            }
            if i < bytes.len() {
                i += 1;
            }
            continue;
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    Cow::Owned(out)
}

/// Parses the `Running \`[KEY=VAL ...] rustc ... --print=crate-name\`` block emitted by
/// `cargo rustc -vv -- --print=crate-name`.
pub fn parse_cargo_vv_rustc_line(stderr: &str, cwd: &Path) -> Option<CapturedRustcInvocation> {
    let clean = strip_ansi_escapes(stderr);
    let matched = extract_running_blocks(&clean)
        .into_iter()
        .rfind(|inner| inner.contains(PROBE_PRINT_ARG))?;
    parse_running_block(matched, cwd)
}

/// Parses every `Running \`... rustc ...\`` invocation emitted by a multi-package
/// `cargo test --no-run -vv` build, used to capture workspace-unified compiler flags.
pub fn parse_all_cargo_vv_rustc_invocations(
    stderr: &str,
    cwd: &Path,
) -> Vec<CapturedRustcInvocation> {
    let clean = strip_ansi_escapes(stderr);
    extract_running_blocks(&clean)
        .into_iter()
        .filter_map(|inner| parse_running_block(inner, cwd))
        .filter(|cap| {
            cap.rustc
                .to_str()
                .and_then(|s| s.rsplit(['/', '\\']).next())
                .is_some_and(|name| name == "rustc" || name == "rustc.exe")
        })
        .collect()
}

/// Returns the `--crate-name <name>` argument from a captured `rustc` invocation, if present.
pub fn captured_crate_name(cap: &CapturedRustcInvocation) -> Option<&str> {
    cap.args
        .windows(2)
        .find_map(|pair| (pair[0] == "--crate-name").then_some(pair[1].as_str()))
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
    fn parses_multiline_description_with_backticks_and_hyphenated_bin_exe() {
        let stderr = "   Compiling tokio-stream v0.1.19\n\
     Running `CARGO=/usr/bin/cargo CARGO_BIN_EXE_test-cat=/tmp/test-cat CARGO_PKG_DESCRIPTION='Utilities to work with `Stream` and `tokio`.\n' CARGO_PKG_NAME=tokio-stream rustc --crate-name async_send_sync --edition=2021 tokio-stream/tests/async_send_sync.rs --test --print=crate-name`\n\
    Finished `dev` profile in 0.5s\n";

        let cap = parse_cargo_vv_rustc_line(stderr, Path::new("/repo")).expect("parsed multiline");
        assert_eq!(cap.rustc, PathBuf::from("rustc"));
        assert_eq!(
            cap.env.get("CARGO_BIN_EXE_test-cat").map(String::as_str),
            Some("/tmp/test-cat")
        );
        assert_eq!(
            cap.env.get("CARGO_PKG_DESCRIPTION").map(String::as_str),
            Some("Utilities to work with `Stream` and `tokio`.\n")
        );
        assert_eq!(captured_crate_name(&cap), Some("async_send_sync"));

        let all = parse_all_cargo_vv_rustc_invocations(stderr, Path::new("/repo"));
        assert_eq!(all.len(), 1);
    }

    #[test]
    fn parses_ansi_colored_cargo_vv_running_lines() {
        let stderr = "\x1b[1m\x1b[92m   Compiling\x1b[0m demo v0.1.0\n\
\x1b[1m\x1b[92m     Running\x1b[0m `CARGO=/usr/bin/cargo rustc --crate-name t1 --edition=2024 tests/t1.rs --test --print=crate-name`\n";

        let cap =
            parse_cargo_vv_rustc_line(stderr, Path::new("/repo")).expect("parsed colored line");
        assert_eq!(cap.rustc, PathBuf::from("rustc"));
        assert_eq!(captured_crate_name(&cap), Some("t1"));

        let all = parse_all_cargo_vv_rustc_invocations(stderr, Path::new("/repo"));
        assert_eq!(all.len(), 1);
    }

    #[test]
    fn parses_windows_cmd_cargo_vv_running_line() {
        let stderr = r#"   Compiling demo v0.1.0 (D:\a\demo)
     Running `set CARGO=C:\Users\runner\.cargo\bin\cargo.exe&& set "CARGO_MANIFEST_DIR=D:\a\My Demo"&& set CARGO_PKG_NAME=demo&& C:\Users\runner\.rustup\bin\rustc.exe --crate-name t1 --edition=2024 tests\t1.rs --crate-type bin --test --print=crate-name --extern 'demo=D:\a\demo\target\debug\deps\libdemo.rlib'`
"#;
        let cap = parse_cargo_vv_rustc_line(stderr, Path::new(r"D:\a\demo"))
            .expect("parsed windows cmd line");
        assert_eq!(
            cap.rustc,
            PathBuf::from(r"C:\Users\runner\.rustup\bin\rustc.exe")
        );
        assert_eq!(captured_crate_name(&cap), Some("t1"));
        assert_eq!(
            cap.env.get("CARGO_MANIFEST_DIR").map(String::as_str),
            Some(r"D:\a\My Demo")
        );
        assert!(cap.args.iter().any(|a| a == r"tests\t1.rs"));
        assert!(
            cap.args
                .iter()
                .any(|a| a == r"demo=D:\a\demo\target\debug\deps\libdemo.rlib")
        );
        assert!(!cap.args.iter().any(|a| a == PROBE_PRINT_ARG));

        let all = parse_all_cargo_vv_rustc_invocations(stderr, Path::new(r"D:\a\demo"));
        assert_eq!(all.len(), 1);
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

        let msvc = vec!["/NOLOGO".into(), "/OUT:C:\\target\\demo.exe".into()];
        assert_eq!(
            extract_linker_output_path(&msvc),
            Some(PathBuf::from("C:\\target\\demo.exe"))
        );
    }

    #[test]
    fn linker_env_var_formats_triple() {
        assert_eq!(
            linker_env_var_name("aarch64-apple-darwin"),
            "CARGO_TARGET_AARCH64_APPLE_DARWIN_LINKER"
        );
        assert!(supports_linker_shim("aarch64-apple-darwin"));
        assert!(supports_linker_shim("x86_64-unknown-linux-gnu"));
        assert!(!supports_linker_shim("x86_64-pc-windows-msvc"));
    }

    #[test]
    fn append_jsonl_line_preserves_every_record_under_concurrent_writers() {
        let dir =
            std::env::temp_dir().join(format!("galv-jsonl-concurrent-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let log_path = dir.join("events.jsonl");

        std::thread::scope(|scope| {
            for worker in 0..16u64 {
                let path_ref = &log_path;
                scope.spawn(move || {
                    for idx in 0..50u64 {
                        let rec = LinkerTimingRecord {
                            start_ms: worker * 100 + idx,
                            end_ms: worker * 100 + idx + 1,
                            duration_ms: 1,
                            output_path: Some(PathBuf::from(format!("/tmp/bin_{worker}_{idx}"))),
                            output_bytes: 1234,
                        };
                        let line = serde_json::to_string(&rec).unwrap();
                        append_jsonl_line(path_ref, &line);
                    }
                });
            }
        });

        let parsed = LinkerTimingRecord::read_jsonl(&log_path);
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(parsed.len(), 16 * 50);
    }
}
