<div align="center">

<a href="https://capataina.dev/galvanize">
  <img src="https://capataina.dev/images/v2/galvanize-4k.webp" alt="Galvanize — Modular Rust build, run, and test accelerator" width="100%" />
</a>

# Galvanize (`galv`)

**A modular, Cargo-native build, run, and test accelerator for Rust.**
Eliminates Rust's static-AOT edit/test tax on **100% stable Rust** with zero `Cargo.toml` edits, zero `--release` modifications, and verified 1-for-1 per-test parity.

[![Crates.io](https://img.shields.io/crates/v/galv?style=flat-square&color=111111&labelColor=2b2b2b)](https://crates.io/crates/galv)
[![Downloads](https://img.shields.io/crates/d/galv?style=flat-square&color=111111&labelColor=2b2b2b)](https://crates.io/crates/galv)
[![CI](https://img.shields.io/github/actions/workflow/status/Capataina/Galvanize/ci.yml?branch=main&style=flat-square&label=CI%20%283%20OS%20%2B%2012%20OSS%20repos%29)](https://github.com/Capataina/Galvanize/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/license-MIT%20%2F%20Apache--2.0-111111?style=flat-square&labelColor=2b2b2b)](LICENSE-MIT)
[![MSRV](https://img.shields.io/badge/rust-1.88%2B-111111?style=flat-square&labelColor=2b2b2b)](Cargo.toml)

[**Project Overview**](https://capataina.dev/galvanize) · [**Why Cargo Stalls (Devlog #1)**](https://capataina.dev/blog/why-cargo-stalls) · [**Three Passes Deep Dive (Devlog #2)**](https://capataina.dev/blog/galvanize-three-passes) · [**Prebuilt Releases**](https://github.com/Capataina/Galvanize/releases) · [**capataina.dev**](https://capataina.dev)

</div>

---

## Install & Quick Start

```sh
# Fast prebuilt binary (~2s, macOS / Linux / Windows)
cargo binstall galv

# Or build from crates.io (Rust 1.88+)
cargo install galv

# Optional: install the coding-agent skill (Claude Code, Codex, Cursor, OpenCode, Antigravity)
npx skills add Capataina/Galvanize
```

Prebuilt `.tar.gz` / `.zip` archives with `SHA256SUMS.txt` (bundling both `galv` and the `cargo-galv` Cargo subcommand) are also published on every tag under [GitHub Releases](https://github.com/Capataina/Galvanize/releases). Both `galv <cmd>` and `cargo galv <cmd>` work identically:

```sh
# 1. Benchmark all 2^N pass combinations against vanilla `cargo test`,
#    verify 100% per-test parity, and save the fastest winner to `galv.toml`
galv matrix --save

# 2. Run tests using your saved `galv.toml` defaults (or via `cargo galv test`)
galv test
cargo galv test --fuse-bins --zero-link --stream

# 3. Accelerate `cargo build` and `cargo run` dev loops directly
galv build --zero-link
galv run --zero-link

# 4. Side-by-side timing & exact per-test parity check against vanilla `cargo test`
galv test --fuse-bins --zero-link --stream --compare
```

All generated artifacts, shims, incremental caches, and comparison target dirs live strictly under `target/galv/` (cleaned automatically by `cargo clean`, zero `Cargo.toml` or `target/debug/` mutation).

### What `--compare` Looks Like

```text
galv v0.3.3 · Galvanize · --fuse-bins --zero-link --stream   ✓ 77/77 tests · exact parity

Speedup   3.18× faster  (-35.5s)
  cargo test   ████████████████████████████████████    51.7s
  galv         ███████████░░░░░░░░░░░░░░░░░░░░░░░░░    16.2s

Breakdown            cargo test         galv     delta
  Compile                 3.03s        2.02s      -33%
  Link (24 → 13)          1.21s        868ms      -28%   1.39× faster
  Run                     47.5s        13.3s      -72%   3.56× faster
  Disk written          65.7 MB      60.6 MB       -8%

Fusion     16/17 integration tests → 4 binaries · 1 kept standalone
           └ fuse_bins_isolated_crate_path  (uses crate:: imports)
Zero-Link  8 bundles built (5 sysroot 10.7 MB in 188ms · 3 deps 14.6 MB in 157ms)
           └ 13 hot links (avg 53ms · 8 sysroot / 10 deps hits) · 0 static fallbacks
Stream     1.37s overlapped with build (9/12 bins) · first test @ 912ms
           └ peak 5 workers · exec span 14.7s · doctests overlapped
```

---

## Verified 12-Repo Benchmark Scorecard

Every repository below is pinned in [`bench/corpus.toml`](bench/corpus.toml), verified continuously on every PR in CI (`ubuntu-latest`), and checked for **100.00% exact 1-for-1 per-test identity parity** (`ok`/`FAILED`/`ignored`). Baseline and non-`--stream` runs execute test binaries serially like `cargo test`; `--stream` explicitly owns build/test overlap and bounded concurrency.

### Apple M5 (`galv matrix --mode both`, `2^3 = 8` combinations)

| Repo | Scope | Tests | Cold Wall (Base → Winner) | Warm Edit (Base → Winner) | Matrix Winner | Highlights |
| :--- | :--- | :---: | :---: | :---: | :--- | :--- |
| **galvanize** | CLI crate + doc | `19/19` | `47.6s → 14.1s` (**`3.38×`**) | `46.4s → 13.4s` (**`3.46×`**) | `--stream` (`--fuse-bins --stream` `3.54×`) | Full 6-crate workspace self-dogfood: `51.7s → 16.2s` (**`3.18×`**) |
| **rayon** | Integration | `115/115` | `31.3s → 11.1s` (**`2.82×`**) | `26.6s → 10.7s` (**`2.49×`**) | `--fuse-bins --zero-link --stream` | `3.8s` build/test overlap · first test @ `1.17s` |
| **clap** | Full + doctests | `936/936` | `6.11s → 3.74s` (**`1.63×`**) | `5.65s → 3.55s` (**`1.59×`**) | `--zero-link --stream` | `9/9` bins overlapped · first test @ `212–334ms` |
| **ripgrep** | Full + doctests | `228/228` | `2.44s → 1.57s` (**`1.56×`**) | `2.29s → 1.53s` (**`1.50×`**) | `--zero-link --stream` | Respects `+crt-static` fail-closed automatically |
| **diesel** | 9 SQLite crates (integ) | `556/556` | `34.5s → 23.9s` (**`1.44×`**) | `32.9s → 24.5s` (**`1.34×`**) | `--fuse-bins --stream` | Full 8-crate + proc-macro + doc: `44.8s → 39.1s` (**`1.15×`**, `1,093/1,093`) |
| **burn** | 6 crates (integ) | `2,721/2,721` | `36.0s → 25.9s` (**`1.39×`**) | `38.0s → 22.2s` (**`1.71×`**) | `--fuse-bins --zero-link` | Link `11.1s → 3.19s` (**`3.47×`**) · disk **`-46%`** |
| **serde_json** | Full + doctests | `245/245` | `6.55s → 4.84s` (**`1.35×`**) | `6.13s → 4.88s` (**`1.26×`**) | `--stream` | Fast macro/serde suite, zero config |
| **rusqlite** | Full + doctests | `220/220` | `7.83s → 6.52s` (**`1.20×`**) | `7.79s → 6.48s` (**`1.20×`**) | `--fuse-bins --zero-link --stream` | Bundled C FFI (`libsqlite3-sys`), `0` fallbacks |
| **datafusion** | 6 core crates + doc | `7,606/7,606` | `88.1s → 75.1s` (**`1.17×`**) | — | `--stream` (`--compare`) | Run `37.0s → 22.3s` (**`1.66×`**) · `10/10` bins (`9.97s`) + doctests overlapped |
| **hyper** | Full + doctests | `354/354` | `28.0s → 24.6s` (**`1.14×`**) | `26.9s → 24.1s` (**`1.12×`**) | `--zero-link --stream` | Disk `216 MB → 100 MB` (**`-54%`**) |
| **axum** | Full + doctests | `589/589` | `13.9s → 13.2s` (`1.05×`) | `12.8s → 12.1s` (`1.06×`) | `--zero-link --stream` | 1-integration-bin negative control (zero regression) |

### Linux CI (`ubuntu-latest`, `x86_64-unknown-linux-gnu`, triple-pass `--compare`)

| Repo | Scope | Tests | Bins Linked | Wall (Base → Triple-Pass) | Link | Run | Disk Written |
| :--- | :--- | :---: | :---: | :---: | :---: | :---: | :---: |
| **tokio** | 5 crates (integ) | `1,977/1,977` | `257 → 85` | `66.5s → 48.2s` (**`1.38×`**) | `16.6s → 10.9s` (`1.53×`) | `30.9s → 15.3s` (`2.02×`) | `4.23 GB → 1.28 GB` (**`-70%`**) |

Reproduce locally on any repo with `just bench-matrix --only <repo>` or `just bench-repo <git-url-or-path>`.

---

## How Galvanize Compares to Existing Rust Tooling

Galvanize is designed to be **orthogonal** to fast linkers and compiler caches — it eliminates *redundant work* and *serial barriers* rather than just swapping one step:

| Tool | What It Speeds Up | Stacks with `galv`? | Key Difference |
| :--- | :--- | :---: | :--- |
| **`lld` / `mold` / `wild`** | Makes each individual static link faster | **Yes** | Galvanize reduces *how many* binaries get linked (`--fuse-bins`) and *how many bytes* get re-linked (`--zero-link`); faster linkers make the remaining hot links even faster. |
| **`sccache`** | Caches `rustc` compilation outputs across clean builds | **Yes** | `sccache` does not eliminate redundant integration-test links or build-to-test idle barriers. |
| **`cargo-nextest`** | Post-build test execution (process-per-test scheduling, retries, JUnit) | **Complementary** | `nextest` still waits for the entire build/link DAG to finish before spawning test #1 (`rust-lang/cargo#12327`) and still links every `tests/*.rs` file separately (`rust-lang/cargo#13450`). Galvanize attacks build, link, and build-to-test streaming — plus works on `cargo build` and `cargo run`. |
| **Hand-merged `tests/main.rs`** | Manually restructures integration tests into one binary | **Replaced** | Manual merging requires rewriting imports and breaks isolation when tests mutate process state; `--fuse-bins` automates sharding with static AST + runtime Layer-2 auto-isolation and zero repo edits. |

---

## How the Pipeline Works

```mermaid
flowchart LR
    WS["Cargo Workspace"] --> P1["Pass #1: --fuse-bins (AST audit + sharding)"]
    P1 --> P2["Pass #2: --zero-link (2-tier sysroot + deps bundles)"]
    P2 --> P3["Pass #3: --stream (2-gear DAG build/test overlap)"]
    P3 --> R["Verified 100% Parity Receipt"]
    WS -. "galv matrix --save" .-> M["2^N Benchmark Matrix -> galv.toml"]
```

### Why Galvanize Exists

Rust's static ahead-of-time (AOT) compilation model produces ideal production binaries, but imposes four heavy taxes on local dev loops and CI:

1. **Redundant static linking:** Cargo compiles every file under `tests/*.rs` into a separate standalone executable ([`rust-lang/cargo#13450`](https://github.com/rust-lang/cargo/issues/13450)), re-linking hundreds of megabytes of unchanged dependency `.rlib`s on every build.
2. **Compile-to-test idle barriers:** Both `cargo test` and `cargo-nextest` wait for the entire build/link DAG to finish before running the first test ([`rust-lang/cargo#12327`](https://github.com/rust-lang/cargo/issues/12327)).
3. **Zero test-result memoization:** Cargo re-runs every test on every edit because it cannot prove purity from source code alone.
4. **Isolation vs. speed trade-off:** Process-per-test runners pay full OS spawn overhead per test, while microVM snapshotters require `/dev/kvm` (unavailable on standard GitHub Actions `ubuntu-latest` runners).

### Live Passes (`v0.3.3`)

- **Pass #1 — Adaptive sharded binary fusion (`--fuse-bins`, `--fuse-shards auto|N`):** AST-audits every `tests/*.rs` file (including nested inline `mod support { pub mod ...; }` and `#[path = "..."]` helpers plus Cargo feature resolution), packs compatible targets via size-balanced LPT sharding into `1–4` shards, and compiles them with unified workspace features + per-shard `-C incremental`. Automatically isolates `#![no_std]`, `harness = false`, `#[global_allocator]`, `#[ctor]`/`#[dtor]`, `#[serial]`, `std::env` mutators, panic hooks, loggers, Unix signals, and `tokio::process`; Layer-2 surgical re-verification catches hidden third-party global singletons at runtime and caches them in `target/galv/auto-isolate.json`.
- **Pass #2 — Two-tier zero-link (`--zero-link` for `build`, `run`, `test`):** Replaces redundant per-target static linking with a cached `libgalv_sysroot` + lock-indexed superset/residual `libgalv_deps` `.dylib`/`.so` layer (`deps_index.json` under `.deps-index.lock`, reusing existing bundles when residual is `0`, coverage `>=75%`, or `>=60% && <=64 MB`), keeping upward-closed hot workspace crates on the fast thin link line and failing closed to standard static linking on unsupported targets or `--release`.
- **Pass #3 — Two-gear DAG build/test streaming (`--stream`, `--stream-jobs <N>`):** Streams compiled binaries and fused shards into a bounded stdlib `StreamScheduler` while Cargo is still compiling (`1–2` compile workers → `2–6` exec workers, strict serial under `--test-threads=1`, zero libtest flag injection into `harness = false`), gates integration tests on `CARGO_BIN_EXE_*` via `BinEnvGate`, prioritizes previous failures then LPT via `target/galv/stream-history.json`, and overlaps `cargo test --doc` once Stage 2 releases `.cargo-lock`.
- **Combinatorial verifier (`galv matrix --mode both|cold --save`):** Benchmarks all `2^N` compatible pass combinations against vanilla `cargo test` with exact 1-for-1 per-test identity parity, saving the fastest verified pass set to `galv.toml`.
- **Content-addressed `dep-info` warm cache (`--no-cache` / `GALV_NO_CACHE=1`), CLI parity & receipts:** Tracks `rustc --emit=dep-info` files, `# env-dep` vars, and `--extern` `.rlib` stamps; preserves drop-in `cargo test` flags/env; renders live TTY `stderr` progress that degrades cleanly to append-only `[galv]` lines in CI/agents with zero `--json` `stdout` pollution.

### Core Architecture Laws

- **Bundle downward-closure (`--zero-link`):** Every shared `.dylib`/`.so` bundle may depend only on itself, its linked `effective_sysroot_path` (upgraded via subset check when a `deps` bundle needs `libproc_macro`), or OS base libraries — never on an un-force-loaded hot `.rlib` (enforced via upward-closed `hot_crate_names` + sibling `.d` registry checks).
- **Per-shard fallback under composition (`--fuse-bins` + `--stream`):** When a fused shard fails to compile while sibling shards are already streaming live, fallback recompiles *only* the failed shard's targets standalone so streaming shards never double-execute.
- **Honest serial baseline & non-invasive footprint:** Baseline and non-`--stream` runs execute test binaries serially in deterministic Cargo order (`package -> is_integration -> target`); `--stream` explicitly owns build/test overlap and bounded concurrency. All state lives strictly under `target/galv/` with zero `Cargo.toml` or `target/debug/` mutation.

---

## Platform Support

| Platform | `--fuse-bins` | `--zero-link` | `--stream` | Prebuilt Binaries | CI Verified |
| :--- | :---: | :---: | :---: | :---: | :---: |
| **macOS** (`aarch64`, `x86_64`) | Live | Live (Mach-O `.dylib`) | Live | `.tar.gz` + `binstall` | `macos-latest` |
| **Linux** (`x86_64`, `aarch64`) | Live | Live (ELF `.so`) | Live | `.tar.gz` + `binstall` | `ubuntu-latest` + 12 OSS repos |
| **Windows MSVC** (`x86_64`) | Live | Pass-through (native static link) | Live | `.zip` + `binstall` | `windows-latest` |

---

## Roadmap: Seven Modular Passes

| # | Pass Flag | Status | Targets | Core Mechanism |
| :---: | :--- | :---: | :---: | :--- |
| 1 | `--fuse-bins` | **Live (`v0.1.0`)** | `test` | Consolidates compatible `tests/*.rs` into adaptive size-balanced shadow shards under `target/galv/` |
| 2 | `--zero-link` | **Live (`v0.2.0`)** | `build`, `run`, `test` | Splits static links into 2-tier `libgalv_sysroot` + superset-reused `libgalv_deps` bundles + fast hot links |
| 3 | `--stream` | **Live (`v0.3.0`)** | `test` | Two-gear DAG build/test streaming (`BinEnvGate`, fail-fast + LPT `stream-history.json`, overlapped doctests) |
| 4 | `--memoize` | Next ([`#5`](https://github.com/Capataina/Galvanize/issues/5)) | `test` | Fail-closed function IR-hash + coverage + syscall proof cache in `target/galv/proof.db` |
| 5 | `--hot-patch` | Planned ([`#7`](https://github.com/Capataina/Galvanize/issues/7)) | `run` | Live function machine-code swap for sub-second `cargo run` reloads preserving live sockets |
| 6 | `--mmu-rollback` | Planned ([`#6`](https://github.com/Capataina/Galvanize/issues/6)) | `test` | Hardware dirty-page undo log (`userfaultfd`/`mprotect`) for in-process test isolation |
| 7 | `--warp-time` | Planned ([`#8`](https://github.com/Capataina/Galvanize/issues/8)) | `test` | Opt-in virtual-clock fast-forward when all threads are timer-quiescent |

Orchestration & CI integration milestones (strictly 100% Cargo-scoped) follow priority order: [`#14`](https://github.com/Capataina/Galvanize/issues/14) (`setup-galv` persisting `target/galv/` across CI runs), [`#10`](https://github.com/Capataina/Galvanize/issues/10) (`galv init` repo & `--global` `.cargo/config.toml` shims + overlapped `galv test --clippy`), [`#11`](https://github.com/Capataina/Galvanize/issues/11) (`galv optimise`), and [`#15`](https://github.com/Capataina/Galvanize/issues/15) (ecosystem packaging).

---

## Workspace Architecture & Development

Every pass plugs into one shared, pass-agnostic execution lifecycle in `galv-engine` so adding Passes `#4`–`#7` requires zero duplication of Cargo, linker, timing, or parity plumbing:

```text
crates/
├ galv-core/    # Pure contracts & telemetry: OptimizationPass, PassId, WorkspaceGraph, RunMetrics, GalvConfig
├ galv-engine/  # Pipeline runner, Cargo/doctest harness, zero_link_driver, stream_scheduler, matrix_runner, dep-info cache
├ galv-passes/  # PassRegistry + independent pass plugins (fuse_bins.rs + fuse_bins/, zero_link.rs, stream.rs)
├ galv-ui/      # Pure ANSI / NO_COLOR terminal views & live stderr progress region
└ galv-cli/     # Thin `galv` binary (published as crate `galv`) + E2E integration suite
xtask/          # Dev-only (`publish = false`) pinned 12-repo OSS corpus benchmark harness (`just bench`)
```

```sh
just lint          # cargo fmt --check + cargo clippy --workspace --all-targets -- -D warnings
just test          # cargo test --workspace (unit + synthetic E2E fixtures)
just dogfood       # builds galv and runs `galv test --fuse-bins --compare` on Galvanize itself
just bench         # runs the pinned 12-repo OSS corpus in bench/corpus.toml
just bench-matrix  # runs full 2^3 combinatorial `galv matrix` across bench/corpus.toml
```

---

## Author & Links

Built by **Ata Caner Cetinkaya** — [capataina.dev](https://capataina.dev) · [Galvanize Showcase](https://capataina.dev/galvanize) · [Devlogs](https://capataina.dev/blog/galvanize-three-passes) · [X (`@CapatainaDev`)](https://x.com/CapatainaDev)

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
