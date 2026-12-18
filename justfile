# Local development and verification tasks for Galvanize (`galv`).

default:
    @just --list

# Build the workspace and run all unit + integration tests.
test:
    cargo test --workspace

# Run clippy and rustfmt checks cleanly.
lint:
    cargo fmt --all -- --check
    cargo clippy --workspace --all-targets -- -D warnings

# Dogfood `galv test --fuse-bins --compare` directly on Galvanize itself.
dogfood:
    cargo build -p galv
    ./target/debug/galv test --fuse-bins --compare

# Benchmark `galv --fuse-bins` across the pinned OSS corpus in `bench/corpus.toml`.
bench *ARGS:
    cargo run --quiet -p xtask -- bench {{ARGS}}

# Benchmark `galv --fuse-bins` against any external git URL or local Cargo workspace path.
bench-repo TARGET *ARGS:
    cargo run --quiet -p xtask -- bench --repo {{TARGET}} {{ARGS}}
