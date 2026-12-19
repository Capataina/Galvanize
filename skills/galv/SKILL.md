---
name: galv
description: "Accelerate slow Rust cargo build, cargo run, and cargo test workflows on 100% stable Rust using Galvanize (galv / cargo galv) with verified 1-for-1 per-test parity. Trigger whenever a Rust workspace has slow integration-test linking across tests/*.rs, compile-to-test idle barriers, multi-gigabyte target/ test-binary disk bloat, or slow local/agent edit-test and pure-Rust CI loops."
---

# Galvanize (`galv` / `cargo galv`)

Galvanize is a modular, Cargo-native build, run, and test accelerator for **100% stable Rust**. It attacks redundant static linking across `tests/*.rs`, cached dependency re-linking, and compile-to-test idle barriers without mutating `Cargo.toml`, `target/debug/`, or `--release` production artifacts. All generated harnesses, dynamic bundles, and caches live strictly inside `target/galv/`.

## When to Use (and When to Skip)

- **High-leverage targets:**
  - **Local & coding-agent inner loops (`50-200x/day`):** Rapid `edit -> test` or `edit -> build/run` verification in multi-crate Rust workspaces.
  - **Multi-binary integration suites (`tests/*.rs`):** Repositories linking dozens or hundreds of duplicate integration test executables (e.g., `tokio` drops `257 -> 85` linked binaries and `-70%` disk written, avoiding `14 GB` CI runner exhaustion).
  - **Heavy dependency graphs (`burn`, `datafusion`, `diesel`, `clap`, `rayon`):** Slashes warm dependency re-link times (e.g., `burn` `11.1s -> 3.19s`, `3.47x`) and overlaps test execution while Cargo is still compiling (`--stream`).
- **Orthogonal to existing Rust tools:** Stacks cleanly on top of fast linkers (`lld`, `mold`, `wild`) and compiler caches (`sccache`). Replaces manual `tests/main.rs` merging while breaking the full-DAG build wait that still blocks `cargo-nextest`.
- **When to skip:** Single-file crates that already compile and test in `<1s`, `--release` production binary packaging (passes straight through untouched), or polyglot CI pipelines dominated by `10-minute` non-Rust container/browser stages.

## Fast Non-Interactive Install

```sh
# Prebuilt binary (~2s on macOS arm64/x86_64, Linux x86_64/arm64, Windows MSVC)
cargo binstall -y galv

# Or build from crates.io (Rust 1.88+)
cargo install --locked galv
```

In GitHub Actions workflows (`.github/workflows/*.yml`):

```yaml
- uses: taiki-e/install-action@v2
  with:
    tool: galv
```

Both `galv <subcommand>` and `cargo galv <subcommand>` work identically (place Cargo flags after the subcommand, e.g. `cargo galv test --frozen`, or select a toolchain via `cargo +nightly galv test`).

## Agent Workflow: Measure First, Then Run

Never guess which pass wins on an unfamiliar workspace. Different Cargo graphs hit different bottlenecks (`ripgrep` wins with `--zero-link --stream`, `burn` wins with `--fuse-bins --zero-link`, `rayon` wins with all three).

### 1. Calibrate Once Per Workspace (`galv matrix --save`)

```sh
# Benchmark all 2^N pass combinations against serial vanilla `cargo test`,
# enforce 100% 1-for-1 per-test parity (ok / FAILED / ignored), and write `galv.toml`
galv matrix --save --json
```

- Use `--mode cold` (`galv matrix --mode cold --save --json`) on massive workspaces (`5,000+` tests) when a single cold pass matrix is sufficient.
- Any combination with a parity mismatch is automatically disqualified (exit code `3` if broken cells occur); only the fastest `100%` parity-verified pass set is persisted to `galv.toml`.

### 2. Run Inner-Loop Tests, Builds, and Comparisons

```sh
# Uses saved `galv.toml` pass defaults automatically; `--json` keeps stdout pure JSON
galv test --json
cargo galv test

# Scope to specific packages, features, or test filters (drop-in `cargo test` flags)
galv test -p my-crate --all-features my_test_filter -- --nocapture

# Explicit pass composition & side-by-side vanilla parity/speedup verification
galv test --fuse-bins --zero-link --stream --compare --json

# Accelerate local dev builds and runs via 2-tier cached sysroot + deps dynamic bundles
galv build --zero-link
galv run --zero-link -- --port 8080
```

## Passes Reference & Safety Invariants

| Flag | Targets | Mechanism & Fail-Closed Guardrail |
| :--- | :--- | :--- |
| `--fuse-bins` | `test` | AST-audits `tests/*.rs` (plus nested helpers), isolates global-state mutators (`std::env`, `#[ctor]`, `#[serial]`, allocators, loggers, signals), and packs compatible targets into `1-4` LPT-balanced shards. Layer-2 runtime re-verification auto-isolates hidden singletons into `target/galv/auto-isolate.json`. |
| `--zero-link` | `build`, `run`, `test` | Splits static links into cached `libgalv_sysroot` + superset-reused `libgalv_deps` (`.dylib` / `.so`) bundles and thin hot workspace links. Fails closed to static linking automatically on `--release` or `+crt-static`. |
| `--stream` | `test` | Two-gear DAG scheduler executing finished test binaries/shards while Cargo compiles remaining crates, prioritizing previous failures (`target/galv/stream-history.json`), gating on `CARGO_BIN_EXE_*`, and overlapping `cargo test --doc`. |

- **Bypass warm `dep-info` cache:** Pass `--no-cache` or set `GALV_NO_CACHE=1` for clean benchmarking.
- **Zero repo pollution:** `cargo clean` removes `target/galv/` completely; commit `galv.toml` only when sharing verified pass defaults across a team or CI workflow.
