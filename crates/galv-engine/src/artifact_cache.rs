use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use galv_core::workspace_graph::TargetInfo;
use serde::{Deserialize, Serialize};

use crate::EngineError;

/// Content-addressed warm cache slot under `<target_dir>/galv/cache/<pkg>-s<k>-<fp16>/`
/// for a single `(crate, shard, fingerprint)` generation.
///
/// Using a fingerprint-keyed directory prevents concurrent runs with different shard counts
/// or build profiles from mutating each other's metadata or binary in place; callers also
/// pin validated binaries into their run-owned `bins_dir` via hardlink/copy before execution.
#[derive(Debug, Clone)]
pub struct CacheSlot {
    pub dir: PathBuf,
    pub bin_path: PathBuf,
    pub dep_info_path: PathBuf,
    pub meta_path: PathBuf,
    pub prefix: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DepStamp {
    pub path: PathBuf,
    pub len: u64,
    pub mtime_nanos: u128,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvDepStamp {
    pub key: String,
    pub value: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedArtifactMeta {
    pub fingerprint: String,
    pub deps: Vec<DepStamp>,
    #[serde(default)]
    pub env_deps: Vec<EnvDepStamp>,
    pub target_name: String,
    pub runtime_env: BTreeMap<String, String>,
    pub fused_mod_map: HashMap<String, String>,
    #[serde(default)]
    pub fused_targets: Vec<TargetInfo>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedDepInfo {
    pub paths: Vec<PathBuf>,
    pub env_deps: Vec<EnvDepStamp>,
    pub incomplete: bool,
}

impl CacheSlot {
    pub fn for_shard(
        cache_dir: &Path,
        pkg_slug: &str,
        shard_idx: usize,
        fingerprint: &str,
    ) -> Self {
        let prefix = format!("{pkg_slug}-s{shard_idx}-");
        let short_fp = &fingerprint[..fingerprint.len().min(16)];
        let dir = cache_dir.join(format!("{prefix}{short_fp}"));
        let exe_ext = std::env::consts::EXE_SUFFIX;
        Self {
            bin_path: dir.join(format!("shard{exe_ext}")),
            dep_info_path: dir.join("shard.d"),
            meta_path: dir.join("meta.json"),
            dir,
            prefix,
        }
    }
}

/// Checks whether a cached shard binary is 100% fresh and pins it into `dest_bin` (inside the
/// caller's run-owned directory) via hardlink (falling back to copy) so concurrent pruning or
/// subsequent builds can never replace the executable before spawn.
pub fn check_cache_hit_and_pin(
    slot: &CacheSlot,
    expected_fingerprint: &str,
    effective_env: &BTreeMap<String, String>,
    dest_bin: &Path,
) -> Option<CachedArtifactMeta> {
    if !slot.bin_path.is_file() || !slot.meta_path.is_file() {
        return None;
    }
    let raw = fs::read(&slot.meta_path).ok()?;
    let meta: CachedArtifactMeta = serde_json::from_slice(&raw).ok()?;
    if meta.fingerprint != expected_fingerprint || meta.deps.is_empty() {
        return None;
    }
    for dep in &meta.deps {
        let current = stamp_file(&dep.path)?;
        if current.len != dep.len || current.mtime_nanos != dep.mtime_nanos {
            return None;
        }
    }
    for env_dep in &meta.env_deps {
        let current_val = effective_env.get(&env_dep.key);
        if current_val != env_dep.value.as_ref() {
            return None;
        }
    }
    pin_binary(&slot.bin_path, dest_bin).ok()?;
    Some(meta)
}

/// Pins `src_bin` into `dest_bin` using a zero-copy hardlink when supported, falling back to
/// `fs::copy` across filesystems.
pub fn pin_binary(src_bin: &Path, dest_bin: &Path) -> Result<(), EngineError> {
    if let Some(parent) = dest_bin.parent() {
        fs::create_dir_all(parent)?;
    }
    let _ = fs::remove_file(dest_bin);
    if fs::hard_link(src_bin, dest_bin).is_err() {
        fs::copy(src_bin, dest_bin)?;
    }
    Ok(())
}

/// Atomically publishes a freshly compiled shard binary and its `rustc --emit=dep-info`
/// dependencies (file stamps, `# env-dep` compile-time env vars, and explicit `--extern`
/// linked artifact stamps) into a fingerprint-keyed cache directory, keeping `src_bin`
/// intact in the caller's run-owned directory.
#[allow(clippy::too_many_arguments)]
pub fn commit_cache_slot(
    slot: &CacheSlot,
    src_bin: &Path,
    tmp_dep_info: &Path,
    cwd: &Path,
    exclude_dep_paths: &[&Path],
    extra_dep_paths: &[PathBuf],
    fingerprint: String,
    target_name: String,
    runtime_env: BTreeMap<String, String>,
    fused_mod_map: HashMap<String, String>,
    fused_targets: Vec<TargetInfo>,
) -> Result<(), EngineError> {
    let dep_raw = fs::read_to_string(tmp_dep_info)?;
    let parsed = parse_dep_info_full(&dep_raw, cwd);
    if parsed.incomplete {
        // Treat incomplete or unparseable dependency info as non-cacheable (fail-closed).
        return Ok(());
    }

    let excluded: HashSet<PathBuf> = exclude_dep_paths
        .iter()
        .map(|p| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()))
        .collect();

    let mut seen_paths = HashSet::new();
    let mut deps = Vec::with_capacity(parsed.paths.len() + extra_dep_paths.len());
    for path in parsed
        .paths
        .into_iter()
        .chain(extra_dep_paths.iter().cloned())
    {
        let canon = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        if excluded.contains(&canon) || !seen_paths.insert(canon) {
            continue;
        }
        let Some(stamp) = stamp_file(&path) else {
            // Missing declared dependency -> refuse to cache.
            return Ok(());
        };
        deps.push(stamp);
    }
    if deps.is_empty() {
        return Ok(());
    }

    let meta = CachedArtifactMeta {
        fingerprint,
        deps,
        env_deps: parsed.env_deps,
        target_name,
        runtime_env,
        fused_mod_map,
        fused_targets,
    };

    let Some(cache_root) = slot.dir.parent() else {
        return Ok(());
    };
    fs::create_dir_all(cache_root)?;

    let pid = std::process::id();
    let staging_dir = cache_root.join(format!(".stage-{}-{pid}", slot.prefix));
    let _ = fs::remove_dir_all(&staging_dir);
    fs::create_dir_all(&staging_dir)?;

    let exe_ext = std::env::consts::EXE_SUFFIX;
    let staged_bin = staging_dir.join(format!("shard{exe_ext}"));
    let staged_dep = staging_dir.join("shard.d");
    let staged_meta = staging_dir.join("meta.json");

    pin_binary(src_bin, &staged_bin)?;
    fs::copy(tmp_dep_info, &staged_dep)?;
    fs::write(&staged_meta, serde_json::to_vec(&meta)?)?;

    // Publish the entire generation atomically; if another process won the race for the exact
    // same fingerprint directory, clean up our staging dir harmlessly.
    if slot.dir.exists() || fs::rename(&staging_dir, &slot.dir).is_err() {
        let _ = fs::remove_dir_all(&staging_dir);
    }

    // Prune older generations for the same `(pkg_slug, shard_idx)` slot so disk stays 1-slot bounded.
    prune_older_generations(cache_root, &slot.prefix, &slot.dir);
    Ok(())
}

fn prune_older_generations(cache_dir: &Path, slot_prefix: &str, keep_dir: &Path) {
    let Ok(entries) = fs::read_dir(cache_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path == keep_dir {
            continue;
        }
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str.starts_with(slot_prefix) {
            let _ = if path.is_dir() {
                fs::remove_dir_all(&path)
            } else {
                fs::remove_file(&path)
            };
        }
    }
}

/// Removes stale higher-index shard slots (`shard >= active_shards`) when a crate's shard count
/// shrinks, keeping disk usage strictly bounded to 1 slot per active `(crate, shard)`.
pub fn prune_extra_shards(cache_dir: &Path, pkg_slug: &str, active_shards: usize) {
    let prefix = format!("{pkg_slug}-s");
    let Ok(entries) = fs::read_dir(cache_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Some(rest) = name_str.strip_prefix(&prefix) else {
            continue;
        };
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if let Ok(idx) = digits.parse::<usize>()
            && idx >= active_shards
        {
            let path = entry.path();
            let _ = if path.is_dir() {
                fs::remove_dir_all(&path)
            } else {
                fs::remove_file(&path)
            };
        }
    }
}

/// Extracts linked artifact paths passed via `--extern <name>=<path>` from a `rustc` arg list.
pub fn extract_extern_artifact_paths(args: &[String], cwd: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let val = if args[i] == "--extern" {
            i += 1;
            args.get(i).map(String::as_str)
        } else {
            args[i].strip_prefix("--extern=")
        };
        if let Some(spec) = val
            && let Some((_, raw_path)) = spec.split_once('=')
            && !raw_path.is_empty()
        {
            let p = PathBuf::from(raw_path);
            let resolved = if p.is_absolute() { p } else { cwd.join(p) };
            out.push(resolved);
        }
        i += 1;
    }
    out
}

/// Parses Makefile-style `.d` dependency files emitted by `rustc --emit=dep-info`,
/// including `# env-dep:<KEY>=<VAL>` / `# env-dep:<KEY>` compile-time environment dependencies.
pub fn parse_dep_info_full(raw: &str, cwd: &Path) -> ParsedDepInfo {
    let mut seen = HashSet::new();
    let mut paths = Vec::new();
    let mut env_deps = Vec::new();
    let mut seen_env = HashSet::new();
    let mut incomplete = false;

    let unfolded = raw.replace("\\\r\n", " ").replace("\\\n", " ");

    for line in unfolded.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(comment) = trimmed.strip_prefix('#') {
            let body = comment.trim();
            if let Some(spec) = body.strip_prefix("env-dep:") {
                if spec.is_empty() {
                    incomplete = true;
                    continue;
                }
                let (key, value) = match spec.split_once('=') {
                    Some((k, v)) => (k.to_string(), Some(unescape_env_dep_val(v))),
                    None => (spec.to_string(), None),
                };
                if key.is_empty() {
                    incomplete = true;
                } else if seen_env.insert(key.clone()) {
                    env_deps.push(EnvDepStamp { key, value });
                }
            }
            continue;
        }
        let Some(rhs) = split_makefile_rhs(trimmed) else {
            continue;
        };
        for raw_token in split_dep_paths(rhs) {
            if raw_token.is_empty() {
                continue;
            }
            let p = PathBuf::from(&raw_token);
            let resolved = if p.is_absolute() { p } else { cwd.join(p) };
            if seen.insert(resolved.clone()) {
                paths.push(resolved);
            }
        }
    }

    ParsedDepInfo {
        paths,
        env_deps,
        incomplete,
    }
}

/// Backwards-compatible helper returning only file dependency paths from `.d` content.
pub fn parse_dep_info(raw: &str, cwd: &Path) -> Vec<PathBuf> {
    parse_dep_info_full(raw, cwd).paths
}

fn unescape_env_dep_val(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn split_makefile_rhs(line: &str) -> Option<&str> {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if bytes[i] == b':' {
            let next_is_space_or_end = i + 1 == bytes.len() || bytes[i + 1].is_ascii_whitespace();
            if next_is_space_or_end {
                return Some(line[i + 1..].trim());
            }
        }
        i += 1;
    }
    None
}

fn split_dep_paths(rhs: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut chars = rhs.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            if let Some(&next) = chars.peek()
                && (next == ' ' || next == '\\' || next == ':')
            {
                current.push(next);
                chars.next();
                continue;
            }
            current.push(ch);
        } else if ch.is_ascii_whitespace() {
            if !current.is_empty() {
                out.push(std::mem::take(&mut current));
            }
        } else {
            current.push(ch);
        }
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

fn stamp_file(path: &Path) -> Option<DepStamp> {
    let meta = fs::metadata(path).ok()?;
    let mtime_nanos = meta
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_nanos();
    Some(DepStamp {
        path: path.to_path_buf(),
        len: meta.len(),
        mtime_nanos,
    })
}

/// Computes a deterministic SHA-256 hex digest over arbitrary byte slices (zero external deps).
pub fn sha256_hex(chunks: &[&[u8]]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    let mut data = Vec::new();
    for c in chunks {
        data.extend_from_slice(c);
    }
    let bit_len = (data.len() as u64).wrapping_mul(8);
    data.push(0x80);
    while (data.len() % 64) != 56 {
        data.push(0);
    }
    data.extend_from_slice(&bit_len.to_be_bytes());

    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    for block in data.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut hex = String::with_capacity(64);
    for word in h {
        hex.push_str(&format!("{word:08x}"));
    }
    hex
}

/// Loads per-package integration test target names previously auto-isolated after a confirmed
/// runtime process-state collision (`<effective_galv_dir>/auto-isolate.json`).
pub fn load_auto_isolated(galv_dir: &Path) -> BTreeMap<String, Vec<String>> {
    let path = galv_dir.join("auto-isolate.json");
    let Ok(raw) = fs::read(&path) else {
        return BTreeMap::new();
    };
    serde_json::from_slice(&raw).unwrap_or_default()
}

/// Persists confirmed runtime process-state collisions for `pkg_name` atomically into
/// `<effective_galv_dir>/auto-isolate.json` so subsequent runs isolate them upfront.
pub fn record_auto_isolated(galv_dir: &Path, pkg_name: &str, target_names: &[String]) {
    if target_names.is_empty() {
        return;
    }
    let _ = fs::create_dir_all(galv_dir);
    let path = galv_dir.join("auto-isolate.json");
    let mut map = load_auto_isolated(galv_dir);
    let entry = map.entry(pkg_name.to_string()).or_default();
    let mut changed = false;
    for name in target_names {
        if !entry.contains(name) {
            entry.push(name.clone());
            changed = true;
        }
    }
    if !changed {
        return;
    }
    entry.sort();
    let tmp = galv_dir.join(format!(".auto-isolate-{}.tmp", std::process::id()));
    if let Ok(bytes) = serde_json::to_vec_pretty(&map)
        && fs::write(&tmp, bytes).is_ok()
    {
        let _ = fs::rename(&tmp, &path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn sha256_matches_nist_vector() {
        assert_eq!(
            sha256_hex(&[b"abc"]),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn parses_dep_info_with_escaped_spaces_continuations_and_env_deps() {
        let raw = "/tmp/out.bin: tests/alpha.rs \\\n  /abs/my\\ file.txt tests/common/mod.rs\n\n# env-dep:MY_FLAG=hello\n# env-dep:UNSET_VAR\ntests/alpha.rs:\n";
        let parsed = parse_dep_info_full(raw, Path::new("/repo"));
        assert!(!parsed.incomplete);
        assert_eq!(
            parsed.paths,
            vec![
                PathBuf::from("/repo/tests/alpha.rs"),
                PathBuf::from("/abs/my file.txt"),
                PathBuf::from("/repo/tests/common/mod.rs"),
            ]
        );
        assert_eq!(
            parsed.env_deps,
            vec![
                EnvDepStamp {
                    key: "MY_FLAG".into(),
                    value: Some("hello".into()),
                },
                EnvDepStamp {
                    key: "UNSET_VAR".into(),
                    value: None,
                },
            ]
        );
    }

    #[test]
    fn cache_invalidates_on_file_env_dep_and_extern_artifact_changes() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("data.txt");
        let rlib = tmp.path().join("libdemo.rlib");
        fs::write(&src, "v1").unwrap();
        fs::write(&rlib, b"rlib-v1").unwrap();

        let src_bin = tmp.path().join("run_bin");
        fs::write(&src_bin, b"binary").unwrap();
        let tmp_d = tmp.path().join("tmp.d");
        fs::write(
            &tmp_d,
            format!("out: {}\n# env-dep:BUILD_TAG=alpha\n", src.display()),
        )
        .unwrap();

        let fp = "0123456789abcdef0123456789abcdef";
        let slot = CacheSlot::for_shard(&tmp.path().join("cache"), "demo", 0, fp);
        commit_cache_slot(
            &slot,
            &src_bin,
            &tmp_d,
            tmp.path(),
            &[],
            std::slice::from_ref(&rlib),
            fp.into(),
            "demo::fused".into(),
            BTreeMap::new(),
            HashMap::new(),
            Vec::new(),
        )
        .unwrap();

        let mut env_ok = BTreeMap::new();
        env_ok.insert("BUILD_TAG".into(), "alpha".into());
        let pinned = tmp.path().join("pinned_bin");
        assert!(check_cache_hit_and_pin(&slot, fp, &env_ok, &pinned).is_some());
        assert!(pinned.is_file());

        // Env change -> cache miss.
        let mut env_changed = BTreeMap::new();
        env_changed.insert("BUILD_TAG".into(), "beta".into());
        assert!(check_cache_hit_and_pin(&slot, fp, &env_changed, &pinned).is_none());

        // Linked rlib change -> cache miss.
        fs::write(&rlib, b"rlib-v2-longer").unwrap();
        assert!(check_cache_hit_and_pin(&slot, fp, &env_ok, &pinned).is_none());
    }
}
