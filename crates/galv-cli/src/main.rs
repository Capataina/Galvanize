use std::env;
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
    EngineOptions, FuseShardsMode, compare_bench::run_compare_with_progress,
    linker_timer::maybe_handle_wrapper_mode, pipeline_runner::run_pipeline_with_progress,
};
use galv_passes::pass_registry::PassRegistry;
use galv_ui::{
    LiveMode, LiveProgressView, RenderOptions, render_compare_report, render_run_report,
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

    /// List registered optimization passes, targets, and compatibility metadata.
    Passes,
}

#[derive(Debug, Args)]
struct TestArgs {
    /// Optional positional test name filter (identical to `cargo test <TESTNAME>`).
    #[arg(value_name = "TESTNAME")]
    testname: Option<String>,

    /// Consolidate compatible tests/*.rs integration test binaries into adaptive sharded binaries.
    #[arg(long)]
    fuse_bins: bool,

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

fn main() {
    // Handle multi-call linker shim (`galv-link-shim`) before clap parses args.
    if let Some(code) = maybe_handle_wrapper_mode() {
        process::exit(code);
    }

    let cli = Cli::parse();
    let exit_code = match cli.command {
        Commands::Test(args) => run_test_command(*args),
        Commands::Passes => run_passes_command(),
    };
    process::exit(exit_code);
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
    if args.fuse_bins {
        selected_ids.push(PassId::FuseBins);
    } else if let Ok(graph) = WorkspaceGraph::load(&cwd, args.manifest_path.as_deref())
        && let Ok(cfg) = GalvConfig::load_optional(&graph.workspace_root)
    {
        selected_ids.extend(cfg.passes.enabled);
    }

    // Default to `--fuse-bins` if invoked as `galv test` with no explicit pass flags yet.
    if selected_ids.is_empty() {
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
