# Galvanize (`galv`)

> **`v0.3.0-dev` live (`--fuse-bins`, `--zero-link`, `--stream`, `galv matrix`)** — Pass #1 (`--fuse-bins`), Pass #2 (`--zero-link` 2-tier `sysroot` + superset `deps` bundles for `build`/`run`/`test`), Pass #3 (`--stream` DAG-pipelined build/test streaming), and the combinatorial `2^N` pass-matrix verifier (`galv matrix`) are implemented and verified with exact 1-for-1 per-test parity. Passes `#4`–`#7` (`--memoize`, `--mmu-rollback`, `--hot-patch`, `--warp-time`), `galv init` (`#10`), and `galv optimize` (`#11`) are tracked on GitHub Issues.

A modular, Cargo-native build, run, and test accelerator for Rust. **Galvanize** (`galv`) eliminates Rust's static-AOT edit/test tax on **100% stable Rust** with zero `Cargo.toml` edits and zero modifications to `--release` builds.

**Project & write-ups:** [Overview & benchmarks](https://capataina.dev/galvanize) · [Why Cargo Feels Slow, and What Other Compilers Solved Years Ago](https://capataina.dev/blog/why-cargo-stalls) · [Speeding Up Cargo with Binary Fusion, Zero-Link, and Test Streaming](https://capataina.dev/blog/galvanize-three-passes)

## Install & Quick Start

```sh
cargo install galv

# Compose adaptive binary fusion, 2-tier zero-link, and DAG-pipelined test streaming
galv test --fuse-bins
galv test --zero-link
galv test --stream
galv test --fuse-bins --zero-link --stream

# Accelerate `cargo build` and `cargo run` dev loops directly
galv build --zero-link
galv run --zero-link

# Benchmark all 2^N compatible pass combinations against vanilla `cargo test` & save the fastest winner
galv matrix --save

# Benchmark vanilla `cargo test` vs. active passes side-by-side with exact per-test parity
galv test --fuse-bins --zero-link --stream --compare --json
```

All generated artifacts, shims, incremental caches, and comparison target dirs live strictly under `target/galv/` (wiped automatically by `cargo clean`).

## Why Galvanize Exists

Rust's static ahead-of-time (AOT) compilation model produces ideal production binaries, but imposes four heavy taxes on local dev loops and CI:

1. **Redundant static linking:** Cargo compiles every file under `tests/*.rs` into a separate standalone executable (`rust-lang/cargo#13450`), re-linking hundreds of megabytes of unchanged dependency `.rlib`s on every build.
2. **Compile-to-test idle barriers:** Both `cargo test` and `cargo-nextest` wait for the entire build/link DAG to finish before running the first test (`rust-lang/cargo#12327`).
3. **Zero test-result memoization:** Cargo re-runs every test on every edit because it cannot prove purity from source code alone.
4. **Isolation vs. speed trade-off:** Process-per-test runners pay full OS spawn overhead per test, while microVM snapshotters require `/dev/kvm` (unavailable on standard GitHub Actions `ubuntu-latest` runners).

Galvanize attacks this lifecycle as one composable pipeline of independent passes so every repo can run only the passes that measurably speed it up with exact 1-for-1 per-test parity.

## What Ships Today (`v0.3.0-dev`: Passes `#1`–`#3` + `galv matrix`)

- **Pass #1 — Adaptive sharded binary fusion (`--fuse-bins`, `--fuse-shards auto|N`):** AST-audits every `tests/*.rs` file (including recursive `#[path = "..."]` modules and Cargo feature resolution), partitions compatible targets via size-balanced LPT packing into `1–4` shards, and compiles them with unified Cargo workspace feature unification + per-shard `-C incremental`. Automatically isolates `#![no_std]`, `harness = false`, `#[global_allocator]`, `#[ctor]`/`#[dtor]`, `#[serial]`, `std::env::{set_var, remove_var, set_current_dir, current_exe}`, panic hooks, and global logger setters; Layer-2 surgical re-verification catches hidden third-party global singletons at runtime and caches them in `target/galv/auto-isolate.json`.
- **Pass #2 — Two-tier zero-link (`--zero-link` for `build`, `run`, `test`):** Replaces redundant per-target static linking with a cached `libgalv_sysroot` + lock-indexed superset/residual `libgalv_deps` `.dylib`/`.so` layer (`deps_index.json` under `.deps-index.lock`, reusing existing bundles when residual is `0`, coverage `>=75%`, or `>=60% && <=64 MB`), keeping upward-closed hot workspace crates on the fast thin link line and failing closed to standard static linking on unsupported targets.
- **Pass #3 — Two-gear DAG build/test streaming (`--stream`, `--stream-jobs <N>`):** Streams compiled binaries and fused shards into a bounded stdlib `StreamScheduler` while Cargo is still compiling (`1–2` compile workers → `2–6` exec workers, strict serial under `--test-threads=1`, zero libtest flag injection into `harness = false`), gates integration tests on `CARGO_BIN_EXE_*` via `BinEnvGate`, prioritizes previous failures then LPT via `target/galv/stream-history.json`, and overlaps `cargo test --doc` once Stage 2 releases `.cargo-lock`.
- **Combinatorial verifier (`galv matrix --mode cold|edit|both --save`):** Benchmarks all `2^N` compatible pass combinations against vanilla `cargo test` with exact 1-for-1 per-test identity parity (`ok`/`FAILED`/`ignored`), saving the fastest verified pass set to `.galv.toml`.
- **Content-addressed `dep-info` warm cache (`--no-cache` / `GALV_NO_CACHE=1`), CLI parity & receipts:** Tracks `rustc --emit=dep-info` files, `# env-dep` vars, and `--extern` `.rlib` stamps; preserves drop-in `cargo test` flags/env; renders live TTY `stderr` progress that degrades cleanly to append-only `[galv]` lines in CI/agents with zero `--json` `stdout` pollution.

### Core Architecture Laws

- **Bundle downward-closure (`--zero-link`):** Every shared `.dylib`/`.so` bundle may depend only on itself, its linked `effective_sysroot_path` (upgraded via subset check when a `deps` bundle needs `libproc_macro`), or OS base libraries — never on an un-force-loaded hot `.rlib` (enforced via upward-closed `hot_crate_names` + sibling `.d` registry checks).
- **Per-shard fallback under composition (`--fuse-bins` + `--stream`):** When a fused shard fails to compile while sibling shards are already streaming live, fallback recompiles *only* the failed shard's targets standalone so streaming shards never double-execute.
- **Honest serial baseline & non-invasive footprint:** Baseline and non-`--stream` runs execute test binaries serially in deterministic Cargo order (`package -> is_integration -> target`); `--stream` explicitly owns build/test overlap and bounded concurrency. All state lives strictly under `target/galv/` with zero `Cargo.toml` or `target/debug/` mutation.

### Measured `2^3 = 8`-Cell Combinatorial Matrix Scorecard (`galv matrix --mode both`, Apple M5, Honest Serial Baseline)

Every repository verifies **100.00% exact 1-for-1 per-test identity parity** (`ok`/`FAILED`/`ignored`) across all tested pass combinations (with baseline and non-`--stream` passes running binaries serially like `cargo test`, and `--stream` explicitly owning build/test overlap + bounded execution concurrency):

| Repo | Scope | Tests | Cold Wall (Base → Winner) | Warm Edit (Base → Winner) | Matrix Winner | Notes |
| :--- | :--- | :---: | :---: | :---: | :--- | :--- |
| **rayon** | Integration | `115/115` | `31.3s → 11.1s` (**`2.82×`**) | `26.6s → 10.7s` (**`2.49×`**) | **`--fuse-bins --zero-link --stream`** | `3.8s` build/test overlap · first test @ `1.17s` |
| **clap** | Full + doctests | `936/936` | `6.11s → 3.74s` (**`1.63×`**) | `5.65s → 3.55s` (**`1.59×`**) | **`--zero-link --stream`** | `9/9` bins overlapped · first test @ `212–334ms` |
| **burn** | 6 crates (integ) | `2721/2721` | `36.0s → 25.9s` (**`1.39×`**) | `38.0s → 22.2s` (**`1.71×`**) | **`--fuse-bins --zero-link`** | Link `11.1s → 3.19s` (`3.47×`) · disk `-46%` (`--stream` overlaps `8.71s`, first test @ `475ms`) |
| **rusqlite** | Full + doctests | `220/220` | `7.83s → 6.52s` (**`1.20×`**) | `7.79s → 6.48s` (**`1.20×`**) | **`--fuse-bins --zero-link --stream`** | `0` C-FFI fallbacks · doctests overlapped |

*(`tokio` multi-threaded process-spawn shard stall tracked in `#16`.)*

## Architecture: Seven Modular Passes (Roadmap)

| # | Pass Flag | Status | Targets | Core Mechanism |
| :---: | :--- | :---: | :--- | :--- |
| 1 | `--fuse-bins` | **Live (`v0.1.0`)** | `test` | Consolidates compatible `tests/*.rs` into adaptive size-balanced shadow shards under `target/galv/` |
| 2 | `--zero-link` | **Live (`v0.2.0`)** | `build`, `run`, `test` | Splits static links into 2-tier `libgalv_sysroot` + superset-reused `libgalv_deps` bundles + fast hot links |
| 3 | `--stream` | **Live (`v0.3.0-dev`)** | `test` | Two-gear DAG build/test streaming (`BinEnvGate`, fail-fast + LPT `stream-history.json`, overlapped doctests) |
| 4 | `--memoize` | Planned (`#5`) | `test` | Fail-closed function IR-hash + coverage + syscall proof cache in `target/galv/proof.db` |
| 5 | `--mmu-rollback` | Planned (`#6`) | `test` | Hardware dirty-page undo log (`userfaultfd`/`mprotect`) for in-process test isolation |
| 6 | `--hot-patch` | Planned (`#7`) | `run` | Live function machine-code swap for sub-second `cargo run` reloads |
| 7 | `--warp-time` | Planned (`#8`) | `test` | Opt-in virtual-clock fast-forward when all threads are timer-quiescent |

## Workspace Architecture (5-Crate Lego Pipeline)

Every pass plugs into one shared, pass-agnostic execution lifecycle in `galv-engine` so adding Passes `#4`–`#7` and `galv optimize` (`#11`) requires zero duplication of Cargo, linker, timing, or parity plumbing:

```text
crates/
├ galv-core/    # Pure contracts & telemetry: OptimizationPass, PassId, WorkspaceGraph, RunMetrics, GalvConfig
├ galv-engine/  # Pipeline runner, Cargo/doctest harness, zero_link_driver, stream_scheduler, matrix_runner, dep-info cache
├ galv-passes/  # PassRegistry + independent pass plugins (fuse_bins.rs + fuse_bins/, zero_link.rs, stream.rs)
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
