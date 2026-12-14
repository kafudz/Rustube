#!/bin/sh
# Non-interactive checks for the native Rust implementation.
# (The previous version cd'ed into a hardcoded Freetube-main/ path and
# launched the GUI binary, which hangs forever on a headless host.)
set -eu

cd "$(dirname "$0")/native"

cargo fmt --check
cargo test
cargo clippy --all-targets -- -D warnings
cargo build --release
