use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use galv_core::run_metrics::{CompareReport, MatrixCellStatus, MatrixReport, ParityStatus};
use serde::{Deserialize, Serialize};

use crate::target_discovery::{DiscoveryOptions, DiscoveryPlan, discover_bench_targets};

#[derive(Debug, Clone, Deserialize)]
pub struct BenchCorpus {
    #[serde(rename = "repo")]
    pub repos: Vec<RepoSpec>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RepoSpec {
    pub name: String,
    pub url: Option<String>,
    pub rev: Option<String>,
    pub path: Option<PathBuf>,
    #[serde(default)]
    pub all_features: bool,
    #[serde(default)]
    pub no_default_features: bool,
    #[serde(default)]
    pub features: Vec<String>,
    #[serde(default)]
    pub packages: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub integration_only: bool,
    pub top: Option<usize>,
    pub timeout_secs: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BenchPassMode {
    #[default]
    FuseBins,
    ZeroLink,
    Both,
    All,
    MatrixCold,
    MatrixBoth,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepoBenchResult {
    pub name: String,
    pub source: String,
    pub rev: Option<String>,
    pub discovery: DiscoveryPlan,
    pub compare: Option<CompareReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matrix: Option<MatrixReport>,
    pub error: Option<String>,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScorecardArtifact {
    pub generated_unix_secs: u64,
    pub host_triple: String,
    pub galv_rev: String,
    pub results: Vec<RepoBenchResult>,
}

#[derive(Debug, Clone)]
pub struct BenchRunConfig {
    pub workspace_root: PathBuf,
    pub galv_exe: PathBuf,
    pub pass_mode: BenchPassMode,
    pub top_override: Option<usize>,
    pub all_crates: bool,
    pub skip_preflight: bool,
    pub integration_only: bool,
    pub default_timeout_secs: u64,
}

pub fn load_corpus(path: &Path) -> Result<BenchCorpus, String> {
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("failed to read corpus file {}: {e}", path.display()))?;
    toml::from_str(&raw).map_err(|e| format!("failed to parse {}: {e}", path.display()))
}

pub fn repo_spec_from_ad_hoc(target: &str, all_features: bool, features: Vec<String>) -> RepoSpec {
    let path_candidate = PathBuf::from(target);
    if path_candidate.exists() {
        let name = path_candidate
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("local-repo")
            .to_string();
        RepoSpec {
            name,
            url: None,
            rev: None,
            path: Some(path_candidate),
            all_features,
            no_default_features: false,
            features,
            packages: Vec::new(),
            env: BTreeMap::new(),
            integration_only: false,
            top: None,
            timeout_secs: None,
        }
    } else {
        let trimmed = target.trim_end_matches('/').trim_end_matches(".git");
        let name = trimmed
            .rsplit('/')
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or("external-repo")
            .to_string();
        RepoSpec {
            name,
            url: Some(target.to_string()),
            rev: None,
            path: None,
            all_features,
            no_default_features: false,
            features,
            packages: Vec::new(),
            env: BTreeMap::new(),
            integration_only: false,
            top: None,
            timeout_secs: None,
        }
    }
}

pub fn external_bench_cache_dir() -> PathBuf {
    if let Ok(home) = std::env::var("HOME") {
        let candidate = PathBuf::from(home).join(".cache").join("galv-bench");
        return candidate;
    }
    std::env::temp_dir().join("galv-bench")
}

pub fn run_repo_benchmark(spec: &RepoSpec, cfg: &BenchRunConfig) -> RepoBenchResult {
    let started = Instant::now();
    // Clone external repos strictly outside Galvanize's workspace directory so single-crate
    // repositories without a `[workspace]` table (e.g. `reqwest`) never inherit Galvanize's
    // root `Cargo.toml`.
    let bench_cache_dir = external_bench_cache_dir();
    let source = spec
        .url
        .clone()
        .or_else(|| spec.path.as_ref().map(|p| p.display().to_string()))
        .unwrap_or_else(|| ".".to_string());

    let repo_dir = match resolve_repo_dir(spec, &cfg.workspace_root, &bench_cache_dir) {
        Ok(dir) => dir,
        Err(err) => {
            return empty_error_result(spec, source, err, started.elapsed().as_millis() as u64);
        }
    };

    let resolved_rev = git_head_short_sha(&repo_dir).or_else(|| spec.rev.clone());

    let top = if cfg.all_crates {
        None
    } else {
        cfg.top_override.or(spec.top).or(Some(6))
    };

    let disc_opts = DiscoveryOptions {
        top,
        all_features: spec.all_features,
        no_default_features: spec.no_default_features,
        features: spec.features.clone(),
        packages: spec.packages.clone(),
        env: spec.env.clone(),
        skip_preflight: cfg.skip_preflight,
    };

    eprintln!(
        "[bench] {}: discovering applicable crates (top={})...",
        spec.name,
        top.map_or_else(|| "all".to_string(), |n| n.to_string())
    );

    let discovery = match discover_bench_targets(&repo_dir, &disc_opts) {
        Ok(plan) => plan,
        Err(err) => {
            return empty_error_result(spec, source, err, started.elapsed().as_millis() as u64);
        }
    };

    if discovery.selected.is_empty() {
        return RepoBenchResult {
            name: spec.name.clone(),
            source,
            rev: resolved_rev,
            discovery,
            compare: None,
            matrix: None,
            error: Some("no host-supported crates with integration tests found".to_string()),
            elapsed_ms: started.elapsed().as_millis() as u64,
        };
    }

    let selected_names: Vec<&str> = discovery.selected.iter().map(|c| c.name.as_str()).collect();
    let fusable_sum: usize = discovery.selected.iter().map(|c| c.fusable_bins).sum();
    let mode_desc = match cfg.pass_mode {
        BenchPassMode::FuseBins => "galv --fuse-bins --compare",
        BenchPassMode::ZeroLink => "galv --zero-link --compare",
        BenchPassMode::Both => "galv --fuse-bins --zero-link --compare",
        BenchPassMode::All => "galv --fuse-bins --zero-link --stream --compare",
        BenchPassMode::MatrixCold => "galv matrix --mode cold",
        BenchPassMode::MatrixBoth => "galv matrix --mode both",
    };
    eprintln!(
        "[bench] {}: selected {} crate(s) ({} fusable bins): {} — running {mode_desc}...",
        spec.name,
        selected_names.len(),
        fusable_sum,
        selected_names.join(", ")
    );
    if !discovery.skipped.is_empty() {
        for skip in &discovery.skipped {
            eprintln!(
                "[bench]   skipped {} ({} bins): {}",
                skip.name, skip.fusable_bins, skip.reason
            );
        }
    }

    let mut cmd = Command::new(&cfg.galv_exe);
    let is_matrix = matches!(
        cfg.pass_mode,
        BenchPassMode::MatrixCold | BenchPassMode::MatrixBoth
    );
    match cfg.pass_mode {
        BenchPassMode::FuseBins => {
            cmd.args(["test", "--fuse-bins", "--compare", "--json"]);
        }
        BenchPassMode::ZeroLink => {
            cmd.args(["test", "--zero-link", "--compare", "--json"]);
        }
        BenchPassMode::Both => {
            cmd.args(["test", "--fuse-bins", "--zero-link", "--compare", "--json"]);
        }
        BenchPassMode::All => {
            cmd.args([
                "test",
                "--fuse-bins",
                "--zero-link",
                "--stream",
                "--compare",
                "--json",
            ]);
        }
        BenchPassMode::MatrixCold => {
            cmd.args(["matrix", "--mode", "cold", "--json"]);
        }
        BenchPassMode::MatrixBoth => {
            cmd.args(["matrix", "--mode", "both", "--json"]);
        }
    }
    cmd.current_dir(&repo_dir)
        .envs(&spec.env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    for pkg in &discovery.selected {
        cmd.arg("-p").arg(&pkg.name);
    }
    if spec.no_default_features {
        cmd.arg("--no-default-features");
    }
    if spec.all_features {
        cmd.arg("--all-features");
    }
    if !spec.features.is_empty() {
        cmd.arg("--features").arg(spec.features.join(","));
    }
    if cfg.integration_only || spec.integration_only {
        cmd.arg("--integration-only");
    }

    let timeout = Duration::from_secs(spec.timeout_secs.unwrap_or(cfg.default_timeout_secs));
    match run_command_with_timeout(cmd, timeout, &spec.name) {
        Ok((exit_code, stdout, stderr)) if is_matrix => {
            match serde_json::from_str::<MatrixReport>(&stdout) {
                Ok(report) => {
                    let broken: Vec<String> = report
                        .cells
                        .iter()
                        .filter(|c| {
                            matches!(
                                c.status,
                                MatrixCellStatus::ParityMismatch | MatrixCellStatus::Error
                            )
                        })
                        .map(|c| format!("{}: {}", c.label, c.error.as_deref().unwrap_or("failed")))
                        .collect();
                    let error = if broken.is_empty() {
                        None
                    } else {
                        Some(format!(
                            "matrix failures (exit {exit_code}): {}",
                            broken.join("; ")
                        ))
                    };
                    RepoBenchResult {
                        name: spec.name.clone(),
                        source,
                        rev: resolved_rev,
                        discovery,
                        compare: None,
                        matrix: Some(report),
                        error,
                        elapsed_ms: started.elapsed().as_millis() as u64,
                    }
                }
                Err(parse_err) => {
                    let tail = stderr_tail(&stderr, 6);
                    RepoBenchResult {
                        name: spec.name.clone(),
                        source,
                        rev: resolved_rev,
                        discovery,
                        compare: None,
                        matrix: None,
                        error: Some(format!(
                            "galv matrix exited {exit_code} without valid JSON ({parse_err}): {tail}"
                        )),
                        elapsed_ms: started.elapsed().as_millis() as u64,
                    }
                }
            }
        }
        Ok((exit_code, stdout, stderr)) => match serde_json::from_str::<CompareReport>(&stdout) {
            Ok(report) => {
                let error = compare_failure_reason(&report, exit_code, &stderr);
                if error.is_some() {
                    let tail = stderr_tail(&stderr, 20);
                    if !tail.is_empty() {
                        eprintln!("[bench] {} failure stderr:\n{tail}", spec.name);
                    }
                }
                RepoBenchResult {
                    name: spec.name.clone(),
                    source,
                    rev: resolved_rev,
                    discovery,
                    compare: Some(report),
                    matrix: None,
                    error,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                }
            }
            Err(parse_err) => {
                let tail = stderr_tail(&stderr, 6);
                RepoBenchResult {
                    name: spec.name.clone(),
                    source,
                    rev: resolved_rev,
                    discovery,
                    compare: None,
                    matrix: None,
                    error: Some(format!(
                        "galv exited {exit_code} without valid JSON ({parse_err}): {tail}"
                    )),
                    elapsed_ms: started.elapsed().as_millis() as u64,
                }
            }
        },
        Err(err) => RepoBenchResult {
            name: spec.name.clone(),
            source,
            rev: resolved_rev,
            discovery,
            compare: None,
            matrix: None,
            error: Some(err),
            elapsed_ms: started.elapsed().as_millis() as u64,
        },
    }
}

pub fn compare_failure_reason(
    report: &CompareReport,
    exit_code: i32,
    stderr: &str,
) -> Option<String> {
    if report.parity.is_mismatch() {
        return Some(format!(
            "parity mismatch (exit {exit_code}): {}",
            report
                .accelerated
                .notes
                .iter()
                .filter(|n| n.starts_with("parity diff:"))
                .cloned()
                .collect::<Vec<_>>()
                .join("; ")
        ));
    }
    if report.baseline.exit_code != report.accelerated.exit_code {
        return Some(format!(
            "exit code mismatch (baseline={}, accelerated={})",
            report.baseline.exit_code, report.accelerated.exit_code
        ));
    }
    let crash_notes: Vec<&str> = report
        .baseline
        .notes
        .iter()
        .chain(report.accelerated.notes.iter())
        .map(String::as_str)
        .filter(|n| n.starts_with("binary launch/crash failure:"))
        .collect();
    if !crash_notes.is_empty()
        || (report.baseline.exit_code != 0 && report.baseline.counts.failed == 0)
        || (report.accelerated.exit_code != 0 && report.accelerated.counts.failed == 0)
    {
        let detail = if crash_notes.is_empty() {
            stderr_tail(stderr, 12)
        } else {
            crash_notes.join("; ")
        };
        return Some(format!(
            "binary launch/crash failure (baseline_exit={}, accelerated_exit={}): {detail}",
            report.baseline.exit_code, report.accelerated.exit_code
        ));
    }
    None
}

fn empty_error_result(
    spec: &RepoSpec,
    source: String,
    err: String,
    elapsed_ms: u64,
) -> RepoBenchResult {
    RepoBenchResult {
        name: spec.name.clone(),
        source,
        rev: spec.rev.clone(),
        discovery: DiscoveryPlan {
            workspace_name: spec.name.clone(),
            workspace_members_total: 0,
            core_members_scanned: 0,
            eligible_crates_total: 0,
            selected: Vec::new(),
            skipped: Vec::new(),
            is_control_fallback: false,
        },
        compare: None,
        matrix: None,
        error: Some(err),
        elapsed_ms,
    }
}

fn resolve_repo_dir(
    spec: &RepoSpec,
    workspace_root: &Path,
    bench_cache_dir: &Path,
) -> Result<PathBuf, String> {
    if let Some(rel_or_abs) = &spec.path {
        let dir = if rel_or_abs.is_absolute() {
            rel_or_abs.clone()
        } else {
            workspace_root.join(rel_or_abs)
        };
        if !dir.is_dir() {
            return Err(format!("local repo path does not exist: {}", dir.display()));
        }
        return Ok(dir);
    }

    let url = spec
        .url
        .as_deref()
        .ok_or_else(|| format!("repo `{}` specifies neither `url` nor `path`", spec.name))?;

    fs::create_dir_all(bench_cache_dir)
        .map_err(|e| format!("failed to create {}: {e}", bench_cache_dir.display()))?;
    let url_hash = short_url_hash(url);
    let dest = bench_cache_dir.join(format!("{}-{url_hash}", spec.name));

    if dest.join(".git").exists() {
        let existing_origin = Command::new("git")
            .args(["remote", "get-url", "origin"])
            .current_dir(&dest)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
        if existing_origin.as_deref() != Some(url) {
            return Err(format!(
                "cached checkout {} has origin {:?}, expected {url}",
                dest.display(),
                existing_origin
            ));
        }
        if let Some(wanted_rev) = &spec.rev {
            let current = git_head_full_sha(&dest);
            if current.as_deref() == Some(wanted_rev.as_str()) {
                return Ok(dest);
            }
            eprintln!(
                "[bench] {}: fetching pinned rev {}...",
                spec.name,
                &wanted_rev[..wanted_rev.len().min(8)]
            );
            run_git(&dest, &["fetch", "--depth", "1", "origin", wanted_rev])?;
            run_git(&dest, &["checkout", "--detach", "FETCH_HEAD"])?;
        }
        return Ok(dest);
    }

    if let Some(wanted_rev) = &spec.rev {
        eprintln!(
            "[bench] {}: shallow-cloning {} @ {}...",
            spec.name,
            url,
            &wanted_rev[..wanted_rev.len().min(8)]
        );
        fs::create_dir_all(&dest)
            .map_err(|e| format!("failed to create {}: {e}", dest.display()))?;
        run_git(&dest, &["init", "-q"])?;
        run_git(&dest, &["remote", "add", "origin", url])?;
        run_git(&dest, &["fetch", "--depth", "1", "origin", wanted_rev])?;
        run_git(&dest, &["checkout", "--detach", "FETCH_HEAD"])?;
    } else {
        eprintln!("[bench] {}: shallow-cloning {}...", spec.name, url);
        let status = Command::new("git")
            .args(["clone", "--depth", "1", url])
            .arg(&dest)
            .output()
            .map_err(|e| format!("failed to spawn git clone: {e}"))?;
        if !status.status.success() {
            return Err(format!(
                "git clone failed: {}",
                String::from_utf8_lossy(&status.stderr).trim()
            ));
        }
    }

    Ok(dest)
}

fn short_url_hash(url: &str) -> String {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut h = DefaultHasher::new();
    url.hash(&mut h);
    format!("{:08x}", (h.finish() & 0xffff_ffff) as u32)
}

fn run_git(cwd: &Path, args: &[&str]) -> Result<(), String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .map_err(|e| format!("failed to spawn git {:?}: {e}", args))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!(
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

fn git_head_full_sha(repo_dir: &Path) -> Option<String> {
    let out = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(repo_dir)
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

pub fn git_head_short_sha(repo_dir: &Path) -> Option<String> {
    let out = Command::new("git")
        .args(["rev-parse", "--short=8", "HEAD"])
        .current_dir(repo_dir)
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

pub fn detect_host_triple() -> String {
    Command::new("rustc")
        .arg("-vV")
        .output()
        .ok()
        .and_then(|out| {
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .find_map(|l| l.strip_prefix("host:").map(|h| h.trim().to_string()))
        })
        .unwrap_or_else(|| "unknown".to_string())
}

fn run_command_with_timeout(
    mut cmd: Command,
    timeout: Duration,
    repo_label: &str,
) -> Result<(i32, String, String), String> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn galv: {e}"))?;
    #[cfg(unix)]
    let child_pid = child.id();

    let mut stdout_pipe = child
        .stdout
        .take()
        .ok_or_else(|| "missing stdout pipe".to_string())?;
    let stderr_pipe = child
        .stderr
        .take()
        .ok_or_else(|| "missing stderr pipe".to_string())?;

    let stdout_handle = thread::spawn(move || {
        let mut buf = String::new();
        let _ = stdout_pipe.read_to_string(&mut buf);
        buf
    });
    let label = repo_label.to_string();
    let stderr_handle = thread::spawn(move || {
        let mut reader = BufReader::new(stderr_pipe);
        let mut line = String::new();
        let mut collected = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {
                    let trimmed = line.trim_end();
                    if trimmed.starts_with("[galv]") {
                        eprintln!("  [{label}] {trimmed}");
                    }
                    collected.push_str(&line);
                }
                Err(_) => break,
            }
        }
        collected
    });

    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) => {
                if start.elapsed() >= timeout {
                    #[cfg(unix)]
                    {
                        unsafe extern "C" {
                            fn kill(pid: i32, sig: i32) -> i32;
                        }
                        const SIGKILL: i32 = 9;
                        let _ = unsafe { kill(-(child_pid as i32), SIGKILL) };
                    }
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("timed out after {}s", timeout.as_secs()));
                }
                thread::sleep(Duration::from_millis(100));
            }
            Err(e) => return Err(format!("failed waiting on galv: {e}")),
        }
    };

    let stdout = stdout_handle.join().unwrap_or_default();
    let stderr = stderr_handle.join().unwrap_or_default();
    Ok((status.code().unwrap_or(1), stdout, stderr))
}

fn stderr_tail(stderr: &str, max_lines: usize) -> String {
    let lines: Vec<&str> = stderr
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let start = lines.len().saturating_sub(max_lines);
    lines[start..].join(" | ")
}

pub fn save_scorecard_json(
    workspace_root: &Path,
    results: &[RepoBenchResult],
) -> Result<PathBuf, String> {
    let out_dir = workspace_root.join("target").join("galv-bench");
    fs::create_dir_all(&out_dir)
        .map_err(|e| format!("failed to create {}: {e}", out_dir.display()))?;
    let out_path = out_dir.join("latest.json");

    let artifact = ScorecardArtifact {
        generated_unix_secs: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
        host_triple: detect_host_triple(),
        galv_rev: git_head_short_sha(workspace_root).unwrap_or_else(|| "unknown".to_string()),
        results: results.to_vec(),
    };

    let bytes = serde_json::to_vec_pretty(&artifact)
        .map_err(|e| format!("failed to serialize scorecard: {e}"))?;
    fs::write(&out_path, bytes)
        .map_err(|e| format!("failed to write {}: {e}", out_path.display()))?;
    Ok(out_path)
}

pub fn render_scorecard_terminal(results: &[RepoBenchResult]) -> String {
    let headers = [
        "Repo", "Crates", "Bins", "Wall", "Link", "Run", "Disk", "Parity",
    ];
    let rows: Vec<[String; 8]> = results.iter().map(format_row).collect();

    let mut widths = [0usize; 8];
    for (i, h) in headers.iter().enumerate() {
        widths[i] = h.len();
    }
    for row in &rows {
        for (i, cell) in row.iter().enumerate() {
            widths[i] = widths[i].max(cell.chars().count());
        }
    }

    let mut out = String::new();
    out.push_str("\nGalvanize Benchmark Scorecard\n");
    out.push_str(&format_aligned_row(&headers.map(str::to_string), &widths));
    out.push('\n');
    let sep: Vec<String> = widths.iter().map(|w| "─".repeat(*w)).collect();
    out.push_str(&sep.join("─┼─"));
    out.push('\n');
    for row in &rows {
        out.push_str(&format_aligned_row(row, &widths));
        out.push('\n');
    }

    append_footnotes(&mut out, results);
    out
}

pub fn render_scorecard_markdown(results: &[RepoBenchResult]) -> String {
    let mut out = String::new();
    out.push_str("| Repo | Crates | Bins | Wall | Link | Run | Disk | Parity |\n");
    out.push_str("| :--- | ---: | ---: | ---: | ---: | ---: | ---: | :--- |\n");
    for res in results {
        let row = format_row(res);
        out.push_str(&format!(
            "| {} | {} | {} | {} | {} | {} | {} | {} |\n",
            row[0], row[1], row[2], row[3], row[4], row[5], row[6], row[7]
        ));
    }
    append_footnotes(&mut out, results);
    out
}

fn append_footnotes(out: &mut String, results: &[RepoBenchResult]) {
    let mut notes = Vec::new();
    for res in results {
        if !res.discovery.skipped.is_empty() {
            let skipped_desc: Vec<String> = res
                .discovery
                .skipped
                .iter()
                .map(|s| format!("{} ({})", s.name, s.reason))
                .collect();
            notes.push(format!(
                "  - {}: skipped host-unsupported: {}",
                res.name,
                skipped_desc.join(", ")
            ));
        }
        if let Some(err) = &res.error {
            notes.push(format!("  - {}: ERROR: {}", res.name, err));
        }
    }
    if !notes.is_empty() {
        out.push_str("\nNotes:\n");
        for line in notes {
            out.push_str(&line);
            out.push('\n');
        }
    }
}

fn format_aligned_row(row: &[String; 8], widths: &[usize; 8]) -> String {
    let mut cols = Vec::with_capacity(8);
    for i in 0..8 {
        let cell = &row[i];
        let len = cell.chars().count();
        let pad = widths[i].saturating_sub(len);
        if i == 0 || i == 7 {
            cols.push(format!("{cell}{}", " ".repeat(pad)));
        } else {
            cols.push(format!("{}{cell}", " ".repeat(pad)));
        }
    }
    cols.join(" │ ")
}

pub fn format_live_repo_summary(res: &RepoBenchResult) -> String {
    if let Some(m) = &res.matrix {
        let cell_summaries: Vec<String> = m
            .cells
            .iter()
            .map(|c| {
                let speed = c
                    .edit_speedup
                    .map(|es| format!("{:.2}×/{:.2}×e", c.wall_speedup, es))
                    .unwrap_or_else(|| format!("{:.2}×", c.wall_speedup));
                let tag = match c.status {
                    MatrixCellStatus::Reference => "ref".to_string(),
                    MatrixCellStatus::Passed => speed,
                    MatrixCellStatus::ParityMismatch => "MISMATCH".to_string(),
                    MatrixCellStatus::Error => "ERR".to_string(),
                };
                format!("{}={tag}", c.label)
            })
            .collect();
        return format!(
            "[bench] {}: matrix done | winner={} | {} tests | {}",
            res.name,
            m.winner_label,
            m.total_tests,
            cell_summaries.join(" · ")
        );
    }
    let row = format_row(res);
    format!(
        "[bench] {}: done | bins {} | wall {} | link {} | run {} | disk {} | {}",
        row[0], row[2], row[3], row[4], row[5], row[6], row[7]
    )
}

fn format_row(res: &RepoBenchResult) -> [String; 8] {
    let crates_col = if res.discovery.eligible_crates_total > res.discovery.selected.len() {
        format!(
            "{}/{}",
            res.discovery.selected.len(),
            res.discovery.eligible_crates_total
        )
    } else {
        res.discovery.selected.len().to_string()
    };

    if let Some(m) = &res.matrix {
        let base_cell = m.cells.first();
        let win_cell = m.cells.iter().find(|c| c.label == m.winner_label);
        let all_ok = m.cells.iter().all(|c| {
            matches!(
                c.status,
                MatrixCellStatus::Reference | MatrixCellStatus::Passed
            )
        });
        let (bins, wall, link, run, disk) = match (base_cell, win_cell) {
            (Some(b), Some(w)) => (
                format!(
                    "{}→{}",
                    b.timings.binaries_linked, w.timings.binaries_linked
                ),
                format!(
                    "{}→{} ({:.2}×)",
                    fmt_ms(b.timings.wall_ms),
                    fmt_ms(w.timings.wall_ms),
                    w.wall_speedup
                ),
                format!(
                    "{}→{}",
                    fmt_ms(b.timings.link_ms),
                    fmt_ms(w.timings.link_ms)
                ),
                w.edit_wall_ms
                    .zip(b.edit_wall_ms)
                    .map(|(we, be)| {
                        format!(
                            "{}→{} ({:.2}×)",
                            fmt_ms(be),
                            fmt_ms(we),
                            w.edit_speedup.unwrap_or(1.0)
                        )
                    })
                    .unwrap_or_else(|| {
                        format!("{}→{}", fmt_ms(b.timings.run_ms), fmt_ms(w.timings.run_ms))
                    }),
                format!(
                    "{}→{}",
                    fmt_bytes(b.timings.bytes_written),
                    fmt_bytes(w.timings.bytes_written)
                ),
            ),
            _ => ("—".into(), "—".into(), "—".into(), "—".into(), "—".into()),
        };
        let status = if all_ok {
            format!("✓ {} ({})", m.total_tests, m.winner_label)
        } else {
            format!("✗ FAIL ({})", m.winner_label)
        };
        return [
            res.name.clone(),
            crates_col,
            bins,
            wall,
            link,
            run,
            disk,
            status,
        ];
    }

    let Some(cmp) = &res.compare else {
        return [
            res.name.clone(),
            crates_col,
            "—".into(),
            "—".into(),
            "—".into(),
            "—".into(),
            "—".into(),
            "FAIL (run error)".into(),
        ];
    };

    let bins = format!(
        "{}→{}",
        cmp.baseline.timings.binaries_linked, cmp.accelerated.timings.binaries_linked
    );
    let wall = format!(
        "{}→{} ({:.2}×)",
        fmt_ms(cmp.baseline.timings.wall_ms),
        fmt_ms(cmp.accelerated.timings.wall_ms),
        cmp.wall_speedup()
    );
    let link = match cmp.link_speedup() {
        Some(mult) => format!(
            "{}→{} ({mult:.2}×)",
            fmt_ms(cmp.baseline.timings.link_ms),
            fmt_ms(cmp.accelerated.timings.link_ms)
        ),
        None => format!(
            "{}→{}",
            fmt_ms(cmp.baseline.timings.link_ms),
            fmt_ms(cmp.accelerated.timings.link_ms)
        ),
    };
    let run = match cmp.run_speedup() {
        Some(mult) => format!(
            "{}→{} ({mult:.2}×)",
            fmt_ms(cmp.baseline.timings.run_ms),
            fmt_ms(cmp.accelerated.timings.run_ms)
        ),
        None => format!(
            "{}→{}",
            fmt_ms(cmp.baseline.timings.run_ms),
            fmt_ms(cmp.accelerated.timings.run_ms)
        ),
    };
    let disk = match cmp.bytes_delta_pct() {
        Some(pct) => format!(
            "{}→{} ({pct:+.0}%)",
            fmt_bytes(cmp.baseline.timings.bytes_written),
            fmt_bytes(cmp.accelerated.timings.bytes_written)
        ),
        None => "—".into(),
    };
    let parity = match cmp.parity {
        ParityStatus::Verified { expected, actual } => {
            if cmp.baseline.counts.failed > 0 {
                format!(
                    "✓ {actual}/{expected} ({} upstream fail)",
                    cmp.baseline.counts.failed
                )
            } else {
                format!("✓ {actual}/{expected}")
            }
        }
        ParityStatus::Mismatch { expected, actual } => {
            format!("✗ MISMATCH {actual}/{expected}")
        }
        ParityStatus::ObservedOnly { actual } => format!("{actual} observed"),
    };

    [
        res.name.clone(),
        crates_col,
        bins,
        wall,
        link,
        run,
        disk,
        parity,
    ]
}

fn fmt_ms(ms: u64) -> String {
    if ms < 1_000 {
        format!("{ms}ms")
    } else if ms < 10_000 {
        format!("{:.2}s", ms as f64 / 1_000.0)
    } else {
        format!("{:.1}s", ms as f64 / 1_000.0)
    }
}

fn fmt_bytes(bytes: u64) -> String {
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    if bytes as f64 >= GIB {
        format!("{:.2}GB", bytes as f64 / GIB)
    } else if bytes >= 1024 * 1024 {
        format!("{:.0}MB", bytes as f64 / MIB)
    } else {
        format!("{}KB", bytes / 1024)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_corpus_toml_and_ad_hoc_url() {
        let raw = r#"
            [[repo]]
            name = "burn"
            url = "https://github.com/tracel-ai/burn.git"
            rev = "abc123"
            top = 6
        "#;
        let corpus: BenchCorpus = toml::from_str(raw).unwrap();
        assert_eq!(corpus.repos.len(), 1);
        assert_eq!(corpus.repos[0].name, "burn");

        let spec = repo_spec_from_ad_hoc("https://github.com/tokio-rs/tokio.git", true, vec![]);
        assert_eq!(spec.name, "tokio");
        assert!(spec.all_features);
    }

    #[test]
    fn workspace_corpus_manifest_parses_all_pinned_repos() {
        let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("xtask lives under workspace root");
        let corpus = load_corpus(&workspace_root.join("bench").join("corpus.toml"))
            .expect("bench/corpus.toml must parse cleanly");
        assert_eq!(corpus.repos.len(), 12);

        let diesel = corpus
            .repos
            .iter()
            .find(|r| r.name == "diesel")
            .expect("diesel must be present in corpus.toml");
        assert!(diesel.no_default_features);
        assert!(!diesel.packages.is_empty());
        assert_eq!(
            diesel.env.get("SQLITE_DATABASE_URL").map(String::as_str),
            Some(":memory:")
        );

        let datafusion = corpus
            .repos
            .iter()
            .find(|r| r.name == "datafusion")
            .expect("datafusion must be present in corpus.toml");
        assert!(!datafusion.packages.is_empty());
    }

    #[test]
    fn compare_gate_allows_matching_upstream_test_fail_but_rejects_launch_crashes() {
        use galv_core::run_metrics::{PhaseTimings, RunReport, TestCounts};

        let make_leg = |exit_code: i32, failed: usize, notes: Vec<String>| RunReport {
            workspace_name: "clap".into(),
            passes: vec![],
            plans: vec![],
            timings: PhaseTimings::from_phases(10, 5, 10, 20, 100, 1),
            counts: TestCounts {
                passed: 1211,
                failed,
                ignored: 2,
                filtered_out: 0,
            },
            test_outcomes: Default::default(),
            parity: ParityStatus::Verified {
                expected: 1214,
                actual: 1214,
            },
            exit_code,
            notes,
            zero_link: None,
            stream: None,
        };

        // Matching upstream test failure (e.g. clap trycmd snapshot on Linux) passes parity gate.
        let upstream_fail = CompareReport {
            workspace_name: "clap".into(),
            baseline: make_leg(101, 1, vec![]),
            accelerated: make_leg(101, 1, vec![]),
            parity: ParityStatus::Verified {
                expected: 1214,
                actual: 1214,
            },
        };
        assert!(compare_failure_reason(&upstream_fail, 101, "").is_none());

        // Symmetric loader/startup crash (non-zero exit with 0 failed tests) must fail gate.
        let symmetric_crash = CompareReport {
            workspace_name: "clap".into(),
            baseline: make_leg(101, 0, vec![]),
            accelerated: make_leg(101, 0, vec![]),
            parity: ParityStatus::Verified {
                expected: 1213,
                actual: 1213,
            },
        };
        assert!(
            compare_failure_reason(&symmetric_crash, 101, "dyld: Library not loaded").is_some()
        );

        // Per-binary launch crash note must fail gate even when another binary had a test failure.
        let mixed_crash = CompareReport {
            workspace_name: "clap".into(),
            baseline: make_leg(
                101,
                1,
                vec![
                    "binary launch/crash failure: foo::bar exited None with 0 failed tests".into(),
                ],
            ),
            accelerated: make_leg(
                101,
                1,
                vec![
                    "binary launch/crash failure: foo::bar exited None with 0 failed tests".into(),
                ],
            ),
            parity: ParityStatus::Verified {
                expected: 1214,
                actual: 1214,
            },
        };
        assert!(compare_failure_reason(&mixed_crash, 101, "").is_some());
    }
}
