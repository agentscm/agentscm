#!/usr/bin/env bash
# Compile what the `windows` CI job compiles, from macOS or Linux, so Unix-only code is caught before pushing.
# The integration targets select Windows-compatible modules with cfg attributes.
# Needs: rustup target add x86_64-pc-windows-gnu, and a MinGW C compiler (macOS: brew install mingw-w64).
# Usage: tools/windows-check.sh
set -euo pipefail
cd "$(dirname "$0")/.."
target=x86_64-pc-windows-gnu
export RUSTFLAGS="${RUSTFLAGS:-} -D warnings"
cargo check --locked --target "$target" --bin agentscm
cargo check --locked --target "$target" --profile test --lib --bin agentscm --test integration --test hub --test hub_client
