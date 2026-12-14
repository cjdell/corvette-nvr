set shell := ["bash", "-euo", "pipefail", "-c"]

default:
    @just --list

# Format check, strict clippy, unit/integration tests, supply-chain audit, requirements check, and CRAP gate
preflight:
    cargo fmt --all -- --check
    cargo clippy --workspace --all-targets --all-features -- -D warnings
    cargo nextest run --workspace --all-features
    cargo test --workspace --doc
    cargo deny check
    cargo run --quiet --bin corvette-nvr -- verify-requirements docs/requirements .
    just crap

# Compute Change Risk Anti-Patterns (CRAP <= 30.0 enforced for every function)
crap:
    python3 scripts/check_crap.py

# Run dependent suites too: storage exercises media through real RTSP sessions.
mutation:
    cargo mutants --workspace --test-workspace true --jobs 4

# Verify requirements specification and @REQ-* test traceability report
verify-requirements:
    cargo run --bin corvette-nvr -- verify-requirements docs/requirements .
