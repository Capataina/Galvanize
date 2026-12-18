use std::env;
use std::path::PathBuf;
use std::process;

use clap::{Args, Parser, Subcommand};
use galv_core::{
    galv_config::GalvConfig,
    pass_contract::{PassId, PassTarget},
    workspace_graph::WorkspaceGraph,
};
use galv_engine::{
    EngineOptions, compare_bench::run_compare, linker_timer::maybe_handle_wrapper_mode,
    pipeline_runner::run_pipeline,
};
use galv_passes::pass_registry::PassRegistry;
use galv_ui::{RenderOptions, render_compare_report, render_run_report};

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
    Test(TestArgs),

    /// List registered optimization passes, targets, and compatibility metadata.
    Passes,
}

#[derive(Debug, Args)]
struct TestArgs {
    /// Consolidate compatible tests/*.rs integration test binaries into 1 binary per crate.
    #[arg(long)]
    fuse_bins: bool,

    /// Run vanilla `cargo test` vs. active passes side-by-side and print speedup & parity diff.
    #[arg(long)]
    compare: bool,

    /// Run integration tests (`tests/*.rs`) only, skipping unit tests and doctests.
    #[arg(long)]
    integration_only: bool,

    /// Package(s) to test (repeatable, identical to `cargo test -p`).
    #[arg(short = 'p', long = "package")]
    packages: Vec<String>,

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
    // Handle multi-call shims (`galv-rustc-shim` / `galv-link-shim`) before clap parses args.
    if let Some(code) = maybe_handle_wrapper_mode() {
        process::exit(code);
    }

    let cli = Cli::parse();
    let exit_code = match cli.command {
        Commands::Test(args) => run_test_command(args),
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

    let opts = EngineOptions {
        cwd,
        manifest_path: args.manifest_path,
        packages: args.packages,
        all_workspace: args.workspace,
        features: args.features,
        all_features: args.all_features,
        no_default_features: args.no_default_features,
        test_args: args.test_args,
        galv_exe,
        integration_only: args.integration_only,
    };

    let render_opts = RenderOptions::detect();

    if args.compare {
        match run_compare(&opts, &active_passes) {
            Ok(outcome) => {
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
                eprintln!("galv: {err}");
                1
            }
        }
    } else {
        match run_pipeline(&opts, &active_passes) {
            Ok(outcome) => {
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
                eprintln!("galv: {err}");
                1
            }
        }
    }
}
