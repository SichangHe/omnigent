#!/bin/sh
# Build the Rust MCP server into the Python package, for a wheel or a checkout.
set -eu
cd "$(dirname "$0")/.."
cargo build --release --locked --manifest-path rust/omnigent-mcp/Cargo.toml
mkdir -p omnigent/_bin
install -m 755 rust/omnigent-mcp/target/release/omnigent-mcp omnigent/_bin/omnigent-mcp
