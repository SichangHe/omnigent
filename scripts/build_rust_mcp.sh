#!/bin/sh
# Build our Rust programs into the Python package, for a wheel or a checkout.
set -eu
cd "$(dirname "$0")/.."
mkdir -p omnigent/_bin
build() {
  cargo build --release --locked --manifest-path "rust/$1/Cargo.toml"
  install -m 755 "rust/$1/target/release/$1" "omnigent/_bin/$1"
}
build omnigent-mcp
# Static on Linux, so that an older glibc than the build machine's cannot break every terminal.
[ "$(uname -s)" != Linux ] || export RUSTFLAGS="-C target-feature=+crt-static ${RUSTFLAGS:-}"
build omnigent-status-relay
