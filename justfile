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
    cargo build -p galv-cli
    ./target/debug/galv test --fuse-bins --compare
