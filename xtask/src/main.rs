mod bench_scorecard;
mod target_discovery;

use std::env;
use std::path::PathBuf;
use std::process::{self, Command};

use clap::{Args, Parser, Subcommand};

use crate::bench_scorecard::{
    BenchPassMode, BenchRunConfig, format_live_repo_summary, load_corpus,
    render_scorecard_markdown, render_scorecard_terminal, repo_spec_from_ad_hoc,
    run_repo_benchmark, save_scorecard_json,
};

#[derive(Debug, Parser)]
#[command(
    name = "xtask",
    about = "Internal Galvanize developer automation tasks"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Run `galv test --fuse-bins --compare` across pinned OSS repos or any target git URL / path.
    Bench(BenchArgs),
}

#[derive(Debug, Args)]
struct BenchArgs {
    /// Benchmark a single git URL or local Cargo workspace path instead of `bench/corpus.toml`.
    #[arg(long)]
    repo: Option<String>,

    /// Run only named repos from `bench/corpus.toml` (repeatable or comma-separated).
    #[arg(long, value_delimiter = ',')]
    only: Vec<String>,

    /// Path to a corpus TOML manifest (defaults to `bench/corpus.toml`).
    #[arg(long)]
    corpus: Option<PathBuf>,

    /// Cap auto-discovered crates per repository (defaults to 6, or repo-specific `top`).
    #[arg(long)]
    top: Option<usize>,

    /// Benchmark all host-supported applicable crates (disables `--top` cap).
    #[arg(long)]
    all: bool,

    /// Pass `--all-features` when running ad-hoc `--repo` benchmarks.
    #[arg(long)]
    all_features: bool,

    /// Pass `--features` when running ad-hoc `--repo` benchmarks.
    #[arg(short = 'F', long)]
    features: Vec<String>,

    /// Benchmark integration tests only (`--integration-only`), skipping unit tests & doctests.
    #[arg(long)]
    integration_only: bool,

    /// Skip `cargo check --tests` host preflight.
    #[arg(long)]
    skip_preflight: bool,

    /// Print a GitHub-flavored Markdown scorecard table instead of terminal box columns.
    #[arg(long)]
    markdown: bool,

    /// Pass mode to benchmark: `fuse-bins` (default), `zero-link`, `both`, `all`, `matrix`, or `matrix-cold`.
    #[arg(long, default_value = "fuse-bins")]
    pass: String,

    /// Per-repository timeout in seconds.
    #[arg(long, default_value_t = 900)]
    timeout_secs: u64,
}

fn main() {
    let cli = Cli::parse();
    let code = match cli.command {
        Commands::Bench(args) => run_bench(args),
    };
    process::exit(code);
}

fn run_bench(args: BenchArgs) -> i32 {
    let workspace_root = workspace_root_dir();

    eprintln!("[bench] building galv...");
    let build_status = Command::new("cargo")
        .args(["build", "-p", "galv"])
        .current_dir(&workspace_root)
        .status();
    match build_status {
        Ok(s) if s.success() => {}
        Ok(s) => {
            eprintln!("xtask bench: failed to build galv (exit {:?})", s.code());
            return 1;
        }
        Err(err) => {
            eprintln!("xtask bench: failed to spawn cargo build: {err}");
            return 1;
        }
    }

    let galv_exe = workspace_root
        .join("target")
        .join("debug")
        .join(format!("galv{}", env::consts::EXE_SUFFIX));
    if !galv_exe.is_file() {
        eprintln!(
            "xtask bench: expected galv binary at {}",
            galv_exe.display()
        );
        return 1;
    }

    let specs = if let Some(target) = &args.repo {
        vec![repo_spec_from_ad_hoc(
            target,
            args.all_features,
            args.features.clone(),
        )]
    } else {
        let corpus_path = args
            .corpus
            .clone()
            .unwrap_or_else(|| workspace_root.join("bench").join("corpus.toml"));
        let corpus = match load_corpus(&corpus_path) {
            Ok(c) => c,
            Err(err) => {
                eprintln!("xtask bench: {err}");
                return 1;
            }
        };
        if args.only.is_empty() {
            corpus.repos
        } else {
            let filtered: Vec<_> = corpus
                .repos
                .into_iter()
                .filter(|r| args.only.iter().any(|wanted| wanted == &r.name))
                .collect();
            if filtered.is_empty() {
                eprintln!(
                    "xtask bench: no repos in {} matched --only {:?}",
                    corpus_path.display(),
                    args.only
                );
                return 2;
            }
            filtered
        }
    };

    let pass_mode = match args.pass.to_ascii_lowercase().as_str() {
        "fuse-bins" | "fuse" => BenchPassMode::FuseBins,
        "zero-link" | "zl" => BenchPassMode::ZeroLink,
        "both" => BenchPassMode::Both,
        "all" | "triple" => BenchPassMode::All,
        "matrix" | "matrix-both" => BenchPassMode::MatrixBoth,
        "matrix-cold" => BenchPassMode::MatrixCold,
        other => {
            eprintln!(
                "xtask bench: invalid --pass `{other}` (expected fuse-bins|zero-link|both|all|matrix|matrix-cold)"
            );
            return 2;
        }
    };

    let cfg = BenchRunConfig {
        workspace_root: workspace_root.clone(),
        galv_exe,
        pass_mode,
        top_override: args.top,
        all_crates: args.all,
        skip_preflight: args.skip_preflight,
        integration_only: args.integration_only,
        default_timeout_secs: args.timeout_secs,
    };

    let mut results = Vec::with_capacity(specs.len());
    for spec in &specs {
        let res = run_repo_benchmark(spec, &cfg);
        eprintln!("{}", format_live_repo_summary(&res));
        results.push(res);
        // Checkpoint latest.json after every repository so partial progress is never lost.
        let _ = save_scorecard_json(&workspace_root, &results);
    }

    if args.markdown {
        println!("{}", render_scorecard_markdown(&results));
    } else {
        println!("{}", render_scorecard_terminal(&results));
    }

    match save_scorecard_json(&workspace_root, &results) {
        Ok(path) => eprintln!("[bench] wrote {}", path.display()),
        Err(err) => eprintln!("[bench] warning: {err}"),
    }

    let any_failed = results.iter().any(|r| {
        if r.error.is_some() {
            return true;
        }
        if let Some(cmp) = &r.compare {
            return cmp.parity.is_mismatch()
                || cmp.baseline.exit_code != 0
                || cmp.accelerated.exit_code != 0;
        }
        if let Some(matrix) = &r.matrix {
            return matrix.cells.iter().any(|c| {
                matches!(
                    c.status,
                    galv_core::run_metrics::MatrixCellStatus::ParityMismatch
                        | galv_core::run_metrics::MatrixCellStatus::Error
                )
            });
        }
        true
    });
    if any_failed { 1 } else { 0 }
}

fn workspace_root_dir() -> PathBuf {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest_dir
        .parent()
        .map(PathBuf::from)
        .unwrap_or_else(|| env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
}
