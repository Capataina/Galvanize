# Galvanize (`galv`)

> **`v0.2.0` live (`--fuse-bins`, `--zero-link`, `galv matrix`)** — Pass #1 (`--fuse-bins`), Pass #2 (`--zero-link` 2-tier dep-bundle split for `build`/`run`/`test`), and the combinatorial pass-matrix verifier (`galv matrix`) are implemented and verified with exact 1-for-1 per-test parity. Passes `#4`–`#8` (`--stream`, `--memoize`, `--mmu-rollback`, `--hot-patch`, `--warp-time`), `galv init` (`#10`), and `galv optimize` (`#11`) are tracked on GitHub Issues.

A modular, Cargo-native build, run, and test accelerator for Rust. **Galvanize** (`galv`) eliminates Rust's static-AOT edit/test tax on **100% stable Rust** with zero `Cargo.toml` edits and zero modifications to `--release` builds.

## Install & Quick Start

```sh
cargo install galv

# Run tests with adaptive integration-test binary fusion and/or 2-tier dynamic dep-bundle linking
galv test --fuse-bins
galv test --zero-link
galv test --fuse-bins --zero-link

# Accelerate `cargo build` and `cargo run` dev loops directly
galv build --zero-link
galv run --zero-link

# Benchmark every compatible pass combination against vanilla `cargo test` & save the fastest safe winner
galv matrix --save

# Benchmark vanilla `cargo test` vs. active passes side-by-side with exact per-test parity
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

### Measured `v0.2.0` 10-Repo Combinatorial Matrix Scorecard (`just bench --pass matrix-cold`, Apple M5)

Every repository runs all 4 combinations (`baseline`, `--fuse-bins`, `--zero-link`, `--fuse-bins --zero-link`) with **exact 1-for-1 per-test identity parity**:

| Repo | Archetype | Tests | `--fuse-bins` | `--zero-link` | `--fuse-bins --zero-link` | Matrix Winner | Disk (Base → Win) |
| :--- | :--- | :---: | :---: | :---: | :---: | :--- | :---: |
| **galvanize** | 5-crate CLI + E2E | `16/16` | **`3.15×`** | `2.89×` | `3.09×` | **`--fuse-bins`** | `39 MB → 24 MB` |
| **clap** | Proc-macros + `[[example]]` | `1214/1214` | `1.48×` | **`2.55×`** | `1.37×` | **`--zero-link`** | `237 MB → 80 MB` (`-66%`) |
| **rayon** | Work-stealing MT / TLS | `723/723` | `1.40×` | **`1.40×`** | `1.36×` | **`--zero-link`** | `88 MB → 70 MB` |
| **hyper** | Offline HTTP/1+2 async | `354/354` | `1.31×` | **`1.33×`** | `1.23×` | **`--zero-link`** | `216 MB → 226 MB` |
| **ripgrep** | Multi-crate CLI + regex | `228/228` | `1.22×` | **`1.30×`** | `1.17×` | **`--zero-link`** | `26 MB → 26 MB` |
| **serde_json** | Macros + `trybuild` | `245/245` | **`1.25×`** | `1.26×` | `1.25×` | **`--fuse-bins`** | `21 MB → 16 MB` |
| **burn** | Heavy generics + `OnceLock` | `1500/1500` | **`1.22×`** | `1.08×` | `1.14×` | **`--fuse-bins`** | `1.06 GB → 753 MB` |
| **rusqlite** | Bundled C FFI (`.a` SQLite) | `224/224` | **`1.04×`** | `1.09×`* | `1.03×`* | **`--fuse-bins`** | `23 MB → 15 MB` |
| **axum** | Deep Tower/HTTP traits | `589/589` | **`1.02×`** | `0.97×` | `0.95×` | **`--fuse-bins`** | `37 MB → 37 MB` |
| **tokio** | 250+ async/process tests | `3155` | timeout† | — | — | *(tracked)* | — |

*\*`rusqlite` embeds C static `libsqlite3.a` inside `liblibsqlite3_sys.rlib`; `--zero-link` fell back cleanly to static linking (`0` broken builds) and `galv matrix` automatically disqualified the zero-hot-link cell from winning on timing noise.*
*†`tokio` passed vanilla baseline (`3,155` tests in `132.4s`), then stalled inside fused shard `tokio::fused-s1/2(81)` (multi-threaded `tokio::process` child reaping inside an 81-file shard — tracked for process-spawn audit isolation).*

## Architecture: Seven Modular Passes (Roadmap)

| # | Pass Flag | Status | Targets | Core Mechanism |
| :---: | :--- | :---: | :--- | :--- |
| 1 | `--fuse-bins` | **Live (`v0.1.0`)** | `test` | Consolidates compatible `tests/*.rs` into adaptive size-balanced shadow shards under `target/galv/` |
| 2 | `--zero-link` | **Live (`v0.2.0`)** | `build`, `run`, `test` | Splits static links into 2-tier cached `.rlib` dep bundles (`libgalv_ext` + `libgalv_ws`) + fast hot crate links |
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
