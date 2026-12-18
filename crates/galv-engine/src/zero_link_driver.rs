use std::collections::HashSet;
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use galv_core::run_metrics::ZeroLinkEvent;

use crate::artifact_cache::sha256_hex;
use crate::linker_timer::{ENV_LINKER_LOG, ENV_REAL_LINKER, ENV_WRAPPER_MODE};

pub const ENV_ZERO_LINK_DIR: &str = "GALV_ZERO_LINK_DIR";
pub const ENV_ZERO_LINK_LOG: &str = "GALV_ZERO_LINK_LOG";
pub const ENV_ZERO_LINK_WS_CRATES: &str = "GALV_ZERO_LINK_WS_CRATES";
pub const ENV_ZERO_LINK_EXCLUDE: &str = "GALV_ZERO_LINK_EXCLUDE";
pub const ENV_ZERO_LINK_MAX_CACHE_MB: &str = "GALV_ZERO_LINK_MAX_CACHE_MB";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlatformLinker {
    MacOsMachO,
    LinuxElf,
    Unsupported,
}

impl PlatformLinker {
    pub const fn current() -> Self {
        #[cfg(target_os = "macos")]
        {
            Self::MacOsMachO
        }
        #[cfg(target_os = "linux")]
        {
            Self::LinuxElf
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            Self::Unsupported
        }
    }

    pub const fn dylib_ext(self) -> &'static str {
        match self {
            Self::MacOsMachO => "dylib",
            Self::LinuxElf => "so",
            Self::Unsupported => "so",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkPlan {
    PassThrough {
        reason: String,
    },
    Split {
        output_path: PathBuf,
        ext_rlibs: Vec<PathBuf>,
        ws_rlibs: Vec<PathBuf>,
        target_flags: Vec<String>,
        sys_libs: Vec<String>,
        hot_args: Vec<String>,
    },
}

/// Entry point invoked from `galv-link-shim` when `GALV_ZERO_LINK_DIR` is active.
///
/// Returns `Some(exit_code)` when handled by zero-link (including transparent fallback to
/// `real_linker` on any dynamic link error) or `None` when zero-link is inactive.
pub fn try_handle_zero_link(
    real_linker: &str,
    raw_args: &[String],
    output_path: Option<&Path>,
) -> Option<i32> {
    let dep_dir_raw = env::var(ENV_ZERO_LINK_DIR).ok()?;
    if dep_dir_raw.trim().is_empty() {
        return None;
    }
    let dep_dir = PathBuf::from(dep_dir_raw);
    let zl_log = env::var(ENV_ZERO_LINK_LOG).ok().map(PathBuf::from);

    let ws_crates: HashSet<String> = env::var(ENV_ZERO_LINK_WS_CRATES)
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    let excluded: HashSet<String> = env::var(ENV_ZERO_LINK_EXCLUDE)
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();

    let expanded = match expand_response_files(raw_args) {
        Ok(a) => a,
        Err(reason) => {
            append_zl_event(zl_log.as_deref(), &ZeroLinkEvent::PassThrough { reason });
            return Some(run_vanilla_linker(real_linker, raw_args));
        }
    };

    let plan = classify_invocation(
        &expanded,
        PlatformLinker::current(),
        &ws_crates,
        &excluded,
        output_path,
    );

    match plan {
        LinkPlan::PassThrough { reason } => {
            append_zl_event(zl_log.as_deref(), &ZeroLinkEvent::PassThrough { reason });
            Some(run_vanilla_linker(real_linker, raw_args))
        }
        LinkPlan::Split {
            output_path,
            ext_rlibs,
            ws_rlibs,
            target_flags,
            sys_libs,
            hot_args,
        } => {
            let platform = PlatformLinker::current();
            match execute_split_link(
                real_linker,
                platform,
                &dep_dir,
                &output_path,
                &ext_rlibs,
                &ws_rlibs,
                &target_flags,
                &sys_libs,
                &hot_args,
            ) {
                Ok(event) => {
                    append_zl_event(zl_log.as_deref(), &event);
                    Some(0)
                }
                Err(reason) => {
                    // Fail-closed: transparently fall back to unmodified vanilla static link.
                    append_zl_event(zl_log.as_deref(), &ZeroLinkEvent::Fallback { reason });
                    Some(run_vanilla_linker(real_linker, raw_args))
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_split_link(
    real_linker: &str,
    platform: PlatformLinker,
    dep_dir: &Path,
    output_path: &Path,
    ext_rlibs: &[PathBuf],
    ws_rlibs: &[PathBuf],
    target_flags: &[String],
    sys_libs: &[String],
    hot_args: &[String],
) -> Result<ZeroLinkEvent, String> {
    fs::create_dir_all(dep_dir).map_err(|e| format!("create dep-bundles dir: {e}"))?;

    // Tier 1: sysroot + third-party `.rlib`s (changes only on Cargo.lock / feature changes).
    let ext_hash = compute_bundle_hash(
        real_linker,
        platform,
        "ext",
        ext_rlibs,
        target_flags,
        sys_libs,
        None,
    )?;
    let ext_name = format!("libgalv_ext_{ext_hash}.{}", platform.dylib_ext());
    let ext_path = dep_dir.join(&ext_name);
    let (ext_built, ext_ms, ext_bytes) = ensure_bundle_built(
        real_linker,
        platform,
        dep_dir,
        &ext_path,
        &ext_name,
        ext_rlibs,
        target_flags,
        sys_libs,
        None,
    )?;

    // Tier 2 (optional): workspace member `.rlib`s linked against Tier 1.
    let (ws_path_opt, ws_built, ws_ms, ws_bytes) = if !ws_rlibs.is_empty() {
        let ws_hash = compute_bundle_hash(
            real_linker,
            platform,
            "ws",
            ws_rlibs,
            target_flags,
            sys_libs,
            Some(&ext_hash),
        )?;
        let ws_name = format!("libgalv_ws_{ws_hash}.{}", platform.dylib_ext());
        let ws_path = dep_dir.join(&ws_name);
        let (built, ms, bytes) = ensure_bundle_built(
            real_linker,
            platform,
            dep_dir,
            &ws_path,
            &ws_name,
            ws_rlibs,
            target_flags,
            sys_libs,
            Some(&ext_path),
        )?;
        (Some(ws_path), built, ms, bytes)
    } else {
        (None, false, 0, 0)
    };

    // Hot executable link: crate's `.rcgu.o` objects + Tier 1 (+ Tier 2 if present).
    // If the crate defines a custom `#[global_allocator]`, `rustc` marks `___rust_alloc*`
    // as `private external` (Mach-O `N_PEXT`) / `STV_HIDDEN` (ELF) in its `.rcgu.o`.
    // Promote those specific allocator hooks to default external visibility in temporary
    // `.o` copies so `libgalv_ext` (`libstd`) resolves allocations into the custom allocator.
    let (mut cmd_args, _patched_obj_guards) =
        promote_hidden_rust_alloc_symbols(hot_args, platform, dep_dir)?;
    let hot_start = Instant::now();
    match platform {
        PlatformLinker::MacOsMachO => {
            if let Some(ws_path) = &ws_path_opt {
                cmd_args.push(ws_path.to_string_lossy().to_string());
            }
            cmd_args.push(ext_path.to_string_lossy().to_string());
            cmd_args.push(format!("-Wl,-rpath,{}", dep_dir.display()));
            cmd_args.push("-Wl,-export_dynamic".to_string());
        }
        PlatformLinker::LinuxElf => {
            cmd_args.push("-Wl,--no-as-needed".to_string());
            if let Some(ws_path) = &ws_path_opt {
                cmd_args.push(ws_path.to_string_lossy().to_string());
            }
            cmd_args.push(ext_path.to_string_lossy().to_string());
            cmd_args.push(format!("-Wl,-rpath,{}", dep_dir.display()));
            cmd_args.push("-Wl,-export-dynamic".to_string());
        }
        PlatformLinker::Unsupported => return Err("unsupported platform".to_string()),
    }

    let hot_out = run_linker_with_rsp_if_needed(real_linker, &cmd_args, dep_dir, "hot")?;
    let hot_link_ms = hot_start.elapsed().as_millis() as u64;
    if !hot_out.status.success() {
        let stderr_head = first_error_snippet(&String::from_utf8_lossy(&hot_out.stderr));
        return Err(format!("hot link failed: {stderr_head}"));
    }

    let output_bytes = fs::metadata(output_path).map(|m| m.len()).unwrap_or(0);

    // Keep dep-bundles for the lifetime of `target/galv/` (wiped cleanly by `cargo clean`)
    // so Cargo-fresh executables referencing `@rpath/libgalv_*.{dylib,so}` never break at launch
    // and advisory lockfiles never suffer inode unlink races.
    Ok(ZeroLinkEvent::HotLink {
        ext_bundle_built: ext_built,
        ext_bundle_ms: ext_ms,
        ext_bundle_bytes: ext_bytes,
        ext_rlib_count: ext_rlibs.len(),
        ws_bundle_built: ws_built,
        ws_bundle_ms: ws_ms,
        ws_bundle_bytes: ws_bytes,
        ws_rlib_count: ws_rlibs.len(),
        hot_link_ms,
        output_bytes,
    })
}

#[allow(clippy::too_many_arguments)]
fn ensure_bundle_built(
    real_linker: &str,
    platform: PlatformLinker,
    dep_dir: &Path,
    bundle_path: &Path,
    bundle_name: &str,
    rlibs: &[PathBuf],
    target_flags: &[String],
    sys_libs: &[String],
    parent_bundle: Option<&Path>,
) -> Result<(bool, u64, u64), String> {
    if let Ok(meta) = fs::metadata(bundle_path)
        && meta.is_file()
    {
        return Ok((false, 0, meta.len()));
    }

    let lock_path = dep_dir.join(format!("{bundle_name}.lock"));
    let _guard = AdvisoryLock::acquire(&lock_path)?;

    // Double-checked locking: another parallel rustc worker may have finished it.
    if let Ok(meta) = fs::metadata(bundle_path)
        && meta.is_file()
    {
        return Ok((false, 0, meta.len()));
    }

    let pid = std::process::id();
    let stage_path = dep_dir.join(format!(".stage-{pid}-{bundle_name}"));
    let _ = fs::remove_file(&stage_path);

    let cmd_args = build_bundle_linker_args(
        platform,
        &stage_path,
        bundle_name,
        rlibs,
        target_flags,
        sys_libs,
        parent_bundle,
    );

    let started = Instant::now();
    let out = run_linker_with_rsp_if_needed(real_linker, &cmd_args, dep_dir, "bundle")?;
    let elapsed_ms = started.elapsed().as_millis() as u64;
    if !out.status.success() {
        let _ = fs::remove_file(&stage_path);
        let stderr_head = first_error_snippet(&String::from_utf8_lossy(&out.stderr));
        return Err(format!(
            "bundle build ({bundle_name}) failed: {stderr_head}"
        ));
    }

    let bytes = fs::metadata(&stage_path).map(|m| m.len()).unwrap_or(0);
    if let Err(err) = fs::rename(&stage_path, bundle_path) {
        let _ = fs::remove_file(&stage_path);
        if bundle_path.is_file() {
            let existing = fs::metadata(bundle_path).map(|m| m.len()).unwrap_or(bytes);
            return Ok((false, 0, existing));
        }
        return Err(format!("atomic rename bundle: {err}"));
    }

    Ok((true, elapsed_ms, bytes))
}

/// Builds the platform-specific `cc` argument vector to link `rlibs` into one shared library.
pub fn build_bundle_linker_args(
    platform: PlatformLinker,
    stage_path: &Path,
    bundle_name: &str,
    rlibs: &[PathBuf],
    target_flags: &[String],
    sys_libs: &[String],
    parent_bundle: Option<&Path>,
) -> Vec<String> {
    let mut args = Vec::with_capacity(rlibs.len() * 2 + target_flags.len() + sys_libs.len() + 16);
    match platform {
        PlatformLinker::MacOsMachO => {
            args.push("-dynamiclib".to_string());
            args.extend(target_flags.iter().cloned());
            args.push("-Wl,-undefined,dynamic_lookup".to_string());
            args.push(format!("-Wl,-install_name,@rpath/{bundle_name}"));
            args.push("-o".to_string());
            args.push(stage_path.to_string_lossy().to_string());
            for rlib in rlibs {
                args.push(format!("-Wl,-force_load,{}", rlib.display()));
            }
            if let Some(parent) = parent_bundle {
                args.push(parent.to_string_lossy().to_string());
            }
            args.extend(sys_libs.iter().cloned());
        }
        PlatformLinker::LinuxElf => {
            args.push("-shared".to_string());
            args.extend(target_flags.iter().cloned());
            args.push("-Wl,--allow-shlib-undefined".to_string());
            args.push(format!("-Wl,-soname,{bundle_name}"));
            args.push("-o".to_string());
            args.push(stage_path.to_string_lossy().to_string());
            args.push("-Wl,--whole-archive".to_string());
            for rlib in rlibs {
                args.push(rlib.to_string_lossy().to_string());
            }
            args.push("-Wl,--no-whole-archive".to_string());
            if let Some(parent) = parent_bundle {
                args.push("-Wl,--no-as-needed".to_string());
                args.push(parent.to_string_lossy().to_string());
            }
            args.extend(sys_libs.iter().cloned());
        }
        PlatformLinker::Unsupported => {}
    }
    args
}

/// Expands `@response_file` arguments recursively using POSIX shell quoting rules used by `rustc`.
pub fn expand_response_files(args: &[String]) -> Result<Vec<String>, String> {
    let mut out = Vec::with_capacity(args.len());
    expand_response_files_depth(args, 0, &mut out)?;
    Ok(out)
}

fn expand_response_files_depth(
    args: &[String],
    depth: usize,
    out: &mut Vec<String>,
) -> Result<(), String> {
    if depth > 4 {
        return Err("response file nesting exceeded".to_string());
    }
    for arg in args {
        if let Some(rsp_path) = arg.strip_prefix('@')
            && !rsp_path.is_empty()
        {
            let content = fs::read_to_string(rsp_path)
                .map_err(|e| format!("read response file {rsp_path}: {e}"))?;
            let tokens = parse_response_file(&content);
            expand_response_files_depth(&tokens, depth + 1, out)?;
        } else {
            out.push(arg.clone());
        }
    }
    Ok(())
}

/// Parses a `rustc`-generated `@linker-arguments` response file.
pub fn parse_response_file(content: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = content.chars().peekable();

    while let Some(ch) = chars.next() {
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                cur.push(ch);
            }
        } else if in_double {
            if ch == '\\' {
                if let Some(&next) = chars.peek()
                    && matches!(next, '"' | '\\' | '$' | '`')
                {
                    cur.push(next);
                    chars.next();
                    continue;
                }
                cur.push(ch);
            } else if ch == '"' {
                in_double = false;
            } else {
                cur.push(ch);
            }
        } else {
            match ch {
                '\'' => in_single = true,
                '"' => in_double = true,
                '\\' => {
                    if let Some(next) = chars.next() {
                        cur.push(next);
                    }
                }
                c if c.is_ascii_whitespace() => {
                    if !cur.is_empty() {
                        tokens.push(std::mem::take(&mut cur));
                    }
                }
                _ => cur.push(ch),
            }
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

/// Pure classifier deciding whether a linker invocation is eligible for 2-tier `--zero-link`
/// splitting and partitioning arguments into Tier 1 (`ext_rlibs`), Tier 2 (`ws_rlibs`),
/// `target_flags`, `sys_libs`, and `hot_args`.
pub fn classify_invocation(
    expanded_args: &[String],
    platform: PlatformLinker,
    ws_crates: &HashSet<String>,
    excluded_crates: &HashSet<String>,
    output_hint: Option<&Path>,
) -> LinkPlan {
    if platform == PlatformLinker::Unsupported {
        return LinkPlan::PassThrough {
            reason: "unsupported platform".to_string(),
        };
    }

    let out_path = extract_output_path(expanded_args)
        .or_else(|| output_hint.map(Path::to_path_buf))
        .unwrap_or_default();
    if out_path.as_os_str().is_empty() {
        return LinkPlan::PassThrough {
            reason: "no output path".to_string(),
        };
    }

    let out_name = out_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();

    if out_name.contains("build-script-") || out_name.contains("build_script_") {
        return LinkPlan::PassThrough {
            reason: "build script".to_string(),
        };
    }

    if out_name.ends_with(".dylib")
        || out_name.ends_with(".so")
        || out_name.ends_with(".dll")
        || out_name.ends_with(".a")
        || out_name.ends_with(".rlib")
        || out_name.contains(".so.")
    {
        return LinkPlan::PassThrough {
            reason: "non-executable output".to_string(),
        };
    }

    if !excluded_crates.is_empty() {
        let cargo_pkg = env::var("CARGO_PKG_NAME").ok();
        let out_stem_norm = out_name
            .rsplit_once('-')
            .map(|(prefix, hash)| {
                if hash.len() >= 8 && hash.chars().all(|c| c.is_ascii_hexdigit()) {
                    prefix
                } else {
                    out_name
                }
            })
            .unwrap_or(out_name)
            .replace('-', "_");
        for ex in excluded_crates {
            let ex_norm = ex.replace('-', "_");
            if cargo_pkg.as_deref() == Some(ex.as_str())
                || cargo_pkg
                    .as_deref()
                    .is_some_and(|p| p.replace('-', "_") == ex_norm)
                || out_stem_norm == ex_norm
            {
                return LinkPlan::PassThrough {
                    reason: format!("excluded crate {ex}"),
                };
            }
        }
    }

    for arg in expanded_args {
        if matches!(
            arg.as_str(),
            "-shared" | "-dynamiclib" | "-bundle" | "-r" | "-Wl,-r" | "-static" | "--static"
        ) {
            return LinkPlan::PassThrough {
                reason: format!("incompatible flag {arg}"),
            };
        }
        if arg == "-T"
            || arg == "--script"
            || arg.starts_with("--script=")
            || arg.starts_with("-Wl,-T")
        {
            return LinkPlan::PassThrough {
                reason: "custom linker script".to_string(),
            };
        }
    }

    let mut ext_rlibs = Vec::new();
    let mut ws_rlibs = Vec::new();
    let mut target_flags = Vec::new();
    let mut sys_libs = Vec::new();
    let mut hot_args = Vec::with_capacity(expanded_args.len());

    let mut i = 0;
    while i < expanded_args.len() {
        let arg = &expanded_args[i];

        // Handle two-token linker flags cleanly so neither token gets misclassified.
        if matches!(
            arg.as_str(),
            "-arch" | "-target" | "-isysroot" | "-syslibroot"
        ) {
            target_flags.push(arg.clone());
            hot_args.push(arg.clone());
            if let Some(val) = expanded_args.get(i + 1) {
                target_flags.push(val.clone());
                hot_args.push(val.clone());
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }

        if arg == "-framework" || arg == "-weak_framework" {
            sys_libs.push(arg.clone());
            hot_args.push(arg.clone());
            if let Some(val) = expanded_args.get(i + 1) {
                sys_libs.push(val.clone());
                hot_args.push(val.clone());
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }

        if arg == "-o" {
            hot_args.push(arg.clone());
            if let Some(val) = expanded_args.get(i + 1) {
                hot_args.push(val.clone());
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }

        if arg.ends_with(".rlib") && !arg.starts_with('-') {
            let rlib_path = PathBuf::from(arg);
            let crate_name = rlib_crate_name(&rlib_path);
            if crate_name.as_deref() == Some("linkme") {
                return LinkPlan::PassThrough {
                    reason: "linkme distributed linker sections".to_string(),
                };
            }
            if crate_name
                .as_deref()
                .is_some_and(|name| ws_crates.contains(name))
            {
                ws_rlibs.push(rlib_path);
            } else {
                ext_rlibs.push(rlib_path);
            }
            i += 1;
            continue;
        }

        if arg.starts_with("-mmacosx-version-min=")
            || arg.starts_with("--target=")
            || matches!(arg.as_str(), "-m64" | "-m32" | "-nodefaultlibs")
        {
            target_flags.push(arg.clone());
            hot_args.push(arg.clone());
            i += 1;
            continue;
        }

        if arg.starts_with("-l")
            || arg.starts_with("-L")
            || arg.starts_with("-F")
            || arg.starts_with("-Wl,-framework,")
            || arg == "-pthread"
        {
            sys_libs.push(arg.clone());
            hot_args.push(arg.clone());
            i += 1;
            continue;
        }

        hot_args.push(arg.clone());
        i += 1;
    }

    if ext_rlibs.len() < 2 {
        return LinkPlan::PassThrough {
            reason: "fewer than 2 external rlibs".to_string(),
        };
    }

    LinkPlan::Split {
        output_path: out_path,
        ext_rlibs,
        ws_rlibs,
        target_flags,
        sys_libs,
        hot_args,
    }
}

/// Extracts normalized crate name from `lib<crate>-<hash>.rlib` or `lib<crate>.rlib`.
pub fn rlib_crate_name(path: &Path) -> Option<String> {
    let fname = path.file_name()?.to_str()?;
    let stem = fname.strip_prefix("lib")?.strip_suffix(".rlib")?;
    let name = match stem.rsplit_once('-') {
        Some((prefix, hash)) if hash.len() >= 8 && hash.chars().all(|c| c.is_ascii_hexdigit()) => {
            prefix
        }
        _ => stem,
    };
    Some(name.replace('-', "_"))
}

fn extract_output_path(args: &[String]) -> Option<PathBuf> {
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

fn compute_bundle_hash(
    real_linker: &str,
    platform: PlatformLinker,
    tier: &str,
    rlibs: &[PathBuf],
    target_flags: &[String],
    sys_libs: &[String],
    parent_hash: Option<&str>,
) -> Result<String, String> {
    let mut buf = Vec::with_capacity(rlibs.len() * 96);
    buf.extend_from_slice(real_linker.as_bytes());
    buf.push(0);
    buf.extend_from_slice(tier.as_bytes());
    buf.push(0);
    buf.extend_from_slice(platform.dylib_ext().as_bytes());
    buf.push(0);
    if let Some(ph) = parent_hash {
        buf.extend_from_slice(ph.as_bytes());
    }
    buf.push(1);
    for f in target_flags {
        buf.extend_from_slice(f.as_bytes());
        buf.push(0);
    }
    buf.push(2);
    // Preserve exact native library & non-ephemeral `-L` search path ordering so SDK/vendor
    // overrides invalidate the bundle key, while skipping per-invocation ephemeral
    // `rustc<RANDOM>` temporary directories.
    let mut j = 0;
    while j < sys_libs.len() {
        let s = &sys_libs[j];
        if s == "-framework" || s == "-weak_framework" {
            if let Some(val) = sys_libs.get(j + 1) {
                buf.extend_from_slice(s.as_bytes());
                buf.push(b':');
                buf.extend_from_slice(val.as_bytes());
                buf.push(0);
                j += 2;
                continue;
            }
        } else if let Some(dir) = s.strip_prefix("-L") {
            if !is_ephemeral_rustc_temp_dir(dir) {
                buf.extend_from_slice(s.as_bytes());
                buf.push(0);
            }
        } else if s.starts_with("-l")
            || s.starts_with("-F")
            || s.starts_with("-Wl,-framework,")
            || s == "-pthread"
        {
            buf.extend_from_slice(s.as_bytes());
            buf.push(0);
        }
        j += 1;
    }
    buf.push(3);
    let mut stamped: Vec<(String, u64, u128)> = Vec::with_capacity(rlibs.len());
    for rlib in rlibs {
        let canon = fs::canonicalize(rlib).unwrap_or_else(|_| rlib.clone());
        let meta =
            fs::metadata(&canon).map_err(|e| format!("stat rlib {}: {e}", canon.display()))?;
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        stamped.push((canon.to_string_lossy().to_string(), meta.len(), mtime));
    }
    stamped.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    for (path_s, len, mtime) in &stamped {
        buf.extend_from_slice(path_s.as_bytes());
        buf.push(b':');
        buf.extend_from_slice(&len.to_le_bytes());
        buf.extend_from_slice(&mtime.to_le_bytes());
        buf.push(0);
    }
    let full = sha256_hex(&[&buf]);
    Ok(full[..16].to_string())
}

fn is_ephemeral_rustc_temp_dir(path: &str) -> bool {
    let trimmed = path.trim();
    Path::new(trimmed)
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| name.starts_with("rustc") && name.len() == 11)
}

fn run_linker_with_rsp_if_needed(
    real_linker: &str,
    args: &[String],
    scratch_dir: &Path,
    tag: &str,
) -> Result<std::process::Output, String> {
    let mut cmd = Command::new(real_linker);
    strip_galv_wrapper_env(&mut cmd);

    // Use a temporary @response file for large linker commands (e.g. burn's 236 rlibs) to
    // stay well under OS ARG_MAX limits.
    let rsp_guard = if args.len() > 48 {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let rsp_path = scratch_dir.join(format!(".rsp-{tag}-{}-{nanos}.txt", std::process::id()));
        let mut body = String::new();
        for a in args {
            body.push('"');
            for ch in a.chars() {
                if ch == '"' || ch == '\\' {
                    body.push('\\');
                }
                body.push(ch);
            }
            body.push_str("\"\n");
        }
        fs::write(&rsp_path, body).map_err(|e| format!("write response file: {e}"))?;
        cmd.arg(format!("@{}", rsp_path.display()));
        Some(TempFileGuard(rsp_path))
    } else {
        cmd.args(args);
        None
    };

    let output = cmd
        .output()
        .map_err(|e| format!("spawn {real_linker}: {e}"))?;
    drop(rsp_guard);
    Ok(output)
}

fn run_vanilla_linker(real_linker: &str, raw_args: &[String]) -> i32 {
    let mut cmd = Command::new(real_linker);
    cmd.args(raw_args);
    strip_galv_wrapper_env(&mut cmd);
    match cmd.status() {
        Ok(s) => s.code().unwrap_or(1),
        Err(err) => {
            eprintln!("galv linker wrapper: failed to exec {real_linker}: {err}");
            1
        }
    }
}

fn strip_galv_wrapper_env(cmd: &mut Command) {
    cmd.env_remove(ENV_WRAPPER_MODE)
        .env_remove(ENV_LINKER_LOG)
        .env_remove(ENV_REAL_LINKER)
        .env_remove(ENV_ZERO_LINK_DIR)
        .env_remove(ENV_ZERO_LINK_LOG)
        .env_remove(ENV_ZERO_LINK_WS_CRATES)
        .env_remove(ENV_ZERO_LINK_EXCLUDE)
        .env_remove(ENV_ZERO_LINK_MAX_CACHE_MB);
}

fn append_zl_event(log_path: Option<&Path>, event: &ZeroLinkEvent) {
    let Some(path) = log_path else {
        return;
    };
    if let Ok(line) = serde_json::to_string(event)
        && let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path)
    {
        let _ = writeln!(file, "{line}");
    }
}

fn first_error_snippet(stderr: &str) -> String {
    for line in stderr.lines() {
        let t = line.trim();
        if t.contains("error:") || t.contains("Undefined symbols") || t.contains("undefined") {
            return t.chars().take(160).collect();
        }
    }
    stderr
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("unknown linker error")
        .chars()
        .take(160)
        .collect()
}

struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Scans hot `.o` files in `hot_args` for hidden (`N_PEXT` on Mach-O / `STV_HIDDEN` on ELF)
/// Rust global allocator hooks (`___rust_alloc`, `___rust_dealloc`, `___rust_realloc`,
/// `___rust_alloc_zeroed`, `___rust_alloc_error_handler`). Any `.o` that hides those hooks is
/// copied into `scratch_dir` with default external visibility on those exact symbols so
/// `libstd` inside `libgalv_ext` resolves back into custom `#[global_allocator]` crates cleanly.
fn promote_hidden_rust_alloc_symbols(
    hot_args: &[String],
    platform: PlatformLinker,
    scratch_dir: &Path,
) -> Result<(Vec<String>, Vec<TempFileGuard>), String> {
    let mut out_args = Vec::with_capacity(hot_args.len());
    let mut guards = Vec::new();
    let pid = std::process::id();

    for (idx, arg) in hot_args.iter().enumerate() {
        if arg.ends_with(".o") && !arg.starts_with('-') {
            let path = Path::new(arg);
            if let Ok(mut bytes) = fs::read(path) {
                let patched = match platform {
                    PlatformLinker::MacOsMachO => unhide_macho64_alloc_syms(&mut bytes),
                    PlatformLinker::LinuxElf => unhide_elf64_alloc_syms(&mut bytes),
                    PlatformLinker::Unsupported => false,
                };
                if patched {
                    let nanos = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map(|d| d.as_nanos())
                        .unwrap_or(0);
                    let patched_path =
                        scratch_dir.join(format!(".alloc-vis-{pid}-{idx}-{nanos}.o"));
                    fs::write(&patched_path, &bytes)
                        .map_err(|e| format!("write visibility-patched object: {e}"))?;
                    out_args.push(patched_path.to_string_lossy().to_string());
                    guards.push(TempFileGuard(patched_path));
                    continue;
                }
            }
        }
        out_args.push(arg.clone());
    }

    Ok((out_args, guards))
}

fn is_rust_alloc_hook_symbol(sym: &str) -> bool {
    sym.contains("__rust_alloc") || sym.contains("__rust_dealloc") || sym.contains("__rust_realloc")
}

/// Clears `N_PEXT` (`0x10`) on hidden Rust allocator hook symbols in a 64-bit little-endian Mach-O object.
pub fn unhide_macho64_alloc_syms(bytes: &mut [u8]) -> bool {
    const MH_MAGIC_64: u32 = 0xfeed_facf;
    const LC_SYMTAB: u32 = 0x02;
    const N_EXT: u8 = 0x01;
    const N_PEXT: u8 = 0x10;

    if bytes.len() < 32 {
        return false;
    }
    let magic = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    if magic != MH_MAGIC_64 {
        return false;
    }
    let ncmds = u32::from_le_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]) as usize;
    let mut offset = 32usize;
    let mut symtab = None;

    for _ in 0..ncmds {
        if offset + 8 > bytes.len() {
            break;
        }
        let cmd = u32::from_le_bytes([
            bytes[offset],
            bytes[offset + 1],
            bytes[offset + 2],
            bytes[offset + 3],
        ]);
        let cmdsize = u32::from_le_bytes([
            bytes[offset + 4],
            bytes[offset + 5],
            bytes[offset + 6],
            bytes[offset + 7],
        ]) as usize;
        if cmdsize < 8 || offset + cmdsize > bytes.len() {
            break;
        }
        if cmd == LC_SYMTAB && cmdsize >= 24 {
            let symoff = u32::from_le_bytes([
                bytes[offset + 8],
                bytes[offset + 9],
                bytes[offset + 10],
                bytes[offset + 11],
            ]) as usize;
            let nsyms = u32::from_le_bytes([
                bytes[offset + 12],
                bytes[offset + 13],
                bytes[offset + 14],
                bytes[offset + 15],
            ]) as usize;
            let stroff = u32::from_le_bytes([
                bytes[offset + 16],
                bytes[offset + 17],
                bytes[offset + 18],
                bytes[offset + 19],
            ]) as usize;
            let strsize = u32::from_le_bytes([
                bytes[offset + 20],
                bytes[offset + 21],
                bytes[offset + 22],
                bytes[offset + 23],
            ]) as usize;
            symtab = Some((symoff, nsyms, stroff, strsize));
            break;
        }
        offset += cmdsize;
    }

    let Some((symoff, nsyms, stroff, strsize)) = symtab else {
        return false;
    };
    if stroff + strsize > bytes.len() || symoff + nsyms.saturating_mul(16) > bytes.len() {
        return false;
    }

    let mut modified = false;
    for i in 0..nsyms {
        let entry = symoff + i * 16;
        let n_type = bytes[entry + 4];
        if (n_type & (N_EXT | N_PEXT)) != (N_EXT | N_PEXT) {
            continue;
        }
        let n_strx = u32::from_le_bytes([
            bytes[entry],
            bytes[entry + 1],
            bytes[entry + 2],
            bytes[entry + 3],
        ]) as usize;
        if n_strx >= strsize {
            continue;
        }
        let str_slice = &bytes[stroff + n_strx..stroff + strsize];
        let end = str_slice
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(str_slice.len());
        if let Ok(name) = std::str::from_utf8(&str_slice[..end])
            && is_rust_alloc_hook_symbol(name)
        {
            bytes[entry + 4] = n_type & !N_PEXT;
            modified = true;
        }
    }
    modified
}

/// Clears `STV_HIDDEN` (`2`) to `STV_DEFAULT` (`0`) on hidden Rust allocator hook symbols in a
/// 64-bit little-endian ELF object.
pub fn unhide_elf64_alloc_syms(bytes: &mut [u8]) -> bool {
    const SHT_SYMTAB: u32 = 2;
    const STV_HIDDEN: u8 = 2;

    if bytes.len() < 64 || &bytes[0..4] != b"\x7fELF" || bytes[4] != 2 || bytes[5] != 1 {
        return false;
    }
    let e_shoff = u64::from_le_bytes(bytes[40..48].try_into().unwrap()) as usize;
    let e_shentsize = u16::from_le_bytes([bytes[58], bytes[59]]) as usize;
    let e_shnum = u16::from_le_bytes([bytes[60], bytes[61]]) as usize;
    if e_shentsize < 64 || e_shoff + e_shentsize.saturating_mul(e_shnum) > bytes.len() {
        return false;
    }

    let mut symtab_sec = None;
    for i in 0..e_shnum {
        let sh = e_shoff + i * e_shentsize;
        let sh_type = u32::from_le_bytes(bytes[sh + 4..sh + 8].try_into().unwrap());
        if sh_type == SHT_SYMTAB {
            let sh_offset =
                u64::from_le_bytes(bytes[sh + 24..sh + 32].try_into().unwrap()) as usize;
            let sh_size = u64::from_le_bytes(bytes[sh + 32..sh + 40].try_into().unwrap()) as usize;
            let sh_link = u32::from_le_bytes(bytes[sh + 40..sh + 44].try_into().unwrap()) as usize;
            let sh_entsize =
                u64::from_le_bytes(bytes[sh + 56..sh + 64].try_into().unwrap()) as usize;
            symtab_sec = Some((sh_offset, sh_size, sh_link, sh_entsize));
            break;
        }
    }

    let Some((sym_off, sym_size, str_idx, entsize)) = symtab_sec else {
        return false;
    };
    if entsize < 24 || str_idx >= e_shnum || sym_off + sym_size > bytes.len() {
        return false;
    }
    let str_sh = e_shoff + str_idx * e_shentsize;
    let str_off = u64::from_le_bytes(bytes[str_sh + 24..str_sh + 32].try_into().unwrap()) as usize;
    let str_size = u64::from_le_bytes(bytes[str_sh + 32..str_sh + 40].try_into().unwrap()) as usize;
    if str_off + str_size > bytes.len() {
        return false;
    }

    let count = sym_size / entsize;
    let mut modified = false;
    for i in 0..count {
        let entry = sym_off + i * entsize;
        let st_other = bytes[entry + 5];
        if (st_other & 0x03) != STV_HIDDEN {
            continue;
        }
        let st_name = u32::from_le_bytes(bytes[entry..entry + 4].try_into().unwrap()) as usize;
        if st_name >= str_size {
            continue;
        }
        let str_slice = &bytes[str_off + st_name..str_off + str_size];
        let end = str_slice
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(str_slice.len());
        if let Ok(name) = std::str::from_utf8(&str_slice[..end])
            && is_rust_alloc_hook_symbol(name)
        {
            bytes[entry + 5] = st_other & !0x03;
            modified = true;
        }
    }
    modified
}

pub struct AdvisoryLock {
    _file: File,
}

impl AdvisoryLock {
    pub fn acquire(lock_path: &Path) -> Result<Self, String> {
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(lock_path)
            .map_err(|e| format!("open lock {}: {e}", lock_path.display()))?;

        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            // POSIX/BSD LOCK_EX == 2 on both macOS and Linux.
            const LOCK_EX: i32 = 2;
            unsafe extern "C" {
                fn flock(fd: i32, operation: i32) -> i32;
            }
            let rc = unsafe { flock(file.as_raw_fd(), LOCK_EX) };
            if rc != 0 {
                return Err(format!("flock {} failed", lock_path.display()));
            }
        }

        Ok(Self { _file: file })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_quoted_and_escaped_response_files() {
        let rsp =
            "\"/path/with spaces/foo.o\"\n/plain/bar.rlib\n'-Wl,-dead_strip'\n-o\n/tmp/my\\ bin\n";
        let tokens = parse_response_file(rsp);
        assert_eq!(
            tokens,
            vec![
                "/path/with spaces/foo.o",
                "/plain/bar.rlib",
                "-Wl,-dead_strip",
                "-o",
                "/tmp/my bin",
            ]
        );
    }

    #[test]
    fn extracts_rlib_crate_name_stripping_hash() {
        assert_eq!(
            rlib_crate_name(Path::new("/deps/libburn_core-a1b2c3d4e5f60718.rlib")),
            Some("burn_core".to_string())
        );
        assert_eq!(
            rlib_crate_name(Path::new("/deps/libmy-crate-1234567890abcdef.rlib")),
            Some("my_crate".to_string())
        );
    }

    #[test]
    fn classifies_two_tier_ext_vs_ws_and_preserves_c_archives() {
        let args: Vec<String> = [
            "/tmp/symbols.o",
            "/tmp/test.rcgu.o",
            "/deps/libmy_ws-0123456789abcdef.rlib",
            "/deps/libserde-0123456789abcdef.rlib",
            "/sysroot/libstd-0123456789abcdef.rlib",
            "/deps/libsqlite3.a",
            "-arch",
            "arm64",
            "-mmacosx-version-min=11.0.0",
            "-framework",
            "Security",
            "-lSystem",
            "-o",
            "/tmp/target/debug/deps/app-1234",
        ]
        .into_iter()
        .map(str::to_string)
        .collect();

        let ws: HashSet<String> = ["my_ws".to_string()].into_iter().collect();
        let plan = classify_invocation(
            &args,
            PlatformLinker::MacOsMachO,
            &ws,
            &HashSet::new(),
            None,
        );
        match plan {
            LinkPlan::Split {
                ext_rlibs,
                ws_rlibs,
                hot_args,
                sys_libs,
                target_flags,
                ..
            } => {
                assert_eq!(ext_rlibs.len(), 2);
                assert_eq!(ws_rlibs.len(), 1);
                assert!(hot_args.contains(&"/deps/libsqlite3.a".to_string()));
                assert!(sys_libs.contains(&"-framework".to_string()));
                assert!(sys_libs.contains(&"Security".to_string()));
                assert!(target_flags.contains(&"-arch".to_string()));
                assert!(target_flags.contains(&"arm64".to_string()));
            }
            LinkPlan::PassThrough { reason } => panic!("expected Split, got PassThrough({reason})"),
        }
    }

    #[test]
    fn passes_through_build_scripts_shared_libs_and_linkme() {
        let ws = HashSet::new();
        let ex = HashSet::new();

        let build_script: Vec<String> = [
            "/deps/liba-12345678.rlib",
            "/deps/libb-12345678.rlib",
            "-o",
            "/target/debug/build/foo/build-script-build",
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        assert!(matches!(
            classify_invocation(&build_script, PlatformLinker::MacOsMachO, &ws, &ex, None),
            LinkPlan::PassThrough { .. }
        ));

        let with_linkme: Vec<String> = [
            "/deps/liblinkme-1234567890abcdef.rlib",
            "/deps/libstd-1234567890abcdef.rlib",
            "-o",
            "/target/debug/deps/app",
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        assert!(matches!(
            classify_invocation(&with_linkme, PlatformLinker::MacOsMachO, &ws, &ex, None),
            LinkPlan::PassThrough { .. }
        ));
    }
}
