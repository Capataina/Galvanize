use std::env;
use std::ffi::OsString;
use std::path::PathBuf;
use std::process;
use std::sync::Arc;

use clap::{Args, Parser, Subcommand};
use galv_core::{
    galv_config::GalvConfig,
    pass_contract::{PassId, PassTarget},
    progress_events::ProgressSink,
    workspace_graph::WorkspaceGraph,
};
use galv_engine::{
    EngineOptions, FuseShardsMode,
    compare_bench::run_compare_with_progress,
    linker_timer::maybe_handle_wrapper_mode,
    matrix_runner::{MatrixMode, run_matrix_with_progress},
    pipeline_runner::{run_cargo_subcommand_with_passes, run_pipeline_with_progress},
};
use galv_passes::pass_registry::PassRegistry;
use galv_ui::{
    LiveMode, LiveProgressView, RenderOptions, render_compare_report, render_matrix_report,
    render_run_report,
};

#[derive(Debug, Parser)]
#[command(
    name = "galv",
    version,
    about = "Galvanize — modular, Cargo-native build, run, and test accelerator for Rust"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Run Cargo tests with composable Galvanize optimization passes.
    Test(Box<TestArgs>),

    /// Run `cargo build` with dev/test build passes (e.g. `--zero-link`).
    Build(Box<BuildRunArgs>),

    /// Run `cargo run` with dev/test build passes (e.g. `--zero-link`).
    Run(Box<BuildRunArgs>),

    /// Benchmark every compatible pass combination against vanilla `cargo test` and pick the fastest safe winner.
    Matrix(Box<MatrixArgs>),

    /// List registered optimization passes, targets, and compatibility metadata.
    Passes,
}

#[derive(Debug, Args)]
struct MatrixArgs {
    /// Benchmark mode: `both` (cold + edit-loop, default) or `cold`.
    #[arg(long, default_value = "both")]
    mode: String,

    /// Write the fastest 100% parity-verified combination into `galv.toml`.
    #[arg(long)]
    save: bool,

    /// Package(s) to benchmark (repeatable).
    #[arg(short = 'p', long = "package")]
    packages: Vec<String>,

    /// Exclude package(s) from the matrix run.
    #[arg(long = "exclude")]
    exclude: Vec<String>,

    /// Benchmark all workspace packages.
    #[arg(long)]
    workspace: bool,

    /// Space or comma separated list of Cargo features to activate.
    #[arg(short = 'F', long = "features")]
    features: Vec<String>,

    /// Activate all available Cargo features.
    #[arg(long)]
    all_features: bool,

    /// Do not activate the `default` Cargo feature.
    #[arg(long)]
    no_default_features: bool,

    /// Run integration tests only (`tests/*.rs`).
    #[arg(long)]
    integration_only: bool,

    /// Path to Cargo.toml.
    #[arg(long)]
    manifest_path: Option<PathBuf>,

    /// Emit machine-readable JSON MatrixReport instead of terminal table.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct BuildRunArgs {
    /// Split static links into 2-tier cached .rlib dep bundles + fast hot crate links.
    #[arg(long)]
    zero_link: bool,

    /// Soft LRU cache budget in MB for `--zero-link` dep bundles (default 2048 MB).
    #[arg(long)]
    zero_link_max_cache: Option<u64>,

    /// Package(s) to build/run (repeatable).
    #[arg(short = 'p', long = "package")]
    packages: Vec<String>,

    /// Build all workspace packages (`galv build --workspace`).
    #[arg(long)]
    workspace: bool,

    /// Name of the bin target to build or run.
    #[arg(long)]
    bin: Option<String>,

    /// Space or comma separated list of Cargo features to activate.
    #[arg(short = 'F', long = "features")]
    features: Vec<String>,

    /// Activate all available Cargo features.
    #[arg(long)]
    all_features: bool,

    /// Do not activate the `default` Cargo feature.
    #[arg(long)]
    no_default_features: bool,

    /// Build in release mode (zero-link passes straight through to static linking).
    #[arg(short = 'r', long)]
    release: bool,

    /// Build artifacts with the specified Cargo profile.
    #[arg(long)]
    profile: Option<String>,

    /// Path to Cargo.toml.
    #[arg(long)]
    manifest_path: Option<PathBuf>,

    /// Arguments forwarded after `--` (for `galv run`).
    #[arg(last = true)]
    args: Vec<String>,
}

#[derive(Debug, Args)]
struct TestArgs {
    /// Optional positional test name filter (identical to `cargo test <TESTNAME>`).
    #[arg(value_name = "TESTNAME")]
    testname: Option<String>,

    /// Consolidate compatible tests/*.rs integration test binaries into adaptive sharded binaries.
    #[arg(long)]
    fuse_bins: bool,

    /// Split static links into 2-tier cached .rlib dep bundles + fast hot crate links.
    #[arg(long)]
    zero_link: bool,

    /// Overlap compilation and test execution with a two-gear DAG streaming scheduler.
    #[arg(long)]
    stream: bool,

    /// Cap concurrent test-binary workers during post-compile `--stream` execution.
    #[arg(long)]
    stream_jobs: Option<usize>,

    /// Soft LRU cache budget in MB for `--zero-link` dep bundles (default 2048 MB).
    #[arg(long)]
    zero_link_max_cache: Option<u64>,

    /// Control fused shard count per crate: `auto` (default) or a positive integer `N`.
    #[arg(long, default_value = "auto")]
    fuse_shards: FuseShardsMode,

    /// Disable reading/writing the 1-slot warm fused binary cache (also `GALV_NO_CACHE=1`).
    #[arg(long)]
    no_cache: bool,

    /// Run vanilla `cargo test` vs. active passes side-by-side and print speedup & parity diff.
    #[arg(long)]
    compare: bool,

    /// Run integration tests (`tests/*.rs`) only, skipping unit tests and doctests.
    #[arg(long)]
    integration_only: bool,

    /// Compile tests without executing them (identical to `cargo test --no-run`).
    #[arg(long)]
    no_run: bool,

    /// Package(s) to test (repeatable, identical to `cargo test -p`).
    #[arg(short = 'p', long = "package")]
    packages: Vec<String>,

    /// Exclude package(s) from the test run (repeatable, identical to `cargo test --exclude`).
    #[arg(long = "exclude")]
    exclude: Vec<String>,

    /// Test all packages in the Cargo workspace.
    #[arg(long)]
    workspace: bool,

    /// Space or comma separated list of Cargo features to activate.
    #[arg(short = 'F', long = "features")]
    features: Vec<String>,

    /// Activate all available Cargo features.
    #[arg(long)]
    all_features: bool,

    /// Do not activate the `default` Cargo feature.
    #[arg(long)]
    no_default_features: bool,

    /// Build artifacts in release mode, with optimizations.
    #[arg(short = 'r', long)]
    release: bool,

    /// Build artifacts with the specified Cargo profile.
    #[arg(long)]
    profile: Option<String>,

    /// Assert that `Cargo.lock` will remain unchanged.
    #[arg(long)]
    locked: bool,

    /// Run without accessing the network.
    #[arg(long)]
    offline: bool,

    /// Equivalent to specifying both `--locked` and `--offline`.
    #[arg(long)]
    frozen: bool,

    /// Build for the target triple.
    #[arg(long)]
    target: Option<String>,

    /// Forward `--nocapture` directly to test harness binaries.
    #[arg(long)]
    nocapture: bool,

    /// Path to Cargo.toml.
    #[arg(long)]
    manifest_path: Option<PathBuf>,

    /// Emit machine-readable JSON report instead of terminal UI.
    #[arg(long)]
    json: bool,

    /// Arguments forwarded verbatim to the test harness binaries (after `--`).
    #[arg(last = true)]
    test_args: Vec<String>,
}

pub fn run() -> ! {
    // Handle multi-call linker shim (`galv-link-shim`) before clap parses args.
    if let Some(code) = maybe_handle_wrapper_mode() {
        process::exit(code);
    }

    let cli = Cli::parse_from(normalize_cli_args(env::args_os()));
    let exit_code = match cli.command {
        Commands::Test(args) => run_test_command(*args),
        Commands::Build(args) => run_build_or_run_command("build", *args),
        Commands::Run(args) => run_build_or_run_command("run", *args),
        Commands::Matrix(args) => run_matrix_command(*args),
        Commands::Passes => run_passes_command(),
    };
    process::exit(exit_code);
}

/// Strips the redundant `"galv"` subcommand argument Cargo injects when invoking `cargo galv ...`
/// (`[".../cargo-galv", "galv", "test", ...]`), while leaving direct `galv ...` and `cargo-galv test ...`
/// invocations untouched across Unix and Windows paths.
pub(crate) fn normalize_cli_args(args: impl IntoIterator<Item = OsString>) -> Vec<OsString> {
    let mut vec: Vec<OsString> = args.into_iter().collect();
    let invoked_as_cargo_subcmd = vec
        .first()
        .and_then(|arg0| arg0.to_str())
        .map(|s| s.rsplit(['/', '\\']).next().unwrap_or(s))
        .map(|base| {
            base.strip_suffix(".exe")
                .or_else(|| base.strip_suffix(".EXE"))
                .unwrap_or(base)
        })
        .is_some_and(|stem| stem.eq_ignore_ascii_case("cargo-galv"));
    if invoked_as_cargo_subcmd && vec.get(1).and_then(|a| a.to_str()) == Some("galv") {
        vec.remove(1);
    }
    vec
}

fn run_matrix_command(args: MatrixArgs) -> i32 {
    let cwd = match env::current_dir() {
        Ok(dir) => dir,
        Err(err) => {
            eprintln!("galv: failed to determine current directory: {err}");
            return 1;
        }
    };
    let galv_exe = match env::current_exe() {
        Ok(path) => path,
        Err(err) => {
            eprintln!("galv: failed to locate current executable: {err}");
            return 1;
        }
    };
    let mode = match args.mode.to_ascii_lowercase().as_str() {
        "cold" => MatrixMode::Cold,
        "both" | "edit" => MatrixMode::ColdAndEdit,
        other => {
            eprintln!("galv matrix: invalid --mode `{other}` (expected `both` or `cold`)");
            return 2;
        }
    };

    let registry = PassRegistry::with_defaults();
    let available_passes = registry.all_for_target(PassTarget::Test);

    let opts = EngineOptions {
        cwd,
        manifest_path: args.manifest_path,
        packages: args.packages,
        exclude: args.exclude,
        all_workspace: args.workspace,
        features: args.features,
        all_features: args.all_features,
        no_default_features: args.no_default_features,
        release: false,
        profile: None,
        no_run: false,
        locked: false,
        offline: false,
        frozen: false,
        target: None,
        test_args: vec![],
        galv_exe,
        integration_only: args.integration_only,
        fuse_shards: FuseShardsMode::Auto,
        no_cache: true,
        zero_link_max_cache_mb: None,
        stream_jobs: None,
    };

    let render_opts = RenderOptions::detect();
    let progress = if args.json && env::var_os("GALV_PROGRESS_STDERR").is_none() {
        Arc::new(LiveProgressView::with_mode(LiveMode::PlainLines))
    } else {
        Arc::new(LiveProgressView::detect())
    };
    let progress_sink: Arc<dyn ProgressSink> = progress.clone();

    match run_matrix_with_progress(&opts, &available_passes, mode, args.save, progress_sink) {
        Ok(report) => {
            progress.finish();
            if args.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).unwrap_or_default()
                );
            } else {
                println!("{}", render_matrix_report(&report, render_opts));
            }
            let any_broken = report.cells.iter().any(|c| {
                matches!(
                    c.status,
                    galv_core::run_metrics::MatrixCellStatus::ParityMismatch
                        | galv_core::run_metrics::MatrixCellStatus::Error
                )
            });
            if any_broken { 3 } else { 0 }
        }
        Err(err) => {
            progress.finish();
            eprintln!("galv matrix: {err}");
            1
        }
    }
}

fn run_build_or_run_command(subcommand: &str, args: BuildRunArgs) -> i32 {
    let cwd = match env::current_dir() {
        Ok(dir) => dir,
        Err(err) => {
            eprintln!("galv: failed to determine current directory: {err}");
            return 1;
        }
    };
    let galv_exe = match env::current_exe() {
        Ok(path) => path,
        Err(err) => {
            eprintln!("galv: failed to locate current executable: {err}");
            return 1;
        }
    };

    let target = if subcommand == "build" {
        PassTarget::Build
    } else {
        PassTarget::Run
    };
    let registry = PassRegistry::with_defaults();
    let mut selected_ids = Vec::new();
    let mut explicit_config_passes = false;
    if args.zero_link {
        selected_ids.push(PassId::ZeroLink);
    } else if let Ok(graph) = WorkspaceGraph::load(&cwd, args.manifest_path.as_deref())
        && let Ok(cfg) = GalvConfig::load_optional(&graph.workspace_root)
        && let Some(enabled) = cfg.passes.enabled
    {
        explicit_config_passes = true;
        for id in enabled {
            if registry
                .get(id)
                .is_some_and(|p| p.descriptor().supports(target))
            {
                selected_ids.push(id);
            }
        }
    }
    if selected_ids.is_empty() && !explicit_config_passes {
        selected_ids.push(PassId::ZeroLink);
    }

    let active_passes = match registry.resolve(&selected_ids, target) {
        Ok(passes) => passes,
        Err(err) => {
            eprintln!("galv: invalid pass selection: {err}");
            return 2;
        }
    };

    let opts = EngineOptions {
        cwd,
        manifest_path: args.manifest_path,
        packages: args.packages,
        exclude: vec![],
        all_workspace: args.workspace,
        features: args.features,
        all_features: args.all_features,
        no_default_features: args.no_default_features,
        release: args.release,
        profile: args.profile,
        no_run: false,
        locked: false,
        offline: false,
        frozen: false,
        target: None,
        test_args: vec![],
        galv_exe,
        integration_only: false,
        fuse_shards: FuseShardsMode::Auto,
        no_cache: false,
        zero_link_max_cache_mb: args.zero_link_max_cache,
        stream_jobs: None,
    };

    match run_cargo_subcommand_with_passes(
        subcommand,
        &opts,
        &active_passes,
        args.bin.as_deref(),
        &args.args,
    ) {
        Ok((code, wall_ms, link_ms, bins_linked, zl)) => {
            if let Some(z) = zl
                && (z.hot_links > 0 || z.fallbacks > 0)
            {
                eprintln!(
                    "[galv] {subcommand} --zero-link: {:.2}s wall (link {}ms · {} bin(s) · {} hot / {} sysroot built / {} deps built / {} fallback)",
                    wall_ms as f64 / 1000.0,
                    link_ms,
                    bins_linked,
                    z.hot_links,
                    z.sysroot_bundles_built,
                    z.deps_bundles_built,
                    z.fallbacks
                );
            }
            code
        }
        Err(err) => {
            eprintln!("galv: {err}");
            1
        }
    }
}

fn run_passes_command() -> i32 {
    let registry = PassRegistry::with_defaults();
    println!("Registered Galvanize passes:");
    for desc in registry.descriptors() {
        let targets: Vec<&str> = desc
            .targets
            .iter()
            .map(|t| match t {
                PassTarget::Build => "build",
                PassTarget::Run => "run",
                PassTarget::Test => "test",
            })
            .collect();
        println!(
            "  {:<16} [{}]  {}",
            desc.id.flag(),
            targets.join(", "),
            desc.summary
        );
    }
    0
}

fn run_test_command(args: TestArgs) -> i32 {
    let cwd = match env::current_dir() {
        Ok(dir) => dir,
        Err(err) => {
            eprintln!("galv: failed to determine current directory: {err}");
            return 1;
        }
    };

    let galv_exe = match env::current_exe() {
        Ok(path) => path,
        Err(err) => {
            eprintln!("galv: failed to locate current executable: {err}");
            return 1;
        }
    };

    let registry = PassRegistry::with_defaults();
    let mut selected_ids = Vec::new();
    let mut explicit_config_passes = false;
    if args.fuse_bins {
        selected_ids.push(PassId::FuseBins);
    }
    if args.zero_link {
        selected_ids.push(PassId::ZeroLink);
    }
    if args.stream {
        selected_ids.push(PassId::Stream);
    }
    if selected_ids.is_empty()
        && let Ok(graph) = WorkspaceGraph::load(&cwd, args.manifest_path.as_deref())
        && let Ok(cfg) = GalvConfig::load_optional(&graph.workspace_root)
        && let Some(enabled) = cfg.passes.enabled
    {
        explicit_config_passes = true;
        selected_ids.extend(enabled);
    }

    // Default to `--fuse-bins` only when no explicit flags and no `[passes].enabled` exist;
    // an explicit `enabled = []` saved by `galv matrix --save` runs vanilla cleanly.
    if selected_ids.is_empty() && !explicit_config_passes {
        selected_ids.push(PassId::FuseBins);
    }

    let active_passes = match registry.resolve(&selected_ids, PassTarget::Test) {
        Ok(passes) => passes,
        Err(err) => {
            eprintln!("galv: invalid pass selection: {err}");
            return 2;
        }
    };

    let mut test_args = Vec::new();
    if let Some(filter) = args.testname {
        test_args.push(filter);
    }
    if args.nocapture && !args.test_args.iter().any(|a| a == "--nocapture") {
        test_args.push("--nocapture".to_string());
    }
    test_args.extend(args.test_args);

    let no_cache = args.no_cache
        || env::var("GALV_NO_CACHE")
            .ok()
            .is_some_and(|v| matches!(v.as_str(), "1" | "true" | "TRUE" | "yes"));

    let opts = EngineOptions {
        cwd,
        manifest_path: args.manifest_path,
        packages: args.packages,
        exclude: args.exclude,
        all_workspace: args.workspace,
        features: args.features,
        all_features: args.all_features,
        no_default_features: args.no_default_features,
        release: args.release,
        profile: args.profile,
        no_run: args.no_run,
        locked: args.locked,
        offline: args.offline,
        frozen: args.frozen,
        target: args.target,
        test_args,
        galv_exe,
        integration_only: args.integration_only,
        fuse_shards: args.fuse_shards,
        no_cache,
        zero_link_max_cache_mb: args.zero_link_max_cache,
        stream_jobs: args.stream_jobs,
    };

    let render_opts = RenderOptions::detect();
    let progress = if args.json && env::var_os("GALV_PROGRESS_STDERR").is_none() {
        Arc::new(LiveProgressView::with_mode(LiveMode::PlainLines))
    } else {
        Arc::new(LiveProgressView::detect())
    };
    let progress_sink: Arc<dyn ProgressSink> = progress.clone();

    if args.compare {
        match run_compare_with_progress(&opts, &active_passes, progress_sink) {
            Ok(outcome) => {
                progress.finish();
                if !outcome.failure_output.is_empty() {
                    eprint!("{}", outcome.failure_output);
                }
                if args.json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&outcome.report).unwrap_or_default()
                    );
                } else {
                    println!("{}", render_compare_report(&outcome.report, render_opts));
                }
                if outcome.report.parity.is_mismatch() {
                    return 3;
                }
                if outcome.report.accelerated.exit_code != 0 {
                    return outcome.report.accelerated.exit_code;
                }
                outcome.report.baseline.exit_code
            }
            Err(err) => {
                progress.finish();
                eprintln!("galv: {err}");
                1
            }
        }
    } else {
        match run_pipeline_with_progress(&opts, &active_passes, progress_sink) {
            Ok(outcome) => {
                progress.finish();
                if !outcome.failure_output.is_empty() {
                    eprint!("{}", outcome.failure_output);
                }
                if args.json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&outcome.report).unwrap_or_default()
                    );
                } else {
                    println!("{}", render_run_report(&outcome.report, render_opts));
                }
                outcome.report.exit_code
            }
            Err(err) => {
                progress.finish();
                eprintln!("galv: {err}");
                1
            }
        }
    }
}
