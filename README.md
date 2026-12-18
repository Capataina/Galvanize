# Galvanize (`galv`)

> **`v0.1.0` live (`--fuse-bins`)** — Pass #1 (`--fuse-bins`) ships today with adaptive sharded fusion, a content-addressed `dep-info` warm cache, drop-in `cargo test` flags, live terminal progress, and `--compare` side-by-side parity receipts. Passes `#3`–`#8` (`--zero-link`, `--stream`, `--memoize`, `--mmu-rollback`, `--hot-patch`, `--warp-time`), `galv matrix` (`#9`), `galv init` (`#10`), and `galv optimize` (`#11`) are tracked on GitHub Issues.

A modular, Cargo-native build, run, and test accelerator for Rust. **Galvanize** (`galv`) eliminates Rust's static-AOT edit/test tax on **100% stable Rust** with zero `Cargo.toml` edits and zero modifications to `--release` builds.

## Install & Quick Start

```sh
cargo install galv

# Run tests with adaptive integration-test binary fusion
galv test --fuse-bins

# Benchmark vanilla `cargo test` vs. `galv --fuse-bins` side-by-side with exact per-test parity
galv test --fuse-bins --compare

# Machine-readable receipt (stdout is pure JSON; live progress streams on stderr)
galv test --fuse-bins --compare --json
```

All generated artifacts, shims, incremental caches, and comparison target dirs live strictly under `target/galv/` (wiped automatically by `cargo clean`).

## Why Galvanize Exists

Rust's static ahead-of-time (AOT) compilation model produces ideal production binaries, but imposes four heavy taxes on local dev loops and CI:

1. **Redundant static linking:** Cargo compiles every file under `tests/*.rs` into a separate standalone executable (`rust-lang/cargo#13450`), re-linking hundreds of megabytes of unchanged dependency `.rlib`s on every build.
2. **Compile-to-test idle barriers:** Both `cargo test` and `cargo-nextest` wait for the entire build/link DAG to finish before running the first test (`rust-lang/cargo#12327`).
3. **Zero test-result memoization:** Cargo re-runs every test on every edit because it cannot prove purity from source code alone.
4. **Isolation vs. speed trade-off:** Process-per-test runners pay full OS spawn overhead per test, while microVM snapshotters require `/dev/kvm` (unavailable on standard GitHub Actions `ubuntu-latest` runners).

Galvanize attacks this lifecycle as one composable pipeline of independent passes so every repo can run only the passes that measurably speed it up with exact 1-for-1 per-test parity.

## What Ships in `v0.1.0` (`--fuse-bins`)

- **Adaptive sharded integration-test fusion (`--fuse-bins`, `--fuse-shards auto|N`):** AST-audits every `tests/*.rs` file (including recursive `#[path = "..."]` modules and Cargo feature resolution), partitions compatible targets via size-balanced LPT packing into `1–4` shards, and compiles them with unified Cargo workspace feature unification + per-shard `-C incremental`.
- **Fail-closed safety by construction:** Automatically isolates `#![no_std]`, `harness = false`, `#[global_allocator]`, `#[ctor]`/`#[dtor]`, `#[serial]`, `std::env::{set_var, remove_var, set_current_dir, current_exe}`, panic hooks, and global logger setters. If a fused shard still hits a hidden third-party process-global singleton at runtime, Layer-2 surgical verification re-verifies affected targets standalone and records them in `target/galv/auto-isolate.json` for future runs.
- **Content-addressed `dep-info` warm cache (`--no-cache` / `GALV_NO_CACHE=1`):** Tracks `rustc --emit=dep-info` files (including `include_str!`), `# env-dep` compile-time env vars, and `--extern` linked `.rlib` stamps, pinning validated executables per run for `0`-link warm re-runs.
- **Drop-in `cargo test` CLI parity:** Positional `<TESTNAME>`, `-p`/`--package`, `--workspace`, `--exclude` globs, `-F`/`--features`, `--all-features`, `--no-default-features`, `--release`, `--profile`, `--no-run`, `--locked`, `--offline`, `--frozen`, `--target`, `--nocapture`, `CARGO_TARGET_TMPDIR`, and `target.<triple>.runner`.
- **Live progress & `--compare` receipts:** Stdlib-only ANSI in-place redraw on TTY `stderr` that degrades cleanly to append-only `[galv]` lines in CI/agents (zero `--json` `stdout` pollution), plus exact 1-for-1 per-test identity parity checks (`ok`/`FAILED`/`ignored`) in `--compare`.

### Measured `v0.1.0` OSS Benchmark Scorecard (`just bench`, Apple M5, cold compare)

| Repo | Crates | Bins | Wall (Vanilla → `galv`) | Link | Run | Disk | Exact Parity |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: | :---: |
| **galvanize** | `1/1` | `12 → 4` | `14.2s → 5.87s` (**`2.42×`**) | **`2.12×`** | **`2.61×`** | **`-47%`** | `✓ 12/12` |
| **tokio** | `5/6` | `253 → 44` | `136.1s → 59.2s` (**`2.30×`**) | **`5.79×`** | **`2.69×`** | **`-74%`** | `✓ 3155/3155` |
| **clap** *(control)* | `1/2` | `67 → 10` | `9.44s → 9.44s` (`1.00×`) | **`6.46×`** | **`1.66×`** | **`-71%`** | `✓ 1214/1214` |
| **burn** *(singleton-heavy)* | `6/13` | `58 → 31` | `34.7s → 53.6s` (`0.65×`)* | **`1.60×`** | `0.48×`* | **`-26%`** | `✓ 1500/1500` |
| **reqwest** | `1/1` | `13 → 13` | `30.7s → 17.4s` (**`1.76×`**) | `0.86×` | **`2.15×`** | `+8%` | `164/164`† |

*\*`burn-optim`/`burn-tensor` mutate a hidden library `OnceLock` singleton (`device.configure(F16)`), triggering Layer-2 standalone re-verification on cold run #1 (auto-isolated on run #2+ in daily runs). `--zero-link` (`#3`) + `galv matrix` (`#9`) directly address singleton-heavy repos where standalone processes win.*
*†`reqwest`'s live-internet `badssl` test flaked in vanilla baseline; all `164/164` deterministic tests matched identically.*

## Architecture: Seven Modular Passes (Roadmap)

| # | Pass Flag | Status | Targets | Core Mechanism |
| :---: | :--- | :---: | :--- | :--- |
| 1 | `--fuse-bins` | **Live (`v0.1.0`)** | `test` | Consolidates compatible `tests/*.rs` into adaptive size-balanced shadow shards under `target/galv/` |
| 2 | `--zero-link` | Next (`#3`) | `build`, `run`, `test` | Splits static links into cached `.rlib` dep bundles (`dylib`/`.so`) + fast hot crate links |
| 3 | `--stream` | Planned (`#4`) | `test` | Streams crate test execution onto idle cores while tail crates finish compiling |
| 4 | `--memoize` | Planned (`#5`) | `test` | Fail-closed function IR-hash + coverage + syscall proof cache in `target/galv/proof.db` |
| 5 | `--mmu-rollback` | Planned (`#6`) | `test` | Hardware dirty-page undo log (`userfaultfd`/`mprotect`) for in-process test isolation |
| 6 | `--hot-patch` | Planned (`#7`) | `run` | Live function machine-code swap for sub-second `cargo run` reloads |
| 7 | `--warp-time` | Planned (`#8`) | `test` | Opt-in virtual-clock fast-forward when all threads are timer-quiescent |

## Workspace Architecture (5-Crate Lego Pipeline)

Every pass plugs into one shared, pass-agnostic execution lifecycle in `galv-engine` so adding Passes `#2`–`#7` and `galv matrix` (`#9`) requires zero duplication of Cargo, linker, timing, or parity plumbing:

```text
crates/
├ galv-core/    # Pure contracts & telemetry: OptimizationPass, PassId, WorkspaceGraph, RunMetrics, GalvConfig
├ galv-engine/  # Shared pipeline runner, Cargo/doctest harness, linker timing shim, dep-info cache, --compare bench
├ galv-passes/  # PassRegistry + independent pass plugins (fuse_bins.rs + fuse_bins/{...})
├ galv-ui/      # Pure ANSI / NO_COLOR terminal views & live stderr progress region
└ galv-cli/     # Thin `galv` binary (published as crate `galv`) + E2E integration suite
xtask/          # Dev-only (`publish = false`) pinned OSS corpus benchmark harness (`just bench`)
```

### Build, Test & Verify

```sh
just lint      # cargo fmt --check + cargo clippy --workspace --all-targets -- -D warnings
just test      # cargo test --workspace (unit + synthetic E2E fixtures)
just dogfood   # builds galv and runs `galv test --fuse-bins --compare` on Galvanize itself
just bench     # runs the pinned OSS benchmark corpus in bench/corpus.toml
```

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
