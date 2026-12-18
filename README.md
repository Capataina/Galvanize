# Galvanize (`galv`)

> **Wave 1 live (`--fuse-bins`)** — the 5-crate modular engine, visual terminal UI, and Pass #1 (`--fuse-bins`) are implemented and verified with exact test/doctest parity. Passes `#3`–`#8`, `galv matrix` (`#9`), `galv init` (`#10`), and `galv optimize` (`#11`) are tracked on GitHub Issues.

A modular, Cargo-native build, run, and test accelerator for Rust. **Galvanize** (CLI & crate name: **`galv`**, `cargo galv`) eliminates Rust's static-AOT edit/test tax across `cargo build`, `cargo run`, and `cargo test` through independent, composable optimization passes — and ships **`galv optimize`** to profile a workspace and automatically select the fastest, semantically safe combination for that repo.

## Why Galvanize Exists

Rust's **static ahead-of-time (AOT)** compilation model produces ideal production binaries, but imposes four heavy taxes on local dev loops and CI:

1. **Redundant static linking:** Editing a few lines emits a `~200 KB` object file, yet Cargo re-reads hundreds of megabytes of unchanged dependency `.rlib`s and writes fresh `50–300 MB` standalone executables to disk — once per file under `tests/*.rs` (`rust-lang/cargo#13450`).
2. **Compile-to-test idle barriers:** Both `cargo test` and `cargo-nextest` wait for the entire build/link DAG to finish before executing the first test (`rust-lang/cargo#12327`), leaving CPU cores idle during tail linking.
3. **Zero test-result memoization:** Unlike Go (`go test` caches unchanged packages by default), Cargo re-runs every test in a crate on every edit because it cannot prove purity from source code alone.
4. **Isolation vs. speed trade-off:** Process-per-test runners (`cargo-nextest`) pay full OS spawn + fixture-rebuild overhead per test, while microVM snapshotters (`forkd` / Firecracker) require `/dev/kvm` (unavailable on standard GitHub Actions `ubuntu-latest` runners), and `fork()`-based preloaders corrupt threads, sockets, and C-extension locks.

Existing Rust tools each address a single slice (`cargo-nextest` parallelises process execution; `mold`/`wild`/`lld` speed up static linking; `sccache` caches whole-crate artifacts). Galvanize attacks the full lifecycle as one composable pipeline on **100% stable Rust**.

## How It Works End-to-End

Galvanize supports two interchangeable usage modes backed by the same modular pass engine:

### 1. Drop-In `cargo` Mode (Zero Workflow Change)

Running `galv init` wires Cargo's three native interception seams in `.cargo/config.toml` (leaving `Cargo.toml`, source files, and `--release` builds completely untouched):

```toml
[build]
rustc-wrapper = "galv-rustc"      # observes emitted .o artifacts + computes function IR hashes

[target.<triple>]
linker = "galv-link"              # dev/test: emits lightweight stub or consolidated artifact; release: pass-through
runner = "galv-run"               # runs stubs inside the in-memory loader, proof filter, and MMU rollback sandbox
```

Existing `cargo test`, `cargo run`, `cargo build`, IDE test buttons, and CI pipelines (`run: cargo test`) accelerate automatically and print a compact timing receipt showing baseline vs. accelerated wall time and per-pass savings.

### 2. Orchestrator Mode (`galv`)

Direct invocation adds cross-crate DAG streaming (`--stream`), explicit pass selection, presets, and workspace profiling:

- **Auto-planner:** `galv optimize` builds a workspace AST/dependency map, runs one instrumented baseline, audits test purity/side-effect signals, and writes a safe, repo-specific `galv.toml`.
- **Presets:** `--basic` (zero-risk build/link passes), `--standard` (adds sound proof filtering and hardware rollback — 100% identical test semantics), `--full` (adds opt-in aggressive passes such as `--warp-time`).
- **Composable flags:** Every pass is independently toggleable (e.g. `galv test --fuse-bins --memoize`, `galv run --zero-link --hot-patch`).

## Architecture: Seven Modular Passes

```text
Edit code
  │
  ▼
┌──────────────────────────────────────────────────────────────────────┐
│ BUILD & LOAD PASSES (cargo build · cargo run · cargo test)           │
│  [1] --fuse-bins   Auto-consolidate compatible tests/*.rs into 1 bin │
│  [2] --zero-link   Pre-map unchanged .rlib deps; relocate .o in RAM  │
│  [3] --stream      Overlap crate test execution with tail compiles   │
│  [6] --hot-patch   Live function machine-code swap for `cargo run`   │
└──────────────┬───────────────────────────────────────────────────────┘
               │
       [cargo test]
               ▼
┌──────────────────────────────────────────────────────────────────────┐
│ TEST SELECTION & EXECUTION PASSES (cargo test)                       │
│  [4] --memoize       Function IR-hash + coverage + syscall proof     │
│  [5] --mmu-rollback  4 KB dirty-page undo log (userfaultfd/mprotect) │
│  [7] --warp-time     Opt-in virtual-clock fast-forward (vDSO/preload)│
└──────────────────────────────────────────────────────────────────────┘
```

### Pass Matrix & Composition Rules

| # | Pass Flag | Targets | Core Mechanism | Safety / Resource Guardrail |
| :--- | :--- | :--- | :--- | :--- |
| 1 | `--fuse-bins` | `test` | Synthesises a shadow unified integration-test crate in `target/galv/` | Auto-excludes incompatible files (`#![no_std]`, custom `harness = false`, crate-level allocator collisions) |
| 2 | `--zero-link` | `build`, `run`, `test` | Resident in-memory ELF/Mach-O loader relocating only changed `.o` files atop pre-mapped deps | Dev/test profiles only (`--release` passes straight through); ephemeral daemon with hard RAM cap and idle auto-exit |
| 3 | `--stream` | `test` | Streams crate test execution onto idle cores as soon as each crate's object/binary finishes | Critical-path scheduling (previously failed and slowest tests first) |
| 4 | `--memoize` | `test` | Maps per-test executed functions (coverage) + external I/O (`seccomp`/runtime trace) against function IR hashes in `target/galv/proof.db` | **Fail-closed:** any test touching network, clock, RNG, FFI, or unprovable dynamic state always runs |
| 5 | `--mmu-rollback` | `test` | Write-protects writable pages (`userfaultfd` on Linux; `mprotect`/Mach exceptions on macOS) and replays 4 KB dirty-page undo logs (`~20 µs`) + `overlayfs`/APFS `clonefile` | Auto-quarantines tests spawning lingering background threads or live sockets to isolated OS processes |
| 6 | `--hot-patch` | `run` | Overwrites changed function machine code in RAM via PLT/trampoline slots for `<50 ms` reloads | Scoped to `cargo run` (mutually exclusive with `--mmu-rollback` test resets); falls back to restart on struct-layout changes |
| 7 | `--warp-time` | `test` | Intercepts `clock_gettime`/`nanosleep`/`epoll_wait` (`LD_PRELOAD` + `vDSO`) and advances virtual time when all threads are timer-quiescent | Strictly opt-in (Linux primary); `galv optimize` never auto-enables on tests communicating with external network/DB processes |

### Platform Boundary

Linux (`x86_64`/`aarch64` ELF, `userfaultfd`, `seccomp`, `overlayfs`, `vDSO`) is the primary target for full-stack CI parity (including standard GitHub Actions `ubuntu-latest` runners without `/dev/kvm`). macOS (`Mach-O`, `mprotect`/Mach exception ports, APFS `clonefile`) shares the same `OptimizationPass` pipeline behind a `PlatformBackend` trait.

## Early Rejected Approaches

- **Persistent in-process `rustc` daemon (`--warm-rustc`) and internal `rustc` monomorphization hooks:** Rejected for the core roadmap because `rustc_driver` exposes no stable Rust API (`#![feature(rustc_private)]` breaks across releases) and holding workspace metadata resident risks multi-gigabyte idle RAM weight. All seven core passes target **stable Rust + Cargo**.
- **KVM / Firecracker microVM snapshotting as the baseline isolation layer:** Rejected because standard GitHub Actions `ubuntu-latest` runners do not expose `/dev/kvm`; hardware MMU dirty-page rollback (`--mmu-rollback`) achieves sound in-process isolation without hypervisor privileges.
- **`fork()`-based worker preloading (Rails `Spring` / `pytest-fast` pattern):** Rejected as a general test isolation primitive because `fork()` corrupts multi-threaded runtimes (`tokio`), open sockets, and C-extension mutexes.
- **Heuristic / ML-based test skipping:** Rejected because a single silent false green destroys developer trust; `--memoize` operates strictly fail-closed on verified IR hashes and recorded syscall manifests.

## Workspace Architecture (5-Crate Lego Pipeline)

Every pass plugs into one shared, pass-agnostic execution lifecycle in `galv-engine` so adding Passes `#2`–`#7` and `galv matrix` (`#9`) requires zero duplication of Cargo, linker, timing, or parity plumbing:

```text
crates/
├ galv-core/    # Pure contracts & telemetry: OptimizationPass, PassId, WorkspaceGraph, RunMetrics, GalvConfig
├ galv-engine/  # Shared pipeline runner, Cargo/doctest harness, multi-call linker/rustc shims, --compare bench
├ galv-passes/  # PassRegistry + independent pass plugins (fuse_bins.rs + fuse_bins/{...})
├ galv-ui/      # Pure ANSI / NO_COLOR terminal views (phase bars, aligned breakdown table, fusion summary)
└ galv-cli/     # Thin `galv` binary + E2E integration suite
```

All generated artifacts, shims, and isolated compare targets live strictly under `target/galv/` (wiped automatically by `cargo clean`).

### Build, Test & Verify

```sh
just lint      # cargo fmt --check + cargo clippy --workspace --all-targets -- -D warnings
just test      # cargo test --workspace (unit + synthetic E2E fixtures)
just dogfood   # builds galv and runs `galv test --fuse-bins --compare` on Galvanize itself
```

## Roadmap

Tracked via GitHub Issues on [`Capataina/Galvanize`](https://github.com/Capataina/Galvanize/issues):

- **Core & Orchestration:** `#1` Day-1 Core & UI *(Wave 1)*, `#9` `galv matrix` (combinatorial pass-matrix verifier & empirical winner selector), `#10` `galv init` (drop-in Cargo hooks), `#11` `galv optimize` (predictive AST/runtime auto-planner).
- **Seven Independent Pass Modules:** `#2` `--fuse-bins` *(Wave 1)*, `#3` `--zero-link`, `#4` `--stream`, `#5` `--memoize`, `#6` `--mmu-rollback`, `#7` `--hot-patch`, `#8` `--warp-time`.
